// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Agent Lifecycle Application Service — BC-1
//!
//! Use-case implementations for the **Agent Lifecycle** bounded context:
//! deploy, update, pause, resume, and delete agent definitions.
//!
//! Orchestrates:
//! 1. Manifest validation via the `ManifestValidator` domain service
//! 2. Persistence via [`crate::domain::repository::AgentRepository`]
//! 3. Event publication (`AgentLifecycleEvent`) via the `EventBus`
//!
//! Implements the `AgentLifecycleService` trait from
//! [`crate::application::agent`].
//!
//! See AGENTS.md §BC-1 Agent Lifecycle Context.
//!
//! # Code Quality Principles
//!
//! - Keep manifest validation and lifecycle persistence in one application boundary.
//! - Fail closed on invalid manifests rather than synthesizing defaults.
//! - Publish lifecycle state changes explicitly instead of relying on implicit side effects.

use crate::application::agent::AgentLifecycleService;
use crate::application::tenant_quota::TenantQuotaService;
use crate::domain::agent::{
    Agent, AgentId, AgentManifest, AgentScope, ContextRefusal, TenantHostPaths,
};
use crate::domain::events::AgentLifecycleEvent;
use crate::domain::for_people::ForPeople;
use crate::domain::iam::{IdentityKind, UserIdentity};
use crate::domain::repository::AgentRepository;
use crate::domain::security_context::repository::SecurityContextRepository;
use crate::domain::tenant::TenantId;
use crate::infrastructure::event_bus::EventBus;
use anyhow::Result;
use async_trait::async_trait;
use chrono::Utc;
use std::sync::Arc;

pub struct StandardAgentLifecycleService {
    repository: Arc<dyn AgentRepository>,
    event_bus: Arc<EventBus>,
    security_context_repo: Arc<dyn SecurityContextRepository>,
    /// Optional quota enforcement service (wired at composition root, ADR-056).
    quota_service: Option<Arc<TenantQuotaService>>,
    /// The host paths a tenant's hostPath volume may name on this node:
    /// none unless a local single-tenant node allows some (zaru ITEM-1721).
    tenant_host_paths: TenantHostPaths,
}

impl StandardAgentLifecycleService {
    pub fn new(
        repository: Arc<dyn AgentRepository>,
        event_bus: Arc<EventBus>,
        security_context_repo: Arc<dyn SecurityContextRepository>,
    ) -> Self {
        Self {
            repository,
            event_bus,
            security_context_repo,
            quota_service: None,
            tenant_host_paths: TenantHostPaths::default(),
        }
    }

    /// Wire the node's allowance of tenant host paths (zaru ITEM-1721); the
    /// same one the node's volume service holds.
    pub fn with_tenant_host_paths(mut self, tenant_host_paths: TenantHostPaths) -> Self {
        self.tenant_host_paths = tenant_host_paths;
        self
    }

    /// Wire the quota enforcement service.
    pub fn with_quota_service(mut self, quota_service: Arc<TenantQuotaService>) -> Self {
        self.quota_service = Some(quota_service);
        self
    }

    /// The tenant's `max_agents` cap (ADR-056), checked only before a deploy
    /// that adds an active agent: a new name, a tenant's new version (a new
    /// row, AEGIS ADR-148) or an archived row deployed again. An overwrite in
    /// place and an update add none, so a tenant at or over its cap keeps
    /// changing the agents it has.
    async fn check_adds_an_agent(&self, tenant_id: &TenantId) -> Result<()> {
        if let Some(quota_svc) = &self.quota_service {
            quota_svc
                .check_agent_quota(tenant_id)
                .await
                .map_err(crate::application::tenant_quota::QuotaError::into_refusal)?;
        }
        Ok(())
    }

    /// Save a new agent row of `manifest` in `scope` and announce it.
    async fn create_agent(
        &self,
        tenant_id: &TenantId,
        manifest: AgentManifest,
        scope: AgentScope,
    ) -> Result<AgentId> {
        let mut agent = Agent::new(manifest);
        agent.scope = scope;
        agent.tenant_id = tenant_id.clone();
        self.repository.save_for_tenant(tenant_id, &agent).await?;
        self.archive_superseded_global(&agent).await?;

        self.event_bus
            .publish_agent_event(AgentLifecycleEvent::AgentDeployed {
                agent_id: agent.id,
                tenant_id: tenant_id.clone(),
                manifest: agent.manifest.clone(),
                deployed_at: Utc::now(),
            });

        metrics::counter!(
            "aegis_agent_lifecycle_operations_total",
            "operation" => "deploy",
            "result" => "success"
        )
        .increment(1);

        Ok(agent.id)
    }

    /// AEGIS ADR-148, A9: after a global row is saved, its name keeps one
    /// live row, the one saved; every other global row of the name is
    /// archived, never deleted. A tenant row archives nothing.
    async fn archive_superseded_global(&self, saved: &Agent) -> Result<()> {
        if saved.scope == AgentScope::Global {
            self.repository
                .archive_superseded_global(&saved.name, &saved.manifest.metadata.version)
                .await
                .map_err(|e| anyhow::anyhow!("Failed to archive the older global versions: {e}"))?;
        }
        Ok(())
    }

    /// The rows of `listing` whose status `filter` admits (AEGIS ADR-148,
    /// `?status`).
    pub async fn list_agents_by_status(
        &self,
        listing: crate::domain::repository::AgentListing<'_>,
        filter: crate::domain::repository::StatusFilter,
    ) -> Result<Vec<Agent>> {
        self.repository
            .list_by_status(listing, filter)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to list agents: {e}"))
    }

    /// Cross-tenant agent list (ADR-097). Operator-only — callers MUST gate
    /// on [`crate::domain::iam::IdentityKind::Operator`]. Each returned
    /// [`Agent`] carries its own `tenant_id`; surface it in projections.
    pub async fn list_all_agents(&self) -> Result<Vec<Agent>> {
        self.repository
            .list_all()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to list agents: {e}"))
    }

    /// Cross-tenant agent fetch by ID. Operator-only — callers MUST gate on
    /// the operator identity kind before calling. Returns `Ok(None)` if no
    /// agent exists with the given id in any tenant.
    pub async fn find_by_id_unscoped(&self, id: AgentId) -> Result<Option<Agent>> {
        // Iterate `list_all` and filter; the cardinality is small enough for
        // the operator detail-fetch path. A repo-level `find_by_id_unscoped`
        // can replace this in a follow-up if perf demands it.
        let agents = self.list_all_agents().await?;
        Ok(agents.into_iter().find(|a| a.id == id))
    }

    /// AEGIS ADR-102 D3 (ITEM-1472): a manifest's security context is
    /// refused as unknown first (400) when the registry does not hold it,
    /// then judged against the caller (403, [`refuse_context_for_caller`]).
    async fn refuse_context(&self, ctx: &str, caller: Option<&IdentityKind>) -> Result<()> {
        if self
            .security_context_repo
            .find_by_name(ctx)
            .await?
            .is_none()
        {
            return Err(ContextRefusal::Unknown(ctx.to_string()).into());
        }
        refuse_context_for_caller(ctx, caller)?;
        Ok(())
    }

    /// ITEM-178: a tenant's agent may not take a built-in's name, the name
    /// of a global row of the system tenant in any status. A by-name lookup
    /// in a tenant resolves the tenant's row before the global one (AEGIS
    /// ADR-148), so a tenant row of a built-in's name would replace the
    /// built-in for every person in that tenant: in a team, a Member's
    /// `goal-judge` would judge another member's goals and run as them.
    /// Refused 422, as a manifest the caller may not register.
    async fn refuse_built_in_name(&self, tenant_id: &TenantId, name: &str) -> Result<()> {
        if tenant_id.is_system() {
            return Ok(());
        }
        let built_in = self
            .repository
            .list_by_name_for_tenant(&TenantId::system(), name)
            .await?
            .iter()
            .any(|a| a.scope == AgentScope::Global);
        if built_in {
            return Err(crate::domain::agent::ManifestRefusal(format!(
                "Agent name '{name}' is the name of a built-in agent; a tenant's agent may \
                 not take it. Choose another name."
            ))
            .into());
        }
        Ok(())
    }
}

/// The sentence of [`ContextRefusal::Forbidden`] for an `aegis-system-*`
/// context (AEGIS ADR-102 D3).
const SYSTEM_CONTEXT_REFUSAL: &str =
    "only platform operators may register agents with an aegis-system-* security context";

/// ADR-102 (ITEM-1472): an `aegis-system-*` security context is named only
/// by an operator or a service account. Deploy, update and the
/// `aegis.agent.*` tools reach it through [`refuse_context_for_caller`].
pub(crate) fn refuse_system_context_unless_platform(
    ctx: &str,
    caller: &IdentityKind,
) -> std::result::Result<(), ContextRefusal> {
    if ctx.starts_with("aegis-system-")
        && !match caller {
            // DEC-97 c4 / DEC-73 c14 (aa ITEM-260): an operator whose role
            // writes platform definitions, never `aegis:readonly`.
            IdentityKind::Operator { aegis_role } => aegis_role.changes_scope(),
            IdentityKind::ServiceAccount { .. } => true,
            _ => false,
        }
    {
        return Err(ContextRefusal::Forbidden(
            SYSTEM_CONTEXT_REFUSAL.to_string(),
        ));
    }
    Ok(())
}

/// The caller's half of AEGIS ADR-102 D3 (ITEM-1472), judged once the
/// context is known to exist: an `aegis-system-*` context is refused unless
/// the caller is an operator or a service account, and a call with no caller
/// identity is refused it; an `aegis-tenant-*` context is refused unless the
/// caller is a tenant user (AEGIS security-audits/014).
fn refuse_context_for_caller(
    ctx: &str,
    caller: Option<&IdentityKind>,
) -> std::result::Result<(), ContextRefusal> {
    match caller {
        Some(kind) => refuse_system_context_unless_platform(ctx, kind)?,
        None if ctx.starts_with("aegis-system-") => {
            return Err(ContextRefusal::Forbidden(
                SYSTEM_CONTEXT_REFUSAL.to_string(),
            ));
        }
        None => {}
    }
    crate::domain::security_context::refuse_tenant_context_unless_tenant_user(ctx, caller)
        .map_err(ContextRefusal::Forbidden)
}

/// Refuse a manifest whose `max_retries` is 2 or more and whose bound is
/// under two whole tries, with the domain's
/// [`TwoTriesRefusal`](crate::domain::supervisor::TwoTriesRefusal) as the
/// error (AEGIS ADR-141, Update of 2026-10-21, clause 12). The built-ins are
/// the system tenant's rows, where the exemption list holds.
///
/// Every agent that may retry, the built-ins included, is also refused when
/// its bound cannot hold a later try at all, the later try's clock being
/// derived from the bound (CORRECTION hub-and-spoke-3-C9,
/// [`LaterTryRefusal`](crate::domain::supervisor::LaterTryRefusal)).
fn refuse_a_bound_under_two_tries(tenant_id: &TenantId, manifest: &AgentManifest) -> Result<()> {
    if let Some(refusal) = crate::domain::supervisor::later_try_refusal(manifest) {
        return Err(refusal.into());
    }
    match crate::domain::supervisor::two_tries_refusal(manifest, tenant_id.is_system()) {
        Some(refusal) => Err(refusal.into()),
        None => Ok(()),
    }
}

#[async_trait]
impl AgentLifecycleService for StandardAgentLifecycleService {
    /// Every row of the name the tenant sees, any status, newest first: its
    /// own rows and, for a tenant other than the system's, the global rows.
    async fn list_agent_versions_by_name(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Vec<Agent>> {
        let mut rows = self
            .repository
            .list_by_name_for_tenant(tenant_id, name)
            .await?;
        if !tenant_id.is_system() {
            rows.extend(
                self.repository
                    .list_by_name_for_tenant(&TenantId::system(), name)
                    .await?
                    .into_iter()
                    .filter(|a| a.scope == AgentScope::Global),
            );
        }
        rows.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        Ok(rows)
    }

    /// Archive or unarchive the tenant's agent row named by `id_or_name`
    /// (and `version`); a built-in is answered `Global` (AEGIS ADR-148).
    async fn change_agent_status(
        &self,
        tenant_id: &TenantId,
        id_or_name: &str,
        version: Option<&str>,
        status: crate::domain::agent::AgentStatus,
    ) -> Result<crate::domain::repository::StatusChange<Agent>> {
        Ok(self
            .repository
            .change_status(tenant_id, id_or_name, version, status)
            .await?)
    }

    async fn deploy_agent_for_tenant(
        &self,
        tenant_id: &TenantId,
        manifest: AgentManifest,
        force: bool,
        scope: AgentScope,
        caller_identity: Option<&UserIdentity>,
    ) -> Result<AgentId> {
        self.deploy_agent_as(
            tenant_id,
            manifest,
            force,
            scope,
            caller_identity.map(|caller| &caller.identity_kind),
        )
        .await
    }

    async fn deploy_agent_as(
        &self,
        tenant_id: &TenantId,
        manifest: AgentManifest,
        force: bool,
        scope: AgentScope,
        caller: Option<&IdentityKind>,
    ) -> Result<AgentId> {
        // Validate manifest before deploying; a refusal is the caller's, 422
        // (ITEM-65). Its volumes are held to the tenant's admission, so a
        // tenant's hostPath or seal volume is refused here, not at the mount
        // (zaru ITEM-1521).
        manifest
            .validate_for_tenant(tenant_id, &self.tenant_host_paths)
            .map_err(crate::domain::agent::ManifestRefusal)?;
        // AEGIS ADR-005 O4 and O5: refuse an agent whose declarations cannot do its work.
        crate::domain::tool_requirement::check(&manifest)?;
        // AEGIS ADR-141, Update of 2026-10-21, clause 12: refuse an agent
        // that may retry whose bound does not fit two whole tries.
        refuse_a_bound_under_two_tries(tenant_id, &manifest)?;

        // AEGIS ADR-102 D3 (ITEM-1472): a context the registry does not hold
        // is refused first; then an aegis-system-* one is named only by an
        // operator or a service account, never by a deploy with no caller,
        // and an aegis-tenant-* one only by a tenant user (security-audits/014).
        if let Some(ctx) = &manifest.spec.security_context {
            self.refuse_context(ctx, caller).await?;
        }
        // ITEM-178: never under a built-in's name, in a tenant.
        self.refuse_built_in_name(tenant_id, &manifest.metadata.name)
            .await?;

        // Same name and the same version: only allowed when --force is set,
        // and then the row is overwritten in place, keeping its AgentId so
        // existing execution references remain valid. An archived row of the
        // version deployed again is active again (AEGIS ADR-148).
        if let Some(existing) = self
            .repository
            .find_by_name_and_version_for_tenant(
                tenant_id,
                &manifest.metadata.name,
                &manifest.metadata.version,
            )
            .await?
        {
            let existing_version = existing.manifest.metadata.version.clone();
            if !force {
                return Err(ForPeople(format!(
                    "Agent '{}' version '{}' is already deployed (ID: {}). \
                     Use --force to overwrite it.",
                    existing.name, existing_version, existing.id.0
                ))
                .into());
            }
            // Preserve the existing scope on force-overwrite.
            // An archived row deployed again is one more active agent.
            if existing.status == crate::domain::agent::AgentStatus::Archived {
                self.check_adds_an_agent(tenant_id).await?;
            }
            let mut updated = existing.clone();
            updated.update_manifest(manifest);
            if updated.status == crate::domain::agent::AgentStatus::Archived {
                updated.resume();
            }
            self.repository.save_for_tenant(tenant_id, &updated).await?;
            self.archive_superseded_global(&updated).await?;
            self.event_bus
                .publish_agent_event(AgentLifecycleEvent::AgentUpdated {
                    agent_id: updated.id,
                    tenant_id: tenant_id.clone(),
                    old_version: existing_version.clone(),
                    new_version: updated.manifest.metadata.version.clone(),
                    updated_at: Utc::now(),
                });
            return Ok(updated.id);
        }

        // Another version of the name is live.
        if let Some(existing) = self
            .repository
            .find_by_name_for_tenant(tenant_id, &manifest.metadata.name)
            .await?
        {
            if existing.scope == AgentScope::Global {
                // A built-in's new version updates its live row in place, so
                // the workflows whose definitions name its AgentId keep it;
                // any older global row of the name is archived (AEGIS
                // ADR-148, A9).
                let old_version = existing.manifest.metadata.version.clone();
                let new_version = manifest.metadata.version.clone();
                let mut updated = existing.clone();
                updated.update_manifest(manifest);
                self.repository.save_for_tenant(tenant_id, &updated).await?;
                self.archive_superseded_global(&updated).await?;
                self.event_bus
                    .publish_agent_event(AgentLifecycleEvent::AgentUpdated {
                        agent_id: updated.id,
                        tenant_id: tenant_id.clone(),
                        old_version,
                        new_version,
                        updated_at: Utc::now(),
                    });
                return Ok(updated.id);
            }
            // A tenant's new version is a new agent row with the scope of
            // the name's live row; the old version stays active, and the
            // tenant archives it when it chooses (AEGIS ADR-148; Jeshua,
            // 2026-10-16 02:48Z).
            self.check_adds_an_agent(tenant_id).await?;
            return self
                .create_agent(tenant_id, manifest, existing.scope.clone())
                .await;
        }

        // No existing agent with this name — create a fresh one with the requested scope
        self.check_adds_an_agent(tenant_id).await?;
        self.create_agent(tenant_id, manifest, scope).await
    }

    async fn get_agent_for_tenant(&self, tenant_id: &TenantId, id: AgentId) -> Result<Agent> {
        self.repository
            .find_by_id_for_tenant(tenant_id, id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Agent not found"))
    }

    async fn get_agent_visible(&self, tenant_id: &TenantId, id: AgentId) -> Result<Agent> {
        self.repository
            .find_by_id_visible(tenant_id, id)
            .await
            .map_err(|e| anyhow::anyhow!("Repository error: {e}"))?
            .ok_or_else(|| anyhow::anyhow!("Agent not found"))
    }

    async fn find_agent_visible(&self, tenant_id: &TenantId, id: AgentId) -> Result<Option<Agent>> {
        self.repository
            .find_by_id_visible(tenant_id, id)
            .await
            .map_err(|e| anyhow::anyhow!("Repository error: {e}"))
    }

    async fn update_agent_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: AgentId,
        manifest: AgentManifest,
    ) -> Result<()> {
        self.update_agent_as(tenant_id, id, manifest, None).await
    }

    async fn update_agent_as(
        &self,
        tenant_id: &TenantId,
        id: AgentId,
        manifest: AgentManifest,
        caller: Option<&IdentityKind>,
    ) -> Result<()> {
        // The update is held to the manifest's own rules, its runtime's
        // shape and its volumes' admission among them, as a create is
        // (ITEM-65, zaru ITEM-1521).
        manifest
            .validate_for_tenant(tenant_id, &self.tenant_host_paths)
            .map_err(crate::domain::agent::ManifestRefusal)?;
        // AEGIS ADR-005 O4 and O5: refuse an agent whose declarations cannot do its work.
        crate::domain::tool_requirement::check(&manifest)?;
        // AEGIS ADR-141, Update of 2026-10-21, clause 12.
        refuse_a_bound_under_two_tries(tenant_id, &manifest)?;
        let mut agent = self.get_agent_for_tenant(tenant_id, id).await?;
        // ITEM-178: an update that renames the agent is held to the
        // deploy's name rule.
        if agent.name != manifest.metadata.name {
            self.refuse_built_in_name(tenant_id, &manifest.metadata.name)
                .await?;
        }
        // ITEM-1472 (AEGIS ADR-102 D3): a context the update changes is held
        // to the deploy's gate: known first, then judged against the caller,
        // never the tenant. An update with no caller names no aegis-system-*
        // context.
        if let Some(ctx) = &manifest.spec.security_context {
            if agent.manifest.spec.security_context.as_deref() != Some(ctx.as_str()) {
                self.refuse_context(ctx, caller).await?;
            }
        }
        let old_version = agent.manifest.metadata.version.clone();
        let new_version = manifest.metadata.version.clone();
        agent.update_manifest(manifest);
        self.repository.save_for_tenant(tenant_id, &agent).await?;
        self.event_bus
            .publish_agent_event(AgentLifecycleEvent::AgentUpdated {
                agent_id: id,
                tenant_id: tenant_id.clone(),
                old_version,
                new_version,
                updated_at: Utc::now(),
            });
        Ok(())
    }

    async fn list_agents_for_tenant(&self, tenant_id: &TenantId) -> Result<Vec<Agent>> {
        self.repository
            .list_all_for_tenant(tenant_id)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to list agents: {e}"))
    }

    async fn list_agents_visible_for_tenant(&self, tenant_id: &TenantId) -> Result<Vec<Agent>> {
        self.repository
            .list_visible_for_tenant(tenant_id)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to list visible agents: {e}"))
    }

    async fn lookup_agent_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<AgentId>> {
        let agent = self
            .repository
            .find_by_name_for_tenant(tenant_id, name)
            .await
            .map_err(|e| anyhow::anyhow!("Repository error: {e}"))?;
        Ok(agent.map(|a| a.id))
    }

    async fn lookup_agent_visible_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<AgentId>> {
        let agent = self
            .repository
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
    ) -> Result<Option<AgentId>> {
        let agent = self
            .repository
            .find_by_name_and_version_for_tenant(tenant_id, name, version)
            .await
            .map_err(|e| anyhow::anyhow!("Repository error: {e}"))?;
        Ok(agent.map(|a| a.id))
    }

    async fn list_versions_for_tenant(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
    ) -> Result<Vec<crate::domain::repository::AgentVersion>> {
        self.repository
            .list_versions_for_tenant(tenant_id, agent_id)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to list agent versions: {e}"))
    }
}

#[cfg(test)]
mod tests {
    //! Phase 3 regression: AgentDeployed/AgentUpdated/AgentRemoved events
    //! must carry the actual owning `tenant_id` so downstream subscribers
    //! (Cortex discovery indexer in particular) cannot collapse every
    //! agent onto the consumer singleton.

    use super::*;
    use crate::domain::agent::{
        AgentManifest, AgentSpec, ImagePullPolicy, ManifestMetadata, RuntimeConfig, TaskConfig,
    };
    use crate::infrastructure::event_bus::DomainEvent;
    use crate::infrastructure::repositories::InMemoryAgentRepository;
    use crate::infrastructure::security_context::InMemorySecurityContextRepository;
    use std::collections::HashMap;

    fn manifest(name: &str, version: &str) -> AgentManifest {
        AgentManifest {
            api_version: "100monkeys.ai/v1".to_string(),
            kind: "Agent".to_string(),
            metadata: ManifestMetadata {
                name: name.to_string(),
                version: version.to_string(),
                description: None,
                labels: HashMap::new(),
                annotations: HashMap::new(),
            },
            spec: AgentSpec {
                runtime: RuntimeConfig {
                    language: Some("python".to_string()),
                    version: Some("3.11".to_string()),
                    image: None,
                    image_pull_policy: ImagePullPolicy::IfNotPresent,
                    isolation: "inherit".to_string(),
                    model: "default".to_string(),
                    temperature: None,
                },
                task: Some(TaskConfig {
                    instruction: Some("noop".to_string()),
                    prompt_template: None,
                    input_data: None,
                }),
                context: vec![],
                contexts: Vec::new(),
                execution: None,
                security: None,
                default_schedule: None,
                tools: vec![],
                env: HashMap::new(),
                volumes: vec![],
                advanced: None,
                input_schema: None,
                security_context: None,
                output_handler: None,
                program: None,
                profile: None,
            },
        }
    }

    fn make_service() -> (
        StandardAgentLifecycleService,
        Arc<crate::infrastructure::event_bus::EventBus>,
    ) {
        let repo = Arc::new(InMemoryAgentRepository::new());
        let bus = Arc::new(crate::infrastructure::event_bus::EventBus::new(64));
        let sec_repo = Arc::new(InMemorySecurityContextRepository::new());
        let svc = StandardAgentLifecycleService::new(repo, bus.clone(), sec_repo);
        (svc, bus)
    }

    #[tokio::test]
    async fn agent_deployed_event_carries_owning_tenant_id() {
        let (svc, bus) = make_service();
        let mut rx = bus.subscribe();

        let alice =
            TenantId::for_consumer_user("alice").expect("valid per-user tenant id for alice");

        let _id = svc
            .deploy_agent_for_tenant(
                &alice,
                manifest("alpha", "1.0.0"),
                false,
                AgentScope::Tenant,
                None,
            )
            .await
            .expect("deploy ok");

        let received = rx.recv().await.expect("event published");
        match received {
            DomainEvent::AgentLifecycle(AgentLifecycleEvent::AgentDeployed {
                tenant_id, ..
            }) => {
                assert_eq!(
                    tenant_id, alice,
                    "AgentDeployed must carry the owning tenant, not consumer()"
                );
                assert_ne!(tenant_id, TenantId::consumer());
            }
            other => panic!("expected AgentDeployed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn agent_updated_event_carries_owning_tenant_id() {
        let (svc, bus) = make_service();
        let mut rx = bus.subscribe();

        let alice =
            TenantId::for_consumer_user("alice").expect("valid per-user tenant id for alice");

        // Deploy v1
        let id = svc
            .deploy_agent_for_tenant(
                &alice,
                manifest("alpha", "1.0.0"),
                false,
                AgentScope::Tenant,
                None,
            )
            .await
            .expect("deploy v1 ok");
        // drain the deployed event
        let _ = rx.recv().await.expect("deploy event");

        // Update the row in place → publishes AgentUpdated. A versioned
        // re-deploy is a new row (AEGIS ADR-148) and publishes AgentDeployed.
        svc.update_agent_for_tenant(&alice, id, manifest("alpha", "1.1.0"))
            .await
            .expect("update to v2 ok");

        let received = rx.recv().await.expect("update event");
        match received {
            DomainEvent::AgentLifecycle(AgentLifecycleEvent::AgentUpdated {
                agent_id,
                tenant_id,
                old_version,
                new_version,
                ..
            }) => {
                assert_eq!(agent_id, id);
                assert_eq!(tenant_id, alice);
                assert_eq!(old_version, "1.0.0");
                assert_eq!(new_version, "1.1.0");
            }
            other => panic!("expected AgentUpdated, got {other:?}"),
        }
    }

    /// AEGIS ADR-005 O4: the shape of `delivery-itinerary-pdf-agent`
    /// (3b367333), a `/workspace` volume, with the tools given.
    fn delivery_itinerary(version: &str, tools: &str) -> AgentManifest {
        crate::infrastructure::agent_manifest_parser::AgentManifestParser::parse_yaml(&format!(
            r#"apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: delivery-itinerary-pdf-agent
  version: "{version}"
spec:
  runtime:
    language: python
    version: "3.11"
  task:
    instruction: Write the delivery itinerary PDF to /workspace/delivery_itinerary.pdf.
{tools}
  volumes:
    - name: workspace
      storage_class: persistent
      type: seaweedfs
      mount_path: /workspace
      access_mode: read-write
      size_limit: 1Gi
"#
        ))
        .expect("the delivery itinerary manifest parses")
    }

    const O4_SENTENCE: &str = "Agent 'delivery-itinerary-pdf-agent' is refused \
        (tool-requirement/no-tools): its instruction requires writing files or running commands \
        and it declares no \
        tools; it declares the read-write volume 'workspace' at /workspace; its instruction \
        names the workspace file /workspace/delivery_itinerary.pdf. Declare the tools it needs \
        in spec.tools (fs.write to write files, cmd.run to run commands).";

    #[tokio::test]
    async fn deploy_refuses_a_tool_less_work_agent_with_the_o4_sentence() {
        let (svc, _bus) = make_service();
        let alice =
            TenantId::for_consumer_user("alice").expect("valid per-user tenant id for alice");

        let err = svc
            .deploy_agent_for_tenant(
                &alice,
                delivery_itinerary("1.0.0", ""),
                false,
                AgentScope::Tenant,
                None,
            )
            .await
            .expect_err("deploy must refuse a tool-less agent whose instruction writes a file");
        assert_eq!(err.to_string(), O4_SENTENCE);
        assert_eq!(
            svc.lookup_agent_for_tenant(&alice, "delivery-itinerary-pdf-agent")
                .await
                .expect("lookup ok"),
            None,
            "a refused agent is not saved"
        );
    }

    #[tokio::test]
    async fn deploy_accepts_the_same_agent_once_it_declares_fs_write() {
        let (svc, _bus) = make_service();
        let alice =
            TenantId::for_consumer_user("alice").expect("valid per-user tenant id for alice");

        svc.deploy_agent_for_tenant(
            &alice,
            delivery_itinerary("1.0.0", "  tools:\n    - fs.write"),
            false,
            AgentScope::Tenant,
            None,
        )
        .await
        .expect("deploy accepts the agent once it declares fs.write");
    }

    #[tokio::test]
    async fn update_refuses_a_tool_less_work_agent_with_the_o4_sentence() {
        let (svc, _bus) = make_service();
        let alice =
            TenantId::for_consumer_user("alice").expect("valid per-user tenant id for alice");

        let id = svc
            .deploy_agent_for_tenant(
                &alice,
                delivery_itinerary("1.0.0", "  tools:\n    - fs.write"),
                false,
                AgentScope::Tenant,
                None,
            )
            .await
            .expect("deploy v1 ok");

        let err = svc
            .update_agent_for_tenant(&alice, id, delivery_itinerary("1.1.0", ""))
            .await
            .expect_err("update must refuse a tool-less agent whose instruction writes a file");
        assert_eq!(err.to_string(), O4_SENTENCE);
        let kept = svc.get_agent_for_tenant(&alice, id).await.expect("get ok");
        assert_eq!(
            kept.manifest.spec.tools,
            vec!["fs.write".to_string()],
            "a refused update leaves the deployed manifest in place"
        );
    }

    /// The shape of `mail-reply-drafter` 1.0.0 (execution `1c86c074`): a
    /// semantic judge of 180 s, no `iteration_timeout` (600 s), with the
    /// `max_retries` and `resources.timeout` given.
    fn mail_reply_drafter(version: &str, max_retries: u32, timeout: &str) -> AgentManifest {
        crate::infrastructure::agent_manifest_parser::AgentManifestParser::parse_yaml(&format!(
            r#"apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: mail-reply-drafter
  version: "{version}"
spec:
  runtime:
    language: python
    version: "3.11"
  task:
    instruction: Draft a reply to the email in the input.
  execution:
    mode: iterative
    max_retries: {max_retries}
    validation:
      - type: semantic
        judge_agent: email-draft-judge
        criteria: The reply answers every question the email asks.
        min_score: 0.7
        timeout_seconds: 180
  security:
    resources:
      timeout: "{timeout}"
"#
        ))
        .expect("the mail-reply-drafter manifest parses")
    }

    /// AEGIS ADR-141, Update of 2026-10-21, clause 12: 2 x (600 + 180) + 15
    /// + 30 = 1605 s.
    const TWO_TRIES_SENTENCE: &str = "Agent 'mail-reply-drafter' is refused \
        (execution-bound/two-tries): resources.timeout 900 s is under the 1605 s that two whole \
        tries need (iteration_timeout 600 s and its judges' 180 s each, the wait between them \
        and the start). Set resources.timeout to 1605s or more, or max_retries to 1.";

    /// Trigger (n): a bound of 900 s under three tries is refused on create
    /// with clause 12's sentence, and nothing is saved.
    #[tokio::test]
    async fn deploy_refuses_a_bound_under_two_tries_with_its_sentence() {
        let (svc, _bus) = make_service();
        let alice =
            TenantId::for_consumer_user("alice").expect("valid per-user tenant id for alice");

        let refused = svc
            .deploy_agent_for_tenant(
                &alice,
                mail_reply_drafter("1.0.0", 3, "900s"),
                false,
                AgentScope::Tenant,
                None,
            )
            .await;
        let mut complaints = Vec::new();
        match &refused {
            Err(e) if e.to_string() == TWO_TRIES_SENTENCE => {}
            other => complaints.push(format!(
                "create answered {other:?}, expected \"{TWO_TRIES_SENTENCE}\""
            )),
        }
        if svc
            .lookup_agent_for_tenant(&alice, "mail-reply-drafter")
            .await
            .expect("lookup ok")
            .is_some()
        {
            complaints.push("a refused agent was saved".to_string());
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// Trigger (n): the same bound is refused on update with the same
    /// sentence, and the deployed manifest stays in place.
    #[tokio::test]
    async fn update_refuses_a_bound_under_two_tries_with_its_sentence() {
        let (svc, _bus) = make_service();
        let alice =
            TenantId::for_consumer_user("alice").expect("valid per-user tenant id for alice");

        let id = svc
            .deploy_agent_for_tenant(
                &alice,
                mail_reply_drafter("1.0.0", 3, "1605s"),
                false,
                AgentScope::Tenant,
                None,
            )
            .await
            .expect("a bound of two whole tries is accepted");

        let refused = svc
            .update_agent_for_tenant(&alice, id, mail_reply_drafter("1.0.1", 3, "900s"))
            .await;
        let mut complaints = Vec::new();
        match &refused {
            Err(e) if e.to_string() == TWO_TRIES_SENTENCE => {}
            other => complaints.push(format!(
                "update answered {other:?}, expected \"{TWO_TRIES_SENTENCE}\""
            )),
        }
        let kept = svc.get_agent_for_tenant(&alice, id).await.expect("get ok");
        let timeout = kept
            .manifest
            .spec
            .security
            .as_ref()
            .and_then(|s| s.resources.timeout.clone());
        if timeout.as_deref() != Some("1605s") {
            complaints.push(format!(
                "a refused update changed the deployed bound to {timeout:?}"
            ));
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// ITEM-65 (AEGIS ADR-044 clause 2, ADR-045 clause 3): an invalid
    /// runtime shape is refused on create and on update with the
    /// RuntimeConfig sentence, and nothing is saved or changed.
    #[tokio::test]
    async fn deploy_and_update_refuse_an_invalid_runtime_shape() {
        let (svc, _bus) = make_service();
        let alice =
            TenantId::for_consumer_user("alice").expect("valid per-user tenant id for alice");
        let mut complaints = Vec::new();

        let mut both = manifest("shape-agent", "1.0.0");
        both.spec.runtime.image = Some("ghcr.io/org/agent:v1".to_string());
        match svc
            .deploy_agent_for_tenant(&alice, both, false, AgentScope::Tenant, None)
            .await
        {
            Err(e)
                if e.to_string()
                    .starts_with("spec.runtime: cannot specify both") => {}
            other => complaints.push(format!("create answered {other:?}")),
        }
        if svc
            .lookup_agent_for_tenant(&alice, "shape-agent")
            .await
            .expect("lookup ok")
            .is_some()
        {
            complaints.push("a refused agent was saved".to_string());
        }

        let id = svc
            .deploy_agent_for_tenant(
                &alice,
                manifest("shape-agent", "1.0.0"),
                true,
                AgentScope::Tenant,
                None,
            )
            .await
            .expect("a standard runtime is accepted");
        let mut unqualified = manifest("shape-agent", "1.0.1");
        unqualified.spec.runtime.language = None;
        unqualified.spec.runtime.version = None;
        unqualified.spec.runtime.image = Some("myimage:latest".to_string());
        match svc.update_agent_for_tenant(&alice, id, unqualified).await {
            Err(e)
                if e.to_string()
                    .starts_with("spec.runtime: image must be fully-qualified") => {}
            other => complaints.push(format!("update answered {other:?}")),
        }
        let kept = svc.get_agent_for_tenant(&alice, id).await.expect("get ok");
        if kept.manifest.metadata.version != "1.0.0" || kept.manifest.spec.runtime.image.is_some() {
            complaints.push(format!(
                "a refused update changed the deployed manifest to {:?}",
                kept.manifest.spec.runtime
            ));
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    fn declared_volume(
        volume_type: &str,
        config: serde_json::Value,
    ) -> crate::domain::agent::VolumeSpec {
        crate::domain::agent::VolumeSpec {
            name: "data".to_string(),
            storage_class: "persistent".to_string(),
            volume_type: volume_type.to_string(),
            provider: None,
            config: Some(config),
            mount_path: "/data".to_string(),
            access_mode: "read-write".to_string(),
            size_limit: "1Gi".to_string(),
            ttl_hours: None,
        }
    }

    /// zaru ITEM-1521: a tenant's hostPath or seal volume is refused on
    /// create and on update, at deploy rather than only when an execution
    /// mounts it, and nothing is saved or changed.
    #[tokio::test]
    async fn deploy_and_update_refuse_a_tenants_host_path_or_seal_volume() {
        let (svc, _bus) = make_service();
        let alice =
            TenantId::for_consumer_user("alice").expect("valid per-user tenant id for alice");
        let specs = [
            declared_volume("hostPath", serde_json::json!({ "path": "/aegis/volumes" })),
            declared_volume(
                "seal",
                serde_json::json!({
                    "node_id": "another-node",
                    "volume_id": "6f0c2a8e-3b1d-4c5e-9f7a-1b2c3d4e5f60",
                }),
            ),
        ];
        let mut complaints = Vec::new();

        for spec in &specs {
            let mut declaring = manifest("volume-agent", "1.0.0");
            declaring.spec.volumes = vec![spec.clone()];
            match svc
                .deploy_agent_for_tenant(&alice, declaring, false, AgentScope::Tenant, None)
                .await
            {
                Err(e) if e.to_string().contains("only the platform's own agents") => {}
                other => complaints.push(format!(
                    "create with a {} volume answered {other:?}",
                    spec.volume_type
                )),
            }
        }
        if svc
            .lookup_agent_for_tenant(&alice, "volume-agent")
            .await
            .expect("lookup ok")
            .is_some()
        {
            complaints.push("a refused agent was saved".to_string());
        }

        let id = svc
            .deploy_agent_for_tenant(
                &alice,
                manifest("volume-agent", "1.0.0"),
                true,
                AgentScope::Tenant,
                None,
            )
            .await
            .expect("an agent with no volume is deployed");
        for spec in &specs {
            let mut declaring = manifest("volume-agent", "1.0.1");
            declaring.spec.volumes = vec![spec.clone()];
            match svc.update_agent_for_tenant(&alice, id, declaring).await {
                Err(e) if e.to_string().contains("only the platform's own agents") => {}
                other => complaints.push(format!(
                    "update to a {} volume answered {other:?}",
                    spec.volume_type
                )),
            }
        }
        let kept = svc.get_agent_for_tenant(&alice, id).await.expect("get ok");
        if !kept.manifest.spec.volumes.is_empty() {
            complaints.push(format!(
                "a refused update changed the deployed volumes to {:?}",
                kept.manifest.spec.volumes
            ));
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// The platform's own agents keep their hostPath volumes at deploy
    /// (zaru ITEM-1521).
    #[tokio::test]
    async fn the_platform_deploys_an_agent_with_a_host_path_volume() {
        let (svc, _bus) = make_service();
        let mut declaring = manifest("platform-volume-agent", "1.0.0");
        // A read-write volume needs a tool that uses it (ADR-005 O4).
        declaring.spec.tools = vec!["fs.write".to_string()];
        declaring.spec.volumes = vec![declared_volume(
            "hostPath",
            serde_json::json!({ "path": "/platform/data" }),
        )];
        svc.deploy_agent_for_tenant(
            &TenantId::system(),
            declaring,
            false,
            AgentScope::Global,
            None,
        )
        .await
        .expect("the platform's own agent declares a hostPath volume");
    }

    /// Trigger (n): at 1605 s, and at `max_retries: 1` with 900 s, the agent
    /// is accepted on create and on update.
    #[tokio::test]
    async fn a_bound_of_two_whole_tries_or_one_try_is_accepted() {
        let (svc, _bus) = make_service();
        let alice =
            TenantId::for_consumer_user("alice").expect("valid per-user tenant id for alice");

        let id = svc
            .deploy_agent_for_tenant(
                &alice,
                mail_reply_drafter("1.0.0", 3, "1605s"),
                false,
                AgentScope::Tenant,
                None,
            )
            .await
            .expect("1605 s under three tries is accepted on create");
        svc.update_agent_for_tenant(&alice, id, mail_reply_drafter("1.0.1", 1, "900s"))
            .await
            .expect("900 s under one try is accepted on update");
        svc.deploy_agent_for_tenant(
            &alice,
            mail_reply_drafter("2.0.0", 1, "900s"),
            false,
            AgentScope::Tenant,
            None,
        )
        .await
        .expect("900 s under one try is accepted on create");
    }

    // ── The agent cap counts only a deploy that adds an active agent ────────
    //
    // AEGIS ADR-056's `max_agents` bounds a tenant's active agents. A deploy
    // that overwrites a row in place (the same name and version, `--force`)
    // or a row's update adds none, so neither is refused at the cap; a new
    // name, a tenant's new version (a new row, AEGIS ADR-148) and an archived
    // version deployed again each add one, and are refused there.

    struct FreeTiers;

    #[async_trait::async_trait]
    impl crate::application::person_tier::PersonTiers for FreeTiers {
        async fn tier_of(
            &self,
            _user_id: &str,
        ) -> Result<crate::domain::iam::ZaruTier, crate::application::person_tier::PersonTierError>
        {
            Ok(crate::domain::iam::ZaruTier::Free)
        }
    }

    /// A Free person's tenant (cap 5) holding `active` active agents named
    /// `a0`..; the service enforces the cap.
    async fn at_cap(
        active: usize,
    ) -> (
        StandardAgentLifecycleService,
        Arc<InMemoryAgentRepository>,
        TenantId,
        Vec<AgentId>,
    ) {
        use crate::application::tenant_quota::test_support::{
            mk_tenant, FakeBillingRepo, FakeTenantRepo,
        };
        let tenant = TenantId::for_consumer_user("66666666-2222-3333-4444-555555555555").unwrap();
        let repo = Arc::new(InMemoryAgentRepository::new());
        let bus = Arc::new(crate::infrastructure::event_bus::EventBus::new(64));
        let quota = Arc::new(TenantQuotaService::new(
            Arc::new(FakeTenantRepo::with_tenant(mk_tenant(&tenant))),
            Arc::new(FakeBillingRepo::default()),
            Arc::new(FreeTiers),
            repo.clone(),
            Arc::new(crate::infrastructure::repositories::InMemoryExecutionRepository::new()),
            bus.clone(),
        ));
        let svc = StandardAgentLifecycleService::new(
            repo.clone(),
            bus,
            Arc::new(InMemorySecurityContextRepository::new()),
        )
        .with_quota_service(quota);
        let mut ids = Vec::new();
        for i in 0..active {
            let id = svc
                .deploy_agent_for_tenant(
                    &tenant,
                    manifest(&format!("a{i}"), "1.0.0"),
                    false,
                    AgentScope::Tenant,
                    None,
                )
                .await
                .expect("under the cap");
            ids.push(id);
        }
        (svc, repo, tenant, ids)
    }

    fn refused_at_cap(result: Result<AgentId>) {
        let err = result.expect_err("refused at the cap");
        assert!(
            err.downcast_ref::<crate::domain::tenancy::PlanQuotaReached>()
                .is_some(),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_force_overwrite_at_the_cap_is_not_refused() {
        let (svc, repo, tenant, ids) = at_cap(5).await;
        let id = svc
            .deploy_agent_for_tenant(
                &tenant,
                manifest("a0", "1.0.0"),
                true,
                AgentScope::Tenant,
                None,
            )
            .await
            .expect("an overwrite adds no agent");
        assert_eq!(id, ids[0], "the row is overwritten in place");
        assert_eq!(repo.count_active(&tenant).await.unwrap(), 5);
    }

    #[tokio::test]
    async fn a_tenant_over_the_cap_can_still_overwrite_its_agents() {
        let (svc, repo, tenant, ids) = at_cap(5).await;
        // A sixth agent from before the cap was enforced.
        let mut extra = repo
            .find_by_id_for_tenant(&tenant, ids[0])
            .await
            .unwrap()
            .unwrap();
        extra.id = AgentId::new();
        extra.name = "legacy".to_string();
        extra.manifest.metadata.name = "legacy".to_string();
        repo.save_for_tenant(&tenant, &extra).await.unwrap();
        assert_eq!(repo.count_active(&tenant).await.unwrap(), 6);
        svc.deploy_agent_for_tenant(
            &tenant,
            manifest("legacy", "1.0.0"),
            true,
            AgentScope::Tenant,
            None,
        )
        .await
        .expect("an overwrite over the cap adds no agent");
    }

    #[tokio::test]
    async fn an_update_at_the_cap_is_not_refused() {
        let (svc, _repo, tenant, ids) = at_cap(5).await;
        svc.update_agent_for_tenant(&tenant, ids[1], manifest("a1", "1.0.1"))
            .await
            .expect("an update adds no agent");
    }

    #[tokio::test]
    async fn a_new_agent_at_the_cap_is_refused() {
        let (svc, repo, tenant, _) = at_cap(5).await;
        refused_at_cap(
            svc.deploy_agent_for_tenant(
                &tenant,
                manifest("new", "1.0.0"),
                false,
                AgentScope::Tenant,
                None,
            )
            .await,
        );
        assert_eq!(repo.count_active(&tenant).await.unwrap(), 5);
    }

    #[tokio::test]
    async fn a_new_version_at_the_cap_is_refused_because_it_is_a_new_row() {
        let (svc, repo, tenant, _) = at_cap(5).await;
        refused_at_cap(
            svc.deploy_agent_for_tenant(
                &tenant,
                manifest("a2", "2.0.0"),
                false,
                AgentScope::Tenant,
                None,
            )
            .await,
        );
        assert_eq!(repo.count_active(&tenant).await.unwrap(), 5);
    }

    #[tokio::test]
    async fn an_archived_version_deployed_again_at_the_cap_is_refused() {
        let (svc, repo, tenant, ids) = at_cap(5).await;
        let mut archived = repo
            .find_by_id_for_tenant(&tenant, ids[3])
            .await
            .unwrap()
            .unwrap();
        archived.archive();
        repo.save_for_tenant(&tenant, &archived).await.unwrap();
        // Back to the cap with another agent.
        svc.deploy_agent_for_tenant(
            &tenant,
            manifest("b", "1.0.0"),
            false,
            AgentScope::Tenant,
            None,
        )
        .await
        .expect("four active, one more fits");
        refused_at_cap(
            svc.deploy_agent_for_tenant(
                &tenant,
                manifest("a3", "1.0.0"),
                true,
                AgentScope::Tenant,
                None,
            )
            .await,
        );
        let still = repo
            .find_by_id_for_tenant(&tenant, ids[3])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(still.status, crate::domain::agent::AgentStatus::Archived);
    }

    #[tokio::test]
    async fn under_the_cap_a_new_agent_is_deployed() {
        let (svc, repo, tenant, _) = at_cap(4).await;
        svc.deploy_agent_for_tenant(
            &tenant,
            manifest("fifth", "1.0.0"),
            false,
            AgentScope::Tenant,
            None,
        )
        .await
        .expect("the fifth fits");
        assert_eq!(repo.count_active(&tenant).await.unwrap(), 5);
    }

    /// AEGIS security-audits/014: the service, its security context
    /// repository holding the named contexts.
    async fn service_with_contexts(names: &[&str]) -> StandardAgentLifecycleService {
        use crate::domain::security_context::{SecurityContext, SecurityContextMetadata};
        let sec_repo = Arc::new(InMemorySecurityContextRepository::new());
        for name in names {
            sec_repo
                .save(SecurityContext {
                    name: name.to_string(),
                    description: String::new(),
                    capabilities: vec![],
                    deny_list: vec![],
                    metadata: SecurityContextMetadata {
                        created_at: Utc::now(),
                        updated_at: Utc::now(),
                        version: 1,
                    },
                })
                .await
                .unwrap();
        }
        StandardAgentLifecycleService::new(
            Arc::new(InMemoryAgentRepository::new()),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(64)),
            sec_repo,
        )
    }

    fn manifest_in(context: &str) -> AgentManifest {
        let mut m = manifest("alpha", "1.0.0");
        m.spec.security_context = Some(context.to_string());
        m
    }

    fn identity(kind: IdentityKind) -> UserIdentity {
        UserIdentity {
            sub: "u-1".to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: kind,
        }
    }

    fn consumer() -> UserIdentity {
        identity(IdentityKind::ConsumerUser {
            zaru_tier: crate::domain::iam::ZaruTier::Enterprise,
            tenant_id: TenantId::for_consumer_user("alice").unwrap(),
        })
    }

    #[tokio::test]
    async fn a_consumer_registering_an_agent_in_the_tenant_context_is_refused() {
        let svc = service_with_contexts(&["aegis-tenant-user"]).await;
        let alice = TenantId::for_consumer_user("alice").unwrap();
        let err = svc
            .deploy_agent_for_tenant(
                &alice,
                manifest_in("aegis-tenant-user"),
                false,
                AgentScope::Tenant,
                Some(&consumer()),
            )
            .await
            .expect_err("a consumer may not name the tenant users' context");
        assert!(
            err.to_string().contains("aegis-tenant-user"),
            "refusal: {err}"
        );
        assert_eq!(
            svc.lookup_agent_for_tenant(&alice, "alpha").await.unwrap(),
            None,
            "a refused agent is not saved"
        );
    }

    #[tokio::test]
    async fn a_tenant_user_registers_an_agent_in_the_tenant_context() {
        let svc = service_with_contexts(&["aegis-tenant-user"]).await;
        let acme = TenantId::new("acme".to_string()).unwrap();
        svc.deploy_agent_for_tenant(
            &acme,
            manifest_in("aegis-tenant-user"),
            false,
            AgentScope::Tenant,
            Some(&identity(IdentityKind::TenantUser {
                tenant_slug: "acme".to_string(),
            })),
        )
        .await
        .expect("a tenant user may name its own context");
    }

    /// Guard: the aegis-system-* refusal is unchanged.
    #[tokio::test]
    async fn a_consumer_registering_an_agent_in_a_system_context_is_still_refused() {
        let svc = service_with_contexts(&["aegis-system-agent-runtime"]).await;
        let alice = TenantId::for_consumer_user("alice").unwrap();
        let err = svc
            .deploy_agent_for_tenant(
                &alice,
                manifest_in("aegis-system-agent-runtime"),
                false,
                AgentScope::Tenant,
                Some(&consumer()),
            )
            .await
            .expect_err("a consumer may not name a system context");
        assert_eq!(
            err.to_string(),
            "Forbidden: only platform operators may register agents \
             with an aegis-system-* security context"
        );
    }

    /// Regression (ITEM-1472, ADR-102): `update_agent_for_tenant`, reached by
    /// `PATCH /v1/agents/:id` and `aegis.agent.update`, ran neither the
    /// system-context gate nor the existence check, so a consumer could set
    /// `aegis-system-operator` on its own agent.
    #[tokio::test]
    async fn a_consumer_updating_its_agent_into_a_system_context_is_refused() {
        let svc = service_with_contexts(&["aegis-system-operator"]).await;
        let alice = TenantId::for_consumer_user("alice").unwrap();
        let id = svc
            .deploy_agent_for_tenant(
                &alice,
                manifest("alpha", "1.0.0"),
                false,
                AgentScope::Tenant,
                Some(&consumer()),
            )
            .await
            .expect("a plain agent deploys");
        let err = svc
            .update_agent_for_tenant(&alice, id, manifest_in("aegis-system-operator"))
            .await
            .expect_err("a consumer's update may not name a system context");
        assert!(err.to_string().contains("aegis-system-*"), "refusal: {err}");
        let stored = svc.get_agent_for_tenant(&alice, id).await.unwrap();
        assert_eq!(
            stored.manifest.spec.security_context, None,
            "a refused update leaves the agent's context as it was"
        );
    }

    #[tokio::test]
    async fn updating_an_agent_into_an_unknown_context_is_refused() {
        let svc = service_with_contexts(&[]).await;
        let alice = TenantId::for_consumer_user("alice").unwrap();
        let id = svc
            .deploy_agent_for_tenant(
                &alice,
                manifest("alpha", "1.0.0"),
                false,
                AgentScope::Tenant,
                Some(&consumer()),
            )
            .await
            .expect("a plain agent deploys");
        let err = svc
            .update_agent_for_tenant(&alice, id, manifest_in("no-such-context"))
            .await
            .expect_err("an unknown context is refused on update as on deploy");
        assert!(
            err.to_string().contains("Unknown security context"),
            "refusal: {err}"
        );
    }

    /// ITEM-1472 (AEGIS ADR-102 D3): a deploy with no caller identity is
    /// refused an `aegis-system-*` context; a missing identity is never
    /// admitted to one.
    #[tokio::test]
    async fn a_deploy_with_no_caller_identity_naming_a_system_context_is_refused() {
        let svc = service_with_contexts(&["aegis-system-operator"]).await;
        let alice = TenantId::for_consumer_user("alice").unwrap();
        let err = svc
            .deploy_agent_for_tenant(
                &alice,
                manifest_in("aegis-system-operator"),
                false,
                AgentScope::Tenant,
                None,
            )
            .await
            .expect_err("a deploy with no caller may not name a system context");
        assert_eq!(
            err.to_string(),
            "Forbidden: only platform operators may register agents \
             with an aegis-system-* security context"
        );
        assert_eq!(
            svc.lookup_agent_for_tenant(&alice, "alpha").await.unwrap(),
            None,
            "a refused agent is not saved"
        );
    }

    /// ITEM-1472 (AEGIS ADR-102 D3, "checked first"): a context the registry
    /// does not hold is refused as unknown before the caller is judged, so a
    /// consumer naming an unregistered `aegis-system-*` name is told it is
    /// unknown, not forbidden.
    #[tokio::test]
    async fn an_unregistered_system_context_is_refused_as_unknown_first() {
        let svc = service_with_contexts(&[]).await;
        let alice = TenantId::for_consumer_user("alice").unwrap();
        let err = svc
            .deploy_agent_for_tenant(
                &alice,
                manifest_in("aegis-system-unregistered"),
                false,
                AgentScope::Tenant,
                Some(&consumer()),
            )
            .await
            .expect_err("an unregistered context is refused");
        assert_eq!(
            err.to_string(),
            "Unknown security context: 'aegis-system-unregistered'"
        );
    }

    /// ITEM-1472: the gate `aegis.agent.create` now applies to the dispatch's
    /// identity admits only operators and service accounts to a system context.
    #[test]
    fn the_system_context_gate_admits_only_operators_and_service_accounts() {
        let refused = [
            consumer().identity_kind,
            IdentityKind::TenantUser {
                tenant_slug: "acme".to_string(),
            },
        ];
        for kind in &refused {
            assert!(
                refuse_system_context_unless_platform("aegis-system-operator", kind).is_err(),
                "{kind:?} must not name a system context"
            );
            refuse_system_context_unless_platform("zaru-free", kind)
                .expect("a non-system context is not this gate's");
        }
        for kind in [
            IdentityKind::Operator {
                aegis_role: crate::domain::iam::AegisRole::Admin,
            },
            IdentityKind::ServiceAccount {
                client_id: "aegis-temporal-worker".to_string(),
            },
        ] {
            refuse_system_context_unless_platform("aegis-system-operator", &kind)
                .expect("operators and service accounts may");
        }
    }

    /// AEGIS ADR-102 D3 with DEC-97 c4 / DEC-73 c14 (aa ITEM-260): naming an
    /// `aegis-system-*` context is a platform write, so an `aegis:readonly`
    /// operator is refused it, by the gate and by a deploy; `aegis:operator`
    /// and `aegis:admin` still may.
    #[tokio::test]
    async fn an_aegis_readonly_operator_names_no_system_context() {
        use crate::domain::iam::AegisRole;
        let readonly = IdentityKind::Operator {
            aegis_role: AegisRole::Readonly,
        };
        assert!(
            refuse_system_context_unless_platform("aegis-system-operator", &readonly).is_err(),
            "a readonly operator named a system context"
        );
        refuse_system_context_unless_platform("zaru-free", &readonly)
            .expect("a non-system context is not this gate's");
        for role in [AegisRole::Admin, AegisRole::Operator] {
            refuse_system_context_unless_platform(
                "aegis-system-operator",
                &IdentityKind::Operator { aegis_role: role },
            )
            .expect("an operator or an admin may");
        }

        let svc = service_with_contexts(&["aegis-system-agent-runtime"]).await;
        let err = svc
            .deploy_agent_for_tenant(
                &TenantId::system(),
                manifest_in("aegis-system-agent-runtime"),
                false,
                AgentScope::Tenant,
                Some(&identity(readonly)),
            )
            .await
            .expect_err("a readonly operator deployed into a system context");
        assert!(err.to_string().starts_with("Forbidden"), "{err}");
    }

    /// ITEM-178: a tenant may not register an agent under a built-in's name
    /// (a global row of the system tenant), by a deploy or by an update that
    /// renames, so no by-name lookup of a built-in in a tenant can be
    /// shadowed by a tenant's row: in a team, a Member's `goal-judge` would
    /// judge another member's goals and run as them. The system tenant still
    /// deploys the built-in's new version, and other names deploy.
    #[tokio::test]
    async fn a_tenant_may_not_register_an_agent_under_a_built_in_name() {
        const SENTENCE: &str = "'goal-judge' is the name of a built-in agent";
        let (svc, _bus) = make_service();
        let builtin = svc
            .deploy_agent_for_tenant(
                &TenantId::system(),
                manifest("goal-judge", "1.0.0"),
                false,
                AgentScope::Global,
                None,
            )
            .await
            .expect("the system tenant deploys the built-in");
        let team = TenantId::new("acme".to_string()).unwrap();

        let err = svc
            .deploy_agent_for_tenant(
                &team,
                manifest("goal-judge", "9.9.9"),
                false,
                AgentScope::Tenant,
                None,
            )
            .await
            .expect_err("a tenant agent named goal-judge is refused");
        println!("ITEM-178 deploy refusal: {err}");
        assert!(
            err.downcast_ref::<crate::domain::agent::ManifestRefusal>()
                .is_some(),
            "refused as a manifest the caller may not register (422): {err}"
        );
        assert!(err.to_string().contains(SENTENCE), "{err}");
        assert_eq!(
            svc.lookup_agent_for_tenant(&team, "goal-judge")
                .await
                .unwrap(),
            None,
            "no tenant row was saved"
        );
        assert_eq!(
            svc.lookup_agent_visible_for_tenant(&team, "goal-judge")
                .await
                .unwrap(),
            Some(builtin),
            "the tenant still sees the built-in"
        );

        let own = svc
            .deploy_agent_for_tenant(
                &team,
                manifest("alpha", "1.0.0"),
                false,
                AgentScope::Tenant,
                None,
            )
            .await
            .expect("another name deploys");
        let err = svc
            .update_agent_for_tenant(&team, own, manifest("goal-judge", "1.0.1"))
            .await
            .expect_err("renaming a tenant's agent to goal-judge is refused");
        assert!(err.to_string().contains(SENTENCE), "{err}");

        svc.deploy_agent_for_tenant(
            &TenantId::system(),
            manifest("goal-judge", "1.1.0"),
            false,
            AgentScope::Global,
            None,
        )
        .await
        .expect("the built-in's new version deploys in the system tenant");
    }
}

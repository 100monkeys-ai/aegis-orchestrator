// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Register Workflow Use Case
//!
//! Application service for registering new workflows with the Temporal engine.
//!
//! # DDD Pattern: Application Service
//!
//! - **Layer:** Application
//! - **Responsibility:** Orchestrate registration of workflow definitions
//! - **Collaborators:**
//!   - Domain: Workflow aggregate (validation)
//!   - Infrastructure: WorkflowParser, WorkflowRepository, TemporalClient, EventBus
//!
//! # Flow
//!
//! 1. Accept YAML manifest as input
//! 2. Parse via WorkflowParser → get Workflow domain aggregate
//! 3. Validate via Workflow invariants (no gaps, all transitions valid)
//! 4. Map via TemporalWorkflowMapper → TemporalWorkflowDefinition (JSON)
//! 5. Register with Temporal via TemporalClient (HTTP POST to TypeScript worker)
//! 6. Persist workflow to WorkflowRepository (PostgreSQL)
//! 7. Publish DomainEvent::WorkflowRegistered
//! 8. Return workflow_id and registration status
//!
//! # Error Handling
//!
//! Returns anyhow::Error with context:
//! - ParseError: Invalid YAML or manifest structure
//! - ValidationError: Workflow invariants violated (missing states, circular references)
//! - RegistrationError: Temporal server unavailable or registration failed
//! - PersistenceError: Database save failed
//!
//! # Architecture
//!
//! - **Layer:** Application Layer
//! - **Purpose:** Implements internal responsibilities for register workflow

use crate::application::agent::AgentLifecycleService;
use crate::application::ports::WorkflowEnginePort;
use crate::application::stimulus_router::{
    EphemeralRefusal, EphemeralVersion, EphemeralWorkflowVersions,
};
use crate::application::temporal_mapper::DEFAULT_WORKFLOW_VERSION;
use crate::domain::agent::AgentId;
use crate::domain::execution_token::no_tree_warning;
use crate::domain::iam::UserIdentity;
use crate::domain::repository::{EphemeralWorkflowVersion, WorkflowRepository};
use crate::domain::runtime_registry::StandardRuntimeRegistry;
use crate::domain::tenant::TenantId;
use crate::domain::vision::{ImageGenerationModels, NO_IMAGE_GENERATION_MODEL};
use crate::domain::workflow::{check_registration_consent, RegistrationConsent};
use crate::domain::workflow::{ActionNeed, StateKind, Workflow, WorkflowId, WorkflowScope};
use crate::infrastructure::event_bus::EventBus;
use crate::infrastructure::workflow_parser::WorkflowParser;
use anyhow::{Context, Result};
use async_trait::async_trait;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use tracing::info;

/// Registered workflow response
#[derive(Debug, Clone, serde::Serialize)]
pub struct RegisteredWorkflow {
    pub workflow_id: String,
    pub name: String,
    pub version: String,
    pub status: String,
    pub registered_at: chrono::DateTime<chrono::Utc>,
    /// What its person should know of a workflow that is registered all the
    /// same, one sentence each.
    pub warnings: Vec<String>,
}

/// Register Workflow Use Case
#[async_trait]
pub trait RegisterWorkflowUseCase: Send + Sync {
    async fn register_workflow_for_tenant(
        &self,
        tenant_id: &TenantId,
        yaml_manifest: &str,
        force: bool,
        scope: WorkflowScope,
        consent: &RegistrationConsent,
    ) -> Result<RegisteredWorkflow>;

    /// Register a new workflow from YAML manifest
    ///
    /// # Arguments
    ///
    /// * `yaml_manifest` - Complete workflow manifest in YAML format
    ///
    /// # Returns
    ///
    /// Registered workflow metadata on success
    ///
    /// # Errors
    ///
    /// - Parse errors: Invalid YAML
    /// - Validation errors: Workflow invariants violated
    /// - Registration errors: Temporal server unavailable
    /// - Persistence errors: Database save failed
    /// - Version error: Workflow same name + version already exists and `force = false`
    async fn register_workflow(
        &self,
        yaml_manifest: &str,
        force: bool,
    ) -> Result<RegisteredWorkflow> {
        self.register_workflow_for_tenant(
            &TenantId::consumer(),
            yaml_manifest,
            force,
            WorkflowScope::Tenant,
            &RegistrationConsent::default(),
        )
        .await
    }
}

/// The definition a workflow run starts on (zaru ITEM-2063).
///
/// The temporal worker asks for it at the start of each run, and it is made
/// from the stored workflow record then. Nothing keeps a second copy of the
/// record, so a run never starts on a text the record no longer says.
#[async_trait]
pub trait RunnableWorkflowDefinitions: Send + Sync {
    /// The worker's definition of the workflow `workflow_id` as a run of
    /// `tenant_id` sees it: the tenant's own workflow or a global one, named
    /// or ephemeral. `None` when the tenant sees no such workflow.
    async fn runnable_definition(
        &self,
        tenant_id: &TenantId,
        workflow_id: WorkflowId,
    ) -> Result<Option<crate::application::temporal_mapper::TemporalWorkflowDefinition>>;
}

/// Standard implementation of RegisterWorkflowUseCase
pub struct StandardRegisterWorkflowUseCase {
    workflow_repository: Arc<dyn WorkflowRepository>,
    workflow_engine: Arc<tokio::sync::RwLock<Option<Arc<dyn WorkflowEnginePort>>>>,
    event_bus: Arc<EventBus>,
    /// Agent lifecycle service used to resolve agent name references to UUIDs at
    /// workflow deploy time, ensuring execution-time failures are surfaced early.
    agent_service: Arc<dyn AgentLifecycleService>,
    /// The runtime registry a model step's `model:` image resolves through
    /// (ADR-143 M3). Without one, a model step is refused.
    runtime_registry: Option<Arc<StandardRuntimeRegistry>>,
    /// The node's image generation models, which an `image_generate` action
    /// needs (ADR-143 I5). Without them, such a workflow is refused.
    image_generation: Option<Arc<dyn ImageGenerationModels>>,
    /// The remote server the runs' trees live on, by its own name.
    tree_server: Option<String>,
}

impl StandardRegisterWorkflowUseCase {
    /// Name the remote server the runs' trees live on (`spec.trees.server`),
    /// so that a workflow calling it with no tree is warned of.
    pub fn with_tree_server(mut self, server: Option<String>) -> Self {
        self.tree_server = server;
        self
    }

    /// Attach the runtime registry that resolves model steps' images.
    pub fn with_runtime_registry(mut self, registry: Arc<StandardRuntimeRegistry>) -> Self {
        self.runtime_registry = Some(registry);
        self
    }

    /// Attach the node's image generation models, which a workflow's
    /// `image_generate` action needs.
    pub fn with_image_generation(mut self, models: Arc<dyn ImageGenerationModels>) -> Self {
        self.image_generation = Some(models);
        self
    }

    pub fn new(
        workflow_repository: Arc<dyn WorkflowRepository>,
        workflow_engine: Arc<tokio::sync::RwLock<Option<Arc<dyn WorkflowEnginePort>>>>,
        event_bus: Arc<EventBus>,
        agent_service: Arc<dyn AgentLifecycleService>,
    ) -> Self {
        Self {
            workflow_repository,
            workflow_engine,
            event_bus,
            agent_service,
            runtime_registry: None,
            image_generation: None,
            tree_server: None,
        }
    }
}

impl StandardRegisterWorkflowUseCase {
    /// The agent id of the judge `reference` names, by its agent id or its
    /// name, among the agents `tenant_id` sees; `None` when it names none.
    /// A read that fails is an error, never `None`: the judge may be there.
    async fn resolve_judge(
        &self,
        tenant_id: &TenantId,
        reference: &str,
    ) -> Result<Option<AgentId>> {
        if let Ok(id) = uuid::Uuid::parse_str(reference) {
            let id = AgentId(id);
            return Ok(self
                .agent_service
                .find_agent_visible(tenant_id, id)
                .await?
                .map(|_| id));
        }
        self.agent_service
            .lookup_agent_visible_for_tenant(tenant_id, reference)
            .await
    }
}

/// A store read during registration failed: the manifest may be sound, so
/// an inline spec is told the registry was unavailable, never that it is
/// invalid. Shown as the sentence it carries.
#[derive(Debug)]
pub struct RegistryReadFailed(pub String);

impl std::fmt::Display for RegistryReadFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl StandardRegisterWorkflowUseCase {
    /// Every registration-time check of a parsed manifest, the named route's
    /// and an inline spec's alike (AEGIS ADR-173 D3).
    fn check_manifest(&self, workflow: &mut Workflow, consent: &RegistrationConsent) -> Result<()> {
        // Registering a version that runs calls `unattended` is the consent
        // to them, by the tenant's authority and with each warning
        // acknowledged (AEGIS ADR-164, Update of 2026-12-16, item 3).
        check_registration_consent(workflow, consent)?;

        // aegis-architecture ITEM-229: a schema that references anything
        // outside itself is refused when it is registered, never stored or
        // sent to the worker.
        // So is one whose check would take too much work (ITEM-534).
        if let Some(refusal) = workflow.metadata.input_schema.as_ref().and_then(|schema| {
            crate::domain::schema_reference::schema_refusal("metadata.input_schema", schema)
        }) {
            anyhow::bail!("{refusal}");
        }

        // A model step's `model:<class>/<name>` image becomes the registry's
        // pinned image before anything is stored or sent to the worker, so
        // the step container and its ContainerRunStarted event name the
        // digest that runs (ADR-143 M3, M7).
        workflow
            .resolve_model_images(self.runtime_registry.as_deref())
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        // An action that needs an image generation model registers only on
        // a node that has one (ADR-143 I5). The manifest cannot say what the
        // node holds, so this is the registration's check, not the parse's.
        let needs_image_model = workflow.spec.states.values().any(|state| {
            matches!(
                &state.kind,
                StateKind::Action { action, .. }
                    if action.needs() == ActionNeed::ImageGenerationModel
            )
        });
        let has_image_model = self
            .image_generation
            .as_ref()
            .is_some_and(|models| !models.image_generation_aliases().is_empty());
        if needs_image_model && !has_image_model {
            anyhow::bail!("{NO_IMAGE_GENERATION_MODEL}");
        }

        // Validate max_total_transitions ceiling
        if let Some(max_tt) = workflow.spec.max_total_transitions {
            if !(1..=100).contains(&max_tt) {
                anyhow::bail!("max_total_transitions must be between 1 and 100, got {max_tt}");
            }
        }

        // Validate per-state max_state_visits ceiling
        for (state_name, state) in &workflow.spec.states {
            if let Some(max_sv) = state.max_state_visits {
                if !(1..=20).contains(&max_sv) {
                    anyhow::bail!(
                        "max_state_visits for state '{state_name}' must be between 1 and 20, got {max_sv}"
                    );
                }
            }
        }
        Ok(())
    }

    /// Every judge reference, resolved to its agent id before the workflow
    /// is mapped or registered. A judge is named by its name or by its agent
    /// id; the worker is given the id, the only form ValidateWithJudges
    /// takes (AEGIS security-audits/015 §7). This fails deterministically
    /// instead of surfacing a runtime "judge agent not found" error later.
    async fn resolve_judges(
        &self,
        tenant_id: &TenantId,
        workflow: &Workflow,
    ) -> Result<HashMap<String, AgentId>> {
        let workflow_name = &workflow.metadata.name;
        let judge_references = workflow.referenced_judge_agents();
        let mut judge_ids: HashMap<String, AgentId> = HashMap::new();
        if judge_references.is_empty() {
            return Ok(judge_ids);
        }
        let mut missing_judges = Vec::new();
        for judge_ref in judge_references {
            let judge_id = self
                .resolve_judge(tenant_id, &judge_ref)
                .await
                .with_context(|| {
                    RegistryReadFailed(format!(
                        "Failed to resolve judge agent '{judge_ref}' in workflow '{workflow_name}'"
                    ))
                })?;
            match judge_id {
                Some(id) => {
                    judge_ids.insert(judge_ref, id);
                }
                None => missing_judges.push(judge_ref),
            }
        }
        if !missing_judges.is_empty() {
            anyhow::bail!(
                "Workflow '{workflow_name}' references missing judge agents: {}",
                missing_judges.join(", ")
            );
        }
        Ok(judge_ids)
    }

    /// The worker's definition of `workflow`, through the anti-corruption
    /// layer, with every agent, judge and pre-execution validator named by
    /// its agent id.
    async fn temporal_definition(
        &self,
        tenant_id: &TenantId,
        workflow: &Workflow,
        judge_ids: &HashMap<String, AgentId>,
    ) -> Result<crate::application::temporal_mapper::TemporalWorkflowDefinition> {
        let mut temporal_definition =
            crate::application::temporal_mapper::TemporalWorkflowMapper::to_temporal_definition(
                workflow, tenant_id,
            )
            .context("Failed to map workflow to Temporal definition")?;

        // AEGIS ITEM-93 (ADR-076): a Subworkflow names a child the parent's
        // scope sees: under a tenant parent the tenant's own workflow or a
        // global one, under a global parent a global one only. A child named
        // by its name is the newest active version of it, and the worker, who
        // loads a child by its id, is given that id, as it is an agent's
        // (ADR-065). A template is resolved at run time, where the worker
        // loads the child within the run's tenant.
        for (state_name, state) in temporal_definition.states.iter_mut() {
            if state.kind != "Subworkflow" {
                continue;
            }
            let Some(child) = state.subworkflow_id.clone() else {
                continue;
            };
            if child.contains("{{") {
                continue;
            }
            let repository = &self.workflow_repository;
            let is_global = workflow.scope == WorkflowScope::Global;
            let visible = match WorkflowId::from_string(&child) {
                Ok(id) if is_global => {
                    repository
                        .find_by_id_for_tenant(&TenantId::system(), id)
                        .await
                }
                Ok(id) => repository.find_by_id_visible(tenant_id, id).await,
                Err(_) if is_global => {
                    repository
                        .find_by_name_for_tenant(&TenantId::system(), &child)
                        .await
                }
                Err(_) => repository.find_by_name_visible(tenant_id, &child).await,
            }
            .with_context(|| {
                RegistryReadFailed(format!(
                    "Failed to resolve subworkflow '{child}' in state '{state_name}'"
                ))
            })?;
            let Some(visible) = visible else {
                anyhow::bail!(
                    "Subworkflow '{child}' referenced in state '{state_name}' not found; \
                     register the child workflow before this one"
                );
            };
            state.subworkflow_id = Some(visible.id.to_string());
        }

        // Agent name references become UUIDs in all Agent states. Workflow
        // YAML references agents by human-readable name (e.g. `agent:
        // coder`); the Temporal worker and gRPC ExecuteAgent handler require
        // a UUID. Resolving at deploy time gives a clear error message rather
        // than a silent runtime failure.
        for (state_name, state) in temporal_definition.states.iter_mut() {
            if state.kind == "Agent" {
                if let Some(ref name) = state.agent.clone() {
                    // Skip Handlebars template expressions — resolved at execution time
                    if name.contains("{{") {
                        continue;
                    }
                    if uuid::Uuid::parse_str(name).is_err() {
                        let agent_id = self
                            .agent_service
                            .lookup_agent_visible_for_tenant(tenant_id, name)
                            .await
                            .with_context(|| {
                                RegistryReadFailed(format!(
                                    "Failed to resolve agent '{name}' in state '{state_name}'"
                                ))
                            })?
                            .ok_or_else(|| {
                                anyhow::anyhow!(
                                    "Agent '{name}' referenced in state '{state_name}' not found; \
                                     deploy the agent before registering this workflow"
                                )
                            })?;
                        state.agent = Some(agent_id.0.to_string());
                    }
                }
            }
        }

        // Every judge, and every pre-execution validator, which the worker
        // also runs through ValidateWithJudges, reaches the worker as its
        // agent id.
        for state in temporal_definition.states.values_mut() {
            if let Some(validator) = state.pre_execution_validator.as_mut() {
                if let Some(id) = judge_ids.get(validator.as_str()) {
                    *validator = id.0.to_string();
                }
            }
            for judge in state
                .judges
                .iter_mut()
                .flatten()
                .chain(state.judges_for_parallel.iter_mut().flatten())
            {
                if let Some(id) = judge_ids.get(&judge.agent_id) {
                    judge.agent_id = id.0.to_string();
                }
            }
        }
        Ok(temporal_definition)
    }

    /// The workflow engine, once connected.
    async fn engine(&self) -> Result<Arc<dyn WorkflowEnginePort>> {
        let lock = self.workflow_engine.read().await;
        lock.clone()
            .ok_or_else(|| anyhow::anyhow!("Workflow engine not connected yet"))
    }

    /// Register the stored ephemeral version `workflow` with the temporal
    /// worker, under the id it is stored with.
    async fn give_worker(
        &self,
        tenant_id: &TenantId,
        workflow: &Workflow,
    ) -> std::result::Result<(), EphemeralRefusal> {
        let refused = |e: anyhow::Error| match e.downcast_ref::<RegistryReadFailed>() {
            Some(_) => EphemeralRefusal::Unavailable(format!("{e:#}")),
            None => EphemeralRefusal::Invalid(e.to_string()),
        };
        let judge_ids = self
            .resolve_judges(tenant_id, workflow)
            .await
            .map_err(refused)?;
        let definition = self
            .temporal_definition(tenant_id, workflow, &judge_ids)
            .await
            .map_err(refused)?;
        self.engine()
            .await
            .map_err(|e| EphemeralRefusal::Unavailable(e.to_string()))?
            .register_workflow(&definition)
            .await
            .map_err(EphemeralRefusal::from_worker)
    }
}

#[async_trait]
impl RegisterWorkflowUseCase for StandardRegisterWorkflowUseCase {
    async fn register_workflow_for_tenant(
        &self,
        tenant_id: &TenantId,
        yaml_manifest: &str,
        force: bool,
        scope: WorkflowScope,
        consent: &RegistrationConsent,
    ) -> Result<RegisteredWorkflow> {
        info!("Registering workflow from manifest (force={force})");

        // Step 1: Parse YAML → Workflow domain aggregate
        let mut workflow = WorkflowParser::parse_yaml(yaml_manifest)
            .map_err(|e| anyhow::anyhow!("Failed to parse workflow YAML manifest: {e}"))?;
        // Read from the manifest as written, as the warnings are: the check
        // below refuses unless the consent acknowledged every one of them.
        let acknowledged_open_secrets = workflow.open_secret_variables();
        self.check_manifest(&mut workflow, consent)?;

        // Set scope and tenant_id on the aggregate before any persistence or
        // serialization. The caller supplies the authoritative scope; the parsed
        // YAML default (Tenant / zaru-consumer) must never leak into domain_json.
        workflow.scope = scope;
        workflow.tenant_id = tenant_id.clone();
        let workflow_name = workflow.metadata.name.clone();
        let workflow_version = workflow
            .metadata
            .version
            .clone()
            .unwrap_or_else(|| DEFAULT_WORKFLOW_VERSION.to_string());

        // AEGIS ADR-173 D5: a name an inline spec's ephemeral versions use
        // is never a registered workflow's.
        if self
            .workflow_repository
            .ephemeral_name_exists(tenant_id, &workflow_name)
            .await?
        {
            anyhow::bail!(
                "The name '{workflow_name}' belongs to an inline spec's ephemeral versions; a registered workflow cannot take it."
            );
        }

        let judge_ids = self.resolve_judges(tenant_id, &workflow).await?;

        // Check for existing version if force=false
        let already_exists = || {
            anyhow::anyhow!(
                "Workflow '{workflow_name}' with version '{workflow_version}' already exists. Create a new version or use 'force' to overwrite."
            )
        };
        let mut keeps_its_id = false;
        if let Some(existing) = self
            .workflow_repository
            .find_by_name_for_tenant(tenant_id, &workflow_name)
            .await?
        {
            if existing.metadata.version == workflow.metadata.version {
                if !force {
                    return Err(already_exists());
                }

                // Force-overwrites keep the original workflow identity stable so
                // downstream persistence and execution references stay aligned.
                // AEGIS ITEM-198: only the tenant's own workflow is overwritten.
                // `find_by_name_for_tenant` answers a global workflow of the name
                // when the tenant has none; taking its id would have the worker
                // write this tenant's definition over the global one. A fresh id
                // makes the tenant's workflow shadow it (ADR-076, DEC-76 clause 2).
                if existing.tenant_id == *tenant_id {
                    workflow.id = existing.id;
                    keeps_its_id = true;
                }
            }
        }

        // The worker holds one id per version, and it is given a version
        // before core stores it. When an earlier try ended between the two,
        // or the version is an older one, the worker already holds it: it is
        // registered under that id, since the worker refuses any other.
        if !keeps_its_id {
            if let Some(held) = self
                .workflow_repository
                .definition_id_held(
                    tenant_id,
                    &workflow_name,
                    &workflow_version,
                    &workflow.scope,
                )
                .await?
            {
                if !force
                    && self
                        .workflow_repository
                        .find_by_id_for_tenant(tenant_id, held)
                        .await?
                        .is_some()
                {
                    return Err(already_exists());
                }
                workflow.id = held;
            }
        }

        let workflow_id = workflow.id.to_string();

        // Step 2: Map to Temporal definition via anti-corruption layer
        let temporal_definition = self
            .temporal_definition(tenant_id, &workflow, &judge_ids)
            .await?;

        // Step 3: Register with Temporal via HTTP to TypeScript worker
        self.engine()
            .await?
            .register_workflow(&temporal_definition)
            .await
            .map_err(|e| {
                // The platform's own fault is told in its own sentence.
                if e.is::<crate::application::ports::WorkflowWorkerUnavailable>() {
                    e
                } else {
                    e.context("Failed to register workflow with Temporal server")
                }
            })?;

        // Step 4: Persist workflow to repository
        self.workflow_repository
            .save_registered_for_tenant(tenant_id, &workflow, &acknowledged_open_secrets)
            .await
            .context("Failed to persist workflow to repository")?;

        // Step 4b (AEGIS ADR-148, A9): a built-in name keeps one live row,
        // the version saved last. Every older global row of the name is
        // archived, never deleted, so it stays readable with its versions and
        // executions. A tenant's older versions are left active.
        if workflow.scope == WorkflowScope::Global {
            self.workflow_repository
                .archive_superseded_global(&workflow_name, &workflow_version)
                .await
                .context("Failed to archive the older global versions of the workflow")?;
        }

        // Step 5: Publish domain event
        self.event_bus.publish_workflow_event(
            crate::domain::events::WorkflowEvent::WorkflowRegistered {
                workflow_id: workflow.id,
                tenant_id: tenant_id.clone(),
                name: workflow_name.clone(),
                version: workflow_version.clone(),
                scope: workflow.scope.clone(),
                registered_at: chrono::Utc::now(),
            },
        );

        Ok(RegisteredWorkflow {
            workflow_id,
            name: workflow_name,
            version: workflow_version,
            status: "registered".to_string(),
            registered_at: chrono::Utc::now(),
            warnings: no_tree_warning(&workflow, self.tree_server.as_deref())
                .into_iter()
                .collect(),
        })
    }
}

/// An inline spec's registration (AEGIS ADR-173 D2 to D5): the name kept
/// from registered workflows, the version's bytes never changed, the
/// manifest held to every check the named route holds it to, and the bytes
/// stored as they came. No `WorkflowRegistered` is published: an ephemeral
/// version is no workflow a tenant registered.
#[async_trait]
impl EphemeralWorkflowVersions for StandardRegisterWorkflowUseCase {
    async fn register_ephemeral(
        &self,
        tenant_id: &TenantId,
        person: &UserIdentity,
        spec: &str,
        name: &str,
        version: &str,
    ) -> std::result::Result<EphemeralVersion, EphemeralRefusal> {
        let unavailable = |e: &dyn std::fmt::Display| EphemeralRefusal::Unavailable(e.to_string());
        // A check's refusal is the spec's; a store that could not be read
        // is not.
        let refused = |e: anyhow::Error| match e.downcast_ref::<RegistryReadFailed>() {
            Some(_) => EphemeralRefusal::Unavailable(format!("{e:#}")),
            None => EphemeralRefusal::Invalid(e.to_string()),
        };
        let answer = |workflow_id: WorkflowId| EphemeralVersion {
            workflow_id: workflow_id.to_string(),
            name: name.to_string(),
            version: version.to_string(),
        };
        let conflict = || EphemeralRefusal::Conflict {
            name: name.to_string(),
            version: version.to_string(),
        };
        let repository = &self.workflow_repository;
        if repository
            .find_by_name_for_tenant(tenant_id, name)
            .await
            .map_err(|e| unavailable(&e))?
            .is_some()
        {
            return Err(EphemeralRefusal::NameTaken {
                name: name.to_string(),
            });
        }
        let content_sha256 = hex::encode(Sha256::digest(spec.as_bytes()));
        if let Some(held) = repository
            .find_ephemeral_for_tenant(tenant_id, name, version)
            .await
            .map_err(|e| unavailable(&e))?
        {
            if held.content_sha256 != content_sha256 {
                return Err(conflict());
            }
            // Stored is not registered: the attempt that stored it may have
            // failed at the worker, whose own checks and whose agents' ids
            // the stored definition row then lacks. The worker keeps one
            // definition per id, so giving it again changes nothing.
            self.give_worker(tenant_id, &held.workflow).await?;
            return Ok(answer(held.workflow.id));
        }

        let mut workflow = WorkflowParser::parse_yaml(spec)
            .map_err(|e| EphemeralRefusal::Invalid(e.to_string()))?;
        self.check_manifest(&mut workflow, &RegistrationConsent::default())
            .map_err(refused)?;
        workflow.scope = WorkflowScope::Tenant;
        workflow.tenant_id = tenant_id.clone();
        workflow.metadata.name = name.to_string();
        workflow.metadata.version = Some(version.to_string());
        let judge_ids = self
            .resolve_judges(tenant_id, &workflow)
            .await
            .map_err(refused)?;
        let temporal_definition = self
            .temporal_definition(tenant_id, &workflow, &judge_ids)
            .await
            .map_err(refused)?;
        // Stored before the worker is given it (ITEM-1495). The worker keeps
        // each definition it is given, one per tenant, name and version, even
        // when the registration fails after it; given first, one failed
        // attempt left a definition under an id no later attempt has, and the
        // worker refused every retry. Stored first, a failed store gives the
        // worker nothing, and the store's own definition row takes the place
        // of one an earlier attempt left.
        let engine = self.engine().await.map_err(|e| unavailable(&e))?;
        let stored = repository
            .save_ephemeral_for_tenant(
                tenant_id,
                &EphemeralWorkflowVersion {
                    workflow,
                    source: spec.to_string(),
                    content_sha256: content_sha256.clone(),
                    registered_by: person.sub.clone(),
                },
            )
            .await
            .map_err(|e| unavailable(&e))?;
        if stored.content_sha256 != content_sha256 {
            return Err(conflict());
        }
        // Another attempt stored these bytes first: its definition is the
        // one held, and a second id for the version is never given out.
        if stored.workflow.id.to_string() == temporal_definition.workflow_id {
            engine
                .register_workflow(&temporal_definition)
                .await
                .map_err(EphemeralRefusal::from_worker)?;
        } else {
            self.give_worker(tenant_id, &stored.workflow).await?;
        }
        info!(workflow = %name, version = %version, "Registered an inline spec's ephemeral version");
        Ok(answer(stored.workflow.id))
    }
}

#[async_trait]
impl RunnableWorkflowDefinitions for StandardRegisterWorkflowUseCase {
    async fn runnable_definition(
        &self,
        tenant_id: &TenantId,
        workflow_id: WorkflowId,
    ) -> Result<Option<crate::application::temporal_mapper::TemporalWorkflowDefinition>> {
        let Some(workflow) = self
            .workflow_repository
            .find_by_id_visible(tenant_id, workflow_id)
            .await
            .with_context(|| {
                RegistryReadFailed("Failed to read the workflow record".to_string())
            })?
        else {
            return Ok(None);
        };
        // Mapped under the record's own tenant, as its registration mapped
        // it: a global workflow's agents, judges and subworkflows are the
        // global ones, whichever tenant runs it. One made global after its
        // registration is refused here while it names an agent, a judge or a
        // child that only its old tenant has.
        let owner = workflow.tenant_id.clone();
        let judge_ids = self.resolve_judges(&owner, &workflow).await?;
        let definition = self
            .temporal_definition(&owner, &workflow, &judge_ids)
            .await?;
        Ok(Some(definition))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::agent::AgentLifecycleService;
    use crate::application::temporal_mapper::TemporalWorkflowDefinition;
    use crate::domain::agent::{Agent, AgentId, AgentManifest};
    use crate::domain::events::WorkflowEvent;
    use crate::domain::repository::{AgentVersion, RepositoryError, WorkflowRepository};
    use crate::domain::workflow::{Workflow, WorkflowId};
    use crate::infrastructure::event_bus::{DomainEvent, EventBusError};
    use crate::infrastructure::repositories::InMemoryWorkflowRepository;
    use async_trait::async_trait;
    use serde_json::json;
    use std::sync::Mutex;

    /// Test fixture: resolves any agent name to a deterministic UUID.
    /// Returns `None` only when `name == "nonexistent-agent"` (for error-path tests).
    /// `store_down`: every read of an agent by its id fails as a store
    /// that cannot be reached does.
    #[derive(Default)]
    struct TestAgentService {
        store_down: bool,
    }

    #[async_trait]
    impl AgentLifecycleService for TestAgentService {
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
        ) -> anyhow::Result<crate::domain::repository::StatusChange<crate::domain::agent::Agent>>
        {
            Ok(crate::domain::repository::StatusChange::NotFound)
        }

        async fn deploy_agent_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _manifest: AgentManifest,
            _force: bool,
            _scope: crate::domain::agent::AgentScope,
            _caller_identity: Option<&crate::domain::iam::UserIdentity>,
        ) -> anyhow::Result<AgentId> {
            panic!("test-only fixture: deploy_agent_for_tenant is not exercised in this test")
        }

        async fn get_agent_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _id: AgentId,
        ) -> anyhow::Result<Agent> {
            panic!("test-only fixture: get_agent_for_tenant is not exercised in this test")
        }

        async fn update_agent_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _id: AgentId,
            _manifest: AgentManifest,
        ) -> anyhow::Result<()> {
            panic!("test-only fixture: update_agent_for_tenant is not exercised in this test")
        }

        async fn list_agents_for_tenant(
            &self,
            _tenant_id: &TenantId,
        ) -> anyhow::Result<Vec<Agent>> {
            panic!("test-only fixture: list_agents_for_tenant is not exercised in this test")
        }

        async fn lookup_agent_for_tenant(
            &self,
            _tenant_id: &TenantId,
            name: &str,
        ) -> anyhow::Result<Option<AgentId>> {
            // A name lookup matches names only, as the repository's does:
            // an agent id is not a name.
            if name == "nonexistent-agent" || uuid::Uuid::parse_str(name).is_ok() {
                return Ok(None);
            }
            Ok(Some(AgentId(
                uuid::Uuid::parse_str(KNOWN_AGENT_ID).unwrap(),
            )))
        }

        async fn get_agent_visible(
            &self,
            _tenant_id: &TenantId,
            id: AgentId,
        ) -> anyhow::Result<Agent> {
            if self.store_down {
                anyhow::bail!("Repository error: the store cannot be reached");
            }
            if id.0.to_string() != KNOWN_AGENT_ID {
                anyhow::bail!("Agent {id} not found");
            }
            let manifest: AgentManifest = serde_yaml::from_str(
                r#"
apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: known-judge
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
    isolation: inherit
"#,
            )
            .unwrap();
            let mut agent = Agent::new(manifest);
            agent.id = id;
            Ok(agent)
        }

        async fn find_agent_visible(
            &self,
            tenant_id: &TenantId,
            id: AgentId,
        ) -> anyhow::Result<Option<Agent>> {
            if self.store_down {
                anyhow::bail!("Repository error: the store cannot be reached");
            }
            Ok(self.get_agent_visible(tenant_id, id).await.ok())
        }

        async fn lookup_agent_visible_for_tenant(
            &self,
            _tenant_id: &TenantId,
            name: &str,
        ) -> anyhow::Result<Option<AgentId>> {
            self.lookup_agent_for_tenant(_tenant_id, name).await
        }

        async fn lookup_agent_for_tenant_with_version(
            &self,
            _tenant_id: &TenantId,
            name: &str,
            _version: &str,
        ) -> anyhow::Result<Option<AgentId>> {
            self.lookup_agent_for_tenant(_tenant_id, name).await
        }

        async fn list_agents_visible_for_tenant(
            &self,
            _tenant_id: &TenantId,
        ) -> anyhow::Result<Vec<Agent>> {
            Ok(vec![])
        }

        async fn list_versions_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _agent_id: AgentId,
        ) -> anyhow::Result<Vec<AgentVersion>> {
            Ok(vec![])
        }
    }

    /// The id every agent name the fixture knows resolves to.
    const KNOWN_AGENT_ID: &str = "00000000-0000-0000-0000-000000000001";

    fn test_agent_service() -> Arc<dyn AgentLifecycleService> {
        Arc::new(TestAgentService::default())
    }

    const VALID_WORKFLOW_YAML: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: registration-test-workflow
  version: "1.2.3"
spec:
  initial_state: START
  states:
    START:
      kind: Agent
      agent: coder-v1
      input: "{{input}}"
      transitions:
        - condition: always
          target: END
    END:
      kind: Action
      action: update_blackboard
      args:
        note: echo "done"
      transitions: []
"#;

    /// A parent whose Subworkflow names its child by the literal id
    /// `CHILD_ID` (AEGIS ITEM-93).
    const SUBWORKFLOW_PARENT_YAML: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: subworkflow-parent
  version: "1.0.0"
spec:
  initial_state: CALL
  states:
    CALL:
      kind: Subworkflow
      workflow_id: "CHILD_ID"
      mode: blocking
      result_key: child_output
      transitions:
        - condition: on_success
          target: END
    END:
      kind: Action
      action: update_blackboard
      args:
        note: echo "done"
      transitions: []
"#;

    /// Stores `VALID_WORKFLOW_YAML` as `owner`'s workflow and answers its id.
    async fn stored_child(repo: &InMemoryWorkflowRepository, owner: &TenantId) -> String {
        let mut child = WorkflowParser::parse_yaml(VALID_WORKFLOW_YAML).expect("child parses");
        child.tenant_id = owner.clone();
        repo.save_for_tenant(owner, &child)
            .await
            .expect("child is stored");
        child.id.to_string()
    }

    struct RecordingEngine {
        registered: Mutex<Vec<TemporalWorkflowDefinition>>,
    }

    impl RecordingEngine {
        fn new() -> Self {
            Self {
                registered: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<TemporalWorkflowDefinition> {
            self.registered.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl WorkflowEnginePort for RecordingEngine {
        async fn register_workflow(&self, definition: &TemporalWorkflowDefinition) -> Result<()> {
            self.registered.lock().unwrap().push(definition.clone());
            Ok(())
        }

        async fn start_workflow(
            &self,
            _params: crate::application::ports::StartWorkflowParams<'_>,
        ) -> Result<String> {
            Ok("unused".to_string())
        }
    }

    struct FailingEngine;

    #[async_trait]
    impl WorkflowEnginePort for FailingEngine {
        async fn register_workflow(&self, _definition: &TemporalWorkflowDefinition) -> Result<()> {
            anyhow::bail!("temporal unavailable")
        }

        async fn start_workflow(
            &self,
            _params: crate::application::ports::StartWorkflowParams<'_>,
        ) -> Result<String> {
            Ok("unused".to_string())
        }
    }

    /// The engine's worker does not admit the orchestrator's calls.
    struct NotAdmittingEngine;

    #[async_trait]
    impl WorkflowEnginePort for NotAdmittingEngine {
        async fn register_workflow(&self, _definition: &TemporalWorkflowDefinition) -> Result<()> {
            Err(crate::application::ports::WorkflowWorkerUnavailable::NotAdmitted.into())
        }

        async fn start_workflow(
            &self,
            _params: crate::application::ports::StartWorkflowParams<'_>,
        ) -> Result<String> {
            Ok("unused".to_string())
        }
    }

    /// Whoever registers a workflow reads the error's own sentence, so it is
    /// the one that says whose fault it is, and no wrapping hides it.
    #[tokio::test]
    async fn a_worker_that_admits_no_call_is_told_as_the_platforms_fault() {
        let service = StandardRegisterWorkflowUseCase::new(
            Arc::new(InMemoryWorkflowRepository::new()),
            Arc::new(tokio::sync::RwLock::new(Some(
                Arc::new(NotAdmittingEngine) as Arc<dyn WorkflowEnginePort>
            ))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );

        let err = service
            .register_workflow(VALID_WORKFLOW_YAML, false)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("This is not a fault in your workflow."),
            "{err}"
        );
    }

    /// The engine's worker reads every definition and refuses it.
    struct RefusingEngine;

    #[async_trait]
    impl WorkflowEnginePort for RefusingEngine {
        async fn register_workflow(&self, _definition: &TemporalWorkflowDefinition) -> Result<()> {
            Err(crate::application::ports::WorkflowDefinitionRefused {
                status: "400 Bad Request".to_string(),
                body: "Invalid workflow definition".to_string(),
            }
            .into())
        }

        async fn start_workflow(
            &self,
            _params: crate::application::ports::StartWorkflowParams<'_>,
        ) -> Result<String> {
            Ok("unused".to_string())
        }
    }

    /// zaru ITEM-1342: a worker that refuses an inline spec's definition and
    /// one that cannot be reached are two refusals, told apart by their code.
    #[tokio::test]
    async fn a_refused_definition_and_an_unreachable_worker_have_two_codes() {
        let engines: [(Arc<dyn WorkflowEnginePort>, &str); 2] = [
            (Arc::new(RefusingEngine), "definition_rejected"),
            (Arc::new(FailingEngine), "registry_unavailable"),
        ];
        for (engine, code) in engines {
            let service = StandardRegisterWorkflowUseCase::new(
                Arc::new(InMemoryWorkflowRepository::new()),
                Arc::new(tokio::sync::RwLock::new(Some(engine))),
                Arc::new(EventBus::new(8)),
                test_agent_service(),
            );
            let refused = service
                .register_ephemeral(
                    &TenantId::consumer(),
                    &sender("pipeline-run"),
                    VALID_WORKFLOW_YAML,
                    EPHEMERAL_NAME,
                    &sha256_hex(VALID_WORKFLOW_YAML),
                )
                .await
                .unwrap_err();
            assert_eq!(refused.code_and_sentence().0, code, "{refused:?}");
        }
    }

    /// zaru ITEM-2063: the definition a run starts on is made from the stored
    /// record when it is asked for. The record has changed since it was first
    /// stored; the answer is what it says now, and nothing is asked of a
    /// workflow engine for it.
    #[tokio::test]
    async fn the_definition_a_run_starts_on_is_what_the_stored_record_says() {
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let service = StandardRegisterWorkflowUseCase::new(
            repo.clone(),
            Arc::new(tokio::sync::RwLock::new(None)),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );
        let tenant = TenantId::consumer();
        let stored = stored_child(&repo, &tenant).await;
        let id = || WorkflowId::from_string(&stored).expect("an id");
        let first = service
            .runnable_definition(&tenant, id())
            .await
            .expect("answers")
            .expect("the workflow is found");
        assert_eq!(first.version, "1.2.3");

        let mut changed =
            WorkflowParser::parse_yaml(&VALID_WORKFLOW_YAML.replace("1.2.3", "9.9.9"))
                .expect("parses");
        changed.id = id();
        changed.tenant_id = tenant.clone();
        repo.save_for_tenant(&tenant, &changed)
            .await
            .expect("the changed record is stored");

        let definition = service
            .runnable_definition(&tenant, id())
            .await
            .expect("answers")
            .expect("the workflow is found");

        assert_eq!(definition.workflow_id, stored);
        assert_eq!(definition.version, "9.9.9");
        assert_eq!(definition.tenant_id, tenant.to_string());
        assert_eq!(
            definition.states["START"].agent.as_deref(),
            Some(KNOWN_AGENT_ID)
        );

        let unknown =
            WorkflowId::from_string("00000000-0000-0000-0000-0000000000ff").expect("an id");
        let absent = service
            .runnable_definition(&tenant, unknown)
            .await
            .expect("answers");
        assert!(absent.is_none(), "a workflow nobody stored was answered");
    }

    /// zaru ITEM-2063: a record whose agent is gone cannot be run, and that
    /// is told apart from a store that cannot be read: only a failed read
    /// carries `RegistryReadFailed`.
    #[tokio::test]
    async fn a_record_whose_agent_is_gone_is_not_a_failed_read() {
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let service = StandardRegisterWorkflowUseCase::new(
            repo.clone(),
            Arc::new(tokio::sync::RwLock::new(None)),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );
        let tenant = TenantId::consumer();
        let yaml = VALID_WORKFLOW_YAML.replace("coder-v1", "nonexistent-agent");
        let mut gone = WorkflowParser::parse_yaml(&yaml).expect("parses");
        gone.tenant_id = tenant.clone();
        repo.save_for_tenant(&tenant, &gone)
            .await
            .expect("the record is stored");
        let id = WorkflowId::from_string(&gone.id.to_string()).expect("an id");

        let refused = service
            .runnable_definition(&tenant, id)
            .await
            .expect_err("a record whose agent is gone was answered");

        assert!(
            refused.to_string().contains("nonexistent-agent"),
            "{refused:#}"
        );
        assert!(
            refused.downcast_ref::<RegistryReadFailed>().is_none(),
            "a missing agent read as a store that cannot be reached: {refused:#}"
        );
    }

    /// zaru ITEM-2063: a workflow made global is the system tenant's from
    /// then on, in the definition a run starts on too, so its agents are the
    /// system tenant's. While only its old tenant has an agent it names, it
    /// cannot run, and the refusal names the agent.
    #[tokio::test]
    async fn on_postgres_a_workflow_made_global_names_the_system_tenants_agents() {
        use crate::domain::agent::AgentScope;
        use crate::infrastructure::repositories::postgres_workflow::PostgresWorkflowRepository;
        use crate::infrastructure::repositories::test_db::TestDb;
        use crate::infrastructure::repositories::InMemoryAgentRepository;
        let Some(db) = TestDb::migrated().await else {
            return;
        };
        let manifest: AgentManifest = serde_yaml::from_str(
            r#"
apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: coder-v1
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
    isolation: inherit
"#,
        )
        .unwrap();
        let (tenant, system) = (TenantId::consumer(), TenantId::system());
        let agents = Arc::new(InMemoryAgentRepository::new());
        let tenants_agent = agents
            .deploy_agent_for_tenant(&tenant, manifest.clone(), false, AgentScope::Tenant, None)
            .await
            .unwrap();
        let repo = Arc::new(PostgresWorkflowRepository::new_with_pool(db.pool.clone()));
        let service = StandardRegisterWorkflowUseCase::new(
            repo.clone(),
            Arc::new(tokio::sync::RwLock::new(None)),
            Arc::new(EventBus::new(8)),
            agents.clone(),
        );
        let mut workflow = WorkflowParser::parse_yaml(VALID_WORKFLOW_YAML).expect("parses");
        workflow.tenant_id = tenant.clone();
        repo.save_for_tenant(&tenant, &workflow).await.unwrap();
        let before = service
            .runnable_definition(&tenant, workflow.id)
            .await
            .expect("answers")
            .expect("the workflow is found");
        assert_eq!(
            before.states["START"].agent,
            Some(tenants_agent.0.to_string())
        );

        repo.update_scope(workflow.id, WorkflowScope::Global, &system)
            .await
            .unwrap();
        let read = repo
            .find_by_id_for_tenant(&tenant, workflow.id)
            .await
            .unwrap()
            .expect("a global workflow is seen by every tenant");
        assert_eq!(read.tenant_id, system);
        assert_eq!(read.scope, WorkflowScope::Global);
        let refused = service
            .runnable_definition(&tenant, workflow.id)
            .await
            .expect_err("a global workflow was given a tenant's own agent");
        assert!(refused.to_string().contains("coder-v1"), "{refused:#}");

        let global_agent = agents
            .deploy_agent_for_tenant(&system, manifest, false, AgentScope::Global, None)
            .await
            .unwrap();
        let after = service
            .runnable_definition(&tenant, workflow.id)
            .await
            .expect("answers")
            .expect("the workflow is found");
        assert_eq!(after.tenant_id, system.to_string());
        assert_eq!(
            after.states["START"].agent,
            Some(global_agent.0.to_string())
        );
        db.drop().await;
    }

    struct SaveFailRepo;

    #[async_trait]
    impl WorkflowRepository for SaveFailRepo {
        async fn save_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _workflow: &Workflow,
        ) -> Result<(), RepositoryError> {
            Err(RepositoryError::Database("write failed".to_string()))
        }

        async fn find_by_id_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _id: WorkflowId,
        ) -> Result<Option<Workflow>, RepositoryError> {
            Ok(None)
        }

        async fn find_by_name_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _name: &str,
        ) -> Result<Option<Workflow>, RepositoryError> {
            Ok(None)
        }

        async fn find_by_name_and_version_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _name: &str,
            _version: &str,
        ) -> Result<Option<Workflow>, RepositoryError> {
            Ok(None)
        }

        async fn list_all_for_tenant(
            &self,
            _tenant_id: &TenantId,
        ) -> Result<Vec<Workflow>, RepositoryError> {
            Ok(vec![])
        }

        async fn list_all(&self) -> Result<Vec<Workflow>, RepositoryError> {
            Ok(vec![])
        }

        async fn resolve_by_name(
            &self,
            _tenant_id: &TenantId,
            _name: &str,
        ) -> Result<Option<Workflow>, RepositoryError> {
            Ok(None)
        }
        async fn resolve_by_name_and_version(
            &self,
            _tenant_id: &TenantId,
            _name: &str,
            _version: &str,
        ) -> Result<Option<Workflow>, RepositoryError> {
            Ok(None)
        }
        async fn list_visible(
            &self,
            _tenant_id: &TenantId,
        ) -> Result<Vec<Workflow>, RepositoryError> {
            Ok(vec![])
        }
        async fn list_global(&self) -> Result<Vec<Workflow>, RepositoryError> {
            Ok(vec![])
        }
        async fn update_scope(
            &self,
            _id: WorkflowId,
            _new_scope: crate::domain::workflow::WorkflowScope,
            _new_tenant_id: &TenantId,
        ) -> Result<(), RepositoryError> {
            Ok(())
        }

        async fn list_by_name_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _name: &str,
        ) -> Result<Vec<Workflow>, RepositoryError> {
            Ok(vec![])
        }

        async fn find_by_name_visible(
            &self,
            _tenant_id: &TenantId,
            _name: &str,
        ) -> Result<Option<Workflow>, RepositoryError> {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn register_workflow_registers_persists_and_publishes_event() {
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let engine = Arc::new(RecordingEngine::new());
        let event_bus = Arc::new(EventBus::new(32));
        let mut events = event_bus.subscribe();

        let service = StandardRegisterWorkflowUseCase::new(
            repo.clone(),
            Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
            event_bus,
            test_agent_service(),
        );

        let response = service
            .register_workflow(VALID_WORKFLOW_YAML, false)
            .await
            .unwrap();
        assert_eq!(response.name, "registration-test-workflow");
        assert_eq!(response.version, "1.2.3");
        assert_eq!(response.status, "registered");

        let calls = engine.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "registration-test-workflow");
        assert_eq!(calls[0].tenant_id, TenantId::consumer().to_string());
        assert_eq!(calls[0].version, "1.2.3");

        let persisted = repo
            .find_by_name_visible(&TenantId::consumer(), "registration-test-workflow")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.metadata.version, Some("1.2.3".to_string()));

        match events.recv().await.unwrap() {
            DomainEvent::Workflow(WorkflowEvent::WorkflowRegistered {
                workflow_id, name, ..
            }) => {
                assert_eq!(name, "registration-test-workflow");
                assert_eq!(workflow_id.to_string(), response.workflow_id);
            }
            other => panic!("unexpected event type: {other:?}"),
        }
    }

    /// zaru ITEM-2566: a workflow that calls Carbon Forge and names no tree
    /// is registered, and its registration's answer warns of it.
    #[tokio::test]
    async fn a_workflow_calling_carbon_forge_without_a_tree_registers_with_a_warning() {
        const YAML: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: site-check
  version: "1.0.0"
spec:
  initial_state: BEAT
  states:
    BEAT:
      kind: Action
      action: tool_call
      args:
        tool: carbon-forge.alerts.heartbeat
      transitions: []
"#;
        for (server, warned) in [(Some("carbon-forge"), 1), (None, 0)] {
            let repo = Arc::new(InMemoryWorkflowRepository::new());
            let service = StandardRegisterWorkflowUseCase::new(
                repo.clone(),
                Arc::new(tokio::sync::RwLock::new(Some(
                    Arc::new(RecordingEngine::new()) as Arc<dyn WorkflowEnginePort>,
                ))),
                Arc::new(EventBus::new(8)),
                test_agent_service(),
            )
            .with_tree_server(server.map(str::to_string));
            let registered = service.register_workflow(YAML, false).await.unwrap();
            assert_eq!(registered.status, "registered");
            assert!(repo
                .find_by_name_visible(&TenantId::consumer(), "site-check")
                .await
                .unwrap()
                .is_some());
            let answer = serde_json::to_value(&registered).unwrap();
            let warnings = answer["warnings"].as_array().expect("a list of warnings");
            assert_eq!(warnings.len(), warned, "{server:?}: {answer}");
            if warned == 1 {
                assert!(
                    warnings[0]
                        .as_str()
                        .is_some_and(|w| w.contains("BEAT (alerts.heartbeat)")),
                    "{answer}"
                );
            }
        }
    }

    #[tokio::test]
    async fn register_workflow_for_tenant_uses_explicit_tenant_in_temporal_payload() {
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let engine = Arc::new(RecordingEngine::new());
        let event_bus = Arc::new(EventBus::new(8));
        let tenant_id = TenantId::from_string("tenant-one").unwrap();

        let service = StandardRegisterWorkflowUseCase::new(
            repo,
            Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
            event_bus,
            test_agent_service(),
        );

        service
            .register_workflow_for_tenant(
                &tenant_id,
                VALID_WORKFLOW_YAML,
                false,
                crate::domain::workflow::WorkflowScope::Tenant,
                &RegistrationConsent::default(),
            )
            .await
            .unwrap();

        let calls = engine.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tenant_id, tenant_id.to_string());
        assert_eq!(calls[0].version, "1.2.3");
        assert_eq!(calls[0].workflow_id.len(), 36);
    }

    /// AEGIS ITEM-93: a Subworkflow naming another tenant's workflow by its
    /// id is refused at registration, and the worker is given nothing.
    #[tokio::test]
    async fn register_workflow_refuses_a_subworkflow_naming_another_tenants_workflow() {
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let tenant_b = TenantId::from_string("tenant-b").unwrap();
        let foreign_id = stored_child(&repo, &tenant_b).await;
        let engine = Arc::new(RecordingEngine::new());
        let service = StandardRegisterWorkflowUseCase::new(
            repo,
            Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );

        let result = service
            .register_workflow_for_tenant(
                &TenantId::from_string("tenant-a").unwrap(),
                &SUBWORKFLOW_PARENT_YAML.replace("CHILD_ID", &foreign_id),
                false,
                WorkflowScope::Tenant,
                &RegistrationConsent::default(),
            )
            .await;

        let err = result.expect_err("another tenant's child must be refused");
        assert!(format!("{err:#}").contains("not found"), "{err:#}");
        assert!(engine.calls().is_empty(), "the worker was given the parent");
    }

    /// The tenant's own child, named by its id, registers.
    #[tokio::test]
    async fn register_workflow_accepts_a_subworkflow_naming_the_tenants_own_workflow() {
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let tenant_a = TenantId::from_string("tenant-a").unwrap();
        let own_id = stored_child(&repo, &tenant_a).await;
        let engine = Arc::new(RecordingEngine::new());
        let service = StandardRegisterWorkflowUseCase::new(
            repo,
            Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );

        service
            .register_workflow_for_tenant(
                &tenant_a,
                &SUBWORKFLOW_PARENT_YAML.replace("CHILD_ID", &own_id),
                false,
                WorkflowScope::Tenant,
                &RegistrationConsent::default(),
            )
            .await
            .expect("the tenant's own child registers");

        let calls = engine.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].states["CALL"].subworkflow_id.as_deref(),
            Some(own_id.as_str())
        );
    }

    /// Registers a parent of `tenant` in `scope` whose child is named
    /// `child`; answers the child's id as the worker was given it.
    async fn child_given_to_the_worker(
        repo: Arc<InMemoryWorkflowRepository>,
        tenant: &TenantId,
        scope: WorkflowScope,
        child: &str,
    ) -> Result<Option<String>> {
        let engine = Arc::new(RecordingEngine::new());
        let registered = StandardRegisterWorkflowUseCase::new(
            repo,
            Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        )
        .register_workflow_for_tenant(
            tenant,
            &SUBWORKFLOW_PARENT_YAML.replace("CHILD_ID", child),
            false,
            scope,
            &RegistrationConsent::default(),
        )
        .await;
        let calls = engine.calls();
        if let Err(e) = registered {
            assert!(calls.is_empty(), "the worker was given the parent");
            return Err(e);
        }
        Ok(calls[0].states["CALL"].subworkflow_id.clone())
    }

    const CHILD_NAME: &str = "registration-test-workflow";

    /// ADR-065: a child is named by its name or its id, and the worker loads
    /// it by its id only. A tenant's own workflow comes before a global one
    /// of the name (ADR-076).
    #[tokio::test]
    async fn a_subworkflow_named_by_its_name_reaches_the_worker_as_its_id() {
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let tenant = TenantId::from_string("tenant-a").unwrap();
        let global_id = stored_child(&repo, &TenantId::system()).await;
        let given =
            child_given_to_the_worker(repo.clone(), &tenant, WorkflowScope::Tenant, CHILD_NAME)
                .await
                .expect("a global child registers");
        assert_eq!(given, Some(global_id));

        let repo = Arc::new(InMemoryWorkflowRepository::new());
        stored_child(&repo, &TenantId::system()).await;
        let own_id = stored_child(&repo, &tenant).await;
        let given = child_given_to_the_worker(repo, &tenant, WorkflowScope::Tenant, CHILD_NAME)
            .await
            .expect("the tenant's own child registers");
        assert_eq!(given, Some(own_id));
    }

    /// ADR-076: a global parent's child is a global workflow, whatever a
    /// tenant calls its own.
    #[tokio::test]
    async fn a_global_parents_child_is_named_among_global_workflows_only() {
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let tenant = TenantId::from_string("tenant-a").unwrap();
        stored_child(&repo, &tenant).await;
        let refused =
            child_given_to_the_worker(repo.clone(), &tenant, WorkflowScope::Global, CHILD_NAME)
                .await
                .expect_err("a tenant's workflow is no global parent's child");
        assert!(format!("{refused:#}").contains("not found"), "{refused:#}");

        let global_id = stored_child(&repo, &TenantId::system()).await;
        let given = child_given_to_the_worker(repo, &tenant, WorkflowScope::Global, CHILD_NAME)
            .await
            .expect("the global child registers");
        assert_eq!(given, Some(global_id));
    }

    /// A name nobody has registered, or only another tenant, is refused; a
    /// template is left for the run.
    #[tokio::test]
    async fn a_subworkflow_name_the_tenant_does_not_see_is_refused() {
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let tenant = TenantId::from_string("tenant-a").unwrap();
        stored_child(&repo, &TenantId::from_string("tenant-b").unwrap()).await;
        for name in [CHILD_NAME, "no-such-workflow"] {
            let refused =
                child_given_to_the_worker(repo.clone(), &tenant, WorkflowScope::Tenant, name)
                    .await
                    .expect_err("an unseen child must be refused");
            let sentence = format!("{refused:#}");
            assert!(
                sentence.contains(name) && sentence.contains("not found"),
                "{sentence}"
            );
        }

        let given =
            child_given_to_the_worker(repo, &tenant, WorkflowScope::Tenant, "{{input.child}}")
                .await
                .expect("a template registers");
        assert_eq!(given.as_deref(), Some("{{input.child}}"));
    }

    /// Answers a name the way the Postgres repository does
    /// (`postgres_workflow.rs` `find_by_name_for_tenant`): the tenant's own
    /// row first, otherwise the global `aegis-system` row of the name.
    struct TenantThenGlobalRepo {
        inner: InMemoryWorkflowRepository,
        /// What each registration stored as acknowledged.
        acknowledged: Mutex<Vec<Vec<String>>>,
    }

    #[async_trait]
    impl WorkflowRepository for TenantThenGlobalRepo {
        async fn save_for_tenant(
            &self,
            tenant_id: &TenantId,
            workflow: &Workflow,
        ) -> Result<(), RepositoryError> {
            self.inner.save_for_tenant(tenant_id, workflow).await
        }

        async fn save_registered_for_tenant(
            &self,
            tenant_id: &TenantId,
            workflow: &Workflow,
            acknowledged_open_secrets: &[String],
        ) -> Result<(), RepositoryError> {
            self.acknowledged
                .lock()
                .unwrap()
                .push(acknowledged_open_secrets.to_vec());
            self.save_for_tenant(tenant_id, workflow).await
        }

        async fn find_by_id_for_tenant(
            &self,
            tenant_id: &TenantId,
            id: WorkflowId,
        ) -> Result<Option<Workflow>, RepositoryError> {
            self.inner.find_by_id_for_tenant(tenant_id, id).await
        }

        async fn find_by_name_for_tenant(
            &self,
            tenant_id: &TenantId,
            name: &str,
        ) -> Result<Option<Workflow>, RepositoryError> {
            self.inner.find_by_name_visible(tenant_id, name).await
        }

        async fn find_by_name_and_version_for_tenant(
            &self,
            tenant_id: &TenantId,
            name: &str,
            version: &str,
        ) -> Result<Option<Workflow>, RepositoryError> {
            self.inner
                .find_by_name_and_version_for_tenant(tenant_id, name, version)
                .await
        }

        async fn list_by_name_for_tenant(
            &self,
            tenant_id: &TenantId,
            name: &str,
        ) -> Result<Vec<Workflow>, RepositoryError> {
            self.inner.list_by_name_for_tenant(tenant_id, name).await
        }

        async fn list_all_for_tenant(
            &self,
            tenant_id: &TenantId,
        ) -> Result<Vec<Workflow>, RepositoryError> {
            self.inner.list_all_for_tenant(tenant_id).await
        }

        async fn list_all(&self) -> Result<Vec<Workflow>, RepositoryError> {
            self.inner.list_all().await
        }

        async fn resolve_by_name(
            &self,
            tenant_id: &TenantId,
            name: &str,
        ) -> Result<Option<Workflow>, RepositoryError> {
            self.inner.resolve_by_name(tenant_id, name).await
        }

        async fn resolve_by_name_and_version(
            &self,
            tenant_id: &TenantId,
            name: &str,
            version: &str,
        ) -> Result<Option<Workflow>, RepositoryError> {
            self.inner
                .resolve_by_name_and_version(tenant_id, name, version)
                .await
        }

        async fn list_visible(
            &self,
            tenant_id: &TenantId,
        ) -> Result<Vec<Workflow>, RepositoryError> {
            self.inner.list_visible(tenant_id).await
        }

        async fn list_global(&self) -> Result<Vec<Workflow>, RepositoryError> {
            self.inner.list_global().await
        }

        async fn find_by_name_visible(
            &self,
            tenant_id: &TenantId,
            name: &str,
        ) -> Result<Option<Workflow>, RepositoryError> {
            self.inner.find_by_name_visible(tenant_id, name).await
        }

        async fn update_scope(
            &self,
            id: WorkflowId,
            new_scope: crate::domain::workflow::WorkflowScope,
            new_tenant_id: &TenantId,
        ) -> Result<(), RepositoryError> {
            self.inner.update_scope(id, new_scope, new_tenant_id).await
        }
    }

    /// AEGIS ITEM-198: a tenant's force registration of a global workflow's
    /// name and version never takes the global workflow's id, so the worker
    /// is never asked to write the tenant's definition over the global one;
    /// the tenant's workflow shadows the global one (ADR-076, DEC-76 clause 2).
    #[tokio::test]
    async fn force_registration_never_takes_a_global_workflows_id() {
        let system = TenantId::system();
        let tenant = TenantId::from_string("tenant-a").unwrap();
        let repo = Arc::new(TenantThenGlobalRepo {
            inner: InMemoryWorkflowRepository::new(),
            acknowledged: Mutex::default(),
        });
        let mut global = WorkflowParser::parse_yaml(VALID_WORKFLOW_YAML).expect("global parses");
        global.scope = WorkflowScope::Global;
        global.tenant_id = system.clone();
        repo.save_for_tenant(&system, &global)
            .await
            .expect("global is stored");
        let global_id = global.id.to_string();
        let engine = Arc::new(RecordingEngine::new());
        let service = StandardRegisterWorkflowUseCase::new(
            repo,
            Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );

        let registered = service
            .register_workflow_for_tenant(
                &tenant,
                VALID_WORKFLOW_YAML,
                true,
                WorkflowScope::Tenant,
                &RegistrationConsent::default(),
            )
            .await
            .expect("the tenant's own workflow registers");

        assert_ne!(
            registered.workflow_id, global_id,
            "the tenant's registration took the global workflow's id"
        );
        let calls = engine.calls();
        assert_eq!(calls.len(), 1);
        assert_ne!(
            calls[0].workflow_id, global_id,
            "the worker was asked to write over the global workflow"
        );
        assert_eq!(calls[0].tenant_id, tenant.to_string());
    }

    #[tokio::test]
    async fn a_registration_stores_the_open_steps_secrets_it_acknowledged() {
        let repo = Arc::new(TenantThenGlobalRepo {
            inner: InMemoryWorkflowRepository::new(),
            acknowledged: Mutex::default(),
        });
        let service = StandardRegisterWorkflowUseCase::new(
            repo.clone(),
            Arc::new(tokio::sync::RwLock::new(Some(
                Arc::new(RecordingEngine::new()) as Arc<dyn WorkflowEnginePort>,
            ))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );
        let manifest = |env: &str| {
            format!(
                r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: research
  version: "1.0.0"
spec:
  initial_state: FETCH
  states:
    FETCH:
      kind: ContainerRun
      name: fetch
      image: "docker.io/library/alpine:3.20"
      command: ["true"]
      env: {env}
      network: {{egress: [{{host: "*", ports: [443]}}]}}
      transitions: []
"#
            )
        };
        let consent = RegistrationConsent {
            authority: false,
            acknowledged_warnings: vec!["network:FETCH".to_string()],
        };
        // The second registers the version again by force, with no secret.
        for env in ["{TOKEN: \"((secret.search#key))\"}", "{QUERY: rust}"] {
            service
                .register_workflow_for_tenant(
                    &TenantId::consumer(),
                    &manifest(env),
                    true,
                    WorkflowScope::Tenant,
                    &consent,
                )
                .await
                .expect("the workflow registers");
        }
        assert_eq!(
            *repo.acknowledged.lock().unwrap(),
            [vec!["FETCH/TOKEN".to_string()], vec![]]
        );
    }

    #[tokio::test]
    async fn register_workflow_fails_when_engine_missing() {
        let service = StandardRegisterWorkflowUseCase::new(
            Arc::new(InMemoryWorkflowRepository::new()),
            Arc::new(tokio::sync::RwLock::new(None)),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );

        let err = service
            .register_workflow(VALID_WORKFLOW_YAML, false)
            .await
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("Workflow engine not connected yet"));
    }

    #[tokio::test]
    async fn register_workflow_fails_when_engine_registration_fails() {
        let service = StandardRegisterWorkflowUseCase::new(
            Arc::new(InMemoryWorkflowRepository::new()),
            Arc::new(tokio::sync::RwLock::new(Some(
                Arc::new(FailingEngine) as Arc<dyn WorkflowEnginePort>
            ))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );

        let err = service
            .register_workflow(VALID_WORKFLOW_YAML, false)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Failed to register workflow with Temporal server"));
    }

    #[tokio::test]
    async fn register_workflow_fails_when_persistence_fails() {
        let service = StandardRegisterWorkflowUseCase::new(
            Arc::new(SaveFailRepo),
            Arc::new(tokio::sync::RwLock::new(Some(
                Arc::new(RecordingEngine::new()) as Arc<dyn WorkflowEnginePort>,
            ))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );

        let err = service
            .register_workflow(VALID_WORKFLOW_YAML, false)
            .await
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("Failed to persist workflow to repository"));
    }

    #[tokio::test]
    async fn register_workflow_does_not_persist_when_engine_registration_fails() {
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let service = StandardRegisterWorkflowUseCase::new(
            repo.clone(),
            Arc::new(tokio::sync::RwLock::new(Some(
                Arc::new(FailingEngine) as Arc<dyn WorkflowEnginePort>
            ))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );

        let _ = service
            .register_workflow(VALID_WORKFLOW_YAML, false)
            .await
            .unwrap_err();
        let stored = repo
            .find_by_name_visible(&TenantId::consumer(), "registration-test-workflow")
            .await
            .unwrap();
        assert!(stored.is_none());
    }

    #[tokio::test]
    async fn register_workflow_does_not_publish_event_when_persistence_fails() {
        let event_bus = Arc::new(EventBus::new(8));
        let mut events = event_bus.subscribe();
        let service = StandardRegisterWorkflowUseCase::new(
            Arc::new(SaveFailRepo),
            Arc::new(tokio::sync::RwLock::new(Some(
                Arc::new(RecordingEngine::new()) as Arc<dyn WorkflowEnginePort>,
            ))),
            event_bus,
            test_agent_service(),
        );

        let _ = service
            .register_workflow(VALID_WORKFLOW_YAML, false)
            .await
            .unwrap_err();
        assert!(matches!(events.try_recv(), Err(EventBusError::Empty)));
    }

    #[tokio::test]
    async fn register_workflow_fails_for_invalid_yaml() {
        let invalid = json!({"not": "yaml"}).to_string();
        let service = StandardRegisterWorkflowUseCase::new(
            Arc::new(InMemoryWorkflowRepository::new()),
            Arc::new(tokio::sync::RwLock::new(None)),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );
        let err = service
            .register_workflow(&invalid, false)
            .await
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("Failed to parse workflow YAML manifest"));
    }

    #[tokio::test]
    async fn register_workflow_fails_for_duplicate_version_without_force() {
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let engine = Arc::new(RecordingEngine::new());
        let event_bus = Arc::new(EventBus::new(8));

        let service = StandardRegisterWorkflowUseCase::new(
            repo.clone(),
            Arc::new(tokio::sync::RwLock::new(Some(
                engine.clone() as Arc<dyn WorkflowEnginePort>
            ))),
            event_bus,
            test_agent_service(),
        );

        // First registration
        service
            .register_workflow(VALID_WORKFLOW_YAML, false)
            .await
            .unwrap();

        // Second registration with same version, no force
        let err = service
            .register_workflow(VALID_WORKFLOW_YAML, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("already exists"));
        assert!(err.to_string().contains("use 'force' to overwrite"));

        // Third registration with same version, WITH force
        let response = service
            .register_workflow(VALID_WORKFLOW_YAML, true)
            .await
            .unwrap();
        assert_eq!(response.status, "registered");
    }

    #[tokio::test]
    async fn register_workflow_force_overwrite_preserves_existing_workflow_id() {
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let engine = Arc::new(RecordingEngine::new());
        let service = StandardRegisterWorkflowUseCase::new(
            repo.clone(),
            Arc::new(tokio::sync::RwLock::new(Some(
                engine.clone() as Arc<dyn WorkflowEnginePort>
            ))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );

        let first = service
            .register_workflow(VALID_WORKFLOW_YAML, false)
            .await
            .unwrap();
        let second = service
            .register_workflow(VALID_WORKFLOW_YAML, true)
            .await
            .unwrap();

        assert_eq!(second.workflow_id, first.workflow_id);

        let calls = engine.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].workflow_id, first.workflow_id);
        assert_eq!(calls[1].workflow_id, first.workflow_id);

        let workflows = repo
            .list_all_for_tenant(&TenantId::consumer())
            .await
            .unwrap();
        assert_eq!(workflows.len(), 1);
        assert_eq!(workflows[0].id.to_string(), first.workflow_id);
    }

    /// Workflow YAML that references a non-existent agent; should fail during step 2b.
    const WORKFLOW_YAML_UNKNOWN_AGENT: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: test-unknown-agent
  version: "1.0.0"
  description: "Workflow with an unknown agent"
spec:
  initial_state: step1
  states:
    step1:
      kind: Agent
      agent: nonexistent-agent
      input: "test input"
      transitions:
        - condition: always
          target: done
    done:
      kind: Action
      action: update_blackboard
      args:
        note: echo done
      transitions: []
"#;

    #[tokio::test]
    async fn register_workflow_fails_when_agent_not_found() {
        let service = StandardRegisterWorkflowUseCase::new(
            Arc::new(InMemoryWorkflowRepository::new()),
            Arc::new(tokio::sync::RwLock::new(Some(
                Arc::new(RecordingEngine::new()) as Arc<dyn WorkflowEnginePort>,
            ))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );

        let err = service
            .register_workflow(WORKFLOW_YAML_UNKNOWN_AGENT, false)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("nonexistent-agent"),
            "error should mention the unknown agent name, got: {err}"
        );
    }

    /// Workflow YAML that references an unknown judge; should fail before Temporal registration.
    const WORKFLOW_YAML_UNKNOWN_JUDGE: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: test-unknown-judge
  version: "1.0.0"
  description: "Workflow with an unknown judge agent"
spec:
  initial_state: step1
  states:
    step1:
      kind: Agent
      agent: builder
      input: "test input"
      judges:
        - agent_id: nonexistent-agent
      transitions:
        - condition: always
          target: done
    done:
      kind: Action
      action: update_blackboard
      args:
        note: echo done
      transitions: []
"#;

    #[tokio::test]
    async fn register_workflow_fails_when_judge_agent_not_found() {
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let engine = Arc::new(RecordingEngine::new());
        let service = StandardRegisterWorkflowUseCase::new(
            repo,
            Arc::new(tokio::sync::RwLock::new(Some(
                engine.clone() as Arc<dyn WorkflowEnginePort>
            ))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );

        let err = service
            .register_workflow(WORKFLOW_YAML_UNKNOWN_JUDGE, false)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("missing judge agents"),
            "error should mention missing judge agents, got: {msg}"
        );
        assert!(
            msg.contains("nonexistent-agent"),
            "error should mention the unknown judge name, got: {msg}"
        );
        assert!(
            engine.calls().is_empty(),
            "workflow must not reach Temporal registration when judges are missing"
        );
    }

    /// A workflow whose Agent state and ParallelAgents state each name a
    /// judge by `judge`.
    fn workflow_judged_by(judge: &str) -> String {
        format!(
            r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: judged-workflow
  version: "1.0.0"
spec:
  initial_state: BUILD
  states:
    BUILD:
      kind: Agent
      agent: builder
      input: "build it"
      judges:
        - agent_id: {judge}
      transitions:
        - condition: always
          target: REVIEW
    REVIEW:
      kind: ParallelAgents
      agents:
        - agent: reviewer
          input: "review it"
      consensus:
        strategy: weighted_average
      judges_for_parallel:
        - agent_id: {judge}
      transitions:
        - condition: always
          target: done
    done:
      kind: Action
      action: update_blackboard
      args:
        note: echo done
      transitions: []
"#
        )
    }

    /// Register `yaml`; answers every judge's `agent_id` in the definition
    /// the worker is given, Agent states' and ParallelAgents states' alike.
    async fn judge_ids_sent_to_the_worker(yaml: &str) -> anyhow::Result<Vec<String>> {
        let engine = Arc::new(RecordingEngine::new());
        let service = StandardRegisterWorkflowUseCase::new(
            Arc::new(InMemoryWorkflowRepository::new()),
            Arc::new(tokio::sync::RwLock::new(Some(
                engine.clone() as Arc<dyn WorkflowEnginePort>
            ))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );
        service.register_workflow(yaml, false).await?;
        let definition = engine
            .calls()
            .pop()
            .expect("the worker is given the workflow");
        let mut ids = Vec::new();
        for state in definition.states.values() {
            for judge in state
                .judges
                .iter()
                .flatten()
                .chain(state.judges_for_parallel.iter().flatten())
            {
                ids.push(judge.agent_id.clone());
            }
        }
        Ok(ids)
    }

    /// AEGIS security-audits/015 §7, step 2: ValidateWithJudges takes a
    /// judge's agent id, so a judge a manifest names by its name reaches the
    /// worker as its agent id, in an Agent state and a ParallelAgents state.
    #[tokio::test]
    async fn a_judge_named_by_its_name_reaches_the_worker_as_its_agent_id() {
        let ids = judge_ids_sent_to_the_worker(&workflow_judged_by("known-judge"))
            .await
            .expect("a workflow naming a deployed judge registers");
        assert_eq!(ids, vec![KNOWN_AGENT_ID.to_string(); 2]);
    }

    /// A judge a manifest names by its agent id registers, and reaches the
    /// worker as that id.
    #[tokio::test]
    async fn a_judge_named_by_its_agent_id_registers() {
        let ids = judge_ids_sent_to_the_worker(&workflow_judged_by(KNOWN_AGENT_ID))
            .await
            .expect("a workflow naming a deployed judge by its id registers");
        assert_eq!(ids, vec![KNOWN_AGENT_ID.to_string(); 2]);
    }

    /// An Agent state's `pre_execution_validator` is run through
    /// ValidateWithJudges too, so it reaches the worker as its agent id,
    /// whether the manifest names it by its name or by its id.
    #[tokio::test]
    async fn a_pre_execution_validator_reaches_the_worker_as_its_agent_id() {
        for validator in ["known-judge", KNOWN_AGENT_ID] {
            let yaml = format!(
                r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: validated-workflow
  version: "1.0.0"
spec:
  initial_state: BUILD
  states:
    BUILD:
      kind: Agent
      agent: builder
      input: "build it"
      pre_execution_validator: {validator}
      transitions:
        - condition: always
          target: done
    done:
      kind: Action
      action: update_blackboard
      args:
        note: echo done
      transitions: []
"#
            );
            let engine = Arc::new(RecordingEngine::new());
            let service = StandardRegisterWorkflowUseCase::new(
                Arc::new(InMemoryWorkflowRepository::new()),
                Arc::new(tokio::sync::RwLock::new(Some(
                    engine.clone() as Arc<dyn WorkflowEnginePort>
                ))),
                Arc::new(EventBus::new(8)),
                test_agent_service(),
            );
            service
                .register_workflow(&yaml, false)
                .await
                .unwrap_or_else(|e| panic!("{validator}: {e}"));
            let definition = engine
                .calls()
                .pop()
                .expect("the worker is given the workflow");
            assert_eq!(
                definition.states["BUILD"]
                    .pre_execution_validator
                    .as_deref(),
                Some(KNOWN_AGENT_ID),
                "{validator}"
            );
        }
    }

    /// An agent id that names no agent is a missing judge.
    #[tokio::test]
    async fn a_judge_id_that_names_no_agent_is_refused_as_missing() {
        let unknown = "00000000-0000-0000-0000-0000000000ff";
        let err = judge_ids_sent_to_the_worker(&workflow_judged_by(unknown))
            .await
            .expect_err("an unknown judge id is refused");
        assert!(
            err.to_string().contains("missing judge agents") && err.to_string().contains(unknown),
            "{err}"
        );
    }

    /// A store that fails while a judge's id is read is a failure, told as
    /// one. It is not a missing judge: the judge may well be there.
    #[tokio::test]
    async fn a_store_failure_reading_a_judge_id_is_not_told_as_a_missing_judge() {
        let engine = Arc::new(RecordingEngine::new());
        let service = StandardRegisterWorkflowUseCase::new(
            Arc::new(InMemoryWorkflowRepository::new()),
            Arc::new(tokio::sync::RwLock::new(Some(
                engine.clone() as Arc<dyn WorkflowEnginePort>
            ))),
            Arc::new(EventBus::new(8)),
            Arc::new(TestAgentService { store_down: true }),
        );
        let err = service
            .register_workflow(&workflow_judged_by(KNOWN_AGENT_ID), false)
            .await
            .expect_err("a workflow whose judge cannot be read does not register");
        let chain = format!("{err:#}");
        assert!(
            !chain.contains("missing judge agents")
                && chain.contains("Failed to resolve judge agent")
                && chain.contains("the store cannot be reached"),
            "a store failure was told as a missing judge: {chain}"
        );
        assert!(
            engine.calls().is_empty(),
            "the worker was given a workflow whose judge could not be read"
        );
    }

    const WORKFLOW_YAML_NO_VERSION: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: registration-default-version-workflow
spec:
  initial_state: START
  states:
    START:
      kind: Action
      action: update_blackboard
      args:
        note: echo start
      transitions: []
"#;

    #[tokio::test]
    async fn register_workflow_defaults_missing_version_to_one_zero_zero() {
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let engine = Arc::new(RecordingEngine::new());
        let event_bus = Arc::new(EventBus::new(8));

        let service = StandardRegisterWorkflowUseCase::new(
            repo,
            Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
            event_bus,
            test_agent_service(),
        );

        let response = service
            .register_workflow(WORKFLOW_YAML_NO_VERSION, false)
            .await
            .unwrap();

        assert_eq!(response.version, "1.0.0");
        let calls = engine.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].version, "1.0.0");
    }

    const MODEL_STEP_WORKFLOW_YAML: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: model-step-registration
  version: "1.0.0"
spec:
  initial_state: TRANSCRIBE
  states:
    TRANSCRIBE:
      kind: ContainerRun
      name: "Transcribe"
      image: "model:speech-to-text/whisper-base"
      command: ["transcribe", "/input/a.wav", "--out", "/output/transcript.txt"]
      transitions: []
"#;

    const PINNED_WHISPER: &str = "ghcr.io/100monkeys-ai/aegis-model-whisper:whisper-cpp-1.9.4-base@sha256:5f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

    fn whisper_registry() -> Arc<crate::domain::runtime_registry::StandardRuntimeRegistry> {
        let yaml = format!(
            r#"
apiVersion: aegis.ai/v1
kind: RuntimeRegistry
metadata:
  name: test-registry
spec:
  registry_url: docker.io
  runtimes: {{}}
  models:
    speech-to-text:
      whisper-base:
        image: "{PINNED_WHISPER}"
"#
        );
        Arc::new(
            crate::domain::runtime_registry::StandardRuntimeRegistry::from_yaml_str(&yaml)
                .expect("the test registry loads"),
        )
    }

    /// ADR-143 M3: registration resolves a `model:` image through the
    /// registry, so the stored workflow and the definition the worker
    /// receives carry the pinned reference.
    #[tokio::test]
    async fn registration_resolves_a_model_image_through_the_registry() {
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let engine = Arc::new(RecordingEngine::new());
        let service = StandardRegisterWorkflowUseCase::new(
            repo.clone(),
            Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        )
        .with_runtime_registry(whisper_registry());

        service
            .register_workflow(MODEL_STEP_WORKFLOW_YAML, false)
            .await
            .expect("the model step registers");

        let persisted = repo
            .find_by_name_visible(&TenantId::consumer(), "model-step-registration")
            .await
            .unwrap()
            .unwrap();
        let state =
            &persisted.spec.states[&crate::domain::workflow::StateName::new("TRANSCRIBE").unwrap()];
        match &state.kind {
            crate::domain::workflow::StateKind::ContainerRun { image, .. } => {
                assert_eq!(image, PINNED_WHISPER)
            }
            other => panic!("expected a ContainerRun, got {other:?}"),
        }
        let sent = serde_json::to_string(&engine.calls()[0]).unwrap();
        assert!(
            sent.contains(PINNED_WHISPER),
            "the worker's definition is {sent}"
        );
        assert!(
            !sent.contains("model:speech-to-text"),
            "the worker's definition is {sent}"
        );
    }

    /// ADR-143 M6: with no registry set, a `model:` image is refused.
    #[tokio::test]
    async fn registration_without_a_registry_refuses_a_model_image() {
        let engine = Arc::new(RecordingEngine::new());
        let service = StandardRegisterWorkflowUseCase::new(
            Arc::new(InMemoryWorkflowRepository::new()),
            Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );

        let message = service
            .register_workflow(MODEL_STEP_WORKFLOW_YAML, false)
            .await
            .expect_err("no registry, no model")
            .to_string();
        assert!(
            message.contains("unknown model 'speech-to-text/whisper-base'; the models are none"),
            "refusal was: {message}"
        );
        assert!(engine.calls().is_empty());
    }

    /// A workflow whose one state generates an image (ADR-143 I5).
    const IMAGE_GENERATE_WORKFLOW_YAML: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: image-generate-registration
  version: "1.0.0"
spec:
  initial_state: DRAW
  states:
    DRAW:
      kind: Action
      action: image_generate
      args:
        prompt: "a lighthouse at dusk"
      transitions: []
"#;

    /// A node's models as `ProviderRegistry` builds them from its provider
    /// block: the language model `default` and, when `with_image_alias`, the
    /// image generation model `artist`.
    fn node_models(with_image_alias: bool) -> Arc<dyn ImageGenerationModels> {
        let image_alias = if with_image_alias {
            r#"
    - alias: "artist"
      model: "m-image"
      capabilities: ["image_generation"]
      context_window: 0"#
        } else {
            ""
        };
        let providers: Vec<crate::domain::node_config::LLMProviderConfig> =
            serde_yaml::from_str(&format!(
                r#"- name: images
  type: openai-compatible
  endpoint: "http://127.0.0.1:9/v1"
  api_key: "test-key"
  models:
    - alias: "default"
      model: "m-chat"
      capabilities: ["chat"]
      context_window: 8192{image_alias}
"#
            ))
            .expect("the providers block parses");
        let mut manifest = crate::domain::node_config::NodeConfigManifest::default();
        manifest.spec.llm_providers = providers;
        Arc::new(
            crate::infrastructure::llm::ProviderRegistry::from_config(&manifest)
                .expect("the registry builds"),
        )
    }

    fn image_registration_service(
        engine: Arc<RecordingEngine>,
        repo: Arc<InMemoryWorkflowRepository>,
        models: Option<Arc<dyn ImageGenerationModels>>,
    ) -> StandardRegisterWorkflowUseCase {
        let service = StandardRegisterWorkflowUseCase::new(
            repo,
            Arc::new(tokio::sync::RwLock::new(Some(engine))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );
        match models {
            Some(models) => service.with_image_generation(models),
            None => service,
        }
    }

    /// `VALID_WORKFLOW_YAML` with `input_schema` in its metadata.
    fn workflow_yaml_with_input_schema(schema: &str) -> String {
        VALID_WORKFLOW_YAML.replace(
            "  version: \"1.2.3\"\n",
            &format!("  version: \"1.2.3\"\n  input_schema: {schema}\n"),
        )
    }

    /// aegis-architecture ITEM-229: a workflow whose input_schema references
    /// anything outside itself is refused at registration, before anything
    /// is sent to the worker or stored; a local reference registers.
    #[tokio::test]
    async fn an_input_schema_reference_outside_the_schema_is_refused_at_registration() {
        for schema in [
            r#"{"$ref": "http://169.254.169.254/latest/meta-data"}"#,
            r#"{"properties": {"x": {"$ref": "file:///etc/node.json#/a"}}}"#,
        ] {
            let engine = Arc::new(RecordingEngine::new());
            let repo = Arc::new(InMemoryWorkflowRepository::new());
            let service = StandardRegisterWorkflowUseCase::new(
                repo.clone(),
                Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
                Arc::new(EventBus::new(8)),
                test_agent_service(),
            );
            let message = service
                .register_workflow(&workflow_yaml_with_input_schema(schema), false)
                .await
                .expect_err("a reference outside the schema is refused")
                .to_string();
            assert!(
                message.contains("metadata.input_schema") && message.contains("outside the schema"),
                "{schema}: {message}"
            );
            assert!(
                engine.calls().is_empty(),
                "{schema}: nothing is sent to the worker"
            );
            assert!(
                repo.find_by_name_visible(&TenantId::consumer(), "registration-test-workflow")
                    .await
                    .unwrap()
                    .is_none(),
                "{schema}: nothing is stored"
            );
        }

        let engine = Arc::new(RecordingEngine::new());
        let service = StandardRegisterWorkflowUseCase::new(
            Arc::new(InMemoryWorkflowRepository::new()),
            Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );
        service
            .register_workflow(
                &workflow_yaml_with_input_schema(
                    r##"{"type": "object", "properties": {"b": {"$ref": "#/$defs/b"}}, "$defs": {"b": {"type": "string"}}}"##,
                ),
                false,
            )
            .await
            .expect("a local reference registers");
        assert_eq!(engine.calls().len(), 1);
    }

    /// ADR-143 I5: a node with no image generation alias refuses a workflow
    /// with `image_generate`, before anything is sent or stored.
    #[tokio::test]
    async fn a_node_with_no_image_generation_model_refuses_an_image_generate_workflow() {
        for models in [Some(node_models(false)), None] {
            let engine = Arc::new(RecordingEngine::new());
            let repo = Arc::new(InMemoryWorkflowRepository::new());
            let wired = models.is_some();
            let service = image_registration_service(engine.clone(), repo.clone(), models);

            let message = service
                .register_workflow(IMAGE_GENERATE_WORKFLOW_YAML, false)
                .await
                .expect_err("no image generation model, no image_generate")
                .to_string();
            assert_eq!(
                message, "this node has no image generation model",
                "models wired: {wired}"
            );
            assert!(engine.calls().is_empty(), "models wired: {wired}");
            assert!(
                repo.find_by_name_visible(&TenantId::consumer(), "image-generate-registration")
                    .await
                    .unwrap()
                    .is_none(),
                "models wired: {wired}"
            );
        }
    }

    /// ADR-143 I5: a node with an image generation alias admits it.
    #[tokio::test]
    async fn a_node_with_an_image_generation_model_admits_an_image_generate_workflow() {
        let engine = Arc::new(RecordingEngine::new());
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let service = image_registration_service(engine.clone(), repo, Some(node_models(true)));

        let registered = service
            .register_workflow(IMAGE_GENERATE_WORKFLOW_YAML, false)
            .await
            .expect("the node has an image generation model");
        assert_eq!(registered.name, "image-generate-registration");
        let sent = serde_json::to_value(&engine.calls()[0]).unwrap();
        assert_eq!(sent["states"]["DRAW"]["kind"], "Action", "{sent}");
        assert_eq!(sent["states"]["DRAW"]["action"], "image_generate", "{sent}");
    }

    /// A workflow with no `image_generate` registers on a node with no
    /// image generation model.
    #[tokio::test]
    async fn a_node_with_no_image_generation_model_admits_a_workflow_without_one() {
        let engine = Arc::new(RecordingEngine::new());
        let service = image_registration_service(
            engine.clone(),
            Arc::new(InMemoryWorkflowRepository::new()),
            Some(node_models(false)),
        );
        service
            .register_workflow(VALID_WORKFLOW_YAML, false)
            .await
            .expect("nothing in it generates an image");
        assert_eq!(engine.calls().len(), 1);
    }

    // AEGIS ADR-173: an inline spec registered as an ephemeral version.

    use crate::application::stimulus_router::{EphemeralRefusal, EphemeralWorkflowVersions};
    use sha2::{Digest, Sha256};

    const EPHEMERAL_NAME: &str = "repos/site/ci";

    fn sha256_hex(text: &str) -> String {
        hex::encode(Sha256::digest(text.as_bytes()))
    }

    fn sender(sub: &str) -> crate::domain::iam::UserIdentity {
        crate::domain::iam::UserIdentity {
            sub: sub.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: crate::domain::iam::IdentityKind::ConsumerUser {
                zaru_tier: crate::domain::iam::ZaruTier::Pro,
                tenant_id: TenantId::default(),
            },
        }
    }

    fn ephemeral_service(
        repo: Arc<InMemoryWorkflowRepository>,
        engine: Arc<RecordingEngine>,
    ) -> StandardRegisterWorkflowUseCase {
        StandardRegisterWorkflowUseCase::new(
            repo,
            Arc::new(tokio::sync::RwLock::new(Some(engine))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        )
    }

    /// D2, D4: the first dispatch registers one ephemeral version holding
    /// the spec's exact bytes, their sha256 and its sender, under the name
    /// and version the route gives; the same bytes again register nothing
    /// new; other bytes under that version are refused, and nothing changes.
    #[tokio::test]
    async fn an_inline_spec_registers_one_ephemeral_version_holding_its_bytes() {
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let engine = Arc::new(RecordingEngine::new());
        let service = ephemeral_service(repo.clone(), engine.clone());
        let tenant = TenantId::consumer();
        let version = sha256_hex(VALID_WORKFLOW_YAML);

        let first = service
            .register_ephemeral(
                &tenant,
                &sender("person-1"),
                VALID_WORKFLOW_YAML,
                EPHEMERAL_NAME,
                &version,
            )
            .await
            .unwrap();
        assert_eq!(first.name, EPHEMERAL_NAME);
        assert_eq!(first.version, version);
        let calls = engine.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, EPHEMERAL_NAME);
        assert_eq!(calls[0].version, version);
        assert_eq!(calls[0].workflow_id, first.workflow_id);

        let stored = repo
            .find_ephemeral_for_tenant(&tenant, EPHEMERAL_NAME, &version)
            .await
            .unwrap()
            .expect("the ephemeral version is stored");
        assert_eq!(stored.source, VALID_WORKFLOW_YAML);
        assert_eq!(stored.content_sha256, sha256_hex(VALID_WORKFLOW_YAML));
        assert_eq!(stored.registered_by, "person-1");
        assert_eq!(stored.workflow.id.to_string(), first.workflow_id);
        assert_eq!(stored.workflow.metadata.name, EPHEMERAL_NAME);
        assert_eq!(
            stored.workflow.metadata.version.as_deref(),
            Some(version.as_str())
        );

        let again = service
            .register_ephemeral(
                &tenant,
                &sender("person-2"),
                VALID_WORKFLOW_YAML,
                EPHEMERAL_NAME,
                &version,
            )
            .await
            .unwrap();
        assert_eq!(again, first);
        let calls = engine.calls();
        assert_eq!(calls.len(), 2, "the worker is given the version again");
        assert_eq!(
            calls[1].workflow_id, first.workflow_id,
            "the same bytes register nothing new"
        );

        let other_bytes = format!("{VALID_WORKFLOW_YAML}# another line\n");
        let refused = service
            .register_ephemeral(
                &tenant,
                &sender("person-1"),
                &other_bytes,
                EPHEMERAL_NAME,
                &version,
            )
            .await
            .unwrap_err();
        assert_eq!(
            refused,
            EphemeralRefusal::Conflict {
                name: EPHEMERAL_NAME.to_string(),
                version: version.clone(),
            }
        );
        assert_eq!(engine.calls().len(), 2);
        let unchanged = repo
            .find_ephemeral_for_tenant(&tenant, EPHEMERAL_NAME, &version)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unchanged.source, VALID_WORKFLOW_YAML);
    }

    /// D2 on PostgreSQL, through the registration itself: the first dispatch
    /// stores one row holding the spec's exact bytes and their sha256, the
    /// same bytes again store no other, and other bytes under that version
    /// are refused as a conflict and change nothing.
    #[tokio::test]
    async fn on_postgres_the_same_bytes_register_once_and_other_bytes_are_refused() {
        use crate::infrastructure::repositories::postgres_workflow::PostgresWorkflowRepository;
        use crate::infrastructure::repositories::test_db::TestDb;
        let Some(db) = TestDb::migrated().await else {
            return;
        };
        let engine = Arc::new(RecordingEngine::new());
        let service = StandardRegisterWorkflowUseCase::new(
            Arc::new(PostgresWorkflowRepository::new_with_pool(db.pool.clone())),
            Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );
        let tenant = TenantId::consumer();
        let version = sha256_hex(VALID_WORKFLOW_YAML);

        let first = service
            .register_ephemeral(
                &tenant,
                &sender("person-1"),
                VALID_WORKFLOW_YAML,
                EPHEMERAL_NAME,
                &version,
            )
            .await
            .unwrap();
        let again = service
            .register_ephemeral(
                &tenant,
                &sender("person-2"),
                VALID_WORKFLOW_YAML,
                EPHEMERAL_NAME,
                &version,
            )
            .await
            .unwrap();
        assert_eq!(again, first, "the same bytes register nothing new");

        let given = engine.calls().len();
        let refused = service
            .register_ephemeral(
                &tenant,
                &sender("person-1"),
                &format!("{VALID_WORKFLOW_YAML}# another line\n"),
                EPHEMERAL_NAME,
                &version,
            )
            .await
            .unwrap_err();
        assert_eq!(
            refused,
            EphemeralRefusal::Conflict {
                name: EPHEMERAL_NAME.to_string(),
                version: version.clone(),
            }
        );
        assert_eq!(
            engine.calls().len(),
            given,
            "the worker is given no refused spec"
        );

        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT yaml_source, content_sha256, registered_by FROM workflows WHERE ephemeral",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![(
                VALID_WORKFLOW_YAML.to_string(),
                version,
                "person-1".to_string()
            )]
        );
        db.drop().await;
    }

    /// D5, D6: a named read never sees an ephemeral version; a read by its
    /// id, as an execution's, does.
    #[tokio::test]
    async fn named_reads_never_see_an_ephemeral_version() {
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let engine = Arc::new(RecordingEngine::new());
        let service = ephemeral_service(repo.clone(), engine);
        let tenant = TenantId::consumer();
        let version = sha256_hex(VALID_WORKFLOW_YAML);
        let registered = service
            .register_ephemeral(
                &tenant,
                &sender("person-1"),
                VALID_WORKFLOW_YAML,
                EPHEMERAL_NAME,
                &version,
            )
            .await
            .unwrap();
        assert!(repo
            .find_by_name_for_tenant(&tenant, EPHEMERAL_NAME)
            .await
            .unwrap()
            .is_none());
        assert!(repo
            .find_by_name_and_version_for_tenant(&tenant, EPHEMERAL_NAME, &version)
            .await
            .unwrap()
            .is_none());
        assert!(repo
            .resolve_by_name_and_version(&tenant, EPHEMERAL_NAME, &version)
            .await
            .unwrap()
            .is_none());
        assert!(repo
            .list_by_name_for_tenant(&tenant, EPHEMERAL_NAME)
            .await
            .unwrap()
            .is_empty());
        assert!(repo.list_all_for_tenant(&tenant).await.unwrap().is_empty());
        let id = WorkflowId(uuid::Uuid::parse_str(&registered.workflow_id).unwrap());
        assert!(repo
            .find_by_id_for_tenant(&tenant, id)
            .await
            .unwrap()
            .is_some());
    }

    /// D6: what a list of ephemeral versions answers over a store that holds
    /// one version of [`EPHEMERAL_NAME`] for `tenant`.
    async fn assert_listed_where_asked(repo: &dyn WorkflowRepository, tenant: &TenantId) {
        use crate::domain::repository::StatusFilter::{Active, All, Archived};
        use crate::domain::repository::WorkflowListing;
        let system = TenantId::system();
        let own = WorkflowListing::Tenant(tenant);
        for (listing, status, name, listed) in [
            (own, Active, None, 1),
            (own, All, Some(EPHEMERAL_NAME), 1),
            (own, All, Some("repos/site/deploy"), 0),
            (own, Archived, None, 0),
            (WorkflowListing::Visible(tenant), All, None, 1),
            (WorkflowListing::All, Active, None, 1),
            (WorkflowListing::Global, All, None, 0),
            (WorkflowListing::Tenant(&system), All, None, 0),
        ] {
            let rows = repo.list_ephemeral(listing, status, name).await.unwrap();
            assert_eq!(rows.len(), listed, "{listing:?} {status:?} {name:?}");
            assert!(rows.iter().all(|row| row.metadata.name == EPHEMERAL_NAME));
        }
        assert!(repo
            .list_shown(own, Active, false)
            .await
            .unwrap()
            .is_empty());
        let marks: Vec<bool> = repo
            .list_shown(own, Active, true)
            .await
            .unwrap()
            .into_iter()
            .map(|(_, ephemeral)| ephemeral)
            .collect();
        assert_eq!(marks, vec![true]);
    }

    #[tokio::test]
    async fn ephemeral_versions_are_listed_only_where_asked() {
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let service = ephemeral_service(repo.clone(), Arc::new(RecordingEngine::new()));
        let tenant = TenantId::consumer();
        service
            .register_ephemeral(
                &tenant,
                &sender("person-1"),
                VALID_WORKFLOW_YAML,
                EPHEMERAL_NAME,
                &sha256_hex(VALID_WORKFLOW_YAML),
            )
            .await
            .unwrap();
        assert_listed_where_asked(repo.as_ref(), &tenant).await;
    }

    #[tokio::test]
    async fn on_postgres_ephemeral_versions_are_listed_only_where_asked() {
        use crate::infrastructure::repositories::postgres_workflow::PostgresWorkflowRepository;
        use crate::infrastructure::repositories::test_db::TestDb;
        let Some(db) = TestDb::migrated().await else {
            return;
        };
        let repo = Arc::new(PostgresWorkflowRepository::new_with_pool(db.pool.clone()));
        let engine = Arc::new(RecordingEngine::new());
        let service = StandardRegisterWorkflowUseCase::new(
            repo.clone(),
            Arc::new(tokio::sync::RwLock::new(Some(engine))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );
        let tenant = TenantId::consumer();
        service
            .register_ephemeral(
                &tenant,
                &sender("person-1"),
                VALID_WORKFLOW_YAML,
                EPHEMERAL_NAME,
                &sha256_hex(VALID_WORKFLOW_YAML),
            )
            .await
            .unwrap();
        assert_listed_where_asked(repo.as_ref(), &tenant).await;
        db.drop().await;
    }

    /// D3: a spec the parser refuses is refused with the parser's sentence,
    /// verbatim, and nothing is registered or stored.
    #[tokio::test]
    async fn an_inline_spec_the_parser_refuses_is_refused_with_its_sentence() {
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let engine = Arc::new(RecordingEngine::new());
        let service = ephemeral_service(repo.clone(), engine.clone());
        let tenant = TenantId::consumer();
        let spec = "kind: Workflow\nmetadata:\n  name: ci\n";
        let sentence = WorkflowParser::parse_yaml(spec).unwrap_err().to_string();
        let refused = service
            .register_ephemeral(
                &tenant,
                &sender("person-1"),
                spec,
                EPHEMERAL_NAME,
                &sha256_hex(spec),
            )
            .await
            .unwrap_err();
        assert_eq!(refused, EphemeralRefusal::Invalid(sentence));
        assert!(engine.calls().is_empty());
        assert!(repo
            .find_ephemeral_for_tenant(&tenant, EPHEMERAL_NAME, &sha256_hex(spec))
            .await
            .unwrap()
            .is_none());
    }

    /// D5: an inline spec cannot take a registered workflow's name, and a
    /// workflow cannot be registered under a name ephemeral versions use.
    #[tokio::test]
    async fn an_inline_spec_and_a_registered_workflow_never_share_a_name() {
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let engine = Arc::new(RecordingEngine::new());
        let service = ephemeral_service(repo.clone(), engine);
        let tenant = TenantId::consumer();
        service
            .register_workflow(VALID_WORKFLOW_YAML, false)
            .await
            .unwrap();
        let refused = service
            .register_ephemeral(
                &tenant,
                &sender("person-1"),
                VALID_WORKFLOW_YAML,
                "registration-test-workflow",
                &sha256_hex(VALID_WORKFLOW_YAML),
            )
            .await
            .unwrap_err();
        assert_eq!(
            refused,
            EphemeralRefusal::NameTaken {
                name: "registration-test-workflow".to_string(),
            }
        );

        service
            .register_ephemeral(
                &tenant,
                &sender("person-1"),
                VALID_WORKFLOW_YAML,
                "deploy-site",
                &sha256_hex(VALID_WORKFLOW_YAML),
            )
            .await
            .unwrap();
        let named = VALID_WORKFLOW_YAML.replace("registration-test-workflow", "deploy-site");
        let error = service
            .register_workflow(&named, false)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "The name 'deploy-site' belongs to an inline spec's ephemeral versions; a registered workflow cannot take it."
        );
    }

    /// The temporal worker's `workflow_definitions` as its unique index
    /// holds them: one workflow id per tenant, name and version. A
    /// definition it was given stays when the registration fails after it,
    /// and a definition under another id for the same version is refused
    /// with the worker's 500.
    #[derive(Default)]
    struct WorkerIndexEngine {
        held: Mutex<HashMap<(String, String, String), String>>,
    }

    #[async_trait]
    impl WorkflowEnginePort for WorkerIndexEngine {
        async fn register_workflow(&self, definition: &TemporalWorkflowDefinition) -> Result<()> {
            let key = (
                definition.tenant_id.clone(),
                definition.name.clone(),
                definition.version.clone(),
            );
            let mut held = self.held.lock().unwrap();
            if held
                .get(&key)
                .is_some_and(|id| *id != definition.workflow_id)
            {
                anyhow::bail!(
                    "Failed to register workflow with Temporal worker: 500 Internal Server Error - duplicate key value violates unique constraint \"idx_workflow_definitions_scope_unique\""
                );
            }
            held.insert(key, definition.workflow_id.clone());
            Ok(())
        }

        async fn start_workflow(
            &self,
            _params: crate::application::ports::StartWorkflowParams<'_>,
        ) -> Result<String> {
            Ok("unused".to_string())
        }
    }

    /// A temporal worker that is down until `up`.
    #[derive(Default)]
    struct WorkerDownAtFirst {
        up: std::sync::atomic::AtomicBool,
        registered: Mutex<Vec<TemporalWorkflowDefinition>>,
    }

    #[async_trait]
    impl WorkflowEnginePort for WorkerDownAtFirst {
        async fn register_workflow(&self, definition: &TemporalWorkflowDefinition) -> Result<()> {
            if !self.up.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("tcp connect error: Connection refused (os error 111)");
            }
            self.registered.lock().unwrap().push(definition.clone());
            Ok(())
        }

        async fn start_workflow(
            &self,
            _params: crate::application::ports::StartWorkflowParams<'_>,
        ) -> Result<String> {
            Ok("unused".to_string())
        }
    }

    /// The version is stored before the worker is given it, so a worker that
    /// is down leaves it stored and not registered. Every later try registers
    /// it before it is answered, and is refused while the worker stays down:
    /// no run starts on a definition the worker never took.
    #[tokio::test]
    async fn a_stored_version_the_worker_never_took_is_registered_by_the_next_try() {
        let engine = Arc::new(WorkerDownAtFirst::default());
        let service = StandardRegisterWorkflowUseCase::new(
            Arc::new(InMemoryWorkflowRepository::new()),
            Arc::new(tokio::sync::RwLock::new(Some(
                engine.clone() as Arc<dyn WorkflowEnginePort>
            ))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );
        let tenant = TenantId::consumer();
        let person = sender("pipeline-run");
        let version = sha256_hex(VALID_WORKFLOW_YAML);
        let register = || {
            service.register_ephemeral(
                &tenant,
                &person,
                VALID_WORKFLOW_YAML,
                EPHEMERAL_NAME,
                &version,
            )
        };

        for attempt in ["first", "second"] {
            let refused = register()
                .await
                .expect_err("no version is answered while the worker is down");
            assert!(
                matches!(refused, EphemeralRefusal::Unavailable(_)),
                "{attempt}: {refused:?}"
            );
        }

        engine.up.store(true, std::sync::atomic::Ordering::SeqCst);
        let answered = register().await.expect("the worker is back");
        let registered = engine.registered.lock().unwrap();
        assert_eq!(registered.len(), 1, "the worker was given the version");
        assert_eq!(registered[0].workflow_id, answered.workflow_id);
        assert_eq!(registered[0].version, version);
    }

    /// zaru ITEM-1342: the worker's refusal of a definition is answered with
    /// its own code on every try, the ones that send a stored version again
    /// included.
    #[tokio::test]
    async fn a_definition_the_worker_refuses_is_rejected_again_when_sent_again() {
        let service = StandardRegisterWorkflowUseCase::new(
            Arc::new(InMemoryWorkflowRepository::new()),
            Arc::new(tokio::sync::RwLock::new(Some(
                Arc::new(RefusingEngine) as Arc<dyn WorkflowEnginePort>
            ))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );
        let version = sha256_hex(VALID_WORKFLOW_YAML);
        for attempt in ["first", "second"] {
            let refused = service
                .register_ephemeral(
                    &TenantId::consumer(),
                    &sender("pipeline-run"),
                    VALID_WORKFLOW_YAML,
                    EPHEMERAL_NAME,
                    &version,
                )
                .await
                .expect_err("the worker refuses the definition");
            assert!(
                matches!(refused, EphemeralRefusal::Rejected(_)),
                "{attempt}: {refused:?}"
            );
        }
    }

    /// ITEM-1495: an attempt whose store fails leaves nothing with the
    /// worker, so the same spec sent again registers. Given to the worker
    /// before the store, a failed attempt left its definition there under
    /// an id no later attempt has, and the worker refused every retry.
    #[tokio::test]
    async fn an_inline_spec_whose_store_failed_registers_when_sent_again() {
        let engine = Arc::new(WorkerIndexEngine::default());
        let tenant = TenantId::consumer();
        let version = sha256_hex(VALID_WORKFLOW_YAML);
        let failing = StandardRegisterWorkflowUseCase::new(
            Arc::new(SaveFailRepo),
            Arc::new(tokio::sync::RwLock::new(Some(
                engine.clone() as Arc<dyn WorkflowEnginePort>
            ))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );
        let refused = failing
            .register_ephemeral(
                &tenant,
                &sender("pipeline-run"),
                VALID_WORKFLOW_YAML,
                EPHEMERAL_NAME,
                &version,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(refused, EphemeralRefusal::Unavailable(_)),
            "{refused:?}"
        );

        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let service = StandardRegisterWorkflowUseCase::new(
            repo.clone(),
            Arc::new(tokio::sync::RwLock::new(Some(
                engine.clone() as Arc<dyn WorkflowEnginePort>
            ))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );
        let registered = service
            .register_ephemeral(
                &tenant,
                &sender("pipeline-run"),
                VALID_WORKFLOW_YAML,
                EPHEMERAL_NAME,
                &version,
            )
            .await
            .expect("the same spec sent again registers");
        let held = engine.held.lock().unwrap().clone();
        assert_eq!(held.len(), 1);
        assert_eq!(
            held.values().next().unwrap(),
            &registered.workflow_id,
            "the worker holds the version stored"
        );
        let stored = repo
            .find_ephemeral_for_tenant(&tenant, EPHEMERAL_NAME, &version)
            .await
            .unwrap()
            .expect("the ephemeral version is stored");
        assert_eq!(stored.workflow.id.to_string(), registered.workflow_id);
    }

    /// Core's workflows beside the worker's table, as PostgreSQL holds both:
    /// the id a version is held under is read from what the worker was given.
    /// While `down`, a save fails, as when core stops after the worker stored
    /// the definition.
    struct BesideTheWorker {
        inner: InMemoryWorkflowRepository,
        worker: Arc<WorkerIndexEngine>,
        down: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl WorkflowRepository for BesideTheWorker {
        async fn definition_id_held(
            &self,
            tenant_id: &TenantId,
            name: &str,
            version: &str,
            _scope: &WorkflowScope,
        ) -> Result<Option<WorkflowId>, RepositoryError> {
            let key = (
                tenant_id.as_str().to_string(),
                name.to_string(),
                version.to_string(),
            );
            Ok(self
                .worker
                .held
                .lock()
                .unwrap()
                .get(&key)
                .map(|id| WorkflowId::from_string(id).expect("a workflow id")))
        }

        async fn save_for_tenant(
            &self,
            tenant_id: &TenantId,
            workflow: &Workflow,
        ) -> Result<(), RepositoryError> {
            if self.down.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(RepositoryError::Database("write failed".to_string()));
            }
            self.inner.save_for_tenant(tenant_id, workflow).await
        }

        async fn find_by_id_for_tenant(
            &self,
            tenant_id: &TenantId,
            id: WorkflowId,
        ) -> Result<Option<Workflow>, RepositoryError> {
            self.inner.find_by_id_for_tenant(tenant_id, id).await
        }

        async fn find_by_name_for_tenant(
            &self,
            tenant_id: &TenantId,
            name: &str,
        ) -> Result<Option<Workflow>, RepositoryError> {
            self.inner.find_by_name_for_tenant(tenant_id, name).await
        }

        async fn find_by_name_and_version_for_tenant(
            &self,
            tenant_id: &TenantId,
            name: &str,
            version: &str,
        ) -> Result<Option<Workflow>, RepositoryError> {
            self.inner
                .find_by_name_and_version_for_tenant(tenant_id, name, version)
                .await
        }

        async fn list_all_for_tenant(
            &self,
            tenant_id: &TenantId,
        ) -> Result<Vec<Workflow>, RepositoryError> {
            self.inner.list_all_for_tenant(tenant_id).await
        }

        async fn list_all(&self) -> Result<Vec<Workflow>, RepositoryError> {
            self.inner.list_all().await
        }

        async fn resolve_by_name(
            &self,
            tenant_id: &TenantId,
            name: &str,
        ) -> Result<Option<Workflow>, RepositoryError> {
            self.inner.resolve_by_name(tenant_id, name).await
        }

        async fn resolve_by_name_and_version(
            &self,
            tenant_id: &TenantId,
            name: &str,
            version: &str,
        ) -> Result<Option<Workflow>, RepositoryError> {
            self.inner
                .resolve_by_name_and_version(tenant_id, name, version)
                .await
        }

        async fn list_visible(
            &self,
            tenant_id: &TenantId,
        ) -> Result<Vec<Workflow>, RepositoryError> {
            self.inner.list_visible(tenant_id).await
        }

        async fn list_global(&self) -> Result<Vec<Workflow>, RepositoryError> {
            self.inner.list_global().await
        }

        async fn update_scope(
            &self,
            id: WorkflowId,
            new_scope: WorkflowScope,
            new_tenant_id: &TenantId,
        ) -> Result<(), RepositoryError> {
            self.inner.update_scope(id, new_scope, new_tenant_id).await
        }

        async fn list_by_name_for_tenant(
            &self,
            tenant_id: &TenantId,
            name: &str,
        ) -> Result<Vec<Workflow>, RepositoryError> {
            self.inner.list_by_name_for_tenant(tenant_id, name).await
        }

        async fn find_by_name_visible(
            &self,
            tenant_id: &TenantId,
            name: &str,
        ) -> Result<Option<Workflow>, RepositoryError> {
            self.inner.find_by_name_visible(tenant_id, name).await
        }

        async fn archive_superseded_global(
            &self,
            name: &str,
            keep_version: &str,
        ) -> Result<Vec<WorkflowId>, RepositoryError> {
            self.inner
                .archive_superseded_global(name, keep_version)
                .await
        }
    }

    fn beside_the_worker() -> (Arc<BesideTheWorker>, StandardRegisterWorkflowUseCase) {
        let worker = Arc::new(WorkerIndexEngine::default());
        let repo = Arc::new(BesideTheWorker {
            inner: InMemoryWorkflowRepository::new(),
            worker: worker.clone(),
            down: std::sync::atomic::AtomicBool::new(false),
        });
        let service = StandardRegisterWorkflowUseCase::new(
            repo.clone(),
            Arc::new(tokio::sync::RwLock::new(Some(
                worker as Arc<dyn WorkflowEnginePort>,
            ))),
            Arc::new(EventBus::new(8)),
            test_agent_service(),
        );
        (repo, service)
    }

    /// `VALID_WORKFLOW_YAML` at `version`, registered as a built-in is.
    async fn register_builtin(
        service: &StandardRegisterWorkflowUseCase,
        version: &str,
        force: bool,
    ) -> Result<RegisteredWorkflow> {
        service
            .register_workflow_for_tenant(
                &TenantId::system(),
                &VALID_WORKFLOW_YAML.replace("1.2.3", version),
                force,
                WorkflowScope::Global,
                &RegistrationConsent::default(),
            )
            .await
    }

    /// Core fails after the worker stored a new version: the next try
    /// registers the version under the id the worker holds.
    #[tokio::test]
    async fn a_version_whose_store_failed_registers_at_the_next_try() {
        let (repo, service) = beside_the_worker();
        for force in [true, false] {
            let version = if force { "2.0.0" } else { "2.1.0" };
            repo.down.store(true, std::sync::atomic::Ordering::SeqCst);
            register_builtin(&service, version, force)
                .await
                .expect_err("core could not store the version");
            let held = repo
                .definition_id_held(
                    &TenantId::system(),
                    "registration-test-workflow",
                    version,
                    &WorkflowScope::Global,
                )
                .await
                .unwrap()
                .expect("the worker stored the version");

            repo.down.store(false, std::sync::atomic::Ordering::SeqCst);
            let registered = register_builtin(&service, version, force)
                .await
                .expect("the next try registers the version");
            assert_eq!(registered.workflow_id, held.to_string());
            let stored = repo
                .find_by_name_for_tenant(&TenantId::system(), "registration-test-workflow")
                .await
                .unwrap()
                .expect("core stored the version");
            assert_eq!(stored.id, held);
            assert_eq!(stored.metadata.version.as_deref(), Some(version));
        }
    }

    /// An older version whose row is archived comes back under its own id
    /// when it is forced, and is refused as a version that exists when it is
    /// not.
    #[tokio::test]
    async fn an_older_version_registered_again_keeps_its_id() {
        let (repo, service) = beside_the_worker();
        let first = register_builtin(&service, "2.0.0", true).await.unwrap();
        register_builtin(&service, "2.1.0", true).await.unwrap();

        let refused = register_builtin(&service, "2.0.0", false)
            .await
            .expect_err("the version exists")
            .to_string();
        assert!(refused.contains("already exists"), "{refused}");

        let again = register_builtin(&service, "2.0.0", true)
            .await
            .expect("the older version registers again");
        assert_eq!(again.workflow_id, first.workflow_id);
        let live = repo
            .find_by_name_for_tenant(&TenantId::system(), "registration-test-workflow")
            .await
            .unwrap()
            .expect("one version is live");
        assert_eq!(live.id.to_string(), first.workflow_id);
    }
}

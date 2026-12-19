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
use crate::application::temporal_mapper::DEFAULT_WORKFLOW_VERSION;
use crate::domain::agent::AgentId;
use crate::domain::repository::WorkflowRepository;
use crate::domain::runtime_registry::StandardRuntimeRegistry;
use crate::domain::tenant::TenantId;
use crate::domain::vision::{ImageGenerationModels, NO_IMAGE_GENERATION_MODEL};
use crate::domain::workflow::{check_registration_consent, RegistrationConsent};
use crate::domain::workflow::{ActionNeed, StateKind, WorkflowScope};
use crate::infrastructure::event_bus::EventBus;
use crate::infrastructure::workflow_parser::WorkflowParser;
use anyhow::{Context, Result};
use async_trait::async_trait;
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
}

impl StandardRegisterWorkflowUseCase {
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

        // Step 1a: registering a version that runs calls `unattended` is the
        // consent to them, by the tenant's authority and with each warning
        // acknowledged (AEGIS ADR-164, Update of 2026-12-16, item 3).
        check_registration_consent(&workflow, consent)?;

        // Step 1b: a model step's `model:<class>/<name>` image becomes the
        // registry's pinned image before anything is stored or sent to the
        // worker, so the step container and its ContainerRunStarted event name
        // the digest that runs (ADR-143 M3, M7).
        workflow
            .resolve_model_images(self.runtime_registry.as_deref())
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        // Step 1c: an action that needs an image generation model registers
        // only on a node that has one (ADR-143 I5). The manifest cannot say
        // what the node holds, so this is the registration's check, not the
        // parse's.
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

        // Step 1a: Ensure every judge reference already exists before we try to
        // map or register the workflow, and resolve each to its agent id. A
        // judge is named by its name or by its agent id; the worker is given
        // the id, the only form ValidateWithJudges takes (AEGIS
        // security-audits/015 §7). This fails deterministically instead of
        // surfacing a runtime "judge agent not found" error later.
        let judge_references = workflow.referenced_judge_agents();
        let mut judge_ids: HashMap<String, AgentId> = HashMap::new();
        if !judge_references.is_empty() {
            let mut missing_judges = Vec::new();
            for judge_ref in judge_references {
                let judge_id = self
                    .resolve_judge(tenant_id, &judge_ref)
                    .await
                    .with_context(|| {
                        format!(
                            "Failed to resolve judge agent '{judge_ref}' in workflow '{workflow_name}'"
                        )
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
        }

        // Step 1b: Check for existing version if force=false
        if let Some(existing) = self
            .workflow_repository
            .find_by_name_for_tenant(tenant_id, &workflow_name)
            .await?
        {
            if existing.metadata.version == workflow.metadata.version {
                if !force {
                    anyhow::bail!(
                        "Workflow '{workflow_name}' with version '{workflow_version}' already exists. Create a new version or use 'force' to overwrite."
                    );
                }

                // Force-overwrites keep the original workflow identity stable so
                // downstream persistence and execution references stay aligned.
                workflow.id = existing.id;
            }
        }

        let workflow_id = workflow.id.to_string();

        // Step 2: Map to Temporal definition via anti-corruption layer
        let mut temporal_definition =
            crate::application::temporal_mapper::TemporalWorkflowMapper::to_temporal_definition(
                &workflow, tenant_id,
            )
            .context("Failed to map workflow to Temporal definition")?;

        // Step 2b: Resolve agent name references → UUIDs in all Agent states.
        // Workflow YAML references agents by human-readable name (e.g. `agent: coder`);
        // the Temporal worker and gRPC ExecuteAgent handler require a UUID. Resolving
        // at deploy time gives a clear error message rather than a silent runtime failure.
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
                                format!("Failed to resolve agent '{name}' in state '{state_name}'")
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

        // Step 2c: every judge, and every pre-execution validator, which the
        // worker also runs through ValidateWithJudges, reaches the worker as
        // its agent id.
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

        // Step 3: Register with Temporal via HTTP to TypeScript worker
        let engine = {
            let lock = self.workflow_engine.read().await;
            lock.clone()
                .ok_or_else(|| anyhow::anyhow!("Workflow engine not connected yet"))?
        };

        engine
            .register_workflow(&temporal_definition)
            .await
            .context("Failed to register workflow with Temporal server")?;

        // Step 4: Persist workflow to repository
        self.workflow_repository
            .save_for_tenant(tenant_id, &workflow)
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
        })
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
}

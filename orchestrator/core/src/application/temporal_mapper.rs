// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Temporal Workflow Mapper
//!
//! Anti-Corruption Layer that translates AEGIS Workflow domain objects
//! to Temporal workflow definitions (JSON format for TypeScript worker).
//!
//! # Architectural Role
//!
//! This mapper sits in the **Application Layer** and serves as the boundary between:
//! - **Domain Layer**: Pure business logic (Workflow aggregate, validation)
//! - **Infrastructure Layer**: Temporal execution engine (TypeScript worker)
//!
//! # DDD Pattern: Anti-Corruption Layer
//!
//! The domain model has NO knowledge of Temporal. This mapper ensures that:
//! 1. Domain invariants are preserved
//! 2. Temporal-specific concepts don't leak into domain
//! 3. Infrastructure can be swapped without touching domain
//!
//! # Related ADR
//!
//! - ADR-022: Temporal Workflow Engine Integration
//!
//! # Architecture
//!
//! - **Layer:** Application Layer
//! - **Purpose:** Implements internal responsibilities for temporal mapper

use crate::domain::tenant::TenantId;
use crate::domain::workflow::*;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const DEFAULT_WORKFLOW_VERSION: &str = "1.0.0";

// ============================================================================
// Temporal Workflow Definition (Target Format)
// ============================================================================

/// Temporal Workflow Definition in JSON format
///
/// This structure is sent to the TypeScript Temporal Worker via HTTP API.
/// The worker dynamically generates TypeScript workflow functions from this definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemporalWorkflowDefinition {
    pub workflow_id: String,
    pub tenant_id: String,
    pub name: String,
    pub version: String,
    pub initial_state: String,
    pub context: HashMap<String, serde_json::Value>,
    pub states: HashMap<String, TemporalWorkflowState>,
    /// Full storage configuration forwarded to the TypeScript worker.
    /// Includes workspace provisioning and shared volume declarations (WORKFLOW_MANIFEST_SPEC_V1).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec_storage: Option<crate::domain::workflow::WorkflowStorageSpec>,
    /// Visibility scope for this workflow definition (ADR-076).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,

    /// Maximum total state transitions before the workflow terminates.
    /// Default: 50. Ceiling: 100.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_total_transitions: Option<u32>,

    /// The longest a run may take, in whole seconds (`"7200s"`); the worker
    /// bounds a run at six hours without it (AEGIS ADR-015, Update of
    /// 2026-12-23).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<String>,

    /// Optional JSON Schema describing the workflow's structured output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<serde_json::Value>,

    /// Optional Handlebars template mapping blackboard values to output fields.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_template: Option<serde_json::Value>,

    /// The run's concurrency group (AEGIS ADR-050, Update of 2026-12-19, E4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<crate::domain::workflow::ConcurrencyGroup>,
}

/// A container state's service as the worker sends it on StartStateServices:
/// the manifest's fields, its `network` in the wire form a step's has (AEGIS
/// ADR-169, Update of 2026-12-19, where a service is declared).
fn service_wire_json(service: &crate::domain::workflow::ContainerService) -> serde_json::Value {
    let mut json = serde_json::to_value(service).unwrap_or(serde_json::Value::Null);
    if let (Some(object), Some(policy)) = (json.as_object_mut(), service.network.as_ref()) {
        object.insert(
            "network".to_string(),
            crate::infrastructure::network_layer::wire::policy_wire_json(policy),
        );
    }
    json
}

/// Individual state in Temporal workflow
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemporalWorkflowState {
    pub kind: String, // "Agent" | "System" | "Action" | "Human" | "ParallelAgents" | ...

    // Agent-specific fields
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isolation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<String>,

    // Agent inner-loop validation (ADR-016 / ADR-017)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub judges: Option<Vec<TemporalJudgeConfig>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_iterations: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_execution_validator: Option<String>,

    // System-specific fields
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,

    // Action-specific fields (AEGIS ADR-142 A7): the action's literal and its
    // argument templates, rendered by the worker.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<HashMap<String, String>>,

    // Human-specific fields
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_response: Option<String>,

    // ParallelAgents-specific fields
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agents: Option<Vec<TemporalParallelAgentConfig>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consensus: Option<TemporalConsensusConfig>,
    /// External judge agents for ParallelAgents consensus validation (ADR-016)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub judges_for_parallel: Option<Vec<TemporalJudgeConfig>>,

    // ContainerRun-specific fields (ADR-050)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_run_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_run_image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_run_image_pull_policy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_run_command: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_run_env: Option<HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_run_workdir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_run_volumes: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_run_resources: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_run_registry_credentials: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_run_retry: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_run_shell: Option<bool>,
    /// If true, container root filesystem is mounted read-only (ADR-087 D5).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_run_read_only_root_filesystem: Option<bool>,
    /// User the container process runs as (ADR-087 D5).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_run_run_as_user: Option<String>,
    /// The state's network policy as it runs: its own `network`, or the
    /// workflow's `spec.network` it narrows (AEGIS ADR-169 D1), in the
    /// request's wire form. The worker sends it on the step's request as it
    /// reads it; the orchestrator validates it again and bounds it by the
    /// run's context. Each parallel step carries its own as `network`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_run_network: Option<serde_json::Value>,

    // ParallelContainerRun-specific fields (ADR-050)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel_container_steps: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel_container_completion: Option<String>,

    // ── Subworkflow-specific (ADR-065) ──────────────────────────────
    /// Child workflow identifier (name or UUID)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subworkflow_id: Option<String>,

    /// Execution mode: "blocking" or "fire_and_forget"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subworkflow_mode: Option<String>,

    /// Blackboard key for child result (blocking mode only)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subworkflow_result_key: Option<String>,

    /// Optional Handlebars input template for the child workflow
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subworkflow_input: Option<String>,

    /// An `image.build` state's build, as its manifest writes it (AEGIS
    /// ADR-162 D1, Update of 2026-12-19), its network as it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_build: Option<serde_json::Value>,

    // Output handler (ADR-103)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_handler: Option<serde_json::Value>,

    /// Maximum number of times this state can be visited in the FSM loop.
    /// Default: 5. Ceiling: 20.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_state_visits: Option<u32>,

    /// How the run ends in this terminal state; sent only when `failed`.
    #[serde(default, skip_serializing_if = "StateOutcome::is_completed")]
    pub outcome: StateOutcome,

    /// The states this one needs (AEGIS ADR-015, Update of 2026-12-19); sent
    /// only when it names some.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,

    /// A concurrency group held only while this state runs (AEGIS ADR-050,
    /// Update of 2026-12-19, E4); sent only when the state declares one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<crate::domain::workflow::ConcurrencyGroup>,

    /// The state's services, which the worker starts before its steps and
    /// stops when it ends (AEGIS ADR-169, Update of 2026-12-19); sent only
    /// when the state declares some.
    /// Each as the manifest declares it, its `network` in the step
    /// request's wire form, as a step's is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<serde_json::Value>,

    /// A `ContainerRun` state's dependency cache (AEGIS ADR-050 E7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<crate::domain::workflow::StepCache>,

    /// A `ContainerRun` state's run artifacts (AEGIS ADR-050 E8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<crate::domain::workflow::StepArtifacts>,

    /// The deploy environment the state's run enters before it starts
    /// (Carbon Forge ADR-0217 D3.9); sent only when the state names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,

    // Transitions
    pub transitions: Vec<TemporalTransitionRule>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemporalJudgeConfig {
    pub agent_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_template: Option<String>,
    pub weight: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemporalParallelAgentConfig {
    pub agent: String,
    pub input: String,
    pub weight: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemporalConsensusConfig {
    pub strategy: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agreement: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub n: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemporalTransitionRule {
    pub condition: String,
    pub target: Option<String>, // null for terminal states
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expression: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
}

// ============================================================================
// Temporal Workflow Mapper
// ============================================================================

pub struct TemporalWorkflowMapper;

impl TemporalWorkflowMapper {
    /// Convert AEGIS Workflow domain object to Temporal workflow definition
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let workflow = Workflow::new(metadata, spec)?;
    /// let temporal_def = TemporalWorkflowMapper::to_temporal_definition(
    ///     &workflow,
    ///     &TenantId::consumer(),
    /// )?;
    /// ```
    pub fn to_temporal_definition(
        workflow: &Workflow,
        tenant_id: &TenantId,
    ) -> Result<TemporalWorkflowDefinition> {
        // Map states
        let mut temporal_states = HashMap::new();
        for (state_name, state) in &workflow.spec.states {
            let state = Self::with_effective_network(workflow, state_name.as_str(), state)?;
            let mut temporal_state = Self::map_workflow_state(&state)?;
            temporal_state.needs = state
                .needs
                .iter()
                .map(|needed| needed.as_str().to_string())
                .collect();
            temporal_state.concurrency = state.concurrency.clone();
            temporal_state.services = state.services.iter().map(service_wire_json).collect();
            temporal_state.cache = state.cache.clone();
            temporal_state.artifacts = state.artifacts.clone();
            temporal_state.environment = state.environment.clone();
            temporal_states.insert(state_name.as_str().to_string(), temporal_state);
        }

        Ok(TemporalWorkflowDefinition {
            workflow_id: workflow.id.to_string(),
            tenant_id: tenant_id.as_str().to_string(),
            name: workflow.metadata.name.clone(),
            version: workflow
                .metadata
                .version
                .clone()
                .unwrap_or_else(|| DEFAULT_WORKFLOW_VERSION.to_string()),
            initial_state: workflow.spec.initial_state.as_str().to_string(),
            context: workflow.spec.context.clone(),
            states: temporal_states,
            spec_storage: if workflow.spec.storage.workspace.is_some()
                || !workflow.spec.storage.shared_volumes.is_empty()
            {
                Some(workflow.spec.storage.clone())
            } else {
                None
            },
            scope: Some(match &workflow.scope {
                WorkflowScope::Global => "global".to_string(),
                WorkflowScope::Tenant => "tenant".to_string(),
            }),
            max_total_transitions: workflow.spec.max_total_transitions,
            timeout: workflow
                .spec
                .timeout
                .map(|limit| format!("{}s", limit.as_secs())),
            output_schema: workflow.metadata.output_schema.clone(),
            output_template: workflow.metadata.output_template.clone(),
            concurrency: workflow.spec.concurrency.clone(),
        })
    }

    /// `state` with each container's network policy as it runs: the
    /// state's own, or the workflow's `spec.network` it narrows (ADR-169 D1).
    fn with_effective_network(
        workflow: &Workflow,
        state_name: &str,
        state: &WorkflowState,
    ) -> Result<WorkflowState> {
        use crate::domain::network_policy::NetworkPolicy;
        let declared = workflow.spec.network.as_ref();
        let mut state = state.clone();
        match &mut state.kind {
            StateKind::ContainerRun { network, .. } => {
                let effective = NetworkPolicy::for_state(declared, state_name, network.as_deref())
                    .map_err(anyhow::Error::msg)?;
                *network = (effective != NetworkPolicy::deny_all()).then(|| Box::new(effective));
            }
            StateKind::ImageBuild { network, .. } => {
                let effective = NetworkPolicy::for_state(declared, state_name, network.as_deref())
                    .map_err(anyhow::Error::msg)?;
                *network = (effective != NetworkPolicy::deny_all()).then(|| Box::new(effective));
            }
            StateKind::ParallelContainerRun { steps, .. } => {
                for step in steps {
                    let effective = NetworkPolicy::for_state(
                        declared,
                        &format!("{state_name}.{}", step.name),
                        step.network.as_ref(),
                    )
                    .map_err(anyhow::Error::msg)?;
                    step.network = (effective != NetworkPolicy::deny_all()).then_some(effective);
                }
            }
            _ => {}
        }
        Ok(state)
    }

    /// Map WorkflowState to TemporalWorkflowState
    fn map_workflow_state(state: &WorkflowState) -> Result<TemporalWorkflowState> {
        // Map transitions — common to all state kinds
        let transitions = state
            .transitions
            .iter()
            .map(Self::map_transition_rule)
            .collect::<Result<Vec<_>>>()?;

        let timeout = state.timeout.map(|d| format!("{}s", d.as_secs()));

        match &state.kind {
            StateKind::Agent {
                agent,
                input,
                intent,
                isolation,
                judges,
                max_iterations,
                pre_execution_validator,
                output_handler,
            } => {
                let mapped_judges = if judges.is_empty() {
                    None
                } else {
                    Some(
                        judges
                            .iter()
                            .map(|j| TemporalJudgeConfig {
                                agent_id: j.agent_id.clone(),
                                input_template: j.input_template.clone(),
                                weight: j.weight,
                            })
                            .collect(),
                    )
                };

                Ok(TemporalWorkflowState {
                    kind: "Agent".to_string(),
                    agent: Some(agent.clone()),
                    input: Some(input.clone()),
                    intent: intent.clone(),
                    isolation: isolation.map(Self::map_isolation_mode),
                    timeout,
                    judges: mapped_judges,
                    max_iterations: *max_iterations,
                    pre_execution_validator: pre_execution_validator.clone(),
                    command: None,
                    env: None,
                    workdir: None,
                    action: None,
                    args: None,
                    prompt: None,
                    default_response: None,
                    agents: None,
                    consensus: None,
                    judges_for_parallel: None,
                    container_run_name: None,
                    container_run_image: None,
                    container_run_image_pull_policy: None,
                    container_run_command: None,
                    container_run_env: None,
                    container_run_workdir: None,
                    container_run_volumes: None,
                    container_run_resources: None,
                    container_run_registry_credentials: None,
                    container_run_retry: None,
                    container_run_shell: None,
                    container_run_read_only_root_filesystem: None,
                    container_run_run_as_user: None,
                    container_run_network: None,
                    parallel_container_steps: None,
                    parallel_container_completion: None,
                    subworkflow_id: None,
                    subworkflow_mode: None,
                    subworkflow_result_key: None,
                    subworkflow_input: None,
                    image_build: None,
                    output_handler: output_handler
                        .as_ref()
                        .map(|h| serde_json::to_value(h).unwrap_or(serde_json::Value::Null)),
                    max_state_visits: state.max_state_visits,
                    outcome: state.outcome,
                    needs: Vec::new(),
                    concurrency: None,
                    transitions,
                    services: Vec::new(),
                    cache: None,
                    artifacts: None,
                    environment: None,
                })
            }

            StateKind::System {
                command,
                env,
                workdir,
            } => Ok(TemporalWorkflowState {
                kind: "System".to_string(),
                agent: None,
                input: None,
                intent: None,
                isolation: None,
                timeout,
                judges: None,
                max_iterations: None,
                pre_execution_validator: None,
                command: Some(command.clone()),
                env: Some(env.clone()),
                workdir: workdir.clone(),
                action: None,
                args: None,
                prompt: None,
                default_response: None,
                agents: None,
                consensus: None,
                judges_for_parallel: None,
                container_run_name: None,
                container_run_image: None,
                container_run_image_pull_policy: None,
                container_run_command: None,
                container_run_env: None,
                container_run_workdir: None,
                container_run_volumes: None,
                container_run_resources: None,
                container_run_registry_credentials: None,
                container_run_retry: None,
                container_run_shell: None,
                container_run_read_only_root_filesystem: None,
                container_run_run_as_user: None,
                container_run_network: None,
                parallel_container_steps: None,
                parallel_container_completion: None,
                subworkflow_id: None,
                subworkflow_mode: None,
                subworkflow_result_key: None,
                subworkflow_input: None,
                image_build: None,
                output_handler: None,
                max_state_visits: state.max_state_visits,
                outcome: state.outcome,
                needs: Vec::new(),
                concurrency: None,
                transitions,
                services: Vec::new(),
                cache: None,
                artifacts: None,
                environment: None,
            }),

            // The worker dispatches on `action` and renders `args`
            // (AEGIS ADR-142 A7).
            StateKind::Action { action, args, .. } => Ok(TemporalWorkflowState {
                kind: "Action".to_string(),
                agent: None,
                input: None,
                intent: None,
                isolation: None,
                timeout,
                judges: None,
                max_iterations: None,
                pre_execution_validator: None,
                command: None,
                env: None,
                workdir: None,
                action: Some(action.as_str().to_string()),
                args: Some(args.clone()),
                prompt: None,
                default_response: None,
                agents: None,
                consensus: None,
                judges_for_parallel: None,
                container_run_name: None,
                container_run_image: None,
                container_run_image_pull_policy: None,
                container_run_command: None,
                container_run_env: None,
                container_run_workdir: None,
                container_run_volumes: None,
                container_run_resources: None,
                container_run_registry_credentials: None,
                container_run_retry: None,
                container_run_shell: None,
                container_run_read_only_root_filesystem: None,
                container_run_run_as_user: None,
                container_run_network: None,
                parallel_container_steps: None,
                parallel_container_completion: None,
                subworkflow_id: None,
                subworkflow_mode: None,
                subworkflow_result_key: None,
                subworkflow_input: None,
                image_build: None,
                output_handler: None,
                max_state_visits: state.max_state_visits,
                outcome: state.outcome,
                needs: Vec::new(),
                concurrency: None,
                transitions,
                services: Vec::new(),
                cache: None,
                artifacts: None,
                environment: None,
            }),

            StateKind::Human {
                prompt,
                default_response,
            } => Ok(TemporalWorkflowState {
                kind: "Human".to_string(),
                agent: None,
                input: None,
                intent: None,
                isolation: None,
                timeout,
                judges: None,
                max_iterations: None,
                pre_execution_validator: None,
                command: None,
                env: None,
                workdir: None,
                action: None,
                args: None,
                prompt: Some(prompt.clone()),
                default_response: default_response.clone(),
                agents: None,
                consensus: None,
                judges_for_parallel: None,
                container_run_name: None,
                container_run_image: None,
                container_run_image_pull_policy: None,
                container_run_command: None,
                container_run_env: None,
                container_run_workdir: None,
                container_run_volumes: None,
                container_run_resources: None,
                container_run_registry_credentials: None,
                container_run_retry: None,
                container_run_shell: None,
                container_run_read_only_root_filesystem: None,
                container_run_run_as_user: None,
                container_run_network: None,
                parallel_container_steps: None,
                parallel_container_completion: None,
                subworkflow_id: None,
                subworkflow_mode: None,
                subworkflow_result_key: None,
                subworkflow_input: None,
                image_build: None,
                output_handler: None,
                max_state_visits: state.max_state_visits,
                outcome: state.outcome,
                needs: Vec::new(),
                concurrency: None,
                transitions,
                services: Vec::new(),
                cache: None,
                artifacts: None,
                environment: None,
            }),

            StateKind::ParallelAgents {
                agents,
                consensus,
                judges_for_parallel,
                output_handler,
            } => {
                let temporal_agents = agents
                    .iter()
                    .map(|a| TemporalParallelAgentConfig {
                        agent: a.agent.clone(),
                        input: a.input.clone(),
                        weight: a.weight,
                    })
                    .collect();

                let temporal_consensus = TemporalConsensusConfig {
                    strategy: Self::map_consensus_strategy(consensus.strategy),
                    threshold: consensus.threshold,
                    agreement: consensus.min_agreement_confidence,
                    n: consensus.n,
                };

                let mapped_judges_for_parallel = if judges_for_parallel.is_empty() {
                    None
                } else {
                    Some(
                        judges_for_parallel
                            .iter()
                            .map(|j| TemporalJudgeConfig {
                                agent_id: j.agent_id.clone(),
                                input_template: j.input_template.clone(),
                                weight: j.weight,
                            })
                            .collect(),
                    )
                };

                Ok(TemporalWorkflowState {
                    kind: "ParallelAgents".to_string(),
                    agent: None,
                    input: None,
                    intent: None,
                    isolation: None,
                    timeout,
                    judges: None,
                    max_iterations: None,
                    pre_execution_validator: None,
                    command: None,
                    env: None,
                    workdir: None,
                    action: None,
                    args: None,
                    prompt: None,
                    default_response: None,
                    agents: Some(temporal_agents),
                    consensus: Some(temporal_consensus),
                    judges_for_parallel: mapped_judges_for_parallel,
                    container_run_name: None,
                    container_run_image: None,
                    container_run_image_pull_policy: None,
                    container_run_command: None,
                    container_run_env: None,
                    container_run_workdir: None,
                    container_run_volumes: None,
                    container_run_resources: None,
                    container_run_registry_credentials: None,
                    container_run_retry: None,
                    container_run_shell: None,
                    container_run_read_only_root_filesystem: None,
                    container_run_run_as_user: None,
                    container_run_network: None,
                    parallel_container_steps: None,
                    parallel_container_completion: None,
                    subworkflow_id: None,
                    subworkflow_mode: None,
                    subworkflow_result_key: None,
                    subworkflow_input: None,
                    image_build: None,
                    output_handler: output_handler
                        .as_ref()
                        .map(|h| serde_json::to_value(h).unwrap_or(serde_json::Value::Null)),
                    max_state_visits: state.max_state_visits,
                    outcome: state.outcome,
                    needs: Vec::new(),
                    concurrency: None,
                    transitions,
                    services: Vec::new(),
                    cache: None,
                    artifacts: None,
                    environment: None,
                })
            }

            StateKind::ContainerRun {
                name,
                image,
                image_pull_policy,
                command,
                env,
                workdir,
                volumes,
                resources,
                registry_credentials,
                retry,
                shell,
                read_only_root_filesystem,
                run_as_user,
                network,
                output_handler,
                // Where a run is, core settles at its start and at each step.
                runner: _,
            } => {
                let pull_policy_str = image_pull_policy.as_ref().map(|p| match p {
                    crate::domain::agent::ImagePullPolicy::Always => "always".to_string(),
                    crate::domain::agent::ImagePullPolicy::IfNotPresent => {
                        "if_not_present".to_string()
                    }
                    crate::domain::agent::ImagePullPolicy::Never => "never".to_string(),
                });

                Ok(TemporalWorkflowState {
                    kind: "ContainerRun".to_string(),
                    agent: None,
                    input: None,
                    intent: None,
                    isolation: None,
                    timeout,
                    judges: None,
                    max_iterations: None,
                    pre_execution_validator: None,
                    command: None,
                    env: None,
                    workdir: None,
                    action: None,
                    args: None,
                    prompt: None,
                    default_response: None,
                    agents: None,
                    consensus: None,
                    judges_for_parallel: None,
                    container_run_name: Some(name.clone()),
                    container_run_image: Some(image.clone()),
                    container_run_image_pull_policy: pull_policy_str,
                    container_run_command: Some(command.clone()),
                    container_run_env: Some(env.clone()),
                    container_run_workdir: workdir.clone(),
                    container_run_volumes: Some(
                        serde_json::to_value(volumes).unwrap_or(serde_json::json!([])),
                    ),
                    container_run_resources: resources
                        .as_ref()
                        .map(|r| serde_json::to_value(r).unwrap_or(serde_json::json!({}))),
                    container_run_registry_credentials: registry_credentials.clone(),
                    container_run_retry: retry
                        .as_ref()
                        .map(|r| serde_json::to_value(r).unwrap_or(serde_json::json!({}))),
                    container_run_shell: Some(*shell),
                    container_run_read_only_root_filesystem: Some(*read_only_root_filesystem),
                    container_run_run_as_user: run_as_user.clone(),
                    container_run_network: network
                        .as_deref()
                        .map(crate::infrastructure::network_layer::wire::policy_wire_json),
                    parallel_container_steps: None,
                    parallel_container_completion: None,
                    subworkflow_id: None,
                    subworkflow_mode: None,
                    subworkflow_result_key: None,
                    subworkflow_input: None,
                    image_build: None,
                    output_handler: output_handler
                        .as_ref()
                        .map(|h| serde_json::to_value(h).unwrap_or(serde_json::Value::Null)),
                    max_state_visits: state.max_state_visits,
                    outcome: state.outcome,
                    needs: Vec::new(),
                    concurrency: None,
                    transitions,
                    services: Vec::new(),
                    cache: None,
                    artifacts: None,
                    environment: None,
                })
            }

            StateKind::ParallelContainerRun {
                steps,
                completion,
                runner: _,
            } => {
                let completion_str = match completion {
                    ParallelCompletionStrategy::AllSucceed => "all_succeed",
                    ParallelCompletionStrategy::AnySucceed => "any_succeed",
                    ParallelCompletionStrategy::BestEffort => "best_effort",
                }
                .to_string();

                Ok(TemporalWorkflowState {
                    kind: "ParallelContainerRun".to_string(),
                    agent: None,
                    input: None,
                    intent: None,
                    isolation: None,
                    timeout,
                    judges: None,
                    max_iterations: None,
                    pre_execution_validator: None,
                    command: None,
                    env: None,
                    workdir: None,
                    action: None,
                    args: None,
                    prompt: None,
                    default_response: None,
                    agents: None,
                    consensus: None,
                    judges_for_parallel: None,
                    container_run_name: None,
                    container_run_image: None,
                    container_run_image_pull_policy: None,
                    container_run_command: None,
                    container_run_env: None,
                    container_run_workdir: None,
                    container_run_volumes: None,
                    container_run_resources: None,
                    container_run_registry_credentials: None,
                    container_run_retry: None,
                    container_run_shell: None,
                    container_run_read_only_root_filesystem: None,
                    container_run_run_as_user: None,
                    container_run_network: None,
                    parallel_container_steps: Some(serde_json::Value::Array(
                        steps
                            .iter()
                            .map(|step| {
                                let mut value =
                                    serde_json::to_value(step).unwrap_or(serde_json::json!({}));
                                if let Some(object) = value.as_object_mut() {
                                    match &step.network {
                                        Some(policy) => object.insert(
                                            "network".to_string(),
                                            crate::infrastructure::network_layer::wire::policy_wire_json(policy),
                                        ),
                                        None => object.remove("network"),
                                    };
                                }
                                value
                            })
                            .collect(),
                    )),
                    parallel_container_completion: Some(completion_str),
                    subworkflow_id: None,
                    subworkflow_mode: None,
                    subworkflow_result_key: None,
                    subworkflow_input: None,
                    image_build: None,
                    output_handler: None,
                    max_state_visits: state.max_state_visits,
                    outcome: state.outcome,
                    needs: Vec::new(),
                    concurrency: None,
                    transitions,
                    services: Vec::new(),
                    cache: None,
                    artifacts: None,
                    environment: None,
                })
            }

            StateKind::ImageBuild {
                name,
                source,
                context,
                file,
                target,
                platforms,
                build_args,
                destination,
                network,
            } => {
                let mut build = serde_json::Map::new();
                build.insert("name".into(), name.clone().into());
                build.insert(
                    "source".into(),
                    serde_json::json!({ "tree": source.tree, "revision": source.revision }),
                );
                build.insert("context".into(), context.clone().into());
                build.insert("file".into(), file.clone().into());
                if let Some(target) = target {
                    build.insert("target".into(), target.clone().into());
                }
                build.insert("platforms".into(), serde_json::json!(platforms));
                build.insert("build_args".into(), serde_json::json!(build_args));
                build.insert("destination".into(), destination.clone().into());
                if let Some(network) = network.as_deref() {
                    build.insert(
                        "network".into(),
                        crate::infrastructure::network_layer::wire::policy_wire_json(network),
                    );
                }
                Ok(TemporalWorkflowState {
                    kind: "ImageBuild".to_string(),
                    agent: None,
                    input: None,
                    intent: None,
                    isolation: None,
                    timeout,
                    judges: None,
                    max_iterations: None,
                    pre_execution_validator: None,
                    command: None,
                    env: None,
                    workdir: None,
                    action: None,
                    args: None,
                    prompt: None,
                    default_response: None,
                    agents: None,
                    consensus: None,
                    judges_for_parallel: None,
                    container_run_name: None,
                    container_run_image: None,
                    container_run_image_pull_policy: None,
                    container_run_command: None,
                    container_run_env: None,
                    container_run_workdir: None,
                    container_run_volumes: None,
                    container_run_resources: None,
                    container_run_registry_credentials: None,
                    container_run_retry: None,
                    container_run_shell: None,
                    container_run_read_only_root_filesystem: None,
                    container_run_run_as_user: None,
                    container_run_network: None,
                    parallel_container_steps: None,
                    parallel_container_completion: None,
                    subworkflow_id: None,
                    subworkflow_mode: None,
                    subworkflow_result_key: None,
                    subworkflow_input: None,
                    image_build: Some(serde_json::Value::Object(build)),
                    output_handler: None,
                    max_state_visits: state.max_state_visits,
                    outcome: state.outcome,
                    needs: Vec::new(),
                    concurrency: None,
                    transitions,
                    services: Vec::new(),
                    cache: None,
                    artifacts: None,
                    environment: None,
                })
            }

            StateKind::Subworkflow {
                workflow_id,
                mode,
                result_key,
                input,
            } => {
                let mode_str = match mode {
                    crate::domain::workflow::SubworkflowMode::Blocking => "blocking",
                    crate::domain::workflow::SubworkflowMode::FireAndForget => "fire_and_forget",
                };
                Ok(TemporalWorkflowState {
                    kind: "Subworkflow".to_string(),
                    // Agent fields
                    agent: None,
                    input: None,
                    intent: None,
                    isolation: None,
                    timeout: state.timeout.map(|d| format!("{}s", d.as_secs())),
                    judges: None,
                    max_iterations: None,
                    pre_execution_validator: None,
                    // System fields
                    command: None,
                    env: None,
                    workdir: None,
                    action: None,
                    args: None,
                    // Human fields
                    prompt: None,
                    default_response: None,
                    // ParallelAgents fields
                    agents: None,
                    consensus: None,
                    judges_for_parallel: None,
                    // ContainerRun fields
                    container_run_name: None,
                    container_run_image: None,
                    container_run_image_pull_policy: None,
                    container_run_command: None,
                    container_run_env: None,
                    container_run_workdir: None,
                    container_run_volumes: None,
                    container_run_resources: None,
                    container_run_registry_credentials: None,
                    container_run_retry: None,
                    container_run_shell: None,
                    container_run_read_only_root_filesystem: None,
                    container_run_run_as_user: None,
                    container_run_network: None,
                    // ParallelContainerRun fields
                    parallel_container_steps: None,
                    parallel_container_completion: None,
                    // Subworkflow fields (ADR-065)
                    subworkflow_id: Some(workflow_id.clone()),
                    subworkflow_mode: Some(mode_str.to_string()),
                    subworkflow_result_key: result_key.clone(),
                    subworkflow_input: input.clone(),
                    image_build: None,
                    // Output handler (ADR-103): Subworkflow states do not carry an output_handler
                    output_handler: None,
                    // Transitions
                    max_state_visits: state.max_state_visits,
                    outcome: state.outcome,
                    needs: Vec::new(),
                    concurrency: None,
                    transitions,
                    services: Vec::new(),
                    cache: None,
                    artifacts: None,
                    environment: None,
                })
            }
        }
    }

    /// Map TransitionRule to TemporalTransitionRule
    fn map_transition_rule(rule: &TransitionRule) -> Result<TemporalTransitionRule> {
        let (condition, threshold, min, max, exit_code, value, expression) = match &rule.condition {
            TransitionCondition::Always => {
                ("always".to_string(), None, None, None, None, None, None)
            }
            TransitionCondition::OnSuccess => {
                ("on_success".to_string(), None, None, None, None, None, None)
            }
            TransitionCondition::OnFailure => {
                ("on_failure".to_string(), None, None, None, None, None, None)
            }
            TransitionCondition::ExitCodeZero => (
                "exit_code_zero".to_string(),
                None,
                None,
                None,
                None,
                None,
                None,
            ),
            TransitionCondition::ExitCodeNonZero => (
                "exit_code_non_zero".to_string(),
                None,
                None,
                None,
                None,
                None,
                None,
            ),
            TransitionCondition::ExitCode { value: v } => (
                "exit_code".to_string(),
                None,
                None,
                None,
                Some(*v),
                None,
                None,
            ),
            TransitionCondition::ScoreAbove { threshold: t } => (
                "score_above".to_string(),
                Some(*t),
                None,
                None,
                None,
                None,
                None,
            ),
            TransitionCondition::ScoreBelow { threshold: t } => (
                "score_below".to_string(),
                Some(*t),
                None,
                None,
                None,
                None,
                None,
            ),
            TransitionCondition::ScoreBetween { min: mi, max: ma } => (
                "score_between".to_string(),
                None,
                Some(*mi),
                Some(*ma),
                None,
                None,
                None,
            ),
            TransitionCondition::ConfidenceAbove { threshold: t } => (
                "confidence_above".to_string(),
                Some(*t),
                None,
                None,
                None,
                None,
                None,
            ),
            TransitionCondition::ScoreAndConfidenceAbove { threshold: t } => (
                "score_and_confidence_above".to_string(),
                Some(*t),
                None,
                None,
                None,
                None,
                None,
            ),
            TransitionCondition::Consensus {
                threshold: t,
                agreement: a,
            } => (
                "consensus".to_string(),
                Some(*t),
                Some(*a),
                None,
                None,
                None,
                None,
            ),
            TransitionCondition::AllApproved => (
                "all_approved".to_string(),
                None,
                None,
                None,
                None,
                None,
                None,
            ),
            TransitionCondition::AnyRejected => (
                "any_rejected".to_string(),
                None,
                None,
                None,
                None,
                None,
                None,
            ),
            TransitionCondition::InputEquals { value: v } => (
                "input_equals".to_string(),
                None,
                None,
                None,
                None,
                Some(v.clone()),
                None,
            ),
            TransitionCondition::InputEqualsYes => (
                "input_equals_yes".to_string(),
                None,
                None,
                None,
                None,
                None,
                None,
            ),
            TransitionCondition::InputEqualsNo => (
                "input_equals_no".to_string(),
                None,
                None,
                None,
                None,
                None,
                None,
            ),
            TransitionCondition::Custom { expression: expr } => (
                "custom".to_string(),
                None,
                None,
                None,
                None,
                None,
                Some(expr.clone()),
            ),
        };

        Ok(TemporalTransitionRule {
            condition,
            target: Some(rule.target.as_str().to_string()),
            threshold,
            min,
            max,
            exit_code,
            value,
            expression,
            feedback: rule.feedback.clone(),
        })
    }

    /// Map IsolationMode to string
    fn map_isolation_mode(mode: IsolationMode) -> String {
        match mode {
            IsolationMode::Inherit => "inherit".to_string(),
            IsolationMode::Firecracker => "firecracker".to_string(),
            IsolationMode::Docker => "docker".to_string(),
            IsolationMode::Process => "process".to_string(),
        }
    }

    /// Map ConsensusStrategy to string
    fn map_consensus_strategy(strategy: ConsensusStrategy) -> String {
        match strategy {
            ConsensusStrategy::WeightedAverage => "weighted_average".to_string(),
            ConsensusStrategy::Majority => "majority_vote".to_string(),
            ConsensusStrategy::Unanimous => "unanimous".to_string(),
            ConsensusStrategy::BestOfN => "best_of_n".to_string(),
        }
    }

    /// Validate Handlebars templates in workflow
    ///
    /// This ensures all templates can be parsed before sending to TypeScript worker
    pub fn validate_templates(workflow: &Workflow) -> Result<()> {
        let handlebars = handlebars::Handlebars::new();

        for (state_name, state) in &workflow.spec.states {
            match &state.kind {
                StateKind::Agent { input, .. } => {
                    handlebars
                        .render_template(input, &serde_json::json!({}))
                        .with_context(|| {
                            format!("Invalid template in state {state_name}: {input}")
                        })?;
                }
                StateKind::System { env, .. } => {
                    for (key, value) in env {
                        handlebars
                            .render_template(value, &serde_json::json!({}))
                            .with_context(|| {
                                format!("Invalid template in state {state_name} env {key}: {value}")
                            })?;
                    }
                }
                StateKind::Action { args, .. } => {
                    for (key, value) in args {
                        handlebars
                            .render_template(value, &serde_json::json!({}))
                            .with_context(|| {
                                format!(
                                    "Invalid template in state {state_name} args {key}: {value}"
                                )
                            })?;
                    }
                }
                StateKind::ParallelAgents { agents, .. } => {
                    for agent in agents {
                        handlebars
                            .render_template(&agent.input, &serde_json::json!({}))
                            .with_context(|| {
                                format!(
                                    "Invalid template in parallel agent {}: {}",
                                    agent.agent, agent.input
                                )
                            })?;
                    }
                }
                StateKind::ContainerRun { env, .. } => {
                    for (key, value) in env {
                        handlebars
                            .render_template(value, &serde_json::json!({}))
                            .with_context(|| {
                                format!(
                                    "Invalid template in ContainerRun state {state_name} env {key}: {value}"
                                )
                            })?;
                    }
                }
                StateKind::ParallelContainerRun { steps, .. } => {
                    for step in steps {
                        for (key, value) in &step.env {
                            handlebars
                                .render_template(value, &serde_json::json!({}))
                                .with_context(|| {
                                    format!(
                                        "Invalid template in ParallelContainerRun state {} step {} env {}: {}",
                                        state_name, step.name, key, value
                                    )
                                })?;
                        }
                    }
                }
                StateKind::Human { .. } => {
                    // Human states have no Handlebars templates to validate.
                }
                StateKind::ImageBuild {
                    source, build_args, ..
                } => {
                    let templates = [
                        ("source.tree", &source.tree),
                        ("source.revision", &source.revision),
                    ]
                    .into_iter()
                    .chain(build_args.iter().map(|(key, value)| (key.as_str(), value)));
                    for (key, value) in templates {
                        handlebars
                            .render_template(value, &serde_json::json!({}))
                            .with_context(|| {
                                format!(
                                    "Invalid template in image.build state {state_name} {key}: {value}"
                                )
                            })?;
                    }
                }
                StateKind::Subworkflow { input, .. } => {
                    if let Some(tmpl) = input {
                        handlebars
                            .render_template(tmpl, &serde_json::json!({}))
                            .with_context(|| {
                                format!(
                                    "Invalid template in Subworkflow state {state_name} input: {tmpl}"
                                )
                            })?;
                    }
                }
            }
        }

        Ok(())
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_map_simple_workflow() {
        let mut states = HashMap::new();
        states.insert(
            StateName::new("START").unwrap(),
            WorkflowState {
                kind: StateKind::Agent {
                    agent: "test-agent".to_string(),
                    input: "Hello {{task}}".to_string(),
                    intent: None,
                    isolation: None,
                    judges: vec![],
                    max_iterations: None,
                    pre_execution_validator: None,
                    output_handler: None,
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

        let workflow = Workflow::new(
            WorkflowMetadata {
                name: "test-workflow".to_string(),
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
            },
        )
        .unwrap();

        let temporal_def =
            TemporalWorkflowMapper::to_temporal_definition(&workflow, &TenantId::consumer())
                .unwrap();

        assert_eq!(temporal_def.name, "test-workflow");
        assert_eq!(temporal_def.tenant_id, TenantId::consumer().to_string());
        assert_eq!(temporal_def.initial_state, "START");
        assert_eq!(temporal_def.states.len(), 2);
        assert_eq!(temporal_def.states.get("START").unwrap().kind, "Agent");
        assert_eq!(temporal_def.states.get("END").unwrap().kind, "System");
    }

    #[test]
    fn test_container_run_image_pull_policy_maps_to_snake_case() {
        let mut states = HashMap::new();
        states.insert(
            StateName::new("BUILD").unwrap(),
            WorkflowState {
                kind: StateKind::ContainerRun {
                    name: "build".to_string(),
                    image: "rust:1.75".to_string(),
                    image_pull_policy: Some(crate::domain::agent::ImagePullPolicy::IfNotPresent),
                    command: vec!["cargo".to_string(), "build".to_string()],
                    env: HashMap::new(),
                    workdir: None,
                    volumes: vec![],
                    resources: None,
                    registry_credentials: None,
                    retry: None,
                    shell: false,
                    read_only_root_filesystem: false,
                    run_as_user: None,
                    network: None,
                    output_handler: None,
                    runner: None,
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

        let workflow = Workflow::new(
            WorkflowMetadata {
                name: "container-policy-map".to_string(),
                version: Some("1.0.0".to_string()),
                description: None,
                labels: HashMap::new(),
                annotations: HashMap::new(),
                input_schema: None,
                output_schema: None,
                output_template: None,
            },
            WorkflowSpec {
                initial_state: StateName::new("BUILD").unwrap(),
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
            },
        )
        .unwrap();

        let temporal_def =
            TemporalWorkflowMapper::to_temporal_definition(&workflow, &TenantId::consumer())
                .unwrap();
        assert_eq!(
            temporal_def
                .states
                .get("BUILD")
                .unwrap()
                .container_run_image_pull_policy
                .as_deref(),
            Some("if_not_present")
        );
    }

    #[test]
    fn test_output_schema_and_template_mapped_to_temporal_definition() {
        let mut states = HashMap::new();
        states.insert(
            StateName::new("START").unwrap(),
            WorkflowState {
                kind: StateKind::Agent {
                    agent: "test-agent".to_string(),
                    input: "do work".to_string(),
                    intent: None,
                    isolation: None,
                    judges: vec![],
                    max_iterations: None,
                    pre_execution_validator: None,
                    output_handler: None,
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

        let output_schema = serde_json::json!({
            "type": "object",
            "properties": {
                "summary": { "type": "string" }
            }
        });
        let output_template = serde_json::json!({
            "summary": "{{blackboard.result}}"
        });

        let workflow = Workflow::new(
            WorkflowMetadata {
                name: "output-template-test".to_string(),
                version: Some("1.0.0".to_string()),
                description: None,
                labels: HashMap::new(),
                annotations: HashMap::new(),
                input_schema: None,
                output_schema: Some(output_schema.clone()),
                output_template: Some(output_template.clone()),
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
            },
        )
        .unwrap();

        let temporal_def =
            TemporalWorkflowMapper::to_temporal_definition(&workflow, &TenantId::consumer())
                .unwrap();

        assert_eq!(temporal_def.output_schema, Some(output_schema));
        assert_eq!(temporal_def.output_template, Some(output_template));
    }

    #[test]
    fn test_output_schema_and_template_none_when_absent() {
        let mut states = HashMap::new();
        states.insert(
            StateName::new("START").unwrap(),
            WorkflowState {
                kind: StateKind::Agent {
                    agent: "test-agent".to_string(),
                    input: "do work".to_string(),
                    intent: None,
                    isolation: None,
                    judges: vec![],
                    max_iterations: None,
                    pre_execution_validator: None,
                    output_handler: None,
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

        let workflow = Workflow::new(
            WorkflowMetadata {
                name: "no-output-template".to_string(),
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
            },
        )
        .unwrap();

        let temporal_def =
            TemporalWorkflowMapper::to_temporal_definition(&workflow, &TenantId::consumer())
                .unwrap();

        assert!(temporal_def.output_schema.is_none());
        assert!(temporal_def.output_template.is_none());

        // Verify skip_serializing_if works: serialized JSON should not contain the keys
        let json = serde_json::to_value(&temporal_def).unwrap();
        assert!(!json.as_object().unwrap().contains_key("output_schema"));
        assert!(!json.as_object().unwrap().contains_key("output_template"));
    }

    #[test]
    fn a_failed_terminal_state_is_sent_to_the_worker_as_outcome_failed() {
        let workflow = crate::infrastructure::workflow_parser::WorkflowParser::parse_yaml(
            r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: checks
  version: "1.0.0"
spec:
  initial_state: CHECK
  states:
    CHECK:
      kind: ContainerRun
      name: check
      image: "alpine:3.20"
      command: ["false"]
      transitions:
        - condition: exit_code_zero
          target: PASSED
        - condition: exit_code_non_zero
          target: FAILED
    PASSED:
      kind: Action
      action: update_blackboard
      args:
        result: passed
      transitions: []
    FAILED:
      kind: Action
      action: update_blackboard
      args:
        result: failed
      outcome: failed
      transitions: []
"#,
        )
        .expect("parses");
        let definition =
            TemporalWorkflowMapper::to_temporal_definition(&workflow, &TenantId::consumer())
                .expect("maps");
        let json = serde_json::to_value(&definition).expect("serialises");
        assert_eq!(json["states"]["FAILED"]["outcome"], "failed", "{json}");
        assert!(json["states"]["PASSED"].get("outcome").is_none(), "{json}");
        assert!(json["states"]["CHECK"].get("outcome").is_none(), "{json}");
    }

    #[test]
    fn an_image_build_state_is_sent_to_the_worker_with_its_build() {
        let workflow = crate::infrastructure::workflow_parser::WorkflowParser::parse_yaml(
            r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: images
  version: "1.0.0"
spec:
  initial_state: APP_IMAGE
  states:
    APP_IMAGE:
      kind: image.build
      name: Image — app
      source: { tree: repos/nuclear-notes, revision: '8139' }
      context: .
      file: apps/web/Dockerfile
      target: app
      platforms: [linux/amd64]
      build_args: { IMAGE_SHA: '8139' }
      destination: nuclear-notes/app
      transitions: []
"#,
        )
        .expect("parses");
        let definition =
            TemporalWorkflowMapper::to_temporal_definition(&workflow, &TenantId::consumer())
                .expect("maps");
        let json = serde_json::to_value(&definition).expect("serialises");
        let state = &json["states"]["APP_IMAGE"];
        assert_eq!(state["kind"], "ImageBuild", "{json}");
        let build = &state["image_build"];
        assert_eq!(build["name"], "Image — app", "{json}");
        assert_eq!(build["source"]["tree"], "repos/nuclear-notes", "{json}");
        assert_eq!(build["source"]["revision"], "8139", "{json}");
        assert_eq!(build["context"], ".", "{json}");
        assert_eq!(build["file"], "apps/web/Dockerfile", "{json}");
        assert_eq!(build["target"], "app", "{json}");
        assert_eq!(build["platforms"][0], "linux/amd64", "{json}");
        assert_eq!(build["build_args"]["IMAGE_SHA"], "8139", "{json}");
        assert_eq!(build["destination"], "nuclear-notes/app", "{json}");
        assert!(
            build.get("network").is_none(),
            "no network block is no egress: {json}"
        );
    }

    // AEGIS ADR-087 D5 (ITEM-7): a ParallelContainerRun step's run_as_user
    // and read-only root reach the worker with the step, as a ContainerRun
    // state's reach it as container_run_run_as_user and
    // container_run_read_only_root_filesystem.
    #[test]
    fn a_parallel_steps_run_as_user_and_read_only_root_are_sent_to_the_worker() {
        let workflow = crate::infrastructure::workflow_parser::WorkflowParser::parse_yaml(
            r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: sealed-checks
  version: "1.0.0"
spec:
  initial_state: CHECKS
  states:
    CHECKS:
      kind: ParallelContainerRun
      completion: all_succeed
      steps:
        - name: sealed
          image: "python:3.11-slim"
          command: ["python", "/workspace/solution.py"]
          run_as_user: "65534:65534"
          read_only_root_filesystem: true
        - name: open
          image: "rust:1.88"
          command: ["cargo", "test"]
      transitions: []
"#,
        )
        .expect("parses");
        let definition =
            TemporalWorkflowMapper::to_temporal_definition(&workflow, &TenantId::consumer())
                .expect("maps");
        let json = serde_json::to_value(&definition).expect("serialises");
        let steps = &json["states"]["CHECKS"]["parallel_container_steps"];
        assert_eq!(steps[0]["name"], "sealed", "{json}");
        assert_eq!(steps[0]["run_as_user"], "65534:65534", "{json}");
        assert_eq!(steps[0]["read_only_root_filesystem"], true, "{json}");
        assert_eq!(steps[1]["name"], "open", "{json}");
        assert_eq!(steps[1]["read_only_root_filesystem"], false, "{json}");
        assert!(
            steps[1].get("run_as_user").is_none(),
            "a step without run_as_user sends none: {json}"
        );
    }
}

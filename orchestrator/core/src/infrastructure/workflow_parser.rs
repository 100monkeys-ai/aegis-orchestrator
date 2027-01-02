// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Workflow YAML Parser
//!
//! Infrastructure-layer service that parses workflow YAML manifests into
//! validated domain objects, and serialises domain objects back to YAML.
//!
//! # Architectural Context
//!
//! - **Bounded Context:** Workflow Orchestration Context (BC-3)
//! - **Layer:** Infrastructure
//! - **Purpose:** Anti-Corruption Layer — translates external YAML schema to/from domain model
//! - **Related ADRs:** ADR-015 (Workflow Engine Architecture), ADR-031 (Handlebars Template Engine)
//!
//! # Design Principles
//!
//! 1. **Anti-Corruption:** YAML schema structs (`WorkflowManifest`, `StateKindYaml`, etc.) never
//!    bleed into the domain layer; only `Workflow` domain types cross the boundary.
//! 2. **Single Responsibility:** Parse and serialize only — no side effects beyond file I/O.
//! 3. **Fail Fast:** Full manifest validation before returning a `Workflow` domain object.
//! 4. **Round-trip Safe:** `parse_yaml(to_yaml(w)) ≡ w` for all valid workflows.
//!
//! # Code Quality Principles
//!
//! - All public APIs return `Result` — no panics in production paths.
//! - Errors carry full context (path, YAML snippet, field name).
//! - Tests validate both happy-path and error-path behaviour with explicit assertions.
//!
//! # Manifest Format
//!
//! ```yaml
//! apiVersion: 100monkeys.ai/v1
//! kind: Workflow
//! metadata:
//!   name: my-workflow
//!   version: "1.0.0"
//! spec:
//!   initial_state: START
//!   states:
//!     START:
//!       kind: Agent
//!       agent: coder-v1
//!       input: "{{input}}"
//!       transitions:
//!         - condition: always
//!           target: END
//!     END:
//!       kind: Action
//!       action: update_blackboard
//!       args:
//!         outcome: "done"
//!       transitions: []
//! ```

use crate::domain::matrix::{Assignment, Axis, Matrix, MatrixStep, MatrixValue};
use crate::domain::workflow::*;
use crate::infrastructure::manifest_refusal;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

// ============================================================================
// YAML Schema (External Representation)
// ============================================================================

/// External YAML representation of a workflow manifest
///
/// This struct matches the YAML schema exactly. It is then converted
/// to the domain Workflow object with validation.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowManifest {
    pub api_version: String,
    pub kind: String,
    pub metadata: WorkflowMetadataYaml,
    pub spec: WorkflowSpecYaml,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowMetadataYaml {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub labels: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub annotations: HashMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_template: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowSpecYaml {
    pub initial_state: String,
    #[serde(default)]
    pub context: HashMap<String, serde_json::Value>,
    pub states: HashMap<String, WorkflowStateYaml>,
    /// Workflow-level storage configuration (WORKFLOW_MANIFEST_SPEC_V1 §spec.storage)
    #[serde(default)]
    pub storage: crate::domain::workflow::WorkflowStorageSpec,
    /// Maximum total state transitions before the workflow terminates.
    /// Default: 50. Ceiling: 100.
    #[serde(default)]
    pub max_total_transitions: Option<u32>,
    // AEGIS ADR-015, Update of 2026-12-23.
    /// The longest a run of this workflow may take, from its first state,
    /// such as `90m` or `80h`. Default: `6h`. No ceiling; at least `1s`.
    #[serde(
        default,
        with = "humantime_serde",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<String>")]
    pub timeout: Option<std::time::Duration>,
    /// A recommended timing for a schedule of this workflow: offered when a
    /// person makes one, never acted on by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_schedule: Option<crate::domain::schedule::DefaultSchedule>,
    /// The number of repositories every run of this workflow must name; a
    /// start naming another number is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repositories: Option<u32>,
    /// One of your profiles, by id, that bounds every run of this
    /// workflow: a run may use only the tools and connections both this
    /// profile and the profile it was started on allow. A run started by
    /// someone who does not own this profile is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<uuid::Uuid>,
    /// How each gated tool an Agent state's agent calls is approved in a
    /// run: `[{tool_pattern, approval}]`, the first match deciding; a tool
    /// no rule names asks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approvals: Vec<crate::domain::workflow::ApprovalRule>,
    // AEGIS ADR-169 D1.
    /// What every container state may reach through the network layer:
    /// `{egress: [...], peers: [...]}`, each state narrowing it. Absent:
    /// nothing, except what a state declares.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<crate::domain::network_policy::NetworkPolicy>,
    // AEGIS ADR-050, Update of 2026-12-19, E4.
    /// `{group, cancel_in_progress}`: the group every run holds while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<crate::domain::workflow::ConcurrencyGroup>,
    // AEGIS ADR-147 Update `run-without-a-tree-2026-12-31`, W1.
    /// `{workspace}`: the Carbon Forge workspace, by its slug or its UUID,
    /// that a run naming no code tree calls with a token of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carbon_forge: Option<crate::domain::workflow::CarbonForgeSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowStateYaml {
    #[serde(flatten)]
    pub kind: StateKindYaml,
    pub transitions: Vec<TransitionRuleYaml>,
    #[serde(default)]
    #[serde(with = "humantime_serde")]
    #[schemars(with = "Option<String>")]
    pub timeout: Option<std::time::Duration>,
    /// Maximum number of times this state can be visited in the FSM loop
    /// before the workflow terminates. Default: 5. Ceiling: 20.
    #[serde(default)]
    pub max_state_visits: Option<u32>,
    /// How the run ends in this terminal state: `completed` (default) or
    /// `failed`. Only a state with `transitions: []` may say `failed`.
    #[serde(default, skip_serializing_if = "StateOutcome::is_completed")]
    pub outcome: StateOutcome,
    /// The states this one needs: it starts once every one of them has
    /// succeeded, and no transition enters it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    /// `{group, cancel_in_progress}`: a group held only while this state runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<crate::domain::workflow::ConcurrencyGroup>,
    // AEGIS ADR-169, Update of 2026-12-19.
    /// A container state's services.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<crate::domain::workflow::ContainerService>,
    // AEGIS ADR-050 E7.
    /// A `ContainerRun` state's dependency cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<crate::domain::workflow::StepCache>,
    // AEGIS ADR-050 E8.
    /// A `ContainerRun` state's run artifacts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<crate::domain::workflow::StepArtifacts>,
    // Carbon Forge ADR-0217 D3.9.
    /// The workspace's deploy environment the state runs in, by name: it
    /// starts once a reviewer let its run in and the wait timer ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
}

/// Where a container step runs, when not on our servers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlacementYaml {
    /// On one of the workspace's own runners, which `edge` names.
    Edge,
}

// AEGIS ADR-050, Update of 2026-12-19, E6, and second Update of 2026-12-31, E17.
/// Runs a step once for each combination of the axes' values, each a cell with
/// a step name of its own, `<name>-<value>-<value>`. A value stands in the
/// step's image, command, env and workdir, its cache's keys and its artifacts'
/// name as `{{matrix.<axis>}}`. At most 256 cells.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MatrixYaml {
    /// Each axis with its values: strings, numbers or booleans, used as text.
    /// A version such as "1.10" is written in quotes.
    #[serde(with = "axes_in_order")]
    #[schemars(with = "std::collections::BTreeMap<String, Vec<MatrixValue>>")]
    pub axes: Vec<Axis>,
    /// More cells, each a value for some or all of the axes. One that matches
    /// a cell that is there already is refused.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<Assignment>,
    /// Every cell that has all values of an entry is left out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<Assignment>,
    /// Whether the first cell that fails cancels the others. Default: true.
    #[serde(default = "default_fail_fast")]
    pub fail_fast: bool,
    /// How many cells run at once, started in their order. Default: all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_parallel: Option<u32>,
}

fn default_fail_fast() -> bool {
    true
}

/// A matrix's axes as a mapping whose order is kept.
mod axes_in_order {
    use super::Axis;
    use serde::de::{Deserializer, MapAccess, Visitor};
    use serde::ser::Serializer;

    pub fn serialize<S: Serializer>(axes: &[Axis], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(axes.iter().map(|axis| (&axis.name, &axis.values)))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Axis>, D::Error> {
        struct InOrder;

        impl<'de> Visitor<'de> for InOrder {
            type Value = Vec<Axis>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a mapping of each axis to a list of its values")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut axes = Vec::new();
                while let Some((name, values)) = map.next_entry()? {
                    axes.push(Axis { name, values });
                }
                Ok(axes)
            }
        }

        deserializer.deserialize_map(InOrder)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", deny_unknown_fields)]
pub enum StateKindYaml {
    Agent {
        agent: String,
        input: String,
        /// Optional per-state intent template (Handlebars).
        #[serde(default)]
        intent: Option<String>,
        #[serde(default)]
        isolation: Option<IsolationMode>,
        /// Judge agents declared per-state
        #[serde(default)]
        judges: Vec<JudgeConfigYaml>,
        /// Maximum inner-loop iterations for this state (overrides global default)
        #[serde(default)]
        max_iterations: Option<u32>,
        /// Optional pre-execution validator agent ID
        #[serde(default)]
        pre_execution_validator: Option<String>,
        /// Optional egress handler fired after this state completes.
        #[serde(default)]
        output_handler: Option<crate::domain::output_handler::OutputHandlerConfig>,
    },
    /// Read only to be refused with its own sentence (security-audits/019);
    /// the published schema has no System state.
    #[schemars(skip)]
    System {
        command: String,
        #[serde(default)]
        env: HashMap<String, String>,
        #[serde(default)]
        workdir: Option<String>,
    },
    /// One of the workflow's own operations, run by the state machine itself.
    Action {
        /// The operation, a literal: update_blackboard, repository_diff,
        /// repository_commit, repository_land or image_generate.
        action: String,
        /// The operation's arguments, templates rendered against the
        /// blackboard when the state runs.
        #[serde(default, skip_serializing_if = "HashMap::is_empty")]
        args: HashMap<String, String>,
        /// How this state's call is approved, `unattended` or `ask` (the
        /// default), on an action that touches the world only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approval: Option<crate::domain::workflow::StepApproval>,
    },
    Human {
        prompt: String,
        #[serde(default)]
        default_response: Option<String>,
    },
    ParallelAgents {
        agents: Vec<ParallelAgentConfigYaml>,
        consensus: ConsensusConfigYaml,
        /// External judge agents for validating combined parallel output
        #[serde(default)]
        judges_for_parallel: Vec<JudgeConfigYaml>,
        /// Optional egress handler fired after this state completes.
        #[serde(default)]
        output_handler: Option<crate::domain::output_handler::OutputHandlerConfig>,
    },
    /// Deterministic CI/CD container step — no LLM loop
    ContainerRun {
        name: String,
        image: String,
        #[serde(default)]
        image_pull_policy: Option<crate::domain::agent::ImagePullPolicy>,
        #[serde(default)]
        command: Vec<String>,
        #[serde(default)]
        env: HashMap<String, String>,
        #[serde(default)]
        workdir: Option<String>,
        #[serde(default)]
        volumes: Vec<crate::domain::runtime::ContainerVolumeMount>,
        #[serde(default)]
        resources: Option<crate::domain::runtime::ContainerResources>,
        #[serde(default)]
        registry_credentials: Option<String>,
        #[serde(default)]
        retry: Option<crate::domain::workflow::RetryConfig>,
        #[serde(default)]
        shell: bool,
        /// If true, the container's root filesystem is mounted read-only.
        #[serde(default)]
        read_only_root_filesystem: bool,
        /// User the container process runs as, e.g. "65534:65534".
        #[serde(default)]
        run_as_user: Option<String>,
        // AEGIS ADR-169 D1.
        /// What the step may reach through the network layer, narrowing
        /// `spec.network`.
        #[serde(default)]
        network: Option<Box<crate::domain::network_policy::NetworkPolicy>>,
        /// Optional egress handler fired after this state completes.
        #[serde(default)]
        output_handler: Option<crate::domain::output_handler::OutputHandlerConfig>,
        /// Runs the step once for each combination of values. Not beside
        /// `retry`, `image_pull_policy` or `output_handler`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        matrix: Option<Box<MatrixYaml>>,
        /// `edge`: the step runs on the runner that `edge` names.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        placement: Option<PlacementYaml>,
        /// The runner: `{labels: [...]}`, `{node: <id>}` or `{group: <name>}`.
        /// With `or_hosted: true` beside it, the hosted servers take the run at
        /// once when there is no such machine or the code is a fork's, and when
        /// no such machine has been connected for five minutes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(with = "Option<crate::domain::runner_choice::RunnerKeys>")]
        edge: Option<Box<crate::domain::runner_choice::RunnerChoice>>,
    },
    /// Parallel deterministic container steps — no LLM loop
    ParallelContainerRun {
        steps: Vec<crate::domain::workflow::ContainerRunConfig>,
        completion: crate::domain::workflow::ParallelCompletionStrategy,
        /// How many steps run at once, started in their order. Default: all.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_parallel: Option<u32>,
        /// `edge`: every step runs on the runner that `edge` names.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        placement: Option<PlacementYaml>,
        /// The runner: `{labels: [...]}`, `{node: <id>}` or `{group: <name>}`.
        /// With `or_hosted: true` beside it, the hosted servers take the run at
        /// once when there is no such machine or the code is a fork's, and when
        /// no such machine has been connected for five minutes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(with = "Option<crate::domain::runner_choice::RunnerKeys>")]
        edge: Option<Box<crate::domain::runner_choice::RunnerChoice>>,
    },
    /// Build a container image from a source at a full revision.
    #[serde(rename = "image.build")]
    ImageBuild {
        /// A label for the run's record.
        name: String,
        /// The source at a full revision: `{tree, revision}`.
        source: crate::domain::workflow::ImageBuildSource,
        /// The build context, a path inside the source.
        context: String,
        /// The build file, a path inside the source.
        file: String,
        /// The build file's stage.
        #[serde(default)]
        target: Option<String>,
        /// The target platforms.
        #[serde(default)]
        platforms: Vec<String>,
        /// Build arguments; none may name a vault path.
        #[serde(default)]
        build_args: std::collections::BTreeMap<String, String>,
        /// The repository in the tenant's registry binding.
        destination: String,
        /// What the build may fetch through the network layer.
        #[serde(default)]
        network: Option<Box<crate::domain::network_policy::NetworkPolicy>>,
    },
    /// Invoke a child workflow — blocking or fire-and-forget
    #[serde(rename = "Subworkflow")]
    Subworkflow {
        /// The workflow to invoke (name or UUID)
        workflow_id: String,
        /// Execution mode: "blocking" or "fire_and_forget"
        mode: String,
        /// Blackboard key for child result (required for blocking, forbidden for fire_and_forget)
        #[serde(default)]
        result_key: Option<String>,
        /// Optional Handlebars input template
        #[serde(default)]
        input: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ParallelAgentConfigYaml {
    pub agent: String,
    pub input: String,
    #[serde(default = "default_weight")]
    pub weight: f64,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
    #[serde(default = "default_poll_interval")]
    pub poll_interval_ms: u64,
}

fn default_weight() -> f64 {
    1.0
}

fn default_timeout() -> u64 {
    60
}

fn default_poll_interval() -> u64 {
    500
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConsensusConfigYaml {
    pub strategy: ConsensusStrategy,
    #[serde(default)]
    pub threshold: Option<f64>,
    #[serde(default, alias = "min_agreement_confidence")]
    pub agreement: Option<f64>,
    #[serde(default)]
    pub n: Option<usize>,
    #[serde(default = "default_min_judges")]
    pub min_judges_required: Option<usize>,
    #[serde(default)]
    pub confidence_weighting: Option<crate::domain::workflow::ConfidenceWeighting>,
}

fn default_min_judges() -> Option<usize> {
    Some(1)
}

/// YAML representation of a judge agent configuration
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct JudgeConfigYaml {
    pub agent_id: String,
    #[serde(default)]
    pub input_template: Option<String>,
    #[serde(default = "default_weight")]
    pub weight: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TransitionRuleYaml {
    #[serde(flatten)]
    pub condition: TransitionConditionYaml,
    pub target: String,
    #[serde(default)]
    pub feedback: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "condition", rename_all = "snake_case")]
pub enum TransitionConditionYaml {
    Always,
    OnSuccess,
    OnFailure,
    ExitCodeZero,
    ExitCodeNonZero,
    ExitCode {
        value: i32,
    },
    ScoreAbove {
        threshold: f64,
    },
    ScoreBelow {
        threshold: f64,
    },
    ScoreBetween {
        min: f64,
        max: f64,
    },
    ConfidenceAbove {
        threshold: f64,
    },
    /// Both validation score AND confidence are above the same threshold
    ScoreAndConfidenceAbove {
        threshold: f64,
    },
    Consensus {
        threshold: f64,
        agreement: f64,
    },
    AllApproved,
    AnyRejected,
    InputEquals {
        value: String,
    },
    InputEqualsYes,
    InputEqualsNo,
    Custom {
        expression: String,
    },
}

// ============================================================================
// Parser
// ============================================================================

/// Workflow parser (Infrastructure service)
pub struct WorkflowParser;

impl WorkflowParser {
    /// Parse a workflow manifest from YAML file
    pub fn parse_file<P: AsRef<Path>>(path: P) -> Result<Workflow, WorkflowParseError> {
        let content =
            fs::read_to_string(path.as_ref()).map_err(|e| WorkflowParseError::IoError {
                path: path.as_ref().display().to_string(),
                error: e.to_string(),
            })?;

        Self::parse_yaml(&content)
    }

    /// Parse a workflow manifest from YAML string
    pub fn parse_yaml(yaml: &str) -> Result<Workflow, WorkflowParseError> {
        // A manifest may only recommend a schedule (`spec.default_schedule`);
        // the retired `spec.schedule` is refused, never silently dropped
        // (AEGIS ADR-139 N12).
        let raw: serde_yaml::Value =
            manifest_refusal::yaml_value(yaml).map_err(WorkflowParseError::YamlError)?;
        crate::domain::schedule::refuse_spec_schedule(&raw)
            .map_err(WorkflowParseError::ValidationError)?;
        refuse_retired_volumes(&raw).map_err(WorkflowParseError::ValidationError)?;
        let manifest: WorkflowManifest =
            manifest_refusal::manifest(raw).map_err(WorkflowParseError::YamlError)?;

        Self::validate_and_convert(manifest)
    }

    /// `spec.approvals`, each pattern an exact tool name, `<prefix>.*` or
    /// `*`.
    fn checked_approvals(
        rules: Vec<crate::domain::workflow::ApprovalRule>,
    ) -> Result<Vec<crate::domain::workflow::ApprovalRule>, WorkflowParseError> {
        for rule in &rules {
            let pattern = rule.tool_pattern.as_str();
            let name = pattern.strip_suffix(".*").unwrap_or(pattern);
            let valid = pattern == "*"
                || (!name.is_empty()
                    && !name.contains('*')
                    && !name.starts_with('.')
                    && !name.ends_with('.'));
            if !valid {
                return Err(WorkflowParseError::ValidationError(format!(
                    "spec.approvals: '{pattern}' is not a tool pattern: name one tool, every tool under a prefix as <prefix>.*, or every tool as *"
                )));
            }
        }
        Ok(rules)
    }

    /// Validate manifest and convert to domain object
    fn validate_and_convert(manifest: WorkflowManifest) -> Result<Workflow, WorkflowParseError> {
        // Validate apiVersion
        if manifest.api_version != "100monkeys.ai/v1" {
            return Err(WorkflowParseError::InvalidApiVersion {
                expected: "100monkeys.ai/v1".to_string(),
                got: manifest.api_version,
            });
        }

        // Validate kind
        if manifest.kind != "Workflow" {
            return Err(WorkflowParseError::InvalidKind {
                expected: "Workflow".to_string(),
                got: manifest.kind,
            });
        }

        // Validate and convert metadata
        WorkflowMetadata::validate_name(&manifest.metadata.name).map_err(|e| {
            WorkflowParseError::ValidationError(format!("Invalid workflow name: {e}"))
        })?;

        let metadata = WorkflowMetadata {
            name: manifest.metadata.name,
            version: manifest.metadata.version,
            description: manifest.metadata.description,
            labels: manifest.metadata.labels,
            annotations: manifest.metadata.annotations,
            input_schema: manifest.metadata.input_schema,
            output_schema: manifest.metadata.output_schema,
            output_template: manifest.metadata.output_template,
        };

        // Convert states
        let mut states = HashMap::new();
        for (state_name_str, state_yaml) in manifest.spec.states {
            let state_name = StateName::new(state_name_str)
                .map_err(|e| WorkflowParseError::ValidationError(e.to_string()))?;

            let mut cache = state_yaml.cache;
            let mut artifacts = state_yaml.artifacts;
            let kind = Self::convert_state_kind(state_yaml.kind, &mut cache, &mut artifacts)?;
            if let StateKind::Agent {
                output_handler: Some(handler),
                ..
            }
            | StateKind::ContainerRun {
                output_handler: Some(handler),
                ..
            }
            | StateKind::ParallelAgents {
                output_handler: Some(handler),
                ..
            } = &kind
            {
                if let Some(refusal) = handler.template_refusal() {
                    return Err(WorkflowParseError::ValidationError(format!(
                        "state {state_name}: output_handler: {refusal}"
                    )));
                }
            }

            let transitions = state_yaml
                .transitions
                .into_iter()
                .map(Self::convert_transition)
                .collect::<Result<Vec<_>, _>>()?;

            let needs = state_yaml
                .needs
                .into_iter()
                .map(|needed| {
                    StateName::new(needed)
                        .map_err(|e| WorkflowParseError::ValidationError(e.to_string()))
                })
                .collect::<Result<Vec<_>, _>>()?;

            states.insert(
                state_name,
                WorkflowState {
                    kind,
                    transitions,
                    timeout: state_yaml.timeout,
                    max_state_visits: state_yaml.max_state_visits,
                    outcome: state_yaml.outcome,
                    needs,
                    concurrency: state_yaml.concurrency,
                    services: state_yaml.services,
                    cache,
                    artifacts,
                    environment: state_yaml.environment,
                },
            );
        }

        // Convert spec
        let initial_state = StateName::new(manifest.spec.initial_state)
            .map_err(|e| WorkflowParseError::ValidationError(e.to_string()))?;

        if let Some(default_schedule) = &manifest.spec.default_schedule {
            default_schedule.validate().map_err(|refusal| {
                WorkflowParseError::ValidationError(format!("spec.default_schedule: {refusal}"))
            })?;
        }

        if manifest
            .spec
            .timeout
            .is_some_and(|timeout| timeout < std::time::Duration::from_secs(1))
        {
            return Err(WorkflowParseError::ValidationError(
                "spec.timeout must be at least 1s".to_string(),
            ));
        }

        if manifest
            .spec
            .carbon_forge
            .as_ref()
            .is_some_and(|forge| forge.workspace.trim().is_empty())
        {
            return Err(WorkflowParseError::ValidationError(
                "spec.carbon_forge.workspace must name a Carbon Forge workspace, by its slug or its UUID"
                    .to_string(),
            ));
        }

        let spec = WorkflowSpec {
            initial_state,
            context: manifest.spec.context,
            states,
            storage: manifest.spec.storage,
            max_total_transitions: manifest.spec.max_total_transitions,
            timeout: manifest.spec.timeout,
            default_schedule: manifest.spec.default_schedule,
            repositories: manifest.spec.repositories,
            profile: manifest.spec.profile,
            approvals: Self::checked_approvals(manifest.spec.approvals)?,
            network: manifest.spec.network,
            concurrency: manifest.spec.concurrency,
            carbon_forge: manifest.spec.carbon_forge,
        };

        // Create and validate workflow
        Workflow::new(metadata, spec)
            .map_err(|e| WorkflowParseError::ValidationError(e.to_string()))
    }

    /// The runner a step's `placement` and `edge` name, each of which needs
    /// the other.
    fn runner_of(
        placement: Option<PlacementYaml>,
        edge: Option<Box<crate::domain::runner_choice::RunnerChoice>>,
    ) -> Result<Option<Box<crate::domain::runner_choice::RunnerChoice>>, WorkflowParseError> {
        match (placement, edge) {
            (None, None) => Ok(None),
            (Some(PlacementYaml::Edge), Some(edge)) => Ok(Some(edge)),
            (Some(PlacementYaml::Edge), None) => Err(WorkflowParseError::ValidationError(
                "placement: edge needs `edge`, with one of `labels`, `node` or `group`".to_string(),
            )),
            (None, Some(_)) => Err(WorkflowParseError::ValidationError(
                "`edge` names a runner and needs `placement: edge`".to_string(),
            )),
        }
    }

    /// The parallel state of a step written with a matrix: its cells, and the
    /// step itself beside them.
    fn state_of_matrix(
        step: ContainerRunConfig,
        matrix: MatrixYaml,
        runner: Option<Box<crate::domain::runner_choice::RunnerChoice>>,
    ) -> Result<StateKind, WorkflowParseError> {
        let max_parallel = matrix.max_parallel;
        let written = MatrixStep {
            step,
            matrix: Matrix {
                axes: matrix.axes,
                include: matrix.include,
                exclude: matrix.exclude,
                fail_fast: matrix.fail_fast,
            },
        };
        let steps = written.steps().map_err(|why| {
            WorkflowParseError::ValidationError(format!("step '{}': {why}", written.step.name))
        })?;
        Ok(StateKind::ParallelContainerRun {
            steps,
            completion: ParallelCompletionStrategy::AllSucceed,
            max_parallel,
            matrix: Some(Box::new(written)),
            runner,
        })
    }

    /// The kind of a state. The `cache` and `artifacts` of a state with a
    /// matrix are taken from it: each cell has its own.
    fn convert_state_kind(
        yaml: StateKindYaml,
        cache: &mut Option<StepCache>,
        artifacts: &mut Option<StepArtifacts>,
    ) -> Result<StateKind, WorkflowParseError> {
        Ok(match yaml {
            StateKindYaml::Agent {
                agent,
                input,
                intent,
                isolation,
                judges,
                max_iterations,
                pre_execution_validator,
                output_handler,
            } => StateKind::Agent {
                agent,
                input,
                intent,
                isolation,
                judges: judges
                    .into_iter()
                    .map(|j| crate::domain::workflow::JudgeConfig {
                        agent_id: j.agent_id,
                        input_template: j.input_template,
                        weight: j.weight,
                    })
                    .collect(),
                max_iterations,
                pre_execution_validator,
                output_handler,
            },
            // No workflow runs a shell command in the orchestrator
            // (security-audits/019).
            StateKindYaml::System { .. } => {
                return Err(WorkflowParseError::ValidationError(
                    crate::domain::workflow::SYSTEM_STATE_REFUSAL.to_string(),
                ))
            }
            // The action is a literal and its arguments are declared
            // (AEGIS ADR-142 A1, A2).
            StateKindYaml::Action {
                action,
                args,
                approval,
            } => {
                let action = ActionName::from_literal(&action)
                    .map_err(WorkflowParseError::ValidationError)?;
                action
                    .check_args(&args)
                    .map_err(WorkflowParseError::ValidationError)?;
                if approval.is_some() && !action.touches_the_world() {
                    return Err(WorkflowParseError::ValidationError(format!(
                        "approval is declared only on an action that touches the world; {} does not",
                        action.as_str()
                    )));
                }
                StateKind::Action {
                    action,
                    args,
                    approval,
                }
            }
            StateKindYaml::Human {
                prompt,
                default_response,
            } => StateKind::Human {
                prompt,
                default_response,
            },
            StateKindYaml::ParallelAgents {
                agents,
                consensus,
                judges_for_parallel,
                output_handler,
            } => {
                let agent_configs = agents
                    .into_iter()
                    .map(|a| ParallelAgentConfig {
                        agent: a.agent,
                        input: a.input,
                        weight: a.weight,
                        timeout_seconds: a.timeout_seconds,
                        poll_interval_ms: a.poll_interval_ms,
                    })
                    .collect();

                let consensus_config = ConsensusConfig {
                    strategy: consensus.strategy,
                    threshold: consensus.threshold,
                    min_agreement_confidence: consensus.agreement,
                    n: consensus.n,
                    min_judges_required: consensus.min_judges_required.unwrap_or(1),
                    confidence_weighting: consensus.confidence_weighting,
                };

                let judges_for_parallel_configs = judges_for_parallel
                    .into_iter()
                    .map(|j| crate::domain::workflow::JudgeConfig {
                        agent_id: j.agent_id,
                        input_template: j.input_template,
                        weight: j.weight,
                    })
                    .collect();

                StateKind::ParallelAgents {
                    agents: agent_configs,
                    consensus: consensus_config,
                    judges_for_parallel: judges_for_parallel_configs,
                    output_handler,
                }
            }
            StateKindYaml::ContainerRun {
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
                matrix: Some(matrix),
                placement,
                edge,
            } => {
                let beside = [
                    ("retry", retry.is_some()),
                    ("image_pull_policy", image_pull_policy.is_some()),
                    ("output_handler", output_handler.is_some()),
                ];
                if let Some((field, _)) = beside.iter().find(|(_, given)| *given) {
                    return Err(WorkflowParseError::ValidationError(format!(
                        "step '{name}': `{field}` cannot stand beside `matrix`: a matrix's cells are parallel steps, which have none"
                    )));
                }
                let step = ContainerRunConfig {
                    name,
                    image,
                    command,
                    env,
                    workdir,
                    volumes,
                    resources,
                    registry_credentials,
                    shell,
                    read_only_root_filesystem,
                    run_as_user,
                    network: network.map(|policy| *policy),
                    cache: cache.take(),
                    artifacts: artifacts.take(),
                };
                Self::state_of_matrix(step, *matrix, Self::runner_of(placement, edge)?)?
            }
            StateKindYaml::ContainerRun {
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
                matrix: None,
                placement,
                edge,
            } => StateKind::ContainerRun {
                runner: Self::runner_of(placement, edge)?,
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
            },
            StateKindYaml::ParallelContainerRun {
                steps,
                completion,
                max_parallel,
                placement,
                edge,
            } => StateKind::ParallelContainerRun {
                steps,
                completion,
                max_parallel,
                matrix: None,
                runner: Self::runner_of(placement, edge)?,
            },
            StateKindYaml::ImageBuild {
                name,
                source,
                context,
                file,
                target,
                platforms,
                build_args,
                destination,
                network,
            } => StateKind::ImageBuild {
                name,
                source,
                context,
                file,
                target,
                platforms,
                build_args,
                destination,
                network,
            },
            StateKindYaml::Subworkflow {
                workflow_id,
                mode,
                result_key,
                input,
            } => {
                let mode = match mode.as_str() {
                    "blocking" => crate::domain::workflow::SubworkflowMode::Blocking,
                    "fire_and_forget" => crate::domain::workflow::SubworkflowMode::FireAndForget,
                    other => {
                        return Err(WorkflowParseError::ValidationError(format!(
                            "Invalid subworkflow mode '{other}': expected 'blocking' or 'fire_and_forget'"
                        )));
                    }
                };
                StateKind::Subworkflow {
                    workflow_id,
                    mode,
                    result_key,
                    input,
                }
            }
        })
    }

    fn convert_transition(yaml: TransitionRuleYaml) -> Result<TransitionRule, WorkflowParseError> {
        let target = StateName::new(yaml.target)
            .map_err(|e| WorkflowParseError::ValidationError(e.to_string()))?;

        let condition = Self::convert_condition(yaml.condition)?;

        Ok(TransitionRule {
            condition,
            target,
            feedback: yaml.feedback,
        })
    }

    fn convert_condition(
        yaml: TransitionConditionYaml,
    ) -> Result<TransitionCondition, WorkflowParseError> {
        Ok(match yaml {
            TransitionConditionYaml::Always => TransitionCondition::Always,
            TransitionConditionYaml::OnSuccess => TransitionCondition::OnSuccess,
            TransitionConditionYaml::OnFailure => TransitionCondition::OnFailure,
            TransitionConditionYaml::ExitCodeZero => TransitionCondition::ExitCodeZero,
            TransitionConditionYaml::ExitCodeNonZero => TransitionCondition::ExitCodeNonZero,
            TransitionConditionYaml::ExitCode { value } => TransitionCondition::ExitCode { value },
            TransitionConditionYaml::ScoreAbove { threshold } => {
                TransitionCondition::ScoreAbove { threshold }
            }
            TransitionConditionYaml::ScoreBelow { threshold } => {
                TransitionCondition::ScoreBelow { threshold }
            }
            TransitionConditionYaml::ScoreBetween { min, max } => {
                TransitionCondition::ScoreBetween { min, max }
            }
            TransitionConditionYaml::ConfidenceAbove { threshold } => {
                TransitionCondition::ConfidenceAbove { threshold }
            }
            TransitionConditionYaml::ScoreAndConfidenceAbove { threshold } => {
                TransitionCondition::ScoreAndConfidenceAbove { threshold }
            }
            TransitionConditionYaml::Consensus {
                threshold,
                agreement,
            } => TransitionCondition::Consensus {
                threshold,
                agreement,
            },
            TransitionConditionYaml::AllApproved => TransitionCondition::AllApproved,
            TransitionConditionYaml::AnyRejected => TransitionCondition::AnyRejected,
            TransitionConditionYaml::InputEquals { value } => {
                TransitionCondition::InputEquals { value }
            }
            TransitionConditionYaml::InputEqualsYes => TransitionCondition::InputEqualsYes,
            TransitionConditionYaml::InputEqualsNo => TransitionCondition::InputEqualsNo,
            TransitionConditionYaml::Custom { expression } => {
                TransitionCondition::Custom { expression }
            }
        })
    }

    /// Serialize a workflow back to YAML
    pub fn to_yaml(workflow: &Workflow) -> Result<String, WorkflowParseError> {
        // Convert domain model back to YAML representation
        let manifest = Self::workflow_to_manifest(workflow);
        serde_yaml::to_string(&manifest).map_err(|e| WorkflowParseError::YamlError(e.to_string()))
    }

    fn workflow_to_manifest(workflow: &Workflow) -> WorkflowManifest {
        let metadata = WorkflowMetadataYaml {
            name: workflow.metadata.name.clone(),
            version: workflow.metadata.version.clone(),
            description: workflow.metadata.description.clone(),
            labels: workflow.metadata.labels.clone(),
            annotations: workflow.metadata.annotations.clone(),
            input_schema: workflow.metadata.input_schema.clone(),
            output_schema: workflow.metadata.output_schema.clone(),
            output_template: workflow.metadata.output_template.clone(),
        };

        let mut states = HashMap::new();
        for (state_name, state) in &workflow.spec.states {
            // A step with a matrix is written with its cache and artifacts on
            // the state, as it was read.
            let (cache, artifacts) = match state.kind.matrix() {
                Some(written) => (&written.step.cache, &written.step.artifacts),
                None => (&state.cache, &state.artifacts),
            };
            states.insert(
                state_name.as_str().to_string(),
                WorkflowStateYaml {
                    kind: Self::state_kind_to_yaml(&state.kind),
                    transitions: state
                        .transitions
                        .iter()
                        .map(Self::transition_to_yaml)
                        .collect(),
                    timeout: state.timeout,
                    max_state_visits: state.max_state_visits,
                    outcome: state.outcome,
                    needs: state
                        .needs
                        .iter()
                        .map(|needed| needed.as_str().to_string())
                        .collect(),
                    concurrency: state.concurrency.clone(),
                    services: state.services.clone(),
                    cache: cache.clone(),
                    artifacts: artifacts.clone(),
                    environment: state.environment.clone(),
                },
            );
        }

        let spec = WorkflowSpecYaml {
            initial_state: workflow.spec.initial_state.as_str().to_string(),
            context: workflow.spec.context.clone(),
            states,
            storage: workflow.spec.storage.clone(),
            max_total_transitions: workflow.spec.max_total_transitions,
            timeout: workflow.spec.timeout,
            default_schedule: workflow.spec.default_schedule.clone(),
            repositories: workflow.spec.repositories,
            profile: workflow.spec.profile,
            approvals: workflow.spec.approvals.clone(),
            network: workflow.spec.network.clone(),
            concurrency: workflow.spec.concurrency.clone(),
            carbon_forge: workflow.spec.carbon_forge.clone(),
        };

        WorkflowManifest {
            api_version: "100monkeys.ai/v1".to_string(),
            kind: "Workflow".to_string(),
            metadata,
            spec,
        }
    }

    fn state_kind_to_yaml(kind: &StateKind) -> StateKindYaml {
        match kind {
            StateKind::Agent {
                agent,
                input,
                intent,
                isolation,
                judges,
                max_iterations,
                pre_execution_validator,
                output_handler,
            } => StateKindYaml::Agent {
                agent: agent.clone(),
                input: input.clone(),
                intent: intent.clone(),
                isolation: *isolation,
                judges: judges
                    .iter()
                    .map(|j| JudgeConfigYaml {
                        agent_id: j.agent_id.clone(),
                        input_template: j.input_template.clone(),
                        weight: j.weight,
                    })
                    .collect(),
                max_iterations: *max_iterations,
                pre_execution_validator: pre_execution_validator.clone(),
                output_handler: output_handler.clone(),
            },
            StateKind::System {
                command,
                env,
                workdir,
            } => StateKindYaml::System {
                command: command.clone(),
                env: env.clone(),
                workdir: workdir.clone(),
            },
            StateKind::Action {
                action,
                args,
                approval,
            } => StateKindYaml::Action {
                approval: *approval,
                action: action.as_str().to_string(),
                args: args.clone(),
            },
            StateKind::Human {
                prompt,
                default_response,
            } => StateKindYaml::Human {
                prompt: prompt.clone(),
                default_response: default_response.clone(),
            },
            StateKind::ParallelAgents {
                agents,
                consensus,
                judges_for_parallel,
                output_handler,
            } => StateKindYaml::ParallelAgents {
                agents: agents
                    .iter()
                    .map(|a| ParallelAgentConfigYaml {
                        agent: a.agent.clone(),
                        input: a.input.clone(),
                        weight: a.weight,
                        timeout_seconds: a.timeout_seconds,
                        poll_interval_ms: a.poll_interval_ms,
                    })
                    .collect(),
                consensus: ConsensusConfigYaml {
                    strategy: consensus.strategy,
                    threshold: consensus.threshold,
                    agreement: consensus.min_agreement_confidence,
                    n: consensus.n,
                    min_judges_required: Some(consensus.min_judges_required),
                    confidence_weighting: consensus.confidence_weighting.clone(),
                },
                judges_for_parallel: judges_for_parallel
                    .iter()
                    .map(|j| JudgeConfigYaml {
                        agent_id: j.agent_id.clone(),
                        input_template: j.input_template.clone(),
                        weight: j.weight,
                    })
                    .collect(),
                output_handler: output_handler.clone(),
            },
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
                runner,
            } => StateKindYaml::ContainerRun {
                placement: runner.as_ref().map(|_| PlacementYaml::Edge),
                edge: runner.clone(),
                name: name.clone(),
                image: image.clone(),
                image_pull_policy: *image_pull_policy,
                command: command.clone(),
                env: env.clone(),
                workdir: workdir.clone(),
                volumes: volumes.clone(),
                resources: resources.clone(),
                registry_credentials: registry_credentials.clone(),
                retry: retry.clone(),
                shell: *shell,
                read_only_root_filesystem: *read_only_root_filesystem,
                run_as_user: run_as_user.clone(),
                network: network.clone(),
                output_handler: output_handler.clone(),
                matrix: None,
            },
            StateKind::ParallelContainerRun {
                max_parallel,
                matrix: Some(written),
                runner,
                ..
            } => {
                let MatrixStep { step, matrix } = written.as_ref().clone();
                StateKindYaml::ContainerRun {
                    name: step.name,
                    image: step.image,
                    image_pull_policy: None,
                    command: step.command,
                    env: step.env,
                    workdir: step.workdir,
                    volumes: step.volumes,
                    resources: step.resources,
                    registry_credentials: step.registry_credentials,
                    retry: None,
                    shell: step.shell,
                    read_only_root_filesystem: step.read_only_root_filesystem,
                    run_as_user: step.run_as_user,
                    network: step.network.map(Box::new),
                    output_handler: None,
                    matrix: Some(Box::new(MatrixYaml {
                        axes: matrix.axes,
                        include: matrix.include,
                        exclude: matrix.exclude,
                        fail_fast: matrix.fail_fast,
                        max_parallel: *max_parallel,
                    })),
                    placement: runner.as_ref().map(|_| PlacementYaml::Edge),
                    edge: runner.clone(),
                }
            }
            StateKind::ParallelContainerRun {
                steps,
                completion,
                max_parallel,
                matrix: None,
                runner,
            } => StateKindYaml::ParallelContainerRun {
                steps: steps.clone(),
                completion: *completion,
                max_parallel: *max_parallel,
                placement: runner.as_ref().map(|_| PlacementYaml::Edge),
                edge: runner.clone(),
            },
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
            } => StateKindYaml::ImageBuild {
                name: name.clone(),
                source: source.clone(),
                context: context.clone(),
                file: file.clone(),
                target: target.clone(),
                platforms: platforms.clone(),
                build_args: build_args.clone(),
                destination: destination.clone(),
                network: network.clone(),
            },
            StateKind::Subworkflow {
                workflow_id,
                mode,
                result_key,
                input,
            } => StateKindYaml::Subworkflow {
                workflow_id: workflow_id.clone(),
                mode: match mode {
                    crate::domain::workflow::SubworkflowMode::Blocking => "blocking".to_string(),
                    crate::domain::workflow::SubworkflowMode::FireAndForget => {
                        "fire_and_forget".to_string()
                    }
                },
                result_key: result_key.clone(),
                input: input.clone(),
            },
        }
    }

    fn transition_to_yaml(transition: &TransitionRule) -> TransitionRuleYaml {
        TransitionRuleYaml {
            condition: Self::condition_to_yaml(&transition.condition),
            target: transition.target.as_str().to_string(),
            feedback: transition.feedback.clone(),
        }
    }

    fn condition_to_yaml(condition: &TransitionCondition) -> TransitionConditionYaml {
        match condition {
            TransitionCondition::Always => TransitionConditionYaml::Always,
            TransitionCondition::OnSuccess => TransitionConditionYaml::OnSuccess,
            TransitionCondition::OnFailure => TransitionConditionYaml::OnFailure,
            TransitionCondition::ExitCodeZero => TransitionConditionYaml::ExitCodeZero,
            TransitionCondition::ExitCodeNonZero => TransitionConditionYaml::ExitCodeNonZero,
            TransitionCondition::ExitCode { value } => {
                TransitionConditionYaml::ExitCode { value: *value }
            }
            TransitionCondition::ScoreAbove { threshold } => TransitionConditionYaml::ScoreAbove {
                threshold: *threshold,
            },
            TransitionCondition::ScoreBelow { threshold } => TransitionConditionYaml::ScoreBelow {
                threshold: *threshold,
            },
            TransitionCondition::ScoreBetween { min, max } => {
                TransitionConditionYaml::ScoreBetween {
                    min: *min,
                    max: *max,
                }
            }
            TransitionCondition::ConfidenceAbove { threshold } => {
                TransitionConditionYaml::ConfidenceAbove {
                    threshold: *threshold,
                }
            }
            TransitionCondition::Consensus {
                threshold,
                agreement,
            } => TransitionConditionYaml::Consensus {
                threshold: *threshold,
                agreement: *agreement,
            },
            TransitionCondition::AllApproved => TransitionConditionYaml::AllApproved,
            TransitionCondition::AnyRejected => TransitionConditionYaml::AnyRejected,
            TransitionCondition::InputEquals { value } => TransitionConditionYaml::InputEquals {
                value: value.clone(),
            },
            TransitionCondition::InputEqualsYes => TransitionConditionYaml::InputEqualsYes,
            TransitionCondition::InputEqualsNo => TransitionConditionYaml::InputEqualsNo,
            TransitionCondition::Custom { expression } => TransitionConditionYaml::Custom {
                expression: expression.clone(),
            },
            TransitionCondition::ScoreAndConfidenceAbove { threshold } => {
                TransitionConditionYaml::ScoreAndConfidenceAbove {
                    threshold: *threshold,
                }
            }
        }
    }
}

// ============================================================================
// Errors
// ============================================================================

#[derive(Debug, thiserror::Error)]
pub enum WorkflowParseError {
    #[error("IO error reading {path}: {error}")]
    IoError { path: String, error: String },

    #[error("YAML parse error: {0}")]
    YamlError(String),

    #[error("Invalid API version: expected '{expected}', got '{got}'")]
    InvalidApiVersion { expected: String, got: String },

    #[error("Invalid kind: expected '{expected}', got '{got}'")]
    InvalidKind { expected: String, got: String },

    #[error("Validation error: {0}")]
    ValidationError(String),
}

/// AEGIS ADR-050 clause 9 (ITEM-66): a workflow declares its volumes only
/// under `spec.storage.shared_volumes`, each with a `storage_class`. The
/// retired top-level `spec.volumes` and a `persistent` key on a workflow
/// volume are refused, never dropped unread; pre-alpha, so there is no
/// compatibility path. A state-level `volumes:` mount is not touched.
fn refuse_retired_volumes(manifest: &serde_yaml::Value) -> Result<(), String> {
    let Some(spec) = manifest.get("spec") else {
        return Ok(());
    };
    if spec.get("volumes").is_some() {
        return Err(
            "spec.volumes is retired: declare a workflow's volumes under \
             spec.storage.shared_volumes, each with a storage_class, and mount them \
             from a state's volumes:"
                .to_string(),
        );
    }
    let Some(storage) = spec.get("storage") else {
        return Ok(());
    };
    let retired = |volume: &serde_yaml::Value, at: &str| {
        volume.get("persistent").map(|_| {
            format!(
                "{at} carries persistent, which is retired: set storage_class: \
                 persistent or storage_class: ephemeral instead"
            )
        })
    };
    if let Some(sentence) = storage
        .get("workspace")
        .and_then(|workspace| retired(workspace, "spec.storage.workspace"))
    {
        return Err(sentence);
    }
    for volume in storage
        .get("shared_volumes")
        .and_then(serde_yaml::Value::as_sequence)
        .into_iter()
        .flatten()
    {
        let name = volume
            .get("name")
            .and_then(serde_yaml::Value::as_str)
            .unwrap_or_default();
        if let Some(sentence) = retired(
            volume,
            &format!("spec.storage.shared_volumes: the volume '{name}'"),
        ) {
            return Err(sentence);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_output_handlers_template_has_no_parts() {
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: test-workflow
  version: "1.0.0"
spec:
  initial_state: START
  states:
    START:
      kind: Agent
      agent: coder-v1
      input: "{{input}}"
      output_handler:
        type: agent
        agent_id: formatter
        input_template: "TEMPLATE"
      transitions: []
"#;
        WorkflowParser::parse_yaml(&yaml.replace("TEMPLATE", "Format: {{output}}"))
            .expect("a template that stands alone is taken");
        let refused = WorkflowParser::parse_yaml(&yaml.replace("TEMPLATE", "{{> note}}"))
            .expect_err("a template with parts is refused")
            .to_string();
        assert!(refused.contains("START"), "{refused}");
        assert!(refused.contains("parts"), "{refused}");
    }

    #[test]
    fn test_parse_simple_workflow() {
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: test-workflow
  version: "1.0.0"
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

        let result = WorkflowParser::parse_yaml(yaml);
        assert!(
            result.is_ok(),
            "simple workflow YAML failed to parse: {:?}",
            result.err()
        );
        let workflow = result.expect("simple workflow YAML should parse successfully");
        assert_eq!(
            workflow.metadata.name, "test-workflow",
            "workflow name did not match expected value"
        );
        assert_eq!(
            workflow.spec.states.len(),
            2,
            "expected exactly 2 states in the parsed workflow"
        );
    }

    #[test]
    fn test_invalid_api_version() {
        let yaml = r#"
apiVersion: invalid/v1
kind: Workflow
metadata:
  name: test
spec:
  initial_state: START
  states:
    START:
      kind: Action
      action: update_blackboard
      args:
        note: echo
      transitions: []
"#;

        let result = WorkflowParser::parse_yaml(yaml);
        assert!(
            result.is_err(),
            "expected parse to fail for invalid apiVersion, but it succeeded"
        );
        assert!(
            matches!(result, Err(WorkflowParseError::InvalidApiVersion { .. })),
            "expected InvalidApiVersion error variant, got: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_workflow_round_trip() {
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: roundtrip-test
spec:
  initial_state: START
  states:
    START:
      kind: Action
      action: update_blackboard
      args:
        note: echo "hello"
      transitions: []
"#;

        let workflow =
            WorkflowParser::parse_yaml(yaml).expect("round-trip source YAML should parse");
        let yaml_out = WorkflowParser::to_yaml(&workflow)
            .expect("workflow domain object should serialize to YAML");
        let workflow2 = WorkflowParser::parse_yaml(&yaml_out)
            .expect("re-serialized YAML should parse without error");

        assert_eq!(
            workflow.metadata.name, workflow2.metadata.name,
            "workflow name must survive round-trip serialization"
        );
        assert_eq!(
            workflow.spec.states.len(),
            workflow2.spec.states.len(),
            "state count must survive round-trip serialization"
        );
    }

    #[test]
    fn test_parse_container_run_state() {
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: ci-build
  version: "1.0.0"
spec:
  initial_state: build
  storage:
    shared_volumes:
      - name: cargo-cache
        storage_class: persistent
        size_limit_bytes: 2147483648
  states:
    build:
      kind: ContainerRun
      name: cargo-build
      image: "rust:1.75-alpine"
      command: ["cargo", "build", "--release"]
      env:
        CARGO_HOME: /cargo-cache
      workdir: /workspace
      volumes:
        - name: cargo-cache
          mount_path: /cargo-cache
          read_only: false
      resources:
        cpu: 2000
        memory: "4Gi"
        timeout: 10m
      retry:
        max_attempts: 2
        backoff: "5s"
      shell: false
      transitions: []
"#;

        let result = WorkflowParser::parse_yaml(yaml);
        assert!(result.is_ok(), "parse failed: {:?}", result.err());

        let workflow = result.unwrap();
        assert_eq!(workflow.metadata.name, "ci-build");
        assert_eq!(workflow.spec.storage.shared_volumes.len(), 1);
        assert_eq!(workflow.spec.storage.shared_volumes[0].name, "cargo-cache");

        let build_state = workflow
            .spec
            .states
            .values()
            .next()
            .expect("expected one state");

        match &build_state.kind {
            crate::domain::workflow::StateKind::ContainerRun {
                name,
                image,
                command,
                volumes,
                resources,
                retry,
                shell,
                ..
            } => {
                assert_eq!(name, "cargo-build");
                assert_eq!(image, "rust:1.75-alpine");
                assert_eq!(command, &["cargo", "build", "--release"]);
                assert_eq!(volumes.len(), 1);
                assert_eq!(volumes[0].name, "cargo-cache");
                assert_eq!(volumes[0].mount_path, "/cargo-cache");
                assert!(!volumes[0].read_only);
                let res = resources.as_ref().expect("resources should be present");
                assert_eq!(res.cpu, Some(2000));
                assert_eq!(res.memory.as_deref(), Some("4Gi"));
                let r = retry.as_ref().expect("retry should be present");
                assert_eq!(r.max_attempts, 2);
                assert_eq!(r.backoff.as_deref(), Some("5s"));
                assert!(!shell);
            }
            other => panic!("expected ContainerRun, got {other:?}"),
        }
    }

    #[test]
    fn test_parse_parallel_container_run() {
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: parallel-tests
spec:
  initial_state: test
  states:
    test:
      kind: ParallelContainerRun
      completion: all_succeed
      steps:
        - name: unit-tests
          image: "rust:1.75-alpine"
          command: ["cargo", "test", "--lib"]
          shell: false
        - name: integration-tests
          image: "rust:1.75-alpine"
          command: ["cargo", "test", "--test", "*"]
          shell: false
      transitions: []
"#;

        let result = WorkflowParser::parse_yaml(yaml);
        assert!(result.is_ok(), "parse failed: {:?}", result.err());

        let workflow = result.unwrap();
        let state = workflow.spec.states.values().next().unwrap();

        match &state.kind {
            crate::domain::workflow::StateKind::ParallelContainerRun {
                steps, completion, ..
            } => {
                assert_eq!(steps.len(), 2);
                assert_eq!(steps[0].name, "unit-tests");
                assert_eq!(steps[1].name, "integration-tests");
                assert_eq!(
                    *completion,
                    crate::domain::workflow::ParallelCompletionStrategy::AllSucceed
                );
            }
            other => panic!("expected ParallelContainerRun, got {other:?}"),
        }
    }

    /// Two container states, `first` and `second` written into each. A refusal
    /// shows `…` for every text the manifest holds, so no name here is a word
    /// that a test looks for.
    fn two_steps(first: &str, second: &str) -> Result<Workflow, String> {
        let yaml = format!(
            r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: on-a-runner
spec:
  initial_state: ONE
  states:
    ONE:
      kind: ContainerRun
      name: first
      image: "alpine:3.20"
      command: ["true"]
      {first}
      transitions:
        - condition: always
          target: TWO
    TWO:
      kind: ParallelContainerRun
      completion: all_succeed
      steps:
        - {{ name: second, image: "alpine:3.20", command: ["true"] }}
      {second}
      transitions: []
"#
        );
        WorkflowParser::parse_yaml(&yaml).map_err(|e| e.to_string())
    }

    /// ADR-117, Update of 2026-12-30: what the steps name is one machine,
    /// kept as it was written.
    #[test]
    fn the_steps_of_a_run_name_one_runner() {
        use crate::domain::runner_choice::{runs_on, RunsOn};
        const NODE: &str = "6f9619ff-8b86-4011-b42d-00c04fc964ff";
        let labels =
            |labels: &str| format!("placement: edge\n      edge: {{ labels: [{labels}] }}");
        let node = |node: &str| format!("placement: edge\n      edge: {{ node: \"{node}\" }}");

        assert_eq!(runs_on(&two_steps("", "").unwrap().spec), Ok(None));
        let written = two_steps(&labels("linux"), &labels("gpu, linux")).unwrap();
        let expected = RunsOn {
            labels: vec!["linux".to_string(), "gpu".to_string()],
            ..RunsOn::default()
        };
        let yaml = WorkflowParser::to_yaml(&written).unwrap();
        let read = WorkflowParser::parse_yaml(&yaml).unwrap();
        let stored = serde_json::to_value(&written.spec).unwrap();
        let stored: WorkflowSpec = serde_json::from_value(stored).unwrap();
        for spec in [&written.spec, &read.spec, &stored] {
            assert_eq!(runs_on(spec), Ok(Some(expected.clone())));
        }
        let both = two_steps(&node(NODE), &labels("gpu")).unwrap();
        let both = runs_on(&both.spec).unwrap().unwrap();
        assert_eq!(both.node.unwrap().to_string(), NODE);
        assert_eq!(both.said(), format!("edge host {NODE} with the label gpu"));

        let other = "7a9619ff-8b86-4011-b42d-00c04fc964aa";
        let long = "a".repeat(65);
        let many = (0..17).map(|n| format!("l{n}")).collect::<Vec<_>>();
        for (first, second, why) in [
            (labels("linux"), String::new(), "names no runner"),
            (node(NODE), node(other), "names another machine"),
            (node("mine"), node("mine"), "is not a node id"),
            (labels(""), labels("linux"), "exactly one"),
            (labels("-linux"), labels("linux"), "is no label"),
            (labels("\"a b\""), labels("linux"), "is no label"),
            (labels(&long), labels("linux"), "is no label"),
            (labels(&many.join(", ")), labels("linux"), "more than 16"),
            (
                "placement: edge".to_string(),
                labels("linux"),
                "needs `edge`",
            ),
            (
                "edge: { labels: [linux] }".to_string(),
                labels("linux"),
                "needs `placement: edge`",
            ),
        ] {
            let refused = two_steps(&first, &second).expect_err(why);
            assert!(refused.contains(why), "{first}: {refused}");
        }
    }

    /// ADR-117, third Update of 2026-12-30: a step may name an edge group, and
    /// beside any name that our servers may take over, which all steps say or
    /// none does.
    #[test]
    fn a_step_names_a_group_and_whether_our_servers_may_take_over() {
        use crate::domain::runner_choice::{run_on, runs_on};
        let edge = |edge: &str| format!("placement: edge\n      edge: {{ {edge} }}");
        let group = edge("group: \"our builders\", or_hosted: true");
        let labels = edge("labels: [gpu], or_hosted: true");
        let written = two_steps(&group, &labels).unwrap();
        let yaml = WorkflowParser::to_yaml(&written).unwrap();
        let read = WorkflowParser::parse_yaml(&yaml).unwrap();
        for spec in [&written.spec, &read.spec] {
            let on = runs_on(spec).unwrap().unwrap();
            assert!(on.or_hosted);
            assert_eq!(
                on.said(),
                "a runner of the group \"our builders\" with the label gpu"
            );
        }
        // The machine that a start names is not exchanged for our servers.
        let named = run_on(&written.spec, Some(uuid::Uuid::new_v4()));
        assert!(!named.unwrap().unwrap().or_hosted);

        // The refusal of an `edge` shows `…` for the word `edge` itself, which
        // the manifest holds as its `placement`.
        let one = || edge("group: box");
        let plain = two_steps(&one(), &one()).unwrap();
        assert!(!runs_on(&plain.spec).unwrap().unwrap().or_hosted);
        let long = edge(&format!("group: {}", "a".repeat(129)));
        for (first, second, why) in [
            (one(), edge("group: two"), "names another group"),
            (edge("group: box, labels: [gpu]"), one(), "exactly one"),
            (edge("or_hosted: true"), one(), "exactly one"),
            (edge("group: \" \""), one(), "….group"),
            // They turn the direction of the text, or are not seen at all.
            (edge(r#"group: "a\u202Eb""#), one(), "….group"),
            (edge(r#"group: "a\u2066b""#), one(), "….group"),
            (edge(r#"group: "a\u200Bb""#), one(), "….group"),
            (edge(r#"group: "a\u00ADb""#), one(), "….group"),
            (edge(r#"group: "a\uFEFFb""#), one(), "….group"),
            (long, one(), "….group"),
            (edge("group: box, or_hosted: true"), one(), "`or_hosted`"),
        ] {
            let refused = two_steps(&first, &second).expect_err(why);
            assert!(refused.contains(why), "{first}: {refused}");
        }
    }

    #[test]
    fn test_container_run_round_trip() {
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: container-roundtrip
spec:
  initial_state: build
  storage:
    shared_volumes:
      - name: workspace
        storage_class: ephemeral
  states:
    build:
      kind: ContainerRun
      name: docker-build
      image: "docker:24-dind"
      command: ["docker", "build", "-t", "myapp:latest", "."]
      env:
        DOCKER_BUILDKIT: "1"
      volumes:
        - name: workspace
          mount_path: /workspace
      shell: false
      transitions: []
"#;

        let workflow = WorkflowParser::parse_yaml(yaml).unwrap();
        let yaml_out = WorkflowParser::to_yaml(&workflow).unwrap();
        let workflow2 = WorkflowParser::parse_yaml(&yaml_out).unwrap();

        assert_eq!(workflow.metadata.name, workflow2.metadata.name);
        assert_eq!(
            workflow.spec.storage.shared_volumes.len(),
            workflow2.spec.storage.shared_volumes.len()
        );
        assert_eq!(
            workflow.spec.storage.shared_volumes[0].name,
            workflow2.spec.storage.shared_volumes[0].name
        );
        assert_eq!(workflow.spec.states.len(), workflow2.spec.states.len());

        // Verify ContainerRun fields survive the round-trip
        let state1 = workflow.spec.states.values().next().unwrap();
        let state2 = workflow2.spec.states.values().next().unwrap();
        match (&state1.kind, &state2.kind) {
            (
                crate::domain::workflow::StateKind::ContainerRun {
                    name: n1,
                    image: i1,
                    volumes: v1,
                    ..
                },
                crate::domain::workflow::StateKind::ContainerRun {
                    name: n2,
                    image: i2,
                    volumes: v2,
                    ..
                },
            ) => {
                assert_eq!(n1, n2);
                assert_eq!(i1, i2);
                assert_eq!(v1.len(), v2.len());
            }
            _ => panic!("both states should be ContainerRun after round-trip"),
        }
    }

    #[test]
    fn test_spec_volumes_validation_rejects_undeclared_mount() {
        // volume name in ContainerVolumeMount does not exist in spec.storage.shared_volumes
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: bad-volume-ref
spec:
  initial_state: build
  storage:
    shared_volumes:
      - name: declared-volume
        storage_class: ephemeral
  states:
    build:
      kind: ContainerRun
      name: step
      image: "alpine:3"
      command: ["ls"]
      volumes:
        - name: undeclared-volume
          mount_path: /data
      shell: false
      transitions: []
"#;

        let result = WorkflowParser::parse_yaml(yaml);
        assert!(
            result.is_err(),
            "Expected parse to fail for undeclared volume mount"
        );
        let err_str = result.unwrap_err().to_string();
        assert!(
            err_str.contains("undeclared-volume"),
            "Error message should mention the undeclared volume name, got: {err_str}"
        );
    }

    /// AEGIS ADR-050 clause 9 (ITEM-66): workflow volumes are declared only
    /// under `spec.storage.shared_volumes`; the retired top-level
    /// `spec.volumes` and a `persistent` key are refused, never dropped
    /// unread, while a state-level `volumes:` mount still parses.
    #[test]
    fn retired_spec_volumes_and_persistent_are_refused() {
        let manifest = |storage: &str| {
            format!(
                r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: retired-volumes
spec:
  initial_state: build
{storage}
  states:
    build:
      kind: ContainerRun
      name: step
      image: "alpine:3"
      command: ["ls"]
      volumes:
        - name: cache
          mount_path: /cache
      shell: false
      transitions: []
"#
            )
        };
        let mut complaints = Vec::new();

        let top_level = manifest(
            "  volumes:\n    - name: cache\n  storage:\n    shared_volumes:\n      - name: cache\n        storage_class: ephemeral",
        );
        match WorkflowParser::parse_yaml(&top_level) {
            Err(e)
                if e.to_string().contains("spec.volumes")
                    && e.to_string().contains("spec.storage.shared_volumes") => {}
            other => complaints.push(format!(
                "top-level spec.volumes answered {:?}",
                other.map(|w| w.metadata.name)
            )),
        }

        let persistent = manifest(
            "  storage:\n    shared_volumes:\n      - name: cache\n        persistent: true",
        );
        match WorkflowParser::parse_yaml(&persistent) {
            Err(e)
                if e.to_string().contains("'cache'")
                    && e.to_string().contains("persistent")
                    && e.to_string().contains("storage_class") => {}
            other => complaints.push(format!(
                "persistent: true on a shared volume answered {:?}",
                other.map(|w| w.metadata.name)
            )),
        }

        let declared = manifest(
            "  storage:\n    shared_volumes:\n      - name: cache\n        storage_class: persistent",
        );
        if let Err(e) = WorkflowParser::parse_yaml(&declared) {
            complaints.push(format!(
                "a shared volume with storage_class and its state-level mount was refused: {e}"
            ));
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    #[test]
    fn test_subworkflow_round_trip() {
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: parent-workflow
  version: "1.0.0"
spec:
  initial_state: TRIGGER_CHILD
  states:
    TRIGGER_CHILD:
      kind: Subworkflow
      workflow_id: child-workflow
      mode: blocking
      result_key: child_output
      input: "{{workflow.context.task}}"
      transitions:
        - condition: on_success
          target: DONE
    DONE:
      kind: Action
      action: update_blackboard
      args:
        note: "echo done"
      transitions: []
"#;
        let workflow = WorkflowParser::parse_yaml(yaml).expect("Should parse Subworkflow YAML");
        assert_eq!(workflow.metadata.name, "parent-workflow");

        // Verify Subworkflow state
        let state = workflow
            .spec
            .states
            .get(&crate::domain::workflow::StateName::new("TRIGGER_CHILD").unwrap())
            .expect("TRIGGER_CHILD state should exist");
        match &state.kind {
            StateKind::Subworkflow {
                workflow_id,
                mode,
                result_key,
                input,
            } => {
                assert_eq!(workflow_id, "child-workflow");
                assert_eq!(*mode, crate::domain::workflow::SubworkflowMode::Blocking);
                assert_eq!(result_key.as_deref(), Some("child_output"));
                assert_eq!(input.as_deref(), Some("{{workflow.context.task}}"));
            }
            other => panic!("Expected Subworkflow, got {:?}", other),
        }

        // Round-trip: convert back to YAML and re-parse
        let yaml_out = WorkflowParser::to_yaml(&workflow).expect("Should serialize to YAML");
        let reparsed = WorkflowParser::parse_yaml(&yaml_out).expect("Should re-parse from YAML");
        assert_eq!(reparsed.metadata.name, "parent-workflow");
    }

    // ========================================================================
    // Regression tests: output_schema and output_template parsing
    // ========================================================================

    #[test]
    fn test_parse_workflow_with_output_schema_and_template() {
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: output-fields-test
  version: "1.0.0"
  output_schema:
    type: object
    properties:
      summary:
        type: string
    required:
      - summary
  output_template:
    summary: "{{blackboard.final_summary}}"
spec:
  initial_state: START
  states:
    START:
      kind: Action
      action: update_blackboard
      args:
        note: echo "done"
      transitions: []
"#;

        let workflow = WorkflowParser::parse_yaml(yaml)
            .expect("workflow with output_schema and output_template should parse");

        assert!(
            workflow.metadata.output_schema.is_some(),
            "output_schema must be populated when present in YAML"
        );
        let schema = workflow.metadata.output_schema.as_ref().unwrap();
        assert_eq!(
            schema["type"], "object",
            "output_schema.type must be 'object'"
        );
        assert_eq!(
            schema["properties"]["summary"]["type"], "string",
            "output_schema must preserve nested property types"
        );

        assert!(
            workflow.metadata.output_template.is_some(),
            "output_template must be populated when present in YAML"
        );
        let template = workflow.metadata.output_template.as_ref().unwrap();
        assert_eq!(
            template["summary"], "{{blackboard.final_summary}}",
            "output_template must preserve Handlebars expressions"
        );
    }

    #[test]
    fn test_parse_workflow_without_output_fields_is_backwards_compatible() {
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: no-output-fields
spec:
  initial_state: START
  states:
    START:
      kind: Action
      action: update_blackboard
      args:
        note: echo "done"
      transitions: []
"#;

        let workflow = WorkflowParser::parse_yaml(yaml)
            .expect("workflow without output fields should parse (backwards compatible)");

        assert!(
            workflow.metadata.output_schema.is_none(),
            "output_schema must be None when absent from YAML"
        );
        assert!(
            workflow.metadata.output_template.is_none(),
            "output_template must be None when absent from YAML"
        );
    }

    #[test]
    fn test_output_schema_and_template_round_trip() {
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: output-roundtrip
  output_schema:
    type: object
    properties:
      answer:
        type: string
  output_template:
    answer: "{{blackboard.result}}"
spec:
  initial_state: START
  states:
    START:
      kind: Action
      action: update_blackboard
      args:
        note: echo "done"
      transitions: []
"#;

        let workflow = WorkflowParser::parse_yaml(yaml).expect("initial parse should succeed");
        let yaml_out =
            WorkflowParser::to_yaml(&workflow).expect("serialization to YAML should succeed");
        let reparsed =
            WorkflowParser::parse_yaml(&yaml_out).expect("re-parsed YAML should succeed");

        assert_eq!(
            workflow.metadata.output_schema, reparsed.metadata.output_schema,
            "output_schema must survive round-trip serialization"
        );
        assert_eq!(
            workflow.metadata.output_template, reparsed.metadata.output_template,
            "output_template must survive round-trip serialization"
        );
    }

    const A_FAILED_END: &str = r#"apiVersion: 100monkeys.ai/v1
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
"#;

    #[test]
    fn a_terminal_state_that_says_outcome_failed_ends_the_run_failed() {
        let workflow = WorkflowParser::parse_yaml(A_FAILED_END)
            .expect("a terminal state may say outcome: failed");
        let failed = StateName::new("FAILED").expect("state name");
        let passed = StateName::new("PASSED").expect("state name");
        assert_eq!(workflow.spec.states[&failed].outcome, StateOutcome::Failed);
        assert_eq!(
            workflow.spec.states[&passed].outcome,
            StateOutcome::Completed
        );
    }

    #[test]
    fn a_state_with_transitions_cannot_say_outcome_failed() {
        let yaml = A_FAILED_END.replace(
            "      command: [\"false\"]\n",
            "      command: [\"false\"]\n      outcome: failed\n",
        );
        let err = WorkflowParser::parse_yaml(&yaml)
            .expect_err("a state with transitions cannot end the run failed");
        assert!(
            err.to_string().contains(
                "state 'CHECK' has transitions, so it cannot end the run: only a terminal state (transitions: []) may say outcome: failed"
            ),
            "unexpected refusal: {err}"
        );
    }

    #[test]
    fn outcome_failed_survives_a_round_trip_and_completed_is_not_written() {
        let workflow = WorkflowParser::parse_yaml(A_FAILED_END).expect("parses");
        let yaml = WorkflowParser::to_yaml(&workflow).expect("serialises");
        assert_eq!(yaml.matches("outcome:").count(), 1, "{yaml}");
        assert!(yaml.contains("outcome: failed"), "{yaml}");
        let again = WorkflowParser::parse_yaml(&yaml).expect("re-parses");
        let failed = StateName::new("FAILED").expect("state name");
        assert_eq!(again.spec.states[&failed].outcome, StateOutcome::Failed);
    }

    #[test]
    fn an_unknown_outcome_is_refused() {
        let yaml = A_FAILED_END.replace("outcome: failed", "outcome: aborted");
        assert!(WorkflowParser::parse_yaml(&yaml).is_err());
    }

    // AEGIS ADR-015, Update of 2026-12-19 (`needs`): a state may name the
    // states it needs; registration refuses an unknown or self name, a
    // cycle, `needs` on the initial state and a transition into such a state.
    const A_DIAMOND: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: diamond
  version: "1.0.0"
spec:
  initial_state: A
  states:
    A:
      kind: ContainerRun
      name: a
      image: "alpine:3.20"
      command: ["true"]
      transitions: []
    B:
      kind: ContainerRun
      name: b
      image: "alpine:3.20"
      command: ["true"]
      needs: [A]
      transitions: []
    C:
      kind: ContainerRun
      name: c
      image: "alpine:3.20"
      command: ["true"]
      needs: [A]
      transitions: []
    D:
      kind: ContainerRun
      name: d
      image: "alpine:3.20"
      command: ["true"]
      needs: [B, C]
      transitions: []
"#;

    fn needs_refusal(yaml: &str) -> String {
        WorkflowParser::parse_yaml(yaml)
            .expect_err("the manifest is refused")
            .to_string()
    }

    // AEGIS ADR-050, Update of 2026-12-19, E4 item 5: `spec.concurrency`
    // and a state's own block are parsed, validated and mapped to the worker.
    const A_DEPLOY: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: deploy
  version: "1.0.0"
spec:
  initial_state: MIGRATE
  concurrency:
    group: "deploy-{{input.environment}}"
    cancel_in_progress: true
  states:
    MIGRATE:
      kind: ContainerRun
      name: migrate
      image: "alpine:3.20"
      command: ["true"]
      concurrency: { group: deploy-production }
      transitions: []
"#;

    #[test]
    fn a_workflow_and_a_state_name_their_concurrency_groups() {
        let workflow = WorkflowParser::parse_yaml(A_DEPLOY).expect("the deploy parses");
        assert_eq!(
            workflow.spec.concurrency,
            Some(crate::domain::workflow::ConcurrencyGroup {
                group: "deploy-{{input.environment}}".to_string(),
                cancel_in_progress: true,
            })
        );
        let migrate = StateName::new("MIGRATE").expect("state name");
        assert_eq!(
            workflow.spec.states[&migrate].concurrency,
            Some(crate::domain::workflow::ConcurrencyGroup {
                group: "deploy-production".to_string(),
                cancel_in_progress: false,
            })
        );

        let yaml = WorkflowParser::to_yaml(&workflow).expect("serialises");
        let again = WorkflowParser::parse_yaml(&yaml).expect("re-parses");
        assert_eq!(again.spec.concurrency, workflow.spec.concurrency);
        assert_eq!(
            again.spec.states[&migrate].concurrency,
            workflow.spec.states[&migrate].concurrency
        );
        let diamond = WorkflowParser::parse_yaml(A_DIAMOND).expect("a diamond parses");
        let diamond_yaml = WorkflowParser::to_yaml(&diamond).expect("serialises");
        assert!(!diamond_yaml.contains("concurrency"), "{diamond_yaml}");
    }

    /// `A_DEPLOY` with its MIGRATE state in the environment `value` gives, and
    /// the time to be reviewed.
    fn a_deploy_in(value: &str) -> String {
        A_DEPLOY
            .replace(
                "      concurrency: { group: deploy-production }\n",
                &format!("      environment: {value}\n"),
            )
            .replace("spec:\n", "spec:\n  timeout: 80h\n")
    }

    /// A workflow of one state after another, each in one of `environments`,
    /// whose spec begins with `line`.
    fn a_deploy_through(environments: &[&str], line: &str) -> String {
        let states: String = environments
            .iter()
            .enumerate()
            .map(|(i, environment)| {
                let transitions = if i + 1 == environments.len() {
                    " []".to_string()
                } else {
                    format!(
                        "\n        - condition: on_success\n          target: STEP{}",
                        i + 1
                    )
                };
                format!(
                    r#"
    STEP{i}:
      kind: ContainerRun
      name: step{i}
      image: "alpine:3.20"
      command: ["true"]
      environment: {environment}
      transitions:{transitions}"#
                )
            })
            .collect();
        format!(
            r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: deploy
  version: "1.0.0"
spec:
  {line}
  initial_state: STEP0
  states:{states}
"#
        )
    }

    /// AEGIS ADR-015, "a run is not ended while it waits to enter a deploy
    /// environment", item 1: a deploy its reviews could outlast is refused.
    #[test]
    fn a_deploy_its_reviews_could_outlast_is_refused_at_registration() {
        let one =
            "this workflow enters deploy environment production, and each review may wait 72h; ";
        let two = "this workflow enters deploy environments production, staging, and each review may wait 72h; ";
        for (environments, line, sentence) in [
            (
                &["production"][..],
                "context: {}",
                format!("{one}spec.timeout is not set, so a run ends at 6h. Set it to longer than 72h, with time for the run as well"),
            ),
            (
                &["production"][..],
                "timeout: 26h",
                format!("{one}spec.timeout is 26h. Set it to longer than 72h, with time for the run as well"),
            ),
            (
                &["production"][..],
                "timeout: 72h",
                format!("{one}spec.timeout is 72h. Set it to longer than 72h, with time for the run as well"),
            ),
            (
                &["staging", "production"][..],
                "timeout: 80h",
                format!("{two}spec.timeout is 80h. Set it to longer than 144h, with time for the run as well"),
            ),
        ] {
            let refusal = WorkflowParser::parse_yaml(&a_deploy_through(environments, line))
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default();
            assert!(refusal.contains(&sentence), "{line}: {refusal:?}");
        }
    }

    /// Item 1: with the time for each different environment's review the
    /// deploy is registered, and an environment named twice is reviewed once.
    #[test]
    fn a_deploy_with_time_for_its_reviews_is_registered() {
        for (environments, line) in [
            (&["production"][..], "timeout: 80h"),
            (&["production", "production"][..], "timeout: 80h"),
            (&["staging", "production"][..], "timeout: 150h"),
        ] {
            WorkflowParser::parse_yaml(&a_deploy_through(environments, line))
                .unwrap_or_else(|e| panic!("{environments:?}, {line}: {e}"));
        }
    }

    /// Carbon Forge ADR-0217 D3.9: a state names its environment, which the
    /// worker is sent and a state naming none does not carry.
    #[test]
    fn a_state_names_its_environment() {
        let workflow =
            WorkflowParser::parse_yaml(&a_deploy_in("production")).expect("the deploy parses");
        let migrate = StateName::new("MIGRATE").expect("state name");
        assert_eq!(
            workflow.spec.states[&migrate].environment.as_deref(),
            Some("production")
        );
        let yaml = WorkflowParser::to_yaml(&workflow).expect("serialises");
        let again = WorkflowParser::parse_yaml(&yaml).expect("re-parses");
        assert_eq!(
            again.spec.states[&migrate].environment.as_deref(),
            Some("production")
        );
        let sent = |workflow: &Workflow| {
            serde_json::to_value(
                crate::application::temporal_mapper::TemporalWorkflowMapper::to_temporal_definition(
                    workflow,
                    &crate::domain::tenant::TenantId::consumer(),
                )
                .expect("maps"),
            )
            .expect("json")
        };
        assert_eq!(
            sent(&workflow)["states"]["MIGRATE"]["environment"],
            "production"
        );
        let diamond = WorkflowParser::parse_yaml(A_DIAMOND).expect("a diamond parses");
        let diamond_yaml = WorkflowParser::to_yaml(&diamond).expect("serialises");
        assert!(!diamond_yaml.contains("environment"), "{diamond_yaml}");
        assert!(sent(&diamond)["states"]["A"].get("environment").is_none());
    }

    /// An environment is a literal name: a template, or a name no
    /// environment can have, is refused at registration.
    #[test]
    fn an_environment_that_is_no_name_is_refused_at_registration() {
        for bad in ["\"\"", "\"{{input.environment}}\"", "\"prod uction\""] {
            let refused = WorkflowParser::parse_yaml(&a_deploy_in(bad))
                .expect_err("a malformed environment was registered")
                .to_string();
            assert!(refused.contains("environment"), "{refused}");
            assert!(refused.contains("MIGRATE"), "{refused}");
        }
    }

    #[test]
    fn the_worker_is_sent_the_workflows_group_and_each_states_own() {
        let workflow = WorkflowParser::parse_yaml(A_DEPLOY).expect("the deploy parses");
        let definition =
            crate::application::temporal_mapper::TemporalWorkflowMapper::to_temporal_definition(
                &workflow,
                &crate::domain::tenant::TenantId::consumer(),
            )
            .expect("maps");
        let sent = serde_json::to_value(&definition).expect("json");
        assert_eq!(
            sent["concurrency"],
            serde_json::json!({"group": "deploy-{{input.environment}}", "cancel_in_progress": true})
        );
        assert_eq!(
            sent["states"]["MIGRATE"]["concurrency"],
            serde_json::json!({"group": "deploy-production", "cancel_in_progress": false})
        );
        let diamond = WorkflowParser::parse_yaml(A_DIAMOND).expect("a diamond parses");
        let plain = serde_json::to_value(
            crate::application::temporal_mapper::TemporalWorkflowMapper::to_temporal_definition(
                &diamond,
                &crate::domain::tenant::TenantId::consumer(),
            )
            .expect("maps"),
        )
        .expect("json");
        assert!(plain.get("concurrency").is_none());
        assert!(plain["states"]["A"].get("concurrency").is_none());
    }

    #[test]
    fn a_group_that_can_name_nothing_is_refused_at_registration() {
        let empty = A_DEPLOY.replace(r#"group: "deploy-{{input.environment}}""#, r#"group: "  ""#);
        assert!(
            needs_refusal(&empty)
                .contains("the concurrency group of the workflow is refused: `group` is empty"),
            "{}",
            needs_refusal(&empty)
        );
        let long = A_DEPLOY.replace(
            "group: deploy-production",
            &format!("group: {}", "g".repeat(257)),
        );
        assert!(
            needs_refusal(&long).contains(
                "the concurrency group of state 'MIGRATE' is refused: `group` is longer than 256 bytes"
            ),
            "{}",
            needs_refusal(&long)
        );
        let unknown = A_DEPLOY.replace(
            "cancel_in_progress: true",
            "cancel_in_progress: true\n    queue: true",
        );
        assert!(WorkflowParser::parse_yaml(&unknown).is_err());
    }

    // AEGIS ADR-169, Update of 2026-12-19 (where a service is declared):
    // a container state declares its services; peers stay explicit.
    const A_TEST_WITH_POSTGRES: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: ci
  version: "1.0.0"
spec:
  initial_state: TEST
  states:
    TEST:
      kind: ContainerRun
      name: test
      image: "node:24"
      command: ["npm", "test"]
      network:
        peers:
          - { service: postgres, ports: [5432] }
      services:
        - name: postgres
          image: "pgvector/pgvector:pg18"
          env:
            POSTGRES_PASSWORD: "{{input.password}}"
          ports: [5432]
      transitions: []
"#;

    #[test]
    fn a_container_state_declares_its_services() {
        let workflow =
            WorkflowParser::parse_yaml(A_TEST_WITH_POSTGRES).expect("the manifest parses");
        let test = StateName::new("TEST").expect("state name");
        let services = &workflow.spec.states[&test].services;
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].name, "postgres");
        assert_eq!(services[0].ports, vec![5432]);
        assert_eq!(services[0].env["POSTGRES_PASSWORD"], "{{input.password}}");
        assert!(services[0].network.is_none());

        let yaml = WorkflowParser::to_yaml(&workflow).expect("serialises");
        let again = WorkflowParser::parse_yaml(&yaml).expect("re-parses");
        assert_eq!(&again.spec.states[&test].services, services);

        let sent = serde_json::to_value(
            crate::application::temporal_mapper::TemporalWorkflowMapper::to_temporal_definition(
                &workflow,
                &crate::domain::tenant::TenantId::consumer(),
            )
            .expect("maps"),
        )
        .expect("json");
        assert_eq!(sent["states"]["TEST"]["services"][0]["name"], "postgres");
        assert_eq!(
            sent["states"]["TEST"]["services"][0]["ports"],
            serde_json::json!([5432])
        );
    }

    #[test]
    fn each_services_refusal_is_its_own() {
        let cases = [
            (
                A_TEST_WITH_POSTGRES.replace("{ service: postgres, ports: [5432] }", "{ service: redis, ports: [6379] }"),
                "peer rule names service 'redis', which this state does not declare",
            ),
            (
                A_TEST_WITH_POSTGRES.replace("{ service: postgres, ports: [5432] }", "{ service: postgres, ports: [5433] }"),
                "peer rule names port 5433 of service 'postgres', which the service does not declare",
            ),
            (
                A_TEST_WITH_POSTGRES.replace("ports: [5432]\n      transitions", "ports: []\n      transitions"),
                "service 'postgres' must declare the TCP ports it listens on",
            ),
            (
                A_TEST_WITH_POSTGRES.replace("- name: postgres", "- name: Postgres_DB"),
                "service name 'Postgres_DB' is not a DNS label",
            ),
            (
                A_TEST_WITH_POSTGRES.replace(
                    "      transitions: []",
                    "        - name: postgres\n          image: postgres:17\n          ports: [5432]\n      transitions: []",
                ),
                "service 'postgres' is declared twice",
            ),
            (
                A_TEST_WITH_POSTGRES.replace("image: \"pgvector/pgvector:pg18\"", "image: \" \""),
                "service 'postgres' names no image",
            ),
        ];
        for (yaml, refusal) in cases {
            let error = needs_refusal(&yaml);
            assert!(
                error.contains(refusal),
                "expected {refusal:?}, got {error:?}\n{yaml}"
            );
        }
        // A value in the wrong place: the refusal says where and what belongs
        // there, and does not repeat it.
        let misplaced = A_TEST_WITH_POSTGRES.replace(
            "ports: [5432]\n      transitions",
            "ports: [cornerstone]\n      transitions",
        );
        assert_ne!(misplaced, A_TEST_WITH_POSTGRES);
        let error = needs_refusal(&misplaced);
        assert!(error.contains("ports"), "{error}");
        assert!(error.contains("not text"), "{error}");
        assert!(!error.contains("cornerstone"), "{error}");
        let unknown = A_TEST_WITH_POSTGRES.replace(
            "ports: [5432]\n      transitions",
            "ports: [5432]\n          healthcheck: pg_isready\n      transitions",
        );
        assert!(
            WorkflowParser::parse_yaml(&unknown).is_err(),
            "an unknown service field is refused"
        );
    }

    /// `A_TEST_WITH_POSTGRES` with a second service that names `peer` as its own.
    fn a_pooler_with_peer(peer: &str) -> String {
        A_TEST_WITH_POSTGRES.replace(
            "      transitions: []",
            &format!(
                "        - name: pgbouncer\n          image: \"pgbouncer:1\"\n          ports: [6432]\n          network:\n            peers:\n              - {peer}\n      transitions: []"
            ),
        )
    }

    #[test]
    fn a_service_may_name_a_service_before_it_as_its_peer() {
        let workflow =
            WorkflowParser::parse_yaml(&a_pooler_with_peer("{ service: postgres, ports: [5432] }"))
                .expect("a service names the one before it");
        let test = StateName::new("TEST").expect("state name");
        let pooler = &workflow.spec.states[&test].services[1];
        let peers = &pooler.network.as_ref().expect("a policy").peers;
        assert_eq!(peers[0].service, "postgres");
        assert_eq!(peers[0].ports, vec![5432]);
    }

    #[test]
    fn a_services_peer_must_be_a_service_declared_before_it() {
        for (peer, refusal) in [
            (
                "{ service: redis, ports: [6379] }",
                "service 'pgbouncer' names peer 'redis', which this state does not declare before it",
            ),
            (
                "{ service: pgbouncer, ports: [6432] }",
                "service 'pgbouncer' names peer 'pgbouncer', which this state does not declare before it",
            ),
            (
                "{ service: postgres, ports: [5433] }",
                "service 'pgbouncer' names port 5433 of peer 'postgres', which that service does not declare",
            ),
        ] {
            let error = needs_refusal(&a_pooler_with_peer(peer));
            assert!(
                error.contains(refusal),
                "expected {refusal:?}, got {error:?}"
            );
        }
    }

    /// ADR-169 D1: a workflow's `spec.network` bounds its services too.
    #[test]
    fn a_services_policy_is_never_wider_than_the_workflows() {
        let bounded = |peer: &str| {
            a_pooler_with_peer(peer)
                .replace("          ports: [5432]\n", "          ports: [5432, 5433]\n")
                .replace(
                    "  initial_state: TEST\n",
                    "  initial_state: TEST\n  network:\n    peers:\n      - { service: postgres, ports: [5432] }\n",
                )
        };
        WorkflowParser::parse_yaml(&bounded("{ service: postgres, ports: [5432] }"))
            .expect("a service may name what the workflow admits");
        let error = needs_refusal(&bounded("{ service: postgres, ports: [5433] }"));
        assert!(
            error.contains("service 'pgbouncer' has a peer rule")
                && error.contains("wider than the workflow's spec.network"),
            "{error}"
        );
    }

    /// The network layer tells a service's peers apart by port alone.
    #[test]
    fn a_services_peers_never_share_a_port() {
        let yaml = a_pooler_with_peer(
            "{ service: postgres, ports: [5432] }\n              - { service: replica, ports: [5432] }",
        )
        .replace(
            "        - name: pgbouncer\n",
            "        - name: replica\n          image: postgres:17\n          ports: [5432]\n        - name: pgbouncer\n",
        );
        let error = needs_refusal(&yaml);
        assert!(
            error.contains("service 'pgbouncer' names peers 'postgres' and 'replica' on port 5432"),
            "{error}"
        );
    }

    #[test]
    fn only_a_container_state_may_declare_services() {
        let yaml = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: not-a-container
  version: "1.0.0"
spec:
  initial_state: ASK
  states:
    ASK:
      kind: Human
      prompt: "ok?"
      services:
        - { name: postgres, image: "postgres:17", ports: [5432] }
      transitions: []
"#;
        let error = needs_refusal(yaml);
        assert!(
            error
                .contains("only a ContainerRun or ParallelContainerRun state may declare services"),
            "{error}"
        );
    }

    #[test]
    fn a_workflows_peer_rule_must_name_a_declared_service() {
        let yaml = A_TEST_WITH_POSTGRES.replace(
            "  initial_state: TEST\n",
            "  initial_state: TEST\n  network:\n    peers:\n      - { service: postgres, ports: [5432] }\n      - { service: redis, ports: [6379] }\n",
        );
        let error = needs_refusal(&yaml);
        assert!(
            error.contains("spec.network's peer rule names service 'redis' on ports [6379], which no state declares"),
            "{error}"
        );
    }

    #[test]
    fn a_state_names_the_states_it_needs() {
        let workflow = WorkflowParser::parse_yaml(A_DIAMOND).expect("a diamond parses");
        let d = StateName::new("D").expect("state name");
        let needs: Vec<&str> = workflow.spec.states[&d]
            .needs
            .iter()
            .map(|n| n.as_str())
            .collect();
        assert_eq!(needs, vec!["B", "C"]);
        let a = StateName::new("A").expect("state name");
        assert!(workflow.spec.states[&a].needs.is_empty());
    }

    #[test]
    fn needs_survives_a_round_trip_and_is_not_written_when_empty() {
        let workflow = WorkflowParser::parse_yaml(A_DIAMOND).expect("parses");
        let yaml = WorkflowParser::to_yaml(&workflow).expect("serialises");
        assert_eq!(yaml.matches("needs:").count(), 3, "{yaml}");
        let again = WorkflowParser::parse_yaml(&yaml).expect("re-parses");
        let d = StateName::new("D").expect("state name");
        assert_eq!(again.spec.states[&d].needs.len(), 2);
    }

    #[test]
    fn needs_naming_an_unknown_state_is_refused() {
        let yaml = A_DIAMOND.replace("needs: [B, C]", "needs: [B, NOPE]");
        assert!(
            needs_refusal(&yaml)
                .contains("state 'D' needs 'NOPE', which is not a state of this workflow"),
            "{}",
            needs_refusal(&yaml)
        );
    }

    #[test]
    fn a_state_that_needs_itself_is_refused() {
        let yaml = A_DIAMOND.replace("needs: [B, C]", "needs: [B, D]");
        assert!(
            needs_refusal(&yaml).contains("state 'D' needs itself"),
            "{}",
            needs_refusal(&yaml)
        );
    }

    #[test]
    fn a_cycle_of_needs_is_refused_and_quoted() {
        let yaml = A_DIAMOND
            .replace("      needs: [A]\n      transitions: []\n    C:", "      needs: [C]\n      transitions: []\n    C:")
            .replace("      name: c\n      image: \"alpine:3.20\"\n      command: [\"true\"]\n      needs: [A]", "      name: c\n      image: \"alpine:3.20\"\n      command: [\"true\"]\n      needs: [B]");
        let refusal = needs_refusal(&yaml);
        assert!(
            refusal.contains("the needs of states form a cycle: B → C → B")
                || refusal.contains("the needs of states form a cycle: C → B → C"),
            "{refusal}"
        );
    }

    #[test]
    fn the_initial_state_cannot_name_needs() {
        let yaml = A_DIAMOND.replace(
            "      name: a\n      image: \"alpine:3.20\"\n      command: [\"true\"]\n",
            "      name: a\n      image: \"alpine:3.20\"\n      command: [\"true\"]\n      needs: [B]\n",
        );
        assert!(
            needs_refusal(&yaml)
                .contains("state 'A' is the initial state, so it cannot name needs"),
            "{}",
            needs_refusal(&yaml)
        );
    }

    #[test]
    fn a_transition_into_a_state_with_needs_is_refused() {
        let yaml = A_DIAMOND.replacen(
            "      transitions: []\n    B:",
            "      transitions:\n        - condition: always\n          target: D\n    B:",
            1,
        );
        assert!(
            needs_refusal(&yaml).contains(
                "state 'D' is started by its needs; remove the transition into it from state 'A'"
            ),
            "{}",
            needs_refusal(&yaml)
        );
    }

    // ── image.build (AEGIS ADR-162 D1, Update of 2026-12-19) ────────────────

    /// The state as nuclear-notes' `.carbon/pipelines/ci.yaml` writes it.
    const AN_IMAGE_BUILD: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: ci-images
  version: "1.0.0"
spec:
  initial_state: START
  states:
    START:
      kind: ContainerRun
      name: start
      image: "alpine:3.20"
      command: ["true"]
      transitions: []
    APP_IMAGE:
      kind: image.build
      name: Image — app
      needs: [START]
      source: { tree: '{{input.carbon_pipeline.tree}}', revision: '{{input.carbon_pipeline.revision_id}}' }
      context: .
      file: apps/web/Dockerfile
      target: app
      platforms: [linux/amd64]
      build_args: { IMAGE_SHA: '{{input.carbon_pipeline.revision_id}}' }
      destination: nuclear-notes/app
      network:
        egress:
          - preset: npm
      transitions: []
"#;

    fn image_build_refusal(yaml: &str) -> String {
        WorkflowParser::parse_yaml(yaml)
            .expect_err("the manifest is refused")
            .to_string()
    }

    #[test]
    fn an_image_build_state_parses_as_ci_yaml_writes_it() {
        let workflow = WorkflowParser::parse_yaml(AN_IMAGE_BUILD).expect("an image.build parses");
        let state = &workflow.spec.states[&StateName::new("APP_IMAGE").expect("state name")];
        match &state.kind {
            crate::domain::workflow::StateKind::ImageBuild {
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
                assert_eq!(name, "Image — app");
                assert_eq!(source.tree, "{{input.carbon_pipeline.tree}}");
                assert_eq!(source.revision, "{{input.carbon_pipeline.revision_id}}");
                assert_eq!(context, ".");
                assert_eq!(file, "apps/web/Dockerfile");
                assert_eq!(target.as_deref(), Some("app"));
                assert_eq!(platforms, &vec!["linux/amd64".to_string()]);
                assert_eq!(
                    build_args.get("IMAGE_SHA").map(String::as_str),
                    Some("{{input.carbon_pipeline.revision_id}}")
                );
                assert_eq!(destination, "nuclear-notes/app");
                assert_eq!(network.as_ref().map(|n| n.egress.len()), Some(1));
            }
            other => panic!("expected ImageBuild, got {other:?}"),
        }
        assert_eq!(
            state.needs,
            vec![StateName::new("START").expect("state name")]
        );
    }

    #[test]
    fn an_image_build_state_survives_the_round_trip_as_image_build() {
        let workflow = WorkflowParser::parse_yaml(AN_IMAGE_BUILD).expect("an image.build parses");
        let yaml = WorkflowParser::to_yaml(&workflow).expect("serialises");
        assert!(yaml.contains("kind: image.build"), "{yaml}");
        let again = WorkflowParser::parse_yaml(&yaml).expect("the round trip parses");
        let state = &again.spec.states[&StateName::new("APP_IMAGE").expect("state name")];
        assert!(
            matches!(
                state.kind,
                crate::domain::workflow::StateKind::ImageBuild { .. }
            ),
            "{:?}",
            state.kind
        );
    }

    #[test]
    fn an_image_build_takes_a_full_revision_as_a_literal() {
        for revision in ["8139", "0123456789abcdef0123456789abcdef01234567"] {
            let yaml = AN_IMAGE_BUILD.replace(
                "'{{input.carbon_pipeline.revision_id}}' }",
                &format!("'{revision}' }}"),
            );
            WorkflowParser::parse_yaml(&yaml)
                .unwrap_or_else(|e| panic!("revision {revision} is refused: {e}"));
        }
    }

    #[test]
    fn an_image_build_from_a_moving_reference_is_refused() {
        for moving in ["main", "v1.2.0", "nuclear-notes/w-renew/lane", "0123abc"] {
            let yaml = AN_IMAGE_BUILD.replace(
                "'{{input.carbon_pipeline.revision_id}}' }",
                &format!("'{moving}' }}"),
            );
            let refusal = image_build_refusal(&yaml);
            assert!(
                refusal.contains(&format!(
                    "source.revision '{moving}' is not a full revision: name a tree revision or a full commit id, never a branch, tag or lane"
                )),
                "{refusal}"
            );
        }
    }

    #[test]
    fn an_image_build_context_or_file_outside_the_source_is_refused() {
        let absolute = AN_IMAGE_BUILD.replace("      context: .\n", "      context: /etc\n");
        assert!(
            image_build_refusal(&absolute)
                .contains("context '/etc' must be a path inside the source"),
            "{}",
            image_build_refusal(&absolute)
        );
        let climbing =
            AN_IMAGE_BUILD.replace("file: apps/web/Dockerfile", "file: apps/../../Dockerfile");
        assert!(
            image_build_refusal(&climbing)
                .contains("file 'apps/../../Dockerfile' must be a path inside the source"),
            "{}",
            image_build_refusal(&climbing)
        );
    }

    #[test]
    fn an_image_build_arg_naming_a_vault_path_is_refused() {
        let yaml = AN_IMAGE_BUILD.replace(
            "build_args: { IMAGE_SHA: '{{input.carbon_pipeline.revision_id}}' }",
            "build_args: { NPM_TOKEN: '((secret.ci/npm#token))' }",
        );
        assert!(
            image_build_refusal(&yaml).contains(
                "build arg NPM_TOKEN names a vault path; a secret never reaches a build arg"
            ),
            "{}",
            image_build_refusal(&yaml)
        );
    }

    #[test]
    fn an_image_build_with_a_field_of_no_kind_is_refused() {
        let yaml = AN_IMAGE_BUILD.replace(
            "      destination: nuclear-notes/app\n",
            "      destination: nuclear-notes/app\n      cache: { from: registry }\n",
        );
        assert!(
            WorkflowParser::parse_yaml(&yaml).is_err(),
            "an unknown field was accepted"
        );
    }

    // A run's timeout (AEGIS ADR-015, Update of 2026-12-23; zaru ITEM-828).

    /// A workflow whose `spec` carries `line`.
    fn a_workflow_with(line: &str) -> String {
        r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: run-timeout
  version: "1.0.0"
spec:
  initial_state: END
  RUN_TIMEOUT
  states:
    END:
      kind: Action
      action: update_blackboard
      args:
        note: done
      transitions: []
"#
        .replace("RUN_TIMEOUT", line)
    }

    /// The run's timeout as the worker reads it; null when none is sent.
    fn run_timeout_sent(workflow: &Workflow) -> serde_json::Value {
        let definition =
            crate::application::temporal_mapper::TemporalWorkflowMapper::to_temporal_definition(
                workflow,
                &crate::domain::tenant::TenantId::consumer(),
            )
            .expect("the workflow maps");
        serde_json::to_value(&definition).expect("the definition serializes")["timeout"].clone()
    }

    #[test]
    fn a_run_timeout_reaches_the_worker_in_seconds() {
        let workflow = WorkflowParser::parse_yaml(&a_workflow_with("timeout: 1h 30m")).unwrap();
        assert_eq!(run_timeout_sent(&workflow), "5400s");
    }

    #[test]
    fn a_run_timeout_has_no_ceiling() {
        let workflow = WorkflowParser::parse_yaml(&a_workflow_with("timeout: 80h")).unwrap();
        assert_eq!(run_timeout_sent(&workflow), "288000s");
    }

    #[test]
    fn a_workflow_with_no_run_timeout_sends_none() {
        let workflow = WorkflowParser::parse_yaml(&a_workflow_with("context: {}")).unwrap();
        assert!(run_timeout_sent(&workflow).is_null());
    }

    #[test]
    fn a_run_timeout_survives_the_manifest_written_back() {
        let workflow = WorkflowParser::parse_yaml(&a_workflow_with("timeout: 26h")).unwrap();
        let yaml = WorkflowParser::to_yaml(&workflow).unwrap();
        let again = WorkflowParser::parse_yaml(&yaml).unwrap();
        assert_eq!(run_timeout_sent(&again), "93600s", "{yaml}");
    }

    #[test]
    fn a_run_timeout_survives_the_stored_spec_and_an_older_one_loads() {
        let mut workflow = WorkflowParser::parse_yaml(&a_workflow_with("timeout: 26h")).unwrap();
        let mut stored = serde_json::to_value(&workflow.spec).unwrap();
        workflow.spec = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(run_timeout_sent(&workflow), "93600s");

        // A spec stored before the field existed has no such key.
        stored.as_object_mut().unwrap().remove("timeout");
        workflow.spec = serde_json::from_value(stored).unwrap();
        assert!(run_timeout_sent(&workflow).is_null());
    }

    #[test]
    fn a_run_timeout_under_a_second_is_refused() {
        for short in ["0s", "500ms"] {
            let yaml = a_workflow_with(&format!("timeout: {short}"));
            let refusal = WorkflowParser::parse_yaml(&yaml)
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default();
            assert!(
                refusal.contains("spec.timeout must be at least 1s"),
                "{short}: {refusal:?}"
            );
        }
    }
}

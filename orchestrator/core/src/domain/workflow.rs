// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Workflow Domain Model
//!
//! This module defines the core domain entities and value objects for the Workflow Engine.
//! Workflows are declarative finite state machines (FSM) that orchestrate agent executions.
//!
//! # Architectural Context
//!
//! - **Bounded Context:** Execution Context
//! - **Aggregate Root:** Workflow
//! - **Related ADRs:** ADR-015 (Workflow Engine Architecture)
//! - **Specification:** WORKFLOW_MANIFEST_SPEC_V1.md
//!
//! # Design Principles
//!
//! 1. **Immutability:** Workflow definitions are immutable once loaded
//! 2. **Domain-Driven:** Uses ubiquitous language (State, Transition, Blackboard)
//! 3. **Type Safety:** Strongly typed transitions and conditions
//! 4. **Self-Validating:** Constructors enforce invariants
//!
//! # Architecture
//!
//! - **Layer:** Domain Layer
//! - **Purpose:** Implements internal responsibilities for workflow
//!
//! # Code Quality Principles
//!
//! - Keep workflow definitions immutable after validation.
//! - Enforce FSM invariants in constructors and transitions, not in callers.
//! - Avoid transport, persistence, or runtime-specific concerns in the domain model.

pub use crate::domain::shared_kernel::WorkflowId;

use crate::domain::agent::ImagePullPolicy;
use crate::domain::execution::{ExecutionId, ExecutionStatus};
use crate::domain::runtime_registry::{
    ModelReference, RegistryError, StandardRuntimeRegistry, MODEL_IMAGE_PREFIX,
};
use crate::domain::tenant::TenantId;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

/// The refusal of a model step given a network (ADR-143 M5): its weights are in
/// its image, so it fetches nothing at run time.
pub const MODEL_STEP_NETWORK_REFUSAL: &str =
    "a model step runs with no network; remove its network block";

/// Unique name for a state within a workflow (e.g., "GENERATE", "VALIDATE")
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StateName(String);

impl StateName {
    /// Create a new StateName with validation
    ///
    /// # Validation Rules
    /// - Must not be empty
    /// - Recommended: UPPERCASE_WITH_UNDERSCORES
    pub fn new(name: impl Into<String>) -> Result<Self, WorkflowError> {
        let name = name.into();
        if name.is_empty() {
            return Err(WorkflowError::InvalidStateName(
                "State name cannot be empty".to_string(),
            ));
        }
        Ok(Self(name))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for StateName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The blackboard keys a run's interpreter sets itself (AEGIS ADR-015 D3,
/// ADR-019): the caller's `input` and `intent`, `tenant_id`, `attachments`,
/// the `workflow`'s own description, `repository` when the run has one,
/// `human` once a Human state answers, and `blackboard`, the name templates
/// read the store by. The interpreter stores each state's output under the
/// state's name, so a state named one of these would replace the caller's
/// immutable input or intent for every later state; registration refuses it
/// ([`WorkflowError::ReservedStateName`]). Names are matched exactly, as
/// blackboard keys are.
pub const RESERVED_STATE_NAMES: [&str; 8] = [
    "input",
    "intent",
    "tenant_id",
    "attachments",
    "workflow",
    "blackboard",
    "human",
    "repository",
];

/// Visibility scope for a workflow definition (ADR-076 / ADR-097).
///
/// Scope determines which principals can discover and execute a workflow.
/// Scope is mutable via explicit promote/demote operations (not via save).
///
/// Two-level hierarchy (broadest to narrowest): Global > Tenant
///
/// Invariants:
/// - `Global` workflows MUST have `tenant_id == TenantId::system()`.
/// - `Tenant` workflows belong to a single tenant.
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WorkflowScope {
    /// Platform-wide: visible to all tenants, managed by operators.
    /// Stored with `tenant_id = "aegis-system"`.
    Global,

    /// Tenant-wide: visible to all users within the owning tenant.
    #[default]
    Tenant,
}

impl WorkflowScope {
    pub fn as_db_str(&self) -> &'static str {
        match self {
            WorkflowScope::Global => "global",
            WorkflowScope::Tenant => "tenant",
        }
    }
}

impl std::fmt::Display for WorkflowScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_db_str())
    }
}

impl std::str::FromStr for WorkflowScope {
    type Err = WorkflowError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "global" => Ok(WorkflowScope::Global),
            "tenant" => Ok(WorkflowScope::Tenant),
            _ => Err(WorkflowError::InvalidScope(s.to_string())),
        }
    }
}

/// Whether a workflow row is live (AEGIS ADR-148).
///
/// The live lists and finds read `Active` rows. An `Archived` row stays
/// readable by its id with its versions and executions, and a new run naming
/// it is refused with the active version of its name (A10). A global
/// (built-in) name keeps one `Active` row, the version deployed last (A9).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkflowStatus {
    #[default]
    Active,
    Archived,
}

impl WorkflowStatus {
    /// The `workflows.status` text.
    pub fn as_db_str(&self) -> &'static str {
        match self {
            WorkflowStatus::Active => "active",
            WorkflowStatus::Archived => "archived",
        }
    }

    /// The status a `workflows.status` text names, or `None`.
    pub fn from_db_str(value: &str) -> Option<Self> {
        match value {
            "active" => Some(WorkflowStatus::Active),
            "archived" => Some(WorkflowStatus::Archived),
            _ => None,
        }
    }
}

impl std::fmt::Display for WorkflowStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_db_str())
    }
}

// ============================================================================
// Aggregate Root: Workflow
// ============================================================================

/// The registration rules of `needs` (AEGIS ADR-015, Update of 2026-12-19,
/// item 2): a state other than the initial one names states of this
/// workflow other than itself, each once; no transition enters a state that
/// names `needs`; and the needs form no cycle. States are checked in name
/// order, so the same manifest is always refused with the same sentence.
fn validate_needs(spec: &WorkflowSpec) -> Result<(), WorkflowError> {
    let mut names: Vec<&StateName> = spec.states.keys().collect();
    names.sort_by(|a, b| a.as_str().cmp(b.as_str()));

    for name in &names {
        let state = &spec.states[*name];
        if state.needs.is_empty() {
            continue;
        }
        if *name == &spec.initial_state {
            return Err(WorkflowError::NeedsOnInitialState((*name).clone()));
        }
        let mut seen = std::collections::HashSet::new();
        for needed in &state.needs {
            if needed == *name {
                return Err(WorkflowError::NeedsItself((*name).clone()));
            }
            if !spec.states.contains_key(needed) {
                return Err(WorkflowError::NeedsUnknownState {
                    state: (*name).clone(),
                    needed: needed.clone(),
                });
            }
            if !seen.insert(needed) {
                return Err(WorkflowError::NeedsRepeated {
                    state: (*name).clone(),
                    needed: needed.clone(),
                });
            }
        }
    }

    for name in &names {
        for transition in &spec.states[*name].transitions {
            if spec
                .states
                .get(&transition.target)
                .is_some_and(|target| !target.needs.is_empty())
            {
                return Err(WorkflowError::TransitionIntoNeedsState {
                    from_state: (*name).clone(),
                    target: transition.target.clone(),
                });
            }
        }
    }

    // A cycle: a depth-first walk along `needs`, quoting the path back to
    // the state it returns to.
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        Unvisited,
        OnPath,
        Done,
    }
    fn walk<'a>(
        spec: &'a WorkflowSpec,
        name: &'a StateName,
        marks: &mut std::collections::HashMap<&'a StateName, Mark>,
        path: &mut Vec<&'a StateName>,
    ) -> Option<String> {
        marks.insert(name, Mark::OnPath);
        path.push(name);
        let mut needed: Vec<&StateName> = spec.states[name].needs.iter().collect();
        needed.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        for next in needed {
            match marks.get(next).copied().unwrap_or(Mark::Unvisited) {
                Mark::OnPath => {
                    let from = path.iter().position(|n| *n == next).unwrap_or(0);
                    let mut cycle: Vec<&str> = path[from..].iter().map(|n| n.as_str()).collect();
                    cycle.push(next.as_str());
                    return Some(cycle.join(" → "));
                }
                Mark::Unvisited => {
                    if let Some(cycle) = walk(spec, next, marks, path) {
                        return Some(cycle);
                    }
                }
                Mark::Done => {}
            }
        }
        path.pop();
        marks.insert(name, Mark::Done);
        None
    }
    let mut marks = std::collections::HashMap::new();
    for name in &names {
        if marks.get(*name).copied().unwrap_or(Mark::Unvisited) == Mark::Unvisited {
            let mut path = Vec::new();
            if let Some(cycle) = walk(spec, name, &mut marks, &mut path) {
                return Err(WorkflowError::NeedsCycle(cycle));
            }
        }
    }
    Ok(())
}

/// Workflow Aggregate Root
///
/// Represents a complete workflow definition with metadata and state machine specification.
/// Workflows are immutable once created.
///
/// # Invariants
/// - Must have at least one state
/// - initial_state must reference an existing state
/// - All transition targets must reference existing states
/// - State names must be unique
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Workflow {
    pub id: WorkflowId,
    #[serde(default)]
    pub tenant_id: TenantId,
    #[serde(default)]
    pub scope: WorkflowScope,
    /// Active or archived (AEGIS ADR-148). A row stored before it reads
    /// active; a stored row's status is its `workflows.status` column.
    #[serde(default)]
    pub status: WorkflowStatus,
    pub metadata: WorkflowMetadata,
    pub spec: WorkflowSpec,
    pub created_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
}

impl Workflow {
    /// How the call of the run's state `state` is approved (AEGIS ADR-164,
    /// Update of 2026-12-16, item 3): that state's declared `approval`, when
    /// it is an Action of `action` whose arguments are exactly `arg_keys`;
    /// `ask` for anything else. A state's name is a claim the caller makes,
    /// so a state that does not match the call never decides `unattended`.
    pub fn approval_of_step(&self, state: &str, action: &str, arg_keys: &[&str]) -> StepApproval {
        if self.step_matches(state, action, Some(arg_keys)) {
            self.approval_of_matched_step(state)
        } else {
            StepApproval::Ask
        }
    }

    /// Whether `state` is an Action state of this version whose action is
    /// `action` and, when `arg_keys` is given, whose arguments are exactly
    /// those names. A repository action's call carries no arguments, so
    /// only its action is compared.
    pub fn step_matches(&self, state: &str, action: &str, arg_keys: Option<&[&str]>) -> bool {
        let Some(found) = StateName::new(state)
            .ok()
            .and_then(|name| self.spec.states.get(&name))
        else {
            return false;
        };
        let StateKind::Action {
            action: declared,
            args,
            ..
        } = &found.kind
        else {
            return false;
        };
        if declared.as_str() != action {
            return false;
        }
        let Some(arg_keys) = arg_keys else {
            return true;
        };
        let mut sent: Vec<&str> = arg_keys.to_vec();
        sent.sort_unstable();
        sent.dedup();
        let mut keys: Vec<&str> = args.keys().map(String::as_str).collect();
        keys.sort_unstable();
        sent == keys
    }

    /// The declared approval of the Action state `state`, `ask` when it
    /// declares none; for a state [`Self::step_matches`] has matched.
    pub fn approval_of_matched_step(&self, state: &str) -> StepApproval {
        StateName::new(state)
            .ok()
            .and_then(|name| self.spec.states.get(&name))
            .and_then(|found| match &found.kind {
                StateKind::Action { approval, .. } => *approval,
                _ => None,
            })
            .unwrap_or_default()
    }

    /// How the run's call of `tool` from an Agent state's agent is approved:
    /// the first `spec.approvals` rule naming it, else `ask`.
    pub fn approval_of_tool(&self, tool: &str) -> StepApproval {
        self.spec
            .approvals
            .iter()
            .find(|rule| rule.matches(tool))
            .map(|rule| rule.approval)
            .unwrap_or_default()
    }

    /// What this version runs unattended, as a person reads it before
    /// consenting: each Action state declaring it, as `<state>: <action>`,
    /// in name order, then each `spec.approvals` rule, as `agents' calls of
    /// <pattern>`.
    pub fn unattended_declarations(&self) -> Vec<String> {
        let mut states: Vec<String> = self
            .spec
            .states
            .iter()
            .filter_map(|(name, state)| match &state.kind {
                StateKind::Action {
                    action,
                    approval: Some(StepApproval::Unattended),
                    ..
                } => Some(format!("{}: {}", name.as_str(), action.as_str())),
                _ => None,
            })
            .collect();
        states.sort();
        states.extend(
            self.spec
                .approvals
                .iter()
                .filter(|rule| rule.approval == StepApproval::Unattended)
                .map(|rule| format!("agents' calls of {}", rule.tool_pattern)),
        );
        states
    }

    /// Whether any step or rule of this version declares `unattended`.
    pub fn declares_unattended(&self) -> bool {
        self.spec
            .approvals
            .iter()
            .any(|rule| rule.approval == StepApproval::Unattended)
            || self.spec.states.values().any(|state| {
                matches!(
                    state.kind,
                    StateKind::Action {
                        approval: Some(StepApproval::Unattended),
                        ..
                    }
                )
            })
    }

    /// The warned tools (those whose standing allow changes infrastructure)
    /// that a run of this version calls unattended: by an unattended Action,
    /// or an agent's call an unattended rule decides. In the warned tools'
    /// order, then a daemon release each run fills in. An apply that asks
    /// whatever it declares is none of them.
    pub fn unattended_warned_tools(&self) -> Vec<&'static str> {
        crate::domain::tool_approval::INFRASTRUCTURE_WARNED_TOOLS
            .into_iter()
            .filter(|tool| {
                self.approval_of_tool(tool) == StepApproval::Unattended
                    || self
                        .spec
                        .states
                        .iter()
                        .any(|(name, state)| match &state.kind {
                            StateKind::Action {
                                action,
                                args,
                                approval: Some(StepApproval::Unattended),
                            } if !self.run_chooses_app_apply(name.as_str()) => {
                                action.gate_tool() == Some(*tool)
                                    || (*action == ActionName::ToolCall
                                        && args.get("tool").is_none_or(|named| {
                                            named == tool || named.contains("{{")
                                        }))
                            }
                            _ => false,
                        })
            })
            .chain(
                Some(DAEMON_RELEASE_TOOL)
                    .filter(|tool| !self.unattended_root_steps_filled_in(tool).is_empty()),
            )
            .collect()
    }

    /// Whether the Action `state` acts as root with something each run fills
    /// in: its command, its servers or its files. False for a step the
    /// manifest fixes and for one that is not root.
    pub fn run_fills_in_root_step(&self, state: &str) -> bool {
        StateName::new(state)
            .ok()
            .and_then(|name| self.spec.states.get(&name))
            .is_some_and(|found| match &found.kind {
                StateKind::Action { action, args, .. } => ROOT_TOOLS
                    .iter()
                    .any(|tool| !root_parts_filled_in(action, args, tool).is_empty()),
                _ => false,
            })
    }

    /// Whether the Action `state` applies a provider state with an App's
    /// connection, and each run names that connection or the state: registering
    /// the version consented to neither.
    pub fn run_chooses_app_apply(&self, state: &str) -> bool {
        StateName::new(state)
            .ok()
            .and_then(|name| self.spec.states.get(&name))
            .is_some_and(|found| match &found.kind {
                StateKind::Action { action, args, .. } => {
                    *action == ActionName::ProviderStateApply
                        && args.contains_key("connection")
                        && ["connection", "name"]
                            .iter()
                            .filter_map(|argument| args.get(*argument))
                            .any(|named| is_filled_in_by_the_run(named))
                }
                _ => false,
            })
    }

    /// The Action states that declare `tool` unattended and ask all the same
    /// ([`Self::run_chooses_app_apply`]), by name.
    fn unattended_applies_that_ask(&self, tool: &str) -> Vec<&str> {
        if ActionName::ProviderStateApply.gate_tool() != Some(tool) {
            return Vec::new();
        }
        let mut names: Vec<&str> = self
            .spec
            .states
            .iter()
            .filter(|(name, state)| {
                matches!(
                    &state.kind,
                    StateKind::Action {
                        approval: Some(StepApproval::Unattended),
                        ..
                    }
                ) && self.run_chooses_app_apply(name.as_str())
            })
            .map(|(name, _)| name.as_str())
            .collect();
        names.sort_unstable();
        names
    }

    /// The unattended Action states that call `tool` as root with something
    /// each run fills in, by name, each with what the run fills in and the
    /// servers it names itself.
    fn unattended_root_steps_filled_in(&self, tool: &str) -> Vec<FilledInRootStep> {
        let mut steps: Vec<FilledInRootStep> = self
            .spec
            .states
            .iter()
            .filter_map(|(name, state)| match &state.kind {
                StateKind::Action {
                    action,
                    args,
                    approval: Some(StepApproval::Unattended),
                } => {
                    let parts = root_parts_filled_in(action, args, tool);
                    (!parts.is_empty()).then(|| FilledInRootStep {
                        state: name.as_str().to_string(),
                        parts,
                        target: args.get("target").cloned(),
                    })
                }
                _ => None,
            })
            .collect();
        steps.sort_by(|a, b| a.state.cmp(&b.state));
        steps
    }

    /// The env this version declares for the container step `step` of `state`,
    /// its templates not filled in. A ContainerRun state has one step,
    /// whatever it is called.
    pub fn container_step_env(
        &self,
        state: &StateName,
        step: &str,
    ) -> Option<&HashMap<String, String>> {
        match &self.spec.states.get(state)?.kind {
            StateKind::ContainerRun { env, .. } => Some(env),
            StateKind::ParallelContainerRun { steps, .. } => steps
                .iter()
                .find(|declared| declared.name == step)
                .map(|declared| &declared.env),
            _ => None,
        }
    }

    /// The env this version declares for the service `service` of `state`, its
    /// templates not filled in.
    pub fn service_env(
        &self,
        state: &StateName,
        service: &str,
    ) -> Option<&HashMap<String, String>> {
        let services = &self.spec.states.get(state)?.services;
        let declared = services.iter().find(|declared| declared.name == service)?;
        Some(&declared.env)
    }

    /// Why a container step or a service of this version may not name a secret
    /// as `text`, the manifest's text of one of its variables, does; `None`
    /// where it may.
    pub fn reference_refusal(&self, text: &str) -> Option<&'static str> {
        reference_refusal(text, has_an_agent(&self.spec))
    }

    /// Whether `env`, the `env_additions` of a step on an edge with its
    /// templates filled in, holds only the secrets this version names in the
    /// same variables of the Action `state`. With no state given, one
    /// `edge_fleet_invoke` of this version names them all.
    pub fn declares_edge_env(
        &self,
        state: Option<&str>,
        env: &serde_json::Map<String, serde_json::Value>,
    ) -> bool {
        self.spec
            .states
            .iter()
            .filter(|(name, _)| state.is_none_or(|state| state == name.as_str()))
            .any(|(_, found)| match &found.kind {
                StateKind::Action {
                    action: ActionName::EdgeFleetInvoke,
                    args,
                    ..
                } => args.get("args").is_some_and(|declared| {
                    edge_reference_refusal(declared, has_an_agent(&self.spec)).is_none()
                        && edge_env_names_only_declared(declared, env)
                }),
                _ => false,
            })
    }

    /// The secrets of the steps and services that may reach any public host,
    /// one `<step>/<VARIABLE>` for each reference the variable's value holds:
    /// what a registration that acknowledged their warnings acknowledged.
    pub fn open_secret_variables(&self) -> Vec<String> {
        open_secrets(&self.spec)
            .into_iter()
            .flat_map(|(step, variables)| {
                variables.into_iter().flat_map(move |(variable, value)| {
                    vec![
                        format!("{step}/{variable}");
                        crate::domain::workspace_secrets::openings(&value)
                    ]
                })
            })
            .collect()
    }

    /// Every warning registering this version needs acknowledged: one per
    /// warned tool it runs unattended, then one per step it gives a secret
    /// and lets reach any public host.
    pub fn registration_warnings(&self) -> Vec<RegistrationWarning> {
        let name = &self.metadata.name;
        let version = self.metadata.version.clone().unwrap_or_default();
        let tools = self.unattended_warned_tools().into_iter().map(|tool| {
            let filled_in = self.unattended_root_steps_filled_in(tool);
            let agents = agents_calls_wait(self, tool);
            let asking = self.unattended_applies_that_ask(tool);
            let every_run = filled_in.is_empty() && agents.is_none() && asking.is_empty();
            let mut sentence = unattended_warning(name, &version, tool, every_run);
            for step in &filled_in {
                sentence.push(' ');
                sentence.push_str(&who_chooses(tool, step));
            }
            if !filled_in.is_empty() {
                sentence.push(' ');
                sentence.push_str(FILLED_IN_STEPS_WAIT);
            }
            if let Some(agents) = agents {
                sentence.push(' ');
                sentence.push_str(agents);
            }
            for step in asking {
                sentence.push_str(&format!(
                    " Step {step} asks all the same: each run fills in the provider state or the App's connection it applies."
                ));
            }
            RegistrationWarning {
                sentence,
                tool: tool.to_string(),
            }
        });
        let steps = open_secrets(&self.spec)
            .into_iter()
            .map(|(step, variables)| RegistrationWarning {
                sentence: open_secret_warning(name, &version, &step, &variables),
                tool: format!("network:{step}"),
            });
        tools.chain(steps).collect()
    }

    /// Create a new Workflow with validation
    pub fn new(metadata: WorkflowMetadata, spec: WorkflowSpec) -> Result<Self, WorkflowError> {
        // Validate: At least one state
        if spec.states.is_empty() {
            return Err(WorkflowError::NoStates);
        }

        // Validate: initial_state exists
        if !spec.states.contains_key(&spec.initial_state) {
            return Err(WorkflowError::InitialStateNotFound(
                spec.initial_state.clone(),
            ));
        }

        // Validate: no state is named after a key the interpreter sets on the
        // blackboard (AEGIS ADR-015 D3). States are checked in name order, so
        // the same manifest is always refused with the same sentence.
        let mut state_names: Vec<&StateName> = spec.states.keys().collect();
        state_names.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        if let Some(reserved) = state_names
            .into_iter()
            .find(|name| RESERVED_STATE_NAMES.contains(&name.as_str()))
        {
            return Err(WorkflowError::ReservedStateName(reserved.clone()));
        }

        // Validate: All transition targets exist
        for (state_name, state) in &spec.states {
            for transition in &state.transitions {
                if !spec.states.contains_key(&transition.target) {
                    return Err(WorkflowError::TransitionTargetNotFound {
                        from_state: state_name.clone(),
                        target: transition.target.clone(),
                    });
                }
            }
        }

        // Validate: `needs` (AEGIS ADR-015, Update of 2026-12-19)
        validate_needs(&spec)?;

        // Validate: concurrency groups (AEGIS ADR-050, Update of 2026-12-19, E4)
        validate_concurrency(&spec)?;

        // Validate: a container state's services (AEGIS ADR-169, Update of
        // 2026-12-19, where a service is declared)
        validate_services(&spec)?;

        // Validate: what each declared network opens (AEGIS ADR-169, Update
        // of 2026-12-24, items 1 and 4)
        validate_networks(&spec)?;
        validate_open_secrets(&spec)?;

        // Validate: the templates inside a step's references
        // (aegis-architecture ITEM-584)
        validate_reference_templates(&spec)?;

        // Validate: a step's cache and artifacts (AEGIS ADR-050, Update of
        // 2026-12-21, E7 and E8)
        validate_step_files(&spec)?;

        // Validate: a state's environment is a name (Carbon Forge ADR-0217
        // D3.9)
        validate_environments(&spec)?;

        // Validate: registry credentials name a secret by a path of names
        validate_registry_credentials(&spec)?;

        // Validate: the runner the container steps are for (ADR-117, Update
        // of 2026-12-30)
        crate::domain::runner_choice::runs_on(&spec)
            .map_err(|(state, detail)| WorkflowError::InvalidContainerState { state, detail })?;

        // Validate: only a terminal state may end the run failed
        for (state_name, state) in &spec.states {
            if state.outcome == StateOutcome::Failed && !state.transitions.is_empty() {
                return Err(WorkflowError::FailedOutcomeOnNonTerminalState(
                    state_name.clone(),
                ));
            }
        }

        // Validate: Container state invariants (ADR-050)
        for (state_name, state) in &spec.states {
            match &state.kind {
                StateKind::ContainerRun {
                    name,
                    image,
                    command,
                    volumes,
                    network,
                    ..
                } => {
                    // A model step (ADR-143 M3, M5): its image is a
                    // `model:<class>/<name>` reference the registry resolves at
                    // registration, it runs with no network, and its command may
                    // come from the registry's entry.
                    let is_model_step = match ModelReference::from_image(image) {
                        None => false,
                        Some(Ok(_)) => true,
                        Some(Err(refusal)) => {
                            return Err(WorkflowError::InvalidContainerState {
                                state: state_name.clone(),
                                detail: refusal.to_string(),
                            });
                        }
                    };
                    if is_model_step && network.is_some() {
                        return Err(WorkflowError::InvalidContainerState {
                            state: state_name.clone(),
                            detail: MODEL_STEP_NETWORK_REFUSAL.to_string(),
                        });
                    }
                    crate::domain::network_policy::NetworkPolicy::for_state(
                        spec.network.as_ref(),
                        state_name.as_str(),
                        network.as_deref(),
                    )
                    .map_err(|detail| {
                        WorkflowError::InvalidContainerState {
                            state: state_name.clone(),
                            detail,
                        }
                    })?;
                    if name.trim().is_empty() {
                        return Err(WorkflowError::InvalidContainerState {
                            state: state_name.clone(),
                            detail: "ContainerRun.name cannot be empty".to_string(),
                        });
                    }
                    if image.trim().is_empty() {
                        return Err(WorkflowError::InvalidContainerState {
                            state: state_name.clone(),
                            detail: "ContainerRun.image cannot be empty".to_string(),
                        });
                    }
                    if command.is_empty() && !is_model_step {
                        return Err(WorkflowError::InvalidContainerState {
                            state: state_name.clone(),
                            detail: "ContainerRun.command must contain at least one token"
                                .to_string(),
                        });
                    }

                    for mount in volumes {
                        if mount.name.trim().is_empty() {
                            return Err(WorkflowError::InvalidContainerState {
                                state: state_name.clone(),
                                detail: "ContainerRun volume name cannot be empty".to_string(),
                            });
                        }
                        if mount.mount_path.trim().is_empty() || !mount.mount_path.starts_with('/')
                        {
                            return Err(WorkflowError::InvalidContainerState {
                                state: state_name.clone(),
                                detail: format!(
                                    "ContainerRun mount_path '{}' must be an absolute path",
                                    mount.mount_path
                                ),
                            });
                        }
                    }
                }
                StateKind::ParallelContainerRun {
                    steps,
                    max_parallel,
                    ..
                } => {
                    if *max_parallel == Some(0) {
                        return Err(WorkflowError::InvalidContainerState {
                            state: state_name.clone(),
                            detail: "max_parallel must be at least 1".to_string(),
                        });
                    }
                    for step in steps {
                        crate::domain::network_policy::NetworkPolicy::for_state(
                            spec.network.as_ref(),
                            &format!("{}.{}", state_name.as_str(), step.name),
                            step.network.as_ref(),
                        )
                        .map_err(|detail| {
                            WorkflowError::InvalidContainerState {
                                state: state_name.clone(),
                                detail,
                            }
                        })?;
                    }
                    if steps.is_empty() {
                        return Err(WorkflowError::InvalidContainerState {
                            state: state_name.clone(),
                            detail: "ParallelContainerRun.steps must contain at least one step"
                                .to_string(),
                        });
                    }

                    let mut step_names = std::collections::HashSet::new();
                    for step in steps {
                        if step.name.trim().is_empty() {
                            return Err(WorkflowError::InvalidContainerState {
                                state: state_name.clone(),
                                detail: "ParallelContainerRun step name cannot be empty"
                                    .to_string(),
                            });
                        }
                        if !step_names.insert(step.name.clone()) {
                            return Err(WorkflowError::InvalidContainerState {
                                state: state_name.clone(),
                                detail: format!(
                                    "ParallelContainerRun step name '{}' must be unique",
                                    step.name
                                ),
                            });
                        }
                        if step.image.trim().is_empty() {
                            return Err(WorkflowError::InvalidContainerState {
                                state: state_name.clone(),
                                detail: format!(
                                    "ParallelContainerRun step '{}' has empty image",
                                    step.name
                                ),
                            });
                        }
                        if step.image.starts_with(MODEL_IMAGE_PREFIX) {
                            return Err(WorkflowError::InvalidContainerState {
                                state: state_name.clone(),
                                detail: format!(
                                    "step '{}' names a model image; a model runs in a ContainerRun state",
                                    step.name
                                ),
                            });
                        }
                        if step.command.is_empty() {
                            return Err(WorkflowError::InvalidContainerState {
                                state: state_name.clone(),
                                detail: format!(
                                    "ParallelContainerRun step '{}' command must contain at least one token",
                                    step.name
                                ),
                            });
                        }
                        for mount in &step.volumes {
                            if mount.name.trim().is_empty() {
                                return Err(WorkflowError::InvalidContainerState {
                                    state: state_name.clone(),
                                    detail: format!(
                                        "ParallelContainerRun step '{}' has empty volume name",
                                        step.name
                                    ),
                                });
                            }
                            if mount.mount_path.trim().is_empty()
                                || !mount.mount_path.starts_with('/')
                            {
                                return Err(WorkflowError::InvalidContainerState {
                                    state: state_name.clone(),
                                    detail: format!(
                                        "ParallelContainerRun step '{}' has non-absolute mount_path '{}'",
                                        step.name, mount.mount_path
                                    ),
                                });
                            }
                        }
                    }
                }
                StateKind::ImageBuild {
                    name,
                    source,
                    context,
                    file,
                    build_args,
                    destination,
                    network,
                    ..
                } => {
                    if let Some(detail) =
                        image_build_refusal(name, source, context, file, build_args, destination)
                    {
                        return Err(WorkflowError::InvalidImageBuildState {
                            state: state_name.clone(),
                            detail,
                        });
                    }
                    crate::domain::network_policy::NetworkPolicy::for_state(
                        spec.network.as_ref(),
                        state_name.as_str(),
                        network.as_deref(),
                    )
                    .map_err(|detail| {
                        WorkflowError::InvalidImageBuildState {
                            state: state_name.clone(),
                            detail,
                        }
                    })?;
                }
                StateKind::Subworkflow {
                    workflow_id,
                    mode,
                    result_key,
                    ..
                } => {
                    if workflow_id.trim().is_empty() {
                        return Err(WorkflowError::InvalidSubworkflowState {
                            state: state_name.clone(),
                            detail: "Subworkflow.workflow_id cannot be empty".to_string(),
                        });
                    }
                    match mode {
                        SubworkflowMode::Blocking => {
                            if result_key.is_none() {
                                return Err(WorkflowError::InvalidSubworkflowState {
                                    state: state_name.clone(),
                                    detail: "Subworkflow in blocking mode requires a result_key"
                                        .to_string(),
                                });
                            }
                        }
                        SubworkflowMode::FireAndForget => {
                            if result_key.is_some() {
                                return Err(WorkflowError::InvalidSubworkflowState {
                                    state: state_name.clone(),
                                    detail:
                                        "Subworkflow in fire_and_forget mode must not specify result_key"
                                            .to_string(),
                                });
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Validate: an action that works on the run's repository needs a
        // workflow that declares one (AEGIS ADR-142 A6).
        if spec.repositories.unwrap_or(0) == 0 {
            let mut names: Vec<&StateName> = spec.states.keys().collect();
            names.sort_by(|a, b| a.as_str().cmp(b.as_str()));
            for state_name in names {
                if let StateKind::Action { action, .. } = &spec.states[state_name].kind {
                    if action.needs() == ActionNeed::RunRepository {
                        return Err(WorkflowError::ActionWithoutRepository { action: *action });
                    }
                }
            }
        }

        // Validate: All ContainerVolumeMount names resolve to declared spec.storage.shared_volumes
        // (only enforced when spec.storage.shared_volumes is non-empty — opt-in per ADR-050)
        if !spec.storage.shared_volumes.is_empty() {
            let declared: std::collections::HashSet<&str> = spec
                .storage
                .shared_volumes
                .iter()
                .map(|v| v.name.as_str())
                .collect();

            for (state_name, state) in &spec.states {
                let mounts: Vec<&str> = match &state.kind {
                    StateKind::ContainerRun { volumes, .. } => {
                        volumes.iter().map(|m| m.name.as_str()).collect()
                    }
                    StateKind::ParallelContainerRun { steps, .. } => steps
                        .iter()
                        .flat_map(|s| s.volumes.iter().map(|m| m.name.as_str()))
                        .collect(),
                    _ => vec![],
                };

                for mount_name in mounts {
                    // The run's repository, its tree and its attachments
                    // are the run's, never declared volumes (AEGIS ADR-141
                    // F6, ADR-147 C4, ADR-143 S4).
                    if run_repository_volume(mount_name).is_some()
                        || mount_name == crate::domain::run_tree::RUN_TREE_VOLUME
                        || mount_name == RUN_ATTACHMENTS_VOLUME
                    {
                        continue;
                    }
                    if !declared.contains(mount_name) {
                        return Err(WorkflowError::UndeclaredVolume {
                            state: state_name.clone(),
                            volume_name: mount_name.to_string(),
                        });
                    }
                }
            }
        }

        Ok(Self {
            id: WorkflowId::new(),
            tenant_id: TenantId::default(),
            scope: WorkflowScope::default(),
            status: WorkflowStatus::Active,
            metadata,
            spec,
            created_at: Utc::now(),
            updated_at: None,
        })
    }

    /// Archive this version (AEGIS ADR-148): it stays readable, and a new
    /// run naming it is refused.
    pub fn archive(&mut self) {
        self.status = WorkflowStatus::Archived;
    }

    /// Make this version active again.
    pub fn activate(&mut self) {
        self.status = WorkflowStatus::Active;
    }

    /// Return all judge-agent references used anywhere in the workflow.
    ///
    /// This returns a single, deduplicated list of agent identifiers drawn from:
    /// - state-level semantic judges (`judges` on `StateKind::Agent`),
    /// - pre-execution validators (`pre_execution_validator` on `StateKind::Agent`),
    /// - judges for parallel outputs (`judges_for_parallel` on `StateKind::ParallelAgents`).
    ///
    /// The different judge roles are *not* distinguished in the result; callers only
    /// get the unique set of agent IDs, sorted to keep dependency checks deterministic.
    /// Resolve every model step's `model:<class>/<name>` image through the
    /// runtime registry (ADR-143 M3, M4, M6): the step gets the registry's
    /// pinned image, and the entry's command and resources where the state
    /// sets none. With no registry, a model step is refused as an unknown
    /// model.
    ///
    /// The step also gets an explicit deny-all `network` (ADR-143 M5): once
    /// its image is resolved nothing marks it as a model step, and a step
    /// with no `network` block inherits the workflow's `spec.network` when
    /// it runs (`NetworkPolicy::for_state`), so without this a workflow that
    /// admits egress would run its model step with egress beside the
    /// person's attachments (aa ITEM-17). Deny-all narrows any workflow
    /// policy, so it is always admitted.
    pub fn resolve_model_images(
        &mut self,
        registry: Option<&StandardRuntimeRegistry>,
    ) -> Result<(), WorkflowError> {
        for (state_name, state) in self.spec.states.iter_mut() {
            let StateKind::ContainerRun {
                image,
                command,
                resources,
                network,
                ..
            } = &mut state.kind
            else {
                continue;
            };
            let Some(reference) = ModelReference::from_image(image) else {
                continue;
            };
            let refuse = |refusal: RegistryError| WorkflowError::InvalidContainerState {
                state: state_name.clone(),
                detail: refusal.to_string(),
            };
            let reference = reference.map_err(refuse)?;
            let entry = match registry {
                Some(registry) => registry.resolve_model(image).map_err(refuse)?,
                None => {
                    return Err(refuse(RegistryError::UnknownModel {
                        model: reference.key(),
                        available: Vec::new(),
                    }))
                }
            };
            if command.is_empty() {
                match entry.command {
                    Some(model_command) if !model_command.is_empty() => *command = model_command,
                    _ => {
                        return Err(WorkflowError::InvalidContainerState {
                            state: state_name.clone(),
                            detail: format!(
                                "model '{}' names no command; set command on the step",
                                reference.key()
                            ),
                        })
                    }
                }
            }
            if resources.is_none() {
                *resources = entry.resources;
            }
            *image = entry.image;
            *network = Some(Box::new(
                crate::domain::network_policy::NetworkPolicy::deny_all(),
            ));
        }
        Ok(())
    }

    pub fn referenced_judge_agents(&self) -> Vec<String> {
        let mut judge_names = BTreeSet::new();

        for state in self.spec.states.values() {
            match &state.kind {
                StateKind::Agent {
                    judges,
                    pre_execution_validator,
                    ..
                } => {
                    for judge in judges {
                        judge_names.insert(judge.agent_id.clone());
                    }
                    if let Some(judge) = pre_execution_validator {
                        judge_names.insert(judge.clone());
                    }
                }
                StateKind::ParallelAgents {
                    judges_for_parallel,
                    ..
                } => {
                    for judge in judges_for_parallel {
                        judge_names.insert(judge.agent_id.clone());
                    }
                }
                _ => {}
            }
        }

        judge_names.into_iter().collect()
    }

    /// Get the initial state
    pub fn initial_state(&self) -> &WorkflowState {
        self.spec
            .states
            .get(&self.spec.initial_state)
            .expect("Invariant: initial_state must exist")
    }

    /// Get a state by name
    pub fn get_state(&self, name: &StateName) -> Option<&WorkflowState> {
        self.spec.states.get(name)
    }

    /// Check if a state is terminal (no outgoing transitions)
    pub fn is_terminal_state(&self, name: &StateName) -> bool {
        self.get_state(name)
            .map(|state| state.transitions.is_empty())
            .unwrap_or(false)
    }
}

// ============================================================================
// Entities: Workflow Components
// ============================================================================

/// Workflow metadata (Kubernetes-style)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowMetadata {
    /// Unique workflow name (DNS label format: lowercase, alphanumeric, hyphens)
    pub name: String,

    /// Optional semantic version
    pub version: Option<String>,

    /// Human-readable description
    pub description: Option<String>,

    /// Key-value labels for categorization
    #[serde(default)]
    pub labels: HashMap<String, String>,

    /// Arbitrary annotations (non-identifying metadata)
    #[serde(default)]
    pub annotations: HashMap<String, String>,

    /// Optional JSON Schema describing workflow execution inputs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<serde_json::Value>,

    /// Optional JSON Schema describing the workflow's structured output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<serde_json::Value>,

    /// Optional Handlebars template mapping blackboard values to output fields.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_template: Option<serde_json::Value>,
}

impl WorkflowMetadata {
    /// Validate workflow name (DNS label format)
    pub fn validate_name(name: &str) -> Result<(), WorkflowError> {
        if name.is_empty() || name.len() > 63 {
            return Err(WorkflowError::InvalidWorkflowName(
                "Name must be 1-63 characters".to_string(),
            ));
        }

        // Must be lowercase alphanumeric + hyphens
        if !name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            return Err(WorkflowError::InvalidWorkflowName(
                "Name must be lowercase alphanumeric + hyphens".to_string(),
            ));
        }

        // Must start and end with alphanumeric
        if !name
            .chars()
            .next()
            .map(|c| c.is_ascii_alphanumeric())
            .unwrap_or(false)
            || !name
                .chars()
                .last()
                .map(|c| c.is_ascii_alphanumeric())
                .unwrap_or(false)
        {
            return Err(WorkflowError::InvalidWorkflowName(
                "Name must start and end with alphanumeric".to_string(),
            ));
        }

        Ok(())
    }
}

/// Storage class for a workflow-level volume declaration
///
/// Workflows may declare named volumes in `spec.volumes`; these are referenced
/// by `ContainerVolumeMount.name` inside `ContainerRun` and `ParallelContainerRun` states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowStorageClass {
    /// Ephemeral volume — auto-cleaned after workflow execution ends
    #[default]
    Ephemeral,
    /// Persistent volume — survives workflow execution boundaries
    Persistent,
}

/// Declarative volume specification at the workflow level
///
/// Volumes declared here are matched by name in `ContainerVolumeMount` entries.
/// Volume provisioning itself is handled by the Storage Gateway Context;
/// this declaration is the intent layer consumed by the manifest parser and Temporal mapper.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowVolumeSpec {
    /// Logical name referenced by `ContainerVolumeMount.name`
    pub name: String,

    /// Storage class governing lifecycle (default: ephemeral)
    #[serde(default)]
    pub storage_class: WorkflowStorageClass,

    /// Optional hard quota in bytes enforced by the Storage Gateway
    #[serde(default)]
    pub size_limit_bytes: Option<u64>,
}

/// Workflow-level storage configuration (WORKFLOW_MANIFEST_SPEC_V1 §spec.storage).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default)]
pub struct WorkflowStorageSpec {
    /// Default shared workspace volume, auto-created at workflow start if defined.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkflowWorkspaceSpec>,

    /// Additional named shared volumes accessible by multiple states.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_volumes: Vec<WorkflowVolumeSpec>,
}

/// Specifies how a workflow execution manages its workspace volume.
/// Follows the spec.storage.workspace schema from WORKFLOW_MANIFEST_SPEC_V1.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowWorkspaceSpec {
    /// Storage class: "ephemeral" (auto-deleted after TTL) or "persistent" (manual deletion).
    #[serde(default)]
    pub storage_class: WorkflowStorageClass,

    /// Time-to-live in hours for ephemeral workspaces.
    #[serde(default = "default_workspace_ttl_hours")]
    pub ttl_hours: u32,

    /// Maximum size in megabytes.
    #[serde(default = "default_workspace_size_limit_mb")]
    pub size_limit_mb: u64,

    /// Pre-created volume UUID (persistent only). Rejected for Free tier at policy layer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_id: Option<String>,

    /// Blackboard key for the resolved volume ID.
    #[serde(default = "default_workspace_blackboard_key")]
    pub blackboard_key: String,
}

fn default_workspace_ttl_hours() -> u32 {
    1
}

fn default_workspace_size_limit_mb() -> u64 {
    256
}

fn default_workspace_blackboard_key() -> String {
    "workspace_volume_id".to_string()
}

/// Input schema for the aegis.execute.intent tool (ADR-087).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntentExecutionInput {
    pub intent: String,
    #[serde(default)]
    pub inputs: serde_json::Value,
    #[serde(default)]
    pub volume_id: Option<String>,
    #[serde(default)]
    pub language: ExecutionLanguage,
    #[serde(default)]
    pub timeout_seconds: Option<u32>,
}

/// Supported execution languages for the intent-to-execution pipeline (ADR-087).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ExecutionLanguage {
    #[default]
    Python,
    JavaScript,
    Bash,
}

/// Python 3.11 on Debian slim, from our mirror (never an upstream
/// registry: scripts/ci/base-images.sh), the runtime registry's python "3.11" and
/// bash "5".
const PYTHON_IMAGE: &str = "ghcr.io/100monkeys-ai/mirror/public.ecr.aws/docker/library/python:3.11-slim@sha256:7032841967d07aa3353905945dc186901c89b6b319c61425f4439f677a4a8a34";

/// Node.js 20 on Alpine, from our mirror, the runtime registry's
/// javascript "20".
const JAVASCRIPT_IMAGE: &str = "ghcr.io/100monkeys-ai/mirror/public.ecr.aws/docker/library/node:20-alpine@sha256:fb4cd12c85ee03686f6af5362a0b0d56d50c58a04632e6c0fb8363f609372293";

impl ExecutionLanguage {
    /// The image the pipeline's EXECUTE_CODE runs the code in: the image the
    /// runtime registry gives the runtime of this language's executor agent
    /// (`aegis-<language>-executor-agent`), so the code runs where WRITE_CODE
    /// tested it. A test holds the two equal.
    pub fn container_image(&self) -> &'static str {
        match self {
            Self::Python | Self::Bash => PYTHON_IMAGE,
            Self::JavaScript => JAVASCRIPT_IMAGE,
        }
    }
    pub fn runner_command(&self) -> &'static str {
        match self {
            Self::Python => "python",
            Self::JavaScript => "node",
            Self::Bash => "bash",
        }
    }
    pub fn file_extension(&self) -> &'static str {
        match self {
            Self::Python => "py",
            Self::JavaScript => "js",
            Self::Bash => "sh",
        }
    }
}

/// Workflow specification (state machine definition)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowSpec {
    /// Name of the initial state
    pub initial_state: StateName,

    /// Global context available to all states
    #[serde(default)]
    pub context: HashMap<String, serde_json::Value>,

    /// State machine definition (state_name -> state)
    pub states: HashMap<StateName, WorkflowState>,

    /// Workflow-level storage configuration (WORKFLOW_MANIFEST_SPEC_V1 §spec.storage).
    ///
    /// Named volumes for `ContainerRun` and `ParallelContainerRun` states are declared
    /// under `storage.shared_volumes`.
    #[serde(default, skip_serializing_if = "is_default_storage")]
    pub storage: WorkflowStorageSpec,

    /// Maximum total state transitions before the workflow terminates.
    /// Default: 50. Ceiling: 100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_total_transitions: Option<u32>,

    /// The longest a run of this workflow may take, from its first state
    /// (AEGIS ADR-015, Update of 2026-12-23). `None`: six hours, the worker's
    /// default. No ceiling.
    #[serde(
        default,
        with = "humantime_serde",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout: Option<Duration>,

    /// A recommended timing for a schedule of this workflow (AEGIS ADR-139
    /// N12): offered when a person makes one, never acted on by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_schedule: Option<crate::domain::schedule::DefaultSchedule>,

    /// The number of repositories every run of this workflow must name by
    /// the dispatch key `repositories` (AEGIS ADR-141 F2); a start naming
    /// another number is refused before anything is held. `None`: any number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repositories: Option<u32>,

    /// One of the author's profiles, by id, bounding every run of this
    /// workflow (AEGIS ADR-140 Updates, 2026-12-13, D-b revised item 4
    /// (d)): a run may use only what both this profile and the profile it
    /// was started on allow; a start by someone who does not own it is
    /// refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<uuid::Uuid>,

    /// How each gated tool an Agent state's agent calls is approved in a
    /// run of this workflow, by tool pattern, the first match deciding
    /// (AEGIS ADR-164, Update of 2026-12-16, item 3). A tool no rule
    /// matches asks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approvals: Vec<ApprovalRule>,

    /// What every container state of the workflow may reach through the
    /// network layer (AEGIS ADR-169 D1), each state narrowing it. Absent:
    /// nothing, except what a state declares.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<crate::domain::network_policy::NetworkPolicy>,

    /// The concurrency group every run of the workflow holds while it runs
    /// (AEGIS ADR-050, Update of 2026-12-19, E4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<ConcurrencyGroup>,

    /// The Carbon Forge workspace a run of this workflow calls when its
    /// start names no code tree (AEGIS ADR-147 Update
    /// `run-without-a-tree-2026-12-31`, W1). A start that names another one
    /// is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carbon_forge: Option<CarbonForgeSpec>,
}

// AEGIS ADR-147 Update `run-without-a-tree-2026-12-31`, W1.
/// `spec.carbon_forge`: the one Carbon Forge workspace, by its slug or its
/// UUID, that a run naming no code tree is given its execution token for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CarbonForgeSpec {
    pub workspace: String,
}

// AEGIS ADR-050, Update of 2026-12-19, E4.
/// A concurrency group: `group` is a Handlebars template rendered against
/// the run's input when the run (or the state declaring it) starts, scoped
/// to the tenant. At most one run or state holds a group; with
/// `cancel_in_progress` a new one supersedes the holder, otherwise it waits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConcurrencyGroup {
    pub group: String,
    #[serde(default)]
    pub cancel_in_progress: bool,
}

/// The longest group template a workflow may declare.
pub const MAX_CONCURRENCY_GROUP_LEN: usize = 256;

impl ConcurrencyGroup {
    /// Why this group is refused at registration, or None.
    fn refusal(&self) -> Option<&'static str> {
        if self.group.trim().is_empty() {
            Some("`group` is empty")
        } else if self.group.len() > MAX_CONCURRENCY_GROUP_LEN {
            Some("`group` is longer than 256 bytes")
        } else if self.group.chars().any(char::is_control) {
            Some("`group` holds a control character")
        } else {
            None
        }
    }
}

/// Registration refuses a concurrency group that cannot name one (E4 item 1).
fn validate_concurrency(spec: &WorkflowSpec) -> Result<(), WorkflowError> {
    if let Some(reason) = spec
        .concurrency
        .as_ref()
        .and_then(ConcurrencyGroup::refusal)
    {
        return Err(WorkflowError::InvalidConcurrencyGroup {
            owner: "the workflow".to_string(),
            reason: reason.to_string(),
        });
    }
    let mut names: Vec<&StateName> = spec.states.keys().collect();
    names.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    for name in names {
        if let Some(reason) = spec.states[name]
            .concurrency
            .as_ref()
            .and_then(ConcurrencyGroup::refusal)
        {
            return Err(WorkflowError::InvalidConcurrencyGroup {
                owner: format!("state '{name}'"),
                reason: reason.to_string(),
            });
        }
    }
    Ok(())
}

// AEGIS ADR-164, Update of 2026-12-16, item 3.
/// How a workflow run's gated call is approved, as its manifest declares
/// it: `unattended`, consented to when the manifest version was registered,
/// or `ask`, the default, a card to the run's person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum StepApproval {
    Unattended,
    #[default]
    Ask,
}

impl StepApproval {
    pub fn as_str(&self) -> &'static str {
        match self {
            StepApproval::Unattended => "unattended",
            StepApproval::Ask => "ask",
        }
    }
}

/// One entry of `spec.approvals`: the gated tools `tool_pattern` names (an
/// exact name, `<prefix>.*` or `*`, as a node configuration's
/// `spec.tool_capabilities` names them) and how their calls are approved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApprovalRule {
    pub tool_pattern: String,
    pub approval: StepApproval,
}

impl ApprovalRule {
    /// Whether `tool` is one of the tools this rule names.
    pub fn matches(&self, tool: &str) -> bool {
        match self.tool_pattern.as_str() {
            "*" => true,
            pattern => match pattern.strip_suffix(".*") {
                Some(prefix) => tool
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('.')),
                None => tool == pattern,
            },
        }
    }
}

/// What a person registering a workflow version brings to it: whether they
/// hold the tenant's authority to consent to its `unattended` runs (the
/// person in a personal tenant, an owner or admin in a team's), and the
/// warnings they were shown and acknowledged, each by its
/// [`RegistrationWarning::tool`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RegistrationConsent {
    pub authority: bool,
    pub acknowledged_warnings: Vec<String>,
}

impl RegistrationConsent {
    /// The platform's own registration of its built-in workflows. A global
    /// workflow's `unattended` never decides a tenant's run, so this
    /// consents to nothing any tenant's run relies on.
    pub fn platform() -> Self {
        Self {
            authority: true,
            acknowledged_warnings: crate::domain::tool_approval::INFRASTRUCTURE_WARNED_TOOLS
                .iter()
                .chain(&[DAEMON_RELEASE_TOOL])
                .map(|tool| tool.to_string())
                .collect(),
        }
    }
}

impl std::error::Error for RegistrationRefusal {}

/// One warning a registration must have acknowledged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RegistrationWarning {
    /// What acknowledges it: the warned tool's name, or `network:<step>` for
    /// a step given a secret and open to any public host.
    pub tool: String,
    pub sentence: String,
}

/// Why a workflow version was not registered without more consent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistrationRefusal {
    /// The registering person does not hold the tenant's authority.
    NoAuthority(String),
    /// The warnings not acknowledged.
    Unacknowledged(Vec<RegistrationWarning>),
}

impl std::fmt::Display for RegistrationRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RegistrationRefusal::NoAuthority(sentence) => f.write_str(sentence),
            RegistrationRefusal::Unacknowledged(warnings) => f.write_str(
                &warnings
                    .iter()
                    .map(|w| w.sentence.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
        }
    }
}

/// The refusal of a registration declaring `unattended` by someone without
/// the tenant's authority.
pub const UNATTENDED_NEEDS_AUTHORITY: &str = "this workflow declares approval: unattended, which only the workspace's own person, or an owner or admin of its team, consents to: declare every step ask, or have one of them register it";

/// The warning shown, at registration, before `workflow` `version` is
/// registered with `tool` unattended. `every_run` is false when some of its
/// runs ask all the same.
pub fn unattended_warning(workflow: &str, version: &str, tool: &str, every_run: bool) -> String {
    let runs = if every_run { "every run" } else { "runs" };
    format!(
        "Registering {workflow} {version} lets {runs} of it call {tool} without asking anyone, including scheduled and CI-started runs. It changes real infrastructure. We strongly advise declaring ask."
    )
}

/// The warning shown, at registration, before `workflow` `version` is
/// registered with `step` given a secret in each of `variables`, a name and
/// its value in the manifest, and open to any public host.
pub fn open_secret_warning(
    workflow: &str,
    version: &str,
    step: &str,
    variables: &[(String, String)],
) -> String {
    let named = variables
        .iter()
        .map(|(variable, value)| {
            // A template in such a value stands inside its reference.
            if value.contains("{{") {
                format!("{variable} (the run's input chooses which secret)")
            } else {
                variable.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "Step {step} of {workflow} {version} is given a secret in {named} and may reach any host, so whatever runs in it can send that secret to any host. We strongly advise two steps: one that reaches any host and is given no secret, and one that is given the secret and names its hosts."
    )
}

/// The tool that replaces a host's own daemon. A fixed release of it is not
/// among the warned tools; one each run fills in is warned of.
const DAEMON_RELEASE_TOOL: &str = "aegis.edge.daemon.release";

/// The tools that act as root on a host.
const ROOT_TOOLS: [&str; 3] = [
    "aegis.edge.fleet.invoke",
    "aegis.host_state.apply",
    DAEMON_RELEASE_TOOL,
];

/// Whether an agent's call of `tool` in a run acts as root. The agent chooses
/// what the call holds, so it is never fixed at registration. A fleet call in
/// a person's run carries that person's own context, which is not root; one
/// in a run a workload started has no person's.
pub fn is_an_agents_root_call(tool: &str, by_a_workload: bool) -> bool {
    ROOT_TOOLS.contains(&tool) && (by_a_workload || tool != "aegis.edge.fleet.invoke")
}

/// The blackboard key of a run whose record does not say who chose its input,
/// though it names a person: one started from a run that does not say it, or
/// by a schedule such a run made or changed. A starter who sets it only makes
/// their own root steps ask.
pub const INPUT_CHOOSER_UNKNOWN_BLACKBOARD_KEY: &str = "aegis_input_chooser_unknown";

/// Who chose what a run fills its steps with, as far as its record says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputChooser<'a> {
    /// The person the run was started as: they typed it, set the schedule or
    /// registered the webhook that started it, or an agent acting for them
    /// chose it.
    Person(&'a str),
    /// Landed files: a CI run that started by itself, or a run an agent of
    /// such a run started.
    LandedFiles,
    /// The record does not say, or somebody who started a CI run by hand
    /// chose it.
    Unknown,
}

impl WorkflowExecution {
    /// Who chose this run's input. Read from what the run's start recorded of
    /// its verified caller, never from the input itself, which any starter
    /// writes.
    pub fn input_chooser(&self) -> InputChooser<'_> {
        if self
            .blackboard
            .contains_key(INPUT_CHOOSER_UNKNOWN_BLACKBOARD_KEY)
        {
            return InputChooser::Unknown;
        }
        if let Some(workload) = &self.workload_initiator {
            // The verified session's own, or the calling run's record's when an
            // agent of that run called the start: the agent works from what
            // that run was given.
            return if workload.started_by_itself_from_landed_files() {
                InputChooser::LandedFiles
            } else {
                InputChooser::Unknown
            };
        }
        if matches!(
            self.initiating_identity_kind,
            Some(crate::domain::iam::IdentityKind::Workload { .. })
        ) {
            return InputChooser::Unknown;
        }
        match self.initiating_user_sub.as_deref() {
            Some(person) if !person.is_empty() => InputChooser::Person(person),
            _ => InputChooser::Unknown,
        }
    }
}

/// What the warning adds for steps each run fills in.
const FILLED_IN_STEPS_WAIT: &str = "In a person's own workspace such a step asks no one. In a team's it asks no one when an owner or an admin, or a schedule or a webhook of theirs, starts the run, or when CI starts it by itself from landed files (at GitHub and GitLab: a push or a schedule on a protected branch, or on the branch its binding names); any other run waits there for an owner or an admin. A run that an agent starts counts as the run the agent works in. Whoever holds the secret of a webhook that starts this workflow chooses what runs as root.";

/// What the warning of `tool` adds when a rule lets agents call it unattended
/// and some of those calls wait all the same: which ones do.
fn agents_calls_wait(workflow: &Workflow, tool: &str) -> Option<&'static str> {
    if workflow.approval_of_tool(tool) != StepApproval::Unattended {
        return None;
    }
    if ActionName::ProviderStateApply.gate_tool() == Some(tool) {
        return Some("An agent's call of it in a run CI started asks no one in a person's own workspace. In a team's it waits for an owner or an admin.");
    }
    if is_an_agents_root_call(tool, false) {
        Some("An agent's call of it asks no one in a person's own workspace. In a team's it asks no one when an owner or an admin, or a schedule or a webhook of theirs, started the run; in any other run, any run CI started included, it waits for an owner or an admin. The agent works from what the run is given, by whoever holds the secret of a webhook that starts it too.")
    } else if is_an_agents_root_call(tool, true) {
        Some("An agent's call of it in a run CI started asks no one in a person's own workspace. In a team's it asks no one when CI started that run by itself from landed files (at GitHub and GitLab: a push or a schedule on a protected branch, or on the branch its binding names); in any other CI run it waits for an owner or an admin.")
    } else {
        None
    }
}

/// The servers a step says it runs on, as a person reads them.
const SERVERS: &str = "the servers";

/// The longest target a warning repeats; a longer one is only mentioned.
const LONGEST_SHOWN_TARGET: usize = 120;

/// An unattended step that acts as root with something each run fills in.
struct FilledInRootStep {
    state: String,
    /// What the run fills in, in a person's words.
    parts: Vec<&'static str>,
    /// The step's `target`, where it has one.
    target: Option<String>,
}

/// Whether `value` holds an expression a run resolves: `{{`, unless one
/// backslash escapes it. A run resolves it from its input and its
/// blackboard, and whoever starts the run gives both.
fn is_filled_in_by_the_run(value: &str) -> bool {
    value.match_indices("{{").any(|(at, _)| {
        let backslashes = value[..at].chars().rev().take_while(|c| *c == '\\').count();
        backslashes != 1
    })
}

/// What a run fills in of an `action` with `args` that calls `tool` as root,
/// in a person's words: empty for another tool, for a call that is not root,
/// and for a step the manifest fixes.
fn root_parts_filled_in(
    action: &ActionName,
    args: &HashMap<String, String>,
    tool: &str,
) -> Vec<&'static str> {
    if *action != ActionName::ToolCall {
        return if action.gate_tool() == Some(tool) {
            root_arguments_filled_in(tool, args)
        } else {
            Vec::new()
        };
    }
    let named = args
        .get("tool")
        .map(|named| named.trim())
        .unwrap_or_default();
    let inner = args.get("args").map(String::as_str).unwrap_or_default();
    if is_filled_in_by_the_run(named) {
        // It may be any tool, the fleet's among them, which reaches the most.
        return if tool == ActionName::EdgeFleetInvoke.gate_tool().unwrap_or_default() {
            vec!["the tool"]
        } else {
            Vec::new()
        };
    }
    if named != tool {
        return Vec::new();
    }
    match serde_json::from_str::<HashMap<String, serde_json::Value>>(inner) {
        Ok(inner) => {
            let inner = inner
                .into_iter()
                .map(|(name, value)| match value {
                    serde_json::Value::String(text) => (name, text),
                    other => (name, other.to_string()),
                })
                .collect();
            root_arguments_filled_in(tool, &inner)
        }
        Err(_) if is_filled_in_by_the_run(inner) => vec!["the tool's arguments"],
        Err(_) => Vec::new(),
    }
}

/// [`root_parts_filled_in`] for the arguments of the tool itself.
fn root_arguments_filled_in(tool: &str, args: &HashMap<String, String>) -> Vec<&'static str> {
    let filled = |name: &str| {
        args.get(name)
            .is_some_and(|value| is_filled_in_by_the_run(value))
    };
    let named: &[(&str, &'static str)] = match tool {
        "aegis.edge.fleet.invoke" => {
            // Every context but a plan's own may be a host's root one.
            let context = args.get("security_context").map(|context| context.trim());
            use crate::domain::iam::ZaruTier;
            let of_a_plan = [
                ZaruTier::Free,
                ZaruTier::Pro,
                ZaruTier::Business,
                ZaruTier::Enterprise,
            ]
            .iter()
            .any(|tier| context == Some(tier.to_security_context_name()));
            if of_a_plan {
                return Vec::new();
            }
            &[
                ("target", SERVERS),
                ("tool", "the tool"),
                ("args", "the tool's arguments"),
                ("security_context", "the security context"),
            ]
        }
        "aegis.host_state.apply" => &[("name", "the host state"), ("vars", "the variables")],
        DAEMON_RELEASE_TOOL => &[
            ("target", SERVERS),
            ("url", "the daemon's address"),
            ("sha256", "the daemon's checksum"),
        ],
        _ => return Vec::new(),
    };
    let mut parts: Vec<&'static str> = named
        .iter()
        .filter(|(name, _)| filled(name))
        .map(|(_, words)| *words)
        .collect();
    // Files of the run's tree, which the run names.
    let checkout = args.get("tool").map(|tool| tool.trim())
        == Some(crate::domain::run_tree::HOST_CHECKOUT_TOOL);
    if checkout || (tool == "aegis.host_state.apply" && args.contains_key("path")) {
        parts.push("the files");
    }
    parts
}

/// Who chooses what an unattended root step does, for a step each run fills
/// in: whoever starts the run, though only the version was consented to.
fn who_chooses(tool: &str, step: &FilledInRootStep) -> String {
    let parts = match step.parts.as_slice() {
        [one] => one.to_string(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
        [] => String::new(),
    };
    let chooses = if tool == "aegis.edge.fleet.invoke" {
        let what = if step.parts == [SERVERS] {
            "where it runs as root".to_string()
        } else if step.parts.contains(&SERVERS) {
            "what runs as root, and where".to_string()
        } else {
            let on = step
                .target
                .as_deref()
                .filter(|target| target.chars().count() <= LONGEST_SHOWN_TARGET)
                .unwrap_or("the servers it names");
            format!("what runs as root on {on}")
        };
        format!("Anyone who may start this workflow chooses {what}")
    } else {
        "The owner, admin or CI run that starts this workflow chooses what changes as root"
            .to_string()
    };
    format!(
        "{chooses}: each run fills in {parts} of step {}.",
        step.state
    )
}

/// Whether `workflow` may be registered with the consent it brings: a
/// version declaring `unattended` needs the tenant's authority, and each of
/// its warnings needs acknowledging.
pub fn check_registration_consent(
    workflow: &Workflow,
    consent: &RegistrationConsent,
) -> Result<(), RegistrationRefusal> {
    if workflow.declares_unattended() && !consent.authority {
        return Err(RegistrationRefusal::NoAuthority(
            UNATTENDED_NEEDS_AUTHORITY.to_string(),
        ));
    }
    let unacknowledged: Vec<RegistrationWarning> = workflow
        .registration_warnings()
        .into_iter()
        .filter(|warning| !consent.acknowledged_warnings.contains(&warning.tool))
        .collect();
    if unacknowledged.is_empty() {
        Ok(())
    } else {
        Err(RegistrationRefusal::Unacknowledged(unacknowledged))
    }
}

/// The volume name by which a ContainerRun step mounts its run's repository
/// (AEGIS ADR-141 F6): `repository` for the run's first, `repository:<label>`
/// for the one of that label.
pub const RUN_REPOSITORY_VOLUME: &str = "repository";

/// The volume name by which a ContainerRun step mounts, read-only, its run's
/// attachments (AEGIS ADR-143 S4): the run's, never a declared volume.
pub const RUN_ATTACHMENTS_VOLUME: &str = "attachments";

/// Whether a ContainerRun volume entry names the run's repository rather
/// than a declared volume (AEGIS ADR-141 F6), and the label it names, if any.
pub fn run_repository_volume(name: &str) -> Option<Option<&str>> {
    if name == RUN_REPOSITORY_VOLUME {
        return Some(None);
    }
    name.strip_prefix("repository:")
        .filter(|label| !label.is_empty())
        .map(Some)
}

/// The sentence refusing a start whose run names `named` repositories when
/// the workflow `workflow` works on exactly `count` (AEGIS ADR-141 F2).
pub fn repository_count_refusal(workflow: &str, count: u32, named: usize) -> String {
    let noun = if count == 1 {
        "repository"
    } else {
        "repositories"
    };
    format!("workflow '{workflow}' works on exactly {count} {noun}; this run names {named}")
}

fn is_default_storage(s: &WorkflowStorageSpec) -> bool {
    s.workspace.is_none() && s.shared_volumes.is_empty()
}

/// Individual state in the workflow FSM
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowState {
    /// State kind (Agent, System, Human, ParallelAgents)
    pub kind: StateKind,

    /// Transition rules (evaluated in order)
    pub transitions: Vec<TransitionRule>,

    /// Optional timeout for this state
    #[serde(default)]
    #[serde(with = "humantime_serde")]
    pub timeout: Option<Duration>,

    /// Maximum number of times this state can be visited in the FSM loop
    /// before the workflow terminates. Default: 5. Ceiling: 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_state_visits: Option<u32>,

    /// How the run ends when it ends in this state. Only a terminal state
    /// (no transitions) may be `Failed`.
    #[serde(default, skip_serializing_if = "StateOutcome::is_completed")]
    pub outcome: StateOutcome,

    /// The states this one needs (AEGIS ADR-015, Update of 2026-12-19): it
    /// is entered by no transition, and starts once every one of them has
    /// ended a visit other than `failed`, beside the run's other branches.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<StateName>,

    /// A concurrency group this state holds only while it runs (AEGIS
    /// ADR-050, Update of 2026-12-19, E4 item 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<ConcurrencyGroup>,

    /// The services a container state's steps reach under `network.peers`
    /// rules, started before its steps and removed when it ends (AEGIS
    /// ADR-169, Update of 2026-12-19, where a service is declared).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<ContainerService>,

    /// A `ContainerRun` state's dependency cache (AEGIS ADR-050, Update of
    /// 2026-12-21, E7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<StepCache>,

    /// A `ContainerRun` state's run artifacts (E8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<StepArtifacts>,

    /// The tenant's deploy environment this state runs in (Carbon Forge
    /// ADR-0217 D3.9): it starts once its run has entered it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
}

// AEGIS ADR-050, Update of 2026-12-21, E7 item 1.
/// A step's dependency cache: `key` and `restore_keys` are templates over the
/// blackboard, rendered when the step starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StepCache {
    pub key: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restore_keys: Vec<String>,
    pub paths: Vec<String>,
}

// AEGIS ADR-050, Update of 2026-12-21, E8 item 1.
/// A step's run artifacts, kept whatever its exit code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StepArtifacts {
    pub name: String,
    pub paths: Vec<String>,
    /// From `1d` to `400d`; `90d` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expire_in: Option<String>,
}

/// The most paths a cache or an artifact may name.
pub const MAX_STEP_FILE_PATHS: usize = 16;

/// An artifact's retention when its `expire_in` is absent (E8 item 1).
pub const DEFAULT_ARTIFACT_DAYS: u32 = 90;

/// The longest an artifact may be kept (E8 item 1).
pub const MAX_ARTIFACT_DAYS: u32 = 400;

/// Whether `value` is 1 to `max` characters of `[A-Za-z0-9._-]`: a rendered
/// cache key (E7 item 1) or an artifact's name (E8 item 1).
pub fn is_step_file_name(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// An artifact's `expire_in` in days, or why it is refused.
pub fn artifact_days(expire_in: Option<&str>) -> Result<u32, String> {
    let Some(value) = expire_in else {
        return Ok(DEFAULT_ARTIFACT_DAYS);
    };
    let days = value
        .strip_suffix('d')
        .and_then(|n| n.parse::<u32>().ok())
        .filter(|d| (1..=MAX_ARTIFACT_DAYS).contains(d));
    days.ok_or_else(|| {
        format!("expire_in '{value}' is not a number of days from 1d to {MAX_ARTIFACT_DAYS}d")
    })
}

/// Why a cache's or an artifact's `paths` are refused, or None.
fn step_paths_refusal(what: &str, paths: &[String]) -> Option<String> {
    if paths.is_empty() || paths.len() > MAX_STEP_FILE_PATHS {
        return Some(format!("{what} must name 1 to {MAX_STEP_FILE_PATHS} paths"));
    }
    let mut seen = std::collections::HashSet::new();
    for path in paths {
        if !path.starts_with('/') || path == "/" || path.split('/').any(|c| c == "..") {
            return Some(format!(
                "{what} path '{path}' is not an absolute path below '/'"
            ));
        }
        if !seen.insert(path.trim_end_matches('/')) {
            return Some(format!("{what} names path '{path}' twice"));
        }
    }
    None
}

/// Registration refuses a `registry_credentials` of the form `secret:` whose
/// engine and path are not names separated by `/`, on a container state, a
/// parallel step or a service. The refusal names the field, never its value;
/// the run applies the same rule to a workflow stored before it.
fn validate_registry_credentials(spec: &WorkflowSpec) -> Result<(), WorkflowError> {
    let mut names: Vec<&StateName> = spec.states.keys().collect();
    names.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    for name in names {
        let state = &spec.states[name];
        let mut given: Vec<(String, Option<&String>)> = Vec::new();
        match &state.kind {
            StateKind::ContainerRun {
                registry_credentials,
                ..
            } => given.push(("the state".to_string(), registry_credentials.as_ref())),
            StateKind::ParallelContainerRun { steps, .. } => {
                given.extend(steps.iter().map(|step| {
                    (
                        format!("step '{}'", step.name),
                        step.registry_credentials.as_ref(),
                    )
                }));
            }
            _ => {}
        }
        given.extend(state.services.iter().map(|service| {
            (
                format!("service '{}'", service.name),
                service.registry_credentials.as_ref(),
            )
        }));
        for (owner, reference) in given {
            let Some(path) = reference.and_then(|r| r.strip_prefix("secret:")) else {
                continue;
            };
            let of_names =
                path.contains('/') && path.split('/').all(crate::domain::secrets::is_path_segment);
            if !of_names {
                return Err(WorkflowError::InvalidContainerState {
                    state: name.clone(),
                    detail: format!(
                        "registry_credentials of {owner} must be secret:engine/path, each name of letters, digits, '-', '_' and '.', none empty, '.' or '..'"
                    ),
                });
            }
        }
    }
    Ok(())
}

/// How long a run may take when its workflow's `spec.timeout` says nothing
/// (AEGIS ADR-015, the run timeout Update of 2026-12-23): the default the
/// worker holds it to.
pub const DEFAULT_RUN_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);

/// How long an environment's review may wait: as long as any approval does.
pub const ENVIRONMENT_REVIEW_WAIT: Duration =
    Duration::from_secs(crate::domain::tool_approval::PENDING_APPROVAL_TTL_HOURS as u64 * 60 * 60);

/// `duration` in hours, minutes and seconds, naming those it has: `72h`,
/// `80h 30m`, `45s`.
pub fn hours_and_minutes(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let parts: Vec<String> = [
        (seconds / 3600, "h"),
        (seconds / 60 % 60, "m"),
        (seconds % 60, "s"),
    ]
    .iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, unit)| format!("{count}{unit}"))
    .collect();
    if parts.is_empty() {
        "0s".to_string()
    } else {
        parts.join(" ")
    }
}

/// Registration refuses a state whose `environment` no environment can be
/// named, a template among them: what a state deploys to is read in its
/// manifest (Carbon Forge ADR-0217 D3.9). It refuses a workflow the reviews
/// of its environments could outlast too, whoever reviews them: that can
/// change after it is registered (AEGIS ADR-015, "a run is not ended while it
/// waits to enter a deploy environment", items 1 and 2).
fn validate_environments(spec: &WorkflowSpec) -> Result<(), WorkflowError> {
    let mut names: Vec<&StateName> = spec.states.keys().collect();
    names.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let mut environments: BTreeSet<&str> = BTreeSet::new();
    for name in names {
        let Some(environment) = spec.states[name].environment.as_deref() else {
            continue;
        };
        environments.insert(environment);
        if !crate::domain::deploy_environment::is_environment_name(environment) {
            return Err(WorkflowError::InvalidContainerState {
                state: name.clone(),
                detail: format!(
                    "environment {environment:?} is not 1 to 64 letters, digits, '-', '_' or '.'"
                ),
            });
        }
    }
    let reviews = ENVIRONMENT_REVIEW_WAIT * environments.len() as u32;
    if environments.is_empty() || spec.timeout.is_some_and(|timeout| timeout > reviews) {
        return Ok(());
    }
    Err(WorkflowError::ReviewsOutlastRun {
        environments: format!(
            "environment{} {}",
            if environments.len() == 1 { "" } else { "s" },
            environments.into_iter().collect::<Vec<_>>().join(", ")
        ),
        review: hours_and_minutes(ENVIRONMENT_REVIEW_WAIT),
        timeout: spec.timeout.map_or_else(
            || {
                format!(
                    "not set, so a run ends at {}",
                    hours_and_minutes(DEFAULT_RUN_TIMEOUT)
                )
            },
            hours_and_minutes,
        ),
        reviews: hours_and_minutes(reviews),
    })
}

/// Registration refuses a cache or artifacts it cannot keep, either on a
/// state that runs no containers, and an artifact name used twice (E7 item
/// 1, E8 item 1).
fn validate_step_files(spec: &WorkflowSpec) -> Result<(), WorkflowError> {
    let mut names: Vec<&StateName> = spec.states.keys().collect();
    names.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let mut artifact_names: HashMap<String, String> = HashMap::new();
    for name in names {
        let state = &spec.states[name];
        let refuse = |detail: String| WorkflowError::InvalidContainerState {
            state: name.clone(),
            detail,
        };
        let mut declared: Vec<(String, Option<&StepCache>, Option<&StepArtifacts>)> = Vec::new();
        match &state.kind {
            StateKind::ContainerRun { .. } => {
                declared.push((name.to_string(), state.cache.as_ref(), state.artifacts.as_ref()));
            }
            StateKind::ParallelContainerRun { steps, .. } => {
                if state.cache.is_some() || state.artifacts.is_some() {
                    return Err(refuse(
                        "a ParallelContainerRun declares cache and artifacts on each step, not on the state"
                            .to_string(),
                    ));
                }
                for step in steps {
                    declared.push((
                        format!("{name}.{}", step.name),
                        step.cache.as_ref(),
                        step.artifacts.as_ref(),
                    ));
                }
            }
            _ if state.cache.is_none() && state.artifacts.is_none() => continue,
            _ => {
                return Err(refuse(
                    "only a ContainerRun state, or a ParallelContainerRun's step, may declare cache or artifacts"
                        .to_string(),
                ))
            }
        }
        for (owner, cache, artifacts) in declared {
            if let Some(cache) = cache {
                if cache.key.trim().is_empty() {
                    return Err(refuse(format!("the cache of {owner} names no key")));
                }
                if cache.restore_keys.iter().any(|k| k.trim().is_empty()) {
                    return Err(refuse(format!(
                        "the cache of {owner} names an empty restore key"
                    )));
                }
                if let Some(refusal) =
                    step_paths_refusal(&format!("the cache of {owner}"), &cache.paths)
                {
                    return Err(refuse(refusal));
                }
            }
            if let Some(artifacts) = artifacts {
                if !is_step_file_name(&artifacts.name, 128) {
                    return Err(refuse(format!(
                        "artifact name '{}' is not 1 to 128 characters of letters, digits, '.', '_' and '-'",
                        artifacts.name
                    )));
                }
                if let Some(other) = artifact_names.insert(artifacts.name.clone(), owner.clone()) {
                    return Err(refuse(format!(
                        "artifact name '{}' is declared by {other} and {owner}",
                        artifacts.name
                    )));
                }
                if let Some(refusal) =
                    step_paths_refusal(&format!("artifact '{}'", artifacts.name), &artifacts.paths)
                {
                    return Err(refuse(refusal));
                }
                artifact_days(artifacts.expire_in.as_deref())
                    .map_err(|e| refuse(format!("artifact '{}': {e}", artifacts.name)))?;
            }
        }
    }
    Ok(())
}

// AEGIS ADR-169, Update of 2026-12-19 (where a service is declared), item 1.
/// A service of a container state: a container on the run's service network,
/// reached by the state's steps, and by the services after it, only through a
/// `network.peers` rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContainerService {
    /// The service's peer name in the run's DNS, unique within the state.
    pub name: String,
    pub image: String,
    /// Handlebars templates over the blackboard, rendered when the state starts.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub env: HashMap<String, String>,
    /// Empty keeps the image's own command.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// The TCP ports the service listens on.
    pub ports: Vec<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry_credentials: Option<String>,
    // AEGIS ADR-169 D6.
    /// The service's own policy: its egress, and the services before it that it
    /// reaches; none when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<crate::domain::network_policy::NetworkPolicy>,
    // AEGIS ADR-152, Update `steps-by-size-2026-12-23`, P2.
    /// The CPU and memory the service may use: 1 CPU and 2 GiB where it names
    /// none. A `timeout` has no effect: a service runs as long as its state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ContainerResources>,
}

/// The longest service name: one DNS label.
const MAX_SERVICE_NAME_LEN: usize = 63;

/// Why a service's name cannot be a peer name in the run's DNS, or None.
fn service_name_refusal(name: &str) -> Option<String> {
    let label = name.len() <= MAX_SERVICE_NAME_LEN
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && !name.ends_with('-');
    (!label).then(|| {
        format!(
            "service name '{name}' is not a DNS label: lowercase letters, digits and '-', starting with a letter, at most 63 characters"
        )
    })
}

/// Registration refuses a network that opens more than a manifest may
/// (AEGIS ADR-169, Update of 2026-12-24, items 1 and 4), wherever the
/// workflow declares it.
fn validate_networks(spec: &WorkflowSpec) -> Result<(), WorkflowError> {
    // What each network may open; what an open one may be given is
    // `validate_open_secrets`'s.
    let check =
        |owner: String, policy: Option<&crate::domain::network_policy::NetworkPolicy>| match policy
            .and_then(|policy| policy.registration_refusal())
        {
            Some(reason) => Err(WorkflowError::InvalidNetwork { owner, reason }),
            None => Ok(()),
        };
    check("spec.network".to_string(), spec.network.as_ref())?;
    let mut names: Vec<&StateName> = spec.states.keys().collect();
    names.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    for name in names {
        let state = &spec.states[name];
        match &state.kind {
            StateKind::ContainerRun { network, .. } | StateKind::ImageBuild { network, .. } => {
                check(format!("the network of state '{name}'"), network.as_deref())?;
            }
            StateKind::ParallelContainerRun { steps, .. } => {
                for step in steps {
                    check(
                        format!("the network of step '{name}.{}'", step.name),
                        step.network.as_ref(),
                    )?;
                }
            }
            _ => {}
        }
        for service in &state.services {
            check(
                format!("the network of service '{name}.{}'", service.name),
                service.network.as_ref(),
            )?;
        }
    }
    Ok(())
}

impl WorkflowSpec {
    /// What each preset that a network of this workflow names stands for in
    /// `catalog`, by the preset's name (AEGIS ADR-169 D5). One the catalogue
    /// does not hold is left out: the step that names it is refused.
    pub fn preset_expansions(
        &self,
        catalog: &crate::domain::network_policy::PresetCatalog,
    ) -> Vec<crate::domain::network_policy::PresetExpansion> {
        use crate::domain::network_policy::{EgressTarget, NetworkPolicy, PresetExpansion};
        let mut networks: Vec<&NetworkPolicy> = self.network.iter().collect();
        for state in self.states.values() {
            match &state.kind {
                StateKind::ContainerRun { network, .. } | StateKind::ImageBuild { network, .. } => {
                    networks.extend(network.as_deref());
                }
                StateKind::ParallelContainerRun { steps, .. } => {
                    networks.extend(steps.iter().filter_map(|step| step.network.as_ref()));
                }
                _ => {}
            }
            let services = state.services.iter();
            networks.extend(services.filter_map(|service| service.network.as_ref()));
        }
        let named: std::collections::BTreeSet<&str> = networks
            .into_iter()
            .flat_map(|network| &network.egress)
            .filter_map(|rule| match &rule.target {
                EgressTarget::Preset(name) => Some(name.as_str()),
                _ => None,
            })
            .collect();
        named
            .into_iter()
            .filter_map(|name| {
                let hosts = catalog.hosts(name)?;
                Some(PresetExpansion {
                    preset: name.to_string(),
                    hosts: hosts.iter().map(ToString::to_string).collect(),
                })
            })
            .collect()
    }
}

/// The variables that hold a secret, with their values, by the step or
/// service that may reach any public host, as `<STATE>`, `<STATE>.<step>` and
/// `<STATE>.<service>` (AEGIS ADR-169, Update of 2026-12-24, item 7). A step
/// with no network of its own has the workflow's; a service has none; a model
/// step runs with none.
fn open_secrets(spec: &WorkflowSpec) -> BTreeMap<String, Vec<(String, String)>> {
    use crate::domain::network_policy::NetworkPolicy;
    use crate::domain::workspace_secrets::openings;
    let held = |env: &HashMap<String, String>, network: Option<&NetworkPolicy>| {
        if !network.is_some_and(NetworkPolicy::admits_any_public_host) {
            return Vec::new();
        }
        env.iter()
            .filter(|(_, value)| openings(value) > 0)
            .map(|(variable, value)| (variable.clone(), value.clone()))
            .collect()
    };
    let inherited = spec.network.as_ref();
    let mut open: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for (name, state) in &spec.states {
        match &state.kind {
            StateKind::ContainerRun {
                image,
                env,
                network,
                ..
            } if !image.starts_with(MODEL_IMAGE_PREFIX) => {
                open.entry(name.to_string())
                    .or_default()
                    .extend(held(env, network.as_deref().or(inherited)));
            }
            StateKind::ParallelContainerRun { steps, .. } => {
                for step in steps {
                    open.entry(format!("{name}.{}", step.name))
                        .or_default()
                        .extend(held(&step.env, step.network.as_ref().or(inherited)));
                }
            }
            _ => {}
        }
        for service in &state.services {
            open.entry(format!("{name}.{}", service.name))
                .or_default()
                .extend(held(&service.env, service.network.as_ref()));
        }
    }
    open.retain(|_, variables| !variables.is_empty());
    for variables in open.values_mut() {
        variables.sort();
    }
    open
}

/// Whether each value of `env` holds only the references that `declared`, the
/// manifest's text of an edge step's arguments, names in the same variable. A
/// text that is JSON only once it is filled in is read as a whole.
fn edge_env_names_only_declared(
    declared: &str,
    env: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    use crate::domain::workspace_secrets::names_only_declared;
    let step: Option<serde_json::Value> = serde_json::from_str(declared).ok();
    env.iter().all(|(variable, value)| {
        let Some(filled) = value.as_str() else {
            return true;
        };
        let text = match &step {
            Some(step) => step
                .get("env_additions")
                .and_then(|env| env.get(variable))
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default(),
            None => declared,
        };
        names_only_declared(text, filled)
    })
}

/// Registration refuses a variable of an open step that holds a secret and a
/// template that is not a plain value inside the reference. Every reference
/// of the manifest is then in the filled-in value too, so a step's start
/// tells by their number that no other was added.
fn validate_open_secrets(spec: &WorkflowSpec) -> Result<(), WorkflowError> {
    for (step, variables) in open_secrets(spec) {
        for (variable, value) in variables {
            if !crate::domain::workspace_secrets::templates_only_name_secrets(&value) {
                return Err(WorkflowError::InvalidNetwork {
                    owner: format!("variable {variable} of {step}"),
                    reason: "it holds a ((secret.…)) in a step that may reach any host, so a template in it may only be a plain {{input.name}} inside a closed reference: put any other template in a variable of its own".to_string(),
                });
            }
        }
    }
    Ok(())
}

/// Whether a run of `spec` gives anything to an agent: a state's own, the one
/// that handles a state's output, a judge's, or one of a child workflow, whose
/// states are not read here. Each kind is named, so that a new one is asked
/// about. A step whose program starts an agent of its own, and a remote server
/// that has one, are not known here.
fn has_an_agent(spec: &WorkflowSpec) -> bool {
    use crate::domain::output_handler::OutputHandlerConfig;
    spec.states.values().any(|state| match &state.kind {
        StateKind::Agent { .. }
        | StateKind::ParallelAgents { .. }
        | StateKind::Subworkflow { .. } => true,
        StateKind::ContainerRun { output_handler, .. } => match output_handler {
            Some(OutputHandlerConfig::Agent { .. }) => true,
            Some(
                OutputHandlerConfig::Container { .. }
                | OutputHandlerConfig::McpTool { .. }
                | OutputHandlerConfig::Webhook { .. },
            )
            | None => false,
        },
        StateKind::Action { action, .. } => match action {
            ActionName::WorkflowCreate => true,
            ActionName::UpdateBlackboard
            | ActionName::RepositoryDiff
            | ActionName::RepositoryCommit
            | ActionName::RepositoryLand
            | ActionName::ImageGenerate
            | ActionName::TreeDiff
            | ActionName::TreeWrite
            | ActionName::DriftReport
            | ActionName::TreeLand
            | ActionName::TreeCut
            | ActionName::ArchiveRender
            | ActionName::ArchivePush
            | ActionName::ArchiveDeployWait
            | ActionName::AlertRaise
            | ActionName::AlertResolve
            | ActionName::AlertHeartbeat
            | ActionName::HostStatePlan
            | ActionName::HostStateApply
            | ActionName::EdgeFleetInvoke
            | ActionName::EdgeDaemonRelease
            | ActionName::HttpCheck
            | ActionName::ToolCall
            | ActionName::ProviderStatePlan
            | ActionName::ProviderStateApply
            | ActionName::AgentCreate => false,
        },
        StateKind::System { .. }
        | StateKind::Human { .. }
        | StateKind::ParallelContainerRun { .. }
        | StateKind::ImageBuild { .. } => false,
    })
}

/// Why a step may not name a secret as `text`, the manifest's text of one
/// variable, does, in a workflow that has an agent or none; `None` where it
/// may. The run's input may choose the secret of a reference the manifest
/// opens, only in a workflow that has no agent, and only where the variable
/// holds no other template: its step is held to the number of references.
fn reference_refusal(text: &str, has_an_agent: bool) -> Option<&'static str> {
    use crate::domain::workspace_secrets::{
        reference_templates, templates_only_name_secrets, ReferenceTemplates,
    };
    match reference_templates(text) {
        ReferenceTemplates::None => None,
        ReferenceTemplates::Input if !has_an_agent => (!templates_only_name_secrets(text)).then_some(
            "holds a ((secret.…)) with a template inside it and another template beside it, which is refused at every run: put any other template in a variable of its own",
        ),
        ReferenceTemplates::Input => Some(
            "holds a ((secret.…)) with a template inside it, and this workflow has an agent, so each reference is written out in full: write the secret's path and field in place of the template",
        ),
        ReferenceTemplates::Other => Some(
            "holds a ((secret.…)) that is not closed, or with a template inside it that is not a plain {{input.name}}: only the run's input may choose a secret, never what a state wrote",
        ),
    }
}

/// [`reference_refusal`] for `text`, the manifest's text of an edge step's
/// arguments. They are filled in as one text, so where the run's input
/// chooses a secret in it, every other template is a plain value too, and
/// each variable is held as a container step's is.
fn edge_reference_refusal(text: &str, has_an_agent: bool) -> Option<&'static str> {
    use crate::domain::workspace_secrets::{
        only_plain_templates, reference_templates, ReferenceTemplates,
    };
    if has_an_agent || reference_templates(text) != ReferenceTemplates::Input {
        return reference_refusal(text, has_an_agent);
    }
    if !only_plain_templates(text) {
        return Some(
            "holds a ((secret.…)) with a template inside it, so every other template in it is a plain value: no block, no helper, and only the run's input in three braces; write {{STATE.output}} in two",
        );
    }
    let Ok(step) = serde_json::from_str::<serde_json::Value>(text) else {
        return reference_refusal(text, has_an_agent);
    };
    let env = step.get("env_additions")?.as_object()?;
    env.values()
        .filter_map(serde_json::Value::as_str)
        .find_map(|value| reference_refusal(value, has_an_agent))
}

/// Registration refuses a step, or a service, whose manifest names a secret in
/// a way [`reference_refusal`] or [`edge_reference_refusal`] refuses.
fn validate_reference_templates(spec: &WorkflowSpec) -> Result<(), WorkflowError> {
    let has_an_agent = has_an_agent(spec);
    let mut names: Vec<&StateName> = spec.states.keys().collect();
    names.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    for name in names {
        let state = &spec.states[name];
        let mut envs: Vec<(&str, &HashMap<String, String>)> = match &state.kind {
            StateKind::ContainerRun { name, env, .. } => vec![(name.as_str(), env)],
            StateKind::ParallelContainerRun { steps, .. } => steps
                .iter()
                .map(|step| (step.name.as_str(), &step.env))
                .collect(),
            _ => Vec::new(),
        };
        for service in &state.services {
            envs.push((service.name.as_str(), &service.env));
        }
        let mut refused: Vec<(String, &str)> = Vec::new();
        for (step, env) in envs {
            for (variable, text) in env {
                if let Some(reason) = reference_refusal(text, has_an_agent) {
                    refused.push((format!("variable {variable} of '{step}'"), reason));
                }
            }
        }
        if let StateKind::Action {
            action: ActionName::EdgeFleetInvoke,
            args,
            ..
        } = &state.kind
        {
            if let Some(reason) = args
                .get("args")
                .and_then(|text| edge_reference_refusal(text, has_an_agent))
            {
                refused.push(("the step's args".to_string(), reason));
            }
        }
        // The first by name, so the same manifest is always refused with the
        // same sentence.
        if let Some((owner, reason)) = refused.into_iter().min() {
            return Err(WorkflowError::InvalidContainerState {
                state: name.clone(),
                detail: format!("{owner} {reason}"),
            });
        }
    }
    Ok(())
}

/// Registration refuses a service that cannot run, a `services` list on a
/// state that runs no containers, and a `peers` rule naming a service or a
/// port the state does not declare (the Update's items 1 and 3). A service's
/// own `peers` name only services declared before it.
fn validate_services(spec: &WorkflowSpec) -> Result<(), WorkflowError> {
    let refuse = |state: &StateName, detail: String| WorkflowError::InvalidContainerState {
        state: state.clone(),
        detail,
    };
    let mut names: Vec<&StateName> = spec.states.keys().collect();
    names.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let mut every_service: HashMap<&str, Vec<u16>> = HashMap::new();
    for name in &names {
        let state = &spec.states[*name];
        if state.kind.matrix().is_some() {
            let services = serde_json::to_value(&state.services)
                .map_err(|e| refuse(name, format!("its services cannot be read: {e}")))?;
            if crate::domain::matrix::json_names_the_matrix(&services) {
                return Err(refuse(
                    name,
                    "a service cannot hold a value of the matrix: all cells share it".to_string(),
                ));
            }
        }
        let declared_policies: Vec<&crate::domain::network_policy::NetworkPolicy> =
            match &state.kind {
                StateKind::ContainerRun { network, .. } => network.as_deref().into_iter().collect(),
                StateKind::ParallelContainerRun { steps, .. } => {
                    steps.iter().filter_map(|s| s.network.as_ref()).collect()
                }
                _ if state.services.is_empty() => continue,
                _ => {
                    return Err(refuse(
                        name,
                        "only a ContainerRun or ParallelContainerRun state may declare services"
                            .to_string(),
                    ))
                }
            };
        let mut ports_of: HashMap<&str, &[u16]> = HashMap::new();
        for service in &state.services {
            if let Some(refusal) = service_name_refusal(&service.name) {
                return Err(refuse(name, refusal));
            }
            if ports_of.insert(&service.name, &service.ports).is_some() {
                return Err(refuse(
                    name,
                    format!("service '{}' is declared twice", service.name),
                ));
            }
            if service.image.trim().is_empty() {
                return Err(refuse(
                    name,
                    format!("service '{}' names no image", service.name),
                ));
            }
            if service.ports.is_empty() || service.ports.contains(&0) {
                return Err(refuse(
                    name,
                    format!(
                        "service '{}' must declare the TCP ports it listens on, each from 1 to 65535",
                        service.name
                    ),
                ));
            }
            if let Some(policy) = &service.network {
                if let Some(workflow) = &spec.network {
                    let wider = |rule: String| {
                        refuse(
                            name,
                            format!(
                                "service '{}' has {rule}, which is wider than the workflow's spec.network; a service may narrow it, never widen it",
                                service.name
                            ),
                        )
                    };
                    if let Some(rule) = policy.egress.iter().find(|r| !workflow.admits_rule(r)) {
                        return Err(wider(format!("an egress rule {rule}")));
                    }
                    if let Some(peer) = policy.peers.iter().find(|p| !workflow.admits_peer(p)) {
                        return Err(wider(format!("a peer rule {peer}")));
                    }
                }
                for (i, peer) in policy.peers.iter().enumerate() {
                    for other in &policy.peers[..i] {
                        let shared = peer.ports.iter().find(|p| other.ports.contains(p));
                        if let (Some(port), true) = (shared, other.service != peer.service) {
                            return Err(refuse(
                                name,
                                format!(
                                    "service '{}' names peers '{}' and '{}' on port {port}; the network layer tells peers apart by port, so each needs its own",
                                    service.name, other.service, peer.service
                                ),
                            ));
                        }
                    }
                    let before = ports_of
                        .get(peer.service.as_str())
                        .filter(|_| peer.service != service.name);
                    let Some(ports) = before else {
                        return Err(refuse(
                            name,
                            format!(
                                "service '{}' names peer '{}', which this state does not declare before it",
                                service.name, peer.service
                            ),
                        ));
                    };
                    if let Some(port) = peer.ports.iter().find(|p| !ports.contains(p)) {
                        return Err(refuse(
                            name,
                            format!(
                                "service '{}' names port {port} of peer '{}', which that service does not declare",
                                service.name, peer.service
                            ),
                        ));
                    }
                }
            }
            every_service
                .entry(&service.name)
                .or_default()
                .extend(service.ports.iter().copied());
        }
        for policy in declared_policies {
            for peer in &policy.peers {
                let Some(ports) = ports_of.get(peer.service.as_str()) else {
                    return Err(refuse(
                        name,
                        format!(
                            "peer rule names service '{}', which this state does not declare",
                            peer.service
                        ),
                    ));
                };
                if let Some(port) = peer.ports.iter().find(|p| !ports.contains(p)) {
                    return Err(refuse(
                        name,
                        format!(
                            "peer rule names port {port} of service '{}', which the service does not declare",
                            peer.service
                        ),
                    ));
                }
            }
        }
    }
    if let Some(policy) = &spec.network {
        for peer in &policy.peers {
            let declared = every_service.get(peer.service.as_str());
            if declared.is_none_or(|ports| peer.ports.iter().any(|p| !ports.contains(p))) {
                return Err(WorkflowError::UndeclaredPeerService {
                    service: peer.service.clone(),
                    ports: peer.ports.clone(),
                });
            }
        }
    }
    Ok(())
}

/// How a run ends in a terminal state: `Completed` (the default) or `Failed`.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum StateOutcome {
    /// The run ends completed.
    #[default]
    Completed,
    /// The run ends failed.
    Failed,
}

impl StateOutcome {
    /// Whether this is the default outcome, `Completed`.
    pub fn is_completed(&self) -> bool {
        matches!(self, StateOutcome::Completed)
    }
}

// ============================================================================
// Value Objects: State Kinds
// ============================================================================

// ─── CI/CD Container Value Objects (ADR-050) ─────────────────────────────────

// ContainerVolumeMount and ContainerResources are owned by BC-2
// (Execution/Runtime): what needs them imports them from there (ADR-070 §2).
use crate::domain::runtime::{ContainerResources, ContainerVolumeMount};

/// Retry configuration for a ContainerRun step
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct RetryConfig {
    /// Maximum number of additional attempts after the first (0 = no retries)
    #[serde(default)]
    pub max_attempts: u32,

    /// Initial backoff between retries as a human-readable duration (e.g., "5s", "1m")
    #[serde(default)]
    pub backoff: Option<String>,
}

/// What an `image.build` state builds: a code tree at a full revision,
/// never a moving reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImageBuildSource {
    /// The code tree, by path or id (a template rendered when the state runs).
    pub tree: String,
    /// The tree's revision, or a full commit id (a template rendered when
    /// the state runs).
    pub revision: String,
}

/// Whether `revision` names one revision for good: a tree revision number
/// or a full commit id. A template is checked when the state runs.
fn is_full_revision(revision: &str) -> bool {
    let all = |pred: fn(char) -> bool| !revision.is_empty() && revision.chars().all(pred);
    revision.contains("{{")
        || all(|c| c.is_ascii_digit())
        || (matches!(revision.len(), 40 | 64) && all(|c| c.is_ascii_hexdigit()))
}

/// Whether `path` stays inside the source: relative, with no `..`.
fn is_inside_source(path: &str) -> bool {
    !path.trim().is_empty()
        && !path.starts_with('/')
        && !path.split(['/', '\\']).any(|component| component == "..")
}

/// Why an `image.build` state is refused at registration (AEGIS ADR-162 D1,
/// D3, Update of 2026-12-19), in its own sentence, or `None`.
pub fn image_build_refusal(
    name: &str,
    source: &ImageBuildSource,
    context: &str,
    file: &str,
    build_args: &BTreeMap<String, String>,
    destination: &str,
) -> Option<String> {
    if name.trim().is_empty() {
        return Some("name cannot be empty".to_string());
    }
    if source.tree.trim().is_empty() {
        return Some("source.tree cannot be empty".to_string());
    }
    if !is_full_revision(&source.revision) {
        return Some(format!(
            "source.revision '{}' is not a full revision: name a tree revision or a full commit id, never a branch, tag or lane",
            source.revision
        ));
    }
    for (field, path) in [("context", context), ("file", file)] {
        if !is_inside_source(path) {
            return Some(format!("{field} '{path}' must be a path inside the source"));
        }
    }
    if let Some(key) = build_args
        .iter()
        .find_map(|(key, value)| value.contains("((secret.").then_some(key))
    {
        return Some(format!(
            "build arg {key} names a vault path; a secret never reaches a build arg"
        ));
    }
    if destination.trim().is_empty() {
        return Some("destination cannot be empty".to_string());
    }
    None
}

/// Configuration for a single step in ParallelContainerRun
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ContainerRunConfig {
    /// Unique label for this step; used as the blackboard key for its output
    pub name: String,

    /// Container image reference (RegistryImage or StandardRuntime alias)
    pub image: String,

    /// Shell command or argv to execute inside the container
    pub command: Vec<String>,

    /// Environment variables (Handlebars templates evaluated against the blackboard)
    #[serde(default)]
    pub env: HashMap<String, String>,

    /// Working directory inside the container (default: /workspace)
    #[serde(default)]
    pub workdir: Option<String>,

    /// Volume mounts — accessed via the NFS Server Gateway
    #[serde(default)]
    pub volumes: Vec<ContainerVolumeMount>,

    /// CPU, memory, and timeout resource limits
    #[serde(default)]
    pub resources: Option<ContainerResources>,

    /// Secret-backend path for registry credentials (e.g. "secret:cicd/docker-registry")
    #[serde(default)]
    pub registry_credentials: Option<String>,

    /// When true the command is joined with spaces and executed via `sh -c`
    #[serde(default)]
    pub shell: bool,

    /// If true, the step's root filesystem is mounted read-only, as a
    /// ContainerRun state's `read_only_root_filesystem`.
    // ADR-087 D5.
    #[serde(default)]
    pub read_only_root_filesystem: bool,

    /// User the step's process runs as, e.g. "65534:65534", as a
    /// ContainerRun state's `run_as_user`.
    // ADR-087 D5.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_as_user: Option<String>,

    // AEGIS ADR-169 D1.
    /// What the step's container may reach through the network layer:
    /// narrows the workflow's `spec.network`, never widens it. Absent: the
    /// workflow's, or nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<crate::domain::network_policy::NetworkPolicy>,

    // AEGIS ADR-050, Update of 2026-12-21, E7.
    /// The step's dependency cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<StepCache>,

    /// The step's run artifacts (E8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<StepArtifacts>,
}

/// Aggregation strategy for a ParallelContainerRun state
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ParallelCompletionStrategy {
    /// All steps must exit with code 0 — any non-zero exit causes the state to fail
    AllSucceed,
    /// At least one step must exit with code 0 — all-failed causes the state to fail
    AnySucceed,
    /// Always succeeds as a state; individual step failures are reflected in output
    BestEffort,
}

/// Execution mode for a subworkflow invocation
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubworkflowMode {
    /// Parent waits for child workflow to complete before continuing
    Blocking,
    /// Parent continues immediately; child runs independently
    FireAndForget,
}

/// State kind determines how the state is executed
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "PascalCase")]
pub enum StateKind {
    /// Execute an agent
    Agent {
        /// Agent identifier (name or ID)
        agent: String,

        /// Input template (Handlebars syntax)
        input: String,

        /// Optional per-state intent template (Handlebars). When present, rendered
        /// against the blackboard and forwarded as the natural-language steering for
        /// the agent. Falls back to the workflow-level intent when absent. ADR-092.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        intent: Option<String>,

        /// Optional isolation override
        #[serde(default)]
        isolation: Option<IsolationMode>,

        /// Judge agents that validate each iteration output (ADR-016 / ADR-017)
        #[serde(default)]
        judges: Vec<JudgeConfig>,

        /// Maximum iterations for the 100monkeys inner refinement loop
        /// (overrides global default of 10)
        #[serde(default)]
        max_iterations: Option<u32>,

        /// Optional judge agent ID used as a **pre-execution** semantic tool validator
        /// (ADR-049 Pillar 1). This runs before tool calls are executed to validate the
        /// proposed tool usage and is distinct from `judges`, which evaluate iteration
        /// outputs after execution in the inner refinement loop.
        #[serde(default)]
        pre_execution_validator: Option<String>,

        /// Optional egress handler fired after this state completes (ADR-103).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_handler: Option<crate::domain::output_handler::OutputHandlerConfig>,
    },

    /// A shell command, which no workflow runs (security-audits/019). The
    /// parse refuses it with [`SYSTEM_STATE_REFUSAL`]; a workflow stored
    /// before that still reads, and its state fails when reached.
    System {
        /// Shell command, never run
        command: String,

        /// Environment variables (supports templates)
        #[serde(default)]
        env: HashMap<String, String>,

        /// Working directory
        #[serde(default)]
        workdir: Option<String>,
    },

    /// One of the workflow's own deterministic operations, run by the state
    /// machine itself with no model in the loop (AEGIS ADR-142 A1).
    ///
    /// `action` is fixed when the manifest is parsed; `args` are templates
    /// rendered against the blackboard when the state runs.
    Action {
        /// Which operation this state performs.
        action: ActionName,

        /// The operation's arguments (Handlebars templates), checked against
        /// the action's declared arguments at parse.
        #[serde(default)]
        args: HashMap<String, String>,

        /// How this state's call is approved, on an action that touches the
        /// world (AEGIS ADR-164, Update of 2026-12-16, item 3); `None` asks.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approval: Option<StepApproval>,
    },

    /// Pause for human input
    Human {
        /// Prompt shown to human
        prompt: String,

        /// Default response if timeout
        #[serde(default)]
        default_response: Option<String>,
    },

    /// Execute multiple agents in parallel
    ParallelAgents {
        /// List of agents to execute
        agents: Vec<ParallelAgentConfig>,

        /// Consensus configuration
        consensus: ConsensusConfig,

        /// External judge agents for validating the combined parallel output (ADR-016)
        /// These must be distinct from the workers in `agents` (agents cannot judge themselves)
        #[serde(default)]
        judges_for_parallel: Vec<JudgeConfig>,

        /// Optional egress handler fired after this state completes (ADR-103).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_handler: Option<crate::domain::output_handler::OutputHandlerConfig>,
    },

    /// Execute a deterministic command in an isolated container without an LLM loop (ADR-050)
    ///
    /// Suitable for CI/CD steps such as `cargo build`, `docker push`, `npm test`.
    /// No bootstrap.py is injected; no AEGIS_ORCHESTRATOR_URL is set.
    /// Volumes are accessed via the NFS Server Gateway (ADR-036).
    ContainerRun {
        /// Human-readable label for this step (used in events and Synapse UI)
        name: String,

        /// Container image reference — RegistryImage or StandardRuntime alias
        /// (e.g., "rust:1.75-alpine", "ghcr.io/myorg/builder:v2")
        image: String,

        /// Image pull policy (default: IfNotPresent)
        #[serde(default)]
        image_pull_policy: Option<ImagePullPolicy>,

        /// Argv to execute inside the container
        command: Vec<String>,

        /// Environment variables (Handlebars templates evaluated against the blackboard)
        #[serde(default)]
        env: HashMap<String, String>,

        /// Working directory inside the container (default: /workspace)
        #[serde(default)]
        workdir: Option<String>,

        /// Volume mounts — accessed via the NFS Server Gateway (ADR-036)
        #[serde(default)]
        volumes: Vec<ContainerVolumeMount>,

        /// CPU, memory, and timeout resource limits
        #[serde(default)]
        resources: Option<ContainerResources>,

        /// Secret-backend path for private registry credentials (ADR-034, ADR-045)
        #[serde(default)]
        registry_credentials: Option<String>,

        /// Retry configuration (overrides Temporal activity default)
        #[serde(default)]
        retry: Option<RetryConfig>,

        /// When true the command entries are joined and passed to `sh -c`
        #[serde(default)]
        shell: bool,

        /// If true, the container's root filesystem is mounted read-only (ADR-087 D5).
        #[serde(default)]
        read_only_root_filesystem: bool,

        /// User the container process runs as, e.g. "65534:65534" (ADR-087 D5).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_as_user: Option<String>,

        /// What the state's container may reach through the network layer
        /// (AEGIS ADR-169 D1): narrows the workflow's `spec.network`, never
        /// widens it. Absent: the workflow's, or nothing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        network: Option<Box<crate::domain::network_policy::NetworkPolicy>>,

        /// Optional egress handler fired after this state completes (ADR-103).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_handler: Option<crate::domain::output_handler::OutputHandlerConfig>,

        /// The workspace's own runner the step is for. Absent: our servers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        runner: Option<Box<crate::domain::runner_choice::RunnerChoice>>,
    },

    /// Execute multiple container steps concurrently within a single workflow state (ADR-050)
    ///
    /// Results are aggregated according to `completion`. Each step's output is
    /// stored on the blackboard under `STATE_NAME.output.<step_name>`.
    ParallelContainerRun {
        /// Ordered list of container steps to run concurrently
        steps: Vec<ContainerRunConfig>,

        /// How to aggregate the individual step results into a state outcome
        completion: ParallelCompletionStrategy,

        /// How many steps run at once, started in their order (AEGIS ADR-050,
        /// Update of 2026-12-19, E6). Absent: all of them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_parallel: Option<u32>,

        /// The one step with a matrix that `steps` are the cells of, as it was
        /// written. Absent: the steps were written themselves.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        matrix: Option<Box<crate::domain::matrix::MatrixStep>>,

        /// The workspace's own runner every step is for. Absent: our servers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        runner: Option<Box<crate::domain::runner_choice::RunnerChoice>>,
    },

    /// Build a container image from a source at a full revision (AEGIS
    /// ADR-162 D1, Update of 2026-12-19). The state writes the image's
    /// reference by digest to `<STATE>.output.image`.
    #[serde(rename = "image.build")]
    ImageBuild {
        /// A label for the run's record.
        name: String,
        /// The source, at a full revision.
        source: ImageBuildSource,
        /// The build context, a path inside the source.
        context: String,
        /// The build file, a path inside the source.
        file: String,
        /// The build file's stage, if not its last.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        /// The target platforms, e.g. `linux/amd64`.
        #[serde(default)]
        platforms: Vec<String>,
        /// Build arguments (templates); none may name a vault path (D3).
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        build_args: BTreeMap<String, String>,
        /// The repository in the tenant's registry binding.
        destination: String,
        /// What the build may fetch through the network layer (AEGIS
        /// ADR-169 D1): its whole egress. Absent: none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        network: Option<Box<crate::domain::network_policy::NetworkPolicy>>,
    },

    /// Invoke another workflow as a child execution (ADR-065)
    ///
    /// In `Blocking` mode the parent waits for the child to complete and writes
    /// the child result to `parent.blackboard[result_key]`. In `FireAndForget`
    /// mode the parent continues immediately and `result_key` must be `None`.
    Subworkflow {
        /// The workflow to invoke (name or UUID)
        workflow_id: String,

        /// Execution mode: blocking (wait) or fire-and-forget (continue)
        mode: SubworkflowMode,

        /// Blackboard key where child result is stored (required for blocking, forbidden for fire-and-forget)
        #[serde(default)]
        result_key: Option<String>,

        /// Optional input template (Handlebars) evaluated against the parent blackboard
        #[serde(default)]
        input: Option<String>,
    },
}

impl StateKind {
    /// The step with a matrix that this state was written as, if it was.
    pub fn matrix(&self) -> Option<&crate::domain::matrix::MatrixStep> {
        match self {
            Self::ParallelContainerRun { matrix, .. } => matrix.as_deref(),
            _ => None,
        }
    }
}

/// Why a `kind: System` state is refused: it ran its command with `sh -c`
/// inside the orchestrator (security-audits/019). The parse, the
/// orchestrator's `ExecuteSystemCommand` and the Temporal worker answer it.
pub const SYSTEM_STATE_REFUSAL: &str = "kind: System is not supported: a workflow runs a command in a container. Write kind: ContainerRun with an image and a command, or kind: Action for the workflow's own operations.";

// The closed set of actions (AEGIS ADR-142 A2): each is declared once, with
// its arguments, what it needs and whether it touches the world. A later action
// joins by a record that writes its row here.

/// The name of an `Action` state's operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionName {
    /// Writes each rendered argument onto the blackboard under its key.
    UpdateBlackboard,
    /// The diff of the run's repository.
    RepositoryDiff,
    /// Commits the run's repository with the argument `message`.
    RepositoryCommit,
    /// Lands the run's commit on its repository's branch; gated.
    RepositoryLand,
    /// Generates images from the argument `prompt` with one of the node's
    /// image generation models and writes each as a file into the run's
    /// workspace volume (AEGIS ADR-143 I5).
    ImageGenerate,
    /// The diff of the run's Carbon Forge tree against the revision it was
    /// materialized from (AEGIS ADR-147 C3).
    TreeDiff,
    /// Writes the run's tree, with the argument `message` as its intent, to
    /// a lane of the run's own (AEGIS ADR-147 C5); lands nothing.
    TreeWrite,
    /// Reads Carbon Forge's drift report of the run's lane on its tree
    /// (`symbols.drift`, Carbon Forge ADR-0207): advice for the person at
    /// the landing's gate, never a refusal of it (AEGIS ADR-147 Update
    /// `drift-report-at-the-gate-2026-10-23`); touches nothing.
    DriftReport,
    /// Lands the run's lane as one changeset, with the argument `message`
    /// as its intent; gated (AEGIS ADR-147 C5).
    TreeLand,
    /// Cuts a snapshot of the run's tree's workspace and names it with the
    /// argument `cut`, else `forge-<execution id>` (AEGIS ADR-149 C1).
    TreeCut,
    /// Renders the cut `cut` of the run's tree into its git archive and tags
    /// it (AEGIS ADR-149 C2).
    ArchiveRender,
    /// Queues the push of the run's tree's git archive to its remote; gated
    /// (AEGIS ADR-149 C2).
    ArchivePush,
    /// Waits for the deploy runs on the remote of the pushed cut `cut` to
    /// conclude and for each workflow the push should run to have one, up to
    /// `timeout_seconds`, answering `no_run` when none appeared within
    /// `no_run_grace_seconds` and none is missing (AEGIS ADR-149 C2).
    ArchiveDeployWait,
    /// Raises an alert in the run's tree's workspace with `alerts.raise`
    /// (Carbon Forge ADR-0228 D2, D5): from `source`, at `severity`, with
    /// `subject` and `dedupe_key`, and optionally `link` and `details`.
    AlertRaise,
    /// Resolves the run's tree's workspace's open alert of `source` and
    /// `dedupe_key` with `alerts.resolve` (Carbon Forge ADR-0228 D1).
    AlertResolve,
    /// Tells the run's workspace that the alert source `source` is alive,
    /// with `alerts.heartbeat` (AEGIS ADR-147 Update
    /// `run-without-a-tree-2026-12-31`, W6).
    AlertHeartbeat,
    /// Plans the HostState named by the argument `name` over its target:
    /// each edge reports what it would change, and changes nothing (AEGIS
    /// ADR-157 D4).
    HostStatePlan,
    /// Applies the HostState named by the argument `name`: each target edge,
    /// one at a time, converges to it; gated (AEGIS ADR-157 D4). With
    /// `path`, the HostState file of the run's tree is first registered as
    /// its next version, and exactly that version is applied (AEGIS ADR-157
    /// Update `host-state-from-the-cut-2026-12-22`).
    HostStateApply,
    /// Runs the tool `tool` with `args` on the edges `target` names under
    /// `security_context`, sequentially or in parallel (`mode`); gated
    /// (AEGIS ADR-157 D4).
    EdgeFleetInvoke,
    /// Installs the daemon release at `url` (https, its SHA-256 `sha256`) on
    /// every host `target` names, one at a time, each by a hub that is not
    /// the daemon being replaced; stops at the first failure; gated (AEGIS
    /// ADR-157 D10).
    EdgeDaemonRelease,
    /// Waits for `url` to answer `expect_status` (default 200), trying
    /// `attempts` times `interval_secs` apart: a rollout's health gate
    /// (AEGIS ADR-157 D4); touches nothing.
    HttpCheck,
    /// Calls `tool`, a remote server's `<server>.<tool>` (Cloudflare, GitHub,
    /// Carbon Forge…), with `args` (a JSON object), as the run's person and
    /// with the credential the run's own `contexts` chose for that server
    /// (AEGIS ADR-157 D11). A tool the configuration gates waits at the
    /// approval gate as that person.
    ToolCall,
    /// Plans a registered `ProviderState` (`name`) at its provider: reads
    /// and compares each object, changing nothing (AEGIS ADR-157 D11).
    ProviderStatePlan,
    /// Applies a registered `ProviderState` (`name`): writes only each
    /// object's difference, stopping at the first that fails; waits at the
    /// approval gate as the run's person (AEGIS ADR-157 D11).
    ProviderStateApply,
    /// Registers the agent manifest `manifest` in the run's tenant, as the
    /// run's person, through `aegis.agent.create`'s own path; waits at the
    /// approval gate as that tool (AEGIS ADR-142, Update of 2026-12-16).
    AgentCreate,
    /// Judges the workflow manifest of `request`, `aegis.workflow.create`'s
    /// arguments as one JSON object, and registers it in the run's tenant
    /// when its judges pass it: the step of the run that tool starts.
    WorkflowCreate,
}

/// Where `image_generate` writes its files when a state names no `path`.
pub const IMAGE_GENERATE_DEFAULT_PATH: &str = "generated/";

/// The arguments an action takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionArguments {
    /// Any keys (each one a blackboard key).
    Any,
    /// Exactly these keys, each of them required.
    Required(&'static [&'static str]),
    /// These keys only: the `required` ones must be given, the `optional`
    /// ones may be.
    Declared {
        required: &'static [&'static str],
        optional: &'static [&'static str],
    },
}

/// What an action needs from the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionNeed {
    /// Nothing beyond the blackboard.
    Nothing,
    /// The run's repository (`spec.repositories` at least 1).
    RunRepository,
    /// An alias with the capability `image_generation` on the node. The
    /// manifest cannot say whether the node has one, so a workflow's
    /// registration on the node checks it, never the parse.
    ImageGenerationModel,
    /// The run's Carbon Forge tree, named at its start by `trees` (AEGIS
    /// ADR-147 C2). The manifest cannot say what a run names, so a run
    /// holding none is refused by the step, never the parse.
    RunTree,
    /// The run's Carbon Forge tree named by `trees`, never materialized: a
    /// workflow whose every state is an Action needing only this binds the
    /// tree with no volume (AEGIS ADR-149 C2).
    RunTreeRef,
}

impl ActionName {
    /// Every action, in the order the refusal lists them.
    pub const ALL: [ActionName; 26] = [
        ActionName::UpdateBlackboard,
        ActionName::RepositoryDiff,
        ActionName::RepositoryCommit,
        ActionName::RepositoryLand,
        ActionName::ImageGenerate,
        ActionName::TreeDiff,
        ActionName::TreeWrite,
        ActionName::DriftReport,
        ActionName::TreeLand,
        ActionName::TreeCut,
        ActionName::ArchiveRender,
        ActionName::ArchivePush,
        ActionName::ArchiveDeployWait,
        ActionName::AlertRaise,
        ActionName::AlertResolve,
        ActionName::AlertHeartbeat,
        ActionName::HostStatePlan,
        ActionName::HostStateApply,
        ActionName::EdgeFleetInvoke,
        ActionName::EdgeDaemonRelease,
        ActionName::HttpCheck,
        ActionName::ToolCall,
        ActionName::ProviderStatePlan,
        ActionName::ProviderStateApply,
        ActionName::AgentCreate,
        ActionName::WorkflowCreate,
    ];

    /// The literal a manifest writes.
    pub fn as_str(&self) -> &'static str {
        match self {
            ActionName::UpdateBlackboard => "update_blackboard",
            ActionName::RepositoryDiff => "repository_diff",
            ActionName::RepositoryCommit => "repository_commit",
            ActionName::RepositoryLand => "repository_land",
            ActionName::ImageGenerate => "image_generate",
            ActionName::TreeDiff => "tree_diff",
            ActionName::TreeWrite => "tree_write",
            ActionName::DriftReport => "drift_report",
            ActionName::TreeLand => "tree_land",
            ActionName::TreeCut => "tree_cut",
            ActionName::ArchiveRender => "archive_render",
            ActionName::ArchivePush => "archive_push",
            ActionName::ArchiveDeployWait => "archive_deploy_wait",
            ActionName::AlertRaise => "alert_raise",
            ActionName::AlertResolve => "alert_resolve",
            ActionName::AlertHeartbeat => "alert_heartbeat",
            ActionName::HostStatePlan => "host_state_plan",
            ActionName::HostStateApply => "host_state_apply",
            ActionName::EdgeFleetInvoke => "edge_fleet_invoke",
            ActionName::EdgeDaemonRelease => "edge_daemon_release",
            ActionName::HttpCheck => "http_check",
            ActionName::ToolCall => "tool_call",
            ActionName::ProviderStatePlan => "provider_state_plan",
            ActionName::ProviderStateApply => "provider_state_apply",
            ActionName::AgentCreate => "agent_create",
            ActionName::WorkflowCreate => "workflow_create",
        }
    }

    /// The action a manifest's literal names, or the sentence refusing it.
    pub fn from_literal(name: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|action| action.as_str() == name)
            .ok_or_else(|| {
                let names: Vec<&str> = Self::ALL.iter().map(ActionName::as_str).collect();
                format!(
                    "unknown action '{name}'; the actions are {}",
                    names.join(", ")
                )
            })
    }

    /// The arguments this action takes.
    pub fn arguments(&self) -> ActionArguments {
        match self {
            ActionName::UpdateBlackboard => ActionArguments::Any,
            ActionName::RepositoryDiff
            | ActionName::RepositoryLand
            | ActionName::TreeDiff
            | ActionName::DriftReport => ActionArguments::Required(&[]),
            ActionName::RepositoryCommit | ActionName::TreeWrite | ActionName::TreeLand => {
                ActionArguments::Required(&["message"])
            }
            ActionName::ImageGenerate => ActionArguments::Declared {
                required: &["prompt"],
                optional: &["alias", "size", "count", "path"],
            },
            ActionName::TreeCut => ActionArguments::Declared {
                required: &[],
                optional: &["cut"],
            },
            ActionName::ArchiveRender => ActionArguments::Declared {
                required: &["cut"],
                optional: &[],
            },
            ActionName::ArchivePush => ActionArguments::Declared {
                required: &[],
                optional: &[],
            },
            ActionName::ArchiveDeployWait => ActionArguments::Declared {
                required: &["cut"],
                optional: &["timeout_seconds", "no_run_grace_seconds"],
            },
            ActionName::AlertRaise => ActionArguments::Declared {
                required: &["source", "severity", "subject", "dedupe_key"],
                optional: &["link", "details"],
            },
            ActionName::AlertResolve => ActionArguments::Required(&["source", "dedupe_key"]),
            ActionName::AlertHeartbeat => ActionArguments::Required(&["source"]),
            ActionName::HostStatePlan => ActionArguments::Required(&["name"]),
            // `vars`, a JSON object of strings, is set on the state as its next
            // version before the apply: a deploy of a new image tag. `path`
            // names the HostState file of the run's tree the apply registers
            // first (AEGIS ADR-157 Update `host-state-from-the-cut-2026-12-22`).
            ActionName::HostStateApply => ActionArguments::Declared {
                required: &["name"],
                optional: &["vars", "path"],
            },
            ActionName::EdgeFleetInvoke => ActionArguments::Declared {
                required: &["target", "tool"],
                optional: &["args", "security_context", "mode"],
            },
            ActionName::EdgeDaemonRelease => ActionArguments::Declared {
                required: &["target", "url", "sha256"],
                optional: &[],
            },
            ActionName::HttpCheck => ActionArguments::Declared {
                required: &["url"],
                optional: &["expect_status", "attempts", "interval_secs"],
            },
            ActionName::ToolCall => ActionArguments::Declared {
                required: &["tool"],
                optional: &["args"],
            },
            // `connection` names the App's connection of a provider that takes
            // one; what the run chose does not stand for it.
            ActionName::ProviderStatePlan | ActionName::ProviderStateApply => {
                ActionArguments::Declared {
                    required: &["name"],
                    optional: &["connection"],
                }
            }
            ActionName::AgentCreate => ActionArguments::Required(&["manifest"]),
            ActionName::WorkflowCreate => ActionArguments::Required(&["request"]),
        }
    }

    /// What this action needs from the run.
    pub fn needs(&self) -> ActionNeed {
        match self {
            ActionName::UpdateBlackboard => ActionNeed::Nothing,
            ActionName::RepositoryDiff
            | ActionName::RepositoryCommit
            | ActionName::RepositoryLand => ActionNeed::RunRepository,
            ActionName::ImageGenerate => ActionNeed::ImageGenerationModel,
            ActionName::TreeDiff | ActionName::TreeWrite | ActionName::TreeLand => {
                ActionNeed::RunTree
            }
            ActionName::DriftReport
            | ActionName::TreeCut
            | ActionName::ArchiveRender
            | ActionName::ArchivePush
            | ActionName::ArchiveDeployWait
            | ActionName::AlertRaise
            | ActionName::AlertResolve
            | ActionName::AlertHeartbeat => ActionNeed::RunTreeRef,
            ActionName::HostStatePlan
            | ActionName::HostStateApply
            | ActionName::EdgeFleetInvoke
            | ActionName::EdgeDaemonRelease
            | ActionName::HttpCheck
            | ActionName::ToolCall
            | ActionName::ProviderStatePlan
            | ActionName::ProviderStateApply
            | ActionName::AgentCreate
            | ActionName::WorkflowCreate => ActionNeed::Nothing,
        }
    }

    /// Whether a state of this action with `args` needs its run's tree
    /// materialized: an action needing the tree's files, or a
    /// `host_state_apply` naming its HostState file by `path` (AEGIS ADR-157
    /// Update `host-state-from-the-cut-2026-12-22`, H1).
    pub fn needs_tree_files(&self, args: &HashMap<String, String>) -> bool {
        // An edge_fleet_invoke of host.checkout sends files of the run's tree
        // (AEGIS ADR-157 D4, zaru ITEM-729 v14).
        let tool = args.get("tool").map(|tool| tool.trim());
        let checkout = tool == Some(crate::domain::run_tree::HOST_CHECKOUT_TOOL);
        self.needs() == ActionNeed::RunTree
            || (*self == ActionName::HostStateApply && args.contains_key("path"))
            || (*self == ActionName::EdgeFleetInvoke && checkout)
    }

    /// The tool this action waits at the approval gate as, when it is one
    /// fixed tool; `None` for an action that touches nothing, and for
    /// `tool_call`, whose tool its `tool` argument names.
    pub fn gate_tool(&self) -> Option<&'static str> {
        match self {
            ActionName::RepositoryLand => Some("aegis.git.land"),
            ActionName::TreeLand => Some("aegis.tree.land"),
            ActionName::ArchivePush => Some("aegis.archive.push"),
            ActionName::HostStateApply => Some("aegis.host_state.apply"),
            ActionName::EdgeFleetInvoke => Some("aegis.edge.fleet.invoke"),
            ActionName::EdgeDaemonRelease => Some("aegis.edge.daemon.release"),
            ActionName::ProviderStateApply => Some("aegis.provider_state.apply"),
            _ => None,
        }
    }

    /// Whether this action touches the world, and so waits at the approval
    /// gate.
    pub fn touches_the_world(&self) -> bool {
        matches!(
            self,
            ActionName::RepositoryLand
                | ActionName::TreeLand
                | ActionName::ArchivePush
                | ActionName::HostStateApply
                | ActionName::EdgeFleetInvoke
                | ActionName::EdgeDaemonRelease
                | ActionName::ToolCall
                | ActionName::ProviderStateApply
                | ActionName::AgentCreate
        )
    }

    /// Checks a state's `args` against the declared arguments: an argument
    /// the action does not declare, or a required one missing, is refused
    /// with its sentence.
    pub fn check_args(&self, args: &HashMap<String, String>) -> Result<(), String> {
        let (required, optional): (&[&str], &[&str]) = match self.arguments() {
            ActionArguments::Any => return Ok(()),
            ActionArguments::Required(required) => (required, &[]),
            ActionArguments::Declared { required, optional } => (required, optional),
        };
        let declared: Vec<&str> = required.iter().chain(optional).copied().collect();
        let mut keys: Vec<&String> = args.keys().collect();
        keys.sort();
        if let Some(key) = keys.into_iter().find(|k| !declared.contains(&k.as_str())) {
            let takes = if declared.is_empty() {
                "no arguments".to_string()
            } else {
                declared.join(", ")
            };
            return Err(format!(
                "action '{}' takes {takes}; '{key}' is not one",
                self.as_str()
            ));
        }
        if let Some(missing) = required.iter().find(|d| !args.contains_key(**d)) {
            return Err(format!(
                "action '{}' needs the argument '{missing}'",
                self.as_str()
            ));
        }
        Ok(())
    }
}

impl std::fmt::Display for ActionName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Isolation mode for agent execution
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum IsolationMode {
    /// Inherit from node configuration
    #[default]
    Inherit,
    /// Force Firecracker micro-VM
    Firecracker,
    /// Force Docker container
    Docker,
    /// No isolation (dangerous, for debugging only)
    Process,
}

/// Configuration for a single judge agent (ADR-016, ADR-017, ADR-049)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JudgeConfig {
    /// Agent identifier for this judge
    pub agent_id: String,

    /// Optional Handlebars input template (overrides default judge prompt)
    #[serde(default)]
    pub input_template: Option<String>,

    /// Consensus weight for this judge (default: 1.0)
    #[serde(default = "default_weight")]
    pub weight: f64,
}

/// Configuration for a single agent in parallel execution
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParallelAgentConfig {
    /// Agent identifier
    pub agent: String,

    /// Input template
    pub input: String,

    /// Weight for consensus (default: 1.0)
    #[serde(default = "default_weight")]
    pub weight: f64,

    /// Timeout in seconds for this agent execution (default: 60)
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,

    /// Poll interval in milliseconds (default: 500)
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

/// Consensus strategy for parallel agents
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsensusConfig {
    /// Consensus strategy
    pub strategy: ConsensusStrategy,

    /// Minimum score threshold (for score-based strategies)
    #[serde(default)]
    pub threshold: Option<f64>,

    /// Minimum agreement confidence (0.0-1.0)
    /// Renamed from 'agreement' for clarity
    #[serde(default, alias = "agreement")]
    pub min_agreement_confidence: Option<f64>,

    /// For BestOfN strategy
    #[serde(default)]
    pub n: Option<usize>,

    /// Minimum number of judges that must succeed (default: 1)
    #[serde(default = "default_min_judges")]
    pub min_judges_required: usize,

    /// Confidence weighting factors for consensus calculation
    #[serde(default)]
    pub confidence_weighting: Option<ConfidenceWeighting>,
}

fn default_min_judges() -> usize {
    1
}

/// Weights for combining agreement and self-confidence in consensus
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConfidenceWeighting {
    /// Weight for agreement among judges (default: 0.7)
    #[serde(default = "default_agreement_factor")]
    pub agreement_factor: f64,

    /// Weight for judges' self-confidence (default: 0.3)
    #[serde(default = "default_self_confidence_factor")]
    pub self_confidence_factor: f64,
}

impl Default for ConfidenceWeighting {
    fn default() -> Self {
        Self {
            agreement_factor: 0.7,
            self_confidence_factor: 0.3,
        }
    }
}

impl ConfidenceWeighting {
    /// Validate that weights sum to approximately 1.0
    pub fn validate(&self) -> Result<(), String> {
        let sum = self.agreement_factor + self.self_confidence_factor;
        if (sum - 1.0).abs() > 0.01 {
            return Err(format!(
                "Confidence weights must sum to 1.0, got {:.2} (agreement) + {:.2} (self-confidence) = {:.2}",
                self.agreement_factor, self.self_confidence_factor, sum
            ));
        }
        if self.agreement_factor < 0.0 || self.agreement_factor > 1.0 {
            return Err(format!(
                "Agreement factor must be between 0.0 and 1.0, got {}",
                self.agreement_factor
            ));
        }
        if self.self_confidence_factor < 0.0 || self.self_confidence_factor > 1.0 {
            return Err(format!(
                "Self-confidence factor must be between 0.0 and 1.0, got {}",
                self.self_confidence_factor
            ));
        }
        Ok(())
    }
}

fn default_agreement_factor() -> f64 {
    0.7
}

fn default_self_confidence_factor() -> f64 {
    0.3
}

/// Consensus strategy for aggregating parallel agent results
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConsensusStrategy {
    /// Weighted average of scores
    WeightedAverage,
    /// Simple majority vote
    Majority,
    /// All agents must agree
    Unanimous,
    /// Take best N results
    BestOfN,
}

// ============================================================================
// Value Objects: Transitions
// ============================================================================

/// Transition rule from one state to another
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransitionRule {
    /// Condition to evaluate
    pub condition: TransitionCondition,

    /// Target state name
    pub target: StateName,

    /// Optional feedback message (available as {{state.feedback}})
    #[serde(default)]
    pub feedback: Option<String>,
}

/// Condition types for state transitions
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "condition", rename_all = "snake_case")]
pub enum TransitionCondition {
    /// Always transition (unconditional)
    Always,

    /// Transition if state succeeded
    OnSuccess,

    /// Transition if state failed
    OnFailure,

    /// System state exit code is 0
    ExitCodeZero,

    /// System state exit code is non-zero
    ExitCodeNonZero,

    /// System state exit code equals specific value
    ExitCode { value: i32 },

    /// Validation score above threshold
    ScoreAbove { threshold: f64 },

    /// Validation score below threshold
    ScoreBelow { threshold: f64 },

    /// Validation score between min and max
    ScoreBetween { min: f64, max: f64 },

    /// Confidence above threshold
    ConfidenceAbove { threshold: f64 },

    /// Both validation score AND confidence are above the same threshold (ADR-049)
    ScoreAndConfidenceAbove { threshold: f64 },

    /// Consensus reached (for ParallelAgents)
    Consensus { threshold: f64, agreement: f64 },

    /// All parallel agents approved
    AllApproved,

    /// Any parallel agent rejected
    AnyRejected,

    /// Human input equals specific value
    InputEquals { value: String },

    /// Human input equals "yes"
    InputEqualsYes,

    /// Human input equals "no"
    InputEqualsNo,

    /// Custom boolean expression (Handlebars)
    Custom { expression: String },
}

// ============================================================================
// Value Objects: Blackboard (Boundary Object)
// ============================================================================

/// Blackboard: Boundary object for workflow execution context.
///
/// The live execution context is owned by the TypeScript `aegis_workflow` Temporal worker
/// and persisted by Temporal's event-sourcing. Rust interacts with the blackboard at two
/// boundary points only — it never mutates the blackboard during execution.
///
/// - **Input (seed):** `StartWorkflowExecutionRequest.blackboard` supplies initial key-value
///   context (e.g. `judges`, `validation_threshold`) before the TypeScript worker starts.
///   Values are forwarded in the `StartWorkflowExecution` Temporal payload and accessible
///   inside the worker via Handlebars templates: `{{blackboard.key}}`.
///
/// - **Output (capture):** `TemporalEventListener` reads the `final_blackboard` from
///   `WorkflowExecutionCompleted` events and stores it on `WorkflowExecution` in PostgreSQL
///   for audit and Cortex learning.
///
/// Its serde form is its flat map (`transparent`): the form the store keeps
/// and [`Blackboard::from_json`] reads. The struct's own form,
/// `{"data": map}`, was stored until migration 088, nesting a blackboard one
/// level deeper at every save of a loaded execution.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Blackboard {
    data: HashMap<String, serde_json::Value>,
}

impl Blackboard {
    pub fn new() -> Self {
        Self {
            data: HashMap::new(),
        }
    }

    /// Get a value from the blackboard
    pub fn get(&self, key: &str) -> Option<&serde_json::Value> {
        self.data.get(key)
    }

    /// Set a value in the blackboard
    pub fn set(&mut self, key: impl Into<String>, value: serde_json::Value) {
        self.data.insert(key.into(), value);
    }

    /// Remove a value from the blackboard
    pub fn remove(&mut self, key: &str) -> Option<serde_json::Value> {
        self.data.remove(key)
    }

    /// Check if a key exists
    pub fn contains_key(&self, key: &str) -> bool {
        self.data.contains_key(key)
    }

    /// Get all data as a reference
    pub fn data(&self) -> &HashMap<String, serde_json::Value> {
        &self.data
    }

    /// Clear all data
    pub fn clear(&mut self) {
        self.data.clear();
    }

    /// Merge another blackboard into this one
    pub fn merge(&mut self, other: &Blackboard) {
        for (key, value) in &other.data {
            self.data.insert(key.clone(), value.clone());
        }
    }

    /// Reconstruct blackboard from JSONB (for persistence)
    pub fn from_json(json: &serde_json::Value) -> anyhow::Result<Self> {
        match json {
            serde_json::Value::Object(obj) => {
                let mut data = HashMap::new();
                for (k, v) in obj {
                    data.insert(k.clone(), v.clone());
                }
                Ok(Self { data })
            }
            _ => Ok(Self::new()),
        }
    }

    /// Serialize blackboard to JSONB (for persistence)
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(&self.data).unwrap_or(serde_json::json!({}))
    }
}

// ============================================================================
// Entities: Workflow Execution State
// ============================================================================

/// Execution instance of a workflow (runtime state)
///
/// This is NOT part of the Workflow aggregate - it's part of the Execution aggregate.
/// Stored here for convenience but belongs to Execution Context.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowExecution {
    /// Unique execution ID
    pub id: ExecutionId,

    /// Workflow being executed
    pub workflow_id: WorkflowId,

    /// Tenant that owns this execution
    #[serde(default)]
    pub tenant_id: TenantId,

    /// Execution status
    pub status: ExecutionStatus,

    /// Current state name: the state most recently entered.
    pub current_state: StateName,

    /// The states entered and not yet exited (AEGIS ADR-015, Update of
    /// 2026-12-19, `needs`, item 9): more than one while the run's branches
    /// run at once, none once the run has ended. Written only by
    /// [`WorkflowExecutionRepository::add_running_state`] and
    /// [`WorkflowExecutionRepository::remove_running_state`], each atomic, and
    /// emptied when the run is saved terminal; a save otherwise keeps it.
    ///
    /// [`WorkflowExecutionRepository::add_running_state`]: crate::domain::repository::WorkflowExecutionRepository::add_running_state
    /// [`WorkflowExecutionRepository::remove_running_state`]: crate::domain::repository::WorkflowExecutionRepository::remove_running_state
    #[serde(default)]
    pub running_states: Vec<StateName>,

    /// The edge host the run was placed on (migration 158), which carries it
    /// to its end: a save sets it once, and none changes or clears it.
    /// `None` for a run on the hosted servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge_id: Option<uuid::Uuid>,

    /// Blackboard state: seeded from `StartWorkflowExecutionRequest` before the Temporal worker
    /// starts; overwritten with the final snapshot captured from `WorkflowExecutionCompleted`.
    pub blackboard: Blackboard,

    /// Input parameters
    pub input: serde_json::Value,

    /// State outputs (state_name -> output_json)
    pub state_outputs: HashMap<StateName, serde_json::Value>,

    /// Final structured output produced by applying the workflow's `output_template`
    /// to the terminal blackboard state. Set on completion.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_output: Option<serde_json::Value>,

    /// Execution started at
    pub started_at: DateTime<Utc>,

    /// Last state transition at
    pub last_transition_at: DateTime<Utc>,

    /// The subject of the person who started this workflow execution, if a
    /// person did: never a service account's. The agents its states run act
    /// for this person (AEGIS ADR-132's Update, G2: a workflow-started run
    /// carries its owner). `None` for a system-started workflow and for a
    /// row written before migration 041.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initiating_user_sub: Option<String>,

    /// What kind of identity started this workflow execution, when a person
    /// did: a tenant user, a consumer or an operator, never a service
    /// account (AEGIS security-audits/015). An agent state the worker starts
    /// is judged as this kind, so a manifest's `aegis-tenant-*` context runs
    /// only for a workflow a tenant user started. `None` for a
    /// system-started workflow and for a row written before migration 097.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initiating_identity_kind: Option<crate::domain::iam::IdentityKind>,

    /// The workload that started the run (AEGIS ADR-164 W9; migration 095):
    /// set only from the attested SEAL session that started it, and carried
    /// to every agent state it runs. Its gated steps wait for a person of the
    /// workspace and pass on no standing allow. `None` for every run a
    /// workload did not start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_initiator: Option<crate::domain::workload_identity_exchange::WorkloadInitiator>,
    /// The scopes of the API key that started it (aa ITEM-417), which
    /// everything it does is held to; empty for a key that holds none. `None`
    /// when a signed-in person, a workload or the platform started it, or
    /// when it was recorded before the column was added.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_scopes: Option<Vec<String>>,

    /// The SEAL envelope that started the run (AEGIS ADR-167 D1; migration
    /// 100): its attested session's id and the envelope's digest. Set only
    /// from the verified envelope of the call that started it; `None` for a
    /// run no envelope started, a child run among them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seal_attestation: Option<crate::domain::seal_session::SealStartAttestation>,

    /// The run whose Subworkflow state started this one (AEGIS ADR-065; aa
    /// ITEM-448; migration 213): written once, when the child is recorded,
    /// and `None` for every other run. A listing does not read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_execution_id: Option<ExecutionId>,

    /// The security context the run started under (AEGIS ADR-169 D2 and
    /// its Update of 2026-12-19; migration 104): every step's network policy
    /// is bounded by it, read from here alone.
    pub security_context_name: String,
}

impl WorkflowExecution {
    pub fn new(
        workflow: &Workflow,
        id: ExecutionId,
        input: serde_json::Value,
        security_context_name: String,
    ) -> Self {
        let initial_state = workflow.spec.initial_state.clone();
        let now = Utc::now();

        Self {
            workload_initiator: None,
            seal_attestation: None,
            key_scopes: None,
            id,
            workflow_id: workflow.id,
            tenant_id: TenantId::default(),
            status: ExecutionStatus::Running,
            current_state: initial_state,
            parent_execution_id: None,
            running_states: Vec::new(),
            edge_id: None,
            blackboard: Blackboard::new(),
            input,
            state_outputs: HashMap::new(),
            final_output: None,
            started_at: now,
            last_transition_at: now,
            initiating_user_sub: None,
            initiating_identity_kind: None,
            security_context_name,
        }
    }

    /// The cut the run was started on, as its workload's token signed it:
    /// never what the run's input says. `None` when no token named one.
    pub fn signed_cut(&self) -> Option<&str> {
        self.workload_initiator.as_ref()?.cut()
    }

    /// Who started the run (aa ITEM-299).
    pub fn started_by(&self) -> crate::domain::workload_identity_exchange::RunStarter {
        Self::starter_recorded(
            self.workload_initiator.as_ref(),
            self.initiating_identity_kind.as_ref(),
            self.initiating_user_sub.as_deref(),
        )
    }

    /// [`Self::started_by`] of what a run records of its start, for a list
    /// that does not hold the run.
    pub fn starter_recorded(
        workload: Option<&crate::domain::workload_identity_exchange::WorkloadInitiator>,
        identity_kind: Option<&crate::domain::iam::IdentityKind>,
        user_sub: Option<&str>,
    ) -> crate::domain::workload_identity_exchange::RunStarter {
        crate::domain::workload_identity_exchange::RunStarter::of_record(
            workload,
            user_sub,
            identity_kind,
        )
    }

    /// The texts of what Carbon Forge dispatched a run with that its origin
    /// tells.
    pub const ORIGIN_TEXTS: [&'static str; 5] = ["run_id", "event", "tree", "lane", "cut"];

    /// How many characters of each of [`Self::ORIGIN_TEXTS`] an origin tells
    /// at most: as many as the longest path of a tree has.
    pub const ORIGIN_TEXT_CHARS: usize = 1_024;

    /// Where the run came from, with only what is known: what Carbon Forge
    /// dispatched it with, else whether a person started it. Nothing else of
    /// the run's input is told.
    pub fn origin(&self) -> serde_json::Value {
        Self::origin_recorded(
            self.input
                .get(crate::domain::execution_token::CARBON_PIPELINE_INPUT_KEY),
            self.initiating_user_sub.is_some(),
        )
    }

    /// [`Self::origin`] of what a run records of its start, for a list that
    /// does not hold the run: `pipeline`, which its input holds of Carbon
    /// Forge, and whether it names a person.
    pub fn origin_recorded(
        pipeline: Option<&serde_json::Value>,
        names_a_person: bool,
    ) -> serde_json::Value {
        let pipeline = pipeline.and_then(serde_json::Value::as_object);
        let kind = match pipeline {
            Some(_) => "carbon_forge",
            None if names_a_person => "person",
            None => "other",
        };
        let mut origin = serde_json::Map::new();
        origin.insert("kind".to_string(), serde_json::json!(kind));
        let Some(pipeline) = pipeline else {
            return serde_json::Value::Object(origin);
        };
        for key in Self::ORIGIN_TEXTS {
            if let Some(text) = pipeline
                .get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|text| !text.is_empty())
            {
                let text: String = text.chars().take(Self::ORIGIN_TEXT_CHARS).collect();
                origin.insert(key.to_string(), serde_json::json!(text));
            }
        }
        if let Some(revision) = pipeline
            .get("revision_id")
            .and_then(serde_json::Value::as_i64)
        {
            origin.insert("revision".to_string(), serde_json::json!(revision));
        }
        serde_json::Value::Object(origin)
    }

    /// Transition to a new state
    pub fn transition_to(&mut self, target: StateName) {
        self.current_state = target;
        self.last_transition_at = Utc::now();
    }

    /// Record output from a state
    pub fn record_state_output(&mut self, state: StateName, output: serde_json::Value) {
        self.state_outputs.insert(state, output);
    }

    /// Get output from a previous state
    pub fn get_state_output(&self, state: &StateName) -> Option<&serde_json::Value> {
        self.state_outputs.get(state)
    }
}

// ============================================================================
// Audit Trail Records
// ============================================================================

/// A single persisted event from a workflow execution — part of the
/// append-only audit trail written by `WorkflowExecutionRepository::append_event`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WorkflowExecutionEventRecord {
    /// Monotonically increasing sequence number within this execution.
    pub sequence: i64,
    /// Discriminant string matching the `WorkflowEvent` variant name
    /// (e.g. `"WorkflowStateEntered"`, `"WorkflowIterationCompleted"`).
    pub event_type: String,
    /// State name if the event is state-scoped (e.g. `WorkflowStateEntered`).
    pub state_name: Option<String>,
    /// Iteration number if the event is iteration-scoped.
    pub iteration_number: Option<u8>,
    /// Full event payload (serialised `WorkflowEvent` variant).
    pub payload: serde_json::Value,
    /// Wall-clock time the event was recorded.
    pub recorded_at: chrono::DateTime<chrono::Utc>,
}

// ============================================================================
// Domain Errors
// ============================================================================

#[derive(Debug, thiserror::Error)]
pub enum WorkflowError {
    #[error("Workflow must have at least one state")]
    NoStates,

    #[error("Initial state '{0}' not found in workflow states")]
    InitialStateNotFound(StateName),

    #[error("Transition target '{target}' not found (from state '{from_state}')")]
    TransitionTargetNotFound {
        from_state: StateName,
        target: StateName,
    },

    #[error("Invalid workflow name: {0}")]
    InvalidWorkflowName(String),

    #[error("state '{0}' has transitions, so it cannot end the run: only a terminal state (transitions: []) may say outcome: failed")]
    FailedOutcomeOnNonTerminalState(StateName),

    #[error("spec.network's peer rule names service '{service}' on ports {ports:?}, which no state declares")]
    UndeclaredPeerService { service: String, ports: Vec<u16> },

    #[error("{owner} is refused: {reason}")]
    InvalidNetwork { owner: String, reason: String },

    #[error("this workflow enters deploy {environments}, and each review may wait {review}; spec.timeout is {timeout}. Set it to longer than {reviews}, with time for the run as well.")]
    ReviewsOutlastRun {
        environments: String,
        review: String,
        timeout: String,
        reviews: String,
    },

    #[error("the concurrency group of {owner} is refused: {reason}")]
    InvalidConcurrencyGroup { owner: String, reason: String },

    #[error("state '{state}' needs '{needed}', which is not a state of this workflow")]
    NeedsUnknownState { state: StateName, needed: StateName },

    #[error("state '{0}' needs itself")]
    NeedsItself(StateName),

    #[error("state '{state}' names '{needed}' more than once in its needs")]
    NeedsRepeated { state: StateName, needed: StateName },

    #[error("state '{0}' is the initial state, so it cannot name needs")]
    NeedsOnInitialState(StateName),

    #[error("the needs of states form a cycle: {0}")]
    NeedsCycle(String),

    #[error("state '{target}' is started by its needs; remove the transition into it from state '{from_state}'")]
    TransitionIntoNeedsState {
        from_state: StateName,
        target: StateName,
    },

    #[error("Invalid state name: {0}")]
    InvalidStateName(String),

    #[error("state '{0}' is named after a key the run sets on its blackboard, so its output would replace it; rename the state (reserved: input, intent, tenant_id, attachments, workflow, blackboard, human, repository)")]
    ReservedStateName(StateName),

    #[error("State '{0}' not found in workflow")]
    StateNotFound(StateName),

    #[error("Workflow execution error: {0}")]
    ExecutionError(String),

    #[error("Invalid API version: expected '100monkeys.ai/v1', got '{0}'")]
    InvalidApiVersion(String),

    #[error("Invalid kind: expected 'Workflow', got '{0}'")]
    InvalidKind(String),

    #[error("Template rendering error: {0}")]
    TemplateError(String),

    #[error("Timeout exceeded for state '{0}'")]
    TimeoutExceeded(StateName),

    #[error(
        "Volume '{volume_name}' referenced in state '{state}' is not declared in spec.storage.shared_volumes"
    )]
    UndeclaredVolume {
        state: StateName,
        volume_name: String,
    },

    #[error("Invalid container state configuration in state '{state}': {detail}")]
    InvalidContainerState { state: StateName, detail: String },

    #[error("Invalid subworkflow state configuration in state '{state}': {detail}")]
    InvalidSubworkflowState { state: StateName, detail: String },

    #[error("Invalid image.build state '{state}': {detail}")]
    InvalidImageBuildState { state: StateName, detail: String },

    #[error("Invalid workflow scope: {0}")]
    InvalidScope(String),

    #[error("action '{action}' works on the run's repository; this workflow declares none")]
    ActionWithoutRepository { action: ActionName },
}

// ============================================================================
// Domain Services (if needed)
// ============================================================================

/// Domain service for workflow validation
pub struct WorkflowValidator;

impl WorkflowValidator {
    /// Validate workflow for circular references (simple cycle detection)
    pub fn check_for_cycles(workflow: &Workflow) -> Result<(), WorkflowError> {
        // Simple DFS to detect cycles
        fn visit(
            current: &StateName,
            workflow: &Workflow,
            visited: &mut HashMap<StateName, bool>,
            rec_stack: &mut HashMap<StateName, bool>,
        ) -> bool {
            visited.insert(current.clone(), true);
            rec_stack.insert(current.clone(), true);

            if let Some(state) = workflow.get_state(current) {
                for transition in &state.transitions {
                    if !visited.get(&transition.target).copied().unwrap_or(false) {
                        if visit(&transition.target, workflow, visited, rec_stack) {
                            return true;
                        }
                    } else if rec_stack.get(&transition.target).copied().unwrap_or(false) {
                        return true; // Cycle detected
                    }
                }
            }

            rec_stack.insert(current.clone(), false);
            false
        }

        let mut visited = HashMap::new();
        let mut rec_stack = HashMap::new();

        if visit(
            &workflow.spec.initial_state,
            workflow,
            &mut visited,
            &mut rec_stack,
        ) {
            return Err(WorkflowError::ExecutionError(
                "Circular reference detected in workflow".to_string(),
            ));
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A blackboard's serde form is its flat map: the form the store keeps
    /// and `from_json` reads, so a save of a loaded blackboard nests nothing
    /// (migration 088).
    #[test]
    fn a_blackboards_serde_form_is_its_flat_map() {
        let mut blackboard = Blackboard::new();
        blackboard.set("START".to_string(), serde_json::json!({"output": "ok"}));
        let json = serde_json::to_value(&blackboard).unwrap();
        assert_eq!(json, serde_json::json!({"START": {"output": "ok"}}));
        assert_eq!(json, blackboard.to_json());
        let back: Blackboard = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(back.to_json(), json);
        assert_eq!(Blackboard::from_json(&json).unwrap().to_json(), json);
    }

    /// The intent pipeline's EXECUTE_CODE runs the code in the image its
    /// WRITE_CODE executor tested it in: for every language, the table's image
    /// is the image the template runtime registry gives the runtime that the
    /// language's executor agent template (`aegis-<language>-executor-agent`,
    /// as `builtin-intent-to-execution` names it) declares.
    #[test]
    fn container_image_is_the_executor_agents_registry_image() {
        let templates =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../cli/templates");
        let read_yaml = |path: std::path::PathBuf| -> serde_yaml::Value {
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
        };
        let registry = read_yaml(templates.join("stack/runtime-registry.yaml"));

        let mut mismatches = Vec::new();
        for language in [
            ExecutionLanguage::Python,
            ExecutionLanguage::JavaScript,
            ExecutionLanguage::Bash,
        ] {
            let name = serde_json::to_value(language).unwrap();
            let name = name.as_str().unwrap();
            let agent =
                read_yaml(templates.join(format!("agents/aegis-{name}-executor-agent.yaml")));
            let runtime = &agent["spec"]["runtime"];
            let runtime_language = runtime["language"].as_str().unwrap();
            let runtime_version = runtime["version"].as_str().unwrap();
            let registry_image = registry["spec"]["runtimes"][runtime_language][runtime_version]
                ["image"]
                .as_str()
                .unwrap_or_else(|| {
                    panic!("registry has no image for {runtime_language} {runtime_version}")
                });
            if language.container_image() != registry_image {
                mismatches.push(format!(
                    "{name}: the pipeline runs {} but aegis-{name}-executor-agent \
                     ({runtime_language} {runtime_version}) runs {registry_image}",
                    language.container_image()
                ));
            }
        }
        assert!(mismatches.is_empty(), "{}", mismatches.join("; "));
    }

    #[test]
    fn test_workflow_id_creation() {
        let id1 = WorkflowId::new();
        let id2 = WorkflowId::new();
        assert_ne!(id1, id2);
    }

    #[test]
    fn test_state_name_validation() {
        assert!(StateName::new("GENERATE").is_ok());
        assert!(StateName::new("").is_err());
    }

    /// A one-state workflow whose only state is named `name`, for the
    /// registration checks on state names.
    fn single_state_workflow(name: &str) -> Result<Workflow, WorkflowError> {
        let mut states = HashMap::new();
        states.insert(
            StateName::new(name).unwrap(),
            WorkflowState {
                kind: StateKind::System {
                    command: "echo".to_string(),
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
                name: "reserved-state-names".to_string(),
                version: None,
                description: None,
                labels: HashMap::new(),
                annotations: HashMap::new(),
                input_schema: None,
                output_schema: None,
                output_template: None,
            },
            WorkflowSpec {
                initial_state: StateName::new(name).unwrap(),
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
    }

    /// AEGIS ADR-015 D3 (aegis-architecture ITEM-46): the interpreter seeds
    /// `input`, `intent`, `tenant_id`, `attachments` and `workflow` into the
    /// run's blackboard (`repository` when the run has one, `human` once a
    /// Human state answers) and stores each state's output under the state's
    /// own name, so a state named one of those keys would replace the
    /// caller's immutable input or intent for every later state. Registration
    /// refuses each such name, saying it is reserved.
    #[test]
    fn a_state_named_after_a_reserved_blackboard_key_is_refused_at_registration() {
        for reserved in [
            "input",
            "intent",
            "tenant_id",
            "attachments",
            "workflow",
            "blackboard",
            "human",
            "repository",
        ] {
            match single_state_workflow(reserved) {
                Ok(_) => panic!(
                    "a state named '{reserved}' was registered; its output would overwrite the blackboard's '{reserved}'"
                ),
                Err(e) => {
                    let sentence = e.to_string();
                    assert!(
                        sentence.contains(&format!("'{reserved}'")) && sentence.contains("reserved"),
                        "the refusal of state '{reserved}' does not say the name is reserved: {sentence}"
                    );
                }
            }
        }
    }

    /// Names are matched exactly, as the blackboard's keys are: an upper-case
    /// state such as `INPUT` writes `INPUT`, not `input`, and stays allowed.
    #[test]
    fn a_state_whose_name_only_resembles_a_reserved_key_is_registered() {
        for allowed in ["INPUT", "Intent", "HUMAN_REVIEW", "WORKFLOW_DONE"] {
            assert!(
                single_state_workflow(allowed).is_ok(),
                "state '{allowed}' was refused"
            );
        }
    }

    #[test]
    fn test_workflow_name_validation() {
        assert!(WorkflowMetadata::validate_name("my-workflow").is_ok());
        assert!(WorkflowMetadata::validate_name("100monkeys-classic").is_ok());
        assert!(WorkflowMetadata::validate_name("My-Workflow").is_err()); // Uppercase
        assert!(WorkflowMetadata::validate_name("my_workflow").is_err()); // Underscore
        assert!(WorkflowMetadata::validate_name("-invalid").is_err()); // Starts with hyphen
    }

    #[test]
    fn test_score_and_confidence_above_roundtrip() {
        // Ensure ScoreAndConfidenceAbove can be serialized/deserialized and is
        // distinct from ScoreAbove and ConfidenceAbove (regression guard for
        // a previously reported TypeScript evaluateCondition dead-code issue).
        let condition = TransitionCondition::ScoreAndConfidenceAbove { threshold: 0.85 };
        let json = serde_json::to_string(&condition).unwrap();
        assert!(
            json.contains("score_and_confidence_above"),
            "wrong tag: {json}"
        );
        assert!(json.contains("0.85"), "threshold missing: {json}");

        let round_tripped: TransitionCondition = serde_json::from_str(&json).unwrap();
        assert!(
            matches!(
                round_tripped,
                TransitionCondition::ScoreAndConfidenceAbove { .. }
            ),
            "Round-trip produced wrong variant"
        );
        if let TransitionCondition::ScoreAndConfidenceAbove { threshold } = round_tripped {
            assert!((threshold - 0.85).abs() < f64::EPSILON);
        }
    }

    #[test]
    fn test_blackboard_operations() {
        let mut blackboard = Blackboard::new();

        blackboard.set("iteration", serde_json::json!(1));
        assert_eq!(blackboard.get("iteration"), Some(&serde_json::json!(1)));

        blackboard.set("iteration", serde_json::json!(2));
        assert_eq!(blackboard.get("iteration"), Some(&serde_json::json!(2)));

        blackboard.remove("iteration");
        assert_eq!(blackboard.get("iteration"), None);
    }

    #[test]
    fn test_referenced_judge_agents_collects_all_judge_variants() {
        let mut states = std::collections::HashMap::new();
        states.insert(
            StateName::new("START").unwrap(),
            WorkflowState {
                kind: StateKind::Agent {
                    agent: "builder".to_string(),
                    input: "{{input}}".to_string(),
                    intent: None,
                    isolation: None,
                    judges: vec![
                        JudgeConfig {
                            agent_id: "judge-b".to_string(),
                            input_template: None,
                            weight: 1.0,
                        },
                        JudgeConfig {
                            agent_id: "judge-a".to_string(),
                            input_template: None,
                            weight: 1.0,
                        },
                        JudgeConfig {
                            agent_id: "judge-b".to_string(),
                            input_template: None,
                            weight: 0.5,
                        },
                    ],
                    max_iterations: None,
                    pre_execution_validator: Some("validator-z".to_string()),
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
        states.insert(
            StateName::new("PARALLEL").unwrap(),
            WorkflowState {
                kind: StateKind::ParallelAgents {
                    agents: vec![ParallelAgentConfig {
                        agent: "worker".to_string(),
                        input: "{{input}}".to_string(),
                        weight: 1.0,
                        timeout_seconds: 60,
                        poll_interval_ms: 500,
                    }],
                    consensus: ConsensusConfig {
                        strategy: ConsensusStrategy::WeightedAverage,
                        threshold: None,
                        min_agreement_confidence: None,
                        n: None,
                        min_judges_required: 1,
                        confidence_weighting: None,
                    },
                    judges_for_parallel: vec![
                        JudgeConfig {
                            agent_id: "judge-c".to_string(),
                            input_template: None,
                            weight: 1.0,
                        },
                        JudgeConfig {
                            agent_id: "judge-a".to_string(),
                            input_template: None,
                            weight: 1.0,
                        },
                    ],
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

        let workflow = Workflow {
            id: WorkflowId::new(),
            tenant_id: TenantId::default(),
            scope: WorkflowScope::default(),
            status: WorkflowStatus::Active,
            metadata: WorkflowMetadata {
                name: "test".to_string(),
                version: Some("1.0.0".to_string()),
                description: None,
                labels: std::collections::HashMap::new(),
                annotations: std::collections::HashMap::new(),
                input_schema: None,
                output_schema: None,
                output_template: None,
            },
            spec: WorkflowSpec {
                initial_state: StateName::new("START").unwrap(),
                context: std::collections::HashMap::new(),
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
            created_at: Utc::now(),
            updated_at: None,
        };

        assert_eq!(
            workflow.referenced_judge_agents(),
            vec![
                "judge-a".to_string(),
                "judge-b".to_string(),
                "judge-c".to_string(),
                "validator-z".to_string()
            ]
        );
    }

    #[test]
    fn test_workflow_validation_no_states() {
        let metadata = WorkflowMetadata {
            name: "test".to_string(),
            version: None,
            description: None,
            labels: HashMap::new(),
            annotations: HashMap::new(),
            input_schema: None,
            output_schema: None,
            output_template: None,
        };

        let spec = WorkflowSpec {
            initial_state: StateName::new("START").unwrap(),
            context: HashMap::new(),
            states: HashMap::new(),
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

        let result = Workflow::new(metadata, spec);
        assert!(matches!(result, Err(WorkflowError::NoStates)));
    }

    #[test]
    fn test_workflow_validation_initial_state_not_found() {
        let metadata = WorkflowMetadata {
            name: "test".to_string(),
            version: None,
            description: None,
            labels: HashMap::new(),
            annotations: HashMap::new(),
            input_schema: None,
            output_schema: None,
            output_template: None,
        };

        let mut states = HashMap::new();
        states.insert(
            StateName::new("OTHER").unwrap(),
            WorkflowState {
                kind: StateKind::System {
                    command: "echo".to_string(),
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
        };

        let result = Workflow::new(metadata, spec);
        assert!(matches!(
            result,
            Err(WorkflowError::InitialStateNotFound(_))
        ));
    }

    /// Registration refuses a `registry_credentials` whose secret path is not
    /// made of names, on a container state, on a parallel step and on a
    /// service, naming the field and not the path; a plain reference, and
    /// one to the environment, registers as before.
    #[test]
    fn registration_refuses_registry_credentials_that_are_not_a_path_of_names() {
        let build = |place: &str, reference: &str| {
            let given = |at: &str| (at == place).then(|| reference.to_string());
            let kind = if place == "step" {
                StateKind::ParallelContainerRun {
                    steps: vec![serde_json::from_value(serde_json::json!({
                        "name": "one",
                        "image": "alpine:3",
                        "command": ["true"],
                        "registry_credentials": reference,
                    }))
                    .unwrap()],
                    completion: ParallelCompletionStrategy::AllSucceed,
                    max_parallel: None,
                    matrix: None,
                    runner: None,
                }
            } else {
                StateKind::ContainerRun {
                    name: "build".to_string(),
                    image: "alpine:3".to_string(),
                    image_pull_policy: None,
                    command: vec!["true".to_string()],
                    env: HashMap::new(),
                    workdir: None,
                    volumes: vec![],
                    resources: None,
                    registry_credentials: given("state"),
                    retry: None,
                    shell: false,
                    read_only_root_filesystem: false,
                    run_as_user: None,
                    network: None,
                    output_handler: None,
                    runner: None,
                }
            };
            let services = given("service")
                .map(|reference| {
                    serde_json::from_value(serde_json::json!({
                        "name": "db",
                        "image": "postgres:17",
                        "ports": [5432],
                        "registry_credentials": reference,
                    }))
                    .unwrap()
                })
                .into_iter()
                .collect();
            let state = WorkflowState {
                kind,
                transitions: vec![],
                timeout: None,
                max_state_visits: None,
                outcome: Default::default(),
                needs: Vec::new(),
                concurrency: None,
                services,
                cache: None,
                artifacts: None,
                environment: None,
            };
            let build = StateName::new("BUILD").unwrap();
            let spec = WorkflowSpec {
                initial_state: build.clone(),
                context: HashMap::new(),
                states: HashMap::from([(build, state)]),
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
            let metadata = WorkflowMetadata {
                name: "registry-credentials".to_string(),
                version: None,
                description: None,
                labels: HashMap::new(),
                annotations: HashMap::new(),
                input_schema: None,
                output_schema: None,
                output_template: None,
            };
            Workflow::new(metadata, spec).map(|_| ())
        };
        for place in ["state", "step", "service"] {
            for odd in [
                "secret:kv/users/u-abc/.\t./x",
                "secret:kv/users/u-abc/.\n./x",
                "secret:kv/users/u-abc/.\r./x",
                "secret:kv/users/u-abc/../x",
                "secret:kv/users/u-abc/%2e%2e/x",
                "secret:kv/users/u-abc\\x",
                "secret:kv//x",
                "secret:x",
                "secret:",
            ] {
                let refusal = build(place, odd)
                    .expect_err(&format!("{odd:?} was registered on a {place}"))
                    .to_string();
                assert!(refusal.contains("registry_credentials"), "{refusal}");
                assert!(!refusal.contains("u-abc"), "{refusal}");
            }
            for plain in ["secret:cicd/docker-registry", "env:GHCR_LOGIN"] {
                assert!(build(place, plain).is_ok(), "{plain} on a {place}");
            }
        }
    }

    #[test]
    fn test_container_run_requires_non_empty_command() {
        let metadata = WorkflowMetadata {
            name: "container-command-required".to_string(),
            version: None,
            description: None,
            labels: HashMap::new(),
            annotations: HashMap::new(),
            input_schema: None,
            output_schema: None,
            output_template: None,
        };
        let mut states = HashMap::new();
        states.insert(
            StateName::new("BUILD").unwrap(),
            WorkflowState {
                kind: StateKind::ContainerRun {
                    name: "build".to_string(),
                    image: "rust:1.75".to_string(),
                    image_pull_policy: None,
                    command: vec![],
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
        let spec = WorkflowSpec {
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
            carbon_forge: None,
        };

        let result = Workflow::new(metadata, spec);
        assert!(matches!(
            result,
            Err(WorkflowError::InvalidContainerState { .. })
        ));
    }

    #[test]
    fn test_parallel_container_run_rejects_duplicate_step_names() {
        let metadata = WorkflowMetadata {
            name: "parallel-duplicate-steps".to_string(),
            version: None,
            description: None,
            labels: HashMap::new(),
            annotations: HashMap::new(),
            input_schema: None,
            output_schema: None,
            output_template: None,
        };
        let mut states = HashMap::new();
        states.insert(
            StateName::new("TEST").unwrap(),
            WorkflowState {
                kind: StateKind::ParallelContainerRun {
                    steps: vec![
                        ContainerRunConfig {
                            name: "lint".to_string(),
                            image: "rust:1.75".to_string(),
                            command: vec!["cargo".to_string(), "clippy".to_string()],
                            env: HashMap::new(),
                            workdir: None,
                            volumes: vec![],
                            resources: None,
                            registry_credentials: None,
                            shell: false,
                            read_only_root_filesystem: false,
                            run_as_user: None,
                            network: None,
                            cache: None,
                            artifacts: None,
                        },
                        ContainerRunConfig {
                            name: "lint".to_string(),
                            image: "rust:1.75".to_string(),
                            command: vec!["cargo".to_string(), "fmt".to_string()],
                            env: HashMap::new(),
                            workdir: None,
                            volumes: vec![],
                            resources: None,
                            registry_credentials: None,
                            shell: false,
                            read_only_root_filesystem: false,
                            run_as_user: None,
                            network: None,
                            cache: None,
                            artifacts: None,
                        },
                    ],
                    completion: ParallelCompletionStrategy::AllSucceed,
                    max_parallel: None,
                    matrix: None,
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
        let spec = WorkflowSpec {
            initial_state: StateName::new("TEST").unwrap(),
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

        let result = Workflow::new(metadata, spec);
        assert!(matches!(
            result,
            Err(WorkflowError::InvalidContainerState { .. })
        ));
    }

    #[test]
    fn test_container_mount_path_must_be_absolute() {
        let metadata = WorkflowMetadata {
            name: "container-mount-path".to_string(),
            version: None,
            description: None,
            labels: HashMap::new(),
            annotations: HashMap::new(),
            input_schema: None,
            output_schema: None,
            output_template: None,
        };
        let mut states = HashMap::new();
        states.insert(
            StateName::new("BUILD").unwrap(),
            WorkflowState {
                kind: StateKind::ContainerRun {
                    name: "build".to_string(),
                    image: "rust:1.75".to_string(),
                    image_pull_policy: None,
                    command: vec!["cargo".to_string(), "build".to_string()],
                    env: HashMap::new(),
                    workdir: None,
                    volumes: vec![ContainerVolumeMount {
                        name: "workspace".to_string(),
                        mount_path: "workspace".to_string(),
                        read_only: false,
                    }],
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
        let spec = WorkflowSpec {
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
            carbon_forge: None,
        };

        let result = Workflow::new(metadata, spec);
        assert!(matches!(
            result,
            Err(WorkflowError::InvalidContainerState { .. })
        ));
    }

    #[test]
    fn test_subworkflow_blocking_requires_result_key() {
        let metadata = WorkflowMetadata {
            name: "test-subworkflow".to_string(),
            version: Some("1.0.0".to_string()),
            description: None,
            labels: HashMap::new(),
            annotations: HashMap::new(),
            input_schema: None,
            output_schema: None,
            output_template: None,
        };
        let mut states = HashMap::new();
        states.insert(
            StateName::new("TRIGGER").unwrap(),
            WorkflowState {
                kind: StateKind::Subworkflow {
                    workflow_id: "child-workflow".to_string(),
                    mode: SubworkflowMode::Blocking,
                    result_key: None, // Missing — should fail
                    input: None,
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
            initial_state: StateName::new("TRIGGER").unwrap(),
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
        let result = Workflow::new(metadata, spec);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("result_key"),
            "Expected result_key error, got: {err}"
        );
    }

    #[test]
    fn test_subworkflow_fire_and_forget_rejects_result_key() {
        let metadata = WorkflowMetadata {
            name: "test-subworkflow-faf".to_string(),
            version: Some("1.0.0".to_string()),
            description: None,
            labels: HashMap::new(),
            annotations: HashMap::new(),
            input_schema: None,
            output_schema: None,
            output_template: None,
        };
        let mut states = HashMap::new();
        states.insert(
            StateName::new("TRIGGER").unwrap(),
            WorkflowState {
                kind: StateKind::Subworkflow {
                    workflow_id: "child-workflow".to_string(),
                    mode: SubworkflowMode::FireAndForget,
                    result_key: Some("should_fail".to_string()), // Present — should fail
                    input: None,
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
            initial_state: StateName::new("TRIGGER").unwrap(),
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
        let result = Workflow::new(metadata, spec);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("must not specify result_key"),
            "Expected rejection error, got: {err}"
        );
    }

    #[test]
    fn test_subworkflow_valid_blocking() {
        let metadata = WorkflowMetadata {
            name: "test-subworkflow-ok".to_string(),
            version: Some("1.0.0".to_string()),
            description: None,
            labels: HashMap::new(),
            annotations: HashMap::new(),
            input_schema: None,
            output_schema: None,
            output_template: None,
        };
        let mut states = HashMap::new();
        states.insert(
            StateName::new("TRIGGER").unwrap(),
            WorkflowState {
                kind: StateKind::Subworkflow {
                    workflow_id: "child-workflow".to_string(),
                    mode: SubworkflowMode::Blocking,
                    result_key: Some("child_result".to_string()),
                    input: None,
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
            initial_state: StateName::new("TRIGGER").unwrap(),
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
        let result = Workflow::new(metadata, spec);
        assert!(result.is_ok());
    }

    #[test]
    fn test_subworkflow_valid_fire_and_forget() {
        let metadata = WorkflowMetadata {
            name: "test-subworkflow-faf-ok".to_string(),
            version: Some("1.0.0".to_string()),
            description: None,
            labels: HashMap::new(),
            annotations: HashMap::new(),
            input_schema: None,
            output_schema: None,
            output_template: None,
        };
        let mut states = HashMap::new();
        states.insert(
            StateName::new("TRIGGER").unwrap(),
            WorkflowState {
                kind: StateKind::Subworkflow {
                    workflow_id: "child-workflow".to_string(),
                    mode: SubworkflowMode::FireAndForget,
                    result_key: None,
                    input: None,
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
            initial_state: StateName::new("TRIGGER").unwrap(),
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
        let result = Workflow::new(metadata, spec);
        assert!(result.is_ok());
    }

    // ========================================================================
    // Regression tests: output_schema, output_template, final_output
    // ========================================================================

    #[test]
    fn test_workflow_execution_new_has_final_output_none() {
        let metadata = WorkflowMetadata {
            name: "output-test".to_string(),
            version: None,
            description: None,
            labels: HashMap::new(),
            annotations: HashMap::new(),
            input_schema: None,
            output_schema: Some(serde_json::json!({"type": "object"})),
            output_template: Some(serde_json::json!({"result": "{{blackboard.answer}}"})),
        };

        let mut states = HashMap::new();
        states.insert(
            StateName::new("START").unwrap(),
            WorkflowState {
                kind: StateKind::System {
                    command: "echo".to_string(),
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
        };

        let workflow = Workflow::new(metadata, spec).expect("valid workflow");
        let execution = WorkflowExecution::new(
            &workflow,
            ExecutionId::new(),
            serde_json::json!({"prompt": "hello"}),
            "aegis-system-operator".to_string(),
        );

        assert!(
            execution.final_output.is_none(),
            "WorkflowExecution::new() must initialise final_output to None"
        );
    }

    #[test]
    fn test_workflow_execution_final_output_can_be_set() {
        let metadata = WorkflowMetadata {
            name: "output-set".to_string(),
            version: None,
            description: None,
            labels: HashMap::new(),
            annotations: HashMap::new(),
            input_schema: None,
            output_schema: None,
            output_template: None,
        };

        let mut states = HashMap::new();
        states.insert(
            StateName::new("START").unwrap(),
            WorkflowState {
                kind: StateKind::System {
                    command: "echo".to_string(),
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
        };

        let workflow = Workflow::new(metadata, spec).expect("valid workflow");
        let mut execution = WorkflowExecution::new(
            &workflow,
            ExecutionId::new(),
            serde_json::json!({}),
            "aegis-system-operator".to_string(),
        );

        let output = serde_json::json!({"result": "hello", "score": 0.95});
        execution.final_output = Some(output.clone());

        assert_eq!(
            execution.final_output,
            Some(output),
            "final_output must persist the assigned value"
        );
    }

    #[test]
    fn test_final_output_json_serialization_some() {
        // Validates that when final_output is Some, serde_json::json! macro
        // (used in the workflow wait response) includes the value under the key.
        let final_output: Option<serde_json::Value> = Some(serde_json::json!({"result": "hello"}));
        let response = serde_json::json!({
            "tool": "aegis.workflow.wait",
            "last_output": final_output,
        });

        assert_eq!(
            response["last_output"],
            serde_json::json!({"result": "hello"}),
            "last_output must contain the final_output value when Some"
        );
    }

    #[test]
    fn test_final_output_json_serialization_none() {
        // Validates that when final_output is None, serde_json::json! macro
        // (used in the workflow wait response) serializes to null.
        let final_output: Option<serde_json::Value> = None;
        let response = serde_json::json!({
            "tool": "aegis.workflow.wait",
            "last_output": final_output,
        });

        assert!(
            response["last_output"].is_null(),
            "last_output must be null when final_output is None"
        );
    }
}

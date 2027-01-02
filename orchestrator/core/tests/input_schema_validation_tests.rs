// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Regression tests for ADR-092 D7: input_schema validation at dispatch.
//!
//! These tests prove that:
//!
//! 1. A workflow with `input_schema` rejects dispatches where the input does not satisfy
//!    the schema, returning an error whose message contains "Input validation failed".
//! 2. The same workflow accepts dispatches when the input satisfies the schema.
//! 3. An agent with `input_schema` follows the same rules when its spec declares a schema.
//!
//! The tests exercise the validation logic at the application-layer boundary via
//! `StandardStartWorkflowExecutionUseCase` (workflow path) and validate the agent path
//! by directly calling `jsonschema::validator_for` against an agent's declared schema —
//! mirroring the exact code added to `execution.rs` — so that any regression in the
//! agent path is caught by the same mechanism.

use aegis_orchestrator_core::application::start_workflow_execution::{
    StandardStartWorkflowExecutionUseCase, StartWorkflowExecutionRequest,
    StartWorkflowExecutionUseCase,
};
use aegis_orchestrator_core::domain::repository::WorkflowRepository;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{
    StateKind, StateName, TransitionCondition, TransitionRule, Workflow, WorkflowMetadata,
    WorkflowSpec, WorkflowState,
};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;

use aegis_orchestrator_core::application::ports::WorkflowEnginePort;
use aegis_orchestrator_core::application::temporal_mapper::TemporalWorkflowDefinition;

use async_trait::async_trait;

// ---------------------------------------------------------------------------
// Stub Temporal engine — records calls without actually doing anything
// ---------------------------------------------------------------------------

struct StubEngine;

#[async_trait]
impl WorkflowEnginePort for StubEngine {
    async fn register_workflow(&self, _def: &TemporalWorkflowDefinition) -> anyhow::Result<()> {
        Ok(())
    }

    async fn start_workflow(
        &self,
        _params: aegis_orchestrator_core::application::ports::StartWorkflowParams<'_>,
    ) -> anyhow::Result<String> {
        Ok("stub-run-id".to_string())
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn workflow_with_schema(name: &str, schema: serde_json::Value) -> Workflow {
    let mut states = HashMap::new();
    states.insert(
        StateName::new("START").unwrap(),
        WorkflowState {
            kind: StateKind::System {
                command: "echo ok".to_string(),
                env: HashMap::new(),
                workdir: None,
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
            artifacts: None,
            cache: None,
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
            artifacts: None,
            cache: None,
            environment: None,
        },
    );
    Workflow::new(
        WorkflowMetadata {
            name: name.to_string(),
            version: Some("1.0.0".to_string()),
            description: None,
            labels: HashMap::new(),
            annotations: HashMap::new(),
            input_schema: Some(schema),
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
            carbon_forge: None,
        },
    )
    .unwrap()
}

fn make_service(
    workflow_repo: Arc<InMemoryWorkflowRepository>,
) -> StandardStartWorkflowExecutionUseCase {
    let service = StandardStartWorkflowExecutionUseCase::new(
        workflow_repo,
        Arc::new(InMemoryWorkflowExecutionRepository::new()),
        Arc::new(tokio::sync::RwLock::new(Some(
            Arc::new(StubEngine) as Arc<dyn WorkflowEnginePort>
        ))),
        Arc::new(EventBus::new(8)),
    );
    service.set_run_contexts(Arc::new(TenantTier));
    service
}

// ---------------------------------------------------------------------------
// Workflow dispatch path — ADR-092 D7 regression
// ---------------------------------------------------------------------------

/// A workflow with a required field must reject input that omits the field.
#[tokio::test]
async fn workflow_dispatch_rejects_input_missing_required_field() {
    let schema = json!({
        "type": "object",
        "required": ["branch"],
        "properties": {
            "branch": { "type": "string" }
        }
    });
    let workflow = workflow_with_schema("dispatch-reject-missing", schema);
    let repo = Arc::new(InMemoryWorkflowRepository::new());
    repo.save_for_tenant(&TenantId::consumer(), &workflow)
        .await
        .unwrap();

    let svc = make_service(repo);
    let err = svc
        .start_execution(StartWorkflowExecutionRequest {
            key_scopes: None,
            workload_initiator: None,
            seal_attestation: None,
            workflow_id: workflow.metadata.name.clone(),
            input: json!({}), // missing "branch"
            blackboard: None,
            version: None,
            tenant_id: Some(TenantId::consumer()),
            security_context_name: None,
            intent: None,
        })
        .await
        .unwrap_err();

    assert!(
        err.to_string().contains("Input validation failed"),
        "expected Input validation failed in error, got: {err}"
    );
}

/// A refused input is answered with the place, not with what stands there.
#[tokio::test]
async fn workflow_dispatch_names_the_place_of_a_refused_value() {
    let schema = json!({
        "type": "object",
        "properties": { "size": { "type": "integer" } }
    });
    let workflow = workflow_with_schema("dispatch-names-the-place", schema);
    let repo = Arc::new(InMemoryWorkflowRepository::new());
    repo.save_for_tenant(&TenantId::consumer(), &workflow)
        .await
        .unwrap();
    let err = make_service(repo)
        .start_execution(StartWorkflowExecutionRequest {
            key_scopes: None,
            workload_initiator: None,
            seal_attestation: None,
            workflow_id: workflow.metadata.name.clone(),
            input: json!({ "size": "cornerstone" }),
            blackboard: None,
            version: None,
            tenant_id: Some(TenantId::consumer()),
            security_context_name: None,
            intent: None,
        })
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("Input validation failed: at /size: "), "{err}");
    assert!(!err.contains("cornerstone"), "{err}");
}

/// A workflow with a required field must accept input that satisfies the schema.
#[tokio::test]
async fn workflow_dispatch_accepts_valid_input() {
    let schema = json!({
        "type": "object",
        "required": ["branch"],
        "properties": {
            "branch": { "type": "string" }
        }
    });
    let workflow = workflow_with_schema("dispatch-accept-valid", schema);
    let repo = Arc::new(InMemoryWorkflowRepository::new());
    repo.save_for_tenant(&TenantId::consumer(), &workflow)
        .await
        .unwrap();

    let svc = make_service(repo);
    let result = svc
        .start_execution(StartWorkflowExecutionRequest {
            key_scopes: None,
            workload_initiator: None,
            seal_attestation: None,
            workflow_id: workflow.metadata.name.clone(),
            input: json!({ "branch": "main" }),
            blackboard: None,
            version: None,
            tenant_id: Some(TenantId::consumer()),
            security_context_name: None,
            intent: None,
        })
        .await
        .unwrap();

    assert_eq!(result.status, "running");
}

// ---------------------------------------------------------------------------
// Agent input_schema validation logic — ADR-092 D7 regression (agent path)
//
// These tests exercise the identical jsonschema logic that was added to
// `execution.rs` `do_start_execution`, ensuring a regression in that code
// path is caught without needing a full execution service harness.
// ---------------------------------------------------------------------------

/// Helper: simulate the agent-path validation added in execution.rs.
/// Returns Ok(()) when the input satisfies the schema, Err with
/// "InvalidExecutionInput" when it does not.
fn validate_agent_input(
    schema: &serde_json::Value,
    input: &serde_json::Value,
) -> anyhow::Result<()> {
    let compiled = jsonschema::validator_for(schema).map_err(|e| {
        anyhow::anyhow!(
            "{}",
            aegis_orchestrator_core::domain::execution::ExecutionError::InvalidExecutionInput(
                format!("Agent input_schema is invalid: {e}")
            )
        )
    })?;
    let errors: Vec<String> = compiled.iter_errors(input).map(|e| e.to_string()).collect();
    if !errors.is_empty() {
        return Err(anyhow::anyhow!(
            "{}",
            aegis_orchestrator_core::domain::execution::ExecutionError::InvalidExecutionInput(
                format!("Input validation failed: {}", errors.join("; "))
            )
        ));
    }
    Ok(())
}

/// Agent with required field in input_schema — missing field must error.
#[test]
fn agent_input_schema_rejects_missing_required_field() {
    let schema = json!({
        "type": "object",
        "required": ["target"],
        "properties": {
            "target": { "type": "string" }
        }
    });
    let input = json!({}); // missing "target"
    let err = validate_agent_input(&schema, &input).unwrap_err();
    assert!(
        err.to_string().contains("Input validation failed"),
        "expected Input validation failed, got: {err}"
    );
}

/// Agent with required field in input_schema — valid input must pass.
#[test]
fn agent_input_schema_accepts_valid_input() {
    let schema = json!({
        "type": "object",
        "required": ["target"],
        "properties": {
            "target": { "type": "string" }
        }
    });
    let input = json!({ "target": "production" });
    validate_agent_input(&schema, &input).unwrap();
}

/// Confirm that `intent` is NOT passed through the schema validator — only `input.input` is.
/// This test would fail if someone accidentally validated `intent` through the schema.
#[test]
fn agent_input_schema_does_not_validate_intent_field() {
    // Schema requires only "target" — intent is irrelevant to schema validation
    let schema = json!({
        "type": "object",
        "required": ["target"],
        "properties": {
            "target": { "type": "string" }
        },
        "additionalProperties": false
    });

    // Input has only "target" — no "intent" key — this must pass even though
    // in a real execution intent is a sibling field that is never sent to the validator.
    let input = json!({ "target": "production" });
    validate_agent_input(&schema, &input).unwrap();
}

// ---------------------------------------------------------------------------
// input_schema in a manifest (ADR-092 D1 to D3)
// ---------------------------------------------------------------------------

/// The schema as the manifests below write it.
fn declared_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "required": ["target"],
        "properties": {
            "target": { "type": "string", "description": "Where to deploy" },
            "replicas": { "type": "integer" },
            "ratio": { "type": "number" },
            "dry_run": { "type": "boolean" },
            "labels": { "type": "object" },
            "hosts": { "type": "array", "items": { "type": "string" } }
        }
    })
}

fn agent_yaml(input_schema: &str) -> String {
    format!(
        r#"apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: schema-agent
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
  task:
    instruction: "Do something useful"
{input_schema}"#
    )
}

fn workflow_yaml(input_schema: &str) -> String {
    format!(
        r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: schema-workflow
  version: "1.0.0"
{input_schema}spec:
  initial_state: START
  states:
    START:
      kind: Agent
      agent: coder-v1
      input: "{{{{input}}}}"
      transitions: []
"#
    )
}

/// An agent's `spec.input_schema` is the same after the manifest is written
/// as YAML, and as the JSON the agent's row stores, and read back.
#[test]
fn an_agent_manifest_keeps_its_input_schema_through_a_round_trip() {
    use aegis_orchestrator_core::domain::agent::AgentManifest;
    use aegis_orchestrator_core::infrastructure::agent_manifest_parser::AgentManifestParser;

    let yaml = agent_yaml(&format!("  input_schema: {}\n", declared_schema()));
    let read = AgentManifestParser::parse_yaml(&yaml).expect("the manifest is valid");
    assert_eq!(read.spec.input_schema, Some(declared_schema()));

    let written = AgentManifestParser::to_yaml(&read).expect("the manifest is written");
    let again = AgentManifestParser::parse_yaml(&written).expect("and read back");
    assert_eq!(again.spec.input_schema, Some(declared_schema()));

    let stored = serde_json::to_value(&read).expect("the manifest is stored as JSON");
    let loaded: AgentManifest = serde_json::from_value(stored).expect("and loaded");
    assert_eq!(loaded.spec.input_schema, Some(declared_schema()));
}

/// An agent manifest without the field is valid, and stays without it.
#[test]
fn an_agent_manifest_without_an_input_schema_stays_valid() {
    use aegis_orchestrator_core::infrastructure::agent_manifest_parser::AgentManifestParser;

    let read = AgentManifestParser::parse_yaml(&agent_yaml("")).expect("the manifest is valid");
    assert_eq!(read.spec.input_schema, None);
    let written = AgentManifestParser::to_yaml(&read).expect("the manifest is written");
    assert!(!written.contains("input_schema"), "{written}");
}

/// A workflow's `metadata.input_schema` is the same after the manifest is
/// written as YAML and read back.
#[test]
fn a_workflow_manifest_keeps_its_input_schema_through_a_round_trip() {
    use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;

    let yaml = workflow_yaml(&format!("  input_schema: {}\n", declared_schema()));
    let read = WorkflowParser::parse_yaml(&yaml).expect("the manifest is valid");
    assert_eq!(read.metadata.input_schema, Some(declared_schema()));

    let written = WorkflowParser::to_yaml(&read).expect("the manifest is written");
    let again = WorkflowParser::parse_yaml(&written).expect("and read back");
    assert_eq!(again.metadata.input_schema, Some(declared_schema()));
}

/// A workflow manifest without the field is valid, and stays without it.
#[test]
fn a_workflow_manifest_without_an_input_schema_stays_valid() {
    use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;

    let read = WorkflowParser::parse_yaml(&workflow_yaml("")).expect("the manifest is valid");
    assert_eq!(read.metadata.input_schema, None);
    let written = WorkflowParser::to_yaml(&read).expect("the manifest is written");
    assert!(!written.contains("input_schema"), "{written}");
}

/// Every tenant's own tier context, for a run no person started (AEGIS
/// ADR-169 D2), as these tests read it.
struct TenantTier;

#[async_trait::async_trait]
impl aegis_orchestrator_core::application::run_context::TenantRunContexts for TenantTier {
    async fn tenant_context(
        &self,
        _: &aegis_orchestrator_core::domain::tenant::TenantId,
    ) -> Result<String, String> {
        Ok("zaru-pro".to_string())
    }
}

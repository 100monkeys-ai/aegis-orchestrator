// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Temporal Event Listener
//!
//! Infrastructure component that receives workflow events from the Temporal TypeScript worker
//! and publishes them to the domain event bus.
//!
//! # DDD Pattern: Anti-Corruption Layer + Infrastructure Service
//!
//! - **Layer:** Infrastructure
//! - **Responsibility:** Translate external Temporal events to domain events
//! - **Collaborators:**
//!   - EventBus: Publishes domain events to subscribers
//!   - Domain: WorkflowEvent types
//!
//! # Event Flow
//!
//! ```text
//! Temporal Worker (TypeScript)
//!   |
//!   | ExecutionEvents.Publish (gRPC, platform mutual TLS)
//!   v
//! TemporalEventListener
//!   |
//!   | Parse & validate payload
//!   v
//! TemporalEventMapper (ACL)
//!   |
//!   | Map to domain WorkflowEvent
//!   v
//! EventBus::publish_workflow_event()
//!   |
//!   v
//! All Subscribers (Cortex, Audit Trail, Metrics, etc.)
//! ```
//!
//! # Event Payload Contract
//!
//! The Temporal worker sends JSON POST requests with this structure:
//!
//! ```json
//! {
//!   "event_type": "WorkflowExecutionStarted|WorkflowStateEntered|WorkflowStateExited|...",
//!   "execution_id": "uuid",
//!   "workflow_id": "uuid (optional)",
//!   "state_name": "string (optional)",
//!   "output": "string (optional)",
//!   "error": "string (optional)",
//!   "timestamp": "RFC3339"
//! }
//! ```
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure Layer
//! - **Purpose:** Implements internal responsibilities for temporal event listener

use crate::application::complete_workflow_execution::{
    CompleteWorkflowExecutionRequest, CompleteWorkflowExecutionUseCase, CompletionStatus,
    StandardCompleteWorkflowExecutionUseCase,
};
use crate::application::ended_runs::{EngineClose, EngineEnd};
use crate::application::start_workflow_execution::RunCharges;
use crate::application::subworkflow_runs::{SubworkflowRefused, SubworkflowRuns};
use crate::domain::events::{ContainerRunEvent, ContainerRunFailureReason, WorkflowEvent};
use crate::domain::execution::{ExecutionId, ExecutionStatus};
use crate::domain::execution_event_receipt::MissingEvents;
use crate::domain::network_policy::{PresetCatalog, PresetExpansion};
use crate::domain::repository::{WorkflowExecutionRepository, WorkflowRepository};
use crate::domain::workflow::{StateName, WorkflowId};
use crate::infrastructure::event_bus::EventBus;
use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use uuid::Uuid;

const EVENT_TYPE_REFINEMENT_APPLIED: &str = "RefinementApplied";
const EVENT_TYPE_CONTAINER_RUN_STARTED: &str = "ContainerRunStarted";
const EVENT_TYPE_CONTAINER_RUN_COMPLETED: &str = "ContainerRunCompleted";
const EVENT_TYPE_CONTAINER_RUN_FAILED: &str = "ContainerRunFailed";
const EVENT_TYPE_WORKFLOW_CONCURRENCY_WAITING: &str = "WorkflowConcurrencyWaiting";
pub(crate) const EVENT_TYPE_SUBWORKFLOW_TRIGGERED: &str = "SubworkflowTriggered";

/// Where the failures of children nobody waited for stand in their parent's
/// events: after every row the orchestrator numbers by its time, and below
/// 2^53, which a JSON reader still holds exactly.
const CHILD_FAILURES_START: i64 = 4_000_000_000_000_000;

/// The place of `child`'s failure among them: always the same, so it is
/// stored once however often the child's end is handled.
fn child_failure_sequence(child: ExecutionId) -> i64 {
    let places = CHILD_FAILURES_START.unsigned_abs();
    // Of a random id these are random bits.
    let place = child.0.as_u64_pair().1 % places;
    CHILD_FAILURES_START.saturating_add_unsigned(place)
}

/// Canonical file name used to store validation feedback artifacts produced by refinement
/// workflows.
///
/// This is consumed by the `RefinementApplied` event handler, which expects any validation
/// feedback generated during a refinement iteration to be written under this name within the
/// associated artifact set or storage location.
const VALIDATION_FEEDBACK_FILE_NAME: &str = "validation_feedback";

/// Where the end of a run its engine ended stands in the run's events: after
/// every event the run itself could have sent, and the same each time. An end
/// at this place was not reported by the run: it was recorded after the
/// workflow engine was asked.
pub const ENDED_BY_ENGINE_SEQUENCE: i64 = i32::MAX as i64;

/// Why a run failed that the engine does not know: nothing says how it ended.
const ENDED_BY_ENGINE: &str =
    "This run stopped without reporting its end. Some or all of its steps may have \
     finished. Check them before you run it again.";

/// What a reader is told of a run that was stopped from outside it.
const STEPS_UNCHECKED: &str =
    "Some or all of its steps may have finished. Check them before you run it again.";

/// A run the engine holds as failed, with no reason.
const ENGINE_FAILED: &str =
    "This run failed without reporting its end, and the workflow engine holds no reason.";

/// A run the engine stopped at its time limit.
const ENGINE_TIMED_OUT: &str = "This run reached its time limit and was stopped.";

/// A run somebody stopped in the engine itself; the reason given follows it.
const ENGINE_STOPPED: &str = "This run was stopped in the workflow engine";

/// The event that ends the record of a run its workflow engine closed as
/// `end`, and the reason on it. `None` is a run the engine does not know.
fn engine_end_event(end: Option<&EngineEnd>) -> (&'static str, Option<String>) {
    let Some(end) = end else {
        return ("WorkflowExecutionFailed", Some(ENDED_BY_ENGINE.to_string()));
    };
    let reason = end
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty());
    let why = match (end.close, reason) {
        (EngineClose::Completed, _) => return ("WorkflowExecutionCompleted", None),
        (EngineClose::Cancelled, reason) => {
            return ("WorkflowExecutionCancelled", reason.map(str::to_string));
        }
        (EngineClose::Failed, Some(reason)) => reason.to_string(),
        (EngineClose::Failed, None) => format!("{ENGINE_FAILED} {STEPS_UNCHECKED}"),
        (EngineClose::TimedOut, _) => format!("{ENGINE_TIMED_OUT} {STEPS_UNCHECKED}"),
        (EngineClose::Terminated, Some(reason)) => {
            format!("{ENGINE_STOPPED}: {reason}. {STEPS_UNCHECKED}")
        }
        (EngineClose::Terminated, None) => format!("{ENGINE_STOPPED}. {STEPS_UNCHECKED}"),
    };
    ("WorkflowExecutionFailed", Some(why))
}

/// How long core may take to handle one event from the worker before
/// `ExecutionEvents.Publish` answers Unavailable so the worker retries: under
/// the worker's own 30 s publish deadline.
pub const TEMPORAL_EVENT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(20);

/// Handling an event did not finish by its deadline.
#[derive(Debug, thiserror::Error)]
#[error("handling {event_type} for execution {execution_id} did not finish within {deadline:?}")]
pub struct EventDeadlineExceeded {
    pub event_type: String,
    pub execution_id: String,
    pub deadline: std::time::Duration,
}

/// The event is wrong in itself: an unknown type, a field that is missing or
/// cannot be read. Sent again, it is wrong again. An error of the listener that
/// is not this one may pass, such as a store that did not answer.
#[derive(Debug, thiserror::Error)]
#[error("{0:#}")]
pub struct InvalidEvent(anyhow::Error);

fn invalid(why: anyhow::Error) -> anyhow::Error {
    InvalidEvent(why).into()
}

/// Whether an event of this type ends its run: each kind that
/// [`TemporalEventMapper`] maps to the run's completion, failure or
/// cancellation.
fn ends_run(event_type: &str) -> bool {
    matches!(
        event_type,
        "WorkflowExecutionCompleted"
            | "WorkflowExecutionFailed"
            | "WorkflowExecutionCancelled"
            | "WorkflowStateVisitLimitExceeded"
    )
}

/// How a run ended that `event` tells the end of.
fn end_told_by(event: &WorkflowEvent) -> Option<ExecutionStatus> {
    match event {
        WorkflowEvent::WorkflowExecutionCompleted { .. } => Some(ExecutionStatus::Completed),
        WorkflowEvent::WorkflowExecutionFailed { .. } => Some(ExecutionStatus::Failed),
        WorkflowEvent::WorkflowExecutionCancelled { .. } => Some(ExecutionStatus::Cancelled),
        _ => None,
    }
}

/// `payload` with each NUL character in it replaced by U+FFFD, as the step log
/// does. PostgreSQL holds none, in a text or in a JSON value, and a step's
/// output can bring one: the event would be refused each time it is sent.
fn without_nul(payload: TemporalEventPayload) -> Result<TemporalEventPayload> {
    fn replaced(value: serde_json::Value) -> serde_json::Value {
        use serde_json::Value;
        match value {
            Value::String(text) => Value::String(text.replace('\0', "\u{FFFD}")),
            Value::Array(items) => Value::Array(items.into_iter().map(replaced).collect()),
            Value::Object(fields) => Value::Object(
                fields
                    .into_iter()
                    .map(|(name, value)| (name.replace('\0', "\u{FFFD}"), replaced(value)))
                    .collect(),
            ),
            other => other,
        }
    }

    // JSON writes a NUL only so. A text that spells these six characters out
    // is found too, and nothing in it is replaced.
    let text = serde_json::to_string(&payload).context("Failed to serialize the event")?;
    if !text.contains("\\u0000") {
        return Ok(payload);
    }
    let value = serde_json::to_value(&payload).context("Failed to serialize the event")?;
    serde_json::from_value(replaced(value)).context("Failed to read the event again")
}

/// External event payload from Temporal worker
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct TemporalEventPayload {
    /// Event type (WorkflowExecutionStarted, StateEntered, etc.)
    pub event_type: String,

    /// Execution ID (always present)
    pub execution_id: String,

    /// Temporal correlator / sequence number
    pub temporal_sequence_number: i64,

    /// Workflow ID (optional)
    pub workflow_id: Option<String>,

    /// State name (optional, for StateEntered/StateExited events)
    pub state_name: Option<String>,

    /// State output or final blackboard snapshot (optional).
    /// Populated from `WorkflowExecutionCompleted` events; stored on `WorkflowExecution` for audit.
    pub output: Option<serde_json::Value>,

    /// Error message (optional, for failure events)
    pub error: Option<String>,

    /// Iteration number (optional, for iteration events)
    pub iteration_number: Option<u8>,

    /// Final blackboard state (optional, for completion events)
    pub final_blackboard: Option<serde_json::Value>,

    /// Structured output produced by applying the workflow's output_template (optional, for completion events)
    #[serde(default)]
    pub final_output: Option<serde_json::Value>,

    /// Artifacts produced (optional)
    pub artifacts: Option<Vec<String>>,

    /// Agent ID (optional)
    pub agent_id: Option<String>,

    /// Code diff / reasoning (optional, for refinement)
    pub code_diff: Option<serde_json::Value>,

    /// Parent execution ID for subworkflow events (ADR-065)
    #[serde(default)]
    pub parent_execution_id: Option<String>,

    /// Child execution ID for subworkflow events (ADR-065)
    #[serde(default)]
    pub child_execution_id: Option<String>,

    /// Child workflow ID for subworkflow events (ADR-065)
    #[serde(default)]
    pub child_workflow_id: Option<String>,

    /// Subworkflow mode: "blocking" or "fire_and_forget" (ADR-065)
    #[serde(default)]
    pub mode: Option<String>,

    /// Result key for SubworkflowCompleted events (ADR-065)
    #[serde(default)]
    pub result_key: Option<String>,

    /// Parent state name for SubworkflowTriggered events (ADR-065)
    #[serde(default)]
    pub parent_state_name: Option<String>,

    /// Step name / label for ContainerRun events
    #[serde(default)]
    pub name: Option<String>,

    /// Container image for ContainerRunStarted events
    #[serde(default)]
    pub image: Option<String>,

    /// Container exit code for ContainerRunCompleted/ContainerRunFailed events
    #[serde(default)]
    pub exit_code: Option<i32>,

    /// Duration in milliseconds for ContainerRun events
    #[serde(default)]
    pub duration_ms: Option<u64>,

    /// Stderr output captured from container (ContainerRunFailed events)
    #[serde(default)]
    pub stderr: Option<String>,

    /// The run's tenant, as the worker's request named it (AEGIS ADR-171 D3).
    #[serde(default)]
    pub tenant_id: Option<String>,

    /// States that never started because a state they need did not succeed
    /// (`WorkflowExecutionCompleted`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_states: Vec<String>,

    /// The run's events that had not been applied when this one, its end,
    /// was (zaru ITEM-2062). Set by the orchestrator, never by the worker.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_events: Vec<MissingEvents>,

    /// The hosts that each network preset the run's workflow names stands for
    /// on this node (`WorkflowExecutionStarted`, AEGIS ADR-169 D5). Set by
    /// the orchestrator, never by the worker.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network_presets: Vec<PresetExpansion>,

    /// The concurrency group the run waits for, rendered against its input
    /// (`WorkflowConcurrencyWaiting`, AEGIS ADR-050 Update E4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,

    /// The run holding that group (`WorkflowConcurrencyWaiting`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder_execution_id: Option<String>,

    /// The state's visit limit (WorkflowStateVisitLimitExceeded)
    #[serde(default)]
    pub max_visits: Option<u32>,

    /// The state's visits before the refused one (WorkflowStateVisitLimitExceeded)
    #[serde(default)]
    pub actual_visits: Option<u32>,

    /// The gate's question, rendered against the blackboard (HumanInputRequested)
    #[serde(default)]
    pub prompt: Option<String>,

    /// The response the gate answers on timeout (HumanInputRequested)
    #[serde(default)]
    pub default_response: Option<String>,

    /// The words the gate takes, in the order the gate gives them; empty for
    /// a gate that takes any answer (HumanInputRequested)
    #[serde(default)]
    pub responses: Vec<String>,

    /// When the gate stops waiting, as an RFC 3339 time (HumanInputRequested)
    #[serde(default)]
    pub expires_at: Option<String>,

    /// Event timestamp
    pub timestamp: String,
}

impl TemporalEventPayload {
    /// Whether this event ends its run.
    pub fn ends_run(&self) -> bool {
        ends_run(&self.event_type)
    }
}

/// Temporal Event Mapper (Anti-Corruption Layer)
///
/// Translates external Temporal event payloads to domain WorkflowEvent objects.
/// Ensures domain logic is not polluted by external event structure.
pub struct TemporalEventMapper;

impl TemporalEventMapper {
    /// Map external Temporal event to domain WorkflowEvent
    ///
    /// # Errors
    ///
    /// - Invalid execution_id (not valid UUID)
    /// - Unknown event_type
    /// - Missing required fields for event type
    /// - Invalid timestamp format
    pub fn to_domain_event(payload: &TemporalEventPayload) -> Result<WorkflowEvent> {
        // Parse execution ID
        let execution_id = ExecutionId(
            Uuid::parse_str(&payload.execution_id)
                .context("Invalid execution_id format (expected UUID)")?,
        );

        // Parse timestamp
        let timestamp = DateTime::parse_from_rfc3339(&payload.timestamp)
            .context("Invalid timestamp format (expected RFC3339)")?
            .with_timezone(&Utc);

        // Parse workflow ID (optional)
        let workflow_id = match &payload.workflow_id {
            Some(id_str) => match Uuid::parse_str(id_str) {
                Ok(uuid) => WorkflowId(uuid),
                Err(err) => {
                    tracing::warn!(
                        workflow_id = %id_str,
                        error = %err,
                        "TemporalEventMapper: invalid workflow_id encountered; falling back to nil UUID"
                    );
                    WorkflowId(Uuid::nil())
                }
            },
            None => WorkflowId(Uuid::nil()),
        };

        // Map event type to domain event
        match payload.event_type.as_str() {
            "WorkflowExecutionStarted" => Ok(WorkflowEvent::WorkflowExecutionStarted {
                execution_id,
                workflow_id,
                started_at: timestamp,
                connections_dropped: Vec::new(),
                network_presets: payload.network_presets.clone(),
            }),

            "WorkflowStateEntered" => {
                let state_name = payload
                    .state_name
                    .clone()
                    .ok_or_else(|| anyhow!("state_name required for WorkflowStateEntered event"))?;

                // Record state transition metric (ADR-058, BC-3).
                // The entered event does not carry the previous state, so we record
                // "unknown" as `from_kind` and the entered state as `to_kind`.
                metrics::counter!(
                    "aegis_workflow_state_transitions_total",
                    "from_kind" => "unknown",
                    "to_kind" => state_name.clone(),
                )
                .increment(1);

                Ok(WorkflowEvent::WorkflowStateEntered {
                    execution_id,
                    state_name,
                    entered_at: timestamp,
                })
            }

            "WorkflowStateExited" => {
                let state_name = payload
                    .state_name
                    .clone()
                    .ok_or_else(|| anyhow!("state_name required for WorkflowStateExited event"))?;

                let output = payload
                    .output
                    .clone()
                    .ok_or_else(|| anyhow!("output required for WorkflowStateExited event"))?;
                // A Human state's output names who answered its gate.
                let answered_by = output
                    .get("answered_by")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);

                Ok(WorkflowEvent::WorkflowStateExited {
                    execution_id,
                    state_name,
                    output,
                    answered_by,
                    exited_at: timestamp,
                })
            }

            "WorkflowIterationStarted" => {
                let iteration_number = payload.iteration_number.ok_or_else(|| {
                    anyhow!("iteration_number required for WorkflowIterationStarted event")
                })?;

                Ok(WorkflowEvent::WorkflowIterationStarted {
                    execution_id,
                    iteration_number,
                    started_at: timestamp,
                })
            }

            "WorkflowIterationCompleted" => {
                let iteration_number = payload.iteration_number.ok_or_else(|| {
                    anyhow!("iteration_number required for WorkflowIterationCompleted event")
                })?;

                let output = payload.output.clone().ok_or_else(|| {
                    anyhow!("output required for WorkflowIterationCompleted event")
                })?;

                Ok(WorkflowEvent::WorkflowIterationCompleted {
                    execution_id,
                    iteration_number,
                    output,
                    completed_at: timestamp,
                })
            }

            "WorkflowIterationFailed" => {
                let iteration_number = payload.iteration_number.ok_or_else(|| {
                    anyhow!("iteration_number required for WorkflowIterationFailed event")
                })?;

                let error = payload
                    .error
                    .clone()
                    .ok_or_else(|| anyhow!("error required for WorkflowIterationFailed event"))?;

                Ok(WorkflowEvent::WorkflowIterationFailed {
                    execution_id,
                    iteration_number,
                    error,
                    failed_at: timestamp,
                })
            }

            "WorkflowExecutionCompleted" => Ok(WorkflowEvent::WorkflowExecutionCompleted {
                execution_id,
                final_blackboard: payload
                    .final_blackboard
                    .clone()
                    .unwrap_or(serde_json::json!({})),
                artifacts: payload.artifacts.as_ref().map(|v| serde_json::json!(v)),
                completed_at: timestamp,
            }),

            "WorkflowExecutionFailed" => {
                let reason = payload
                    .error
                    .clone()
                    .ok_or_else(|| anyhow!("error required for WorkflowExecutionFailed event"))?;

                Ok(WorkflowEvent::WorkflowExecutionFailed {
                    execution_id,
                    reason,
                    failed_at: timestamp,
                })
            }

            // A state entered more often than its `max_state_visits` ends the
            // run: the worker returns `failed` after this event, and before the
            // worker of `temporal-visit-limit-terminal` it sent no
            // WorkflowExecutionFailed, so this event is the execution's failure.
            "WorkflowStateVisitLimitExceeded" => {
                let state_name = payload.state_name.clone().ok_or_else(|| {
                    anyhow!("state_name required for WorkflowStateVisitLimitExceeded event")
                })?;
                let max_visits = payload.max_visits.ok_or_else(|| {
                    anyhow!("max_visits required for WorkflowStateVisitLimitExceeded event")
                })?;
                let mut reason = format!(
                    "State \"{state_name}\" exceeded max_state_visits limit of {max_visits}"
                );
                if let Some(actual_visits) = payload.actual_visits {
                    reason.push_str(&format!(" ({actual_visits} visits)"));
                }

                Ok(WorkflowEvent::WorkflowExecutionFailed {
                    execution_id,
                    reason,
                    failed_at: timestamp,
                })
            }

            "WorkflowExecutionCancelled" => Ok(WorkflowEvent::WorkflowExecutionCancelled {
                execution_id,
                cancelled_at: timestamp,
            }),

            "SubworkflowTriggered" => {
                let parent_execution_id = ExecutionId(Uuid::parse_str(&payload.execution_id)?);
                let child_execution_id = ExecutionId(Uuid::parse_str(
                    payload.child_execution_id.as_deref().ok_or_else(|| {
                        anyhow!("SubworkflowTriggered missing child_execution_id")
                    })?,
                )?);
                let child_workflow_id = WorkflowId(Uuid::parse_str(
                    payload
                        .child_workflow_id
                        .as_deref()
                        .ok_or_else(|| anyhow!("SubworkflowTriggered missing child_workflow_id"))?,
                )?);
                let mode = payload
                    .mode
                    .clone()
                    .unwrap_or_else(|| "blocking".to_string());
                let parent_state_name = payload
                    .parent_state_name
                    .clone()
                    .or_else(|| payload.state_name.clone())
                    .unwrap_or_default();

                Ok(WorkflowEvent::SubworkflowTriggered {
                    parent_execution_id,
                    child_execution_id,
                    child_workflow_id,
                    mode,
                    parent_state_name,
                    triggered_at: timestamp,
                })
            }

            "SubworkflowCompleted" => {
                let parent_execution_id = ExecutionId(Uuid::parse_str(&payload.execution_id)?);
                let child_execution_id = ExecutionId(Uuid::parse_str(
                    payload.child_execution_id.as_deref().ok_or_else(|| {
                        anyhow!("SubworkflowCompleted missing child_execution_id")
                    })?,
                )?);
                let result_key = payload.result_key.clone().unwrap_or_default();

                Ok(WorkflowEvent::SubworkflowCompleted {
                    parent_execution_id,
                    child_execution_id,
                    result_key,
                    completed_at: timestamp,
                })
            }

            "SubworkflowFailed" => {
                let parent_execution_id = ExecutionId(Uuid::parse_str(&payload.execution_id)?);
                let child_execution_id = ExecutionId(Uuid::parse_str(
                    payload
                        .child_execution_id
                        .as_deref()
                        .ok_or_else(|| anyhow!("SubworkflowFailed missing child_execution_id"))?,
                )?);
                let reason = payload
                    .error
                    .clone()
                    .unwrap_or_else(|| "Unknown child workflow failure".to_string());

                Ok(WorkflowEvent::SubworkflowFailed {
                    parent_execution_id,
                    child_execution_id,
                    reason,
                    failed_at: timestamp,
                })
            }

            "HumanInputRequested" => {
                let prompt = payload
                    .prompt
                    .clone()
                    .ok_or_else(|| anyhow!("prompt required for HumanInputRequested event"))?;

                let expires_at = payload
                    .expires_at
                    .as_deref()
                    .map(|text| {
                        DateTime::parse_from_rfc3339(text)
                            .map(|time| time.with_timezone(&Utc))
                            .with_context(|| {
                                format!("expires_at of HumanInputRequested is not an RFC 3339 time: {text}")
                            })
                    })
                    .transpose()?;

                Ok(WorkflowEvent::WorkflowHumanInputRequested {
                    execution_id,
                    state_name: payload.state_name.clone(),
                    prompt,
                    default_response: payload.default_response.clone(),
                    responses: payload.responses.clone(),
                    expires_at,
                    requested_at: timestamp,
                })
            }

            _ => Err(anyhow!("Unknown event_type: {}", payload.event_type)),
        }
    }
}

/// The refinement a `RefinementApplied` event tells of: its run, its iteration
/// and the domain event.
fn refinement_applied(
    payload: &TemporalEventPayload,
) -> Result<(ExecutionId, u8, crate::domain::events::ExecutionEvent)> {
    let execution_id = ExecutionId(
        Uuid::parse_str(&payload.execution_id)
            .context("Invalid execution_id for RefinementApplied event")?,
    );
    let agent_id_str = payload
        .agent_id
        .as_deref()
        .ok_or_else(|| anyhow!("RefinementApplied event requires agent_id"))?;
    let agent_id = crate::domain::agent::AgentId(
        Uuid::parse_str(agent_id_str)
            .context("Failed to parse agent_id as UUID for RefinementApplied event")?,
    );
    let iteration_number = payload
        .iteration_number
        .ok_or_else(|| anyhow!("Missing iteration_number for RefinementApplied event"))?;
    let diff = match &payload.code_diff {
        Some(serde_json::Value::String(diff)) => diff.clone(),
        Some(other) => {
            return Err(anyhow!(
                "Invalid code_diff format for RefinementApplied event: expected string, got {other}"
            ));
        }
        None => return Err(anyhow!("Missing code_diff for RefinementApplied event")),
    };
    let applied_at = DateTime::parse_from_rfc3339(&payload.timestamp)
        .context("Failed to parse timestamp as RFC3339 for RefinementApplied event")?
        .with_timezone(&Utc);
    let domain_event = crate::domain::events::ExecutionEvent::RefinementApplied {
        execution_id,
        agent_id,
        iteration_number,
        // NOTE: RefinementApplied code diffs are persisted under the canonical
        // validation feedback artifact path. The file_path here is intentionally
        // set to VALIDATION_FEEDBACK_FILE_NAME to indicate where in the workspace
        // this diff content should be stored/loaded.
        code_diff: crate::domain::execution::CodeDiff {
            file_path: VALIDATION_FEEDBACK_FILE_NAME.to_string(),
            diff,
        },
        applied_at,
        cortex_pattern_id: None,
        cortex_pattern_category: None,
        cortex_success_score: None,
        cortex_solution_approach: None,
        constructed: None,
    };
    Ok((execution_id, iteration_number, domain_event))
}

/// Temporal Event Listener Service
///
/// Application service that receives Temporal events and publishes to event bus.
pub struct TemporalEventListener {
    event_bus: Arc<EventBus>,
    execution_repository: Arc<dyn WorkflowExecutionRepository>,
    /// Releases a run's execution token on its terminal event (AEGIS
    /// ADR-147 Update `execution-token-2026-10-17` X4); unset, the token's
    /// expiry ends it.
    execution_tokens: std::sync::OnceLock<Arc<dyn crate::domain::execution_token::ExecutionTokens>>,
    /// The workflows and the node's network presets, for a run's start event;
    /// unset, a start event names no preset.
    network_presets: std::sync::OnceLock<(Arc<dyn WorkflowRepository>, PresetCatalog)>,
    /// Records the child run of a Subworkflow state (aa ITEM-448); unset,
    /// every child is refused.
    subworkflows: std::sync::OnceLock<SubworkflowRuns>,
    /// What each child run is charged through (ADR-072); unset, as on a node
    /// that limits no runs, none is counted.
    run_charges: std::sync::OnceLock<RunCharges>,
    /// The registry a child run's start reads its tenant's status in (ADR-073
    /// §6); unset, as on a node with no database, no tenant is suspended.
    tenants: std::sync::OnceLock<Arc<dyn crate::domain::repository::TenantRepository>>,
}

impl TemporalEventListener {
    pub fn new(
        event_bus: Arc<EventBus>,
        execution_repository: Arc<dyn WorkflowExecutionRepository>,
    ) -> Self {
        Self {
            event_bus,
            execution_repository,
            execution_tokens: std::sync::OnceLock::new(),
            network_presets: std::sync::OnceLock::new(),
            subworkflows: std::sync::OnceLock::new(),
            run_charges: std::sync::OnceLock::new(),
            tenants: std::sync::OnceLock::new(),
        }
    }

    /// Start no child run in a tenant that `tenants` holds as suspended.
    /// Wired once at startup; a second call is ignored.
    pub fn set_tenants(&self, tenants: Arc<dyn crate::domain::repository::TenantRepository>) {
        let _ = self.tenants.set(tenants);
    }

    /// Charge each child run through `charges`, as the run a person starts is.
    /// Wired once at startup; a second call is ignored.
    pub fn set_run_charges(&self, charges: RunCharges) {
        let _ = self.run_charges.set(charges);
    }

    /// Read the workflows a Subworkflow state may start from `workflows`.
    /// Wired once at startup; a second call is ignored.
    pub fn set_workflows(&self, workflows: Arc<dyn WorkflowRepository>) {
        let _ = self.subworkflows.set(SubworkflowRuns::new(
            self.execution_repository.clone(),
            workflows,
        ));
    }

    /// Record the child run a `SubworkflowTriggered` event tells of, under
    /// the run the event belongs to (aa ITEM-448). A child recorded already
    /// is left as it is; [`SubworkflowRefused`] when the run may not start it,
    /// or the event does not say which one it is.
    pub async fn record_subworkflow(&self, payload: &TemporalEventPayload) -> Result<()> {
        let event = TemporalEventMapper::to_domain_event(payload).map_err(|e| {
            SubworkflowRefused(format!("This sub-workflow cannot be started: {e}."))
        })?;
        let WorkflowEvent::SubworkflowTriggered {
            parent_execution_id,
            child_execution_id,
            child_workflow_id,
            ..
        } = event
        else {
            return Err(anyhow!("{} starts no sub-workflow", payload.event_type));
        };
        let Some(subworkflows) = self.subworkflows.get() else {
            return Err(
                SubworkflowRefused("Sub-workflows cannot be started here.".to_string()).into(),
            );
        };
        subworkflows
            .record(
                parent_execution_id,
                child_execution_id,
                child_workflow_id,
                self.run_charges.get(),
                self.tenants.get().map(|tenants| tenants.as_ref()),
            )
            .await
    }

    /// Keep with each run's start event what the presets its workflow names
    /// expand to in `catalog` (AEGIS ADR-169 D5). Wired once at startup; a
    /// second call is ignored.
    pub fn set_network_presets(
        &self,
        workflows: Arc<dyn WorkflowRepository>,
        catalog: PresetCatalog,
    ) {
        let _ = self.network_presets.set((workflows, catalog));
    }

    /// What the presets of the run `execution_id` expand to. A record that
    /// cannot be read fails the event, which the worker sends again.
    async fn presets_of(&self, execution_id: &str) -> Result<Vec<PresetExpansion>> {
        let Some((workflows, catalog)) = self.network_presets.get() else {
            return Ok(Vec::new());
        };
        let run = Uuid::parse_str(execution_id)
            .context("Invalid execution_id format (expected UUID)")
            .map(ExecutionId)
            .map_err(invalid)?;
        let runs = &self.execution_repository;
        let Some(tenant_id) = runs
            .find_tenant_id_by_execution(run)
            .await
            .context("Failed to resolve workflow execution tenant")?
        else {
            return Ok(Vec::new());
        };
        let Some(record) = runs
            .find_by_id_for_tenant(&tenant_id, run)
            .await
            .context("Failed to load workflow execution")?
        else {
            return Ok(Vec::new());
        };
        let workflow = workflows
            .find_by_id_visible(&tenant_id, record.workflow_id)
            .await
            .context("Failed to load the run's workflow")?;
        Ok(workflow.map_or_else(Vec::new, |workflow| {
            workflow.spec.preset_expansions(catalog)
        }))
    }

    /// Release a run's execution token through `tokens` on its terminal
    /// event (X4). Wired once at startup, after the tool invocation service
    /// exists.
    pub fn set_execution_tokens(
        &self,
        tokens: Arc<dyn crate::domain::execution_token::ExecutionTokens>,
    ) {
        // OnceLock silently ignores a second set; the service is wired once at startup.
        let _ = self.execution_tokens.set(tokens);
    }

    /// Persist an execution-scoped event to the repository and publish it to the event bus.
    ///
    /// This helper encapsulates the two-step pattern used for all execution events:
    /// 1. Serialise the raw payload and append it to the event log via the repository.
    /// 2. Publish the mapped domain event to the in-process event bus for subscribers.
    ///
    /// # Arguments
    ///
    /// * `execution_id` - The execution this event belongs to.
    /// * `temporal_sequence_number` - The Temporal sequence number for ordering.
    /// * `event_type` - The string event type name.
    /// * `raw_payload` - The original Temporal payload to persist as JSON.
    /// * `iteration_number` - Optional iteration number associated with this event.
    /// * `domain_event` - The mapped domain event to publish after persistence.
    async fn persist_and_publish_execution_event(
        &self,
        execution_id: ExecutionId,
        temporal_sequence_number: i64,
        event_type: String,
        raw_payload: &TemporalEventPayload,
        iteration_number: Option<u8>,
        domain_event: crate::domain::events::ExecutionEvent,
    ) -> Result<()> {
        let serialized_payload = serde_json::to_value(raw_payload)
            .context("Failed to serialize TemporalEventPayload for persistence")?;

        self.execution_repository
            .append_event(
                execution_id,
                temporal_sequence_number,
                event_type,
                serialized_payload,
                iteration_number,
            )
            .await
            .context("Failed to persist execution event")?;

        self.event_bus.publish_execution_event(domain_event);
        Ok(())
    }

    async fn persist_workflow_event(
        &self,
        execution_id: ExecutionId,
        temporal_sequence_number: i64,
        event_type: String,
        raw_payload: &TemporalEventPayload,
        iteration_number: Option<u8>,
    ) -> Result<()> {
        self.execution_repository
            .append_event(
                execution_id,
                temporal_sequence_number,
                event_type,
                serde_json::to_value(raw_payload)?,
                iteration_number,
            )
            .await
            .context("Failed to persist execution event")?;

        Ok(())
    }

    /// End the record of a run its workflow engine does not know, as the
    /// run's own failure would. `false` when the record is gone or has ended.
    pub async fn end_without_engine(&self, execution_id: ExecutionId) -> Result<bool> {
        self.end_from_engine(execution_id, None).await
    }

    /// End the record of a run its workflow engine closed, as the engine
    /// closed it and as the run's own last event would have: completed,
    /// failed or cancelled, with the engine's reason and with what the run
    /// ended with. `false` when the record is gone or has ended.
    pub async fn end_as_engine_closed(
        &self,
        execution_id: ExecutionId,
        end: &EngineEnd,
    ) -> Result<bool> {
        self.end_from_engine(execution_id, Some(end)).await
    }

    async fn end_from_engine(
        &self,
        execution_id: ExecutionId,
        end: Option<&EngineEnd>,
    ) -> Result<bool> {
        let Some(tenant_id) = self
            .execution_repository
            .find_tenant_id_by_execution(execution_id)
            .await
            .context("Failed to resolve workflow execution tenant")?
        else {
            return Ok(false);
        };
        let Some(current) = self
            .execution_repository
            .find_by_id_for_tenant(&tenant_id, execution_id)
            .await
            .context("Failed to load workflow execution")?
        else {
            return Ok(false);
        };
        if matches!(
            current.status,
            ExecutionStatus::Completed | ExecutionStatus::Failed | ExecutionStatus::Cancelled
        ) {
            return Ok(false);
        }
        let (event_type, error) = engine_end_event(end);
        self.handle_event(TemporalEventPayload {
            event_type: event_type.to_string(),
            execution_id: execution_id.to_string(),
            temporal_sequence_number: ENDED_BY_ENGINE_SEQUENCE,
            workflow_id: Some(current.workflow_id.to_string()),
            error,
            final_blackboard: end.and_then(|end| end.final_blackboard.clone()),
            final_output: end.and_then(|end| end.final_output.clone()),
            timestamp: Utc::now().to_rfc3339(),
            ..Default::default()
        })
        .await?;
        Ok(true)
    }

    /// Tell the end of `execution_id` that stands on its record, as the event
    /// that ended it says it. For an end whose writer was answered an error
    /// after it was written, and that nobody sends again. A run that goes on
    /// has no end to tell, and an end with no event of its own was told by
    /// the cancel that made it.
    pub async fn tell_end_again(&self, execution_id: ExecutionId) -> Result<()> {
        let runs = &self.execution_repository;
        let Some(tenant_id) = runs
            .find_tenant_id_by_execution(execution_id)
            .await
            .context("Failed to resolve workflow execution tenant")?
        else {
            return Ok(());
        };
        let Some(current) = runs
            .find_by_id_for_tenant(&tenant_id, execution_id)
            .await
            .context("Failed to load workflow execution")?
        else {
            return Ok(());
        };
        for end in self.stored_ends(execution_id).await?.into_iter().rev() {
            // The end of a run that never started is stored in another form.
            let Ok(payload) = serde_json::from_value::<TemporalEventPayload>(end.payload) else {
                continue;
            };
            let event = TemporalEventMapper::to_domain_event(&payload)?;
            if end_told_by(&event).as_ref() == Some(&current.status) {
                self.event_bus.publish_workflow_event(event);
                return Ok(());
            }
        }
        Ok(())
    }

    /// The stored events of a run that end it, in sequence order.
    async fn stored_ends(
        &self,
        execution_id: ExecutionId,
    ) -> Result<Vec<crate::domain::workflow::WorkflowExecutionEventRecord>> {
        const PAGE: usize = 500;
        let mut ends = Vec::new();
        let mut offset = 0;
        loop {
            let page = self
                .execution_repository
                .find_events_by_execution(execution_id, PAGE, offset)
                .await
                .context("Failed to read the run's events")?;
            let read = page.len();
            ends.extend(page.into_iter().filter(|event| ends_run(&event.event_type)));
            if read < PAGE {
                return Ok(ends);
            }
            offset += read;
        }
    }

    /// Whether another event than `payload` ended the run and was applied to
    /// the end, so that it was told. One that `payload` names as missing was
    /// stored and not applied to the end.
    async fn ended_by_another(
        &self,
        execution_id: ExecutionId,
        payload: &TemporalEventPayload,
    ) -> Result<bool> {
        let ends = self.stored_ends(execution_id).await?;
        Ok(ends.iter().any(|end| {
            end.sequence != payload.temporal_sequence_number
                && !payload
                    .missing_events
                    .iter()
                    .any(|gap| (gap.first..=gap.last).contains(&end.sequence))
        }))
    }

    /// End the record of `parent`'s child run as failed, when the child told
    /// no end of its own: it may have failed before its first event (aa
    /// ITEM-448).
    async fn end_failed_child(
        &self,
        parent: ExecutionId,
        child: ExecutionId,
        payload: &TemporalEventPayload,
    ) -> Result<()> {
        let Some(tenant_id) = self
            .execution_repository
            .find_tenant_id_by_execution(parent)
            .await
            .context("Failed to resolve workflow execution tenant")?
        else {
            return Ok(());
        };
        let recorded = self
            .execution_repository
            .find_by_id_for_tenant(&tenant_id, child)
            .await
            .context("Failed to load the sub-workflow's run")?;
        let ended = recorded.is_none_or(|run| {
            run.parent_execution_id != Some(parent)
                || matches!(
                    run.status,
                    ExecutionStatus::Completed
                        | ExecutionStatus::Failed
                        | ExecutionStatus::Cancelled
                )
        });
        if ended {
            return Ok(());
        }
        StandardCompleteWorkflowExecutionUseCase::new(
            self.execution_repository.clone(),
            self.event_bus.clone(),
        )
        .complete_execution_for_tenant(
            &tenant_id,
            CompleteWorkflowExecutionRequest {
                execution_id: child.to_string(),
                status: CompletionStatus::Failed,
                final_blackboard: None,
                final_output: None,
                error_reason: payload.error.clone(),
                artifacts: None,
                final_state: None,
            },
        )
        .await?;
        Ok(())
    }

    /// Store the failure of `child` in the events of the run that started it
    /// without waiting for it (AEGIS ADR-065 D5), and answer the event to
    /// publish. The worker tells it to a run that waits, and nobody else would
    /// tell this one, which may have ended. `None` for any other run, and
    /// where `end` is no failure.
    async fn store_unwaited_failure(
        &self,
        child: &crate::domain::workflow::WorkflowExecution,
        end: &WorkflowEvent,
    ) -> Result<Option<WorkflowEvent>> {
        const MODE: &str = "fire_and_forget";
        let (
            Some(parent),
            WorkflowEvent::WorkflowExecutionFailed {
                reason, failed_at, ..
            },
        ) = (child.parent_execution_id, end)
        else {
            return Ok(None);
        };
        let child_id = child.id.to_string();
        let started = self
            .execution_repository
            .find_step_events(parent)
            .await
            .context("Failed to read how a sub-workflow was started")?
            .into_iter()
            .find(|event| {
                event.event_type == EVENT_TYPE_SUBWORKFLOW_TRIGGERED
                    && event.payload["child_execution_id"] == child_id
                    && event.payload["mode"] == MODE
            });
        let Some(started) = started else {
            return Ok(None);
        };
        let state = started.payload["parent_state_name"].as_str();
        let sequence = child_failure_sequence(child.id);
        let failed = TemporalEventPayload {
            event_type: "SubworkflowFailed".to_string(),
            execution_id: parent.to_string(),
            temporal_sequence_number: sequence,
            error: Some(reason.to_string()),
            child_execution_id: Some(child_id),
            mode: Some(MODE.to_string()),
            parent_state_name: state.map(str::to_string),
            timestamp: failed_at.to_rfc3339(),
            ..Default::default()
        };
        self.persist_workflow_event(parent, sequence, failed.event_type.clone(), &failed, None)
            .await?;
        Ok(Some(WorkflowEvent::SubworkflowFailed {
            parent_execution_id: parent,
            child_execution_id: child.id,
            reason: reason.to_string(),
            failed_at: *failed_at,
        }))
    }

    async fn reconcile_terminal_workflow_event(
        &self,
        execution_id: ExecutionId,
        payload: &TemporalEventPayload,
        domain_event: &WorkflowEvent,
    ) -> Result<()> {
        let tenant_id = self
            .execution_repository
            .find_tenant_id_by_execution(execution_id)
            .await
            .context("Failed to resolve workflow execution tenant")?
            .ok_or_else(|| anyhow!("Workflow execution not found: {}", execution_id.0))?;

        // A run ends once: after WorkflowStateVisitLimitExceeded the worker of
        // `temporal-visit-limit-terminal` also sends WorkflowExecutionFailed,
        // and a cancel may have ended the record first. A terminal event for an
        // execution already terminal changes nothing on the record.
        let current = self
            .execution_repository
            .find_by_id_for_tenant(&tenant_id, execution_id)
            .await
            .context("Failed to load workflow execution")?
            .ok_or_else(|| anyhow!("Workflow execution not found: {}", execution_id.0))?;
        // AEGIS ADR-147 Update `execution-token-2026-10-17` X4: the run's
        // end revokes its execution token (`tokens.revoke_execution`, with
        // the binding that minted it) and deletes its secret, whichever
        // terminal event comes first; a run that holds none has nothing to
        // release.
        // A run that names a workspace and no tree holds one too (Update
        // `run-without-a-tree-2026-12-31`, W2).
        let named = [
            crate::domain::run_tree::TREES_INPUT_KEY,
            crate::domain::run_tree::CARBON_FORGE_INPUT_KEY,
        ]
        .into_iter()
        .any(|key| current.input.get(key).is_some());
        if let (Some(tokens), true) = (self.execution_tokens.get(), named) {
            // AEGIS ADR-147 Update `issuer-mint-2026-12-22`: a token Carbon
            // Forge granted to the issuer for a workload's run revokes itself.
            match (
                &current.initiating_identity_kind,
                current.initiating_user_sub.as_deref(),
            ) {
                (Some(crate::domain::iam::IdentityKind::Workload { .. }), Some(workload)) => {
                    tokens
                        .release_issued_for_run(&tenant_id, workload, execution_id.0)
                        .await;
                }
                (_, person) => {
                    tokens
                        .release_for_run(
                            &tenant_id,
                            person,
                            execution_id.0,
                            &crate::domain::execution::ExecutionContexts::from_value(
                                current
                                    .input
                                    .get(crate::domain::execution::CONTEXTS_INPUT_KEY),
                            ),
                        )
                        .await;
                }
            }
        }
        if matches!(
            current.status,
            ExecutionStatus::Completed | ExecutionStatus::Failed | ExecutionStatus::Cancelled
        ) {
            // An event applied to the end is not handled again. So where the
            // record ends as this event says and no other event ended it, this
            // one did, in a call that failed after the write and before the
            // end was told: it is told now. The metrics leave such a run out.
            let untold = end_told_by(domain_event).as_ref() == Some(&current.status)
                && !self.ended_by_another(execution_id, payload).await?;
            if untold {
                let failure = self.store_unwaited_failure(&current, domain_event).await?;
                self.event_bus.publish_workflow_event(domain_event.clone());
                if let Some(failure) = failure {
                    self.event_bus.publish_workflow_event(failure);
                }
            }
            tracing::info!(
                execution_id = %execution_id.0,
                status = ?current.status,
                event_type = %payload.event_type,
                told = untold,
                "Workflow execution already terminal; its record is left as it is"
            );
            return Ok(());
        }

        // Stored before the child's end is written, so an event that fails in
        // between tells it when it comes again.
        let failure_to_tell = self.store_unwaited_failure(&current, domain_event).await?;

        let completion_request = match domain_event {
            WorkflowEvent::WorkflowExecutionCompleted { .. } => CompleteWorkflowExecutionRequest {
                execution_id: execution_id.to_string(),
                status: CompletionStatus::Success,
                final_blackboard: payload.final_blackboard.clone(),
                final_output: payload.final_output.clone(),
                error_reason: None,
                artifacts: payload
                    .artifacts
                    .as_ref()
                    .map(|artifacts| serde_json::json!(artifacts)),
                final_state: payload.state_name.clone(),
            },
            WorkflowEvent::WorkflowExecutionFailed { reason, .. } => {
                CompleteWorkflowExecutionRequest {
                    execution_id: execution_id.to_string(),
                    status: CompletionStatus::Failed,
                    final_blackboard: payload.final_blackboard.clone(),
                    final_output: payload.final_output.clone(),
                    error_reason: Some(reason.clone()),
                    artifacts: None,
                    final_state: payload.state_name.clone(),
                }
            }
            // A cancellation the worker made names why, such as the run that
            // superseded this one in its concurrency group (AEGIS ADR-050
            // Update E4).
            WorkflowEvent::WorkflowExecutionCancelled { .. } => CompleteWorkflowExecutionRequest {
                execution_id: execution_id.to_string(),
                status: CompletionStatus::Cancelled,
                final_blackboard: payload.final_blackboard.clone(),
                final_output: None,
                error_reason: payload.error.clone(),
                artifacts: None,
                final_state: payload.state_name.clone(),
            },
            _ => unreachable!("non-terminal workflow event passed to terminal reconciler"),
        };

        StandardCompleteWorkflowExecutionUseCase::new(
            self.execution_repository.clone(),
            self.event_bus.clone(),
        )
        .complete_execution_for_tenant(&tenant_id, completion_request)
        .await?;
        if let Some(failure) = failure_to_tell {
            self.event_bus.publish_workflow_event(failure);
        }

        Ok(())
    }

    /// Move a running workflow execution to the state the worker entered, so
    /// the row's `current_state` and `last_transition_at` follow the FSM as
    /// ADR-015's engine saves them on every transition. The worker's terminal
    /// events name no state, so the row ends at the last state entered. An
    /// execution already terminal is left alone: a late event changes nothing.
    /// The edge host the run's record names. The worker does not know it. A
    /// record that cannot be read costs a step's event its host, never the
    /// event.
    async fn edge_of(&self, execution_id: ExecutionId) -> Option<Uuid> {
        let runs = &self.execution_repository;
        let tenant_id = runs.find_tenant_id_by_execution(execution_id).await;
        let run = match tenant_id {
            Ok(Some(tenant_id)) => runs.find_by_id_for_tenant(&tenant_id, execution_id).await,
            Ok(None) => Ok(None),
            Err(e) => Err(e),
        };
        match run {
            Ok(run) => run?.edge_id,
            Err(e) => {
                tracing::warn!(run = %execution_id, error = %e, "a step's event does not say where it ran: its run was not read");
                None
            }
        }
    }

    /// Add `state_name` to the run's running states, or remove it (AEGIS
    /// ADR-015 Update of 2026-12-19, `needs`, item 9), each in one statement
    /// so states entered at once on parallel branches are all kept.
    async fn keep_running(
        &self,
        execution_id: ExecutionId,
        state_name: &str,
        entered: bool,
    ) -> Result<()> {
        let tenant_id = self
            .execution_repository
            .find_tenant_id_by_execution(execution_id)
            .await
            .context("Failed to resolve workflow execution tenant")?
            .ok_or_else(|| anyhow!("Workflow execution not found: {}", execution_id.0))?;
        let state = StateName::new(state_name).context("Invalid state_name")?;
        if entered {
            self.execution_repository
                .add_running_state(&tenant_id, execution_id, &state)
                .await
        } else {
            self.execution_repository
                .remove_running_state(&tenant_id, execution_id, &state)
                .await
        }
        .context("Failed to keep the run's running states")?;
        Ok(())
    }

    async fn record_state_entered(
        &self,
        execution_id: ExecutionId,
        state_name: &str,
    ) -> Result<()> {
        let tenant_id = self
            .execution_repository
            .find_tenant_id_by_execution(execution_id)
            .await
            .context("Failed to resolve workflow execution tenant")?
            .ok_or_else(|| anyhow!("Workflow execution not found: {}", execution_id.0))?;
        let mut execution = self
            .execution_repository
            .find_by_id_for_tenant(&tenant_id, execution_id)
            .await
            .context("Failed to load workflow execution")?
            .ok_or_else(|| anyhow!("Workflow execution not found: {}", execution_id.0))?;
        if matches!(
            execution.status,
            ExecutionStatus::Completed | ExecutionStatus::Failed | ExecutionStatus::Cancelled
        ) {
            tracing::info!(
                execution_id = %execution_id.0,
                status = ?execution.status,
                state_name = %state_name,
                "Workflow execution already terminal; state entered changes nothing"
            );
            return Ok(());
        }
        let state = StateName::new(state_name)
            .context("Invalid state_name in WorkflowStateEntered event")?;
        execution.transition_to(state);
        // The run may have ended since its record was read: its end does not
        // wait for this event.
        let saved = self
            .execution_repository
            .save_unfinished(&tenant_id, &execution)
            .await
            .context("Failed to persist the state entered")?;
        if !saved {
            tracing::info!(
                execution_id = %execution_id.0,
                state_name = %state_name,
                "Workflow execution ended meanwhile; state entered changes nothing"
            );
        }
        Ok(())
    }

    /// [`Self::handle_event`], ended at `deadline` with
    /// [`EventDeadlineExceeded`] when it has not finished: a statement
    /// waiting on a lock, or a call downstream that never answers, then
    /// fails the request instead of holding the worker's publish to its
    /// activity's limit. Ending it part-way is safe: the worker sends the
    /// event again, the append ignores a sequence already stored, and a
    /// terminal event for a run already terminal leaves its record alone and
    /// tells the end that was not told.
    pub async fn handle_event_within(
        &self,
        payload: TemporalEventPayload,
        deadline: std::time::Duration,
    ) -> Result<String> {
        let event_type = payload.event_type.clone();
        let execution_id = payload.execution_id.clone();
        match tokio::time::timeout(deadline, self.handle_event(payload)).await {
            Ok(handled) => handled,
            Err(_) => Err(EventDeadlineExceeded {
                event_type,
                execution_id,
                deadline,
            }
            .into()),
        }
    }

    /// Process incoming event from Temporal worker
    ///
    /// # Arguments
    ///
    /// * `payload` - Raw event payload from Temporal worker
    ///
    /// # Returns
    ///
    /// Parsed domain event ID (execution_id) on success
    ///
    /// # Errors
    ///
    /// - [`InvalidEvent`]: an invalid format, an unrecognized event type or a
    ///   missing required field. Nothing of the event was kept.
    /// - Any other error: the event was not applied, or in part. Handled again,
    ///   it is applied once: the append ignores a sequence already stored, what
    ///   the run's record holds is set and not added to, and the bus is told
    ///   last.
    pub async fn handle_event(&self, payload: TemporalEventPayload) -> Result<String> {
        let mut payload = without_nul(payload)?;
        payload.network_presets = match payload.event_type.as_str() {
            "WorkflowExecutionStarted" => self.presets_of(&payload.execution_id).await?,
            _ => Vec::new(),
        };

        // Special case for RefinementApplied execution event
        if payload.event_type == EVENT_TYPE_REFINEMENT_APPLIED {
            let (execution_id, iteration_number, domain_event) =
                refinement_applied(&payload).map_err(invalid)?;

            self.persist_and_publish_execution_event(
                execution_id,
                payload.temporal_sequence_number,
                payload.event_type.clone(),
                &payload,
                Some(iteration_number),
                domain_event,
            )
            .await?;

            return Ok(payload.execution_id.clone());
        }

        // A run waiting for its concurrency group (AEGIS ADR-050 Update E4)
        // stands in its event list with the group and the holder; the run's
        // record does not change while it waits.
        if payload.event_type == EVENT_TYPE_WORKFLOW_CONCURRENCY_WAITING {
            let execution_id = ExecutionId(
                Uuid::parse_str(&payload.execution_id)
                    .context("Invalid execution_id for WorkflowConcurrencyWaiting event")
                    .map_err(invalid)?,
            );
            if payload.group.as_deref().unwrap_or_default().is_empty()
                || payload.holder_execution_id.is_none()
            {
                return Err(invalid(anyhow!(
                    "WorkflowConcurrencyWaiting requires group and holder_execution_id"
                )));
            }
            self.persist_workflow_event(
                execution_id,
                payload.temporal_sequence_number,
                payload.event_type.clone(),
                &payload,
                None,
            )
            .await?;
            return Ok(payload.execution_id.clone());
        }

        // Special case for ContainerRun events — these belong to ContainerRunEvent, not
        // WorkflowEvent, so they bypass the TemporalEventMapper entirely and are published
        // directly to the event bus via publish_container_run_event.
        if matches!(
            payload.event_type.as_str(),
            EVENT_TYPE_CONTAINER_RUN_STARTED
                | EVENT_TYPE_CONTAINER_RUN_COMPLETED
                | EVENT_TYPE_CONTAINER_RUN_FAILED
        ) {
            let execution_id = ExecutionId(
                Uuid::parse_str(&payload.execution_id)
                    .context("Invalid execution_id for ContainerRun event")
                    .map_err(invalid)?,
            );
            let timestamp = DateTime::parse_from_rfc3339(&payload.timestamp)
                .context("Invalid timestamp for ContainerRun event")
                .map_err(invalid)?
                .with_timezone(&Utc);
            let state_name = payload.state_name.clone().unwrap_or_default();
            let edge_id = self.edge_of(execution_id).await;

            let container_event = match payload.event_type.as_str() {
                EVENT_TYPE_CONTAINER_RUN_STARTED => ContainerRunEvent::ContainerRunStarted {
                    execution_id,
                    state_name,
                    step_name: payload.name.clone().unwrap_or_default(),
                    image: payload.image.clone().unwrap_or_default(),
                    command: vec![],
                    started_at: timestamp,
                    edge_id,
                },
                EVENT_TYPE_CONTAINER_RUN_COMPLETED => ContainerRunEvent::ContainerRunCompleted {
                    execution_id,
                    state_name,
                    step_name: payload.name.clone().unwrap_or_default(),
                    exit_code: payload.exit_code.unwrap_or(0),
                    stdout_bytes: 0,
                    stderr_bytes: 0,
                    duration_ms: payload.duration_ms.unwrap_or(0),
                    completed_at: timestamp,
                    edge_id,
                },
                EVENT_TYPE_CONTAINER_RUN_FAILED => {
                    let reason = match payload.exit_code {
                        Some(code) => ContainerRunFailureReason::NonZeroExitCode { code },
                        None => ContainerRunFailureReason::ResourceExhausted {
                            detail: payload
                                .error
                                .clone()
                                .or_else(|| payload.stderr.clone())
                                .unwrap_or_default(),
                        },
                    };
                    ContainerRunEvent::ContainerRunFailed {
                        execution_id,
                        state_name,
                        step_name: payload.name.clone().unwrap_or_default(),
                        reason,
                        failed_at: timestamp,
                        edge_id,
                    }
                }
                _ => unreachable!(),
            };

            self.event_bus.publish_container_run_event(container_event);
            return Ok(payload.execution_id.clone());
        }

        // The worker starts the child once this event is answered, and the
        // child's own events are taken only for a recorded run.
        if payload.event_type == EVENT_TYPE_SUBWORKFLOW_TRIGGERED {
            self.record_subworkflow(&payload).await?;
        }

        // Step 1: Map external event to domain event (ACL)
        let domain_event = TemporalEventMapper::to_domain_event(&payload)
            .context("Failed to map Temporal event to domain event")
            .map_err(invalid)?;
        // A state's name is read again once the event is stored: one that names
        // no state is refused before anything of it is kept. A gate's request
        // may name none.
        if !matches!(
            domain_event,
            WorkflowEvent::WorkflowHumanInputRequested { .. }
        ) {
            if let Some(state_name) = &payload.state_name {
                StateName::new(state_name)
                    .with_context(|| format!("Invalid state_name in {} event", payload.event_type))
                    .map_err(invalid)?;
            }
        }

        // All remaining workflow events are execution-scoped and carry an execution_id.
        let execution_id_obj = match &domain_event {
            WorkflowEvent::WorkflowExecutionStarted { execution_id, .. }
            | WorkflowEvent::WorkflowStateEntered { execution_id, .. }
            | WorkflowEvent::WorkflowHumanInputRequested { execution_id, .. }
            | WorkflowEvent::WorkflowStateExited { execution_id, .. }
            | WorkflowEvent::WorkflowIterationStarted { execution_id, .. }
            | WorkflowEvent::WorkflowIterationCompleted { execution_id, .. }
            | WorkflowEvent::WorkflowIterationFailed { execution_id, .. }
            | WorkflowEvent::WorkflowExecutionCompleted { execution_id, .. }
            | WorkflowEvent::WorkflowExecutionFailed { execution_id, .. }
            | WorkflowEvent::WorkflowExecutionCancelled { execution_id, .. } => *execution_id,
            WorkflowEvent::SubworkflowTriggered {
                parent_execution_id,
                ..
            }
            | WorkflowEvent::SubworkflowCompleted {
                parent_execution_id,
                ..
            }
            | WorkflowEvent::SubworkflowFailed {
                parent_execution_id,
                ..
            } => *parent_execution_id,
            WorkflowEvent::IntentExecutionPipelineStarted { .. }
            | WorkflowEvent::IntentExecutionPipelineCompleted { .. }
            | WorkflowEvent::IntentExecutionPipelineFailed { .. }
            | WorkflowEvent::WorkflowRegistered { .. }
            | WorkflowEvent::WorkflowScopeChanged { .. }
            | WorkflowEvent::WorkflowRemoved { .. } => {
                return Err(invalid(anyhow!(
                    "the temporal worker reports no {} event",
                    payload.event_type
                )));
            }
        };

        // Step 2: Persist event to the repository for event sourcing
        self.persist_workflow_event(
            execution_id_obj,
            payload.temporal_sequence_number,
            payload.event_type.clone(),
            &payload,
            payload.iteration_number,
        )
        .await?;

        // Step 3: Reconcile terminal state before publishing, otherwise publish directly.
        match &domain_event {
            WorkflowEvent::WorkflowExecutionCompleted { .. }
            | WorkflowEvent::WorkflowExecutionFailed { .. }
            | WorkflowEvent::WorkflowExecutionCancelled { .. } => {
                self.reconcile_terminal_workflow_event(execution_id_obj, &payload, &domain_event)
                    .await?;
            }
            WorkflowEvent::WorkflowStateEntered { state_name, .. } => {
                self.record_state_entered(execution_id_obj, state_name)
                    .await?;
                self.keep_running(execution_id_obj, state_name, true)
                    .await?;
                self.event_bus.publish_workflow_event(domain_event.clone());
            }
            WorkflowEvent::WorkflowStateExited { state_name, .. } => {
                self.keep_running(execution_id_obj, state_name, false)
                    .await?;
                self.event_bus.publish_workflow_event(domain_event.clone());
            }
            WorkflowEvent::SubworkflowFailed {
                child_execution_id, ..
            } => {
                self.end_failed_child(execution_id_obj, *child_execution_id, &payload)
                    .await?;
                self.event_bus.publish_workflow_event(domain_event.clone());
            }
            _ => self.event_bus.publish_workflow_event(domain_event.clone()),
        }

        // Step 4: Return execution ID for response
        Ok(execution_id_obj.0.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::events::{ExecutionEvent, WorkflowEvent};
    use crate::domain::execution::ExecutionId;
    use crate::domain::repository::{RepositoryError, WorkflowExecutionRepository};
    use crate::domain::tenant::TenantId;
    use crate::domain::workflow::{
        StateKind, StateName, TransitionCondition, TransitionRule, Workflow, WorkflowExecution,
        WorkflowMetadata, WorkflowSpec, WorkflowState,
    };
    use crate::infrastructure::event_bus::DomainEvent;
    use crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository;
    use async_trait::async_trait;
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn test_map_workflow_execution_started() {
        let payload = TemporalEventPayload {
            event_type: "WorkflowExecutionStarted".to_string(),
            execution_id: "550e8400-e29b-41d4-a716-446655440000".to_string(),
            temporal_sequence_number: 1,
            workflow_id: Some("123e4567-e89b-12d3-a456-426614174000".to_string()),
            state_name: None,
            output: None,
            error: None,
            iteration_number: None,
            final_blackboard: None,
            artifacts: None,
            agent_id: None,
            code_diff: None,
            parent_execution_id: None,
            child_execution_id: None,
            child_workflow_id: None,
            mode: None,
            result_key: None,
            parent_state_name: None,
            timestamp: "2026-02-19T12:00:00Z".to_string(),
            ..Default::default()
        };

        let event = TemporalEventMapper::to_domain_event(&payload).unwrap();
        assert!(
            matches!(event, WorkflowEvent::WorkflowExecutionStarted { .. }),
            "Expected WorkflowExecutionStarted, got {event:?}"
        );
        let WorkflowEvent::WorkflowExecutionStarted { execution_id, .. } = event else {
            return;
        };
        assert_eq!(
            execution_id.0.to_string(),
            "550e8400-e29b-41d4-a716-446655440000"
        );
    }

    #[test]
    fn test_map_invalid_execution_id() {
        let payload = TemporalEventPayload {
            event_type: "WorkflowExecutionStarted".to_string(),
            execution_id: "not-a-uuid".to_string(),
            temporal_sequence_number: 2,
            workflow_id: None,
            state_name: None,
            output: None,
            error: None,
            iteration_number: None,
            final_blackboard: None,
            artifacts: None,
            agent_id: None,
            code_diff: None,
            parent_execution_id: None,
            child_execution_id: None,
            child_workflow_id: None,
            mode: None,
            result_key: None,
            parent_state_name: None,
            timestamp: "2026-02-19T12:00:00Z".to_string(),
            ..Default::default()
        };

        let result = TemporalEventMapper::to_domain_event(&payload);
        assert!(result.is_err());
    }

    #[test]
    fn test_map_unknown_event_type() {
        let payload = TemporalEventPayload {
            event_type: "UnknownEvent".to_string(),
            execution_id: "550e8400-e29b-41d4-a716-446655440000".to_string(),
            temporal_sequence_number: 3,
            workflow_id: None,
            state_name: None,
            output: None,
            error: None,
            iteration_number: None,
            final_blackboard: None,
            artifacts: None,
            agent_id: None,
            code_diff: None,
            parent_execution_id: None,
            child_execution_id: None,
            child_workflow_id: None,
            mode: None,
            result_key: None,
            parent_state_name: None,
            timestamp: "2026-02-19T12:00:00Z".to_string(),
            ..Default::default()
        };

        let result = TemporalEventMapper::to_domain_event(&payload);
        assert!(result.is_err());
    }

    #[test]
    fn test_map_state_entered_requires_state_name() {
        let payload = TemporalEventPayload {
            event_type: "WorkflowStateEntered".to_string(),
            execution_id: "550e8400-e29b-41d4-a716-446655440000".to_string(),
            temporal_sequence_number: 10,
            workflow_id: None,
            state_name: None,
            output: None,
            error: None,
            iteration_number: None,
            final_blackboard: None,
            artifacts: None,
            agent_id: None,
            code_diff: None,
            parent_execution_id: None,
            child_execution_id: None,
            child_workflow_id: None,
            mode: None,
            result_key: None,
            parent_state_name: None,
            timestamp: "2026-02-19T12:00:00Z".to_string(),
            ..Default::default()
        };

        let err = TemporalEventMapper::to_domain_event(&payload).unwrap_err();
        assert!(err.to_string().contains("state_name required"));
    }

    #[test]
    fn test_map_state_exited_requires_output() {
        let payload = TemporalEventPayload {
            event_type: "WorkflowStateExited".to_string(),
            execution_id: "550e8400-e29b-41d4-a716-446655440000".to_string(),
            temporal_sequence_number: 11,
            workflow_id: None,
            state_name: Some("BUILD".to_string()),
            output: None,
            error: None,
            iteration_number: None,
            final_blackboard: None,
            artifacts: None,
            agent_id: None,
            code_diff: None,
            parent_execution_id: None,
            child_execution_id: None,
            child_workflow_id: None,
            mode: None,
            result_key: None,
            parent_state_name: None,
            timestamp: "2026-02-19T12:00:00Z".to_string(),
            ..Default::default()
        };

        let err = TemporalEventMapper::to_domain_event(&payload).unwrap_err();
        assert!(err.to_string().contains("output required"));
    }

    /// A store whose append fails, or never answers when `hang`, as a
    /// statement waiting on a lock does.
    struct FailingAppendRepo {
        hang: bool,
    }

    #[async_trait]
    impl WorkflowExecutionRepository for FailingAppendRepo {
        async fn add_running_state(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            _execution_id: crate::domain::execution::ExecutionId,
            _state: &crate::domain::workflow::StateName,
        ) -> Result<(), crate::domain::repository::RepositoryError> {
            Ok(())
        }

        async fn remove_running_state(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            _execution_id: crate::domain::execution::ExecutionId,
            _state: &crate::domain::workflow::StateName,
        ) -> Result<(), crate::domain::repository::RepositoryError> {
            Ok(())
        }
        async fn find_tenant_id_by_execution(
            &self,
            _id: ExecutionId,
        ) -> Result<Option<TenantId>, RepositoryError> {
            Ok(None)
        }

        async fn save_for_tenant(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            _execution: &crate::domain::workflow::WorkflowExecution,
        ) -> Result<(), RepositoryError> {
            Ok(())
        }

        async fn find_by_id_for_tenant(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            _id: ExecutionId,
        ) -> Result<Option<crate::domain::workflow::WorkflowExecution>, RepositoryError> {
            Ok(None)
        }

        async fn find_active_for_tenant(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
        ) -> Result<Vec<crate::domain::workflow::WorkflowExecution>, RepositoryError> {
            Ok(vec![])
        }

        async fn find_by_workflow_for_tenant(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            _workflow_id: crate::domain::workflow::WorkflowId,
            _limit: usize,
            _offset: usize,
        ) -> Result<Vec<crate::domain::workflow::WorkflowExecution>, RepositoryError> {
            Ok(vec![])
        }

        async fn update_temporal_linkage_for_tenant(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            _execution_id: ExecutionId,
            _temporal_workflow_id: &str,
            _temporal_run_id: &str,
        ) -> Result<(), RepositoryError> {
            Ok(())
        }

        async fn append_event(
            &self,
            _execution_id: ExecutionId,
            _sequence_number: i64,
            _event_type: String,
            _payload: serde_json::Value,
            _iteration_number: Option<u8>,
        ) -> Result<(), RepositoryError> {
            if self.hang {
                std::future::pending::<()>().await;
            }
            Err(RepositoryError::Database("append failed".to_string()))
        }

        async fn find_events_by_execution(
            &self,
            _id: ExecutionId,
            _limit: usize,
            _offset: usize,
        ) -> Result<Vec<crate::domain::workflow::WorkflowExecutionEventRecord>, RepositoryError>
        {
            Ok(vec![])
        }

        async fn count_by_workflow_for_tenant(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            _workflow_id: crate::domain::workflow::WorkflowId,
        ) -> Result<i64, RepositoryError> {
            Ok(0)
        }

        async fn list_paginated_for_tenant(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            _limit: usize,
            _offset: usize,
        ) -> Result<Vec<crate::domain::workflow::WorkflowExecution>, RepositoryError> {
            Ok(vec![])
        }

        async fn list_paginated_all(
            &self,
            _limit: usize,
            _offset: usize,
        ) -> Result<Vec<crate::domain::workflow::WorkflowExecution>, RepositoryError> {
            Ok(vec![])
        }
    }

    /// An event whose handling waits on something that never answers (run
    /// f6e31891's publish on 2026-12-13 waited ten minutes on core) ends at
    /// its deadline with [`EventDeadlineExceeded`], naming the event, so the
    /// route answers and the worker retries.
    #[tokio::test]
    async fn an_event_whose_handling_never_finishes_ends_at_its_deadline() {
        let listener = TemporalEventListener::new(
            Arc::new(EventBus::new(16)),
            Arc::new(FailingAppendRepo { hang: true }),
        );
        let payload = TemporalEventPayload {
            event_type: "WorkflowStateEntered".to_string(),
            execution_id: "f6e31891-0000-4000-8000-000000000000".to_string(),
            temporal_sequence_number: 7,
            workflow_id: Some("123e4567-e89b-12d3-a456-426614174000".to_string()),
            state_name: Some("REFRESH".to_string()),
            timestamp: "2026-12-13T10:28:53Z".to_string(),
            ..Default::default()
        };
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            listener.handle_event_within(payload, std::time::Duration::from_millis(100)),
        )
        .await
        .expect("handling ran past its deadline");
        let error = outcome.expect_err("an event that never finished was handled");
        let exceeded = error
            .downcast_ref::<EventDeadlineExceeded>()
            .unwrap_or_else(|| panic!("not a deadline error: {error:#}"));
        assert_eq!(exceeded.event_type, "WorkflowStateEntered");
        assert_eq!(
            exceeded.execution_id,
            "f6e31891-0000-4000-8000-000000000000"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[tokio::test]
    async fn test_handle_event_persists_and_publishes_workflow_event() {
        let event_bus = Arc::new(EventBus::new(16));
        let repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let listener = TemporalEventListener::new(event_bus.clone(), repo);
        let mut receiver = event_bus.subscribe();

        let payload = TemporalEventPayload {
            event_type: "WorkflowExecutionStarted".to_string(),
            execution_id: "550e8400-e29b-41d4-a716-446655440000".to_string(),
            temporal_sequence_number: 99,
            workflow_id: Some("123e4567-e89b-12d3-a456-426614174000".to_string()),
            state_name: None,
            output: None,
            error: None,
            iteration_number: None,
            final_blackboard: None,
            artifacts: None,
            agent_id: None,
            code_diff: None,
            parent_execution_id: None,
            child_execution_id: None,
            child_workflow_id: None,
            mode: None,
            result_key: None,
            parent_state_name: None,
            timestamp: "2026-02-19T12:00:00Z".to_string(),
            ..Default::default()
        };

        let result_id = listener.handle_event(payload).await.unwrap();
        assert_eq!(result_id, "550e8400-e29b-41d4-a716-446655440000");

        match receiver.recv().await.unwrap() {
            DomainEvent::Workflow(WorkflowEvent::WorkflowExecutionStarted {
                execution_id, ..
            }) => {
                assert_eq!(execution_id.0.to_string(), result_id);
            }
            other => panic!("expected workflow event, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_handle_event_refinement_applied_publishes_execution_event() {
        let event_bus = Arc::new(EventBus::new(16));
        let repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let listener = TemporalEventListener::new(event_bus.clone(), repo);
        let mut receiver = event_bus.subscribe();

        let payload = TemporalEventPayload {
            event_type: "RefinementApplied".to_string(),
            execution_id: "550e8400-e29b-41d4-a716-446655440000".to_string(),
            temporal_sequence_number: 5,
            workflow_id: None,
            state_name: None,
            output: None,
            error: None,
            iteration_number: Some(2),
            final_blackboard: None,
            artifacts: None,
            agent_id: Some("123e4567-e89b-12d3-a456-426614174000".to_string()),
            code_diff: Some(serde_json::json!("updated prompt")),
            parent_execution_id: None,
            child_execution_id: None,
            child_workflow_id: None,
            mode: None,
            result_key: None,
            parent_state_name: None,
            timestamp: "2026-02-19T12:00:00Z".to_string(),
            ..Default::default()
        };

        let result_id = listener.handle_event(payload).await.unwrap();
        assert_eq!(result_id, "550e8400-e29b-41d4-a716-446655440000");

        match receiver.recv().await.unwrap() {
            DomainEvent::Execution(ExecutionEvent::RefinementApplied {
                execution_id,
                iteration_number,
                ..
            }) => {
                assert_eq!(execution_id.0.to_string(), result_id);
                assert_eq!(iteration_number, 2);
            }
            other => panic!("expected execution refinement event, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_handle_event_does_not_publish_when_append_fails() {
        let event_bus = Arc::new(EventBus::new(16));
        let listener = TemporalEventListener::new(
            event_bus.clone(),
            Arc::new(FailingAppendRepo { hang: false }),
        );
        let mut receiver = event_bus.subscribe();

        let payload = TemporalEventPayload {
            event_type: "WorkflowExecutionStarted".to_string(),
            execution_id: "550e8400-e29b-41d4-a716-446655440000".to_string(),
            temporal_sequence_number: 12,
            workflow_id: Some("123e4567-e89b-12d3-a456-426614174000".to_string()),
            state_name: None,
            output: None,
            error: None,
            iteration_number: None,
            final_blackboard: None,
            artifacts: None,
            agent_id: None,
            code_diff: None,
            parent_execution_id: None,
            child_execution_id: None,
            child_workflow_id: None,
            mode: None,
            result_key: None,
            parent_state_name: None,
            timestamp: "2026-02-19T12:00:00Z".to_string(),
            ..Default::default()
        };

        let err = listener.handle_event(payload).await.unwrap_err();
        assert!(err
            .to_string()
            .contains("Failed to persist execution event"));
        assert!(receiver.try_recv().is_err());
    }

    /// AEGIS ADR-169 D5: the hosts a run's presets stand for on this node are
    /// kept with its start event, each preset once. What a worker says of them
    /// is not taken.
    #[tokio::test]
    async fn the_start_event_keeps_what_the_runs_presets_expand_to() {
        use crate::domain::network_policy::{PresetCatalog, PresetExpansion};
        use crate::domain::repository::WorkflowRepository;
        use crate::infrastructure::repositories::InMemoryWorkflowRepository;
        use crate::infrastructure::workflow_parser::WorkflowParser;

        let workflow = WorkflowParser::parse_yaml(
            r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: with-presets
spec:
  initial_state: ONE
  network:
    egress:
      - preset: mirror
      - preset: apt-debian
      - preset: not-of-this-node
  states:
    ONE:
      kind: ContainerRun
      name: one
      image: "alpine:3.20"
      command: ["true"]
      network:
        egress:
          - preset: mirror
          - preset: not-of-this-node
      transitions: []
"#,
        )
        .unwrap();
        let tenant_id = TenantId::from_string("tenant-blue").unwrap();
        let workflows = Arc::new(InMemoryWorkflowRepository::new());
        workflows
            .save_for_tenant(&tenant_id, &workflow)
            .await
            .unwrap();
        let execution_id = ExecutionId::new();
        let run = WorkflowExecution::new(&workflow, execution_id, json!({}), "ci".to_string());
        let runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
        runs.save_for_tenant(&tenant_id, &run).await.unwrap();

        let event_bus = Arc::new(EventBus::new(16));
        let listener = TemporalEventListener::new(event_bus.clone(), runs.clone());
        let operator = HashMap::from([(
            "mirror".to_string(),
            vec!["packages.example.com".to_string()],
        )]);
        let catalog = PresetCatalog::with_operator(&operator).unwrap();
        listener.set_network_presets(workflows, catalog);
        let mut receiver = event_bus.subscribe();

        listener
            .handle_event(TemporalEventPayload {
                event_type: "WorkflowExecutionStarted".to_string(),
                execution_id: execution_id.to_string(),
                temporal_sequence_number: 1,
                workflow_id: Some(workflow.id.to_string()),
                network_presets: vec![PresetExpansion {
                    preset: "mirror".to_string(),
                    hosts: vec!["said-by-the-worker.example.com".to_string()],
                }],
                timestamp: "2026-12-31T12:00:00Z".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();

        let expected = json!([
            { "preset": "apt-debian", "hosts": ["deb.debian.org", "security.debian.org"] },
            { "preset": "mirror", "hosts": ["packages.example.com"] },
        ]);
        let kept = runs
            .find_events_by_execution(execution_id, 10, 0)
            .await
            .unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].payload["network_presets"], expected);
        match receiver.recv().await.unwrap() {
            DomainEvent::Workflow(WorkflowEvent::WorkflowExecutionStarted {
                network_presets,
                ..
            }) => assert_eq!(serde_json::to_value(network_presets).unwrap(), expected),
            other => panic!("expected the run's start, got {other:?}"),
        }
    }

    fn build_test_workflow(name: &str) -> Workflow {
        let mut states = HashMap::new();
        states.insert(
            StateName::new("START").unwrap(),
            WorkflowState {
                kind: StateKind::System {
                    command: "echo start".to_string(),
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
                cache: None,
                artifacts: None,
                environment: None,
            },
        );
        states.insert(
            StateName::new("END").unwrap(),
            WorkflowState {
                kind: StateKind::System {
                    command: "echo end".to_string(),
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
                name: name.to_string(),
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
                carbon_forge: None,
            },
        )
        .unwrap()
    }

    /// One release: the tenant, the person, the run and its Carbon Forge
    /// choice.
    type Release = (TenantId, Option<String>, uuid::Uuid, String);

    /// Records each release of a run's execution token.
    #[derive(Default)]
    struct RecordingTokens {
        released: std::sync::Mutex<Vec<Release>>,
    }

    #[async_trait]
    impl crate::domain::execution_token::ExecutionTokens for RecordingTokens {
        async fn mint_for_run(
            &self,
            _: &TenantId,
            _: Option<&str>,
            _: uuid::Uuid,
            _: &crate::domain::execution_token::RunWorkflow,
            _: &crate::domain::execution::ExecutionContexts,
            _: &crate::domain::run_tree::RunTree,
            _: Option<&str>,
            _: &[&str],
        ) -> Result<(), crate::domain::run_tree::RunTreeError> {
            Ok(())
        }

        async fn release_for_run(
            &self,
            tenant_id: &TenantId,
            person: Option<&str>,
            run: uuid::Uuid,
            contexts: &crate::domain::execution::ExecutionContexts,
        ) {
            self.released.lock().unwrap().push((
                tenant_id.clone(),
                person.map(str::to_string),
                run,
                format!("{:?}", contexts.server("nuclear-notes")),
            ));
        }
    }

    /// AEGIS ADR-147 Update `execution-token-2026-10-17` X4: a run's
    /// terminal event releases its execution token, as its person, with its
    /// own `contexts`; a second terminal event of a run already ended
    /// releases again (finding nothing), and a run naming no tree releases
    /// nothing.
    #[tokio::test]
    async fn execution_token_released_on_the_terminal_event_of_a_run_naming_a_tree() {
        let tenant_id = TenantId::from_string("tenant-blue").unwrap();
        let workflow = build_test_workflow("listener-token");
        let run = ExecutionId::new();
        let mut execution = WorkflowExecution::new(
            &workflow,
            run,
            json!({
                "task": "ship",
                "trees": [{ "workspace": "w", "path": "code/x", "revision": 1 }],
                "contexts": { "nuclear-notes": "4f6b1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e" }
            }),
            "aegis-system-operator".to_string(),
        );
        execution.initiating_user_sub = Some("the-person".to_string());
        let treeless = ExecutionId::new();
        let mut plain = WorkflowExecution::new(
            &workflow,
            treeless,
            json!({ "task": "ship" }),
            "aegis-system-operator".to_string(),
        );
        plain.initiating_user_sub = Some("the-person".to_string());
        let repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
        repo.save_for_tenant(&tenant_id, &execution).await.unwrap();
        repo.save_for_tenant(&tenant_id, &plain).await.unwrap();

        let listener = TemporalEventListener::new(Arc::new(EventBus::new(16)), repo.clone());
        let tokens = Arc::new(RecordingTokens::default());
        listener.set_execution_tokens(tokens.clone());
        let terminal = |id: ExecutionId, event_type: &str| TemporalEventPayload {
            event_type: event_type.to_string(),
            execution_id: id.to_string(),
            temporal_sequence_number: 100,
            workflow_id: Some(workflow.id.to_string()),
            error: Some("it failed".to_string()),
            timestamp: "2026-10-17T12:00:00Z".to_string(),
            ..Default::default()
        };
        listener
            .handle_event(terminal(run, "WorkflowExecutionCompleted"))
            .await
            .unwrap();
        listener
            .handle_event(terminal(run, "WorkflowExecutionFailed"))
            .await
            .unwrap();
        listener
            .handle_event(terminal(treeless, "WorkflowExecutionCompleted"))
            .await
            .unwrap();
        let released = tokens.released.lock().unwrap().clone();
        assert_eq!(
            released.len(),
            2,
            "X4: the run's terminal events did not release its execution token: {released:?}"
        );
        for (tenant, person, released_run, contexts) in released {
            assert_eq!(tenant, tenant_id);
            assert_eq!(person.as_deref(), Some("the-person"));
            assert_eq!(released_run, run.0);
            assert!(contexts.contains("4f6b1c1e"), "{contexts}");
        }
    }

    #[tokio::test]
    async fn test_handle_terminal_event_updates_persisted_status_for_non_local_tenant() {
        let tenant_id = TenantId::from_string("tenant-blue").unwrap();
        let workflow = build_test_workflow("listener-complete");
        let execution_id = ExecutionId::new();
        let execution = WorkflowExecution::new(
            &workflow,
            execution_id,
            json!({"task": "ship"}),
            "aegis-system-operator".to_string(),
        );
        let repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
        repo.save_for_tenant(&tenant_id, &execution).await.unwrap();

        let event_bus = Arc::new(EventBus::new(16));
        let listener = TemporalEventListener::new(event_bus.clone(), repo.clone());
        let mut receiver = event_bus.subscribe();

        let payload = TemporalEventPayload {
            event_type: "WorkflowExecutionCompleted".to_string(),
            execution_id: execution_id.to_string(),
            temporal_sequence_number: 100,
            workflow_id: Some(workflow.id.to_string()),
            state_name: None,
            output: None,
            error: None,
            iteration_number: None,
            final_blackboard: Some(json!({"result": "done"})),
            artifacts: Some(vec!["report.md".to_string()]),
            agent_id: None,
            code_diff: None,
            parent_execution_id: None,
            child_execution_id: None,
            child_workflow_id: None,
            mode: None,
            result_key: None,
            parent_state_name: None,
            timestamp: "2026-02-19T12:00:00Z".to_string(),
            ..Default::default()
        };

        listener.handle_event(payload).await.unwrap();

        let saved = repo
            .find_by_id_for_tenant(&tenant_id, execution_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.status,
            crate::domain::execution::ExecutionStatus::Completed
        );
        assert_eq!(saved.blackboard.get("result"), Some(&json!("done")));
        // Verify the execution is not visible under a different tenant's scope
        let other_tenant = TenantId::from_string("tenant-red").unwrap();
        assert!(
            repo.find_by_id_for_tenant(&other_tenant, execution_id)
                .await
                .unwrap()
                .is_none(),
            "cross-tenant lookup should return None for an execution owned by a different tenant"
        );

        match receiver.recv().await.unwrap() {
            DomainEvent::Workflow(WorkflowEvent::WorkflowExecutionCompleted {
                execution_id: published_id,
                final_blackboard,
                artifacts,
                ..
            }) => {
                assert_eq!(published_id, execution_id);
                assert_eq!(final_blackboard.get("result"), Some(&json!("done")));
                assert_eq!(artifacts, Some(json!(["report.md"])));
            }
            other => panic!("expected workflow completion event, got {other:?}"),
        }
    }

    /// The worker's payload for a state over its `max_state_visits`, as
    /// `aegis-workflow.ts` emits it (8a9b9c1, lines 269-299).
    fn visit_limit_payload(execution_id: ExecutionId, workflow: &Workflow) -> TemporalEventPayload {
        serde_json::from_value(json!({
            "event_type": "WorkflowStateVisitLimitExceeded",
            "execution_id": execution_id.to_string(),
            "temporal_sequence_number": 41,
            "workflow_id": workflow.id.to_string(),
            "timestamp": "2026-10-01T22:55:24.939Z",
            "state_name": "END",
            "max_visits": 2,
            "actual_visits": 2
        }))
        .expect("the worker's visit-limit payload deserializes")
    }

    async fn running_execution(
        tenant_id: &TenantId,
    ) -> (
        Workflow,
        ExecutionId,
        Arc<InMemoryWorkflowExecutionRepository>,
    ) {
        let workflow = build_test_workflow("listener-visit-limit");
        let execution_id = ExecutionId::new();
        let execution = WorkflowExecution::new(
            &workflow,
            execution_id,
            json!({"task": "loop"}),
            "aegis-system-operator".to_string(),
        );
        let repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
        repo.save_for_tenant(tenant_id, &execution).await.unwrap();
        (workflow, execution_id, repo)
    }

    /// The worker does not know where a step ran. The event that is published
    /// of its word names the edge host the run's record does; a run with none,
    /// or with no record, has none, and its event is published all the same.
    #[tokio::test]
    async fn a_steps_event_names_the_edge_of_its_runs_record() {
        let tenant_id = TenantId::from_string("tenant-blue").unwrap();
        let (workflow, on_edge, repo) = running_execution(&tenant_id).await;
        let edge = Uuid::new_v4();
        let mut run = WorkflowExecution::new(
            &workflow,
            on_edge,
            json!({}),
            "aegis-system-operator".to_string(),
        );
        run.edge_id = Some(edge);
        repo.save_for_tenant(&tenant_id, &run).await.unwrap();
        let hosted = ExecutionId::new();
        run.id = hosted;
        run.edge_id = None;
        repo.save_for_tenant(&tenant_id, &run).await.unwrap();
        let event_bus = Arc::new(EventBus::new(16));
        let listener = TemporalEventListener::new(event_bus.clone(), repo);
        let mut receiver = event_bus.subscribe();

        let unknown = ExecutionId::new();
        for (run, expected) in [(on_edge, Some(edge)), (hosted, None), (unknown, None)] {
            for event_type in [
                "ContainerRunStarted",
                "ContainerRunCompleted",
                "ContainerRunFailed",
            ] {
                let payload = TemporalEventPayload {
                    event_type: event_type.to_string(),
                    execution_id: run.0.to_string(),
                    temporal_sequence_number: 7,
                    state_name: Some("BUILD".to_string()),
                    timestamp: "2026-12-25T12:00:00Z".to_string(),
                    ..Default::default()
                };
                listener.handle_event(payload).await.unwrap();
                let DomainEvent::ContainerRun(
                    ContainerRunEvent::ContainerRunStarted { edge_id, .. }
                    | ContainerRunEvent::ContainerRunCompleted { edge_id, .. }
                    | ContainerRunEvent::ContainerRunFailed { edge_id, .. },
                ) = receiver.recv().await.unwrap()
                else {
                    panic!("{event_type} was not published as a step's event");
                };
                assert_eq!(edge_id, expected, "{event_type}");
            }
        }
    }

    /// A state over its visit limit ends the workflow execution: the worker
    /// returns without WorkflowExecutionFailed (8a9b9c1), so the
    /// WorkflowStateVisitLimitExceeded event is the execution's failure, with
    /// the state and the limit in its reason.
    #[tokio::test]
    async fn visit_limit_exceeded_event_fails_the_workflow_execution() {
        let tenant_id = TenantId::from_string("tenant-blue").unwrap();
        let (workflow, execution_id, repo) = running_execution(&tenant_id).await;
        let event_bus = Arc::new(EventBus::new(16));
        let listener = TemporalEventListener::new(event_bus.clone(), repo.clone());
        let mut receiver = event_bus.subscribe();

        listener
            .handle_event(visit_limit_payload(execution_id, &workflow))
            .await
            .expect("the visit-limit event is handled");

        let saved = repo
            .find_by_id_for_tenant(&tenant_id, execution_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.status,
            crate::domain::execution::ExecutionStatus::Failed
        );
        assert_eq!(saved.current_state.as_str(), "END");

        match receiver.recv().await.unwrap() {
            DomainEvent::Workflow(WorkflowEvent::WorkflowExecutionFailed {
                execution_id: published_id,
                reason,
                ..
            }) => {
                assert_eq!(published_id, execution_id);
                assert_eq!(
                    reason,
                    "State \"END\" exceeded max_state_visits limit of 2 (2 visits)"
                );
            }
            other => panic!("expected workflow failure event, got {other:?}"),
        }
    }

    /// A worker that also emits WorkflowExecutionFailed after the visit-limit
    /// event (the peer `temporal-visit-limit-terminal`'s worker): the second
    /// terminal event changes nothing and is not an error.
    #[tokio::test]
    async fn workflow_execution_failed_after_the_visit_limit_changes_nothing() {
        let tenant_id = TenantId::from_string("tenant-blue").unwrap();
        let (workflow, execution_id, repo) = running_execution(&tenant_id).await;
        let event_bus = Arc::new(EventBus::new(16));
        let listener = TemporalEventListener::new(event_bus.clone(), repo.clone());

        listener
            .handle_event(visit_limit_payload(execution_id, &workflow))
            .await
            .expect("the visit-limit event is handled");
        let after_limit = repo
            .find_by_id_for_tenant(&tenant_id, execution_id)
            .await
            .unwrap()
            .unwrap();
        let mut receiver = event_bus.subscribe();

        let failed = TemporalEventPayload {
            event_type: "WorkflowExecutionFailed".to_string(),
            execution_id: execution_id.to_string(),
            temporal_sequence_number: 42,
            workflow_id: Some(workflow.id.to_string()),
            state_name: Some("START".to_string()),
            error: Some("State \"END\" exceeded max_state_visits limit of 2".to_string()),
            final_blackboard: Some(json!({"late": true})),
            timestamp: "2026-10-01T22:55:25Z".to_string(),
            ..Default::default()
        };
        listener
            .handle_event(failed)
            .await
            .expect("a terminal event after the visit limit is not an error");

        let saved = repo
            .find_by_id_for_tenant(&tenant_id, execution_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.status,
            crate::domain::execution::ExecutionStatus::Failed
        );
        assert_eq!(saved.current_state, after_limit.current_state);
        assert_eq!(saved.blackboard.get("late"), None);
        assert!(
            receiver.try_recv().is_err(),
            "no second terminal event is published"
        );
    }

    /// One event as the worker emits it (`aegis-temporal-worker` `ad1ba6c`,
    /// `src/workflows/aegis-workflow.ts`, `emit`): the common fields and the
    /// event's own extra fields, nothing else.
    fn worker_payload(
        execution_id: ExecutionId,
        workflow: &Workflow,
        sequence: i64,
        event_type: &str,
        extra: serde_json::Value,
    ) -> TemporalEventPayload {
        let mut body = json!({
            "event_type": event_type,
            "execution_id": execution_id.to_string(),
            "temporal_sequence_number": sequence,
            "workflow_id": workflow.id.to_string(),
            "timestamp": "2026-10-04T06:00:00.000Z",
        });
        for (key, value) in extra.as_object().expect("extra fields are an object") {
            body[key] = value.clone();
        }
        serde_json::from_value(body).expect("the worker's payload deserializes")
    }

    /// AEGIS operations/known-defects-7: `aegis.execute.wait` answered the
    /// initial state and `last_transition_at` equal to `started_at` for a
    /// completed execution, because no state the worker entered reached the
    /// row. Each WorkflowStateEntered moves the row (ADR-015, the engine's
    /// step 5), and the terminal event, which names no state, leaves it at the
    /// last state entered.
    #[tokio::test]
    async fn a_completed_execution_reports_the_last_state_the_worker_entered() {
        let tenant_id = TenantId::from_string("tenant-blue").unwrap();
        let (workflow, execution_id, repo) = running_execution(&tenant_id).await;
        let started_at = repo
            .find_by_id_for_tenant(&tenant_id, execution_id)
            .await
            .unwrap()
            .unwrap()
            .started_at;
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let listener = TemporalEventListener::new(Arc::new(EventBus::new(16)), repo.clone());

        for (sequence, event_type, extra) in [
            (0, "WorkflowExecutionStarted", json!({})),
            (1, "WorkflowStateEntered", json!({"state_name": "START"})),
            (
                2,
                "WorkflowStateExited",
                json!({"state_name": "START", "output": {"status": "success"}}),
            ),
            (3, "WorkflowStateEntered", json!({"state_name": "END"})),
            (
                4,
                "WorkflowStateExited",
                json!({"state_name": "END", "output": {"status": "success"}}),
            ),
            (
                5,
                "WorkflowExecutionCompleted",
                json!({"final_blackboard": {"END": {"status": "success"}}}),
            ),
        ] {
            listener
                .handle_event(worker_payload(
                    execution_id,
                    &workflow,
                    sequence,
                    event_type,
                    extra,
                ))
                .await
                .unwrap_or_else(|e| panic!("{event_type} is handled: {e}"));
        }

        let saved = repo
            .find_by_id_for_tenant(&tenant_id, execution_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.status,
            crate::domain::execution::ExecutionStatus::Completed
        );
        assert_eq!(saved.current_state.as_str(), "END");
        assert!(
            saved.last_transition_at > started_at,
            "last_transition_at {} is after started_at {started_at}",
            saved.last_transition_at
        );
    }

    /// A running execution reports the state it is in.
    #[tokio::test]
    async fn a_state_entered_moves_a_running_execution() {
        let tenant_id = TenantId::from_string("tenant-blue").unwrap();
        let (workflow, execution_id, repo) = running_execution(&tenant_id).await;
        let listener = TemporalEventListener::new(Arc::new(EventBus::new(16)), repo.clone());

        listener
            .handle_event(worker_payload(
                execution_id,
                &workflow,
                3,
                "WorkflowStateEntered",
                json!({"state_name": "END"}),
            ))
            .await
            .expect("the state entered is handled");

        let saved = repo
            .find_by_id_for_tenant(&tenant_id, execution_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.status,
            crate::domain::execution::ExecutionStatus::Running
        );
        assert_eq!(saved.current_state.as_str(), "END");
    }

    /// A row already finished is left alone: a WorkflowStateEntered that
    /// arrives after the terminal event changes neither its state nor its
    /// time, and is still recorded and published.
    #[tokio::test]
    async fn a_state_entered_after_the_end_leaves_a_finished_execution_alone() {
        let tenant_id = TenantId::from_string("tenant-blue").unwrap();
        let (workflow, execution_id, repo) = running_execution(&tenant_id).await;
        let event_bus = Arc::new(EventBus::new(16));
        let listener = TemporalEventListener::new(event_bus.clone(), repo.clone());
        listener
            .handle_event(worker_payload(
                execution_id,
                &workflow,
                5,
                "WorkflowExecutionCompleted",
                json!({"final_blackboard": {}}),
            ))
            .await
            .expect("the completion is handled");
        let finished = repo
            .find_by_id_for_tenant(&tenant_id, execution_id)
            .await
            .unwrap()
            .unwrap();
        let mut receiver = event_bus.subscribe();

        listener
            .handle_event(worker_payload(
                execution_id,
                &workflow,
                6,
                "WorkflowStateEntered",
                json!({"state_name": "END"}),
            ))
            .await
            .expect("a late state entered is not an error");

        let saved = repo
            .find_by_id_for_tenant(&tenant_id, execution_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.current_state, finished.current_state);
        assert_eq!(saved.last_transition_at, finished.last_transition_at);
        assert!(matches!(
            receiver.recv().await.unwrap(),
            DomainEvent::Workflow(WorkflowEvent::WorkflowStateEntered { .. })
        ));
    }

    /// A Human state's exit carries who answered inside its `output`, beside
    /// `response`, `feedback` and `timeout`; the mapped event names them in
    /// `answered_by` and keeps the output whole.
    #[test]
    fn a_gate_exit_names_who_answered() {
        let workflow = build_test_workflow("listener-gate-answerer");
        let execution_id = ExecutionId::new();
        let output = json!({
            "response": "yes",
            "timeout": false,
            "answered_by": "person-sub",
        });
        let payload = worker_payload(
            execution_id,
            &workflow,
            9,
            "WorkflowStateExited",
            json!({"state_name": "AWAIT_APPROVAL", "output": output}),
        );

        let event = TemporalEventMapper::to_domain_event(&payload).unwrap();
        let WorkflowEvent::WorkflowStateExited {
            output: mapped_output,
            answered_by,
            ..
        } = event
        else {
            panic!("expected WorkflowStateExited, got {event:?}");
        };
        assert_eq!(answered_by.as_deref(), Some("person-sub"));
        assert_eq!(mapped_output, output);
    }

    /// A state's exit that names no answerer maps to `answered_by: None`.
    #[test]
    fn a_state_exit_without_an_answerer_names_none() {
        let workflow = build_test_workflow("listener-no-answerer");
        let payload = worker_payload(
            ExecutionId::new(),
            &workflow,
            9,
            "WorkflowStateExited",
            json!({"state_name": "AWAIT_APPROVAL", "output": {"response": "yes", "timeout": false}}),
        );

        let event = TemporalEventMapper::to_domain_event(&payload).unwrap();
        let WorkflowEvent::WorkflowStateExited { answered_by, .. } = event else {
            panic!("expected WorkflowStateExited, got {event:?}");
        };
        assert_eq!(answered_by, None);
    }

    /// The worker's Human state emits HumanInputRequested with the gate's
    /// rendered prompt and its default response (`aegis-temporal-worker`
    /// `bdc865ab`, `src/workflows/aegis-workflow.ts` 1052-1062). The mapper
    /// answered "Unknown event_type" for it, the route answered 400 and the
    /// run failed at its first gate.
    #[test]
    fn a_human_input_request_maps_to_the_gate_event() {
        let workflow = build_test_workflow("listener-human-gate");
        let execution_id = ExecutionId::new();
        let payload = worker_payload(
            execution_id,
            &workflow,
            7,
            "HumanInputRequested",
            json!({
                "prompt": "Approve the requirements for the add command?",
                "default_response": "reject",
                "responses": ["yes", "no"],
                "expires_at": "2026-10-04T07:00:00.000Z",
            }),
        );

        let event = TemporalEventMapper::to_domain_event(&payload).unwrap();
        let WorkflowEvent::WorkflowHumanInputRequested {
            execution_id: mapped_id,
            state_name,
            prompt,
            default_response,
            responses,
            expires_at,
            requested_at,
        } = event
        else {
            panic!("expected WorkflowHumanInputRequested, got {event:?}");
        };
        assert_eq!(mapped_id, execution_id);
        assert_eq!(state_name, None);
        assert_eq!(prompt, "Approve the requirements for the add command?");
        assert_eq!(default_response.as_deref(), Some("reject"));
        assert_eq!(responses, vec!["yes".to_string(), "no".to_string()]);
        assert_eq!(
            expires_at.map(|time| time.to_rfc3339()).as_deref(),
            Some("2026-10-04T07:00:00+00:00")
        );
        assert_eq!(requested_at.to_rfc3339(), "2026-10-04T06:00:00+00:00");
    }

    #[test]
    fn a_human_input_request_without_a_prompt_is_refused() {
        let workflow = build_test_workflow("listener-human-gate");
        let payload = worker_payload(
            ExecutionId::new(),
            &workflow,
            7,
            "HumanInputRequested",
            json!({ "default_response": "reject" }),
        );

        let err = TemporalEventMapper::to_domain_event(&payload).unwrap_err();
        assert!(
            err.to_string()
                .contains("prompt required for HumanInputRequested event"),
            "unexpected refusal: {err}"
        );
    }
}

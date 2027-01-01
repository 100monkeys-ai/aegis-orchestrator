// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Workflow gates
//!
//! | Route | Caller | Scope |
//! |-------|--------|-------|
//! | `GET /v1/workflow-gates?status=pending\|answered\|any` | a person (the runs they started; an approver, their workspace's workloads' runs too) | `workflow:read` |
//!
//! A workflow run waits on a Human gate from the moment the worker posts
//! `HumanInputRequested` until its next event.
//!
//! `status=pending` (the default) lists the gates the caller's running
//! workflow executions wait on: a run is listed when its latest workflow
//! event is `HumanInputRequested`, once, with that event's sequence, so a
//! gate posted again after a refused word is listed with the latest post. A
//! run that went on past its gate, or ended, is not listed.
//!
//! A run's workflow events are the worker's, the rows below
//! `LOCAL_SEQUENCE_START`. The rows the orchestrator stores itself in the
//! same trail (a workflow agent state's repository rows), from
//! `LOCAL_SEQUENCE_START` on, stay in the run's history and its logs route
//! and neither open, hide nor close a gate.
//!
//! `status=answered` lists the gates of the caller's runs, running or ended,
//! that closed: the worker leaves a Human state with `WorkflowStateExited`,
//! whose `output` carries the person's `response`, their optional
//! `feedback` and `timeout` (true when the gate took its default response on
//! its timeout); a gate with no default response that times out fails the
//! run with `WorkflowExecutionFailed` and the error `Human input timeout`.
//! Each closed gate is listed with the word chosen, the feedback, when it
//! closed, its latest post's prompt and sequence, and `outcome`: `went_on`
//! when the run entered another state after the answer, `ended` when the run
//! ended on it, `timed_out` (with `response: null`) when it closed on its
//! timeout. `answered_by` is who answered (a person's sub, a service
//! account's client id), read from the exit's `output.answered_by`, and
//! `null` when the exit names nobody. A gate the run
//! left without an answer recorded (it went on, ended or was cancelled with
//! the gate open) is not listed.
//!
//! `status=any` lists both, each in its own listing's shape (an answered
//! gate carries `outcome`).
//!
//! Every listing is newest first by `requested_at` (the gate's latest
//! post), ties broken by `execution_id` then `sequence`, both descending.
//! Without `limit` the whole listing comes back. With `limit` (1 to 200)
//! at most that many gates do, and `next` carries the cursor
//! (`<requested_at in microseconds>,<execution_id>,<sequence>`) to pass as
//! `before` for the gates after the page's last, absent on the last page.
//!
//! Tenant-scoped as `POST /v1/workflows/executions/{id}/signal` is: the
//! caller's tenant from its identity. Within the tenant, only runs the caller
//! started are listed (the execution's `initiating_user_sub`): in a tenant
//! several people share, another member's run is not listed, nor a run that
//! records no starter. A service account is refused (403).
//!
//! A run a workload started has no person as its starter. Its gates are
//! listed to the people who answer them, the workspace's approvers: a
//! personal workspace's person, a team's owner and admins. Such a gate
//! carries `workload`, which names the workload as a gated call's card does;
//! the gate of a person's run has no such field.
//!
//! The answer to a gate is `POST /v1/workflows/executions/{id}/signal`,
//! which reaches the runs this listing shows the caller: it answers 404
//! unless the caller started the run, is an operator, or is an approver and
//! a workload started it (security W93).

use std::collections::HashMap;
use std::sync::Arc;

use aegis_orchestrator_core::application::tool_approval_service::ToolApprovalService;
use aegis_orchestrator_core::domain::events::WorkflowEvent;
use aegis_orchestrator_core::domain::execution::ExecutionStatus;
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity};
use aegis_orchestrator_core::domain::repository::{
    GatedRunsPage, WorkflowExecutionRepository, WorkflowRepository, LOCAL_SEQUENCE_START,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{
    WorkflowExecution, WorkflowExecutionEventRecord, WorkflowId,
};
use aegis_orchestrator_core::infrastructure::{TemporalEventMapper, TemporalEventPayload};
use aegis_orchestrator_core::presentation::keycloak_auth::ScopeGuard;
use axum::extract::{Extension, Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::daemon::handlers::tenant_for_request;

type Refusal = (StatusCode, Json<Value>);

/// The event type the worker posts a Human gate with.
const GATE_EVENT_TYPE: &str = "HumanInputRequested";

/// The event type the worker leaves a state with; a Human state's output
/// carries the answer.
const STATE_EXITED_EVENT_TYPE: &str = "WorkflowStateExited";

/// The event type the worker enters a state with.
const STATE_ENTERED_EVENT_TYPE: &str = "WorkflowStateEntered";

/// The event type the worker fails a run with.
const RUN_FAILED_EVENT_TYPE: &str = "WorkflowExecutionFailed";

/// The event types that end a run.
const RUN_ENDED_EVENT_TYPES: [&str; 4] = [
    "WorkflowExecutionCompleted",
    RUN_FAILED_EVENT_TYPE,
    "WorkflowExecutionCancelled",
    "WorkflowStateVisitLimitExceeded",
];

/// The error the worker fails a run with when a gate that has no default
/// response reaches its timeout.
const GATE_TIMEOUT_ERROR: &str = "Human input timeout";

/// The largest page of a listing.
const MAX_LIMIT: usize = 200;

/// State of the workflow gates sub-router.
#[derive(Clone)]
pub(crate) struct WorkflowGatesState {
    /// The executions and their event trails.
    pub(crate) executions: Arc<dyn WorkflowExecutionRepository>,
    /// The workflows, for each gate's workflow name.
    pub(crate) workflows: Arc<dyn WorkflowRepository>,
    /// Who answers a workload's requests; `None` on a node with no approval
    /// store.
    pub(crate) approvals: Option<Arc<ToolApprovalService>>,
}

/// The `/v1/workflow-gates` route, merged into the daemon router by
/// `router::create_router` beneath the same authentication layers as every
/// other route.
pub(crate) fn workflow_gates_router(state: WorkflowGatesState) -> Router {
    Router::new()
        .route("/v1/workflow-gates", get(list_workflow_gates_handler))
        .with_state(state)
}

fn refusal(status: StatusCode, error: &str) -> Refusal {
    (status, Json(json!({ "error": error })))
}

fn store_failed(error: impl std::fmt::Display) -> Refusal {
    tracing::error!(error = %error, "Workflow execution store failed listing gates");
    refusal(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Workflow execution store failed",
    )
}

#[derive(Debug, Deserialize, Default)]
pub(crate) struct GatesQuery {
    status: Option<String>,
    limit: Option<usize>,
    before: Option<String>,
}

/// Which gates the caller asked for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Listing {
    Pending,
    Answered,
    Any,
}

/// Where a gate stands in a listing: its latest post's time in whole
/// microseconds, its run and its sequence, ordered descending.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct GateKey {
    requested_at_micros: i64,
    execution_id: String,
    sequence: i64,
}

impl GateKey {
    fn of(execution: &WorkflowExecution, gate: &PostedGate) -> Self {
        Self {
            requested_at_micros: gate.requested_at.timestamp_micros(),
            execution_id: execution.id.to_string(),
            sequence: gate.sequence,
        }
    }

    /// `<micros>,<execution_id>,<sequence>`, as `next` gives it and
    /// `before` takes it.
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.splitn(3, ',');
        let requested_at_micros = parts.next()?.parse().ok()?;
        let execution_id = uuid::Uuid::parse_str(parts.next()?).ok()?.to_string();
        let sequence = parts.next()?.parse().ok()?;
        Some(Self {
            requested_at_micros,
            execution_id,
            sequence,
        })
    }
}

impl std::fmt::Display for GateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{},{},{}",
            self.requested_at_micros, self.execution_id, self.sequence
        )
    }
}

/// One listed gate, with where it stands in a listing.
struct ListedGate {
    key: GateKey,
    view: Value,
}

impl ListedGate {
    /// The gate of `execution`, whose view says which workload started the
    /// run, where one did.
    fn of(execution: &WorkflowExecution, key: GateKey, mut view: Value) -> Self {
        if let Some(workload) = &execution.workload_initiator {
            view["workload"] = workload.card();
        }
        Self { key, view }
    }
}

/// A gate as the worker posted it.
struct PostedGate {
    sequence: i64,
    state_name: Option<String>,
    prompt: String,
    default_response: Option<String>,
    responses: Vec<String>,
    expires_at: Option<DateTime<Utc>>,
    requested_at: DateTime<Utc>,
}

/// A stored event read back through the listener's mapper, or `None` with a
/// warning when it does not read back.
fn read_event(
    execution: &WorkflowExecution,
    record: &WorkflowExecutionEventRecord,
) -> Option<WorkflowEvent> {
    let mapped = serde_json::from_value::<TemporalEventPayload>(record.payload.clone())
        .map_err(anyhow::Error::from)
        .and_then(|payload| TemporalEventMapper::to_domain_event(&payload));
    match mapped {
        Ok(event) => Some(event),
        Err(error) => {
            tracing::warn!(
                execution_id = %execution.id,
                sequence = record.sequence,
                event_type = %record.event_type,
                error = %error,
                "A stored workflow event does not read back; its gate is not listed"
            );
            None
        }
    }
}

/// The gate a stored `HumanInputRequested` posted.
fn posted_gate(
    execution: &WorkflowExecution,
    record: &WorkflowExecutionEventRecord,
) -> Option<PostedGate> {
    let WorkflowEvent::WorkflowHumanInputRequested {
        state_name,
        prompt,
        default_response,
        responses,
        expires_at,
        requested_at,
        ..
    } = read_event(execution, record)?
    else {
        return None;
    };
    Some(PostedGate {
        sequence: record.sequence,
        state_name,
        prompt,
        default_response,
        responses,
        expires_at,
        requested_at,
    })
}

/// Whether a stored row is the worker's: below `LOCAL_SEQUENCE_START`,
/// where the orchestrator's own rows start.
fn is_workers(record: &WorkflowExecutionEventRecord) -> bool {
    record.sequence < LOCAL_SEQUENCE_START
}

/// The gate a run waits on: `None` unless `latest`, the worker's latest
/// event of the run, is its `HumanInputRequested`. The store answers the
/// worker's latest event, passing over the orchestrator's own rows.
fn pending_gate(
    execution: &WorkflowExecution,
    latest: Option<WorkflowExecutionEventRecord>,
    workflow_name: Option<String>,
) -> Option<ListedGate> {
    let latest = latest.filter(|event| is_workers(event) && event.event_type == GATE_EVENT_TYPE)?;
    let gate = posted_gate(execution, &latest)?;
    let key = GateKey::of(execution, &gate);
    // Until the worker names the gate's state, the run's current state is
    // it: the listener moves `current_state` on every state entered, and the
    // gate is the run's latest event.
    let state_name = gate
        .state_name
        .unwrap_or_else(|| execution.current_state.as_str().to_string());
    let view = json!({
        "execution_id": execution.id.to_string(),
        "workflow_name": workflow_name,
        "state_name": state_name,
        "prompt": gate.prompt,
        "responses": gate.responses,
        "default_response": gate.default_response,
        "expires_at": gate.expires_at.map(|time| time.to_rfc3339()),
        "sequence": gate.sequence,
        "requested_at": gate.requested_at.to_rfc3339(),
    });
    Some(ListedGate::of(execution, key, view))
}

/// How a closed gate closed.
struct Closing<'a> {
    response: Option<&'a str>,
    feedback: Option<&'a str>,
    answered_by: Option<&'a str>,
    state_name: Option<&'a str>,
    answered_at: DateTime<Utc>,
    outcome: &'static str,
}

fn answered_view(
    execution: &WorkflowExecution,
    workflow_name: &Option<String>,
    gate: PostedGate,
    closing: Closing<'_>,
) -> ListedGate {
    let key = GateKey::of(execution, &gate);
    let state_name = gate
        .state_name
        .or_else(|| closing.state_name.map(str::to_string))
        .unwrap_or_else(|| execution.current_state.as_str().to_string());
    let view = json!({
        "execution_id": execution.id.to_string(),
        "workflow_name": workflow_name,
        "state_name": state_name,
        "prompt": gate.prompt,
        "responses": gate.responses,
        "response": closing.response,
        "feedback": closing.feedback,
        "answered_at": closing.answered_at.to_rfc3339(),
        "answered_by": closing.answered_by,
        "sequence": gate.sequence,
        "requested_at": gate.requested_at.to_rfc3339(),
        "outcome": closing.outcome,
    });
    ListedGate::of(execution, key, view)
}

fn run_has_ended(execution: &WorkflowExecution) -> bool {
    matches!(
        execution.status,
        ExecutionStatus::Completed | ExecutionStatus::Failed | ExecutionStatus::Cancelled
    )
}

/// The gates of one run that closed, read from the worker's events of its
/// gate trail in sequence order.
fn answered_gates(
    execution: &WorkflowExecution,
    trail: &[WorkflowExecutionEventRecord],
    workflow_name: &Option<String>,
) -> Vec<ListedGate> {
    let trail: Vec<&WorkflowExecutionEventRecord> =
        trail.iter().filter(|record| is_workers(record)).collect();
    let mut listed = Vec::new();
    let mut open: Option<PostedGate> = None;
    for (index, &record) in trail.iter().enumerate() {
        let event_type = record.event_type.as_str();
        if event_type == GATE_EVENT_TYPE {
            // A post again after a refused word replaces the earlier one.
            open = posted_gate(execution, record);
            continue;
        }
        let Some(gate) = open.take() else {
            continue;
        };
        if event_type == STATE_EXITED_EVENT_TYPE {
            let Some(WorkflowEvent::WorkflowStateExited {
                state_name,
                output,
                answered_by,
                exited_at,
                ..
            }) = read_event(execution, record)
            else {
                continue;
            };
            let timed_out = output.get("timeout").and_then(Value::as_bool) == Some(true);
            let response = output.get("response").and_then(Value::as_str);
            let closing = if timed_out {
                Closing {
                    response: None,
                    feedback: None,
                    answered_by: None,
                    state_name: Some(&state_name),
                    answered_at: exited_at,
                    outcome: "timed_out",
                }
            } else if let Some(response) = response {
                let outcome = match trail.get(index + 1) {
                    Some(next) if next.event_type == STATE_ENTERED_EVENT_TYPE => "went_on",
                    Some(next) if RUN_ENDED_EVENT_TYPES.contains(&next.event_type.as_str()) => {
                        "ended"
                    }
                    Some(_) => "went_on",
                    None if run_has_ended(execution) => "ended",
                    None => "went_on",
                };
                Closing {
                    response: Some(response),
                    feedback: output.get("feedback").and_then(Value::as_str),
                    answered_by: answered_by.as_deref(),
                    state_name: Some(&state_name),
                    answered_at: exited_at,
                    outcome,
                }
            } else {
                tracing::warn!(
                    execution_id = %execution.id,
                    sequence = record.sequence,
                    "A Human state's exit carries no response; its gate is not listed"
                );
                continue;
            };
            listed.push(answered_view(execution, workflow_name, gate, closing));
        } else if event_type == RUN_FAILED_EVENT_TYPE {
            if let Some(WorkflowEvent::WorkflowExecutionFailed {
                reason, failed_at, ..
            }) = read_event(execution, record)
            {
                if reason == GATE_TIMEOUT_ERROR {
                    let closing = Closing {
                        response: None,
                        feedback: None,
                        answered_by: None,
                        state_name: None,
                        answered_at: failed_at,
                        outcome: "timed_out",
                    };
                    listed.push(answered_view(execution, workflow_name, gate, closing));
                }
            }
        }
        // Any other event closes the gate with no answer recorded.
    }
    listed
}

/// `at` in whole microseconds, rounded up.
fn ceil_micros(at: DateTime<Utc>) -> i64 {
    let micros = at.timestamp_micros();
    if at.timestamp_subsec_nanos().is_multiple_of(1_000) {
        micros
    } else {
        micros + 1
    }
}

/// Workflow names by id, each looked up once.
struct WorkflowNames<'a> {
    workflows: &'a dyn WorkflowRepository,
    tenant_id: &'a TenantId,
    names: HashMap<WorkflowId, Option<String>>,
}

impl WorkflowNames<'_> {
    async fn name(&mut self, workflow_id: WorkflowId) -> Option<String> {
        if let Some(name) = self.names.get(&workflow_id) {
            return name.clone();
        }
        let name = self
            .workflows
            .name_visible(self.tenant_id, workflow_id)
            .await
            .ok()
            .flatten();
        self.names.insert(workflow_id, name.clone());
        name
    }
}

/// `GET /v1/workflow-gates`: the gates of the caller's workflow executions
/// and, for an approver, of those a workload started, pending, answered or
/// both, newest first.
pub(crate) async fn list_workflow_gates_handler(
    State(state): State<WorkflowGatesState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Query(query): Query<GatesQuery>,
) -> Result<Json<Value>, Refusal> {
    let began = std::time::Instant::now();
    scope_guard.require("workflow:read")?;
    let identity = identity
        .as_deref()
        .ok_or_else(|| refusal(StatusCode::UNAUTHORIZED, "Authentication required"))?;
    if matches!(identity.identity_kind, IdentityKind::ServiceAccount { .. }) {
        return Err(refusal(
            StatusCode::FORBIDDEN,
            "A person's identity is required to list workflow gates",
        ));
    }
    let listing = match query.status.as_deref() {
        None | Some("") | Some("pending") => Listing::Pending,
        Some("answered") => Listing::Answered,
        Some("any") => Listing::Any,
        Some(other) => {
            return Err(refusal(
                StatusCode::BAD_REQUEST,
                &format!("Unknown status '{other}': the status is pending, answered or any"),
            ));
        }
    };
    if query
        .limit
        .is_some_and(|limit| !(1..=MAX_LIMIT).contains(&limit))
    {
        return Err(refusal(
            StatusCode::BAD_REQUEST,
            &format!("limit must be from 1 to {MAX_LIMIT}"),
        ));
    }
    let before = match query.before.as_deref() {
        None | Some("") => None,
        Some(text) => Some(GateKey::parse(text).ok_or_else(|| {
            refusal(
                StatusCode::BAD_REQUEST,
                "before must be a cursor from a listing's next",
            )
        })?),
    };

    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let approver = match &state.approvals {
        Some(approvals) => approvals.answers_workload_gates(&tenant_id, identity).await,
        None => false,
    };
    let answers = |run: &WorkflowExecution| {
        run.initiating_user_sub.as_deref() == Some(identity.sub.as_str())
            || (approver && run.workload_initiator.is_some())
    };
    let mut names = WorkflowNames {
        workflows: state.workflows.as_ref(),
        tenant_id: &tenant_id,
        names: HashMap::new(),
    };
    // A gate counts when its key is before `before`; one posted in the
    // cursor's own microsecond may, so the runs read count gates up to the
    // microsecond after it.
    let posted_until = before
        .as_ref()
        .and_then(|before| DateTime::<Utc>::from_timestamp_micros(before.requested_at_micros + 1));
    // The newest gates only: each page reads one more run than the page
    // holds gates, until enough gates are newer than every run not read.
    let runs_per_read = query.limit.map(|limit| limit + 1);

    // The pending gates and the first runs with answered gates are read at
    // once (AEGIS ADR-126, Status tracking of 2026-12-13): each is a round
    // trip to the database.
    let pending_read = async {
        if listing == Listing::Answered {
            return Ok(Vec::new());
        }
        state
            .executions
            .find_running_with_latest_event_for_tenant(&tenant_id)
            .await
    };
    let first_page = GatedRunsPage {
        posted_until,
        after: None,
        runs: runs_per_read,
        workload_runs: approver,
    };
    let answered_read = async {
        if listing == Listing::Pending {
            return Ok(Vec::new());
        }
        state
            .executions
            .find_gated_runs_for_initiator(&tenant_id, &identity.sub, &first_page)
            .await
    };
    let (running, runs) = tokio::join!(pending_read, answered_read);
    let running = running.map_err(store_failed)?;
    let mut runs = runs.map_err(store_failed)?;

    let mut gates = Vec::new();
    for (execution, latest) in running {
        if !answers(&execution) {
            continue;
        }
        if !latest
            .as_ref()
            .is_some_and(|event| is_workers(event) && event.event_type == GATE_EVENT_TYPE)
        {
            continue;
        }
        let workflow_name = names.name(execution.workflow_id).await;
        if let Some(gate) = pending_gate(&execution, latest, workflow_name) {
            gates.push(gate);
        }
    }
    gates.retain(|gate| before.as_ref().is_none_or(|before| gate.key < *before));

    loop {
        let read = runs.len();
        let last = runs
            .last()
            .map(|run| (run.newest_gate_at, run.execution.id));
        for run in runs {
            // The repository answers the runs whose gates the caller answers;
            // the check holds whatever a repository answers.
            if !answers(&run.execution) {
                continue;
            }
            let workflow_name = match run.workflow_name {
                Some(name) => {
                    names
                        .names
                        .insert(run.execution.workflow_id, Some(name.clone()));
                    Some(name)
                }
                None => names.name(run.execution.workflow_id).await,
            };
            gates.extend(
                answered_gates(&run.execution, &run.trail, &workflow_name)
                    .into_iter()
                    .filter(|gate| before.as_ref().is_none_or(|before| gate.key < *before)),
            );
        }
        let (Some(per_read), Some(limit), Some((last_at, last_id))) =
            (runs_per_read, query.limit, last)
        else {
            break;
        };
        if read < per_read {
            break;
        }
        // Every run not read has its gates at or before the last run's
        // newest; enough gates newer than that and the page is whole.
        let bound = ceil_micros(last_at);
        let newer = gates
            .iter()
            .filter(|gate| gate.key.requested_at_micros > bound)
            .count();
        if newer > limit {
            break;
        }
        runs = state
            .executions
            .find_gated_runs_for_initiator(
                &tenant_id,
                &identity.sub,
                &GatedRunsPage {
                    posted_until,
                    after: Some((last_at, last_id)),
                    runs: runs_per_read,
                    workload_runs: approver,
                },
            )
            .await
            .map_err(store_failed)?;
    }

    gates.sort_by(|a, b| b.key.cmp(&a.key));
    let mut gates: Vec<ListedGate> = gates
        .into_iter()
        .filter(|gate| before.as_ref().is_none_or(|before| gate.key < *before))
        .collect();
    let next = match query.limit {
        Some(limit) if gates.len() > limit => {
            gates.truncate(limit);
            gates.last().map(|gate| gate.key.to_string())
        }
        _ => None,
    };
    let page: Vec<Value> = gates.into_iter().map(|gate| gate.view).collect();

    let mut body = json!({
        "count": page.len(),
        "gates": page,
    });
    if let Some(next) = next {
        body["next"] = Value::String(next);
    }
    aegis_orchestrator_core::infrastructure::server_timing::close_handler(began);
    Ok(Json(body))
}

#[cfg(test)]
#[path = "workflow_gates_tests.rs"]
mod tests;

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A run's steps, and one step's output, as a reader asks for them (zaru
//! ITEM-2054): `aegis.workflow.status` with `view: "steps"`,
//! `aegis.workflow.logs` with `log`, and the two routes under
//! `/v1/workflows/executions/{id}/steps`.
//!
//! The steps come from the run's own workflow, what became of each from the
//! run's events, and what its containers did from their logs.

use crate::domain::execution::{ExecutionId, ExecutionStatus};
use crate::domain::execution_token::CARBON_PIPELINE_INPUT_KEY;
use crate::domain::repository::{RepositoryError, WorkflowExecutionRepository, WorkflowRepository};
use crate::domain::step_image::ImageName;
use crate::domain::step_log::{page, LogRead, StepLogs, StepPhase, TryRecord};
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{
    StateKind, Workflow, WorkflowExecution, WorkflowExecutionEventRecord, WorkflowState,
};
use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use uuid::Uuid;

/// How much output one answer holds when the reader names no amount.
const ANSWER: u64 = 256 * 1024;
/// The most one answer holds.
const MOST_ANSWER: u64 = 1024 * 1024;
/// The longest a question is held until there is more.
const LONGEST_WAIT: u64 = 20;
/// How often the store is looked at while a question is held.
const LOOK_EVERY: Duration = Duration::from_millis(500);

/// What a reader of a step's output asks for.
#[derive(Debug, Clone)]
pub struct OutputAsk {
    from: Option<u64>,
    tail_bytes: Option<u64>,
    max_bytes: usize,
    wait: Duration,
}

impl OutputAsk {
    /// The question whose arguments `number` answers by name: `from` a
    /// position, or the last `tail_bytes`; at most `max_bytes`; held for
    /// `wait_seconds` while there is nothing.
    pub fn of(number: impl Fn(&str) -> Option<u64>) -> Self {
        let most = number("max_bytes").unwrap_or(ANSWER).clamp(1, MOST_ANSWER);
        Self {
            from: number("from"),
            tail_bytes: number("tail_bytes"),
            max_bytes: most as usize,
            wait: Duration::from_secs(number("wait_seconds").unwrap_or(0).min(LONGEST_WAIT)),
        }
    }
}

/// Reads the steps of a tenant's run. A run of another tenant is answered as
/// one that does not exist: `None`.
pub struct RunStepsReader {
    runs: Arc<dyn WorkflowExecutionRepository>,
    workflows: Arc<dyn WorkflowRepository>,
    logs: Arc<dyn StepLogs>,
}

impl RunStepsReader {
    pub fn new(
        runs: Arc<dyn WorkflowExecutionRepository>,
        workflows: Arc<dyn WorkflowRepository>,
        logs: Arc<dyn StepLogs>,
    ) -> Self {
        Self {
            runs,
            workflows,
            logs,
        }
    }

    pub async fn steps(
        &self,
        tenant: &TenantId,
        run: ExecutionId,
    ) -> Result<Option<Value>, RepositoryError> {
        let read = self.steps_and_workflow(tenant, run).await?;
        Ok(read.map(|(steps, _)| steps))
    }

    /// The steps of `run`, and its workflow as it is stored now.
    pub async fn steps_and_workflow(
        &self,
        tenant: &TenantId,
        run: ExecutionId,
    ) -> Result<Option<(Value, Option<Workflow>)>, RepositoryError> {
        let Some(execution) = self.runs.find_by_id_for_tenant(tenant, run).await? else {
            return Ok(None);
        };
        let workflow = self
            .workflows
            .find_by_id_visible(tenant, execution.workflow_id)
            .await?;
        let events = self.runs.find_step_events(run).await?;
        let tries = self.logs.tries_of(tenant, run.0).await?;
        let steps = steps_view(&execution, workflow.as_ref(), &events, &tries);
        Ok(Some((steps, workflow)))
    }

    pub async fn output(
        &self,
        tenant: &TenantId,
        run: ExecutionId,
        log: Uuid,
        ask: &OutputAsk,
    ) -> Result<Option<Value>, RepositoryError> {
        let Some(execution) = self.runs.find_by_id_for_tenant(tenant, run).await? else {
            return Ok(None);
        };
        let run_ended = has_ended(&execution.status);
        let until = Instant::now() + ask.wait;
        let mut from = ask.from;
        loop {
            let Some(kept) = self.logs.find(tenant, run.0, log).await? else {
                return Ok(None);
            };
            let from = *from.get_or_insert_with(|| match ask.tail_bytes {
                Some(tail) => kept.written.saturating_sub(tail),
                None => 0,
            });
            let pieces = if from < kept.written {
                self.logs.pieces(log, from, ask.max_bytes).await?
            } else {
                Vec::new()
            };
            let read = page(&kept, run_ended, from, pieces, ask.max_bytes);
            let nothing = read.next == from && !read.ended;
            let now = Instant::now();
            if nothing && now < until {
                tokio::time::sleep(LOOK_EVERY.min(until - now)).await;
                continue;
            }
            return Ok(Some(output_view(&kept, run_ended, from, &read)));
        }
    }
}

fn has_ended(status: &ExecutionStatus) -> bool {
    matches!(
        status,
        ExecutionStatus::Completed | ExecutionStatus::Failed | ExecutionStatus::Cancelled
    )
}

fn output_view(kept: &TryRecord, run_ended: bool, from: u64, read: &LogRead) -> Value {
    let pieces: Vec<Value> = read
        .pieces
        .iter()
        .map(|piece| {
            json!({
                "at": piece.at,
                "stream": piece.stream.as_str(),
                "time": piece.time,
                "text": piece.text,
            })
        })
        .collect();
    json!({
        "log": kept.log,
        "from": from,
        "pieces": pieces,
        "next": read.next,
        "left_out": read.left_out.map(|gap| json!({"at": gap.at, "bytes": gap.bytes})),
        "ended": read.ended,
        "expired": read.expired,
        "attempt": attempt_view(kept, run_ended),
    })
}

/// A try of a step. What AEGIS does not know is null.
fn attempt_view(kept: &TryRecord, run_ended: bool) -> Value {
    json!({
        "log": kept.log,
        "step": kept.step_name,
        "attempt": kept.attempt,
        "phase": kept.phase.as_str(),
        "server": {"id": kept.server.id, "name": kept.server.name},
        "container": kept.container_id.as_deref().map(|id| id.get(..12).unwrap_or(id)),
        "image": kept.image,
        "image_digest": Value::Null,
        "cpu_millis": kept.cpu_millis,
        "memory": kept.memory,
        "accepted_at": kept.accepted_at,
        "started_at": kept.started_at,
        "ended_at": kept.ended_at,
        "exit_code": kept.exit_code,
        "out_of_memory": Value::Null,
        "error": kept.error,
        "output": {
            "bytes": kept.written,
            "left_out": kept.left_out,
            "ended": run_ended || kept.ended_at.is_some(),
        },
    })
}

/// One time the run was in a state.
#[derive(Default)]
struct Visit<'a> {
    entered_at: Option<DateTime<Utc>>,
    ended_at: Option<DateTime<Utc>>,
    failed: bool,
    error: Option<&'a str>,
    asks_a_person: bool,
    child: Option<&'a str>,
    tries: Vec<&'a TryRecord>,
}

/// What the run's events say.
#[derive(Default)]
struct Trail<'a> {
    started_at: Option<DateTime<Utc>>,
    ended_at: Option<DateTime<Utc>>,
    error: Option<&'a str>,
    visits: HashMap<&'a str, Vec<Visit<'a>>>,
    /// The states that wait for their concurrency group.
    queued: HashSet<&'a str>,
}

/// When the worker says an event happened, or else when it was stored.
fn time_of(event: &WorkflowExecutionEventRecord) -> DateTime<Utc> {
    event
        .payload
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(|time| DateTime::parse_from_rfc3339(time).ok())
        .map_or(event.recorded_at, |time| time.with_timezone(&Utc))
}

/// The text an event holds as `field`, unless it is empty.
fn text_of<'e>(event: &'e WorkflowExecutionEventRecord, field: &str) -> Option<&'e str> {
    event
        .payload
        .get(field)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

impl<'a> Trail<'a> {
    fn of(events: &'a [WorkflowExecutionEventRecord], tries: &'a [TryRecord]) -> Self {
        let mut trail = Self::default();
        for event in events {
            trail.read(event);
        }
        for kept in tries {
            let visits = trail.visits.entry(&kept.state_name).or_default();
            // The event that the state was entered may come after its try.
            while visits.len() < kept.visit.max(1) as usize {
                visits.push(Visit {
                    entered_at: Some(kept.accepted_at),
                    ..Default::default()
                });
            }
            visits[kept.visit.max(1) as usize - 1].tries.push(kept);
        }
        trail
    }

    fn read(&mut self, event: &'a WorkflowExecutionEventRecord) {
        let at = time_of(event);
        let state = text_of(event, "state_name").or_else(|| text_of(event, "parent_state_name"));
        let last = state.and_then(|state| self.visits.get_mut(state)?.last_mut());
        match event.event_type.as_str() {
            "WorkflowExecutionStarted" => self.started_at = Some(at),
            "WorkflowExecutionCompleted" => self.ended_at = Some(at),
            "WorkflowExecutionFailed" | "WorkflowExecutionCancelled" => {
                self.ended_at = Some(at);
                self.error = text_of(event, "error").or(self.error);
            }
            "WorkflowConcurrencyWaiting" => self.queued.extend(state),
            "WorkflowStateEntered" => {
                if let Some(state) = state {
                    self.queued.remove(state);
                    self.visits.entry(state).or_default().push(Visit {
                        entered_at: Some(at),
                        ..Default::default()
                    });
                }
            }
            "WorkflowStateExited" => {
                if let Some(visit) = last {
                    let output = event.payload.get("output");
                    let of_output = |field: &str| output?.get(field)?.as_str();
                    visit.ended_at = Some(at);
                    visit.failed = of_output("status") == Some("failed");
                    if visit.failed {
                        visit.error = of_output("error");
                    }
                }
            }
            "HumanInputRequested" => {
                if let Some(visit) = last {
                    visit.asks_a_person = true;
                }
            }
            "SubworkflowTriggered" => {
                if let Some(visit) = last {
                    visit.child = text_of(event, "child_execution_id");
                }
            }
            _ => {}
        }
    }
}

impl Visit<'_> {
    /// Its state, in a run that stands at `run`.
    fn state(&self, run: &ExecutionStatus) -> &'static str {
        match (self.ended_at, run) {
            (Some(_), _) if self.failed => "failed",
            (Some(_), _) => "passed",
            (None, ExecutionStatus::Cancelled) => "cancelled",
            // It never exited: what ended it ended the run.
            (None, ExecutionStatus::Failed) => "failed",
            (None, ExecutionStatus::Completed) => "passed",
            (None, _) if self.asks_a_person => "waiting_for_person",
            (None, _) => "running",
        }
    }

    /// What its containers do, and since when.
    fn doing(&self) -> (&'static str, Option<DateTime<Utc>>) {
        let open = self.tries.iter().find(|kept| kept.ended_at.is_none());
        match (open, self.tries.last()) {
            (Some(open), _) => (open.phase.as_str(), Some(open.phase_since)),
            (None, Some(last)) if last.phase == StepPhase::WaitingToRetry => {
                (last.phase.as_str(), last.ended_at)
            }
            (None, Some(last)) => (StepPhase::SavingResults.as_str(), last.ended_at),
            (None, None) => ("waiting_for_server", self.entered_at),
        }
    }
}

fn kind_of(state: &WorkflowState) -> &'static str {
    match &state.kind {
        StateKind::Agent { .. } => "Agent",
        StateKind::System { .. } => "System",
        StateKind::Action { .. } => "Action",
        StateKind::Human { .. } => "Human",
        StateKind::ParallelAgents { .. } => "ParallelAgents",
        StateKind::ContainerRun { .. } => "ContainerRun",
        StateKind::ParallelContainerRun { .. } => "ParallelContainerRun",
        StateKind::ImageBuild { .. } => "image.build",
        StateKind::Subworkflow { .. } => "Subworkflow",
    }
}

fn runs_containers(state: &WorkflowState) -> bool {
    matches!(
        state.kind,
        StateKind::ContainerRun { .. } | StateKind::ParallelContainerRun { .. }
    )
}

/// The workflow's states from its beginning on: those as many steps away
/// from it by name.
fn in_order(workflow: &Workflow) -> Vec<(&str, &WorkflowState)> {
    let states: HashMap<&str, &WorkflowState> = workflow
        .spec
        .states
        .iter()
        .map(|(name, state)| (name.as_str(), state))
        .collect();
    let mut depth: HashMap<&str, usize> =
        HashMap::from([(workflow.spec.initial_state.as_str(), 0)]);
    // Each round reaches one state more, or none is left to reach.
    for _ in 0..states.len() {
        let mut reached = Vec::new();
        for (name, state) in &states {
            if let Some(at) = depth.get(name) {
                reached.extend(
                    state
                        .transitions
                        .iter()
                        .map(|t| (t.target.as_str(), at + 1)),
                );
            } else if !state.needs.is_empty() {
                let needs: Option<Vec<usize>> = state
                    .needs
                    .iter()
                    .map(|need| depth.get(need.as_str()).copied())
                    .collect();
                if let Some(at) = needs.and_then(|needs| needs.into_iter().max()) {
                    reached.push((*name, at + 1));
                }
            }
        }
        for (name, at) in reached {
            depth.entry(name).or_insert(at);
        }
    }
    let mut ordered: Vec<_> = states.into_iter().collect();
    ordered.sort_by_key(|(name, _)| (depth.get(name).copied().unwrap_or(usize::MAX), *name));
    ordered
}

/// Where `execution` came from, with only what is known: what Carbon Forge
/// dispatched it with, else whether a person started it. Nothing else of the
/// run's input is answered.
pub fn origin_view(execution: &WorkflowExecution) -> Value {
    let pipeline = execution
        .input
        .get(CARBON_PIPELINE_INPUT_KEY)
        .and_then(Value::as_object);
    let kind = match pipeline {
        Some(_) => "carbon_forge",
        None if execution.initiating_user_sub.is_some() => "person",
        None => "other",
    };
    let mut origin = Map::new();
    origin.insert("kind".to_string(), json!(kind));
    let Some(pipeline) = pipeline else {
        return Value::Object(origin);
    };
    for key in ["run_id", "event", "tree", "lane", "cut"] {
        if let Some(text) = pipeline
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            origin.insert(key.to_string(), json!(text));
        }
    }
    if let Some(revision) = pipeline.get("revision_id").and_then(Value::as_i64) {
        origin.insert("revision".to_string(), json!(revision));
    }
    Value::Object(origin)
}

/// A text of a workflow that a run fills in when it comes to the state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rendered {
    /// The name of a container step.
    StepName,
    /// The image of a container step.
    StepImage,
    /// The concurrency group of a state, or of the whole run.
    Group,
    /// The workflow that a `Subworkflow` state starts.
    ChildWorkflow,
}

/// Whether `value`, what a run holds as `what` of its state `state_name`, is
/// told to every reader of the run: `workflow` writes it out itself, with
/// nothing to fill in. Any other value may hold what an earlier step put out.
///
/// The value is compared with the text too, because a version can be
/// registered again over the one the run ran. Of a state with several steps,
/// all must write it out. No `state_name` is the whole run, whose group is
/// filled in from its input, before any step.
pub fn is_told(
    workflow: Option<&Workflow>,
    state_name: Option<&str>,
    what: Rendered,
    value: &str,
) -> bool {
    let Some(state_name) = state_name else {
        return what == Rendered::Group;
    };
    let state = workflow.and_then(|workflow| {
        let mut states = workflow.spec.states.iter();
        states.find(|(name, _)| name.as_str() == state_name)
    });
    let Some((_, state)) = state else {
        return false;
    };
    let steps: Vec<(&str, &str)> = match &state.kind {
        StateKind::ContainerRun { name, image, .. } => vec![(name.as_str(), image.as_str())],
        StateKind::ParallelContainerRun { steps, .. } => steps
            .iter()
            .map(|step| (step.name.as_str(), step.image.as_str()))
            .collect(),
        _ => Vec::new(),
    };
    let texts: Vec<&str> = match what {
        Rendered::StepName => steps.iter().map(|(name, _)| *name).collect(),
        Rendered::StepImage => steps.iter().map(|(_, image)| *image).collect(),
        Rendered::Group => state
            .concurrency
            .iter()
            .map(|concurrency| concurrency.group.as_str())
            .collect(),
        Rendered::ChildWorkflow => match &state.kind {
            StateKind::Subworkflow { workflow_id, .. } => vec![workflow_id.as_str()],
            _ => Vec::new(),
        },
    };
    // A try holds its image named in full.
    let in_full = |text: &str| {
        what == Rendered::StepImage
            && ImageName::parse(text).is_ok_and(|image| image.to_string() == value)
    };
    texts.iter().all(|text| !text.contains("{{"))
        && texts.iter().any(|text| *text == value || in_full(text))
}

/// The run `execution` with every step of `workflow`, what its `events` say
/// of each, and the `tries` of its containers. It holds none of the run's
/// input or blackboard as such. An `error`, and the `step` and `image` of a
/// try, may hold what a step put out; [`is_told`] says when a try's do not.
pub fn steps_view(
    execution: &WorkflowExecution,
    workflow: Option<&Workflow>,
    events: &[WorkflowExecutionEventRecord],
    tries: &[TryRecord],
) -> Value {
    let trail = Trail::of(events, tries);
    let ended = has_ended(&execution.status);
    let steps: Vec<Value> = workflow
        .map(in_order)
        .unwrap_or_default()
        .into_iter()
        .map(|(name, state)| step_view(execution, &trail, name, state))
        .collect();
    json!({
        "execution_id": execution.id.to_string(),
        "workflow_name": workflow.map(|workflow| &workflow.metadata.name),
        "status": format!("{:?}", execution.status).to_lowercase(),
        "error": trail.error,
        "created_at": execution.started_at,
        "started_at": trail.started_at,
        "ended_at": ended.then(|| trail.ended_at.unwrap_or(execution.last_transition_at)),
        "start": Value::Null,
        "origin": origin_view(execution),
        "steps": steps,
    })
}

fn step_view(
    execution: &WorkflowExecution,
    trail: &Trail<'_>,
    name: &str,
    state: &WorkflowState,
) -> Value {
    let run = &execution.status;
    let ended = has_ended(run);
    let visits = trail.visits.get(name).map(Vec::as_slice).unwrap_or(&[]);
    let now = match visits.last() {
        _ if trail.queued.contains(name) && !ended => "waiting",
        Some(visit) => visit.state(run),
        None if state.needs.is_empty() || *run == ExecutionStatus::Pending => "not_reached",
        None if ended => "skipped",
        None => "waiting",
    };
    let (doing, since) = match visits.last() {
        Some(visit) if now == "running" && runs_containers(state) => {
            let (doing, since) = visit.doing();
            (Some(doing), since)
        }
        Some(visit) if now == "running" || now == "waiting_for_person" => (None, visit.entered_at),
        _ => (None, None),
    };
    let visits: Vec<Value> = visits
        .iter()
        .enumerate()
        .map(|(at, visit)| {
            let state = visit.state(run);
            let cut_off = visit.ended_at.is_none() && state == "failed";
            let attempts: Vec<Value> = visit
                .tries
                .iter()
                .map(|kept| attempt_view(kept, ended))
                .collect();
            json!({
                "visit": at + 1,
                "state": state,
                "entered_at": visit.entered_at,
                "ended_at": visit.ended_at.or(trail.ended_at.filter(|_| ended)),
                "error": visit.error.or(trail.error.filter(|_| cut_off)),
                "child_execution_id": visit.child,
                "attempts": attempts,
            })
        })
        .collect();
    json!({
        "name": name,
        "kind": kind_of(state),
        "needs": state.needs.iter().map(|need| need.as_str()).collect::<Vec<_>>(),
        "transitions": state.transitions.iter().map(|t| t.target.as_str()).collect::<Vec<_>>(),
        "state": now,
        "doing": doing,
        "since": since,
        "visits": visits,
    })
}

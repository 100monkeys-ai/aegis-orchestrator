// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The runner a container step is for (ADR-117, Update of 2026-12-30;
//! DEC-117 clause 10; zaru ITEM-907).
//!
//! A step names a machine by its node id, or by labels that the machine must
//! all have. All steps of a run are on one machine, so what the steps name is
//! joined to one [`RunsOn`].

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::run_tree::RUN_TREE_VOLUME;
use crate::domain::runtime::ContainerVolumeMount;
use crate::domain::workflow::{
    run_repository_volume, StateKind, StateName, WorkflowSpec, WorkflowStorageClass,
    WorkflowStorageSpec, RUN_ATTACHMENTS_VOLUME,
};

const MAX_LABELS: usize = 16;
const MAX_LABEL_LENGTH: usize = 64;

/// A step's `edge`, as it is written: `labels` or `node`, one of the two.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunnerKeys {
    /// Labels the machine must all have, 1 to 16.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    /// The machine's node id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
}

/// The runner a step is for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RunnerKeys", into = "RunnerKeys")]
pub enum RunnerChoice {
    Node(Uuid),
    Labels(Vec<String>),
}

impl TryFrom<RunnerKeys> for RunnerChoice {
    type Error = String;

    fn try_from(keys: RunnerKeys) -> Result<Self, String> {
        match (keys.node, keys.labels) {
            (Some(node), labels) if labels.is_empty() => Uuid::try_parse(&node)
                .map(Self::Node)
                .map_err(|_| format!("edge.node '{node}' is not a node id")),
            (None, labels) if !labels.is_empty() => {
                if labels.len() > MAX_LABELS {
                    return Err(format!("edge.labels names more than {MAX_LABELS} labels"));
                }
                match labels.iter().find(|label| !is_label(label)) {
                    Some(label) => Err(format!(
                        "edge.labels: '{label}' is no label: 1 to {MAX_LABEL_LENGTH} letters, digits and . _ : / -, beginning with a letter or a digit"
                    )),
                    None => Ok(Self::Labels(labels)),
                }
            }
            _ => Err("edge must have either `labels` or `node`".to_string()),
        }
    }
}

impl From<RunnerChoice> for RunnerKeys {
    fn from(choice: RunnerChoice) -> Self {
        match choice {
            RunnerChoice::Node(node) => Self {
                node: Some(node.to_string()),
                ..Self::default()
            },
            RunnerChoice::Labels(labels) => Self { labels, node: None },
        }
    }
}

fn is_label(label: &str) -> bool {
    label.len() <= MAX_LABEL_LENGTH
        && label.starts_with(|c: char| c.is_ascii_alphanumeric())
        && label
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '-'))
}

/// The machine a run is for: what all of its steps name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunsOn {
    pub node: Option<Uuid>,
    /// Every label a step names, each once.
    pub labels: Vec<String>,
}

impl RunsOn {
    /// The machine in words, such as "a runner with the labels linux and gpu".
    pub fn said(&self) -> String {
        let labels = match self.labels.as_slice() {
            [] => None,
            [label] => Some(format!("the label {label}")),
            [first @ .., last] => Some(format!("the labels {} and {last}", first.join(", "))),
        };
        match (self.node, labels) {
            (Some(node), None) => format!("edge host {node}"),
            (Some(node), Some(labels)) => format!("edge host {node} with {labels}"),
            (None, Some(labels)) => format!("a runner with {labels}"),
            (None, None) => "a runner".to_string(),
        }
    }
}

/// The states of `spec` by name, so that the same workflow is refused with
/// the same sentence.
fn by_name(spec: &WorkflowSpec) -> Vec<(&StateName, &StateKind)> {
    let mut states: Vec<_> = spec.states.iter().map(|(n, s)| (n, &s.kind)).collect();
    states.sort_by(|(a, _), (b, _)| a.as_str().cmp(b.as_str()));
    states
}

/// The machine the container steps of `spec` are for, or `None` when they
/// name none. Refused, with the state and the reason, where only some name
/// one, or two name different machines.
pub fn runs_on(spec: &WorkflowSpec) -> Result<Option<RunsOn>, (StateName, String)> {
    let mut named: Option<(&StateName, RunsOn)> = None;
    let mut hosted: Option<&StateName> = None;
    for (state, kind) in by_name(spec) {
        let runner = match kind {
            StateKind::ContainerRun { runner, .. }
            | StateKind::ParallelContainerRun { runner, .. } => runner,
            _ => continue,
        };
        let Some(choice) = runner.as_deref() else {
            hosted = hosted.or(Some(state));
            continue;
        };
        let (_, joined) = named.get_or_insert_with(|| (state, RunsOn::default()));
        match choice {
            RunnerChoice::Node(node) => {
                if joined.node.is_some_and(|other| other != *node) {
                    let why = "it names another machine than an earlier state, and a run is on one machine";
                    return Err((state.clone(), why.to_string()));
                }
                joined.node = Some(*node);
            }
            RunnerChoice::Labels(labels) => {
                for label in labels {
                    if !joined.labels.contains(label) {
                        joined.labels.push(label.clone());
                    }
                }
            }
        }
    }
    match (named, hosted) {
        (Some((first, _)), Some(hosted)) => Err((
            hosted.clone(),
            format!("it names no runner and state {first} does, and a run is on one machine"),
        )),
        (named, _) => Ok(named.map(|(_, runs_on)| runs_on)),
    }
}

/// Whether `kind` is a container state that names a runner.
pub fn names_a_runner(kind: &StateKind) -> bool {
    matches!(
        kind,
        StateKind::ContainerRun {
            runner: Some(_),
            ..
        } | StateKind::ParallelContainerRun {
            runner: Some(_),
            ..
        }
    )
}

/// Where a run's input keeps the machine its start named for the whole run,
/// as `{"node": <id>}`. The workflow is not given it.
pub const NAMED_MACHINE_INPUT_KEY: &str = "edge_run_on";

/// Keep in a run's `input` the machine that `edge`, an argument of its start,
/// names. An input that is no object is first wrapped as `{"input": <value>}`.
pub fn name_machine(edge: &serde_json::Value, input: &mut serde_json::Value) -> Result<(), String> {
    let node = machine_of(edge)?;
    if !input.is_object() {
        let given = input.take();
        *input = serde_json::json!({ "input": given });
    }
    input[NAMED_MACHINE_INPUT_KEY] = serde_json::json!({ "node": node });
    Ok(())
}

/// The machine the start of the run of `input` named, if it named one.
pub fn named_machine(input: &serde_json::Value) -> Result<Option<Uuid>, String> {
    let named = input.get(NAMED_MACHINE_INPUT_KEY);
    named.map(machine_of).transpose()
}

fn machine_of(edge: &serde_json::Value) -> Result<Uuid, String> {
    let choice = serde_json::from_value(edge.clone());
    match choice.map_err(|e| format!("A run's machine was not understood: {e}"))? {
        RunnerChoice::Node(node) => Ok(node),
        RunnerChoice::Labels(_) => Err(
            "A start names one machine by its `node`; labels are named by the workflow's steps"
                .to_string(),
        ),
    }
}

/// The machine a run of `spec` is for: `named` by its start for all of its
/// steps, else what they name ([`runs_on`]). Refused in a sentence.
pub fn run_on(spec: &WorkflowSpec, named: Option<Uuid>) -> Result<Option<RunsOn>, String> {
    let of_steps = runs_on(spec);
    let Some(node) = named else {
        return of_steps.map_err(|(state, why)| format!("State {state}: {why}"));
    };
    let mut on = RunsOn {
        node: Some(node),
        labels: Vec::new(),
    };
    let mut has_steps = false;
    for (state, kind) in by_name(spec) {
        let (StateKind::ContainerRun { runner, .. }
        | StateKind::ParallelContainerRun { runner, .. }) = kind
        else {
            continue;
        };
        has_steps = true;
        match runner.as_deref() {
            Some(RunnerChoice::Node(other)) if *other != node => {
                return Err(format!(
                    "State {state} names another machine than the start of the run"
                ));
            }
            Some(RunnerChoice::Labels(labels)) => {
                for label in labels {
                    if !on.labels.contains(label) {
                        on.labels.push(label.clone());
                    }
                }
            }
            _ => {}
        }
    }
    if !has_steps {
        return Err(
            "The start names a machine, and the workflow has no container step".to_string(),
        );
    }
    Ok(Some(on))
}

/// What of `spec` a runner is not given, in a sentence without its end, or
/// `None` where it is given everything. A step's cache is no reason: the step
/// runs without it and says so.
pub fn what_not_carried(spec: &WorkflowSpec) -> Option<String> {
    for (state, kind) in by_name(spec) {
        let why = match kind {
            StateKind::ContainerRun {
                volumes,
                registry_credentials,
                ..
            } => step_not_carried(
                &spec.storage,
                volumes,
                registry_credentials.is_some(),
                spec.states[state].artifacts.is_some(),
            ),
            StateKind::ParallelContainerRun { steps, .. } => steps.iter().find_map(|step| {
                step_not_carried(
                    &spec.storage,
                    &step.volumes,
                    step.registry_credentials.is_some(),
                    step.artifacts.is_some(),
                )
            }),
            StateKind::ImageBuild { .. } => Some("an image is not built on a runner".to_string()),
            _ => None,
        };
        if let Some(why) = why {
            return Some(format!("State {state} cannot run on a runner: {why}"));
        }
    }
    None
}

fn step_not_carried(
    storage: &WorkflowStorageSpec,
    volumes: &[ContainerVolumeMount],
    credential: bool,
    artifacts: bool,
) -> Option<String> {
    if credential {
        return Some("a registry's credential is not sent to a runner".to_string());
    }
    if artifacts {
        return Some("an artifact is not fetched from a runner".to_string());
    }
    volumes.iter().find_map(|volume| {
        if volume.name != RUN_TREE_VOLUME {
            return volume_not_carried(storage, &volume.name);
        }
        (!volume.read_only).then(|| {
            format!(
                "a run's files are read-only there: mount `{RUN_TREE_VOLUME}` with read_only: true"
            )
        })
    })
}

/// Why the volume `name` is not mounted on a runner, or `None` for one that
/// the workflow declares for its steps to share and that ends with the run.
fn volume_not_carried(storage: &WorkflowStorageSpec, name: &str) -> Option<String> {
    let reserved = run_repository_volume(name).is_some() || name == RUN_ATTACHMENTS_VOLUME;
    let mut declared = storage.shared_volumes.iter();
    match declared.find(|volume| !reserved && volume.name == name) {
        None => Some(format!("the volume {name} is not mounted on a runner")),
        Some(volume) if volume.storage_class == WorkflowStorageClass::Ephemeral => None,
        Some(_) => Some(format!(
            "the volume {name} is kept after its run, and a runner keeps none"
        )),
    }
}

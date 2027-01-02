// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The runner a container step is for (ADR-117, Update of 2026-12-30;
//! DEC-117 clause 10; zaru ITEM-907).
//!
//! A step names a machine by its node id, by labels that the machine must all
//! have, or by an edge group that it is a member of. All steps of a run are on
//! one machine, so what the steps name is joined to one [`RunsOn`]. Beside the
//! name, a pipeline may let our servers take over a run that has no machine.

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
const MAX_GROUP_LENGTH: usize = 128;
/// What [`is_group_name`] asks for, in words.
pub const GROUP_NAME_RULE: &str = "1 to 128 characters that can all be seen, with no space but the ordinary one, never two together, and none at its ends";

/// A step's `edge`, as it is written: exactly one of `labels`, `node` and
/// `group`, and `or_hosted` where the pipeline allows it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunnerKeys {
    /// Labels the machine must all have, 1 to 16.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    /// The machine's node id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// The name of an edge group of the workspace. Its first member that is
    /// registered for builds and free takes the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Whether the run starts on the hosted servers when no machine takes it:
    /// at once when none fits or the code is a fork's, and after five minutes
    /// in which none that fits was connected. All steps say the same.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub or_hosted: bool,
}

/// The runner a step is for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RunnerKeys", into = "RunnerKeys")]
pub struct RunnerChoice {
    pub runner: NamedRunner,
    /// Whether our servers may take the run over while it has no machine.
    pub or_hosted: bool,
}

/// How a step names its runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamedRunner {
    Node(Uuid),
    Labels(Vec<String>),
    /// A member of the edge group of this name.
    Group(String),
}

impl TryFrom<RunnerKeys> for RunnerChoice {
    type Error = String;

    fn try_from(keys: RunnerKeys) -> Result<Self, String> {
        let runner = match (keys.node, keys.group, keys.labels) {
            (Some(node), None, labels) if labels.is_empty() => Uuid::try_parse(&node)
                .map(NamedRunner::Node)
                .map_err(|_| format!("edge.node '{node}' is not a node id"))?,
            (None, Some(group), labels) if labels.is_empty() => {
                if !is_group_name(&group) {
                    return Err(format!(
                        "edge.group must be an edge group's name, {GROUP_NAME_RULE}"
                    ));
                }
                NamedRunner::Group(group)
            }
            (None, None, labels) if !labels.is_empty() => {
                if labels.len() > MAX_LABELS {
                    return Err(format!("edge.labels names more than {MAX_LABELS} labels"));
                }
                if let Some(label) = labels.iter().find(|label| !is_label(label)) {
                    return Err(format!(
                        "edge.labels: '{label}' is no label: 1 to {MAX_LABEL_LENGTH} letters, digits and . _ : / -, beginning with a letter or a digit"
                    ));
                }
                NamedRunner::Labels(labels)
            }
            _ => return Err("edge must have exactly one of `labels`, `node` and `group`".into()),
        };
        Ok(Self {
            runner,
            or_hosted: keys.or_hosted,
        })
    }
}

impl From<RunnerChoice> for RunnerKeys {
    fn from(choice: RunnerChoice) -> Self {
        let mut keys = Self {
            or_hosted: choice.or_hosted,
            ..Self::default()
        };
        match choice.runner {
            NamedRunner::Node(node) => keys.node = Some(node.to_string()),
            NamedRunner::Labels(labels) => keys.labels = labels,
            NamedRunner::Group(group) => keys.group = Some(group),
        }
        keys
    }
}

/// Whether an edge group may have this name and a step may give it: two names
/// that differ also look different, as far as spaces and blanks go.
pub fn is_group_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(' ')
        && !name.ends_with(' ')
        && !name.contains("  ")
        && name.chars().count() <= MAX_GROUP_LENGTH
        && !name.chars().any(is_invisible)
}

/// Whether `c` is not seen where it stands in a text: a control character, a
/// space other than the ordinary one, the blank Braille pattern, or one that
/// Unicode has programs ignore, such as those that turn the direction of the
/// text around them.
fn is_invisible(c: char) -> bool {
    c.is_control()
        || (c.is_whitespace() && c != ' ')
        || matches!(
            c,
            '\u{ad}'
                | '\u{34f}'
                | '\u{61c}'
                | '\u{115f}'..='\u{1160}'
                | '\u{17b4}'..='\u{17b5}'
                | '\u{180b}'..='\u{180f}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{2800}'
                | '\u{3164}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}'
                | '\u{ffa0}'
                | '\u{fff0}'..='\u{fffb}'
                | '\u{1bca0}'..='\u{1bca3}'
                | '\u{1d173}'..='\u{1d17a}'
                | '\u{e0000}'..='\u{e0fff}'
        )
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
    /// The edge group the machine is a member of.
    pub group: Option<String>,
    /// Every label a step names, each once.
    pub labels: Vec<String>,
    /// Whether our servers may take the run over while it has no machine.
    pub or_hosted: bool,
}

impl RunsOn {
    /// The machine in words, such as "a runner with the labels linux and gpu".
    pub fn said(&self) -> String {
        let mut said = match self.node {
            Some(node) => format!("edge host {node}"),
            None => "a runner".to_string(),
        };
        if let Some(group) = &self.group {
            said.push_str(&format!(" of the group {group:?}"));
        }
        match self.labels.as_slice() {
            [] => {}
            [label] => said.push_str(&format!(" with the label {label}")),
            [first @ .., last] => {
                said.push_str(&format!(" with the labels {} and {last}", first.join(", ")));
            }
        }
        said
    }

    /// The machine must also be what `runner` names. Refused, with the reason,
    /// where it cannot be both.
    fn also(&mut self, runner: &NamedRunner) -> Result<(), String> {
        match runner {
            NamedRunner::Node(node) => {
                if self.node.is_some_and(|other| other != *node) {
                    let why = "it names another machine than an earlier state, and a run is on one machine";
                    return Err(why.to_string());
                }
                self.node = Some(*node);
            }
            NamedRunner::Group(group) => {
                if self.group.as_ref().is_some_and(|other| other != group) {
                    let why =
                        "it names another group than an earlier state, and a run is on one machine";
                    return Err(why.to_string());
                }
                self.group = Some(group.clone());
            }
            NamedRunner::Labels(labels) => {
                for label in labels {
                    if !self.labels.contains(label) {
                        self.labels.push(label.clone());
                    }
                }
            }
        }
        Ok(())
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
/// one, two name different machines, or only some let our servers take over.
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
        let (first, joined) = named.get_or_insert_with(|| {
            let on = RunsOn {
                or_hosted: choice.or_hosted,
                ..RunsOn::default()
            };
            (state, on)
        });
        if joined.or_hosted != choice.or_hosted {
            let why = format!(
                "its `or_hosted` is not that of state {first}, and a run is moved as a whole"
            );
            return Err((state.clone(), why));
        }
        let joined = joined.also(&choice.runner);
        joined.map_err(|why| (state.clone(), why))?;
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
        RunnerChoice {
            runner: NamedRunner::Node(node),
            or_hosted: false,
        } => Ok(node),
        _ => Err(
            "A start names one machine by its `node`; the workflow's steps name labels, a group and `or_hosted`"
                .to_string(),
        ),
    }
}

/// The machine a run of `spec` is for: `named` by its start for all of its
/// steps, else what they name ([`runs_on`]). A run whose start named its
/// machine is not moved to our servers. Refused in a sentence.
pub fn run_on(spec: &WorkflowSpec, named: Option<Uuid>) -> Result<Option<RunsOn>, String> {
    let of_steps = runs_on(spec);
    let Some(node) = named else {
        return of_steps.map_err(|(state, why)| format!("State {state}: {why}"));
    };
    let mut on = RunsOn {
        node: Some(node),
        ..RunsOn::default()
    };
    let mut has_steps = false;
    for (state, kind) in by_name(spec) {
        let (StateKind::ContainerRun { runner, .. }
        | StateKind::ParallelContainerRun { runner, .. }) = kind
        else {
            continue;
        };
        has_steps = true;
        match runner.as_deref().map(|choice| &choice.runner) {
            Some(NamedRunner::Node(other)) if *other != node => {
                return Err(format!(
                    "State {state} names another machine than the start of the run"
                ));
            }
            Some(runner) => on
                .also(runner)
                .map_err(|why| format!("State {state}: {why}"))?,
            None => {}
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Carbon Forge checks a pipeline's file before it sends a run here. It has
    /// the same list beside `runner-placement.test.ts`: change both together.
    #[test]
    fn a_group_name_is_taken_or_refused_as_the_shared_list_says() {
        #[derive(Deserialize)]
        struct Names {
            longest: usize,
            taken: Vec<String>,
            refused: Vec<String>,
        }
        let list = include_str!("../../tests/fixtures/edge-group-names.json");
        let mut names: Names = serde_json::from_str(list).unwrap();
        names.taken.push("\u{1f680}".repeat(names.longest));
        names.refused.push("a".repeat(names.longest + 1));
        for name in &names.taken {
            assert!(is_group_name(name), "{name:?} is refused");
        }
        for name in &names.refused {
            assert!(!is_group_name(name), "{name:?} is taken");
        }
    }
}

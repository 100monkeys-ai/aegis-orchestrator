// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A proposed run's restrictions (Carbon Forge ADR-0217 D2.4)
//!
//! When a lane changes a pipeline file, Carbon Forge runs the lane's
//! version of it, labelled proposed, on that lane only. A proposed run
//! never gates, and AEGIS holds it to D2.4's restrictions:
//!
//! - **No vault.** Its workflow names no vault path: no `((secret.…))`
//!   anywhere in its manifest and no `registry_credentials`, refused at its
//!   start. A step of the run that comes to name a `((secret.…))` at run
//!   time, a template rendering one, is refused before any value is read
//!   ([`PROPOSED_RUN_READS_NO_VAULT`]).
//! - **No environment.** A workflow with a state that names a deploy
//!   environment (ADR-0217 D3.9) is refused at its start, and no state of a
//!   proposed run enters one
//!   ([`PROPOSED_RUN_HAS_NO_ENVIRONMENT`](crate::domain::deploy_environment::PROPOSED_RUN_HAS_NO_ENVIRONMENT)).
//! - **A read-only token.** Its execution token's reach is read tools only
//!   ([`PROPOSED_RUN_TOOLS`]). A workflow whose declared reach holds any
//!   other Carbon Forge tool is refused at its start, so the token reads
//!   the lane and writes nothing, and never holds `lanes.approve`.
//! - **No persistent volume.** A workflow that declares a persistent
//!   workspace or shared volume is refused at its start, an agent state of a
//!   proposed run has the run's own workspace or none, and an agent whose
//!   definition declares a volume that does not end with the run
//!   ([`outlasts_its_run`]) is not started in one. A shadow run is held to the
//!   same, and so is a run that only its workload's token marks ([`HeldRun`];
//!   Update of 2026-12-30).
//! - **Nothing of its starter.** Such a run is not started with a repository
//!   or an attachment, and no agent in it, or started from it at any depth,
//!   has a profile, a connection, a repository, a conversation or an
//!   attachment of the person. Its agents' tools open no volume that a person
//!   keeps.
//!
//! Nor does such a run act with a person's profile: neither its workflow nor
//! the person who starts it names one ([`HeldRun::profile_refusal`]), and its
//! steps reach remote servers with no connection of a person.
//!
//! A run is proposed when its input says so in `carbon_pipeline.proposed`:
//! Carbon Forge sets it when it dispatches a lane's proposed pipeline, and
//! the stimulus router sets it for `content.proposed`. The flag only ever
//! narrows a run: a caller who sets it restricts its own run. What a proposed
//! run or a shadow run started is held to the same rules: its input says so
//! under [`STARTED_FROM_INPUT_KEY`].
//!
//! # A run that carries a lane's code (ADR-0217, Update of 2026-12-23, part C)
//!
//! A run on a lane carries code nobody has reviewed, whichever pipeline file
//! defines it and whoever started it. So does a run that takes its files from
//! a lane by its `trees`, and one that such a run started
//! ([`carries_lane_code`]). It is not proposed for that: it
//! starts, keeps its execution token and may satisfy a lane's gate. Only a
//! step of it that names a secret ([`LANE_RUN_READS_NO_VAULT`]) and a state
//! that names an environment
//! ([`LANE_RUN_HAS_NO_ENVIRONMENT`](crate::domain::deploy_environment::LANE_RUN_HAS_NO_ENVIRONMENT))
//! are refused, and it is given no publish binding.

use serde_json::Value;

use crate::domain::agent::VolumeSpec;
use crate::domain::deploy_environment::RunOrigin;
use crate::domain::execution::{
    AttachmentRef, CONTEXTS_INPUT_KEY, CONVERSATION_INPUT_KEY, PROFILE_BOUNDS_INPUT_KEY,
    PROFILE_INPUT_KEY, STARTED_FROM_INPUT_KEY,
};
use crate::domain::execution_token::{declared_reach, CARBON_PIPELINE_INPUT_KEY};
use crate::domain::git_repo::REPOSITORIES_INPUT_KEY;
use crate::domain::run_tree::TREES_INPUT_KEY;
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{Workflow, WorkflowStorageClass};
use crate::domain::workload_identity_exchange::WorkloadInitiator;

/// The key under `carbon_pipeline` that marks a run proposed.
pub const PROPOSED_INPUT_KEY: &str = "proposed";

/// The key of a workflow run's input that lists the files attached to it
/// (AEGIS ADR-113, ADR-143 S4).
const ATTACHMENTS_INPUT_KEY: &str = "attachments";

/// The Carbon Forge tools a proposed run's execution token may hold: it
/// reads its lane and writes nothing.
pub const PROPOSED_RUN_TOOLS: &[&str] = &[
    "cortex.ground",
    "trees.materialize",
    "blobs.get",
    "symbols.drift",
];

/// The refusal of a proposed run's step that names a `((secret.…))`.
pub const PROPOSED_RUN_READS_NO_VAULT: &str = "This run is a proposed change, and a proposed run reads no vault: its step names a ((secret.…)), so the step was not run.";

/// The refusal of a step that names a secret in a run whose record says a
/// workload started it, and not which: what its token allows is not known.
pub const UNRECORDED_WORKLOAD_READS_NO_VAULT: &str = "This run was started by a machine its record does not name, and such a run reads no vault: its step names a ((secret.…)), so the step is not run.";

/// The refusal of a shadow run's step that names a `((secret.…))`: an
/// automatic run of a tree that has not cut over is held to a proposed run's
/// restrictions (Carbon Forge ADR-0229 D1.3), so it reads no vault.
pub const SHADOW_RUN_READS_NO_VAULT: &str = "This run shadows its tree's old CI, and a shadow run reads no vault: its step names a ((secret.…)), so the step was not run.";

/// The refusal of a step that names a secret in a run that carries a lane's
/// code (Carbon Forge ADR-0217, Update of 2026-12-23, C1, C2).
pub const LANE_RUN_READS_NO_VAULT: &str = "This run carries a lane's code, which has not been reviewed, and such a run reads no vault: its step names a secret, so the step was not run. A step that needs a secret belongs in a pipeline that runs on a landing, on a cut or on a schedule. Land the lane, then run it on the landed files.";

/// Whether the run of `input` that `workload` started carries a lane's code:
/// its input names a lane, for its pipeline or for its files, a run of files
/// that have not landed started it, or its token does not say it is the
/// trunk's (Carbon Forge ADR-0217, Update of 2026-12-23, C4).
pub fn carries_lane_code(input: &Value, workload: Option<&WorkloadInitiator>) -> bool {
    matches!(RunOrigin::of_input(input), RunOrigin::Lane(_))
        || takes_files_from_a_lane(input)
        || input.get(STARTED_FROM_INPUT_KEY).is_some()
        || workload.is_some_and(WorkloadInitiator::carries_lane_code)
}

/// Whether `input`'s `trees` names a lane. An entry that cannot be read could
/// name one.
fn takes_files_from_a_lane(input: &Value) -> bool {
    match input.get(TREES_INPUT_KEY) {
        None | Some(Value::Null) => false,
        Some(Value::Array(trees)) => trees.iter().any(|tree| match tree {
            Value::Object(tree) => tree.get("lane").is_some_and(|lane| !lane.is_null()),
            _ => true,
        }),
        Some(_) => true,
    }
}

/// The lane `input` names: its run's own, for its pipeline or for its files,
/// or the one it was started from.
pub fn lane_named(input: &Value) -> Option<&str> {
    let lane_of = |key: &str| input.get(key)?.get("lane")?.as_str();
    let of_its_files = || {
        let trees = input.get(TREES_INPUT_KEY)?.as_array()?;
        trees.iter().find_map(|tree| tree.get("lane")?.as_str())
    };
    lane_of(CARBON_PIPELINE_INPUT_KEY)
        .or_else(of_its_files)
        .or_else(|| lane_of(STARTED_FROM_INPUT_KEY))
}

/// Whether `input`, a run's input, marks the run proposed, or says that a
/// proposed run or a shadow run started it: a shadow run is held to a proposed
/// run's rules (Carbon Forge ADR-0229 D1.3).
pub fn is_proposed(input: &Value) -> bool {
    let marked = input
        .get(CARBON_PIPELINE_INPUT_KEY)
        .and_then(|pipeline| pipeline.get(PROPOSED_INPUT_KEY))
        .and_then(Value::as_bool)
        == Some(true);
    let started_as = input
        .get(STARTED_FROM_INPUT_KEY)
        .and_then(|mark| mark.get("as"))
        .and_then(Value::as_str);
    marked || matches!(started_as, Some("proposed" | "shadow"))
}

/// A run that is given nothing its starter keeps (Carbon Forge ADR-0217 D2.4,
/// Updates of 2026-12-22 and 2026-12-30): a proposed run, or a shadow run,
/// which is held to a proposed run's rules (ADR-0229 D1.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldRun {
    Proposed,
    Shadow,
}

impl HeldRun {
    /// What the run of `input` that `workload` started is held as, by its
    /// input's marks or by its workload's token alone; `None` for any other
    /// run.
    pub fn of(input: &Value, workload: Option<&WorkloadInitiator>) -> Option<Self> {
        let started_as = input
            .get(STARTED_FROM_INPUT_KEY)
            .and_then(|mark| mark.get("as"))
            .and_then(Value::as_str);
        // `is_proposed` counts the mark of a shadow run too, which is named
        // as what it is.
        if started_as == Some("shadow") {
            Some(Self::Shadow)
        } else if is_proposed(input)
            || workload.is_some_and(WorkloadInitiator::runs_a_lanes_own_file)
        {
            Some(Self::Proposed)
        } else if workload.is_some_and(WorkloadInitiator::shadows) {
            Some(Self::Shadow)
        } else {
            None
        }
    }

    /// Why such a run of `workflow` is not started, naming where the workflow
    /// declares a persistent volume, or `None` when it declares none.
    pub fn workflow_volume_refusal(self, workflow: &Workflow) -> Option<String> {
        let kept = persistent_volumes(workflow);
        if kept.is_empty() {
            return None;
        }
        let instead = match self {
            Self::Proposed => {
                "Use an ephemeral volume, or land the change and run it from the trunk."
            }
            Self::Shadow => "Use an ephemeral volume.",
        };
        Some(format!(
            "{}: its workflow '{}' declares one as {}, so it was not started. {instead}",
            self.volume_rule(),
            workflow.metadata.name,
            kept.join(" and ")
        ))
    }

    /// Why `agent`, whose definition declares `volumes`, is not started in
    /// such a run, or `None` when each of them ends with the run.
    pub fn agent_volume_refusal(self, agent: &str, volumes: &[VolumeSpec]) -> Option<String> {
        let kept: Vec<String> = volumes
            .iter()
            .filter(|volume| outlasts_its_run(volume))
            .map(|volume| format!("'{}'", volume.name))
            .collect();
        if kept.is_empty() {
            return None;
        }
        Some(format!(
            "{}: agent '{agent}' declares {} in its definition, which does not end with the run, so it was not started.",
            self.volume_rule(),
            kept.join(" and ")
        ))
    }

    /// The refusal of such a run's agent state whose workspace is not the
    /// run's own, the same whether the volume named exists or not.
    pub fn workspace_refusal(self) -> String {
        format!(
            "{}: its agent state names a workspace that is not the run's own, so it was not started.",
            self.volume_rule()
        )
    }

    /// Why such a run of `input` is not started, naming what it was given, or
    /// `None` when it was given no repository and no attachment.
    pub fn starter_files_refusal(self, input: &Value) -> Option<String> {
        let given: Vec<&str> = [REPOSITORIES_INPUT_KEY, ATTACHMENTS_INPUT_KEY]
            .into_iter()
            .filter(|key| match input.get(key) {
                None | Some(Value::Null) => false,
                Some(Value::Array(entries)) => !entries.is_empty(),
                Some(_) => true,
            })
            .collect();
        if given.is_empty() {
            return None;
        }
        Some(format!(
            "{}, and {} run works on no repository and no attachment of its starter: it was given {}, so it was not started.",
            self.what_it_is(),
            self.name(),
            given.join(" and ")
        ))
    }

    /// Why `agent`, an agent state of such a run, a child in it or an agent
    /// started from it, is not started, or `None` when it is given nothing of
    /// its person: `definition_profile` is the profile its definition names,
    /// `input` its own input before anything is inherited, `attachments` the
    /// files attached to it.
    pub fn agent_person_refusal(
        self,
        agent: &str,
        definition_profile: Option<uuid::Uuid>,
        input: &Value,
        attachments: &[AttachmentRef],
    ) -> Option<String> {
        let (this_run, name) = (self.what_it_is(), self.name());
        if definition_profile.is_some() {
            return Some(format!(
                "{this_run}, and {name} run's agent acts with no person's profile: agent '{agent}' names a profile in its definition, so it was not started."
            ));
        }
        let mut named: Vec<&str> = PERSON_INPUT_KEYS
            .iter()
            .copied()
            .filter(|key| input.get(key).is_some())
            .collect();
        if !attachments.is_empty() {
            named.push(ATTACHMENTS_INPUT_KEY);
        }
        if named.is_empty() {
            return None;
        }
        Some(format!(
            "{this_run}, and {name} run's agent acts with no person's profile, connections or files: agent '{agent}' was given {}, so it was not started.",
            named.join(", ")
        ))
    }

    fn what_it_is(self) -> &'static str {
        match self {
            Self::Proposed => "This run is a proposed change",
            Self::Shadow => "This run shadows its tree's old CI",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Proposed => "a proposed",
            Self::Shadow => "a shadow",
        }
    }

    fn volume_rule(self) -> &'static str {
        match self {
            Self::Proposed => "This run is a proposed change, and a proposed run mounts no persistent volume, because nobody has reviewed what it would do to the files kept there",
            Self::Shadow => "This run shadows its tree's old CI, and a shadow run mounts no persistent volume",
        }
    }
}

/// Whether `volume`, declared by an agent's definition, does not end with its
/// run: it is not ephemeral, or it is a host's path, outside storage or another
/// node's volume, whose files the platform does not remove, whatever storage
/// class it declares.
pub fn outlasts_its_run(volume: &VolumeSpec) -> bool {
    volume.storage_class != "ephemeral"
        || matches!(volume.volume_type.as_str(), "hostPath" | "opendal" | "seal")
}

impl HeldRun {
    /// Why such a run of `workflow` on `input` is not started, or `None` when
    /// it acts with no person's profile. One that a workload starts
    /// (`by_workload`) carries the profile of the workload's binding, which its
    /// session gives every run and nobody chose for this one.
    pub fn profile_refusal(
        self,
        workflow: &Workflow,
        input: &Value,
        by_workload: bool,
    ) -> Option<String> {
        let given = [PROFILE_INPUT_KEY, PROFILE_BOUNDS_INPUT_KEY]
            .into_iter()
            .any(|key| input.get(key).is_some_and(|value| !value.is_null()));
        let why = if workflow.spec.profile.is_some() {
            format!(
                "its workflow '{}' names one in its definition",
                workflow.metadata.name
            )
        } else if given && !by_workload {
            "it was given one".to_string()
        } else {
            return None;
        };
        Some(format!(
            "{}, and {} run acts with no person's profile: {why}, so it was not started.",
            self.what_it_is(),
            self.name()
        ))
    }
}

/// Mark `input`, a run's input, proposed.
pub fn mark_proposed(input: &mut Value) {
    if !input.is_object() {
        *input = Value::Object(serde_json::Map::new());
    }
    let Value::Object(map) = input else {
        return;
    };
    let pipeline = map
        .entry(CARBON_PIPELINE_INPUT_KEY)
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if !pipeline.is_object() {
        *pipeline = Value::Object(serde_json::Map::new());
    }
    if let Value::Object(pipeline) = pipeline {
        pipeline.insert(PROPOSED_INPUT_KEY.to_string(), Value::Bool(true));
    }
}

/// The reserved keys of a run's input that carry its person: the profile
/// and its bounds (AEGIS ADR-140 D6), the connections chosen (`contexts`,
/// Zaru ADR-0055 D14), the repositories reached through them (AEGIS
/// ADR-136 G3) and the conversation the run was started from (AEGIS
/// ADR-126). An agent of a proposed run carries none of them (Carbon Forge
/// ADR-0217 D2.4, Update of 2026-12-22).
pub const PERSON_INPUT_KEYS: &[&str] = &[
    PROFILE_INPUT_KEY,
    PROFILE_BOUNDS_INPUT_KEY,
    CONTEXTS_INPUT_KEY,
    REPOSITORIES_INPUT_KEY,
    CONVERSATION_INPUT_KEY,
];

/// `input`, a run's or an agent's input, without its person (the keys of
/// [`PERSON_INPUT_KEYS`]), for an agent of a proposed run to inherit from.
pub fn without_person(input: &Value) -> Value {
    let mut input = input.clone();
    if let Value::Object(map) = &mut input {
        for key in PERSON_INPUT_KEYS {
            map.remove(*key);
        }
    }
    input
}

/// Why a proposed run of `workflow` is not started, or `None` when its
/// workflow keeps to the restrictions. `tree_server` is the node's tree
/// server, as the run's declared reach reads it.
pub fn start_refusal(workflow: &Workflow, tree_server: Option<&str>) -> Option<String> {
    let name = &workflow.metadata.name;
    let writes: Vec<String> = declared_reach(workflow, tree_server)
        .into_iter()
        .filter(|tool| !PROPOSED_RUN_TOOLS.contains(&tool.as_str()))
        .collect();
    if !writes.is_empty() {
        return Some(format!(
            "This run is a proposed change, and a proposed run's token reads its lane and writes nothing: its workflow '{name}' calls {}, so it was not started.",
            writes.join(", ")
        ));
    }
    let mut in_environments: Vec<&str> = workflow
        .spec
        .states
        .iter()
        .filter(|(_, state)| state.environment.is_some())
        .map(|(state, _)| state.as_str())
        .collect();
    in_environments.sort_unstable();
    if !in_environments.is_empty() {
        return Some(format!(
            "This run is a proposed change, and a proposed run is given no environment: its workflow '{name}' names one in {}, so it was not started.",
            in_environments.join(", ")
        ));
    }
    if let Some(refusal) = HeldRun::Proposed.workflow_volume_refusal(workflow) {
        return Some(refusal);
    }
    let manifest = match serde_json::to_value(&workflow.spec) {
        Ok(manifest) => manifest,
        Err(e) => {
            return Some(format!(
                "This run is a proposed change, and its workflow '{name}' could not be read for a vault path ({e}), so it was not started."
            ));
        }
    };
    vault_path(&manifest, "spec").map(|at| {
        format!(
            "This run is a proposed change, and a proposed run reads no vault: its workflow '{name}' names a vault path at {at}, so it was not started."
        )
    })
}

/// Where `workflow` declares a persistent volume: its workspace and each
/// shared volume that is one.
fn persistent_volumes(workflow: &Workflow) -> Vec<String> {
    let storage = &workflow.spec.storage;
    let workspace = storage
        .workspace
        .iter()
        .filter(|workspace| workspace.storage_class == WorkflowStorageClass::Persistent)
        .map(|_| "its workspace".to_string());
    let shared = storage
        .shared_volumes
        .iter()
        .filter(|volume| volume.storage_class == WorkflowStorageClass::Persistent)
        .map(|volume| format!("the shared volume '{}'", volume.name));
    workspace.chain(shared).collect()
}

/// Where `value`, a manifest read as JSON at `at`, names a vault path: a
/// string holding a `((secret.…))`, or a `registry_credentials` that is
/// set. `None` when it names none.
fn vault_path(value: &Value, at: &str) -> Option<String> {
    match value {
        Value::String(text) if text.contains("((secret.") => Some(at.to_string()),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .find_map(|(i, item)| vault_path(item, &format!("{at}[{i}]"))),
        Value::Object(map) => map.iter().find_map(|(key, item)| {
            let here = format!("{at}.{key}");
            if key == "registry_credentials" && !item.is_null() {
                return Some(here);
            }
            vault_path(item, &here)
        }),
        _ => None,
    }
}

/// Whether a workflow run reads no vault, read from its record: a proposed
/// run (Carbon Forge ADR-0217 D2.4), a run that carries a lane's code (its
/// Update of 2026-12-23) and a shadow run (ADR-0229 D1.3).
#[async_trait::async_trait]
pub trait ProposedRuns: Send + Sync {
    /// Why the run `run` in `tenant` reads no vault, [`PROPOSED_RUN_READS_NO_VAULT`],
    /// [`LANE_RUN_READS_NO_VAULT`] or [`SHADOW_RUN_READS_NO_VAULT`], or
    /// `None` when it may read it. A run whose record cannot be read is an
    /// error, never a run that may.
    async fn vault_refusal(
        &self,
        tenant: &TenantId,
        run: uuid::Uuid,
    ) -> anyhow::Result<Option<&'static str>>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::workflow_parser::WorkflowParser;
    use serde_json::json;

    fn workflow(yaml: &str) -> Workflow {
        WorkflowParser::parse_yaml(yaml).unwrap()
    }

    const READS_ITS_LANE: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: lane-ci
  version: "1.0.0"
spec:
  initial_state: TEST
  states:
    TEST:
      kind: ContainerRun
      name: test
      image: "alpine:3.20"
      command: ["true"]
      env:
        CI: "true"
      transitions: []
"#;

    /// Only `carbon_pipeline.proposed: true` marks a run proposed.
    #[test]
    fn a_run_is_proposed_only_when_its_carbon_pipeline_says_so() {
        assert!(is_proposed(
            &json!({ "carbon_pipeline": { "proposed": true } })
        ));
        for input in [
            json!({ "carbon_pipeline": { "proposed": false } }),
            json!({ "carbon_pipeline": { "proposed": "true" } }),
            json!({ "carbon_pipeline": { "run_id": "r-1" } }),
            json!({ "proposed": true }),
            json!({}),
            json!(null),
        ] {
            assert!(!is_proposed(&input), "{input} was read as proposed");
        }
    }

    /// A run a person started carries lane code only when its input names
    /// a lane, and naming one does not mark it proposed.
    #[test]
    fn a_run_whose_input_names_a_lane_carries_its_code_and_is_not_proposed() {
        let on_a_lane = json!({ "carbon_pipeline": { "run_id": "r-1", "lane": "feat/x" } });
        assert!(carries_lane_code(&on_a_lane, None));
        assert!(!is_proposed(&on_a_lane));
        for input in [
            json!({ "carbon_pipeline": { "run_id": "r-1", "lane": null } }),
            json!({ "carbon_pipeline": { "run_id": "r-1", "lane": "" } }),
            json!({ "topic": "units" }),
        ] {
            assert!(!carries_lane_code(&input, None), "{input}");
        }
    }

    /// A run whose `trees` names a lane carries its code; one entry is enough,
    /// and one that cannot be read counts.
    #[test]
    fn a_run_on_the_files_of_a_lane_carries_its_code() {
        let landed = json!({ "workspace": "w", "path": "app", "revision": 7 });
        let lane = json!({ "workspace": "w", "path": "app", "lane": "feat/x" });
        for trees in [
            json!([lane]),
            json!([landed, lane]),
            json!([["w", "app", null, "feat/x"]]),
            json!(["app"]),
            json!("app"),
        ] {
            assert!(
                carries_lane_code(&json!({ "trees": trees }), None),
                "{trees}"
            );
        }
        let stored = json!({ "workspace": "w", "path": "app", "revision": 7, "lane": null });
        for trees in [json!([]), json!([landed]), json!([stored]), json!(null)] {
            assert!(
                !carries_lane_code(&json!({ "trees": trees }), None),
                "{trees}"
            );
        }
    }

    /// What a run of files that have not landed started carries a lane's code,
    /// whatever its mark says, and is held as a proposed run where that run was
    /// proposed or a shadow. So a workflow that names a vault path is not
    /// started from one.
    #[test]
    fn what_a_run_of_unlanded_files_started_is_held_as_that_run_is() {
        let key = crate::domain::execution::STARTED_FROM_INPUT_KEY;
        for (mark, proposed) in [
            (json!({ "as": "proposed" }), true),
            (json!({ "as": "shadow" }), true),
            (json!({ "as": "lane", "lane": "feat/x" }), false),
            (json!({ "as": "other" }), false),
            (json!(true), false),
        ] {
            let input = json!({ "topic": "units", key: mark });
            assert!(carries_lane_code(&input, None), "{input}");
            assert_eq!(is_proposed(&input), proposed, "{input}");
        }
        let unmarked = json!({ "topic": "units" });
        assert!(!carries_lane_code(&unmarked, None));
        assert!(!is_proposed(&unmarked));
    }

    /// Marking keeps what `carbon_pipeline` holds and adds the flag.
    #[test]
    fn marking_a_run_proposed_keeps_its_input() {
        let mut input = json!({ "event": { "kind": "lane.updated" }, "trees": {} });
        mark_proposed(&mut input);
        assert!(is_proposed(&input));
        assert_eq!(input["event"], json!({ "kind": "lane.updated" }));

        let mut input = json!({ "carbon_pipeline": { "run_id": "r-1" } });
        mark_proposed(&mut input);
        assert_eq!(
            input,
            json!({ "carbon_pipeline": { "run_id": "r-1", "proposed": true } })
        );
    }

    /// A workflow that reads its lane and names no vault path keeps to the
    /// restrictions.
    #[test]
    fn a_workflow_that_reads_its_lane_is_started() {
        assert_eq!(
            start_refusal(&workflow(READS_ITS_LANE), Some("carbon-forge")),
            None
        );
    }

    /// The read-only token: a workflow whose reach writes, or approves, is
    /// refused, naming the tools.
    #[test]
    fn a_workflow_that_writes_or_approves_is_refused() {
        let check = workflow(include_str!(
            "../../../../cli/templates/workflows/carbon-tree-check.yaml"
        ));
        let refusal = start_refusal(&check, Some("carbon-forge"))
            .expect("a proposed run of carbon-tree-check was started");
        assert!(refusal.contains("lanes.approve"), "{refusal}");
        assert!(refusal.contains("writes nothing"), "{refusal}");

        let forge = workflow(include_str!(
            "../../../../cli/templates/workflows/carbon-forge.yaml"
        ));
        let refusal = start_refusal(&forge, Some("carbon-forge"))
            .expect("a proposed run of carbon-forge was started");
        for tool in ["lanes.create", "lanes.land", "trees.put"] {
            assert!(refusal.contains(tool), "{tool} not named: {refusal}");
        }
    }

    /// No vault: a `((secret.…))` anywhere in the manifest, or registry
    /// credentials, refuses the run, naming where.
    #[test]
    fn a_workflow_naming_a_vault_path_is_refused() {
        let secret = READS_ITS_LANE.replace(
            r#"CI: "true""#,
            r#"TOKEN: "((secret.cloudflare/zaru#api_token))""#,
        );
        let refusal = start_refusal(&workflow(&secret), Some("carbon-forge"))
            .expect("a proposed run naming a secret was started");
        assert!(refusal.contains("reads no vault"), "{refusal}");
        assert!(refusal.contains("TOKEN"), "{refusal}");

        let registry = READS_ITS_LANE.replace(
            "      env:\n",
            "      registry_credentials: \"secret:cicd/docker-registry\"\n      env:\n",
        );
        let refusal = start_refusal(&workflow(&registry), Some("carbon-forge"))
            .expect("a proposed run with registry credentials was started");
        assert!(refusal.contains("registry_credentials"), "{refusal}");
    }

    /// No environment (Carbon Forge ADR-0217 D3.9): a workflow with a state
    /// that names one is refused, naming the state.
    #[test]
    fn a_workflow_naming_an_environment_is_refused() {
        let deploy = READS_ITS_LANE
            .replace(
                "      env:\n",
                "      environment: production\n      env:\n",
            )
            .replace("spec:\n", "spec:\n  timeout: 80h\n");
        let refusal = start_refusal(&workflow(&deploy), Some("carbon-forge"))
            .expect("a proposed run naming an environment was started");
        assert!(refusal.contains("no environment"), "{refusal}");
        assert!(refusal.contains("TEST"), "{refusal}");
    }

    /// Update of 2026-12-30: a workflow that declares a persistent workspace
    /// or shared volume is refused, naming which; ephemeral ones, the run's
    /// own, are not.
    #[test]
    fn a_workflow_naming_a_persistent_volume_is_refused() {
        let with_storage = |storage: &str| {
            READS_ITS_LANE.replace(
                "  initial_state: TEST\n",
                &format!("  initial_state: TEST\n  storage:\n{storage}"),
            )
        };
        for (storage, named) in [
            (
                "    workspace:\n      storage_class: persistent\n      volume_id: 6c1f0b52-8a3e-4d7b-9f21-0e5d4c3b2a19\n",
                "its workspace",
            ),
            (
                "    shared_volumes:\n      - name: deps\n        storage_class: persistent\n",
                "the shared volume 'deps'",
            ),
        ] {
            let refusal =
                start_refusal(&workflow(&with_storage(storage)), Some("carbon-forge"))
                    .unwrap_or_else(|| panic!("a proposed run was started on {named}"));
            assert!(refusal.contains("no persistent volume"), "{refusal}");
            assert!(refusal.contains(named), "{refusal}");
        }

        let ephemeral = with_storage(
            "    workspace:\n      storage_class: ephemeral\n    shared_volumes:\n      - name: deps\n",
        );
        assert_eq!(
            start_refusal(&workflow(&ephemeral), Some("carbon-forge")),
            None
        );
    }

    /// Update of 2026-12-30: a run is held by its input's marks or by its
    /// workload's token alone; a run of the trunk's file is not, on the trunk
    /// or on a lane.
    #[test]
    fn a_run_is_held_by_its_input_or_by_its_token() {
        let workload = |src: Value| WorkloadInitiator {
            binding: crate::domain::workload_identity_exchange::MachineTokenBinding {
                id: uuid::Uuid::new_v4(),
                revision: 1,
            },
            issuer: uuid::Uuid::new_v4(),
            src,
        };
        let of_carbon = |run_on: &str, pipeline_from: &str| {
            json!({
                "iss": crate::domain::workload_identity::CARBON_FORGE_ISSUER,
                "sub": "carbon-forge:instance:i:workspace:w:tree:t:pipeline:ci",
                "run_on": run_on,
                "pipeline_from": pipeline_from,
            })
        };
        let started_as = |held: &str| json!({ STARTED_FROM_INPUT_KEY: { "as": held } });
        for (input, held) in [
            (
                json!({ "carbon_pipeline": { "proposed": true } }),
                Some(HeldRun::Proposed),
            ),
            (started_as("proposed"), Some(HeldRun::Proposed)),
            (started_as("shadow"), Some(HeldRun::Shadow)),
            (started_as("lane"), None),
            (json!({}), None),
        ] {
            assert_eq!(HeldRun::of(&input, None), held, "{input}");
        }
        for (src, held) in [
            (of_carbon("lane", "lane"), Some(HeldRun::Proposed)),
            (
                json!({ "deploy_environment": false }),
                Some(HeldRun::Shadow),
            ),
            (of_carbon("lane", "trunk"), None),
            (of_carbon("trunk", "trunk"), None),
        ] {
            assert_eq!(
                HeldRun::of(&json!({}), Some(&workload(src.clone()))),
                held,
                "{src}"
            );
        }
    }

    /// Update of 2026-12-30: an agent whose definition declares only
    /// ephemeral volumes, or none, is not refused for them.
    #[test]
    fn an_agent_is_refused_only_for_a_persistent_volume() {
        let volume = |name: &str, storage_class: &str| VolumeSpec {
            name: name.to_string(),
            storage_class: storage_class.to_string(),
            volume_type: "seaweedfs".to_string(),
            provider: None,
            config: None,
            mount_path: format!("/{name}"),
            access_mode: "read-write".to_string(),
            size_limit: "1Gi".to_string(),
            ttl_hours: None,
        };
        let scratch = volume("scratch", "ephemeral");
        let kept = volume("kept", "persistent");
        for held in [HeldRun::Proposed, HeldRun::Shadow] {
            assert_eq!(held.agent_volume_refusal("reader", &[]), None);
            assert_eq!(
                held.agent_volume_refusal("reader", std::slice::from_ref(&scratch)),
                None
            );
            let refusal = held
                .agent_volume_refusal("reader", &[scratch.clone(), kept.clone()])
                .expect("an agent declaring a persistent volume was started");
            assert!(refusal.contains("'kept'"), "{refusal}");
            assert!(!refusal.contains("scratch"), "{refusal}");
        }
    }

    /// Update of 2026-12-30: a volume that is a host's path, outside storage or
    /// another node's does not end with the run, whatever storage class it
    /// declares; one the platform stores does.
    #[test]
    fn an_agent_is_refused_for_a_volume_that_does_not_end_with_the_run() {
        let ephemeral = |volume_type: &str| VolumeSpec {
            name: "files".to_string(),
            storage_class: "ephemeral".to_string(),
            volume_type: volume_type.to_string(),
            provider: None,
            config: None,
            mount_path: "/workspace/files".to_string(),
            access_mode: "read-write".to_string(),
            size_limit: "1Gi".to_string(),
            ttl_hours: None,
        };
        for held in [HeldRun::Proposed, HeldRun::Shadow] {
            for volume_type in ["hostPath", "opendal", "seal"] {
                let refusal = held
                    .agent_volume_refusal("reader", &[ephemeral(volume_type)])
                    .unwrap_or_else(|| panic!("a {volume_type} volume was allowed"));
                assert!(refusal.contains("'files'"), "{volume_type}: {refusal}");
            }
            assert_eq!(
                held.agent_volume_refusal("reader", &[ephemeral("seaweedfs")]),
                None
            );
        }
    }

    /// Update of 2026-12-22: an agent of a proposed run starts only when it
    /// names no person's profile and no connections, and its definition
    /// names no profile.
    #[test]
    fn an_agent_naming_a_profile_or_a_connection_is_refused() {
        for (held, named) in [
            (HeldRun::Proposed, "a proposed run's agent"),
            (HeldRun::Shadow, "a shadow run's agent"),
        ] {
            assert_eq!(
                held.agent_person_refusal("reader", None, &json!({ "task": "read" }), &[]),
                None
            );
            let refusal = held
                .agent_person_refusal("reader", Some(uuid::Uuid::new_v4()), &json!({}), &[])
                .expect("an agent whose definition names a profile was started");
            assert!(refusal.contains(named), "{refusal}");
            assert!(refusal.contains("profile"), "{refusal}");
            assert!(refusal.contains("reader"), "{refusal}");
            for key in [
                "profile",
                "profile_bounds",
                "contexts",
                "repositories",
                "conversation_id",
            ] {
                let mut input = serde_json::Map::new();
                input.insert(key.to_string(), json!("x"));
                let refusal = held
                    .agent_person_refusal("reader", None, &Value::Object(input), &[])
                    .unwrap_or_else(|| panic!("an agent given {key} was started"));
                assert!(refusal.contains(named), "{refusal}");
                assert!(refusal.contains(key), "{key} not named: {refusal}");
            }
        }
    }

    /// A run whose input lists no repository and no attachment, or empty
    /// lists, is not refused for them.
    #[test]
    fn a_run_is_refused_only_for_files_it_was_given() {
        for held in [HeldRun::Proposed, HeldRun::Shadow] {
            for input in [
                json!({}),
                json!(null),
                json!({ "repositories": [], "attachments": [] }),
                json!({ "repositories": null, "attachments": null }),
            ] {
                assert_eq!(held.starter_files_refusal(&input), None, "{input}");
            }
            let refusal = held
                .starter_files_refusal(&json!({ "repositories": [{}], "attachments": [{}] }))
                .expect("a run given a repository and an attachment was started");
            assert!(
                refusal.contains("was given repositories and attachments"),
                "{refusal}"
            );
        }
    }

    /// Update of 2026-12-22: what an agent of a proposed run inherits keeps
    /// everything but its person.
    #[test]
    fn a_proposed_runs_input_is_handed_on_without_its_person() {
        let input = json!({
            "topic": "units",
            "carbon_pipeline": { "proposed": true },
            "profile": "6c1f0b52-8a3e-4d7b-9f21-0e5d4c3b2a19",
            "profile_bounds": ["6c1f0b52-8a3e-4d7b-9f21-0e5d4c3b2a19"],
            "contexts": { "github": "4f6b1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e" },
            "repositories": [],
            "conversation_id": "6c1f0b52-8a3e-4d7b-9f21-0e5d4c3b2a19"
        });
        assert_eq!(
            without_person(&input),
            json!({ "topic": "units", "carbon_pipeline": { "proposed": true } })
        );
    }
}

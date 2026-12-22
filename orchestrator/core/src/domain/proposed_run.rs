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
//! - **No environment.** AEGIS has no deployment environment a run can
//!   name (ADR-0217 D3.9 is not built), so none is ever given to one.
//! - **A read-only token.** Its execution token's reach is read tools only
//!   ([`PROPOSED_RUN_TOOLS`]). A workflow whose declared reach holds any
//!   other Carbon Forge tool is refused at its start, so the token reads
//!   the lane and writes nothing, and never holds `lanes.approve`.
//!
//! A run is proposed when its input says so in `carbon_pipeline.proposed`:
//! Carbon Forge sets it when it dispatches a lane's proposed pipeline, and
//! the stimulus router sets it for `content.proposed`. The flag only ever
//! narrows a run: a caller who sets it restricts its own run.

use serde_json::Value;

use crate::domain::execution_token::{declared_reach, CARBON_PIPELINE_INPUT_KEY};
use crate::domain::tenant::TenantId;
use crate::domain::workflow::Workflow;

/// The key under `carbon_pipeline` that marks a run proposed.
pub const PROPOSED_INPUT_KEY: &str = "proposed";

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

/// Whether `input`, a run's input, marks the run proposed.
pub fn is_proposed(input: &Value) -> bool {
    input
        .get(CARBON_PIPELINE_INPUT_KEY)
        .and_then(|pipeline| pipeline.get(PROPOSED_INPUT_KEY))
        .and_then(Value::as_bool)
        == Some(true)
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

/// Whether a workflow run is proposed, read from its record.
#[async_trait::async_trait]
pub trait ProposedRuns: Send + Sync {
    /// Whether the run `run` in `tenant` is proposed. A run whose record
    /// cannot be read is an error, never a run that is not proposed.
    async fn is_proposed(&self, tenant: &TenantId, run: uuid::Uuid) -> anyhow::Result<bool>;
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
        assert!(is_proposed(&json!({ "carbon_pipeline": { "proposed": true } })));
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
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A run's execution token (AEGIS ADR-147 Update `execution-token-2026-10-17`)
//!
//! A run that names a tree reaches Carbon Forge only through a token of its
//! own: a child of its person's binding, minted at the run's start with
//! `tokens.mint_execution` (X2), narrowed to the run's instance, workspace,
//! tree path and lane, to the tools its workflow declares (X1) and to a day
//! (NN ADR-0197 E6). Its secret lives in the secret store keyed by the
//! execution id and nowhere else (X3); every Carbon Forge call of the run
//! carries it, and a run with none is refused. The run's terminal event
//! revokes it with `tokens.revoke_execution` and deletes its secret (X4).
//! The binding is used for the mint and the revoke only.

use std::collections::BTreeSet;

use async_trait::async_trait;

use crate::domain::execution::ExecutionContexts;
use crate::domain::run_tree::{
    RunTree, RunTreeError, CARBON_FORGE_ACTION_TOOLS, CARBON_FORGE_GROUND_TOOL,
    CARBON_FORGE_MATERIALIZE_TOOLS,
};
use crate::domain::secrets::SensitiveString;
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{ActionName, ActionNeed, StateKind, Workflow};

/// The Carbon Forge tool that mints a run's execution token (X2).
pub const MINT_EXECUTION_TOOL: &str = "tokens.mint_execution";

/// The input Carbon Forge dispatches a pipeline's run with: the pipeline,
/// its event and, for a cut run, the cut and its snapshot (Carbon Forge
/// ADR-0217 D2.5).
pub const CARBON_PIPELINE_INPUT_KEY: &str = "carbon_pipeline";

/// The pipeline event whose run checks a prepared cut candidate (Carbon
/// Forge ADR-0216 D2).
pub const CUT_PREPARED_EVENT: &str = "cut.prepared";

/// The Carbon Forge tool that reads the revision a candidate holds of a
/// tree (`snapshot_id`), before a candidate's mint.
pub const CANDIDATE_REVISION_TOOL: &str = "trees.get";

/// ADR-167 D12, Update of 2026-12-21: the candidate a run checks, which its
/// token is minted for and its mint attestation names. That is
/// `carbon_pipeline.snapshot_id` of a run whose `carbon_pipeline.event` is
/// `cut.prepared`, and nothing for any other run. A `cut.prepared` run that
/// names no candidate by a UUID is refused with the sentence returned.
pub fn checked_candidate(input: &serde_json::Value) -> Result<Option<String>, String> {
    let Some(pipeline) = input.get(CARBON_PIPELINE_INPUT_KEY) else {
        return Ok(None);
    };
    if pipeline.get("event").and_then(serde_json::Value::as_str) != Some(CUT_PREPARED_EVENT) {
        return Ok(None);
    }
    pipeline
        .get("snapshot_id")
        .and_then(serde_json::Value::as_str)
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        .map(|id| Some(id.to_string()))
        .ok_or_else(|| {
            "A cut.prepared run checks a candidate, and its carbon_pipeline names none: its snapshot_id is not a UUID.".to_string()
        })
}

/// The Carbon Forge tool that revokes it (X4).
pub const REVOKE_EXECUTION_TOOL: &str = "tokens.revoke_execution";

/// The life of a run's execution token: NN ADR-0197 E6's ceiling.
pub const EXECUTION_TOKEN_LIFETIME_SECONDS: u64 = 86_400;

/// The refusal of a Carbon Forge call of a run that holds no execution
/// token (X3): the binding is never its fallback.
pub const RUN_HOLDS_NO_EXECUTION_TOKEN: &str = "This run holds no execution token for Carbon Forge, so it makes no Carbon Forge call: its reach is the token minted at its start, and it holds none.";

/// A run's execution token as the secret store keeps it: its id in Carbon
/// Forge, its secret, and the Carbon Forge user it acts as (its person,
/// the owner of the run's lane, NN ADR-0193 L7). `Debug` shows its user
/// only, never its id or its secret (X7).
#[derive(Clone)]
pub struct ExecutionToken {
    pub token_id: String,
    pub secret: SensitiveString,
    pub user_id: String,
}

impl std::fmt::Debug for ExecutionToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionToken")
            .field("user_id", &self.user_id)
            .finish_non_exhaustive()
    }
}

/// The Carbon Forge tools `action` calls: its row of
/// [`CARBON_FORGE_ACTION_TOOLS`], none for an action with no row.
pub fn action_tools(action: ActionName) -> &'static [&'static str] {
    CARBON_FORGE_ACTION_TOOLS
        .iter()
        .find(|(name, _)| *name == action)
        .map(|(_, tools)| *tools)
        .unwrap_or(&[])
}

/// Whether a run of `workflow` materializes its tree at its start: some
/// state is not an Action, or is an Action needing the tree's files (the
/// predicate of `prepare_trees`, AEGIS ADR-149 C2).
pub fn materializes(workflow: &Workflow) -> bool {
    workflow
        .spec
        .states
        .values()
        .any(|state| match &state.kind {
            StateKind::Action { action, .. } => action.needs() == ActionNeed::RunTree,
            _ => true,
        })
}

/// The run's declared Carbon Forge reach (X1): the union, over the Action
/// states `workflow` names, of the tools each calls, the materializing
/// tools when it materializes, and `cortex.ground`. A `tool_call` state
/// (AEGIS ADR-157 D11) calls one tool: when its `tool` names the run's tree
/// server `tree_server` as `<server>.<tool>`, that `<tool>` is in the reach
/// (ADR-167 D12: carbon-tree-check's verdict is a `tool_call` on
/// `carbon-forge.lanes.approve`). Read from the manifest as written, never
/// from a rendered value: a `tool` that is a template reaches nothing.
/// Empty when the workflow calls no Carbon Forge tool.
pub fn declared_reach(workflow: &Workflow, tree_server: Option<&str>) -> BTreeSet<String> {
    let mut reach: BTreeSet<String> = workflow
        .spec
        .states
        .values()
        .filter_map(|state| match &state.kind {
            StateKind::Action { action, .. } => Some(action_tools(*action)),
            _ => None,
        })
        .flatten()
        .map(|tool| tool.to_string())
        .collect();
    reach.extend(tool_call_tools(workflow, tree_server));
    if materializes(workflow) {
        reach.extend(
            CARBON_FORGE_MATERIALIZE_TOOLS
                .iter()
                .map(|tool| tool.to_string()),
        );
    }
    if !reach.is_empty() {
        reach.insert(CARBON_FORGE_GROUND_TOOL.to_string());
    }
    reach
}

/// The tools of the tree server `tree_server` the `tool_call` states of
/// `workflow` name (ADR-157 D11, ADR-167 D12): each state's static `tool`
/// argument `<tree_server>.<tool>`, as `tool_call` routes it to the run's
/// execution token. None when the node has no tree server.
pub fn tool_call_tools(workflow: &Workflow, tree_server: Option<&str>) -> BTreeSet<String> {
    let Some(tree_server) = tree_server.filter(|server| !server.is_empty()) else {
        return BTreeSet::new();
    };
    workflow
        .spec
        .states
        .values()
        .filter_map(|state| match &state.kind {
            StateKind::Action {
                action: ActionName::ToolCall,
                args,
                ..
            } => args.get("tool"),
            _ => None,
        })
        .map(|tool| tool.trim())
        .filter(|tool| !tool.contains("{{"))
        .filter_map(|tool| tool.split_once('.'))
        .filter(|(server, name)| *server == tree_server && !name.is_empty())
        .map(|(_, name)| name.to_string())
        .collect()
}

/// The workflow a run runs, by identity, as the run's mint attestation
/// names it in `workflow_id` and `workflow_version` (Carbon Forge ADR-0222
/// D3, D5; ADR-167 D12.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunWorkflow {
    pub id: String,
    pub version: Option<String>,
}

impl RunWorkflow {
    /// The identity of `workflow` in a run started with `input`.
    ///
    /// A run Carbon Forge dispatched as a pipeline, whose input carries
    /// `carbon_pipeline`, is named as Carbon Forge dispatched it and records
    /// it on the run: the workflow's name and version, for an inline spec
    /// `<tree path>/<pipeline>` at the file's blob sha256 (ADR-173 U1). A
    /// gate names that workflow so (Carbon SCM R12.5a), and Carbon Forge
    /// refuses a mint for its run that names another. Any other run is named
    /// by its workflow's id, which is minted per version (ADR-167, Update of
    /// 2026-12-21 on a Carbon pipeline run's workflow).
    pub fn of(workflow: &Workflow, input: &serde_json::Value) -> Self {
        let dispatched_as_pipeline = input
            .get(CARBON_PIPELINE_INPUT_KEY)
            .is_some_and(serde_json::Value::is_object);
        Self {
            id: if dispatched_as_pipeline {
                workflow.metadata.name.clone()
            } else {
                workflow.id.to_string()
            },
            version: workflow.metadata.version.clone(),
        }
    }
}

/// Where a run's execution token is minted and released: the interpreter's
/// tool invocation service, which reaches Carbon Forge through the SEAL
/// gateway with the binding the run's `contexts` chose, and keeps the
/// child's secret in the secret store.
#[async_trait]
pub trait ExecutionTokens: Send + Sync {
    /// The remote server a run's tree lives on, by the name a workflow's
    /// `tool_call` names it (`spec.trees.server`); `None` when the node has
    /// none. A `tool_call` on it is reached with the run's execution token,
    /// so its tools are in the token's reach ([`declared_reach`]).
    fn tree_server(&self) -> Option<String> {
        None
    }

    /// Mint the execution token of the workflow execution `run` of
    /// `workflow` from its person's binding, for `tree` and `tools`, and
    /// keep its secret keyed by `run` (X2, X3). A refusal is Carbon Forge's
    /// own sentence. The mint names no workflow: `tokens.mint_execution`
    /// declares no `workflow` argument. A run pinned to a lane's composition
    /// carries `workflow` only in the SEAL mint attestation this deployment
    /// signs for the mint (Carbon Forge ADR-0222 D3, D5), as
    /// [`RunWorkflow::of`] names it.
    ///
    /// With `candidate` ([`checked_candidate`]), the run checks that
    /// prepared candidate: its tree must be the revision the candidate
    /// holds, the token is minted for the candidate in place of a tree path
    /// and lane, and its attestation names the candidate (ADR-167 D12,
    /// Update of 2026-12-21).
    #[allow(clippy::too_many_arguments)]
    async fn mint_for_run(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        run: uuid::Uuid,
        workflow: &RunWorkflow,
        contexts: &ExecutionContexts,
        tree: &RunTree,
        candidate: Option<&str>,
        tools: &[&str],
    ) -> Result<(), RunTreeError>;

    /// Revoke the execution token of `run`, if it holds one, and delete its
    /// secret (X4). Never fails the caller: its expiry bounds a revoke that
    /// does not arrive.
    async fn release_for_run(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        run: uuid::Uuid,
        contexts: &ExecutionContexts,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// ADR-167 D12, Update of 2026-12-21: only a cut.prepared run checks a
    /// candidate, the one its `carbon_pipeline` names by UUID.
    #[test]
    fn only_a_cut_prepared_run_checks_the_candidate_its_pipeline_names() {
        let id = "6c1d2e3f-0000-4000-8000-0000000000c1";
        let run = |event: &str| json!({ "carbon_pipeline": { "event": event, "snapshot_id": id } });
        assert_eq!(
            checked_candidate(&run("cut.prepared")),
            Ok(Some(id.to_string()))
        );
        for event in ["cut.taken", "lane.updated", "lane.landed", "manual"] {
            assert_eq!(checked_candidate(&run(event)), Ok(None), "{event}");
        }
        assert_eq!(checked_candidate(&json!({ "task": "x" })), Ok(None));
    }

    /// A cut.prepared run naming no candidate by a UUID is refused, not run
    /// unattested.
    #[test]
    fn a_cut_prepared_run_naming_no_candidate_is_refused() {
        for pipeline in [
            json!({ "event": "cut.prepared" }),
            json!({ "event": "cut.prepared", "snapshot_id": "v1.4.0" }),
            json!({ "event": "cut.prepared", "snapshot_id": 7 }),
        ] {
            let refusal = checked_candidate(&json!({ "carbon_pipeline": pipeline }))
                .expect_err("a cut.prepared run with no candidate was accepted");
            assert!(refusal.contains("names none"), "{refusal}");
        }
    }
}

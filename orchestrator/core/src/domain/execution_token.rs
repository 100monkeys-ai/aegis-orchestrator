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
    LaneMark, RecordedLane, RunTree, RunTreeError, CARBON_FORGE_ACTION_TOOLS,
    CARBON_FORGE_GROUND_TOOL, CARBON_FORGE_MATERIALIZE_TOOLS, NAMES_A_WORKSPACE,
    NO_WORKSPACE_SERVICE, RUN_TREE_VOLUME, TREES_SHAPE,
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

/// Where under the tree server's origin a run a workload started is
/// granted its token (AEGIS ADR-147 Update `issuer-mint-2026-12-22`;
/// Carbon Forge ADR-0222 Update of the same name): Carbon Forge's OAuth
/// token endpoint.
pub const ISSUER_GRANT_PATH: &str = "/api/oauth/token";

/// The grant that token is asked for: RFC 7523's JWT bearer, whose
/// assertion is the run's SEAL mint attestation and its only credential.
pub const JWT_BEARER_GRANT: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";

/// The tools Carbon Forge grants the issuer's own token, and no other: it
/// grounds, reads, materializes, reports drift and revokes itself, and it
/// never writes or approves.
pub const ISSUER_GRANTABLE_TOOLS: [&str; 8] = [
    "cortex.ground",
    "trees.materialize",
    "blobs.get",
    "symbols.drift",
    "lanes.get",
    "lanes.export",
    "trees.get",
    "tokens.revoke_execution",
];

/// The refusal of a workload-started run on a node that cannot ask Carbon
/// Forge for its token.
pub const NO_ISSUER_GRANT: &str = "This node cannot ask Carbon Forge for the token of a run a workload started, so the run cannot reach its tree.";

/// The refusal of a workload-started run whose input names no pipeline
/// run Carbon Forge dispatched.
pub const NO_DISPATCHED_PIPELINE_RUN: &str = "A run a workload starts reaches Carbon Forge only as the Carbon pipeline run Carbon Forge dispatched, and this run's input names none: it has no carbon_pipeline.run_id.";

/// The tools a workload-started run's grant asks for: the run's declared
/// reach `tools`, the lane's re-read with the granted token for a run on a
/// lane (`lanes.get`), the candidate's revision for a run checking one
/// (`trees.get`), and the token's own revoke at the run's end.
/// A reach naming a tool Carbon Forge never grants the issuer is refused
/// with the sentence returned, before anything is asked for.
pub fn issuer_grant_scope(
    tools: &[&str],
    lane: bool,
    candidate: bool,
) -> Result<Vec<String>, String> {
    if let Some(tool) = tools
        .iter()
        .find(|tool| !ISSUER_GRANTABLE_TOOLS.contains(*tool))
    {
        return Err(format!(
            "A run a workload starts reaches Carbon Forge only with the tools Carbon Forge grants its issuer, which never write or approve, and this workflow calls {tool}."
        ));
    }
    let mut scope: BTreeSet<String> = tools.iter().map(|tool| tool.to_string()).collect();
    if lane {
        scope.insert("lanes.get".to_string());
    }
    if candidate {
        scope.insert(CANDIDATE_REVISION_TOOL.to_string());
    }
    scope.insert(REVOKE_EXECUTION_TOOL.to_string());
    Ok(scope.into_iter().collect())
}

/// The Carbon pipeline run a run a workload started was dispatched as, read
/// from its input's `carbon_pipeline` (Carbon Forge ADR-0217 D2.5): Carbon
/// Forge's run id, the lane and composition it dispatched the run on, and
/// what it recorded of that lane (Carbon SCM ADR-0044 D2), or the release it
/// dispatched the run on and the manifest that was sealed with (R12.11a).
/// The run's grant names the run id, and Carbon Forge checks every other
/// claim against its own record of that run (AEGIS ADR-147 Update
/// `issuer-mint-2026-12-22`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineDispatch {
    pub run_id: String,
    pub lane: Option<String>,
    pub composition_hash: Option<String>,
    pub recorded: Option<RecordedLane>,
    pub release: Option<i64>,
    pub manifest_sha256: Option<String>,
}

/// What `pipeline` names of its run's lane as recorded: nothing when it
/// names no `lane_mark`. A mark that does not read, or one naming no
/// `trunk_revision_id`, is refused: the run would otherwise read its lane
/// over another trunk than it was recorded with.
fn recorded_lane(pipeline: &serde_json::Value) -> Result<Option<RecordedLane>, String> {
    let Some(mark) = pipeline.get("lane_mark").filter(|mark| !mark.is_null()) else {
        return Ok(None);
    };
    let lane_mark = serde_json::from_value::<LaneMark>(mark.clone()).ok();
    let trunk_revision_id = pipeline
        .get("trunk_revision_id")
        .and_then(|revision| serde_json::from_value::<Option<i64>>(revision.clone()).ok());
    match (trunk_revision_id, lane_mark) {
        (Some(trunk_revision_id), Some(lane_mark)) => Ok(Some(RecordedLane {
            trunk_revision_id,
            lane_mark,
        })),
        _ => Err("Carbon Forge dispatched this run with a carbon_pipeline.lane_mark that does not read: it takes rows, live and sequence, beside a trunk_revision_id that is a revision or null.".to_string()),
    }
}

impl PipelineDispatch {
    /// The dispatch `input` names, or the refusal of a run that names no
    /// pipeline run.
    pub fn of_input(input: &serde_json::Value) -> Result<Self, String> {
        let pipeline = input.get(CARBON_PIPELINE_INPUT_KEY);
        let text = |key: &str| {
            pipeline
                .and_then(|pipeline| pipeline.get(key))
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let run_id = text("run_id").ok_or_else(|| NO_DISPATCHED_PIPELINE_RUN.to_string())?;
        Ok(Self {
            run_id,
            lane: text("lane"),
            composition_hash: text("composition_hash"),
            recorded: pipeline.map(recorded_lane).transpose()?.flatten(),
            release: pipeline
                .and_then(|pipeline| pipeline.get("release"))
                .and_then(serde_json::Value::as_i64),
            manifest_sha256: text("manifest_sha256"),
        })
    }

    /// `tree` as its start pins it: on a lane, at the composition Carbon
    /// Forge dispatched the run at and with what it recorded of the lane,
    /// since no binding reads the lane before the run's token exists. The granted token reads it again before the
    /// tree (ADR-149 C2). A tree at a release is held to the manifest the
    /// release was sealed with. A tree on a lane or at a release Carbon Forge
    /// did not dispatch the run on is refused with the sentence returned.
    pub fn pin(&self, tree: RunTree) -> Result<RunTree, String> {
        if let Some(release) = tree.release {
            if self.release != Some(release) {
                return Err(format!(
                    "This run's tree is release {release} of {}, and Carbon Forge did not dispatch the run on it.",
                    tree.path
                ));
            }
            let Some(manifest_sha256) = self.manifest_sha256.clone() else {
                return Err(format!(
                    "Carbon Forge dispatched this run on release {release} of {} at no manifest_sha256, so the run could not tell whether it reads what was released.",
                    tree.path
                ));
            };
            return Ok(RunTree {
                manifest_sha256: Some(manifest_sha256),
                composition_hash: self.composition_hash.clone(),
                ..tree
            });
        }
        let Some(lane) = &tree.lane else {
            return Ok(tree);
        };
        if self.lane.as_deref() != Some(lane.as_str()) {
            return Err(format!(
                "This run's tree is on the lane '{lane}', and Carbon Forge did not dispatch the run on it."
            ));
        }
        let Some(composition_hash) = self.composition_hash.clone() else {
            return Err(format!(
                "Carbon Forge dispatched this run on the lane '{lane}' at no composition_hash, so the run has no composition to be granted for."
            ));
        };
        Ok(RunTree {
            composition_hash: Some(composition_hash),
            recorded: self.recorded,
            ..tree
        })
    }
}

/// The life of a run's execution token: NN ADR-0197 E6's ceiling.
pub const EXECUTION_TOKEN_LIFETIME_SECONDS: u64 = 86_400;

/// The refusal of a Carbon Forge call of a run that holds no execution
/// token (X3): the binding is never its fallback. It says what gives a run
/// one: a code tree, or the workspace of a run that works on none (Update
/// `run-without-a-tree-2026-12-31`, W8).
pub const RUN_HOLDS_NO_EXECUTION_TOKEN: &str = "This run holds no execution token for Carbon Forge, so it makes no Carbon Forge call. A run is given one when it starts: for the code tree its start names with `trees`, [{workspace, path, revision | lane | release}], or for the Carbon Forge workspace its start names with `carbon_forge`, {workspace}, or its manifest with `spec.carbon_forge.workspace`.";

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
/// predicate of `prepare_trees`, AEGIS ADR-149 C2), a `host_state_apply`
/// naming its file by `path` among them (ADR-157 Update
/// `host-state-from-the-cut-2026-12-22`, H1).
pub fn materializes(workflow: &Workflow) -> bool {
    workflow
        .spec
        .states
        .values()
        .any(|state| match &state.kind {
            StateKind::Action { action, args, .. } => action.needs_tree_files(args),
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
    let mut reach = named_reach(workflow, tree_server);
    if materializes(workflow) {
        reach.extend(
            CARBON_FORGE_MATERIALIZE_TOOLS
                .iter()
                .map(|tool| tool.to_string()),
        );
        reach.insert(CARBON_FORGE_GROUND_TOOL.to_string());
    }
    reach
}

/// The Carbon Forge tools `workflow` names (AEGIS ADR-147 Update
/// `run-without-a-tree-2026-12-31`, W2): the tools its Action states call,
/// the tool of each `tool_call` on `tree_server`, and `cortex.ground`. It is
/// the whole reach of a run that names a workspace and no tree, which
/// materializes nothing. Empty when the workflow calls no Carbon Forge tool.
pub fn named_reach(workflow: &Workflow, tree_server: Option<&str>) -> BTreeSet<String> {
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
        .filter_map(|tool| tree_server_tool(tool, tree_server))
        .map(str::to_string)
        .collect()
}

/// The tool of `tree_server` a `tool_call`'s `tool` names as written; none
/// for another server's, and none for a template.
fn tree_server_tool<'a>(tool: &'a str, tree_server: &str) -> Option<&'a str> {
    let (server, name) = tool.trim().split_once('.')?;
    (server == tree_server && !name.is_empty() && !tool.contains("{{")).then_some(name)
}

/// What registering `workflow` tells its person when it calls Carbon Forge,
/// the node's `tree_server`, and nothing in it shows that its runs name a
/// tree or a Carbon Forge workspace: a run started with neither holds no
/// execution token (X3), so those states are refused. It refuses nothing
/// itself, because any start may name one the manifest does not mention
/// (Update `run-without-a-tree-2026-12-31`, W8). `None` on a node with no
/// tree server, which gives no run a token.
pub fn no_tree_warning(workflow: &Workflow, tree_server: Option<&str>) -> Option<String> {
    let tree_server = tree_server.filter(|server| !server.is_empty())?;
    let mut calls: Vec<(&str, &str)> = workflow
        .spec
        .states
        .iter()
        .filter_map(|(name, state)| {
            let StateKind::Action { action, args, .. } = &state.kind else {
                return None;
            };
            let tool = match action {
                ActionName::ToolCall => tree_server_tool(args.get("tool")?, tree_server)?,
                alert if is_alert(*alert) => action_tools(*alert).first().copied()?,
                _ => return None,
            };
            Some((name.as_str(), tool))
        })
        .collect();
    if calls.is_empty() || shows_a_tree(workflow) || names_a_workspace(workflow) {
        return None;
    }
    calls.sort_unstable();
    let named: Vec<String> = calls
        .iter()
        .map(|(state, tool)| format!("{state} ({tool})"))
        .collect();
    Some(format!(
        "{}: a run calls Carbon Forge only with the token its start gets, and nothing in this manifest shows that its runs get one. A run that works on a code tree names it with `trees`, {TREES_SHAPE}. {NAMES_A_WORKSPACE} A run started with neither is refused there.",
        named.join(", ")
    ))
}

/// Whether `action` is an alert step: it calls Carbon Forge and reads no
/// code.
fn is_alert(action: ActionName) -> bool {
    matches!(
        action,
        ActionName::AlertRaise | ActionName::AlertResolve | ActionName::AlertHeartbeat
    )
}

/// Whether `workflow` shows that its runs name a Carbon Forge workspace
/// (Update `run-without-a-tree-2026-12-31`, W1): its manifest names one, or
/// its input schema takes `carbon_forge`.
fn names_a_workspace(workflow: &Workflow) -> bool {
    workflow.spec.carbon_forge.is_some()
        || workflow
            .metadata
            .input_schema
            .as_ref()
            .and_then(|schema| schema.pointer("/properties/carbon_forge"))
            .is_some()
}

/// Whether `workflow` shows that its runs name a tree: its input schema
/// takes `trees`, a state works on the run's tree or mounts it, or a
/// template reads it. An alert action shows nothing: it needs a tree only
/// for the token its call goes with.
fn shows_a_tree(workflow: &Workflow) -> bool {
    let taken = workflow
        .metadata
        .input_schema
        .as_ref()
        .and_then(|schema| schema.pointer("/properties/trees"))
        .is_some();
    let mounts = |volumes: &[crate::domain::runtime::ContainerVolumeMount]| {
        volumes.iter().any(|volume| volume.name == RUN_TREE_VOLUME)
    };
    taken
        || workflow
            .spec
            .states
            .values()
            .any(|state| match &state.kind {
                StateKind::Action { action, .. } if is_alert(*action) => false,
                StateKind::Action { action, args, .. } => {
                    action.needs() == ActionNeed::RunTreeRef || action.needs_tree_files(args)
                }
                StateKind::ContainerRun { volumes, .. } => mounts(volumes),
                StateKind::ParallelContainerRun { steps, .. } => {
                    steps.iter().any(|step| mounts(&step.volumes))
                }
                StateKind::ImageBuild { .. } => true,
                _ => false,
            })
        || serde_json::to_string(&workflow.spec)
            .is_ok_and(|templates| templates_read_a_tree(&templates))
}

/// Whether some `{{...}}` of `templates` names `tree` or `trees`.
fn templates_read_a_tree(templates: &str) -> bool {
    templates
        .split("{{")
        .skip(1)
        .filter_map(|rest| rest.split("}}").next())
        .flat_map(|read| read.split(|c: char| !(c.is_alphanumeric() || c == '_')))
        .any(|word| matches!(word, "tree" | "trees"))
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
    /// The identity of `workflow`: its name in the run's tenant and its
    /// version, for an inline spec `<tree path>/<pipeline>` at the file's
    /// blob sha256 (ADR-173 U1), as Carbon Forge records a pipeline's run
    /// and a gate names it (Carbon SCM R12.5a). Never its `WorkflowId`,
    /// which is minted per version, so a gate naming it would accept one
    /// version only (ADR-167, Update of 2026-12-21: every run is named by
    /// its workflow's name; Carbon Forge ADR-0222 Update
    /// `workflow-name-2026-12-21`).
    pub fn of(workflow: &Workflow) -> Self {
        Self {
            id: workflow.metadata.name.clone(),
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

    /// AEGIS ADR-147 Update `run-without-a-tree-2026-12-31` W2 to W4: mint
    /// the execution token of a run that names the Carbon Forge workspace
    /// `workspace` and no tree, from its person's binding, for that
    /// workspace and `tools` alone, and keep its secret keyed by `run`. The
    /// mint names no tree, lane or candidate, and neither does the run's
    /// mint attestation that it carries. A refusal is Carbon Forge's own
    /// sentence.
    #[allow(clippy::too_many_arguments)]
    async fn mint_for_workspace_run(
        &self,
        _tenant_id: &TenantId,
        _person: Option<&str>,
        _run: uuid::Uuid,
        _workflow: &RunWorkflow,
        _contexts: &ExecutionContexts,
        _workspace: &str,
        _tools: &[&str],
    ) -> Result<(), RunTreeError> {
        Err(RunTreeError::Refused(NO_WORKSPACE_SERVICE.to_string()))
    }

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

    /// AEGIS ADR-147 Update `issuer-mint-2026-12-22`: give the run `run`
    /// that the workload `workload` started its execution token with no
    /// binding, since the run acts as the workload with no person mapped
    /// (ADR-164 Updates, 2026-12-17). Carbon Forge grants it to the issuer
    /// on the run's SEAL mint attestation naming `dispatch`, for `tree`,
    /// `candidate` and `tools` ([`issuer_grant_scope`]), and its secret is
    /// kept keyed by `run` as a minted token's is. A refusal is Carbon
    /// Forge's own sentence.
    #[allow(clippy::too_many_arguments)]
    async fn grant_for_workload_run(
        &self,
        _tenant_id: &TenantId,
        _workload: &str,
        _run: uuid::Uuid,
        _workflow: &RunWorkflow,
        _dispatch: &PipelineDispatch,
        _tree: &RunTree,
        _candidate: Option<&str>,
        _tools: &[&str],
    ) -> Result<(), RunTreeError> {
        Err(RunTreeError::Refused(NO_ISSUER_GRANT.to_string()))
    }

    /// X4 for a token granted to the issuer: revoke it through itself, since
    /// no binding minted it, and delete its secret. Never fails the caller.
    async fn release_issued_for_run(
        &self,
        _tenant_id: &TenantId,
        _workload: &str,
        _run: uuid::Uuid,
    ) {
    }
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

    /// ADR-147 Update `issuer-mint-2026-12-22`: a workload-started run's
    /// lane is pinned at the composition Carbon Forge dispatched it at, and
    /// a run naming no dispatched pipeline run, or another lane, is refused.
    #[test]
    fn a_workload_started_runs_lane_is_pinned_where_carbon_forge_dispatched_it() {
        let tree = |lane: Option<&str>| RunTree {
            workspace: "w".to_string(),
            path: "repos/x".to_string(),
            revision: None,
            release: None,
            manifest_sha256: None,
            lane: lane.map(str::to_string),
            composition_hash: None,
            recorded: None,
            volume_id: None,
            blobs: Vec::new(),
        };
        let input = json!({
            "carbon_pipeline": { "run_id": "r-1", "lane": "feat/x", "composition_hash": "c" }
        });
        let dispatch = PipelineDispatch::of_input(&input).unwrap();
        assert_eq!(dispatch.run_id, "r-1");
        let pinned = dispatch.pin(tree(Some("feat/x"))).unwrap();
        assert_eq!(pinned.composition_hash.as_deref(), Some("c"));
        assert!(dispatch.pin(tree(Some("feat/y"))).is_err());
        assert_eq!(dispatch.pin(tree(None)).unwrap().composition_hash, None);
        let refused = PipelineDispatch::of_input(&json!({ "carbon_pipeline": {} })).unwrap_err();
        assert!(refused.contains("carbon_pipeline.run_id"), "{refused}");
    }

    /// Carbon SCM ADR-0044 D2: the trunk revision and the lane's mark the
    /// dispatch names are the tree's. A mark without its revision, or one
    /// that does not read, is refused rather than taken for none.
    #[test]
    fn a_dispatch_gives_its_tree_the_trunk_revision_and_the_mark_it_recorded() {
        use crate::domain::run_tree::LaneMark;
        let tree = || {
            crate::domain::run_tree::parse_requested_trees(
                &json!([{ "workspace": "w", "path": "repos/x", "lane": "feat/x" }]),
            )
            .unwrap()
            .remove(0)
        };
        let input = |more: serde_json::Value| {
            let mut pipeline = json!({ "run_id": "r", "lane": "feat/x", "composition_hash": "c" });
            for (key, value) in more.as_object().unwrap() {
                pipeline[key] = value.clone();
            }
            json!({ "carbon_pipeline": pipeline })
        };
        let mark = json!({ "rows": 3, "live": 2, "sequence": 4 });
        for (revision, held) in [(json!(7), Some(7)), (json!(null), None)] {
            let dispatch = PipelineDispatch::of_input(&input(
                json!({ "trunk_revision_id": revision, "lane_mark": mark }),
            ))
            .unwrap();
            let recorded = dispatch.pin(tree()).unwrap().recorded.unwrap();
            assert_eq!(recorded.trunk_revision_id, held);
            let lane_mark = LaneMark {
                rows: 3,
                live: 2,
                sequence: 4,
            };
            assert_eq!(recorded.lane_mark, lane_mark);
        }
        let none = PipelineDispatch::of_input(&input(json!({}))).unwrap();
        assert_eq!(none.pin(tree()).unwrap().recorded, None);
        for refused in [
            json!({ "lane_mark": mark }),
            json!({ "trunk_revision_id": 7, "lane_mark": { "rows": 3 } }),
            json!({ "trunk_revision_id": "7", "lane_mark": mark }),
        ] {
            let refusal = PipelineDispatch::of_input(&input(refused.clone())).unwrap_err();
            assert!(refusal.contains("lane_mark"), "{refused}: {refusal}");
        }
    }

    /// Carbon SCM R12.11a: a dispatched release is the tree's, with the
    /// manifest and the content hash it was sealed with. A tree at another
    /// release, and a dispatch that names no manifest, are refused.
    #[test]
    fn a_dispatch_gives_its_release_the_manifest_it_was_sealed_with() {
        let tree = |release: i64| {
            crate::domain::run_tree::parse_requested_trees(
                &json!([{ "workspace": "w", "path": "repos/x", "release": release }]),
            )
            .unwrap()
            .remove(0)
        };
        let mut input = json!({ "carbon_pipeline": {
            "run_id": "r", "event": "release.made", "lane": null, "revision_id": null,
            "release": 3, "composition_hash": "c", "manifest_sha256": "m"
        } });
        let dispatch = PipelineDispatch::of_input(&input).unwrap();
        let pinned = serde_json::to_value(dispatch.pin(tree(3)).unwrap()).unwrap();
        assert_eq!(pinned["release"], json!(3));
        assert_eq!(pinned["manifest_sha256"], json!("m"));
        assert_eq!(pinned["composition_hash"], json!("c"));
        let other = dispatch.pin(tree(4)).unwrap_err();
        assert!(other.contains("release 4"), "{other}");

        input["carbon_pipeline"]
            .as_object_mut()
            .unwrap()
            .remove("manifest_sha256");
        let bare = PipelineDispatch::of_input(&input).unwrap();
        let refused = bare.pin(tree(3)).unwrap_err();
        assert!(refused.contains("manifest_sha256"), "{refused}");
    }

    /// The grant asks for the run's reach and what its start reads with the
    /// token, and never for a tool Carbon Forge does not grant the issuer.
    #[test]
    fn a_workload_started_runs_grant_asks_only_for_what_the_issuer_is_granted() {
        let reach = ["blobs.get", "cortex.ground", "trees.materialize"];
        let scope = issuer_grant_scope(&reach, true, false).unwrap();
        for tool in ["lanes.get", "tokens.revoke_execution"] {
            assert!(scope.iter().any(|t| t == tool), "{tool}: {scope:?}");
        }
        for tool in ["trees.get", "lanes.export"] {
            assert!(!scope.iter().any(|t| t == tool), "{tool}: {scope:?}");
        }
        let refused = issuer_grant_scope(&["lanes.approve"], true, false).unwrap_err();
        assert!(refused.contains("lanes.approve"), "{refused}");
    }

    /// AEGIS ADR-157 Update `host-state-from-the-cut-2026-12-22`, H1: a run
    /// whose only state applies a HostState file of its tree materializes
    /// the tree, and one applying a registered state by name does not.
    #[test]
    fn a_run_applying_a_file_of_its_tree_materializes_it() {
        let workflow = |args: &str| {
            let yaml = format!(
                r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: deploy
spec:
  initial_state: APPLY
  states:
    APPLY:
      kind: Action
      action: host_state_apply
      args: {args}
      transitions: []
"#
            );
            crate::infrastructure::workflow_parser::WorkflowParser::parse_yaml(&yaml).unwrap()
        };
        assert!(materializes(&workflow(
            "{ name: web-pod, path: host-states/web-pod.yaml }"
        )));
        assert!(!materializes(&workflow("{ name: web-pod }")));
    }

    /// zaru ITEM-2566: a run refused for having no execution token is told
    /// what gives it one, in the shape its start takes.
    #[test]
    fn the_refusal_of_a_run_with_no_token_says_how_a_run_is_given_one() {
        use crate::domain::run_tree::TREES_SHAPE;
        let said = RUN_HOLDS_NO_EXECUTION_TOKEN;
        assert!(said.contains("`trees`"), "{said}");
        assert!(said.contains(TREES_SHAPE), "{said}");
        assert!(said.contains("`carbon_forge`, {workspace}"), "{said}");
        assert!(said.contains("`spec.carbon_forge.workspace`"), "{said}");
    }

    const HEARTBEAT: &str =
        "action: tool_call\n      args: { tool: carbon-forge.alerts.heartbeat }";

    /// A workflow of the Action states FIRST and LAST.
    fn ending_with(first: &str, last: &str) -> Workflow {
        ending_with_spec("", first, last)
    }

    /// [`ending_with`], `spec` among the keys of its spec.
    fn ending_with_spec(spec: &str, first: &str, last: &str) -> Workflow {
        let yaml = format!(
            r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: site-check
spec:
  {spec}
  initial_state: FIRST
  states:
    FIRST:
      kind: Action
      {first}
      transitions:
        - condition: on_success
          target: LAST
    LAST:
      kind: Action
      {last}
      transitions: []
"#
        );
        crate::infrastructure::workflow_parser::WorkflowParser::parse_yaml(&yaml).unwrap()
    }

    /// zaru ITEM-2566: a workflow that calls Carbon Forge and shows no tree
    /// is told, at registration, which state calls what and what its start
    /// must name.
    #[test]
    fn a_workflow_calling_carbon_forge_without_a_tree_is_warned_of() {
        let note = "action: update_blackboard\n      args: { note: checked }";
        let warned = no_tree_warning(&ending_with(note, HEARTBEAT), Some("carbon-forge"))
            .expect("a heartbeat no tree gives a token is warned of");
        for named in [
            "LAST (alerts.heartbeat)",
            "`trees`",
            "`carbon_forge`, {workspace}",
            "`spec.carbon_forge.workspace`",
        ] {
            assert!(warned.contains(named), "{named}: {warned}");
        }
        let resolve = "action: alert_resolve\n      args: { source: checks, dedupe_key: sites }";
        let beat = "action: alert_heartbeat\n      args: { source: checks }";
        let warned = no_tree_warning(&ending_with(resolve, beat), Some("carbon-forge"))
            .expect("an alert action nothing gives a token is warned of");
        assert!(warned.contains("FIRST (alerts.resolve)"), "{warned}");
        assert!(warned.contains("LAST (alerts.heartbeat)"), "{warned}");
    }

    /// AEGIS ADR-147 Update `run-without-a-tree-2026-12-31` W8: a manifest
    /// that names its Carbon Forge workspace, or whose input takes one, is
    /// not warned of.
    #[test]
    fn a_workflow_naming_its_carbon_forge_workspace_is_not_warned_of() {
        let forge = Some("carbon-forge");
        let note = "action: update_blackboard\n      args: { note: checked }";
        let named = ending_with_spec("carbon_forge: { workspace: my-team }", note, HEARTBEAT);
        assert_eq!(no_tree_warning(&named, forge), None);

        let mut takes_one = ending_with(note, HEARTBEAT);
        takes_one.metadata.input_schema = Some(json!({
            "type": "object",
            "properties": { "carbon_forge": { "type": "object" } }
        }));
        assert_eq!(no_tree_warning(&takes_one, forge), None);
    }

    /// A manifest that shows its runs hold a tree, or that calls no Carbon
    /// Forge tool, is not warned of.
    #[test]
    fn a_workflow_showing_its_tree_or_calling_no_carbon_forge_is_not_warned_of() {
        let forge = Some("carbon-forge");
        for first in [
            "action: tree_cut\n      args: {}",
            "action: host_state_apply\n      args: { name: web, path: host-states/web.yaml }",
            "action: update_blackboard\n      args: { note: \"{{tree.lane}}\" }",
            "action: update_blackboard\n      args: { note: \"{{ input.trees.[0].path }}\" }",
        ] {
            let warned = no_tree_warning(&ending_with(first, HEARTBEAT), forge);
            assert_eq!(warned, None, "{first}");
        }
        let note = "action: update_blackboard\n      args: { note: \"{{worktree.x}}\" }";
        assert!(
            no_tree_warning(&ending_with(note, HEARTBEAT), forge).is_some(),
            "a name that only ends in tree is no tree"
        );
        let mut takes_trees = ending_with(note, HEARTBEAT);
        takes_trees.metadata.input_schema = Some(json!({
            "type": "object",
            "properties": { "trees": { "type": "array" } }
        }));
        assert_eq!(no_tree_warning(&takes_trees, forge), None);

        let elsewhere = "action: tool_call\n      args: { tool: github.get_me }";
        assert_eq!(no_tree_warning(&ending_with(note, elsewhere), forge), None);
        // A node with no tree server gives no run a tree.
        assert_eq!(no_tree_warning(&ending_with(note, HEARTBEAT), None), None);

        for template in [
            include_str!("../../../../cli/templates/workflows/carbon-forge.yaml"),
            include_str!("../../../../cli/templates/workflows/carbon-deploy.yaml"),
            include_str!("../../../../cli/templates/workflows/carbon-tree-check.yaml"),
        ] {
            let workflow =
                crate::infrastructure::workflow_parser::WorkflowParser::parse_yaml(template)
                    .unwrap();
            let name = &workflow.metadata.name;
            assert_eq!(no_tree_warning(&workflow, forge), None, "{name}");
        }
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

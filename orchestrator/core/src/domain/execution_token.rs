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

/// The workflow a run runs, by identity: its id and its version, as the
/// run's mint attestation names them (Carbon Forge ADR-0222 D3, D5), never
/// its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunWorkflow {
    pub id: String,
    pub version: Option<String>,
}

impl RunWorkflow {
    /// The identity of `workflow`.
    pub fn of(workflow: &Workflow) -> Self {
        Self {
            id: workflow.id.to_string(),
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
    /// signs for the mint (Carbon Forge ADR-0222 D3, D5).
    #[allow(clippy::too_many_arguments)]
    async fn mint_for_run(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        run: uuid::Uuid,
        workflow: &RunWorkflow,
        contexts: &ExecutionContexts,
        tree: &RunTree,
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

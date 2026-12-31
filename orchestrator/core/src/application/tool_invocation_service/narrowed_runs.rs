// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What an agent of a narrowed run is refused (AEGIS ADR-169, Update of
//! 2026-12-23; zaru ITEM-1907).
//!
//! A run may be started with a `network` that narrows what its containers
//! reach. The orchestrator's own tools do not run in those containers, so an
//! agent of such a run is refused each of them that starts something,
//! fetches, or changes what a later run does.

use super::ToolInvocationService;
use crate::domain::execution::ExecutionId;
use crate::domain::harness::{HarnessExecutionId, HarnessRepository};
use crate::domain::repository::RepositoryError;
use crate::domain::tenant::TenantId;
use std::sync::Arc;

/// The reserved key of a workflow run's input that holds the network it was
/// narrowed to. Anything under it narrows the run, readable or not.
const RUN_NETWORK_INPUT_KEY: &str = "run_network";

/// How many executions are read from a call's own up to its workflow run.
const MAX_LEVELS: usize = 32;

/// The tools an agent of a narrowed run is refused. A signal or a cancel is
/// among them because such an agent starts nothing it could signal or cancel.
const REFUSED_TOOLS: [&str; 39] = [
    "aegis.agent.archive",
    "aegis.agent.create",
    "aegis.agent.demote",
    "aegis.agent.generate",
    "aegis.agent.promote",
    "aegis.agent.unarchive",
    "aegis.agent.update",
    "aegis.document.render",
    "aegis.execute.intent",
    "aegis.goal.cancel",
    "aegis.goal.create",
    "aegis.goal.evaluate",
    "aegis.identity.binding.delete",
    "aegis.identity.binding.put",
    "aegis.identity.issuer.delete",
    "aegis.identity.issuer.put",
    "aegis.schedule.create",
    "aegis.schedule.delete",
    "aegis.schedule.pause",
    "aegis.schedule.resume",
    "aegis.schedule.run_now",
    "aegis.schedule.update",
    "aegis.script.delete",
    "aegis.script.save",
    "aegis.script.update",
    "aegis.task.cancel",
    "aegis.task.execute",
    "aegis.workflow.archive",
    "aegis.workflow.cancel",
    "aegis.workflow.create",
    "aegis.workflow.demote",
    "aegis.workflow.generate",
    "aegis.workflow.promote",
    "aegis.workflow.run",
    "aegis.workflow.signal",
    "aegis.workflow.unarchive",
    "aegis.workflow.update",
    "web.fetch",
    "web.search",
];

impl ToolInvocationService {
    /// Attach the node's harness children, so that a child of a narrowed run
    /// is held as the run's agents are.
    pub fn with_harness_children(mut self, harnesses: Arc<dyn HarnessRepository>) -> Self {
        self.harness_children = Some(harnesses);
        self
    }

    /// Why a call of `tool_name` made as `execution_id` is refused because
    /// its run is narrowed, or `None` when it is not. A run that cannot be
    /// read is refused too: it could be a narrowed one.
    pub(super) async fn narrowed_run_refusal(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
        tool_name: &str,
    ) -> Option<String> {
        if !REFUSED_TOOLS.contains(&tool_name) {
            return None;
        }
        match self.in_narrowed_run(tenant_id, execution_id).await {
            Ok(false) => None,
            Ok(true) => Some(format!(
                "{tool_name} is refused: this run is narrowed by the `network` it was started with, and {tool_name} would go past that limit. Go on without it, or ask for a run that is not narrowed"
            )),
            Err(e) => {
                tracing::error!(execution_id = %execution_id, tool = tool_name, error = %e, "whether a call's run is narrowed could not be read");
                Some(format!(
                    "{tool_name} is refused: whether this run is narrowed by a `network` could not be read just now. Try again"
                ))
            }
        }
    }

    /// Whether `execution_id` is an execution, or a harness child, of a
    /// workflow run that was narrowed.
    async fn in_narrowed_run(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
    ) -> anyhow::Result<bool> {
        match self.run_of_call(tenant_id, execution_id).await? {
            Some((tenant, run)) => self.is_narrowed(&tenant, run).await,
            None => Ok(false),
        }
    }

    /// The workflow run, and its tenant, that `execution_id` is an execution
    /// or a harness child of; `None` for a call that is in no run. An
    /// execution that names no run, a judge's say, is in its parent's; a
    /// parent with no record is an error, for it could be in any run.
    pub(super) async fn run_of_call(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
    ) -> anyhow::Result<Option<(TenantId, uuid::Uuid)>> {
        let mut at = execution_id;
        for _ in 0..MAX_LEVELS {
            let execution = match self.execution_service.get_execution_unscoped(at).await {
                Ok(execution) => execution,
                Err(e) => match e.downcast_ref::<RepositoryError>() {
                    Some(RepositoryError::NotFound(_)) | None if at == execution_id => {
                        // No execution: a harness child's session, or a
                        // person's, which is in no run.
                        return self.run_of_harness_child(tenant_id, at).await;
                    }
                    _ => return Err(e),
                },
            };
            if let Some(run) = execution.input.workflow_execution_id {
                return Ok(Some((execution.tenant_id, run)));
            }
            match execution.hierarchy.parent_execution_id {
                Some(parent) => at = parent,
                None => return Ok(None),
            }
        }
        anyhow::bail!("execution {execution_id} is more than {MAX_LEVELS} levels deep")
    }

    async fn run_of_harness_child(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> anyhow::Result<Option<(TenantId, uuid::Uuid)>> {
        let Some(harnesses) = &self.harness_children else {
            return Ok(None);
        };
        match harnesses.find(tenant_id, HarnessExecutionId(id.0)).await? {
            Some(child) => Ok(child.root_run.map(|run| (child.tenant_id, run))),
            None => Ok(None),
        }
    }

    async fn is_narrowed(&self, tenant_id: &TenantId, run: uuid::Uuid) -> anyhow::Result<bool> {
        // A node that keeps no workflow runs narrows none.
        let Some(runs) = &self.workflow_execution_repo else {
            return Ok(false);
        };
        let run = runs
            .find_by_id_for_tenant(tenant_id, ExecutionId(run))
            .await?
            .ok_or_else(|| anyhow::anyhow!("workflow run {run} has no record"))?;
        Ok(run.input.get(RUN_NETWORK_INPUT_KEY).is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::REFUSED_TOOLS;
    use crate::infrastructure::tool_router::ToolRouter;

    /// The built-in tools that change something and are left to a narrowed
    /// run's agent: they work in the run's own container and files, on a
    /// connection its person chose, or on the node's own records.
    const LEFT: [&str; 18] = [
        "aegis.archive.push",
        "aegis.edge.",
        "aegis.environment.",
        "aegis.git.",
        // A harness child is held to its root run's network (AEGIS ADR-172 D4).
        "aegis.harness.",
        "aegis.host_state.",
        "aegis.image.generate",
        "aegis.provider_state.",
        "aegis.publish.",
        "aegis.secret.",
        "aegis.system.",
        "aegis.task.remove",
        "aegis.tree.land",
        "aegis.workflow.remove",
        "calendar.",
        "cmd.",
        "fs.",
        "mail.",
    ];

    /// A new built-in tool that changes something is put on one list or the
    /// other, never on neither.
    #[test]
    fn every_builtin_that_changes_something_is_refused_or_left_on_purpose() {
        let unplaced: Vec<String> = ToolRouter::builtin_dispatchers()
            .into_iter()
            .map(|tool| tool.name)
            .filter(|name| !ToolRouter::builtin_is_read_only(name))
            .filter(|name| !REFUSED_TOOLS.contains(&name.as_str()))
            .filter(|name| !LEFT.iter().any(|left| name.starts_with(left)))
            .collect();
        assert!(unplaced.is_empty(), "{unplaced:?}");
    }
}

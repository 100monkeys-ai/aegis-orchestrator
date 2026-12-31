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
const REFUSED_TOOLS: [&str; 47] = [
    "aegis.agent.archive",
    "aegis.agent.create",
    "aegis.agent.demote",
    "aegis.agent.generate",
    "aegis.agent.promote",
    "aegis.agent.unarchive",
    "aegis.agent.update",
    "aegis.document.render",
    "aegis.edge.daemon.release",
    "aegis.edge.fleet.cancel",
    "aegis.edge.fleet.invoke",
    "aegis.edge.spoke.bootstrap",
    "aegis.execute.intent",
    "aegis.goal.cancel",
    "aegis.goal.create",
    "aegis.goal.evaluate",
    "aegis.host_state.apply",
    "aegis.host_state.plan",
    "aegis.provider_state.apply",
    "aegis.provider_state.plan",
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
        self.refused_when_narrowed(tenant_id, execution_id, tool_name)
            .await
    }

    /// Why a call of `tool_name` made as `execution_id` is refused because
    /// its run is narrowed, whatever the tool: asked where a call is sent to
    /// an enrolled host, which no narrowed run reaches with any tool.
    pub(super) async fn refused_when_narrowed(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
        tool_name: &str,
    ) -> Option<String> {
        match self.in_narrowed_run(tenant_id, execution_id).await {
            Ok(false) => None,
            Ok(true) => Some(format!(
                "{tool_name} is refused: this run is narrowed by the `network` it was started with, and {tool_name} would go past that limit. Go on without it, or ask for a run that is not narrowed"
            )),
            Err(e) => {
                tracing::error!(execution_id = %execution_id, tool = tool_name, error = %e, "whether a call's run is narrowed could not be read");
                Some(format!(
                    "{tool_name} is refused: whether this run is narrowed by a `network` could not be read just now. The call was not made. Try again"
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

    /// The built-in tools not marked read-only that are left to a narrowed
    /// run's agent, each by its whole name: they work in the run's own
    /// container and files, on a connection its person chose, or on the
    /// node's own records. A call of one that is sent to an enrolled host is
    /// refused where the host is chosen. No family is named here, so a new
    /// tool of any family has to be placed.
    const LEFT: &[&str] = &[
        "aegis.archive.push",
        "aegis.edge.enrollment.issue",
        "aegis.edge.fleet.list",
        "aegis.edge.group.create",
        "aegis.edge.group.delete",
        "aegis.edge.group.update",
        "aegis.edge.host.revoke",
        "aegis.edge.host.update",
        "aegis.edge.ring.declare",
        "aegis.edge.ring.delete",
        "aegis.edge.ring.get",
        "aegis.edge.ring.list",
        "aegis.edge.spoke.delete",
        "aegis.edge.spoke.get",
        "aegis.edge.spoke.list",
        "aegis.edge.spoke.register",
        "aegis.environment.delete",
        "aegis.environment.put",
        "aegis.git.commit",
        "aegis.git.land",
        "aegis.git.push",
        "aegis.host_state.archive",
        "aegis.host_state.create",
        "aegis.host_state.get",
        "aegis.host_state.list",
        "aegis.host_state.update",
        "aegis.host_state.validate",
        "aegis.image.generate",
        "aegis.provider_state.archive",
        "aegis.provider_state.create",
        "aegis.provider_state.get",
        "aegis.provider_state.list",
        "aegis.provider_state.provider.delete",
        "aegis.provider_state.provider.get",
        "aegis.provider_state.provider.list",
        "aegis.provider_state.provider.put",
        "aegis.provider_state.update",
        "aegis.provider_state.validate",
        "aegis.publish.binding.delete",
        "aegis.publish.binding.put",
        "aegis.secret.delete",
        "aegis.secret.list",
        "aegis.secret.write",
        "aegis.system.config",
        "aegis.system.info",
        "aegis.task.remove",
        "aegis.tree.land",
        "aegis.workflow.remove",
        "calendar.calendars",
        "calendar.create",
        "calendar.delete",
        "calendar.list",
        "calendar.read",
        "calendar.respond",
        "calendar.update",
        "cmd.run",
        "fs.create_dir",
        "fs.delete",
        "fs.edit",
        "fs.glob",
        "fs.grep",
        "fs.list",
        "fs.multi_edit",
        "fs.read",
        "fs.search",
        "fs.write",
        "mail.archive",
        "mail.attachment",
        "mail.delete",
        "mail.draft",
        "mail.forward",
        "mail.label",
        "mail.list",
        "mail.read",
        "mail.reply",
        "mail.send",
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
            .filter(|name| !LEFT.contains(&name.as_str()))
            .collect();
        assert!(unplaced.is_empty(), "{unplaced:?}");
    }

    /// What is left is the whole name of a built-in tool, and no refused one.
    #[test]
    fn what_is_left_is_named_tool_by_tool() {
        let builtins: Vec<String> = ToolRouter::builtin_dispatchers()
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        for left in LEFT {
            assert!(!REFUSED_TOOLS.contains(left), "{left} is refused");
            assert!(builtins.iter().any(|name| name == left), "no tool {left}");
        }
    }
}

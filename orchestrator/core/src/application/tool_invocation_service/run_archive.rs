// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The tools that archive a run and bring it back, and the lists of archived
//! runs, over the same service the `/v1` routes use.
//!
//! An agent never archives the run it works in, nor one that run is part of:
//! the record of what it does stays in the lists.

use super::*;
use crate::application::run_archive_service::{RunArchiveError, RunArchiveService};
use crate::domain::execution::ExecutionId;
use crate::domain::harness::{HarnessExecutionId, HarnessParent};
use crate::domain::iam::{TenantScope, UserIdentity};
use crate::domain::repository::RepositoryError;
use crate::domain::run_archive::RunKind;
use crate::domain::seal_session::CallerAnswer;
use serde_json::json;
use uuid::Uuid;

/// How many runs are read from a call's own up to its root.
const MAX_LEVELS: usize = 32;

const OWN_RUN: &str =
    "A run cannot archive itself or a run it is part of. A person can, once it has ended.";
const NO_ARCHIVE: &str = "This node keeps no archive of runs.";
const NO_PERSON: &str =
    "Only a person can archive a run or bring it back, and this call names none.";

/// Whether a list tool's call asks for the archived runs.
pub(super) fn asks_archived(args: &Value) -> bool {
    args.get("archived").and_then(Value::as_bool) == Some(true)
}

fn kind_of(tool_name: &str) -> RunKind {
    if tool_name.starts_with("aegis.task.") {
        RunKind::Agent
    } else {
        RunKind::Workflow
    }
}

fn refused(answer: fn(String) -> CallerAnswer, sentence: &str) -> SealSessionError {
    SealSessionError::InvalidArguments(sentence.to_string()).answered(answer(sentence.to_string()))
}

fn from_service(error: RunArchiveError) -> SealSessionError {
    let sentence = error.to_string();
    match error {
        RunArchiveError::NotFound => refused(CallerAnswer::NotFound, &sentence),
        RunArchiveError::NotEnded => refused(CallerAnswer::Conflict, &sentence),
        RunArchiveError::NotAllowed => refused(CallerAnswer::InvalidArguments, &sentence),
        RunArchiveError::Store(_) => SealSessionError::InternalError(sentence),
    }
}

impl ToolInvocationService {
    /// Attach the archive of runs.
    pub fn with_run_archive(mut self, runs: Arc<RunArchiveService>) -> Self {
        self.run_archive = Some(runs);
        self
    }

    fn run_archive(&self) -> Result<&Arc<RunArchiveService>, SealSessionError> {
        self.run_archive
            .as_ref()
            .ok_or_else(|| refused(CallerAnswer::NotImplemented, NO_ARCHIVE))
    }

    /// `aegis.task.archive`, `aegis.workflow.executions.archive` and their
    /// two `unarchive`.
    pub(super) async fn invoke_run_archive_tool(
        &self,
        tool_name: &str,
        args: &mut Value,
        execution_id: ExecutionId,
        caller_identity: Option<&UserIdentity>,
        scope: &TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let tenant_id = Self::enforce_tenant_arg(args, scope)?;
        let archive = tool_name.ends_with(".archive");
        let id = args
            .get("execution_id")
            .and_then(Value::as_str)
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or_else(|| {
                let sentence = format!("{tool_name} needs 'execution_id', the run's UUID.");
                refused(CallerAnswer::InvalidArguments, &sentence)
            })?;
        let runs = self.run_archive()?;
        let caller =
            caller_identity.ok_or_else(|| refused(CallerAnswer::InvalidArguments, NO_PERSON))?;
        let own = self
            .works_in_run(&tenant_id, execution_id, id)
            .await
            .map_err(|e| {
                SealSessionError::InternalError(format!("the call's own run was not read: {e}"))
            })?;
        if own {
            return Err(refused(CallerAnswer::Conflict, OWN_RUN));
        }
        let changed = runs
            .set(&tenant_id, caller, kind_of(tool_name), id, archive)
            .await
            .map_err(from_service)?;
        Ok(ToolInvocationResult::Direct(json!({
            "tool": tool_name,
            "execution_id": id,
            "archived": archive,
            "changed": changed,
        })))
    }

    /// `aegis.task.list` and `aegis.workflow.executions.list` with
    /// `archived: true`.
    pub(super) async fn invoke_archived_runs_tool(
        &self,
        tool_name: &str,
        args: &mut Value,
        caller_identity: Option<&UserIdentity>,
        scope: &TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let tenant_id = Self::enforce_tenant_arg(args, scope)?;
        for filter in ["agent_id", "workflow_id"] {
            if args.get(filter).is_some_and(|value| !value.is_null()) {
                let sentence =
                    format!("'archived' lists every archived run: leave out '{filter}'.");
                return Err(refused(CallerAnswer::InvalidArguments, &sentence));
            }
        }
        let number = |name: &str| args.get(name).and_then(Value::as_u64);
        let limit = number("limit").unwrap_or(20).clamp(1, 100) as usize;
        let offset = number("offset").unwrap_or(0).min(u32::MAX.into()) as usize;
        let archived = self
            .run_archive()?
            .list(
                &tenant_id,
                caller_identity,
                kind_of(tool_name),
                limit,
                offset,
            )
            .await
            .map_err(from_service)?;
        Ok(ToolInvocationResult::Direct(json!({
            "tool": tool_name,
            "archived": true,
            "count": archived.len(),
            "executions": archived,
        })))
    }

    /// Whether a call made from `execution_id` is made in the run `run`, or
    /// in one started from it. A run that cannot be read is an error, never
    /// a no.
    async fn works_in_run(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
        run: Uuid,
    ) -> anyhow::Result<bool> {
        let mut at = execution_id;
        for _ in 0..MAX_LEVELS {
            if at.0 == run {
                return Ok(true);
            }
            let parent = match self.execution_service.get_execution_unscoped(at).await {
                Ok(execution) => {
                    if execution.input.workflow_execution_id == Some(run) {
                        return Ok(true);
                    }
                    execution.hierarchy.parent_execution_id
                }
                Err(e) => match e.downcast_ref::<RepositoryError>() {
                    // No execution: a harness child's session, or a person's.
                    Some(RepositoryError::NotFound(_)) | None => {
                        let Some(harnesses) = &self.harness_children else {
                            return Ok(false);
                        };
                        let id = HarnessExecutionId(at.0);
                        let Some(child) = harnesses.find(tenant_id, id).await? else {
                            return Ok(false);
                        };
                        if child.root_run == Some(run) {
                            return Ok(true);
                        }
                        match child.parent {
                            HarnessParent::Person { .. } => None,
                            HarnessParent::Execution { id } => Some(ExecutionId(id)),
                            HarnessParent::Harness { id } => Some(ExecutionId(id.0)),
                            HarnessParent::WorkflowExecution { id, .. } => return Ok(id == run),
                        }
                    }
                    Some(_) => return Err(e),
                },
            };
            match parent {
                Some(parent) => at = parent,
                None => return Ok(false),
            }
        }
        anyhow::bail!("execution {execution_id} is more than {MAX_LEVELS} levels deep")
    }
}

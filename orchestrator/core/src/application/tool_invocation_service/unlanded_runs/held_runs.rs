// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What an agent of a proposed or a shadow run works with: the files of its
//! own run, and nothing its person keeps (Carbon Forge ADR-0217 D2.4,
//! ADR-0229 D1.3). It saves no agent and no workflow, and it ends only what
//! its own run started.

use super::super::ToolInvocationService;
use super::{Unlanded, RUN_UNREADABLE};
use crate::domain::execution::{ExecutionId, STARTED_FROM_INPUT_KEY};
use crate::domain::iam::{TenantScope, UserIdentity};
use crate::domain::repository::RepositoryError;
use crate::domain::tenant::TenantId;
use crate::domain::volume::{VolumeId, VolumeOwnership};
use serde_json::Value;
use uuid::Uuid;

/// The tool that reads a file of the execution, or of the volume, its call
/// names.
const EXECUTION_FILE: &str = "aegis.execution.file";

/// The tools that work on the repositories, the scripts and the schedules a
/// person keeps, those that only read them too. A proposed or a shadow run is
/// given no repository, so it has none of its own for them.
const KEPT_BY_A_PERSON: [&str; 3] = ["aegis.git.", "aegis.script.", "aegis.schedule."];

/// The tools that save an agent or a workflow under a name a later run
/// starts, or change how a saved one stands, each by its whole name. One that
/// generates a definition is among them: what it starts saves one.
const SAVED_DEFINITIONS: [&str; 14] = [
    "aegis.agent.archive",
    "aegis.agent.create",
    "aegis.agent.demote",
    "aegis.agent.generate",
    "aegis.agent.promote",
    "aegis.agent.unarchive",
    "aegis.agent.update",
    "aegis.workflow.archive",
    "aegis.workflow.create",
    "aegis.workflow.demote",
    "aegis.workflow.generate",
    "aegis.workflow.promote",
    "aegis.workflow.unarchive",
    "aegis.workflow.update",
];

/// The tools that cancel, archive or remove the execution their call names,
/// and the one that brings it back from the archive.
const ENDS_AN_EXECUTION: [&str; 4] = [
    "aegis.task.archive",
    "aegis.task.cancel",
    "aegis.task.remove",
    "aegis.task.unarchive",
];

/// The tools that cancel, answer, archive or remove the workflow run their
/// call names, and the one that brings it back from the archive.
const ENDS_A_RUN: [&str; 5] = [
    "aegis.workflow.cancel",
    "aegis.workflow.executions.archive",
    "aegis.workflow.executions.unarchive",
    "aegis.workflow.remove",
    "aegis.workflow.signal",
];

/// The tool that ends a goal. A goal's record does not say which run made it,
/// so none counts as a run's own.
const GOAL_CANCEL: &str = "aegis.goal.cancel";

const PROPOSED_RUN_SAVES_NONE: &str =
    "this run is a proposed change, and such a run saves no agent and no workflow, and changes \
     how none stands";

const SHADOW_RUN_SAVES_NONE: &str =
    "this run shadows its tree's old CI, and such a run saves no agent and no workflow, and \
     changes how none stands";

const PROPOSED_RUN_ENDS_ITS_OWN: &str =
    "this run is a proposed change, and such a run cancels, answers, archives and removes only \
     what it started itself";

const SHADOW_RUN_ENDS_ITS_OWN: &str =
    "this run shadows its tree's old CI, and such a run cancels, answers, archives and removes \
     only what it started itself";

const PROPOSED_RUN_ENDS_NO_GOAL: &str =
    "this run is a proposed change, and such a run ends no goal of a person";

const SHADOW_RUN_ENDS_NO_GOAL: &str =
    "this run shadows its tree's old CI, and such a run ends no goal of a person";

const PROPOSED_RUN_USES_NONE: &str =
    "this run is a proposed change, and such a run uses no repository and no saved script of a \
     person, and neither sees nor changes a schedule";

const SHADOW_RUN_USES_NONE: &str =
    "this run shadows its tree's old CI, and such a run uses no repository and no saved script of \
     a person, and neither sees nor changes a schedule";

const PROPOSED_RUN_READS_ITS_OWN: &str =
    "this run is a proposed change, and such a run reads the files of its own run only";

const SHADOW_RUN_READS_ITS_OWN: &str =
    "this run shadows its tree's old CI, and such a run reads the files of its own run only";

impl ToolInvocationService {
    /// Why a call of `tool_name` made as `execution_id` is refused because of
    /// where its run's files come from, or `None` when it may go on: by what
    /// a proposed or a shadow run works with, then by
    /// [`Self::unlanded_run_refusal`].
    pub(in crate::application::tool_invocation_service) async fn run_origin_refusal(
        &self,
        scope: &TenantScope,
        execution_id: ExecutionId,
        tool_name: &str,
        args: &Value,
    ) -> Option<String> {
        let kept = KEPT_BY_A_PERSON
            .iter()
            .any(|family| tool_name.starts_with(*family));
        let saves = SAVED_DEFINITIONS.contains(&tool_name);
        let ends = ENDS_AN_EXECUTION.contains(&tool_name) || ENDS_A_RUN.contains(&tool_name);
        let ends_a_goal = tool_name == GOAL_CANCEL;
        if kept || saves || ends || ends_a_goal || tool_name == EXECUTION_FILE {
            let why = match self.origin_of_call(scope, execution_id).await {
                Ok(origin) => match origin.unlanded() {
                    Some(Unlanded::Lane) | None => None,
                    Some(held) => {
                        let shadow = matches!(held, Unlanded::Shadow);
                        let says = |proposed: &'static str, shadows: &'static str| {
                            Some(if shadow { shadows } else { proposed })
                        };
                        if kept {
                            says(PROPOSED_RUN_USES_NONE, SHADOW_RUN_USES_NONE)
                        } else if saves {
                            says(PROPOSED_RUN_SAVES_NONE, SHADOW_RUN_SAVES_NONE)
                        } else if ends_a_goal {
                            says(PROPOSED_RUN_ENDS_NO_GOAL, SHADOW_RUN_ENDS_NO_GOAL)
                        } else if ends {
                            let own = self
                                .names_what_its_run_started(scope, execution_id, tool_name, args)
                                .await;
                            if own {
                                None
                            } else {
                                says(PROPOSED_RUN_ENDS_ITS_OWN, SHADOW_RUN_ENDS_ITS_OWN)
                            }
                        } else if self.names_its_own_run(scope, execution_id, args).await {
                            None
                        } else {
                            says(PROPOSED_RUN_READS_ITS_OWN, SHADOW_RUN_READS_ITS_OWN)
                        }
                    }
                },
                Err(e) => {
                    tracing::error!(execution_id = %execution_id, tool = tool_name, error = %e, "the run a call comes from could not be read");
                    Some(RUN_UNREADABLE)
                }
            };
            if let Some(why) = why {
                return Some(format!("{tool_name} is refused: {why}"));
            }
        }
        self.unlanded_run_refusal(scope, execution_id, tool_name, args)
            .await
    }

    /// The person whose kept files a call of [`EXECUTION_FILE`] may read:
    /// `caller`, and nobody for an agent of a proposed or a shadow run, or of
    /// one that cannot be read. Such an agent reads what its run made in the
    /// run's own volume.
    pub(in crate::application::tool_invocation_service) async fn reader_of_kept_files<'a>(
        &self,
        scope: &TenantScope,
        execution_id: ExecutionId,
        caller: Option<&'a UserIdentity>,
    ) -> Option<&'a str> {
        let caller = caller?;
        match self.origin_of_call(scope, execution_id).await {
            Ok(origin) => match origin.unlanded() {
                Some(Unlanded::Proposed | Unlanded::Shadow) => None,
                Some(Unlanded::Lane) | None => Some(caller.sub.as_str()),
            },
            Err(e) => {
                tracing::error!(execution_id = %execution_id, tool = EXECUTION_FILE, error = %e, "the run a call comes from could not be read");
                None
            }
        }
    }

    /// Whether a call of [`EXECUTION_FILE`] made as `execution_id` names an
    /// execution or a volume of the run it is in, or was started from. One
    /// that is not on record, or cannot be read, could be anybody's. A call
    /// that names neither is left to the tool, which says what is missing.
    async fn names_its_own_run(
        &self,
        scope: &TenantScope,
        execution_id: ExecutionId,
        args: &Value,
    ) -> bool {
        let named = |key: &str| args.get(key).filter(|value| !value.is_null());
        let (volume, execution) = (named("volume_id"), named("execution_id"));
        let Some(id) = volume.or(execution) else {
            return true;
        };
        let Some(id) = id.as_str().and_then(|id| Uuid::parse_str(id).ok()) else {
            return false;
        };
        let Ok(tenant) = Self::enforce_tenant_arg(&mut args.clone(), scope) else {
            return false;
        };
        let runs = async {
            let theirs = if volume.is_some() {
                self.run_of_volume(&tenant, VolumeId(id)).await?
            } else {
                self.run_it_belongs_to(&tenant, ExecutionId(id)).await?
            };
            let own = self
                .run_it_belongs_to(&scope.authenticated_tenant, execution_id)
                .await?;
            anyhow::Ok((own, theirs))
        };
        match runs.await {
            Ok((Some(own), Some(theirs))) => own == theirs,
            Ok(_) => false,
            Err(e) => {
                tracing::error!(execution_id = %execution_id, tool = EXECUTION_FILE, error = %e, "whose file a call names could not be read");
                false
            }
        }
    }

    /// Whether a call that cancels, answers, archives or removes names what the run it
    /// is made in, or was started from, started itself: an execution of that
    /// run or one that was started from it, or a workflow run that was started
    /// from it. One that is not on record, or cannot be read, could be
    /// anybody's. A call that names nothing is left to the tool, which says
    /// what is missing.
    async fn names_what_its_run_started(
        &self,
        scope: &TenantScope,
        execution_id: ExecutionId,
        tool_name: &str,
        args: &Value,
    ) -> bool {
        let Some(id) = args.get("execution_id").filter(|id| !id.is_null()) else {
            return true;
        };
        let Some(id) = id.as_str().and_then(|id| Uuid::parse_str(id).ok()) else {
            return false;
        };
        let Ok(tenant) = Self::enforce_tenant_arg(&mut args.clone(), scope) else {
            return false;
        };
        let runs = async {
            let theirs = if ENDS_A_RUN.contains(&tool_name) {
                self.starter_of(&tenant, id).await?
            } else {
                self.run_it_belongs_to(&tenant, ExecutionId(id)).await?
            };
            let own = self
                .run_it_belongs_to(&scope.authenticated_tenant, execution_id)
                .await?;
            anyhow::Ok((own, theirs))
        };
        match runs.await {
            Ok((Some(own), Some(theirs))) => own == theirs,
            Ok(_) => false,
            Err(e) => {
                tracing::error!(execution_id = %execution_id, tool = tool_name, error = %e, "what a call would end could not be read");
                false
            }
        }
    }

    /// The run that the workflow run `run` says it was started from; `None`
    /// for one that says none, another tenant's and one that is not on record.
    async fn starter_of(&self, tenant: &TenantId, run: Uuid) -> anyhow::Result<Option<Uuid>> {
        let Some(runs) = &self.workflow_execution_repo else {
            return Ok(None);
        };
        let Some(found) = runs.find_by_id_for_tenant(tenant, ExecutionId(run)).await? else {
            return Ok(None);
        };
        let started_from = found
            .input
            .get(STARTED_FROM_INPUT_KEY)
            .and_then(|mark| mark.get("run")?.as_str())
            .and_then(|run| Uuid::parse_str(run).ok());
        Ok(started_from)
    }

    /// What the run that owns `volume` belongs to; `None` for a volume that a
    /// person keeps, another tenant's and one that is not on record.
    async fn run_of_volume(
        &self,
        tenant: &TenantId,
        volume: VolumeId,
    ) -> anyhow::Result<Option<Uuid>> {
        let Some(files) = &self.file_operations_service else {
            return Ok(None);
        };
        match files.owner_of_volume(&volume, tenant).await? {
            Some(VolumeOwnership::Execution { execution_id }) => {
                self.run_it_belongs_to(tenant, execution_id).await
            }
            Some(VolumeOwnership::WorkflowExecution {
                workflow_execution_id,
            }) => Ok(Some(workflow_execution_id)),
            Some(VolumeOwnership::Persistent { .. }) | None => Ok(None),
        }
    }

    /// The run `execution_id` belongs to: the workflow run it is in, else the
    /// one its mark says it was started from, else the topmost execution above
    /// it. `None` for one that is not on record; one above it that is not is an
    /// error.
    async fn run_it_belongs_to(
        &self,
        tenant: &TenantId,
        execution_id: ExecutionId,
    ) -> anyhow::Result<Option<Uuid>> {
        if let Some((_, run)) = self.run_of_call(tenant, execution_id).await? {
            return Ok(Some(run));
        }
        // `run_of_call` came to the end of this way before.
        let (mut at, mut topmost) = (execution_id, None);
        loop {
            let execution = match self.execution_service.get_execution_unscoped(at).await {
                Ok(execution) => execution,
                Err(e) => match e.downcast_ref::<RepositoryError>() {
                    Some(RepositoryError::NotFound(_)) | None if topmost.is_none() => {
                        return Ok(None)
                    }
                    _ => return Err(e),
                },
            };
            let started_from = execution
                .input
                .input
                .get(STARTED_FROM_INPUT_KEY)
                .and_then(|mark| mark.get("run")?.as_str())
                .and_then(|run| Uuid::parse_str(run).ok());
            if started_from.is_some() {
                return Ok(started_from);
            }
            topmost = Some(at.0);
            match execution.hierarchy.parent_execution_id {
                Some(parent) => at = parent,
                None => return Ok(topmost),
            }
        }
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What an agent of a run whose files have not landed is refused (Carbon Forge
//! ADR-0217 D2.4 and its Update of 2026-12-23, ADR-0229 D1.3).
//!
//! A step of such a run is held to these rules by its own checks
//! (`host_states.rs`). An agent of the run calls the same tools itself, so its
//! calls are held to them here, before anyone is asked and again when a person
//! has said yes.

use super::context_args::put_started_from;
use super::ToolInvocationService;
use crate::application::host_state_service::HostStateError;
use crate::domain::execution::{ExecutionId, STARTED_FROM_INPUT_KEY};
use crate::domain::execution_token::CARBON_PIPELINE_INPUT_KEY;
use crate::domain::iam::TenantScope;
use crate::domain::proposed_run::{carries_lane_code, is_proposed};
use crate::domain::repository::RepositoryError;
use crate::domain::run_tree::TREES_INPUT_KEY;
use crate::domain::seal_session::SealSessionError;
use crate::domain::tenant::TenantId;
use crate::domain::volume::VolumeId;
use crate::domain::workflow::WorkflowExecution;
use crate::domain::workload_identity_exchange::WorkloadInitiator;
use serde_json::{json, Value};

mod held_runs;

/// The tools that keep the workspace's states or act on its hosts.
const FAMILIES: [&str; 3] = ["aegis.host_state.", "aegis.provider_state.", "aegis.edge."];

/// The endings of those that only read what AEGIS keeps.
const READS: [&str; 3] = [".get", ".list", ".validate"];

/// The tools that open the volumes a person keeps, and no other volume.
const KEPT_VOLUMES: [&str; 3] = ["aegis.file.", "aegis.volume.", "aegis.attachment.read"];

/// The tool that reads a file of a run, or of the volume its call names.
const EXECUTION_FILE: &str = "aegis.execution.file";

const PROPOSED_RUN_OPENS_ITS_OWN: &str =
    "this run is a proposed change, and such a run opens no volume that a person keeps. It works \
     on its own files";

const SHADOW_RUN_OPENS_ITS_OWN: &str =
    "this run shadows its tree's old CI, and such a run opens no volume that a person keeps. It \
     works on its own files";

const RUN_UNREADABLE: &str =
    "which run this call comes from could not be read, so whether its files have landed is not \
     known. The call was not made. Try again";

const PROPOSED_RUN: &str =
    "this run is a proposed change, and such a run changes no state and acts on no host";

const SHADOW_RUN: &str =
    "this run shadows its tree's old CI, and such a run changes no state and acts on no host";

const PROPOSED_RUN_HAS_NO_CONNECTION: &str =
    "this run is a proposed change, and such a run uses no connection of a person";

const SHADOW_RUN_HAS_NO_CONNECTION: &str =
    "this run shadows its tree's old CI, and such a run uses no connection of a person";

const LANE_RUN_USES_NO_SECRET: &str =
    "this run is not known to run landed files, and such a run is given no secret: the host state \
     names one. Land the lane, then run it from the trunk or a cut";

const STATE_UNREADABLE: &str =
    "the host state could not be read, so whether it names a secret is not known";

/// The calls whose card says when their run is a lane's.
const CARDS_THAT_SAY: [&str; 4] = [
    "aegis.edge.daemon.release",
    "aegis.edge.fleet.invoke",
    "aegis.host_state.apply",
    "aegis.provider_state.apply",
];

/// The line of such a card.
const ASKED_FROM: &str = "asked_from";

/// How many characters of a lane's name a card shows.
const MAX_LANE_SHOWN: usize = 120;

/// Where the files of a run come from that have not landed, or do not count.
pub(super) enum Unlanded {
    Proposed,
    Shadow,
    Lane,
}

impl Unlanded {
    /// `None` for landed files. A lane's own version of a pipeline file makes
    /// a run proposed (ADR-0217 D2.4), which its token says too. What was
    /// started from a run is held as that run is, and as a lane's where it
    /// does not say how.
    fn of(input: &Value, workload: Option<&WorkloadInitiator>) -> Option<Self> {
        let held_as = input
            .get(STARTED_FROM_INPUT_KEY)
            .and_then(|mark| mark.get("as")?.as_str());
        // `is_proposed` counts the mark of a shadow run too, which is named
        // as what it is.
        if held_as == Some("shadow") {
            Some(Self::Shadow)
        } else if is_proposed(input)
            || workload.is_some_and(WorkloadInitiator::runs_a_lanes_own_file)
        {
            Some(Self::Proposed)
        } else if workload.is_some_and(WorkloadInitiator::shadows) {
            Some(Self::Shadow)
        } else if carries_lane_code(input, workload) {
            Some(Self::Lane)
        } else {
            None
        }
    }

    /// The same for a step of `run`.
    pub(super) fn of_run(run: &WorkflowExecution) -> Option<Self> {
        Self::of(&run.input, run.workload_initiator.as_ref())
    }
}

/// Write into `shown`, what the card of a step of `run` shows, that the run is
/// a lane's; nothing for any other. What the step wrote there is removed.
pub(super) fn say_lane_on_step_card(run: &WorkflowExecution, shown: &mut Value) {
    let Some(shown) = shown.as_object_mut() else {
        return;
    };
    shown.remove(ASKED_FROM);
    if let Some(Unlanded::Lane) = Unlanded::of_run(run) {
        let from = as_a_card_names(&run.input);
        shown.insert(ASKED_FROM.to_string(), Value::String(from));
    }
}

/// Why a step of `run` does not act on a host, change a state or register
/// anything by `tool_name`, the tool or the action it is; `None` when it may go
/// on.
pub(super) fn step_refusal(run: &WorkflowExecution, tool_name: &str) -> Option<String> {
    let why = match Unlanded::of_run(run)? {
        Unlanded::Proposed => PROPOSED_RUN,
        Unlanded::Shadow => SHADOW_RUN,
        Unlanded::Lane => return None,
    };
    Some(format!("{tool_name} is refused: {why}"))
}

/// Why a step of `run` does not call `tool_name`, a tool of a server that is
/// reached with a person's connection; `None` when it may go on.
pub(super) fn connection_refusal(run: &WorkflowExecution, tool_name: &str) -> Option<String> {
    let why = match Unlanded::of_run(run)? {
        Unlanded::Proposed => PROPOSED_RUN_HAS_NO_CONNECTION,
        Unlanded::Shadow => SHADOW_RUN_HAS_NO_CONNECTION,
        Unlanded::Lane => return None,
    };
    Some(format!("{tool_name} is refused: {why}"))
}

/// What says where the files behind a call come from.
struct Origin {
    /// The input of the run the call is in. For a call in no run, only the
    /// mark its agent was started with ([`STARTED_FROM_INPUT_KEY`]), or null.
    input: Value,
    workload: Option<WorkloadInitiator>,
    run: Option<uuid::Uuid>,
}

impl Origin {
    fn unlanded(&self) -> Option<Unlanded> {
        Unlanded::of(&self.input, self.workload.as_ref())
    }

    /// The mark of what the call starts; `None` for a call of landed files.
    fn mark(&self) -> Option<Value> {
        let held_as = match self.unlanded()? {
            Unlanded::Proposed => "proposed",
            Unlanded::Shadow => "shadow",
            Unlanded::Lane => "lane",
        };
        let run = match self.run {
            Some(run) => json!(run.to_string()),
            None => self.input[STARTED_FROM_INPUT_KEY]["run"].clone(),
        };
        Some(json!({ "as": held_as, "run": run, "lane": lane_named(&self.input) }))
    }
}

/// The lane `input` names: its run's own, for its pipeline or for its files,
/// or the one it was started from.
fn lane_named(input: &Value) -> Option<&str> {
    let lane_of = |key: &str| input.get(key)?.get("lane")?.as_str();
    let of_its_files = || {
        let trees = input.get(TREES_INPUT_KEY)?.as_array()?;
        trees.iter().find_map(|tree| tree.get("lane")?.as_str())
    };
    lane_of(CARBON_PIPELINE_INPUT_KEY)
        .or_else(of_its_files)
        .or_else(|| lane_of(STARTED_FROM_INPUT_KEY))
}

/// The run on a lane, as a card names it. The lane's name is its author's
/// text, so it stands in quotes and is cut.
fn as_a_card_names(input: &Value) -> String {
    match lane_named(input) {
        Some(lane) => {
            let lane: String = lane.chars().take(MAX_LANE_SHOWN).collect();
            format!("the lane {lane:?}, whose files nobody has reviewed")
        }
        None => "a run that is not known to run landed files".to_string(),
    }
}

/// Whether where a call of `tool_name` comes from is asked at all.
fn is_held(tool_name: &str) -> bool {
    FAMILIES.iter().any(|family| tool_name.starts_with(*family))
        && !READS.iter().any(|read| tool_name.ends_with(*read))
}

/// The volume that a call of [`EXECUTION_FILE`] names, if it names one.
fn volume_named<'a>(tool_name: &str, args: &'a Value) -> Option<&'a Value> {
    if tool_name != EXECUTION_FILE {
        return None;
    }
    args.get("volume_id").filter(|volume| !volume.is_null())
}

/// Whether a call of `tool_name` with `args` may open a volume that a person
/// keeps.
fn may_open_a_kept_volume(tool_name: &str, args: &Value) -> bool {
    KEPT_VOLUMES.iter().any(|tool| tool_name.starts_with(*tool))
        || volume_named(tool_name, args).is_some()
}

impl ToolInvocationService {
    /// Why a call of `tool_name` made as `execution_id` is refused because of
    /// where its run's files come from, or `None` when it may go on. A run
    /// that cannot be read is refused too: it could be any of them.
    pub(super) async fn unlanded_run_refusal(
        &self,
        scope: &TenantScope,
        execution_id: ExecutionId,
        tool_name: &str,
        args: &Value,
    ) -> Option<String> {
        let opens_a_volume = may_open_a_kept_volume(tool_name, args);
        if !opens_a_volume && !is_held(tool_name) {
            return None;
        }
        let why = match self.origin_of_call(scope, execution_id).await {
            Ok(origin) => match origin.unlanded()? {
                Unlanded::Proposed | Unlanded::Shadow
                    if opens_a_volume && self.names_a_runs_volume(scope, tool_name, args).await =>
                {
                    return None;
                }
                Unlanded::Proposed if opens_a_volume => PROPOSED_RUN_OPENS_ITS_OWN,
                Unlanded::Shadow if opens_a_volume => SHADOW_RUN_OPENS_ITS_OWN,
                Unlanded::Proposed => PROPOSED_RUN,
                Unlanded::Shadow => SHADOW_RUN,
                Unlanded::Lane => self.lane_run_refusal(scope, tool_name, args).await?,
            },
            Err(e) => {
                tracing::error!(execution_id = %execution_id, tool = tool_name, error = %e, "the run a call comes from could not be read");
                RUN_UNREADABLE
            }
        };
        Some(format!("{tool_name} is refused: {why}"))
    }

    /// Write into `args`, which the call's card shows, that its run is a
    /// lane's; nothing for any other. What the caller wrote there is removed.
    pub(super) async fn show_lane_on_card(
        &self,
        scope: &TenantScope,
        execution_id: ExecutionId,
        tool_name: &str,
        args: &mut Value,
    ) {
        if !CARDS_THAT_SAY.contains(&tool_name) {
            return;
        }
        let Some(shown) = args.as_object_mut() else {
            return;
        };
        shown.remove(ASKED_FROM);
        let from = match self.origin_of_call(scope, execution_id).await {
            Ok(origin) => match origin.unlanded() {
                Some(Unlanded::Lane) => as_a_card_names(&origin.input),
                _ => return,
            },
            Err(_) => "a run whose record could not be read".to_string(),
        };
        shown.insert(ASKED_FROM.to_string(), Value::String(from));
    }

    /// Write into the `args` of a call that starts something, or saves the
    /// input of a schedule, which run of files that have not landed it comes
    /// from; what the caller wrote there is removed. A call whose origin
    /// cannot be read is refused.
    pub(super) async fn say_started_from(
        &self,
        scope: &TenantScope,
        execution_id: ExecutionId,
        tool_name: &str,
        args: &mut Value,
    ) -> Result<(), SealSessionError> {
        let origin = self.origin_of_call(scope, execution_id).await;
        let origin = origin.map_err(|e| {
            tracing::error!(execution_id = %execution_id, tool = tool_name, error = %e, "the run a start comes from could not be read");
            SealSessionError::InvalidArguments(format!("{tool_name} is refused: {RUN_UNREADABLE}"))
        })?;
        let Some(args) = args.as_object_mut() else {
            return Ok(());
        };
        args.remove(STARTED_FROM_INPUT_KEY);
        let Some(mark) = origin.mark() else {
            return Ok(());
        };
        match tool_name {
            "aegis.schedule.create" => {
                let input = args.entry("input").or_insert(Value::Null);
                put_started_from(input, mark);
            }
            // An update carries it beside its fields, for the input the
            // schedule keeps when the call sends none.
            _ => {
                args.insert(STARTED_FROM_INPUT_KEY.to_string(), mark);
            }
        }
        Ok(())
    }

    /// What says where the files behind a call made as `execution_id` come
    /// from. A call in no run, as of an agent that an agent of a run started,
    /// has the workload it acts for and the mark it was started with; a
    /// person's has neither.
    async fn origin_of_call(
        &self,
        scope: &TenantScope,
        execution_id: ExecutionId,
    ) -> anyhow::Result<Origin> {
        let tenant = &scope.authenticated_tenant;
        if let Some(run) = self.run_behind(tenant, execution_id).await? {
            return Ok(Origin {
                input: run.input,
                workload: run.workload_initiator,
                run: Some(run.id.0),
            });
        }
        let mark = self.mark_of_start(execution_id).await?;
        Ok(Origin {
            input: mark.map_or(Value::Null, |mark| json!({ STARTED_FROM_INPUT_KEY: mark })),
            workload: scope.workload.clone(),
            run: None,
        })
    }

    /// The mark that `execution_id`, or an execution above it, was started
    /// with; `None` where none was, and for a person's own session, which has
    /// no record. An execution above it with no record is an error.
    async fn mark_of_start(&self, execution_id: ExecutionId) -> anyhow::Result<Option<Value>> {
        let mut at = Some(execution_id);
        // `run_of_call` came to the end of this way before.
        while let Some(id) = at {
            let execution = match self.execution_service.get_execution_unscoped(id).await {
                Ok(execution) => execution,
                Err(e) => match e.downcast_ref::<RepositoryError>() {
                    Some(RepositoryError::NotFound(_)) | None if id == execution_id => {
                        return Ok(None)
                    }
                    _ => return Err(e),
                },
            };
            if let Some(mark) = execution.input.input.get(STARTED_FROM_INPUT_KEY) {
                return Ok(Some(mark.clone()));
            }
            at = execution.hierarchy.parent_execution_id;
        }
        Ok(None)
    }

    /// The workflow run that a call made as `execution_id` comes from; `None`
    /// for a call that comes from none, as a person's.
    async fn run_behind(
        &self,
        tenant: &TenantId,
        execution_id: ExecutionId,
    ) -> anyhow::Result<Option<WorkflowExecution>> {
        let Some((tenant, run)) = self.run_of_call(tenant, execution_id).await? else {
            return Ok(None);
        };
        let Some(runs) = &self.workflow_execution_repo else {
            anyhow::bail!("this node keeps no workflow runs");
        };
        let id = ExecutionId(run);
        match runs.find_by_id_for_tenant(&tenant, id).await? {
            Some(found) => Ok(Some(found)),
            None => anyhow::bail!("workflow run {run} has no record"),
        }
    }

    /// Whether a call of [`EXECUTION_FILE`] names a volume that a run owns. One
    /// that cannot be read, or is not on record, could be a person's.
    async fn names_a_runs_volume(
        &self,
        scope: &TenantScope,
        tool_name: &str,
        args: &Value,
    ) -> bool {
        let (Some(volume), Some(files)) = (
            volume_named(tool_name, args)
                .and_then(Value::as_str)
                .and_then(|volume| uuid::Uuid::parse_str(volume).ok()),
            &self.file_operations_service,
        ) else {
            return false;
        };
        let Ok(tenant) = Self::enforce_tenant_arg(&mut args.clone(), scope) else {
            return false;
        };
        match files.is_a_runs_volume(&VolumeId(volume), &tenant).await {
            Ok(a_runs) => a_runs,
            Err(e) => {
                tracing::error!(tool = tool_name, error = %e, "whose volume a call names could not be read");
                false
            }
        }
    }

    /// Why a run on a lane may not make this call.
    async fn lane_run_refusal(
        &self,
        scope: &TenantScope,
        tool_name: &str,
        args: &Value,
    ) -> Option<&'static str> {
        if !matches!(
            tool_name,
            "aegis.host_state.plan" | "aegis.host_state.apply"
        ) {
            return None;
        }
        // A tenant the caller may not name and a missing name are refused by
        // the tool itself.
        let tenant = Self::enforce_tenant_arg(&mut args.clone(), scope).ok()?;
        let name = args.get("name").and_then(Value::as_str)?;
        let service = self.host_state_service.as_ref()?;
        match service.get(&tenant, name).await {
            Ok(state) if state.manifest.spec.secrets.is_empty() => None,
            Ok(_) => Some(LANE_RUN_USES_NO_SECRET),
            // The tool says that there is none of that name.
            Err(HostStateError::NotFound(_)) => None,
            Err(e) => {
                tracing::error!(tool = tool_name, error = %e, "the host state of a lane's call could not be read");
                Some(STATE_UNREADABLE)
            }
        }
    }
}

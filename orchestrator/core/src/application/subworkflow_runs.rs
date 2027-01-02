// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A Subworkflow state's child run (AEGIS ADR-065; aa ITEM-448)
//!
//! The worker starts the child itself, so the orchestrator first hears of it
//! by the parent's `SubworkflowTriggered`. The child is recorded then, before
//! the event is answered and so before the child starts. Everything it acts
//! by is copied from the parent's record: the tenant, the person or the
//! workload with the claims its token signed, the security context, and the
//! profile, contexts and lane that bound it. The event only names the child's
//! id and its workflow. The child counts against the limits on workflow runs
//! as a run that its person starts does (ADR-065, Update of 2027-01-01), and
//! like any start it is refused in a suspended workspace (ADR-073 §6).

use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::Utc;

use crate::application::execution::rate_limited_person;
use crate::application::start_workflow_execution::{RunCharges, StartCharge};
use crate::application::tenant_standing::is_suspended_now;
use crate::domain::deploy_environment::RunOrigin;
use crate::domain::execution::{
    ExecutionId, ExecutionStatus, ProfileChain, CONTEXTS_INPUT_KEY, CONVERSATION_INPUT_KEY,
    MAX_CHILD_RUNS, MAX_RECURSIVE_DEPTH, PROFILE_BOUNDS_INPUT_KEY, PROFILE_INPUT_KEY,
    RUN_NETWORK_INPUT_KEY, STARTED_FROM_INPUT_KEY,
};
use crate::domain::execution_token::CARBON_PIPELINE_INPUT_KEY;
use crate::domain::iam::UserIdentity;
use crate::domain::proposed_run::{carries_lane_code, lane_named, HeldRun};
use crate::domain::rate_limit::RateLimitExceeded;
use crate::domain::repository::{
    ArchivedTarget, ChildSaved, TenantRepository, WorkflowExecutionRepository, WorkflowRepository,
};
use crate::domain::tenancy::TENANT_SUSPENDED_MESSAGE;
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{
    Blackboard, InputChooser, Workflow, WorkflowExecution, WorkflowId, WorkflowScope,
    WorkflowStatus, INPUT_CHOOSER_UNKNOWN_BLACKBOARD_KEY,
};

/// What of the parent's input bounds its agent states, and so the child's.
/// Its repositories and trees are held for the parent alone.
const INHERITED_INPUT_KEYS: [&str; 4] = [
    CONTEXTS_INPUT_KEY,
    CONVERSATION_INPUT_KEY,
    PROFILE_INPUT_KEY,
    PROFILE_BOUNDS_INPUT_KEY,
];

/// Why a child run is not recorded. Asking again changes nothing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SubworkflowRefused(pub String);

fn refused(sentence: impl Into<String>) -> anyhow::Error {
    SubworkflowRefused(sentence.into()).into()
}

/// Records the child runs of Subworkflow states.
pub struct SubworkflowRuns {
    executions: Arc<dyn WorkflowExecutionRepository>,
    workflows: Arc<dyn WorkflowRepository>,
}

impl SubworkflowRuns {
    pub fn new(
        executions: Arc<dyn WorkflowExecutionRepository>,
        workflows: Arc<dyn WorkflowRepository>,
    ) -> Self {
        Self {
            executions,
            workflows,
        }
    }

    /// Record `child`, the run of `workflow_id` that `parent` starts. Does
    /// nothing when it is recorded as that already; [`SubworkflowRefused`]
    /// when the parent may not start it, or its limit on runs is used up.
    /// The child is charged through `charges` once it may start, and costs
    /// nothing when it is not recorded; without `charges` nothing is counted.
    /// Its workspace's status is read in `tenants`; without them, as on a node
    /// with no database, no workspace is suspended.
    pub async fn record(
        &self,
        parent: ExecutionId,
        child: ExecutionId,
        workflow_id: WorkflowId,
        charges: Option<&RunCharges>,
        tenants: Option<&dyn TenantRepository>,
    ) -> Result<()> {
        let tenant = self
            .owner(parent)
            .await?
            .ok_or_else(|| refused(format!("No run {parent} is recorded.")))?;
        let parent = self.run(&tenant, parent).await?;

        if self
            .is_recorded(&tenant, parent.id, child, workflow_id)
            .await?
        {
            return Ok(());
        }

        if matches!(
            parent.status,
            ExecutionStatus::Completed | ExecutionStatus::Failed | ExecutionStatus::Cancelled
        ) {
            return Err(refused("A run that has ended starts no sub-workflow."));
        }
        if let Some(tenants) = tenants {
            let suspended = is_suspended_now(tenants, &tenant).await.context(
                "The workspace's status could not be read, so the sub-workflow was not started",
            )?;
            if suspended {
                return Err(refused(TENANT_SUSPENDED_MESSAGE));
            }
        }
        // Such a run is checked against its own workflow only (Carbon Forge
        // ADR-0217 D2.4).
        match HeldRun::of(&parent.input, parent.workload_initiator.as_ref()) {
            Some(HeldRun::Proposed) => {
                return Err(refused("A proposed run starts no sub-workflow."));
            }
            Some(HeldRun::Shadow) => {
                return Err(refused("A shadow run starts no sub-workflow."));
            }
            None => {}
        }
        // Nothing holds a child's containers to the parent's network, so a
        // narrowed run starts none, as its agents start no run (AEGIS
        // ADR-169, Update of 2026-12-23).
        if parent.input.get(RUN_NETWORK_INPUT_KEY).is_some() {
            return Err(refused(
                "A run narrowed by the `network` it was started with starts no sub-workflow.",
            ));
        }
        let first = self.first_run(&tenant, &parent).await?;
        let workflow = self.startable(&tenant, workflow_id).await?;

        let parent_id = parent.id;
        let run = child_of(parent, child, &workflow)?;
        let mut charge = match charges {
            Some(charges) => charges
                .charge(
                    &tenant,
                    &workflow_id.to_string(),
                    person_of(&run, &tenant).as_ref(),
                )
                .await
                .map_err(over_the_limit)?,
            None => StartCharge::default(),
        };
        let saved = self
            .executions
            .save_child_for_tenant(&tenant, first, &run, MAX_CHILD_RUNS)
            .await
            .context("Failed to record the sub-workflow's run");
        if matches!(saved, Ok(ChildSaved::Saved)) {
            charge.keep();
        }
        charge.settle().await;
        match saved? {
            ChildSaved::Saved => {
                metrics::gauge!("aegis_workflow_executions_active").increment(1.0);
                Ok(())
            }
            ChildSaved::LimitReached => Err(refused(format!(
                "A run you start may start at most {MAX_CHILD_RUNS} sub-workflow runs, on all \
                 levels together, and this one has started as many. Runs that have ended count too."
            ))),
            // Told of twice at the same moment.
            ChildSaved::AlreadyThere => {
                let ours = self
                    .is_recorded(&tenant, parent_id, child, workflow_id)
                    .await?;
                anyhow::ensure!(ours, "The sub-workflow's run is gone again");
                Ok(())
            }
        }
    }

    /// Whether `child` is recorded, as the run of `workflow_id` that `parent`
    /// started. Refused when the id is any other run's.
    async fn is_recorded(
        &self,
        tenant: &TenantId,
        parent: ExecutionId,
        child: ExecutionId,
        workflow_id: WorkflowId,
    ) -> Result<bool> {
        let Some(owner) = self.owner(child).await? else {
            return Ok(false);
        };
        if owner == *tenant {
            let recorded = self.run(tenant, child).await?;
            if recorded.parent_execution_id == Some(parent) && recorded.workflow_id == workflow_id {
                return Ok(true);
            }
        }
        Err(refused(format!("The id {child} is another run's.")))
    }

    async fn owner(&self, run: ExecutionId) -> Result<Option<TenantId>> {
        self.executions
            .find_tenant_id_by_execution(run)
            .await
            .context("Failed to resolve a run's tenant")
    }

    async fn run(&self, tenant: &TenantId, id: ExecutionId) -> Result<WorkflowExecution> {
        self.executions
            .find_by_id_for_tenant(tenant, id)
            .await
            .context("Failed to load a run")?
            .ok_or_else(|| refused(format!("No run {id} is recorded.")))
    }

    /// The run at the top of `parent`'s tree, which nothing else started, found
    /// along the recorded parents. Refused when a child of `parent` would nest
    /// deeper than [`MAX_RECURSIVE_DEPTH`].
    async fn first_run(
        &self,
        tenant: &TenantId,
        parent: &WorkflowExecution,
    ) -> Result<ExecutionId> {
        let mut depth = 1;
        let mut first = parent.id;
        let mut above = parent.parent_execution_id;
        while let Some(id) = above {
            depth += 1;
            if depth > MAX_RECURSIVE_DEPTH {
                return Err(refused(format!(
                    "Sub-workflows run at most {MAX_RECURSIVE_DEPTH} deep, and this one would \
                     run deeper."
                )));
            }
            first = id;
            above = self.run(tenant, id).await?.parent_execution_id;
        }
        Ok(first)
    }

    /// The workflow `id` names for `tenant`, its own or a built-in, unless it
    /// is archived (AEGIS ADR-148, A10).
    async fn startable(&self, tenant: &TenantId, id: WorkflowId) -> Result<Workflow> {
        let workflow = self
            .workflows
            .find_by_id_visible(tenant, id)
            .await
            .context("Failed to query workflow repository")?
            .filter(|w| w.tenant_id == *tenant || w.scope == WorkflowScope::Global)
            .ok_or_else(|| refused(format!("There is no workflow {id} to run.")))?;
        if workflow.status == WorkflowStatus::Archived {
            let active = self
                .workflows
                .resolve_by_name(tenant, &workflow.metadata.name)
                .await
                .context("Failed to query workflow repository")?
                .and_then(|w| w.metadata.version.clone());
            return Err(refused(
                ArchivedTarget::workflow(&workflow, active).to_string(),
            ));
        }
        Ok(workflow)
    }
}

/// Whom `run` is charged to beside its workspace, as they are on its record;
/// nobody when no person and no workload started it.
fn person_of(run: &WorkflowExecution, tenant: &TenantId) -> Option<UserIdentity> {
    let mut person = rate_limited_person(None, run.initiating_user_sub.as_deref(), tenant)?;
    if let Some(kind) = &run.initiating_identity_kind {
        person.identity_kind = kind.clone();
    }
    Some(person)
}

/// A limit that is used up refuses the child for good, and its state takes
/// that. One that could not be counted does not: the worker asks again.
fn over_the_limit(error: anyhow::Error) -> anyhow::Error {
    match error.downcast::<RateLimitExceeded>() {
        Ok(limit) => refused(format!(
            "{limit} A run that another run starts counts as a run of its own."
        )),
        Err(error) => error,
    }
}

/// The run `id` of `workflow` as `parent`'s child. Whatever it does not set
/// anew is the parent's, so a limit a run's record gains later is the child's
/// as well.
fn child_of(
    parent: WorkflowExecution,
    id: ExecutionId,
    workflow: &Workflow,
) -> Result<WorkflowExecution> {
    let mut input = serde_json::Value::Object(
        INHERITED_INPUT_KEYS
            .into_iter()
            .filter_map(|key| Some((key.to_string(), parent.input.get(key)?.clone())))
            .collect(),
    );
    ProfileChain::from_input(&input)
        .map_err(refused)?
        .narrowed_by(workflow.spec.profile)
        .write_into(&mut input);
    // Naming a lane only narrows a run, so the child names its parent's. The
    // rest of `carbon_pipeline` is the parent's own dispatch; where the
    // child's files come from is the signed claims' to say.
    if let RunOrigin::Lane(lane) = RunOrigin::of_input(&parent.input) {
        input[CARBON_PIPELINE_INPUT_KEY] = serde_json::json!({ "lane": lane });
    }
    // The child has no files of its own to say it by. A parent that is held
    // closer than a lane's run started no child.
    if carries_lane_code(&parent.input, parent.workload_initiator.as_ref()) {
        input[STARTED_FROM_INPUT_KEY] = serde_json::json!({
            "as": "lane",
            "run": parent.id.to_string(),
            "lane": lane_named(&parent.input),
        });
    }
    let mut blackboard = Blackboard::new();
    // The parent's steps chose what the child is given, so the child says no
    // more of who chose it than the parent does (AEGIS ADR-164, zaru Q-127).
    if parent.input_chooser() == InputChooser::Unknown {
        blackboard.set(
            INPUT_CHOOSER_UNKNOWN_BLACKBOARD_KEY,
            serde_json::Value::Bool(true),
        );
    }
    let now = Utc::now();
    Ok(WorkflowExecution {
        id,
        parent_execution_id: Some(parent.id),
        workflow_id: workflow.id,
        status: ExecutionStatus::Running,
        current_state: workflow.spec.initial_state.clone(),
        running_states: Vec::new(),
        blackboard,
        input,
        state_outputs: Default::default(),
        final_output: None,
        started_at: now,
        last_transition_at: now,
        // No envelope started it.
        seal_attestation: None,
        // The parent's, without the leave to store what the parent was started
        // to generate (aa ITEM-417).
        key_scopes: crate::domain::api_scope::without_marks(parent.key_scopes),
        ..parent
    })
}

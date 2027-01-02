// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A state's deploy environment (Carbon Forge ADR-0217 D3.9)
//!
//! A workflow state that names an `environment` runs only once its run has
//! entered it. The run's worker asks [`EnvironmentGate::enter`] before the
//! state starts, and again after each wait it is answered with: for a
//! reviewer, for the wait timer, or for another of the run's states that is
//! raising the review card. The steps that read secrets, and the host
//! actions, ask [`StateEnvironments::admitted`] themselves, so no state runs
//! one on the worker's word.
//!
//! The environment a state names is read from the run's own workflow
//! version, never from the worker. A proposed run, a run no workload
//! started, and a run whose workload's token does not say it may have a
//! deploy environment, are refused first, before the environment is read
//! (Carbon Forge ADR-0217 D2.4 and D3.9, ADR-0229 D1.3; aa ITEM-299).
//!
//! The review card is the approval gate's (AEGIS ADR-126), raised as
//! [`ENVIRONMENT_ENTER_TOOL`]: the workspace's approvers see it, one of the
//! environment's reviewers answers it, and no standing choice does.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::application::tool_approval_service::{GateOutcome, GatedCall, ToolApprovalService};
use crate::domain::deploy_environment::{
    scope_refusal, EntryStatus, EnvironmentEntry, EnvironmentRecord, EnvironmentRepository,
    RunOrigin, DIRECT_RUN_HAS_NO_ENVIRONMENT, LANE_RUN_HAS_NO_ENVIRONMENT,
    PROPOSED_RUN_HAS_NO_ENVIRONMENT, RUN_HAS_NO_DEPLOY_ENVIRONMENT,
};
use crate::domain::execution::ExecutionId;
use crate::domain::repository::{WorkflowExecutionRepository, WorkflowRepository};
use crate::domain::tenant::TenantId;
use crate::domain::tool_approval::{
    ApprovalContract, ToolApprovalId, ToolApprovalStatus, ENVIRONMENT_ENTER_TOOL,
};
use crate::domain::workflow::{
    hours_and_minutes, StateName, Workflow, WorkflowExecution, DEFAULT_RUN_TIMEOUT,
    ENVIRONMENT_REVIEW_WAIT,
};
use crate::domain::workload_identity::RegistryStatus;

/// What the review card shows, in this order.
const CARD_SUMMARY: [&str; 11] = [
    "environment",
    "workflow",
    "version",
    "state",
    "starter",
    "deploys_from",
    "revision_id",
    "run",
    "ready_at",
    "reviewers",
    "prevent_self_review",
];

/// Where a state stands at its environment.
#[derive(Debug, Clone, PartialEq)]
pub enum EnvironmentStep {
    /// The state names no environment.
    NotNamed,
    /// The run is in it: the state runs.
    Entered {
        environment: String,
        reviewed_by: Option<String>,
    },
    /// A reviewer has not answered the card `approval_id`.
    AwaitingReview { approval_id: String },
    /// Another of the run's states is raising the card.
    RaisingCard,
    /// The wait timer ends at this time.
    WaitUntil(DateTime<Utc>),
    /// The state does not run, and why.
    Refused(String),
}

/// What the orchestrator asks of a state's environment as it runs it.
#[async_trait]
pub trait StateEnvironments: Send + Sync {
    /// The environment `state` of `run` names and its run has entered, or
    /// `None` when it names none. `Err` is the refusal of a state whose run
    /// has not entered it, or whose run cannot be read.
    async fn admitted(
        &self,
        tenant: &TenantId,
        run: Uuid,
        state: &str,
    ) -> Result<Option<String>, String>;

    /// Refuse a step that reads one of `paths`, secret paths of `tenant`,
    /// that is scoped to an environment other than `entered`.
    async fn check_scopes(
        &self,
        tenant: &TenantId,
        entered: Option<&str>,
        paths: &[String],
    ) -> Result<(), String>;

    /// Refuse the secret path `path` to `run`, for a read that knows its run
    /// and not its state (the network layer's injection), when it is scoped
    /// to environments none of which `run` has entered.
    async fn check_run_scope(&self, tenant: &TenantId, run: Uuid, path: &str)
        -> Result<(), String>;
}

/// The gate over the tenant's environments and the runs' records.
pub struct EnvironmentGate {
    environments: Arc<dyn EnvironmentRepository>,
    executions: Arc<dyn WorkflowExecutionRepository>,
    workflows: Arc<dyn WorkflowRepository>,
    approvals: Arc<ToolApprovalService>,
}

fn unread(what: &str, e: impl std::fmt::Display) -> String {
    tracing::warn!(error = %e, what, "a state's environment could not be read");
    format!("{what} could not be read, so the state was not run")
}

/// Why `execution` is given no environment, or `None` when it may be.
fn run_refusal(execution: &WorkflowExecution) -> Option<&'static str> {
    if crate::domain::proposed_run::is_proposed(&execution.input) {
        return Some(PROPOSED_RUN_HAS_NO_ENVIRONMENT);
    }
    if crate::domain::proposed_run::carries_lane_code(
        &execution.input,
        execution.workload_initiator.as_ref(),
    ) {
        return Some(LANE_RUN_HAS_NO_ENVIRONMENT);
    }
    let Some(workload) = &execution.workload_initiator else {
        return Some(DIRECT_RUN_HAS_NO_ENVIRONMENT);
    };
    (!workload.deploy_environment()).then_some(RUN_HAS_NO_DEPLOY_ENVIRONMENT)
}

/// Why a run arriving at `environment` is refused it, when what it would wait
/// for is longer than the time it has left (AEGIS ADR-015, "a run is not ended
/// while it waits to enter a deploy environment", item 3). `run_ends_at` is
/// the end its worker holds it to; without one it is counted from when the
/// run was started, its wait for a concurrency group included.
fn outlasting_wait(
    execution: &WorkflowExecution,
    workflow: &Workflow,
    environment: &EnvironmentRecord,
    state: &str,
    run_ends_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<String> {
    let review = if environment.spec.reviewers.is_empty() {
        Duration::ZERO
    } else {
        ENVIRONMENT_REVIEW_WAIT
    };
    let timer = Duration::from_secs(u64::from(environment.spec.wait_minutes) * 60);
    let wait = review.max(timer);
    let ends_at = match run_ends_at {
        Some(at) => at,
        // A timeout past the last date there is bounds nothing.
        None => execution.started_at.checked_add_signed(
            chrono::Duration::from_std(workflow.spec.timeout.unwrap_or(DEFAULT_RUN_TIMEOUT))
                .ok()?,
        )?,
    };
    let left = (ends_at - now).to_std().unwrap_or_default();
    (wait > left).then(|| {
        format!(
            "state {state} would wait up to {} to enter deploy environment {}, and this run has {} left; set spec.timeout to cover it",
            hours_and_minutes(wait),
            environment.spec.name,
            hours_and_minutes(left)
        )
    })
}

impl EnvironmentGate {
    pub fn new(
        environments: Arc<dyn EnvironmentRepository>,
        executions: Arc<dyn WorkflowExecutionRepository>,
        workflows: Arc<dyn WorkflowRepository>,
        approvals: Arc<ToolApprovalService>,
    ) -> Self {
        Self {
            environments,
            executions,
            workflows,
            approvals,
        }
    }

    /// The run, its workflow and the environment `state` names in it;
    /// `None` when it names none.
    async fn named(
        &self,
        tenant: &TenantId,
        run: Uuid,
        state: &str,
    ) -> Result<Option<(WorkflowExecution, Workflow, String)>, String> {
        let execution = self
            .executions
            .find_by_id_for_tenant(tenant, ExecutionId(run))
            .await
            .map_err(|e| unread("the state's run", e))?
            .ok_or_else(|| format!("no workflow run {run}"))?;
        let workflow = self
            .workflows
            .find_by_id_visible(tenant, execution.workflow_id)
            .await
            .map_err(|e| unread("the run's workflow", e))?
            .ok_or_else(|| {
                "the run's workflow was not found, so its state was not run".to_string()
            })?;
        let environment = StateName::new(state)
            .ok()
            .and_then(|name| workflow.spec.states.get(&name))
            .ok_or_else(|| format!("the run's workflow has no state {state:?}"))?
            .environment
            .clone();
        Ok(environment.map(|environment| (execution, workflow, environment)))
    }

    /// Ask to enter the environment `state` of `run` names. Every call
    /// answers at once with where the run stands; the caller waits and asks
    /// again. `run_ends_at` is when the run's own timeout ends it, as its
    /// worker counts it.
    pub async fn enter(
        &self,
        tenant: &TenantId,
        run: Uuid,
        state: &str,
        run_ends_at: Option<DateTime<Utc>>,
    ) -> EnvironmentStep {
        match self.try_enter(tenant, run, state, run_ends_at).await {
            Ok(step) => step,
            Err(sentence) => EnvironmentStep::Refused(sentence),
        }
    }

    async fn try_enter(
        &self,
        tenant: &TenantId,
        run: Uuid,
        state: &str,
        run_ends_at: Option<DateTime<Utc>>,
    ) -> Result<EnvironmentStep, String> {
        let Some((execution, workflow, name)) = self.named(tenant, run, state).await? else {
            return Ok(EnvironmentStep::NotNamed);
        };
        if let Some(refusal) = run_refusal(&execution) {
            return Err(refusal.to_string());
        }
        let environment = self
            .environments
            .find(tenant, &name)
            .await
            .map_err(|e| unread("the environment", e))?
            .filter(|e| e.spec.status == RegistryStatus::Active)
            .ok_or_else(|| {
                format!(
                    "This workspace has no active environment {name:?}, so state {state:?} was not run."
                )
            })?;
        let origin = RunOrigin::of_input(&execution.input);
        if !environment.spec.admits(&origin) {
            return Err(format!(
                "The environment {name:?} is deployed to from {}, and this run is of {origin}, so state {state:?} was not run.",
                environment.spec.deploys_from.join(", ")
            ));
        }
        let unnamed = execution
            .workload_initiator
            .as_ref()
            .is_some_and(|workload| workload.hides_its_person());
        if environment.spec.prevent_self_review && unnamed {
            return Err(format!(
                "The environment {name:?} does not let the person who started a run review it, and this run was started by hand and does not name that person, so state {state:?} was not run."
            ));
        }
        let now = Utc::now();
        let arrived = self
            .environments
            .entry(tenant, run, &name)
            .await
            .map_err(|e| unread("the run's entry to its environment", e))?
            .is_some();
        if !arrived {
            if let Some(refusal) =
                outlasting_wait(&execution, &workflow, &environment, state, run_ends_at, now)
            {
                return Err(refusal);
            }
        }
        let (entry, raises_card) = self
            .environments
            .arrive(&EnvironmentEntry::arriving(&environment, run, state, now))
            .await
            .map_err(|e| unread("the run's entry to its environment", e))?;
        match entry.status {
            EntryStatus::Entered => return Ok(entered(entry)),
            EntryStatus::Refused => {
                return Err(format!(
                    "This run was refused the environment {name:?}, so state {state:?} was not run."
                ))
            }
            EntryStatus::Waiting => {}
        }
        // What the run waits for is what its reviewer was shown.
        if (entry.environment_id, entry.revision) != (environment.id, environment.revision) {
            self.settle(&entry, EntryStatus::Refused, None).await?;
            return Err(format!(
                "The environment {name:?} changed while this run waited for it, so state {state:?} was not run; start the run again."
            ));
        }
        let mut reviewed_by = None;
        if !environment.spec.reviewers.is_empty() {
            let Some(approval_id) = entry.approval_id else {
                if !raises_card {
                    return Ok(EnvironmentStep::RaisingCard);
                }
                return self
                    .raise_card(&execution, &workflow, &environment, &entry, &origin)
                    .await;
            };
            let person = execution.initiating_user_sub.as_deref().unwrap_or_default();
            let card = self
                .approvals
                .get_for_user(ToolApprovalId(approval_id), tenant, person)
                .await
                .map_err(|e| unread("the environment's review", e))?;
            match card.status {
                ToolApprovalStatus::Pending => {
                    return Ok(EnvironmentStep::AwaitingReview {
                        approval_id: approval_id.to_string(),
                    })
                }
                ToolApprovalStatus::ApprovedOnce => reviewed_by = card.decided_by,
                status => {
                    self.settle(&entry, EntryStatus::Refused, None).await?;
                    return Err(format!(
                        "The review of the environment {name:?} was {}, so state {state:?} was not run.",
                        status.as_str()
                    ));
                }
            }
        }
        if now < entry.ready_at {
            return Ok(EnvironmentStep::WaitUntil(entry.ready_at));
        }
        let settled = self
            .settle(&entry, EntryStatus::Entered, reviewed_by.as_deref())
            .await?;
        if settled.status != EntryStatus::Entered {
            return Err(format!(
                "This run was refused the environment {name:?}, so state {state:?} was not run."
            ));
        }
        tracing::info!(
            workflow_execution_id = %run,
            environment = %name,
            state = %state,
            "A run entered a deploy environment"
        );
        Ok(entered(settled))
    }

    async fn settle(
        &self,
        entry: &EnvironmentEntry,
        status: EntryStatus,
        reviewed_by: Option<&str>,
    ) -> Result<EnvironmentEntry, String> {
        self.environments
            .settle(
                &entry.tenant_id,
                entry.execution_id,
                &entry.environment,
                status,
                reviewed_by,
            )
            .await
            .map_err(|e| unread("the run's entry to its environment", e))?
            .ok_or_else(|| "the run's entry to its environment is gone".to_string())
    }

    /// Ask the environment's reviewers, once for the run.
    async fn raise_card(
        &self,
        execution: &WorkflowExecution,
        workflow: &Workflow,
        environment: &EnvironmentRecord,
        entry: &EnvironmentEntry,
        origin: &RunOrigin,
    ) -> Result<EnvironmentStep, String> {
        let pipeline = execution
            .input
            .get(crate::domain::execution_token::CARBON_PIPELINE_INPUT_KEY);
        let started_by = execution.started_by();
        let arguments = json!({
            "environment": environment.spec.name,
            "workflow": workflow.metadata.name,
            "version": workflow.metadata.version.clone().unwrap_or_default(),
            "state": entry.state_name,
            "starter": started_by.to_string(),
            "started_by": started_by,
            "deploys_from": origin.to_string(),
            "revision_id": pipeline.and_then(|p| p.get("revision_id")).cloned().unwrap_or(Value::Null),
            "run": entry.execution_id.to_string(),
            "ready_at": entry.ready_at.to_rfc3339(),
            "reviewers": environment.spec.reviewers,
            "prevent_self_review": environment.spec.prevent_self_review,
        });
        let outcome = self
            .approvals
            .gate(GatedCall {
                // The card's answer starts nothing.
                key_scopes: None,
                tenant_id: &entry.tenant_id,
                user_sub: execution.initiating_user_sub.as_deref(),
                execution_id: ExecutionId(entry.execution_id),
                agent_id: crate::domain::agent::AgentId(Uuid::nil()),
                tool_name: ENVIRONMENT_ENTER_TOOL,
                arguments: &arguments,
                security_context_name: &execution.security_context_name,
                conversation_id: None,
                profile_id: None,
                contexts: None,
                contract: ApprovalContract {
                    binding_argument: None,
                    version_argument: None,
                    approval_summary: Some(CARD_SUMMARY.map(str::to_string).to_vec()),
                },
                profile_bounds: &[],
                // No manifest and no standing choice answers a review.
                run_approval: None,
                workload: execution.workload_initiator.as_ref(),
            })
            .await
            .map_err(|e| e.to_string())?;
        let GateOutcome::Pending { result } = outcome else {
            return Err("the environment's review could not be asked for".to_string());
        };
        let approval_id = result
            .get("approval_id")
            .and_then(Value::as_str)
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or_else(|| "the approval gate answered no approval id".to_string())?;
        self.environments
            .card_raised(
                &entry.tenant_id,
                entry.execution_id,
                &entry.environment,
                approval_id,
            )
            .await
            .map_err(|e| unread("the environment's review", e))?;
        Ok(EnvironmentStep::AwaitingReview {
            approval_id: approval_id.to_string(),
        })
    }
}

fn entered(entry: EnvironmentEntry) -> EnvironmentStep {
    EnvironmentStep::Entered {
        environment: entry.environment,
        reviewed_by: entry.reviewed_by,
    }
}

#[async_trait]
impl StateEnvironments for EnvironmentGate {
    async fn admitted(
        &self,
        tenant: &TenantId,
        run: Uuid,
        state: &str,
    ) -> Result<Option<String>, String> {
        let Some((execution, _, name)) = self.named(tenant, run, state).await? else {
            return Ok(None);
        };
        if let Some(refusal) = run_refusal(&execution) {
            return Err(refusal.to_string());
        }
        let entry = self
            .environments
            .entry(tenant, run, &name)
            .await
            .map_err(|e| unread("the run's entry to its environment", e))?;
        if entry.is_some_and(|e| e.status == EntryStatus::Entered) {
            return Ok(Some(name));
        }
        Err(format!(
            "State {state:?} runs in the environment {name:?}, which its run has not entered, so it was not run."
        ))
    }

    async fn check_scopes(
        &self,
        tenant: &TenantId,
        entered: Option<&str>,
        paths: &[String],
    ) -> Result<(), String> {
        let environments = self
            .environments
            .list(tenant)
            .await
            .map_err(|e| unread("the workspace's environments", e))?;
        match paths
            .iter()
            .find_map(|path| scope_refusal(&environments, entered, path))
        {
            Some(refusal) => Err(refusal),
            None => Ok(()),
        }
    }

    async fn check_run_scope(
        &self,
        tenant: &TenantId,
        run: Uuid,
        path: &str,
    ) -> Result<(), String> {
        let environments = self
            .environments
            .list(tenant)
            .await
            .map_err(|e| unread("the workspace's environments", e))?;
        let Some(refusal) = scope_refusal(&environments, None, path) else {
            return Ok(());
        };
        for environment in environments.iter().filter(|e| e.spec.scopes(path)) {
            let entry = self
                .environments
                .entry(tenant, run, &environment.spec.name)
                .await
                .map_err(|e| unread("the run's entry to its environment", e))?;
            if entry.is_some_and(|e| e.status == EntryStatus::Entered) {
                return Ok(());
            }
        }
        Err(refusal)
    }
}

#[cfg(test)]
#[path = "deploy_environment_service_tests.rs"]
mod tests;

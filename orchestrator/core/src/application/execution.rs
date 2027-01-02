// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Execution Application Service (BC-2)
//!
//! Defines [`ExecutionService`] and provides [`StandardExecutionService`], the
//! production implementation of the 100monkeys iteration loop (ADR-005).
//!
//! ## Execution Lifecycle
//!
//! ```text
//! start_execution(agent_id, input)
//!   └─ resolve agent manifest (AgentLifecycleService)
//!   └─ ensure workspace volume exists (VolumeService)
//!   └─ register NFS volume context (NfsGatewayService, ADR-036)
//!   └─ Supervisor::run_loop
//!         └─ spawn container (AgentRuntime)
//!         └─ execute task (AgentRuntime)
//!         └─ evaluate output (ValidationService)
//!         └─ apply refinement or complete
//! ```
//!
//! All state transitions emit [`crate::domain::events::ExecutionEvent`]s onto the
//! [`crate::infrastructure::event_bus::EventBus`] via the `ExecutionMonitor` observer.
//!
//! ## NFS Gateway Integration
//!
//! # Code Quality Principles
//!
//! - Keep execution lifecycle logic in this service, not in transport or persistence adapters.
//! - Fail fast when agent, volume, or runtime prerequisites are missing.
//! - Preserve deterministic iteration transitions and explicit state changes.
//!
//! Attach an NFS gateway using [`StandardExecutionService::with_nfs_gateway`] so that
//! volume contexts are registered *before* the first container spawns. Without this,
//! NFS mounts in the container will fail with `ESTALE`.
//!
//! See Also: ADR-005 (Iterative Execution Strategy), ADR-036 (NFS Server Gateway)

use crate::application::agent::AgentLifecycleService;
use crate::application::nfs_gateway::{NfsGatewayService, VolumeRegistration};
use crate::application::ports::{
    CortexPatternPort, StoreTrajectoryPatternCommand, TrajectoryStepCommand,
};
use crate::application::start_workflow_execution::StartCharge;
use crate::application::validation_service::build_validation_pipeline;
use crate::application::volume_manager::VolumeService;
use crate::application::work_apart;
use crate::domain::agent::AgentId;
use crate::domain::events::ExecutionEvent;
use crate::domain::execution::{
    Execution, ExecutionError, ExecutionId, ExecutionInput, ExecutionStatus, Iteration,
};
use crate::domain::for_people::ForPeople;
use crate::domain::fsal::FsalAccessPolicy;
use crate::domain::iam::UserIdentity;
use crate::domain::repository::{ExecutionListRow, ExecutionRepository, ExecutionsOf};
use crate::domain::runtime::{platform_fault_of_a_run, RuntimeError};
use crate::domain::supervisor::{
    DeclaredOutputReader, OutputHead, OutputLocation, Supervisor, SupervisorObserver,
};
use crate::domain::tenant_schema::check_tenant_value;
use crate::domain::volume::{
    AccessMode, FilerEndpoint, TenantId, VolumeId, VolumeMount, VolumeOwnership,
};
use crate::infrastructure::event_bus::{DomainEvent, EventBus, EventBusError};
use crate::infrastructure::prompt_template_engine::{PromptContext, PromptTemplateEngine};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use chrono::Utc;
use futures::Stream;
use serde_json::{Map as JsonMap, Value as JsonValue};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// The most executions that are read on the way up from one. A start allows
/// [`crate::domain::execution::MAX_RECURSIVE_DEPTH`]; records from before that
/// was counted over the whole way may have more.
const MAX_EXECUTIONS_ABOVE: usize = 32;

/// `input` in the tenant `scope` admits it in, written over any it names, or
/// the refusal of a tenant the scope never proved (ITEM-174).
fn input_in_scope(
    mut input: ExecutionInput,
    scope: &crate::domain::iam::TenantScope,
) -> Result<ExecutionInput> {
    let tenant = scope
        .admit_run_tenant(&input.input)
        .map_err(ExecutionError::Refused)?;
    if let Some(map) = input.input.as_object_mut() {
        map.remove("tenant");
        map.insert(
            "tenant_id".to_string(),
            JsonValue::String(tenant.as_str().to_string()),
        );
    }
    // aa ITEM-417: the run carries the scopes of the key behind the call,
    // over any its caller wrote.
    crate::domain::api_scope::stamp_key_scopes(&mut input.input, scope.key_scopes.as_deref())
        .map_err(ExecutionError::Refused)?;
    Ok(input)
}

/// Primary interface for running agents through the 100monkeys iteration loop (BC-2).
///
/// The concrete implementation is [`StandardExecutionService`]. Callers interact with
/// executions by ID; the service manages all state persistence and event emission.
///
/// # Invariants
///
/// - An execution runs up to `max_iterations` (default 10, per ADR-005) before failing.
/// - Only one iteration is active at a time per execution.
/// - Executions are persisted atomically; partial state is not visible to callers.
#[async_trait]
pub trait ExecutionService: Send + Sync {
    /// Start a new agent execution for `agent_id` with the given `input`.
    ///
    /// Spawns asynchronously; the returned [`ExecutionId`] can be polled via
    /// [`ExecutionService::get_execution_for_tenant`] or streamed via
    /// [`ExecutionService::stream_execution`].
    ///
    /// # Errors
    ///
    /// - Agent not found
    /// - Volume provisioning failure
    /// - Container spawn failure
    async fn start_execution(
        &self,
        agent_id: AgentId,
        input: ExecutionInput,
        security_context_name: String,
        identity: Option<&UserIdentity>,
    ) -> Result<ExecutionId>;

    /// Start an execution for a caller whose tenant `scope` verified at the
    /// dispatch boundary. `do_start_execution` takes the run's tenant from
    /// `input.input.tenant_id` and never sees the caller's verified tenant, so
    /// a start site that wrote another tenant there would begin the run, and
    /// every tool its agent calls, in a tenant the caller never proved
    /// (ITEM-116, ITEM-150). This admits the input's tenant as
    /// [`crate::domain::iam::TenantScope::admit_run_tenant`] does (the scope's
    /// own, an ADR-100 delegation, an ADR-129 D17 escalated `aegis:admin`'s
    /// named tenant), refuses any other with [`ExecutionError::Refused`]
    /// before anything starts, writes the admitted tenant over the input and
    /// then starts the run with [`ExecutionService::start_execution`]
    /// (ADR-097; ITEM-174). A service that records its runs records the
    /// workload the scope acts for with the run (AEGIS ADR-164 W9).
    async fn start_execution_in_scope(
        &self,
        agent_id: AgentId,
        input: ExecutionInput,
        security_context_name: String,
        identity: Option<&UserIdentity>,
        scope: &crate::domain::iam::TenantScope,
    ) -> Result<ExecutionId> {
        let input = input_in_scope(input, scope)?;
        self.start_execution(agent_id, input, security_context_name, identity)
            .await
    }

    /// Start an execution with a pre-assigned ID (used for cluster forwarding).
    /// The execution_id is imported from the originating node to preserve tracing correlation.
    async fn start_execution_with_id(
        &self,
        execution_id: ExecutionId,
        agent_id: AgentId,
        input: ExecutionInput,
        security_context_name: String,
        identity: Option<&UserIdentity>,
    ) -> Result<ExecutionId>;

    /// Start a new child execution spawned by a parent (e.g., a judge agent).
    ///
    /// Enforces `MAX_RECURSIVE_DEPTH` from the parent's [`crate::domain::execution::ExecutionHierarchy`].
    /// The child's execution ID is returned immediately; the supervisor loop runs
    /// asynchronously, same as [`ExecutionService::start_execution`].
    ///
    /// # Errors
    ///
    /// - Agent not found
    /// - Parent execution not found
    /// - The input names a workflow execution that is not the parent's
    /// - Maximum recursive depth exceeded (ADR-039)
    async fn start_child_execution(
        &self,
        agent_id: AgentId,
        input: ExecutionInput,
        parent_execution_id: ExecutionId,
    ) -> Result<ExecutionId>;

    /// Retrieve the current state of an execution by tenant and ID.
    ///
    /// All caller-facing execution lookups MUST be tenant-scoped. There is no
    /// `get_execution(id)` convenience that defaults to a consumer tenant —
    /// pass the parent's `TenantId` explicitly. Cross-tenant reads are
    /// impossible by construction.
    ///
    /// # Errors
    ///
    /// Returns an error if the execution does not exist within the given tenant.
    async fn get_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<Execution>;

    /// [`Self::get_execution_for_tenant`] for a caller that reads no step of
    /// the run: its status, its output, its error, its files
    /// (aegis-architecture ITEM-642). A service whose store keeps the steps
    /// of a run in rows of their own loads none of them here. The default is
    /// the whole read.
    async fn get_execution_record_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<Execution> {
        self.get_execution_for_tenant(tenant_id, id).await
    }

    /// Retrieve an execution by ID without a tenant filter.
    ///
    /// **Internal orchestrator-to-orchestrator use only.** The caller MUST
    /// already hold a trusted, orchestrator-provisioned `ExecutionId` (never a
    /// user-supplied ID). The returned `Execution` carries its own `tenant_id`
    /// field which the caller MUST use for all downstream tenant-scoped
    /// operations (saves, child spawns, validators, etc.).
    ///
    /// This exists for the narrow set of internal flows that mutate state on
    /// an execution they themselves provisioned (LLM-interaction recording,
    /// trajectory persistence, policy-violation tracking, parent lookup
    /// during child spawn). It is **not** to be called from polling loops or
    /// any caller that has the parent tenant in scope — use
    /// [`ExecutionService::get_execution_for_tenant`] instead.
    async fn get_execution_unscoped(&self, id: ExecutionId) -> Result<Execution>;

    /// [`Self::get_execution_unscoped`], telling a run with no record
    /// (`Ok(None)`) from a read that failed (`Err`), so a caller that gates
    /// on the record refuses on a failed read instead of reading it as "no
    /// run" (aegis-architecture ITEM-316). The same trust rules apply. The
    /// default cannot tell the two apart and answers `Ok(None)` for any
    /// failure, as callers read it before; a service that can tell them
    /// apart overrides it.
    async fn find_execution_unscoped(&self, id: ExecutionId) -> Result<Option<Execution>> {
        Ok(self.get_execution_unscoped(id).await.ok())
    }

    /// Every execution above `execution`, its parent first and the topmost
    /// last; none for a topmost one. Each is read by its parent's id, because
    /// a stored record's `hierarchy` names only its parent. One that has no
    /// record is an error, never the end of the way up. The trust rules of
    /// [`Self::get_execution_unscoped`] apply.
    async fn executions_above(&self, execution: &Execution) -> Result<Vec<Execution>> {
        let mut above: Vec<Execution> = Vec::new();
        let mut next = execution.hierarchy.parent_execution_id;
        while let Some(id) = next {
            if above.len() == MAX_EXECUTIONS_ABOVE {
                return Err(anyhow!(
                    "execution {} has more than {MAX_EXECUTIONS_ABOVE} executions above it",
                    execution.id
                ));
            }
            let parent = self.find_execution_unscoped(id).await?.ok_or_else(|| {
                anyhow!(
                    "execution {id} has no record, so the run of execution {} below it is not known",
                    execution.id
                )
            })?;
            next = parent.hierarchy.parent_execution_id;
            above.push(parent);
        }
        Ok(above)
    }

    /// Return all [`Iteration`]s for a given tenant + execution in order.
    ///
    /// # Errors
    ///
    /// Returns an error if the execution does not exist within the given tenant.
    async fn get_iterations_for_tenant(
        &self,
        tenant_id: &TenantId,
        exec_id: ExecutionId,
    ) -> Result<Vec<Iteration>>;

    /// Request cancellation of a running execution within a tenant scope.
    ///
    /// All caller-facing cancellations MUST be tenant-scoped. There is no
    /// `cancel_execution(id)` convenience that defaults to a consumer tenant —
    /// pass the caller's authenticated `TenantId` explicitly. Cross-tenant
    /// cancellation is impossible by construction.
    ///
    /// The execution may not terminate immediately; monitor via
    /// [`ExecutionService::stream_execution`] for the `ExecutionCancelled` event.
    ///
    /// # Errors
    ///
    /// Returns an error if the execution does not exist within the given
    /// tenant or is already terminal.
    async fn cancel_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<()>;

    /// Open a live server-sent event stream of [`ExecutionEvent`]s for a single execution.
    ///
    /// The stream ends when the execution reaches a terminal state
    /// (`ExecutionCompleted`, `ExecutionFailed`, or `ExecutionCancelled`).
    async fn stream_execution(
        &self,
        id: ExecutionId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ExecutionEvent>> + Send>>>;

    /// Open a live stream of all [`DomainEvent`]s associated with a given agent.
    ///
    /// This includes events from all executions of the agent, not just a single one.
    /// Used by the Zaru client to power per-agent monitoring views.
    async fn stream_agent_events(
        &self,
        id: AgentId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<DomainEvent>> + Send>>>;

    /// List executions for a tenant, optionally filtered by `agent_id` and/or
    /// `workflow_id`, newest first: the `limit` rows after the first `offset`.
    ///
    /// All caller-facing list queries MUST be tenant-scoped. There is no
    /// `list_executions` convenience that defaults to a consumer-tier
    /// singleton — pass the caller's authenticated `TenantId` explicitly.
    async fn list_executions_for_tenant(
        &self,
        tenant_id: &TenantId,
        agent_id: Option<AgentId>,
        workflow_id: Option<crate::domain::workflow::WorkflowId>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>>;

    /// The tenant's executions of any of `workflow_ids`, newest first, the
    /// `limit` rows after the first `offset`: a workflow name's executions
    /// across its versions (AEGIS ADR-148).
    async fn list_executions_for_workflows_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_ids: &[crate::domain::workflow::WorkflowId],
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>> {
        // The merged page's rows are among each version's newest
        // `offset + limit`, so each version is read that far from its start.
        let reach = offset.saturating_add(limit);
        let mut rows: Vec<Execution> = Vec::new();
        for id in workflow_ids {
            for execution in self
                .list_executions_for_tenant(tenant_id, None, Some(*id), reach, 0)
                .await?
            {
                if !rows.iter().any(|e| e.id == execution.id) {
                    rows.push(execution);
                }
            }
        }
        rows.sort_by_key(|e| std::cmp::Reverse(e.started_at));
        Ok(rows.into_iter().skip(offset).take(limit).collect())
    }

    /// The rows a list of `of` shows: newest first, at most `limit` after
    /// the first `offset`, with the beginning of each intent where
    /// `with_intent` asks for it. What a list reads instead of whole
    /// executions.
    ///
    /// The default implementation reads the executions whole;
    /// [`StandardExecutionService`] asks its store for the rows alone.
    async fn list_execution_rows(
        &self,
        of: &ExecutionsOf,
        with_intent: bool,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<ExecutionListRow>> {
        let executions = match of {
            ExecutionsOf::EveryTenant => {
                return Err(anyhow!("this service lists one tenant's executions"));
            }
            ExecutionsOf::Tenant(tenant) => {
                self.list_executions_for_tenant(tenant, None, None, limit, offset)
                    .await?
            }
            ExecutionsOf::Agent(tenant, agent) => {
                self.list_executions_for_tenant(tenant, Some(*agent), None, limit, offset)
                    .await?
            }
            ExecutionsOf::Workflows(tenant, workflows) => {
                self.list_executions_for_workflows_for_tenant(tenant, workflows, limit, offset)
                    .await?
            }
            ExecutionsOf::StartedBy { .. } | ExecutionsOf::OfWorkload { .. } => {
                return Err(anyhow!(
                    "this service does not list by who started an execution"
                ));
            }
            ExecutionsOf::Active { .. } => {
                return Err(anyhow!(
                    "this service does not list the active executions alone"
                ));
            }
        };
        Ok(ExecutionListRow::of_each(executions, with_intent))
    }

    /// Permanently delete an execution record and all its iterations within
    /// a tenant scope.
    ///
    /// All caller-facing deletions MUST be tenant-scoped. There is no
    /// `delete_execution(id)` convenience that defaults to a consumer tenant —
    /// pass the caller's authenticated `TenantId` explicitly. Cross-tenant
    /// deletion is impossible by construction.
    ///
    /// # Errors
    ///
    /// Returns an error if the execution does not exist within the given
    /// tenant or is currently running.
    async fn delete_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<()>;

    /// Append an LLM interaction record to an existing iteration.
    ///
    /// Called by the Supervisor during execution to preserve the full prompt/response
    /// history for transparency and Cortex learning.
    async fn record_llm_interaction(
        &self,
        execution_id: ExecutionId,
        iteration: u8,
        interaction: crate::domain::execution::LlmInteraction,
    ) -> Result<()>;

    /// Store the recorded sequence of tool invocations for an iteration
    async fn store_iteration_trajectory(
        &self,
        execution_id: ExecutionId,
        iteration: u8,
        trajectory: Vec<crate::domain::execution::TrajectoryStep>,
    ) -> Result<()>;

    /// Record a policy-blocked tool invocation on the current iteration.
    ///
    /// Called from the tool invocation service whenever a `PolicyViolation` is
    /// raised so the validator can surface blocked tool names to the judge agent.
    ///
    /// The default implementation is a no-op; only `StandardExecutionService`
    /// persists the violation.
    async fn store_policy_violation(
        &self,
        _execution_id: ExecutionId,
        _tool_name: String,
    ) -> Result<()> {
        Ok(())
    }

    /// Record on an iteration the refinement the next try is given (its
    /// `code_changes`): the sentence the inner loop writes when the provider
    /// ended the iteration's model call at its time limit.
    ///
    /// The default implementation is a no-op; `StandardExecutionService`
    /// persists the refinement.
    async fn record_refinement(
        &self,
        _execution_id: ExecutionId,
        _iteration: u8,
        _refinement: crate::domain::execution::CodeDiff,
    ) -> Result<()> {
        Ok(())
    }

    /// Record on an iteration that it ran out of its budget, and the history
    /// the next try is opened from (AEGIS ADR-141, Update of 2026-10-14, R2):
    /// written by the inner loop when its call budget or the try clock ends
    /// the try.
    ///
    /// The default implementation is a no-op; `StandardExecutionService`
    /// persists it.
    async fn record_constructed_history(
        &self,
        _execution_id: ExecutionId,
        _iteration: u8,
        _exhaustion: crate::domain::execution::Exhaustion,
    ) -> Result<()> {
        Ok(())
    }

    /// Publish an event of an execution on its stream, where the execution
    /// events are persisted and `aegis.task.logs` reads them: the inner
    /// loop's tool dispatches and model generations (AEGIS ADR-131 U34e).
    ///
    /// The default publishes nothing; `StandardExecutionService` publishes on
    /// its event bus.
    async fn record_execution_event(&self, _event: ExecutionEvent) {}
}

/// End, as failed, every execution an earlier orchestrator process left
/// pending or running, and return their ids in the order they were ended.
///
/// An execution is run by a task of the process that started it
/// ([`StandardExecutionService::start_execution`] spawns the supervisor loop
/// in that process, and a judge is awaited inside its parent's loop). When
/// the process ends, nothing resumes that task, so its record would read
/// `running` for ever: a wait on it never returns and the container reaper
/// keeps its container ([`crate::domain::execution::ORCHESTRATOR_RESTART_FAILURE_REASON`]
/// says why it ended instead).
///
/// The daemon calls this once at start-up, before it accepts work and
/// before the container reaper's first pass, so no task of this process
/// supervises any execution yet: every unfinished record it finds belongs
/// to an earlier process. Outside a cluster that is every unfinished record;
/// on a cluster node it is this node's earlier incarnations' and those no
/// process owns, never a live peer's
/// ([`ExecutionRepository::take_unfinished_left_by_earlier_process`]).
///
/// Each execution is ended newest first, so a judge is ended before the
/// execution that was waiting on it: its in-flight iteration fails with the
/// reason, the execution fails with the reason, the record is saved under
/// its own tenant, and `IterationFailed` (when an iteration was in flight)
/// and `ExecutionFailed` are published as for any other failure. An
/// execution the pass cannot save is logged and left for the next start.
///
/// One on which a cancel is recorded, and every one below it, is ended as
/// cancelled instead, and `ExecutionCancelled` is published: its person had
/// asked for that end.
pub async fn fail_executions_cut_by_restart(
    repository: &dyn ExecutionRepository,
    event_bus: &EventBus,
) -> Result<Vec<ExecutionId>> {
    let unfinished = repository
        .take_unfinished_left_by_earlier_process()
        .await
        .context("list the executions an earlier process left unfinished")?;
    let cancelled = cancelled_before_restart(repository, &unfinished).await;

    let mut ended = Vec::with_capacity(unfinished.len());
    for mut execution in unfinished {
        let previous_status = execution.status.clone();
        let failed_iteration = execution.end_cut_by_restart(cancelled.contains(&execution.id));
        let reason = execution.error.clone().unwrap_or_default();
        let tenant_id = execution.tenant_id.clone();

        match repository.end_for_tenant(&tenant_id, &execution).await {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                tracing::error!(
                    execution_id = %execution.id,
                    tenant_id = %tenant_id,
                    error = %e,
                    "Could not end an execution an earlier orchestrator process left unfinished; it stays as it was until the next start"
                );
                continue;
            }
        }

        if execution.status == ExecutionStatus::Cancelled {
            event_bus.publish_execution_event(ExecutionEvent::ExecutionCancelled {
                execution_id: execution.id,
                agent_id: execution.agent_id,
                reason: Some(
                    "cancel requested; the orchestrator restarted before it stopped".to_string(),
                ),
                cancelled_at: execution.ended_at.unwrap_or_else(Utc::now),
            });
        } else {
            publish_execution_failure(event_bus, &execution, failed_iteration, reason);
        }

        tracing::info!(
            execution_id = %execution.id,
            tenant_id = %tenant_id,
            agent_id = %execution.agent_id.0,
            parent_execution_id = ?execution.hierarchy.parent_execution_id.map(|p| p.0),
            previous_status = ?previous_status,
            status = ?execution.status,
            "Ended an execution an earlier orchestrator process left unfinished: orchestrator restarted"
        );
        ended.push(execution.id);
    }
    Ok(ended)
}

/// Those of `unfinished` on which a cancel is recorded, and every unfinished
/// execution below one of them. What cannot be read is logged and taken for
/// not cancelled: the execution has to end either way.
async fn cancelled_before_restart(
    repository: &dyn ExecutionRepository,
    unfinished: &[Execution],
) -> std::collections::HashSet<ExecutionId> {
    let mut cancelled = std::collections::HashSet::new();
    for execution in unfinished {
        let id = execution.id;
        match repository.cancel_requested(id).await {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                tracing::warn!(execution_id = %id, error = %e, "Whether a cancel is recorded on an execution an earlier process left could not be read; it is ended as failed");
                continue;
            }
        }
        cancelled.insert(id);
        match repository
            .unfinished_below_for_tenant(&execution.tenant_id, id)
            .await
        {
            Ok(below) => cancelled.extend(below),
            Err(e) => {
                tracing::warn!(execution_id = %id, error = %e, "The executions below a cancelled one could not be read; those an earlier process left are ended as failed");
            }
        }
    }
    cancelled
}

/// End, as failed, every execution of this process still pending or running
/// past its deadline (ADR-040, Update of 2026-12-12): its recorded bound, or
/// the node's default when none was recorded, plus the reaper's margin after
/// it started ([`Execution::past_deadline`]). This reaches what the container
/// reaper cannot, since it walks containers: a pending record a start left, a
/// running record whose container is gone, a record with no bound. Each is
/// ended the way [`fail_executions_cut_by_restart`] ends one: its in-flight
/// iteration and the execution fail with the sweep's reason, the record is
/// saved under its own tenant, and `IterationFailed` (when an iteration was
/// in flight) and `ExecutionFailed` are published. A record that cannot be
/// saved (on a cluster node, one adopted meanwhile is fenced) is logged and
/// left for the next pass. Returns the ids it ended.
pub async fn fail_executions_past_their_deadline(
    repository: &dyn ExecutionRepository,
    event_bus: &EventBus,
    now: chrono::DateTime<Utc>,
) -> Result<Vec<ExecutionId>> {
    let unfinished = repository
        .unfinished_of_this_process()
        .await
        .context("list this process's unfinished executions")?;

    let mut ended = Vec::new();
    for mut execution in unfinished {
        let previous_status = execution.status.clone();
        let Some(failed_iteration) = execution.fail_past_deadline(now) else {
            continue;
        };
        let reason = execution.error.clone().unwrap_or_default();
        let tenant_id = execution.tenant_id.clone();

        match repository.end_for_tenant(&tenant_id, &execution).await {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                tracing::error!(
                    execution_id = %execution.id,
                    tenant_id = %tenant_id,
                    error = %e,
                    "Could not end an execution past its deadline; it stays as it was until the next pass"
                );
                continue;
            }
        }

        publish_execution_failure(event_bus, &execution, failed_iteration, reason.clone());

        tracing::warn!(
            execution_id = %execution.id,
            tenant_id = %tenant_id,
            agent_id = %execution.agent_id.0,
            previous_status = ?previous_status,
            timeout_seconds = ?execution.timeout_seconds,
            reason = %reason,
            "Ended an execution still unfinished past its deadline: failed"
        );
        ended.push(execution.id);
    }
    Ok(ended)
}

/// Publish the events of an execution ended as failed outside its
/// supervisor: `IterationFailed` for the iteration it failed, when one was in
/// flight, then `ExecutionFailed`, both with `reason`.
pub fn publish_execution_failure(
    event_bus: &EventBus,
    execution: &Execution,
    failed_iteration: Option<u8>,
    reason: String,
) {
    let now = Utc::now();
    if let Some(iteration_number) = failed_iteration {
        event_bus.publish_execution_event(ExecutionEvent::IterationFailed {
            execution_id: execution.id,
            agent_id: execution.agent_id,
            iteration_number,
            error: crate::domain::execution::IterationError {
                message: reason.clone(),
                details: None,
            },
            failed_at: now,
        });
    }
    event_bus.publish_execution_event(ExecutionEvent::ExecutionFailed {
        execution_id: execution.id,
        agent_id: execution.agent_id,
        reason,
        total_iterations: execution.iterations().len() as u8,
        failed_at: now,
    });
}

/// End, as failed, an execution the container reaper found still running
/// past its bound and the reaper's margin
/// ([`crate::domain::execution::REAPER_MARGIN_SECONDS`]; ADR-040, Update of
/// 2026-10-04), the way [`fail_executions_cut_by_restart`] ends one: its
/// in-flight iteration and the execution fail with a reason naming the
/// reaper and the bound, the record is saved under its own tenant, and
/// `IterationFailed` (when an iteration was in flight) and `ExecutionFailed`
/// are published.
///
/// Returns `Ok(true)` when it ended the execution, `Ok(false)` when the
/// execution has not outlived its bound at `now` (still inside it, already
/// ended, or with no recorded bound), which is left exactly as it is, and an
/// error when the record could not be saved, in which case nothing is
/// published and the caller keeps the container for the next pass.
pub async fn fail_execution_outlived_bound(
    repository: &dyn ExecutionRepository,
    event_bus: &EventBus,
    mut execution: Execution,
    now: chrono::DateTime<Utc>,
) -> Result<bool> {
    let Some(failed_iteration) = execution.fail_outlived_bound(now) else {
        return Ok(false);
    };
    let reason = execution.error.clone().unwrap_or_default();
    let tenant_id = execution.tenant_id.clone();
    let ended = repository
        .end_for_tenant(&tenant_id, &execution)
        .await
        .with_context(|| {
            format!(
                "save execution {} ended by the container reaper",
                execution.id
            )
        })?;
    if !ended {
        return Ok(false);
    }

    publish_execution_failure(event_bus, &execution, failed_iteration, reason.clone());

    tracing::warn!(
        execution_id = %execution.id,
        tenant_id = %tenant_id,
        agent_id = %execution.agent_id.0,
        timeout_seconds = execution.timeout_seconds.unwrap_or_default(),
        margin_seconds = crate::domain::execution::REAPER_MARGIN_SECONDS,
        reason = %reason,
        "Container reaper ended an execution that outlived its bound: failed"
    );
    Ok(true)
}

/// The execution's record, for the supervisor's task to write its ending on,
/// or `None` when there is none or it has already ended (the container
/// reaper, the restart pass or a cancel ended it first): such an execution
/// keeps its terminal state, reason and events, as the cancel path keeps them.
/// What an execution's start carries from its checks to its run's
/// preparation and on (see `StandardExecutionService::finish_start`).
struct StartRest {
    tenant_id: TenantId,
    agent: crate::domain::agent::Agent,
    agent_id: AgentId,
    caller_outputs: Vec<crate::domain::agent::DeclaredOutput>,
    seal_security_context: String,
    workspace_volume_id: Option<crate::domain::shared_kernel::VolumeId>,
    workspace_volume_mount_path: Option<std::path::PathBuf>,
    workspace_remote_path: Option<String>,
    workflow_execution_id: Option<uuid::Uuid>,
    persisted_input: ExecutionInput,
    runtime_input: ExecutionInput,
    program_files: Vec<crate::domain::agent::ProgramFile>,
    program_input: Option<String>,
    max_retries: u8,
    execution: Execution,
    /// Whether this is the start of a judge, kept with its dispatch token.
    judge: bool,
    identity: Option<UserIdentity>,
    /// The bindings the start left out because not every profile of the
    /// run holds them, for its start event (AEGIS ADR-140 Updates,
    /// 2026-12-13, D-b revised item 4 (d)).
    connections_dropped: Vec<crate::domain::execution::DroppedConnection>,
}

/// What the last part of a child's start is given (see
/// `StandardExecutionService::record_and_run`).
struct ChildStart {
    tenant_id: TenantId,
    child: Execution,
    parent: ExecutionId,
    workflow_run: Option<uuid::Uuid>,
    connections_dropped: Vec<crate::domain::execution::DroppedConnection>,
    token: CancellationToken,
}

/// What the cancel of one run alone came to.
enum CancelledOne {
    /// Its owner has it, and cancels the runs below it too.
    ByOwner,
    /// It has ended; the runs below it are left to this node.
    Here,
    /// It was told to stop, but its end could not be written, here or by its
    /// owner, for this reason; the runs below it are left to this node.
    EndNotWritten(anyhow::Error),
}

/// The most runs below a cancelled one that are cancelled at the same time:
/// one another node owns may take seconds.
const CANCELS_AT_ONCE: usize = 8;

async fn unfinished_execution(
    repository: &dyn ExecutionRepository,
    tenant_id: &TenantId,
    execution_id: ExecutionId,
) -> Option<Execution> {
    let mut pauses = END_PAUSES.iter();
    loop {
        let error = match repository
            .find_by_id_for_tenant(tenant_id, execution_id)
            .await
        {
            Ok(Some(execution)) if execution.is_completed() => {
                tracing::info!(
                    execution_id = %execution_id,
                    status = ?execution.status,
                    "The supervisor finished an execution that had already ended; its ending stands"
                );
                return None;
            }
            Ok(found) => return found,
            Err(error) => error,
        };
        let Some(pause) = pauses.next() else {
            tracing::error!(%execution_id, %error, "An execution's record could not be read to end it; the sweep ends it past its deadline");
            return None;
        };
        tracing::warn!(%execution_id, %error, "An execution's record could not be read to end it; trying again");
        tokio::time::sleep(*pause).await;
    }
}

/// The waits between the tries to read or write a run's record at its end,
/// when the database does not answer.
const END_PAUSES: [std::time::Duration; 4] = [
    std::time::Duration::from_secs(1),
    std::time::Duration::from_secs(2),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(10),
];

/// Write the end of `ended` when its record has none yet
/// ([`ExecutionRepository::end_for_tenant`]), and answer whether this call
/// wrote it: only then does the caller publish the end. A write that keeps
/// failing is logged; the sweep then ends the run past its deadline.
async fn end_once(
    repository: &dyn ExecutionRepository,
    tenant_id: &TenantId,
    ended: &Execution,
) -> bool {
    use crate::domain::repository::RepositoryError;
    let execution_id = ended.id;
    let mut tried_before = false;
    let mut pauses = END_PAUSES.iter();
    loop {
        let error = match repository.end_for_tenant(tenant_id, ended).await {
            Ok(true) => return true,
            Ok(false) => {
                // A try whose answer was lost may have written it.
                let ours = tried_before && holds_this_end(repository, tenant_id, ended).await;
                if !ours {
                    tracing::info!(%execution_id, "An execution had already ended; its ending stands");
                }
                return ours;
            }
            Err(error) => error,
        };
        tried_before = true;
        let final_answer = matches!(
            error,
            RepositoryError::Fenced(_) | RepositoryError::NotFound(_)
        );
        let Some(pause) = pauses.next().filter(|_| !final_answer) else {
            tracing::error!(%execution_id, %error, "An execution's end could not be recorded");
            return false;
        };
        tracing::warn!(%execution_id, %error, "An execution's end could not be recorded; trying again");
        tokio::time::sleep(*pause).await;
    }
}

/// Whether the record holds the end `ended` carries: the same status at the
/// same time, to the microsecond the database keeps.
async fn holds_this_end(
    repository: &dyn ExecutionRepository,
    tenant_id: &TenantId,
    ended: &Execution,
) -> bool {
    let at = |e: &Execution| e.ended_at.map(|t| t.timestamp_micros());
    match repository.find_by_id_for_tenant(tenant_id, ended.id).await {
        Ok(Some(found)) => found.status == ended.status && at(&found) == at(ended),
        _ => false,
    }
}

/// Why `execution` is stopped, when the workflow run it is part of is on
/// record as failed.
async fn failed_workflow_run_reason(
    workflow_runs: Option<&dyn crate::domain::repository::WorkflowExecutionRepository>,
    tenant_id: &TenantId,
    execution: &Execution,
) -> Option<String> {
    let run = ExecutionId(execution.input.workflow_execution_id?);
    match workflow_runs?.find_by_id_for_tenant(tenant_id, run).await {
        Ok(run) => run
            .filter(|run| run.status == ExecutionStatus::Failed)
            .map(|_| crate::domain::execution::WORKFLOW_RUN_FAILED_CANCEL_REASON.to_string()),
        Err(e) => {
            tracing::warn!(execution_id = %execution.id, workflow_execution_id = %run, error = %e, "The workflow run of a cancelled execution could not be read; its record does not say whether the run had failed");
            None
        }
    }
}

/// End a run as cancelled, and tell it, unless it has already ended. `reason`
/// is told where its workflow run gives no other.
async fn end_cancelled(
    repository: &dyn ExecutionRepository,
    workflow_runs: Option<&dyn crate::domain::repository::WorkflowExecutionRepository>,
    event_bus: &EventBus,
    tenant_id: &TenantId,
    execution_id: ExecutionId,
    reason: &str,
) {
    let Some(mut execution) = unfinished_execution(repository, tenant_id, execution_id).await
    else {
        return;
    };
    execution.error = failed_workflow_run_reason(workflow_runs, tenant_id, &execution).await;
    execution.status = ExecutionStatus::Cancelled;
    execution.ended_at = Some(Utc::now());
    if end_once(repository, tenant_id, &execution).await {
        event_bus.publish_execution_event(ExecutionEvent::ExecutionCancelled {
            execution_id,
            agent_id: execution.agent_id,
            reason: Some(execution.error.unwrap_or_else(|| reason.to_string())),
            cancelled_at: Utc::now(),
        });
    }
}

/// A run's entry among the cancellation tokens, taken out when the run's task
/// ends: until its end is written, its output handler's work included, a
/// cancel, a drain and a fence reach it.
struct TokenEntry {
    tokens: Arc<dashmap::DashMap<ExecutionId, CancellationToken>>,
    execution_id: ExecutionId,
}

impl Drop for TokenEntry {
    fn drop(&mut self) {
        self.tokens.remove(&self.execution_id);
    }
}

/// The starts under way on this node, each with its run and the token that
/// stops it. A start has a key of its own: a run's id may be sent twice.
type Starts = Arc<dashmap::DashMap<uuid::Uuid, (ExecutionId, CancellationToken)>>;

/// A start on the list of [`Starts`], until this is dropped: once the run has
/// its place among the running ones, or its start failed.
struct Starting {
    starts: Starts,
    key: uuid::Uuid,
    /// The run's own token, from its start on.
    token: CancellationToken,
}

impl Starting {
    fn begin(starts: &Starts, execution_id: ExecutionId) -> Self {
        let (key, token) = (uuid::Uuid::new_v4(), CancellationToken::new());
        starts.insert(key, (execution_id, token.clone()));
        Self {
            starts: starts.clone(),
            key,
            token,
        }
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        self.starts.remove(&self.key);
    }
}

pub struct StandardExecutionService {
    agent_service: Arc<dyn AgentLifecycleService>,
    volume_service: Arc<dyn VolumeService>,
    supervisor: Arc<Supervisor>,
    repository: Arc<dyn ExecutionRepository>,
    event_bus: Arc<EventBus>,
    config: Arc<crate::domain::node_config::NodeConfigManifest>,
    /// Optional NFS gateway for registering volume contexts before container spawn (ADR-036)
    nfs_gateway: Option<Arc<NfsGatewayService>>,
    /// StandardRuntime registry for validating language+version and resolving images (ADR-043).
    /// Required for StandardRuntime agents; executions will fail without it.
    runtime_registry: Option<Arc<crate::domain::runtime_registry::StandardRuntimeRegistry>>,
    /// Active cancellation tokens keyed by ExecutionId.
    /// Inserting a token on `start_execution` and calling `cancel()` on
    /// `cancel_execution` lets the Supervisor cooperatively terminate.
    cancellation_tokens: Arc<dashmap::DashMap<ExecutionId, CancellationToken>>,
    /// The runs this node accepted whose supervisor does not have them yet.
    /// Only a stop reads it: limits and cancels take none of them for a
    /// running one (aegis-architecture ITEM-501).
    starting: Starts,
    /// On a cluster node: this node, and how a cancel reaches another owner
    /// (ADR-152 D5.4). Set once the node has joined.
    cluster_cancel: Arc<std::sync::OnceLock<ClusterCancel>>,
    /// On a cluster node with an advertised capacity: where a new execution
    /// goes when this node is full or draining (ADR-152 D5.3).
    cluster_placement: Arc<std::sync::OnceLock<crate::application::cluster::ClusterPlacement>>,
    /// Set when this node begins to drain (ADR-152 D5.9): no new execution
    /// starts here; children of runs in flight still do.
    draining: Arc<std::sync::atomic::AtomicBool>,
    /// Whether an operator's drain of this node stands (ADR-152, Update
    /// `node-drain-2027-01-01`). Apart from `draining`: its end does not
    /// bring back a node that is stopping, and it ends no run.
    drain_orders: Arc<std::sync::OnceLock<tokio::sync::watch::Receiver<bool>>>,
    /// Self-reference used by judge validators to spawn child executions (ADR-016, ADR-039).
    /// Set once at composition root via `set_child_execution_service()`.
    child_executor: std::sync::OnceLock<Arc<dyn ExecutionService>>,
    /// Where a start checks each binding its dispatch chose (AEGIS ADR-132
    /// Update (13) S11f, S11l). Set once at the composition root via
    /// `set_context_bindings()`; unset, chosen bindings are checked at call
    /// time only.
    context_bindings:
        std::sync::OnceLock<Arc<dyn crate::application::credential_service::ToolCredentialSource>>,
    /// Where a start reads the profile its input names (AEGIS ADR-140 D6).
    /// Set once at the composition root via `set_profiles()`; unset, a
    /// start that names a profile is refused.
    run_profiles: std::sync::OnceLock<Arc<dyn crate::application::profile_service::RunProfiles>>,
    /// Where a run's repositories are prepared, mounted and released (AEGIS
    /// ADR-136 G3 to G5). Set once at the composition root via
    /// `set_repositories()`; unset, a start that names repositories is
    /// refused.
    run_repositories:
        std::sync::OnceLock<Arc<dyn crate::application::git_repo_service::RunRepositories>>,
    /// Where a workflow run's Carbon Forge tree is mounted for its agent
    /// states (AEGIS ADR-147 C4). Set once at the composition root via
    /// `set_trees()`; unset, a workflow's agent state mounts no tree.
    run_trees: std::sync::OnceLock<Arc<dyn crate::domain::run_tree::RunTrees>>,
    /// Keeps the files a completed run made for its person (AEGIS ADR-005
    /// I8). Set once at the composition root via `set_made_files()`; unset,
    /// they go with the run's volume.
    made_files:
        std::sync::OnceLock<Arc<dyn crate::application::file_operations_service::KeepsMadeFiles>>,
    /// The service itself, set by [`StandardExecutionService::shared`], so a
    /// run's preparation runs in a task of its own.
    this: std::sync::Weak<StandardExecutionService>,
    /// Optional ToolRouter used to validate that an agent's requested tools actually exist
    /// before spawning the container (Safety & Polish).
    tool_router: Option<Arc<crate::infrastructure::tool_router::ToolRouter>>,
    /// Optional Cortex integration port to upload learned trajectories (ADR-049).
    cortex_client: Option<Arc<dyn CortexPatternPort>>,
    /// Optional rate limit enforcer for checking execution quotas (ADR-072).
    rate_limit_enforcer: Option<Arc<dyn crate::domain::rate_limit::RateLimitEnforcer>>,
    /// Optional rate limit policy resolver for resolving tier/tenant/user policies (ADR-072).
    rate_limit_resolver: Option<Arc<dyn crate::domain::rate_limit::RateLimitPolicyResolver>>,
    /// Optional swarm cancellation port for cascade-cancelling child swarms (BC-6).
    swarm_cancellation: Option<Arc<dyn crate::application::ports::SwarmCancellationPort>>,
    /// SEAL gateway client for pre-creating sessions before container spawn (ADR-088 §A8).
    seal_gateway_client: Option<Arc<dyn crate::application::ports::SealGatewayClient>>,
    /// Token issuer for minting JWTs during session pre-creation (ADR-088 §A8).
    token_issuer: Option<Arc<dyn crate::application::ports::SecurityTokenIssuerPort>>,
    /// Core's own session store and the contexts a session is built from:
    /// the pre-created session is recorded here as well as on the gateway,
    /// so the issued `AEGIS_SEAL_TOKEN` works at core's `/v1/seal/invoke`.
    issued_session_store: Option<(
        Arc<dyn crate::domain::seal_session_repository::SealSessionRepository>,
        Arc<dyn crate::domain::security_context::repository::SecurityContextRepository>,
    )>,
    /// Optional output handler service invoked after execution completes (ADR-103).
    output_handler_service:
        Option<Arc<dyn crate::application::output_handler_service::OutputHandlerService>>,
    /// Optional quota enforcement service (ADR-056). Checks concurrent execution limits.
    quota_service: Option<Arc<crate::application::tenant_quota::TenantQuotaService>>,
    /// The workflow executions, read when a service account starts an agent
    /// state of a workflow, so the agent acts for the person who started the
    /// workflow (AEGIS ADR-132's Update, G2). `None`: such a run has no user.
    workflow_executions: Option<Arc<dyn crate::domain::repository::WorkflowExecutionRepository>>,
    /// Where each validation judge alias's room is read (AEGIS ADR-131 U19);
    /// `None` bounds every judge's prompt by the stated default.
    judge_context: Option<Arc<dyn crate::domain::goal::JudgeContextSource>>,
}

impl StandardExecutionService {
    const RESERVED_CONTEXT_OVERRIDE_KEYS: [&'static str; 3] =
        ["instruction", "iteration_number", "previous_error"];

    /// First-class template variables a context override is left out for
    /// rather than refused, because a workflow's blackboard always has them
    /// ([`Self::render_task`]).
    const FIRST_CLASS_TEMPLATE_KEYS: [&'static str; 2] = ["input", "intent"];

    fn resolve_tenant_from_payload(payload: &serde_json::Value) -> Result<TenantId> {
        let tenant = payload
            .get("tenant_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                anyhow!(
                    "Missing required `tenant_id` in execution payload. Every execution \
                     must carry an explicit tenant — there is no default."
                )
            })?;
        TenantId::from_string(tenant).map_err(|e| anyhow!("Invalid tenant_id '{tenant}': {e}"))
    }

    fn resolve_tenant_from_input(input: &ExecutionInput) -> Result<TenantId> {
        Self::resolve_tenant_from_payload(&input.input)
    }

    fn is_workspace_mount(path: &str) -> bool {
        path == "/workspace" || path.starts_with("/workspace/")
    }

    /// The SeaweedFS filer a mount names, or the local fallback.
    fn filer_url(&self) -> String {
        self.config
            .spec
            .storage
            .as_ref()
            .and_then(|s| s.seaweedfs.as_ref())
            .map(|sf| sf.filer_url.expose().to_string())
            .unwrap_or_else(|| "http://localhost:8888".to_string())
    }

    fn build_borrowed_mount(
        tenant_id: &TenantId,
        alias_volume_id: VolumeId,
        mount_point: PathBuf,
        filer_url: &str,
    ) -> VolumeMount {
        VolumeMount::new(
            alias_volume_id,
            mount_point,
            AccessMode::ReadOnly,
            FilerEndpoint::new(filer_url).expect("valid fallback filer endpoint"),
            format!("/aegis/volumes/{tenant_id}/{alias_volume_id}"),
        )
    }

    async fn build_judge_inherited_mounts(
        &self,
        tenant_id: &TenantId,
        parent_execution_id: ExecutionId,
        child_execution_id: ExecutionId,
        filesystem: Option<&crate::domain::agent::FilesystemPolicy>,
    ) -> Result<Vec<VolumeMount>> {
        // Look up actually-provisioned volumes for the parent execution (not the
        // agent manifest declarations, which may be absent for dynamically created
        // volumes).
        let mut parent_volumes = self
            .volume_service
            .list_volumes_by_ownership(&VolumeOwnership::execution(parent_execution_id))
            .await?;
        // A workflow's Agent state runs in its workflow's workspace, which the
        // workflow execution owns, not the state's execution (ADR-087): it is
        // found by the state's registration with the NFS gateway.
        if let Some(gateway) = self.nfs_gateway.as_ref() {
            for ctx in gateway
                .volume_registry()
                .find_all_by_execution(parent_execution_id)
            {
                let Some(workflow_execution_id) = ctx.workflow_execution_id else {
                    continue;
                };
                if parent_volumes.iter().any(|v| v.id == ctx.volume_id) {
                    continue;
                }
                let volume = self
                    .volume_service
                    .get_volume(ctx.volume_id)
                    .await
                    .with_context(|| {
                        format!(
                            "Judge execution {child_execution_id}: workflow workspace {} of parent execution {parent_execution_id} not found",
                            ctx.volume_id
                        )
                    })?;
                if volume.ownership == VolumeOwnership::workflow(workflow_execution_id) {
                    parent_volumes.push(volume);
                }
            }
        }
        if parent_volumes.is_empty() {
            return Ok(Vec::new());
        }

        let gateway = self.nfs_gateway.as_ref().ok_or_else(|| {
            anyhow!(
                "Judge execution {} requires inherited worker volumes, but the NFS gateway is not configured",
                child_execution_id
            )
        })?;

        let parent_mount_contexts = gateway
            .volume_registry()
            .find_all_by_execution(parent_execution_id);
        if parent_mount_contexts.is_empty() {
            return Err(anyhow!(
                "Judge execution {} requires inherited worker volumes, but parent execution {} has no registered NFS mount contexts",
                child_execution_id,
                parent_execution_id
            ));
        }

        let mount_contexts_by_volume_id = parent_mount_contexts
            .into_iter()
            .map(|ctx| (ctx.volume_id, ctx))
            .collect::<std::collections::HashMap<_, _>>();

        let mut borrowed = Vec::with_capacity(parent_volumes.len());
        for source_volume in &parent_volumes {
            let parent_ctx = match mount_contexts_by_volume_id.get(&source_volume.id) {
                Some(ctx) => ctx,
                None => {
                    tracing::warn!(
                        "Skipping inherited volume '{}' ({}): no NFS mount context registered for parent execution {}",
                        source_volume.name,
                        source_volume.id,
                        parent_execution_id
                    );
                    continue;
                }
            };

            let mount_path = parent_ctx.mount_point.to_string_lossy().to_string();
            if !Self::is_workspace_mount(&mount_path) {
                return Err(anyhow!(
                    "Invalid inherited mount path '{}': all mounts must be /workspace or /workspace/*",
                    mount_path
                ));
            }

            borrowed.push((
                VolumeId::new(),
                source_volume.clone(),
                parent_ctx.mount_point.clone(),
            ));
        }

        if borrowed.is_empty() {
            return Ok(Vec::new());
        }

        let mut mounts = Vec::with_capacity(borrowed.len());
        let filer_url = self.filer_url();
        for (alias_volume_id, source_volume, mount_point) in borrowed {
            let mount =
                Self::build_borrowed_mount(tenant_id, alias_volume_id, mount_point, &filer_url)
                    .standing_for(source_volume.id);
            gateway.register_borrowed_volume(alias_volume_id, child_execution_id, source_volume);
            // The judge reads its worker's volume as its own manifest's
            // filesystem section allows (none: no access, Q-34), and never
            // writes it.
            let mut read_policy = FsalAccessPolicy::from_manifest(filesystem, &mount.mount_point);
            read_policy.write.clear();
            gateway.register_volume(VolumeRegistration {
                volume_id: alias_volume_id,
                execution_id: child_execution_id,
                workflow_execution_id: None,
                run_repository: None,
                container_uid: 1000,
                container_gid: 1000,
                policy: read_policy,
                mount_point: mount.mount_point.clone(),
                remote_path: mount.remote_path.clone(),
            });
            mounts.push(mount);
        }

        tracing::info!(
            "injecting {} read-only inherited worker volume(s) into judge execution {}",
            mounts.len(),
            child_execution_id
        );

        Ok(mounts)
    }

    pub async fn get_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<Execution> {
        self.repository
            .find_by_id_for_tenant(tenant_id, id)
            .await?
            .ok_or_else(|| anyhow!("Execution not found"))
    }

    pub async fn get_iterations_for_tenant(
        &self,
        tenant_id: &TenantId,
        exec_id: ExecutionId,
    ) -> Result<Vec<Iteration>> {
        let execution = self.get_execution_for_tenant(tenant_id, exec_id).await?;
        Ok(execution.iterations().to_vec())
    }

    /// What a cluster node does when a write finds one of its executions
    /// adopted by another node (ADR-152 D5.2): the execution's cancellation
    /// token is cancelled, so its supervisor stops and removes the
    /// container; the run's later writes affect no row, so nothing of it is
    /// recorded after the adopter ended it.
    pub fn fence_handler(&self) -> impl Fn(ExecutionId) + Send + Sync + 'static {
        let tokens = self.cancellation_tokens.clone();
        move |id| {
            if let Some(token) = tokens.get(&id) {
                token.cancel();
            }
        }
    }

    /// The runs this node has at work or is still starting, with the token
    /// that stops each. The starts are read first: one that ends meanwhile has
    /// its run among the others by then.
    fn runs_here(&self) -> std::collections::HashMap<ExecutionId, CancellationToken> {
        let mut runs: std::collections::HashMap<_, _> =
            self.starting.iter().map(|s| s.value().clone()).collect();
        let at_work = self.cancellation_tokens.iter();
        runs.extend(at_work.map(|run| (*run.key(), run.value().clone())));
        runs
    }

    /// How many runs this node has at work or is still starting.
    pub fn runs_here_count(&self) -> usize {
        self.runs_here().len()
    }

    /// Start no new execution here while `orders` says that an operator's
    /// drain of this node stands. The runs that go on are left to finish.
    pub fn follow_drain_orders(&self, orders: tokio::sync::watch::Receiver<bool>) -> Result<()> {
        self.drain_orders
            .set(orders)
            .map_err(|_| anyhow!("the drain orders are already followed"))
    }

    /// Whether this node is stopping, or drained by an operator.
    fn takes_no_new_work(&self) -> bool {
        self.draining.load(std::sync::atomic::Ordering::SeqCst)
            || self
                .drain_orders
                .get()
                .is_some_and(|ordered| *ordered.borrow())
    }

    /// Drain this node (ADR-152 D5.9): from now on no new execution starts
    /// here ([`NodeDraining`]), but for the children and the judges of work
    /// already begun; the runs this process supervises or is still starting
    /// get up to `timeout` to end; whatever is left then is ended as failed
    /// with [`crate::domain::execution::NODE_DRAINED_FAILURE_REASON`] (retryable, D5.8), its events
    /// published and its supervisor stopped. Returns how many ended by
    /// themselves and how many the drain ended.
    pub async fn drain(&self, timeout: std::time::Duration) -> DrainOutcome {
        self.draining
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let at_start = self.runs_here().len();
        tracing::info!(
            running = at_start,
            timeout_secs = timeout.as_secs(),
            "Draining: no new executions start here"
        );
        let deadline = tokio::time::Instant::now() + timeout;
        while !self.runs_here().is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        let left = self.runs_here();
        let ended = ended_within(
            crate::domain::node_config::END_LEFT_WITHIN,
            left.keys().map(|id| self.end_node_drained(*id)),
        )
        .await;
        for token in left.values() {
            token.cancel();
        }
        let outcome = DrainOutcome {
            ended_by_themselves: at_start.saturating_sub(ended),
            ended_by_drain: ended,
        };
        tracing::info!(?outcome, "Drain done");
        outcome
    }

    /// End the run `id`, left at the end of the drain, as `node_drained`.
    /// False when it could not be; the restart pass ends it then.
    async fn end_node_drained(&self, id: ExecutionId) -> bool {
        let mut execution = match self.repository.find_by_id_unscoped(id).await {
            Ok(Some(execution)) => execution,
            _ => return false,
        };
        let failed_iteration = execution.fail_node_drained();
        if execution.status != ExecutionStatus::Failed {
            return false;
        }
        let tenant_id = execution.tenant_id.clone();
        match self.repository.end_for_tenant(&tenant_id, &execution).await {
            Ok(true) => {}
            Ok(false) => return false,
            Err(e) => {
                tracing::warn!(execution_id = %id, error = %e, "Could not end a run at the end of the drain; the restart pass ends it");
                return false;
            }
        }
        publish_execution_failure(
            &self.event_bus,
            &execution,
            failed_iteration,
            execution.error.clone().unwrap_or_default(),
        );
        true
    }

    /// Cancels reach the owner of a run this node does not supervise
    /// (ADR-152 D5.4): `me` is this node, `forwarder` dials the owner.
    pub fn set_cluster_cancel(
        &self,
        me: crate::domain::cluster::NodeId,
        forwarder: Arc<dyn crate::application::cluster::CancelForwarder>,
    ) -> Result<()> {
        self.cluster_cancel
            .set(ClusterCancel { me, forwarder })
            .map_err(|_| anyhow!("cluster cancel is already set"))
    }

    /// New executions go to a peer with room when this node is full or
    /// draining (ADR-152 D5.3).
    pub fn set_cluster_placement(
        &self,
        placement: crate::application::cluster::ClusterPlacement,
    ) -> Result<()> {
        self.cluster_placement
            .set(placement)
            .map_err(|_| anyhow!("cluster placement is already set"))
    }

    /// ADR-152 D5.3: start a new execution on a peer when this node is full
    /// or draining. A failed forward starts it here under the id it was sent
    /// with: a peer that did claim it then fences this node's claim, so it
    /// never runs twice. A draining node refuses it then ([`NodeDraining`]).
    async fn place_on_peer(
        &self,
        agent_id: AgentId,
        input: &ExecutionInput,
        security_context_name: &str,
        identity: Option<&UserIdentity>,
    ) -> Placed {
        let Some(placement) = self.cluster_placement.get() else {
            return Placed::Here(None);
        };
        let draining = self.takes_no_new_work();
        let peer = match placement.choose(draining).await {
            Ok(Some(peer)) => peer,
            Ok(None) => return Placed::Here(None),
            Err(e) => {
                tracing::warn!(error = %e, "Placement could not read the cluster; starting here");
                return Placed::Here(None);
            }
        };
        let Ok(tenant_id) = Self::resolve_tenant_from_input(input) else {
            return Placed::Here(None);
        };
        let execution_id = ExecutionId::new();
        let start = crate::application::cluster::ForwardedStart {
            execution_id,
            agent_id,
            input: input.clone(),
            tenant_id,
            security_context_name: security_context_name.to_string(),
            caller: identity.cloned(),
        };
        match placement.forwarder.forward(&peer, &start).await {
            Ok(owner) => {
                metrics::counter!("aegis_cluster_executions_forwarded_total").increment(1);
                tracing::info!(execution_id = %execution_id, owner = %owner, draining, "Execution placed on a peer");
                Placed::OnPeer(execution_id)
            }
            Err(e) => {
                metrics::counter!("aegis_cluster_forward_failures_total").increment(1);
                tracing::warn!(execution_id = %execution_id, peer = %peer.node_id, error = %e, "Forward failed; starting here");
                Placed::Here(Some(execution_id))
            }
        }
    }

    /// On a cluster node, while a run is live: stop it when a cancel is
    /// recorded on it (ADR-152 D5.4), which is how a cancel whose forward
    /// never arrived still reaches its supervisor. Polls every
    /// [`RECORDED_CANCEL_POLL`] until the run ends (its token leaves the map).
    fn watch_recorded_cancel(&self, id: ExecutionId, token: CancellationToken) {
        if self.cluster_cancel.get().is_none() {
            return;
        }
        let repository = self.repository.clone();
        let tokens = self.cancellation_tokens.clone();
        let this = self.this.clone();
        tokio::spawn(async move {
            while tokens.contains_key(&id) && !token.is_cancelled() {
                tokio::select! {
                    _ = token.cancelled() => break,
                    _ = tokio::time::sleep(RECORDED_CANCEL_POLL) => {}
                }
                if matches!(repository.cancel_requested(id).await, Ok(true)) {
                    tracing::info!(execution_id = %id, "A cancel recorded on this run: stopping it");
                    token.cancel();
                    if let Some(service) = this.upgrade() {
                        if let Err(e) = service.carry_out_recorded_cancel(id).await {
                            tracing::warn!(execution_id = %id, error = %e, "A recorded cancel was not carried out in full");
                        }
                    }
                    break;
                }
            }
        });
    }

    /// Cancel the run `id`, on which a cancel is recorded, as one that was
    /// forwarded here is: its end is written and the runs below it are
    /// cancelled.
    async fn carry_out_recorded_cancel(&self, id: ExecutionId) -> Result<()> {
        let Some(execution) = self.repository.find_by_id_unscoped(id).await? else {
            return Ok(());
        };
        self.cancel_execution_for_tenant(&execution.tenant_id, id)
            .await
    }

    /// Cancel every unfinished run below `id`, at whatever depth, each as any
    /// other run is, so one another node owns is ended by its owner. Called
    /// once `id` itself has ended. The runs below are read again until none is
    /// new: one that is still going may start another until its own end is
    /// written. One that cannot be cancelled keeps no other from it, and is
    /// answered as a [`LeftBelow`](crate::application::cluster::LeftBelow).
    async fn cancel_below(&self, tenant_id: &TenantId, id: ExecutionId) -> Result<()> {
        use crate::application::cluster::LeftBelow;
        use futures::StreamExt;
        let mut tried = std::collections::HashSet::new();
        let mut left = Vec::new();
        loop {
            let below = match self
                .repository
                .unfinished_below_for_tenant(tenant_id, id)
                .await
            {
                Ok(below) => below,
                Err(e) => {
                    tracing::warn!(execution_id = %id, error = %e, "The runs below a cancelled one could not be read");
                    return Err(LeftBelow {
                        execution_id: id,
                        left,
                    }
                    .into());
                }
            };
            let new: Vec<_> = below.into_iter().filter(|b| tried.insert(*b)).collect();
            if new.is_empty() {
                break;
            }
            let cancels: Vec<_> = new
                .iter()
                .map(|child| self.cancel_child(tenant_id, id, *child))
                .collect();
            let cancelled: Vec<bool> = futures::stream::iter(cancels)
                .buffered(CANCELS_AT_ONCE)
                .collect()
                .await;
            left.extend(
                new.into_iter()
                    .zip(cancelled)
                    .filter(|(_, cancelled)| !*cancelled)
                    .map(|(child, _)| child),
            );
        }
        if left.is_empty() {
            return Ok(());
        }
        Err(LeftBelow {
            execution_id: id,
            left,
        }
        .into())
    }

    /// Cancel `child`, a run below the cancelled run `id`. `false` when it
    /// could not be.
    async fn cancel_child(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
        child: ExecutionId,
    ) -> bool {
        let error = match self.cancel_one(tenant_id, child).await {
            Ok(CancelledOne::ByOwner | CancelledOne::Here) => return true,
            // It has stopped; what its owner left below it is below `id` too,
            // and is tried from here.
            Err(e) if e.is::<crate::application::cluster::LeftBelow>() => return true,
            Ok(CancelledOne::EndNotWritten(e)) => e,
            Err(e) => e,
        };
        tracing::warn!(execution_id = %id, child_execution_id = %child, error = %error, "A run below a cancelled one could not be cancelled");
        false
    }

    /// How the workflow run `workflow_run`, if there is one, ended, where
    /// nothing more may start in it: it "was cancelled" or "has failed".
    async fn workflow_run_stopped(
        &self,
        tenant_id: &TenantId,
        workflow_run: Option<uuid::Uuid>,
    ) -> Result<Option<&'static str>> {
        let (Some(run), Some(workflow_executions)) = (workflow_run, &self.workflow_executions)
        else {
            return Ok(None);
        };
        let run = workflow_executions
            .find_by_id_for_tenant(tenant_id, ExecutionId(run))
            .await
            .context("reading whether the workflow execution was cancelled or has failed")?;
        Ok(run.and_then(|run| match run.status {
            ExecutionStatus::Cancelled => Some("was cancelled"),
            ExecutionStatus::Failed => Some("has failed"),
            _ => None,
        }))
    }

    /// Whether the run `id`, supervised here, was told to stop. Its record
    /// says so only once its end is written.
    fn was_told_to_stop(&self, id: ExecutionId) -> bool {
        self.cancellation_tokens
            .get(&id)
            .is_some_and(|token| token.is_cancelled())
    }

    /// Whether the run `id` may not go to work although it was just
    /// recorded: it has ended already, `parent` was told to stop, or `parent`
    /// or its workflow run was cancelled or has failed.
    async fn was_stopped_while_starting(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
        parent: Option<ExecutionId>,
        workflow_run: Option<uuid::Uuid>,
    ) -> Result<bool> {
        let own = self.repository.find_by_id_for_tenant(tenant_id, id).await?;
        if own.is_some_and(|run| run.is_completed()) {
            return Ok(true);
        }
        if let Some(parent) = parent {
            if self.was_told_to_stop(parent) {
                return Ok(true);
            }
            let parent = self
                .repository
                .find_by_id_for_tenant(tenant_id, parent)
                .await?;
            if parent.is_some_and(|run| {
                matches!(
                    run.status,
                    ExecutionStatus::Cancelled | ExecutionStatus::Failed
                )
            }) {
                return Ok(true);
            }
        }
        let stopped = self.workflow_run_stopped(tenant_id, workflow_run).await?;
        Ok(stopped.is_some())
    }

    /// The last step of a start, once the run is recorded and its `token` can
    /// be found. A cancel stops its run and writes its end first, and reads
    /// the runs below it after, so one that came while this run was being
    /// started either found this run, or is found here. What cannot be read
    /// stops the start.
    async fn stop_if_cancelled_while_starting(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
        agent_id: AgentId,
        parent: Option<ExecutionId>,
        workflow_run: Option<uuid::Uuid>,
        token: &CancellationToken,
    ) {
        match self
            .was_stopped_while_starting(tenant_id, id, parent, workflow_run)
            .await
        {
            Ok(false) => {}
            Ok(true) => {
                token.cancel();
                if let Err(e) = self.cancel_execution_for_tenant(tenant_id, id).await {
                    tracing::warn!(execution_id = %id, error = %e, "The cancel of a run that was cancelled while it started is left to its supervisor");
                }
            }
            Err(e) => {
                token.cancel();
                let reason = anyhow!(
                    "Not started: it could not be read whether it was cancelled meanwhile: {e}"
                );
                self.fail_unstarted(tenant_id, id, agent_id, reason).await;
            }
        }
    }

    /// Cancel the run `id` and every unfinished run below it. The work is
    /// done in a task of its own, on which the caller only waits: a caller
    /// that goes away cuts nothing short. When the run has stopped and one
    /// below it goes on, the error is a
    /// [`LeftBelow`](crate::application::cluster::LeftBelow).
    pub async fn cancel_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<()> {
        let Some(this) = self.this.upgrade() else {
            return self.cancel_in_full(tenant_id, id).await;
        };
        let tenant_id = tenant_id.clone();
        tokio::spawn(async move { this.cancel_in_full(&tenant_id, id).await })
            .await
            .context("the cancel's task did not finish")?
    }

    async fn cancel_in_full(&self, tenant_id: &TenantId, id: ExecutionId) -> Result<()> {
        let error = match self.cancel_one(tenant_id, id).await? {
            CancelledOne::ByOwner => return Ok(()),
            CancelledOne::Here => return self.cancel_below(tenant_id, id).await,
            CancelledOne::EndNotWritten(error) => error,
        };
        // The run was told to stop, so what it started is wanted no more,
        // whatever became of its own record.
        tracing::warn!(execution_id = %id, error = %error, "The end of a cancelled run could not be recorded");
        let below = match self.cancel_below(tenant_id, id).await {
            Ok(()) => "the runs below it were cancelled".to_string(),
            Err(e) => {
                tracing::warn!(execution_id = %id, error = %e, "Not every run below a cancelled one was cancelled");
                match e.downcast_ref::<crate::application::cluster::LeftBelow>() {
                    Some(below) if !below.left.is_empty() => format!(
                        "these runs below it could not be cancelled: {}",
                        below.named()
                    ),
                    _ => "the runs below it could not be read, so some may go on".to_string(),
                }
            }
        };
        Err(error.context(format!(
            "Execution {id} was told to stop, but its end could not be recorded; {below}. Cancel it again to try again."
        )))
    }

    /// Cancel the run `id` alone. An error says that it was not told to stop,
    /// or, as a [`LeftBelow`](crate::application::cluster::LeftBelow), that its
    /// owner stopped it and not every run below it.
    async fn cancel_one(&self, tenant_id: &TenantId, id: ExecutionId) -> Result<CancelledOne> {
        // The tenant is checked before the run is touched: a cancel naming a
        // tenant the execution is not in trips no other tenant's run.
        let execution = self.get_execution_for_tenant(tenant_id, id).await?;
        // ADR-152 D5.4: a run another node owns is cancelled by its owner.
        // The cancel is recorded first, so the owner stops it even when the
        // forward does not arrive; a run this process supervises, or one no
        // other node owns, is cancelled here as before.
        if let Some(cluster) = self.cluster_cancel.get() {
            if !execution.is_completed() && !self.cancellation_tokens.contains_key(&id) {
                if let Some(Some(owner)) = self.repository.request_cancel(tenant_id, id).await? {
                    if owner != cluster.me {
                        match cluster.forwarder.forward(owner, id, tenant_id).await {
                            Ok(true) => {
                                tracing::info!(execution_id = %id, owner = %owner, "Cancel forwarded to the owner")
                            }
                            Ok(false) => {
                                tracing::warn!(execution_id = %id, owner = %owner, "The owner does not run it; the recorded cancel stands");
                                return Ok(CancelledOne::Here);
                            }
                            Err(e) if e.is::<crate::application::cluster::LeftBelow>() => {
                                return Err(e);
                            }
                            Err(e) if e.is::<crate::application::cluster::OwnerCouldNotEnd>() => {
                                return Ok(CancelledOne::EndNotWritten(e));
                            }
                            Err(e) => {
                                tracing::warn!(execution_id = %id, owner = %owner, error = %e, "Cancel not forwarded; the owner stops it at its next check of the record")
                            }
                        }
                        return Ok(CancelledOne::ByOwner);
                    }
                }
            }
        }
        if let Some(token) = self.cancellation_tokens.get(&id) {
            token.cancel();
        }
        let ended = self.write_cancelled_end(tenant_id, id).await;

        // Cascade cancellation to any child swarm associated with this execution (BC-6).
        if let Some(ref port) = self.swarm_cancellation {
            if let Err(e) = port.cascade_cancel_for_execution(tenant_id, id).await {
                tracing::warn!(
                    "swarm cascade cancellation failed for execution {:?}: {}",
                    id,
                    e
                );
            }
        }

        // A start that put its token there after the look above is stopped by
        // it all the same.
        if let Err(e) = ended {
            // Its supervisor still has the end to write: until then the run
            // keeps its token, and a cancel, a drain and a fence reach it.
            if let Some(token) = self.cancellation_tokens.get(&id) {
                token.cancel();
            }
            return Ok(CancelledOne::EndNotWritten(e));
        }
        if let Some((_, token)) = self.cancellation_tokens.remove(&id) {
            token.cancel();
        }
        Ok(CancelledOne::Here)
    }

    /// Write the end of the run `id` as cancelled, and tell it, unless it has
    /// ended.
    async fn write_cancelled_end(&self, tenant_id: &TenantId, id: ExecutionId) -> Result<()> {
        // An execution that has already ended (completed, failed — by the
        // restart pass among others — or cancelled) keeps its terminal state
        // and reason, and a read after this cancel answers with them. So does
        // one that ends while this cancel is under way, by its supervisor
        // above all: whoever writes the end first tells it.
        let mut execution = self.get_execution_for_tenant(tenant_id, id).await?;
        if !execution.is_completed() {
            execution.error = failed_workflow_run_reason(
                self.workflow_executions.as_deref(),
                tenant_id,
                &execution,
            )
            .await;
            execution.status = ExecutionStatus::Cancelled;
            execution.ended_at = Some(Utc::now());
            if self
                .repository
                .end_for_tenant(tenant_id, &execution)
                .await?
            {
                self.event_bus
                    .publish_execution_event(ExecutionEvent::ExecutionCancelled {
                        execution_id: id,
                        agent_id: execution.agent_id,
                        reason: execution.error,
                        cancelled_at: Utc::now(),
                    });
            }
        }
        Ok(())
    }

    /// The last part of a child's start: its record is saved, its token put
    /// where a cancel finds it, whether it was cancelled meanwhile is read,
    /// and `run`, its supervisor's work, begins.
    async fn record_and_run(
        &self,
        start: ChildStart,
        run: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Result<()> {
        let ChildStart {
            tenant_id,
            child,
            parent,
            workflow_run,
            connections_dropped,
            token,
        } = start;
        self.repository.save_for_tenant(&tenant_id, &child).await?;

        self.event_bus
            .publish_execution_event(ExecutionEvent::ExecutionStarted {
                execution_id: child.id,
                agent_id: child.agent_id,
                started_at: Utc::now(),
                connections_dropped,
            });

        metrics::counter!("aegis_executions_total", "kind" => "child", "status" => "started")
            .increment(1);
        metrics::gauge!("aegis_execution_active").increment(1.0);

        self.cancellation_tokens.insert(child.id, token.clone());
        self.watch_recorded_cancel(child.id, token.clone());
        self.stop_if_cancelled_while_starting(
            &tenant_id,
            child.id,
            child.agent_id,
            Some(parent),
            workflow_run,
            &token,
        )
        .await;

        tokio::spawn(run);
        Ok(())
    }

    pub async fn list_executions_for_tenant(
        &self,
        tenant_id: &TenantId,
        agent_id: Option<AgentId>,
        workflow_id: Option<crate::domain::workflow::WorkflowId>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>> {
        if let Some(wid) = workflow_id {
            Ok(self
                .repository
                .find_by_workflow_for_tenant(tenant_id, wid, limit, offset)
                .await?)
        } else if let Some(aid) = agent_id {
            Ok(self
                .repository
                .find_by_agent_for_tenant(tenant_id, aid, limit, offset)
                .await?)
        } else {
            Ok(self
                .repository
                .find_recent_for_tenant(tenant_id, limit, offset)
                .await?)
        }
    }

    pub async fn delete_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<()> {
        if self.goes_on(tenant_id, id).await? {
            return Err(ExecutionError::NotEnded.into());
        }
        let below = self
            .repository
            .unfinished_below_for_tenant(tenant_id, id)
            .await?;
        if !below.is_empty() {
            return Err(ExecutionError::NotEndedBelow.into());
        }
        self.repository.delete_for_tenant(tenant_id, id).await?;
        // The store keeps a run whose status changed since it was read above.
        if self.goes_on(tenant_id, id).await? {
            return Err(ExecutionError::NotEnded.into());
        }
        Ok(())
    }

    /// Whether the tenant holds the execution and it has not ended.
    async fn goes_on(&self, tenant_id: &TenantId, id: ExecutionId) -> Result<bool> {
        let held = self.repository.find_by_id_for_tenant(tenant_id, id).await?;
        Ok(held.is_some_and(|run| !run.status.has_ended()))
    }

    /// The service, ready to use: shared, and holding its own handle so a
    /// run's preparation runs in a task of its own, finished however the
    /// start request ends.
    pub fn shared(self) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            this: this.clone(),
            ..self
        })
    }

    pub fn new(
        agent_service: Arc<dyn AgentLifecycleService>,
        volume_service: Arc<dyn VolumeService>,
        supervisor: Arc<Supervisor>,
        repository: Arc<dyn ExecutionRepository>,
        event_bus: Arc<EventBus>,
        config: Arc<crate::domain::node_config::NodeConfigManifest>,
    ) -> Self {
        Self {
            agent_service,
            volume_service,
            supervisor,
            repository,
            event_bus,
            config,
            nfs_gateway: None,
            runtime_registry: None,
            cancellation_tokens: Arc::new(dashmap::DashMap::new()),
            starting: Starts::default(),
            cluster_cancel: Arc::new(std::sync::OnceLock::new()),
            cluster_placement: Arc::new(std::sync::OnceLock::new()),
            draining: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            drain_orders: Arc::new(std::sync::OnceLock::new()),
            child_executor: std::sync::OnceLock::new(),
            context_bindings: std::sync::OnceLock::new(),
            run_profiles: std::sync::OnceLock::new(),
            run_repositories: std::sync::OnceLock::new(),
            run_trees: std::sync::OnceLock::new(),
            made_files: std::sync::OnceLock::new(),
            this: std::sync::Weak::new(),
            tool_router: None,
            cortex_client: None,
            rate_limit_enforcer: None,
            rate_limit_resolver: None,
            swarm_cancellation: None,
            seal_gateway_client: None,
            token_issuer: None,
            issued_session_store: None,
            output_handler_service: None,
            quota_service: None,
            judge_context: None,
            workflow_executions: None,
        }
    }

    /// Read each validation judge alias's context and output allowance from
    /// `source` (AEGIS ADR-131 U19): the daemon passes the node
    /// configuration's alias table, and every validation pipeline this
    /// service builds is given it.
    pub fn with_judge_context(
        mut self,
        source: Arc<dyn crate::domain::goal::JudgeContextSource>,
    ) -> Self {
        self.judge_context = Some(source);
        self
    }

    /// The gradient validation pipeline of `agent`'s manifest (ADR-017), for
    /// `execution_id`, its judges bounded by this service's judge context
    /// (AEGIS ADR-131 U19); `None` when the manifest declares no validation.
    fn validation_pipeline(
        &self,
        agent: &crate::domain::agent::Agent,
        execution_id: ExecutionId,
        tenant_id: &TenantId,
    ) -> Option<Arc<crate::domain::validation::ValidationPipeline>> {
        let validators = agent
            .manifest
            .spec
            .execution
            .as_ref()
            .and_then(|e| e.validation.as_ref())
            .filter(|v| !v.is_empty())?;
        let child_svc = self
            .child_executor
            .get()
            .cloned()
            .expect("child_executor not set; call set_child_execution_service() at startup");
        Some(Arc::new(build_validation_pipeline(
            validators,
            self.agent_service.clone(),
            child_svc,
            self.event_bus.clone(),
            execution_id,
            tenant_id.clone(),
            self.judge_context.clone(),
        )))
    }

    /// The workload an agent state of a workflow run acts for (AEGIS ADR-164
    /// W9): the one recorded on the workflow execution named by
    /// `workflow_execution_id` in the same tenant, when the start is not a
    /// person's own; otherwise none. Read with [`Self::acting_user_sub`]'s
    /// rule, so the two always name the same run.
    async fn acting_workload(
        &self,
        identity: Option<&UserIdentity>,
        tenant_id: &TenantId,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<Option<crate::domain::workload_identity_exchange::WorkloadInitiator>> {
        if person_sub(identity).is_some() {
            return Ok(None);
        }
        let (Some(workflow_execution_id), Some(workflow_executions)) =
            (workflow_execution_id, &self.workflow_executions)
        else {
            return Ok(None);
        };
        let workflow_execution = workflow_executions
            .find_by_id_for_tenant(
                tenant_id,
                crate::domain::execution::ExecutionId(workflow_execution_id),
            )
            .await
            .context("reading the workflow execution an agent state runs in")?;
        Ok(workflow_execution.and_then(|w| w.workload_initiator))
    }

    /// The key scopes an agent state of a workflow run carries (aa
    /// ITEM-417): those recorded on the workflow execution named by
    /// `workflow_execution_id` in the same tenant, when the start is not a
    /// person's own. A run with no record cannot say who started it, so its
    /// states hold no scope, never all of them.
    async fn workflow_key_scopes(
        &self,
        identity: Option<&UserIdentity>,
        tenant_id: &TenantId,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<Option<Vec<String>>> {
        let Some(workflow_execution_id) = workflow_execution_id else {
            return Ok(None);
        };
        if person_sub(identity).is_some() {
            return Ok(None);
        }
        let run = match &self.workflow_executions {
            Some(workflow_executions) => workflow_executions
                .find_by_id_for_tenant(
                    tenant_id,
                    crate::domain::execution::ExecutionId(workflow_execution_id),
                )
                .await
                .context("reading the workflow execution an agent state runs in")?,
            None => None,
        };
        Ok(match run {
            Some(run) => run.key_scopes,
            None => Some(Vec::new()),
        })
    }

    /// The person an agent execution acts for (AEGIS ADR-132's Update, G2;
    /// the coordinator's settlement (d)): the caller when the caller is a
    /// person; when it is a service account (the Temporal worker running an
    /// agent state), the person who started the workflow execution named by
    /// `workflow_execution_id` in the same tenant; otherwise none. A service
    /// account's own subject is never the acting user.
    async fn acting_user_sub(
        &self,
        identity: Option<&UserIdentity>,
        tenant_id: &TenantId,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<Option<String>> {
        if let Some(sub) = person_sub(identity) {
            return Ok(Some(sub));
        }
        let (Some(workflow_execution_id), Some(workflow_executions)) =
            (workflow_execution_id, &self.workflow_executions)
        else {
            return Ok(None);
        };
        let workflow_execution = workflow_executions
            .find_by_id_for_tenant(
                tenant_id,
                crate::domain::execution::ExecutionId(workflow_execution_id),
            )
            .await
            .context("reading the workflow execution an agent state runs in")?;
        Ok(workflow_execution.and_then(|w| w.initiating_user_sub))
    }

    /// The kind of identity an agent execution acts as (AEGIS
    /// security-audits/015): the caller's when the caller is a person; when
    /// it is a service account starting an agent state of the workflow
    /// execution named by `workflow_execution_id` in the same tenant, the
    /// kind that workflow's starter was recorded as; a service account
    /// naming no workflow is its own kind; no caller is none.
    async fn acting_identity_kind(
        &self,
        identity: Option<&UserIdentity>,
        tenant_id: &TenantId,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<Option<crate::domain::iam::IdentityKind>> {
        let Some(identity) = identity else {
            return Ok(None);
        };
        if !matches!(
            identity.identity_kind,
            crate::domain::iam::IdentityKind::ServiceAccount { .. }
        ) {
            return Ok(Some(identity.identity_kind.clone()));
        }
        let (Some(workflow_execution_id), Some(workflow_executions)) =
            (workflow_execution_id, &self.workflow_executions)
        else {
            return Ok(Some(identity.identity_kind.clone()));
        };
        let workflow_execution = workflow_executions
            .find_by_id_for_tenant(
                tenant_id,
                crate::domain::execution::ExecutionId(workflow_execution_id),
            )
            .await
            .context("reading the workflow execution an agent state runs in")?;
        Ok(workflow_execution.and_then(|w| w.initiating_identity_kind))
    }

    /// Read the workflow executions when a service account starts an agent
    /// state of a workflow, so the agent acts for the workflow's starter
    /// (AEGIS ADR-132's Update, G2).
    pub fn with_workflow_executions(
        mut self,
        repository: Arc<dyn crate::domain::repository::WorkflowExecutionRepository>,
    ) -> Self {
        self.workflow_executions = Some(repository);
        self
    }

    /// Attach a quota enforcement service for per-tenant concurrent execution limits (ADR-056).
    pub fn with_quota_service(
        mut self,
        quota_service: Arc<crate::application::tenant_quota::TenantQuotaService>,
    ) -> Self {
        self.quota_service = Some(quota_service);
        self
    }

    /// Attach an NFS gateway so volume contexts are registered before agent containers spawn.
    ///
    /// The supervisor then checks declared outputs through the gateway's FSAL,
    /// the path the container's own reads and writes take (AEGIS ADR-005,
    /// Update of 2026-10-06, O2).
    pub fn with_nfs_gateway(mut self, gateway: Arc<NfsGatewayService>) -> Self {
        let reader: Arc<dyn DeclaredOutputReader> = Arc::new(FsalOutputReader {
            fsal: gateway.fsal().clone(),
        });
        self.supervisor = Arc::new(self.supervisor.as_ref().clone().with_output_reader(reader));
        self.nfs_gateway = Some(gateway);
        self
    }

    /// Set the self-referential child execution service used by judge validators (ADR-016).
    ///
    /// Must be called from the composition root immediately after constructing the
    /// `Arc<StandardExecutionService>`, before any executions are started:
    ///
    /// ```rust,ignore
    /// let svc = Arc::new(StandardExecutionService::new(...));
    /// svc.set_child_execution_service(svc.clone());
    /// ```
    pub fn set_child_execution_service(&self, svc: Arc<dyn ExecutionService>) {
        // OnceLock silently ignores a second set; the service is wired once at startup.
        let _ = self.child_executor.set(svc);
    }

    /// Check every binding a start's dispatch chose against `source` (AEGIS
    /// ADR-132 Update (13) S11f, S11l): the person's own, in the tenant, of
    /// the provider its key names, Active. Wired once at startup, after the
    /// credential service exists.
    pub fn set_context_bindings(
        &self,
        source: Arc<dyn crate::application::credential_service::ToolCredentialSource>,
    ) {
        // OnceLock silently ignores a second set; the source is wired once at startup.
        let _ = self.context_bindings.set(source);
    }

    /// Read the profile a start's input names through `profiles` (AEGIS
    /// ADR-140 D6). Wired once at startup, after the profile service exists.
    pub fn set_profiles(
        &self,
        profiles: Arc<dyn crate::application::profile_service::RunProfiles>,
    ) {
        // OnceLock silently ignores a second set; the source is wired once at startup.
        let _ = self.run_profiles.set(profiles);
    }

    /// Prepare, mount and release a run's repositories through `repositories`
    /// (AEGIS ADR-136 G3 to G5). Wired once at startup, after the git
    /// repository service exists.
    pub fn set_repositories(
        &self,
        repositories: Arc<dyn crate::application::git_repo_service::RunRepositories>,
    ) {
        // OnceLock silently ignores a second set; the service is wired once at startup.
        let _ = self.run_repositories.set(repositories);
    }

    /// Mount a workflow run's tree in its agent states through `trees`
    /// (AEGIS ADR-147 C4). Wired once at startup, after the tool invocation
    /// service exists.
    pub fn set_trees(&self, trees: Arc<dyn crate::domain::run_tree::RunTrees>) {
        // OnceLock silently ignores a second set; the service is wired once at startup.
        let _ = self.run_trees.set(trees);
    }

    /// Keep the files a completed run made for its person through `made_files`
    /// (AEGIS ADR-005 I8). Wired once at startup, after the user volume
    /// service exists.
    pub fn set_made_files(
        &self,
        made_files: Arc<dyn crate::application::file_operations_service::KeepsMadeFiles>,
    ) {
        // OnceLock silently ignores a second set; the service is wired once at startup.
        let _ = self.made_files.set(made_files);
    }

    /// Attach a StandardRuntime registry for validated language+version → image resolution (ADR-043).
    /// Required when running StandardRuntime agents. Executions that use `language`+`version`
    /// without a configured registry will immediately fail with a clear error.
    pub fn with_runtime_registry(
        mut self,
        registry: Arc<crate::domain::runtime_registry::StandardRuntimeRegistry>,
    ) -> Self {
        self.runtime_registry = Some(registry);
        self
    }

    /// Attach a ToolRouter to validate that an agent's requested tools actually exist
    /// before spawning the container.
    pub fn with_tool_router(
        mut self,
        tool_router: Arc<crate::infrastructure::tool_router::ToolRouter>,
    ) -> Self {
        self.tool_router = Some(tool_router);
        self
    }

    /// Attach a Cortex port for Trajectory Consolidation (ADR-049).
    pub fn with_cortex_client(mut self, cortex_client: Arc<dyn CortexPatternPort>) -> Self {
        self.cortex_client = Some(cortex_client);
        self
    }

    /// Attach rate limiting enforcement for agent execution quotas (ADR-072).
    pub fn with_rate_limiting(
        mut self,
        enforcer: Arc<dyn crate::domain::rate_limit::RateLimitEnforcer>,
        resolver: Arc<dyn crate::domain::rate_limit::RateLimitPolicyResolver>,
    ) -> Self {
        self.rate_limit_enforcer = Some(enforcer);
        self.rate_limit_resolver = Some(resolver);
        self
    }

    /// Attach swarm cascade cancellation port (BC-6).
    pub fn with_swarm_cancellation(
        mut self,
        port: Arc<dyn crate::application::ports::SwarmCancellationPort>,
    ) -> Self {
        self.swarm_cancellation = Some(port);
        self
    }

    /// Attach SEAL gateway client and token issuer for session pre-creation (ADR-088 §A8).
    ///
    /// `do_start_execution()` generates an ephemeral Ed25519 keypair, mints a
    /// JWT, POSTs the session to the SEAL gateway, records it in core's own
    /// `seal_sessions` (`sessions`), and injects `AEGIS_SEAL_PRIVATE_KEY` +
    /// `AEGIS_SEAL_TOKEN` into the container environment. The issued token
    /// is then accepted by core's `/v1/seal/invoke`, like an attested one.
    pub fn with_seal_session_precreation(
        mut self,
        gateway_client: Arc<dyn crate::application::ports::SealGatewayClient>,
        token_issuer: Arc<dyn crate::application::ports::SecurityTokenIssuerPort>,
        sessions: Arc<dyn crate::domain::seal_session_repository::SealSessionRepository>,
        contexts: Arc<dyn crate::domain::security_context::repository::SecurityContextRepository>,
    ) -> Self {
        self.seal_gateway_client = Some(gateway_client);
        self.token_issuer = Some(token_issuer);
        self.issued_session_store = Some((sessions, contexts));
        self
    }

    /// Records the session a run is issued at start in core's own store
    /// (ADR-088 §A8): the run's agent, execution and tenant, its security
    /// context, the issued key and token, and the token's expiry. A context
    /// that is not declared is logged and nothing is recorded; the run still
    /// starts, and its process may attest. Any other failure is the caller's.
    #[allow(clippy::too_many_arguments)]
    async fn record_issued_session(
        &self,
        agent_id: AgentId,
        execution_id: ExecutionId,
        tenant_id: &TenantId,
        security_context: &str,
        public_key: Vec<u8>,
        token: &str,
        exp: Option<i64>,
    ) -> Result<()> {
        let Some((sessions, contexts)) = &self.issued_session_store else {
            return Ok(());
        };
        let context = contexts
            .find_by_name(security_context)
            .await
            .context("read the issued SEAL session's security context")?;
        let Some(context) = context else {
            tracing::warn!(
                execution_id = %execution_id,
                security_context,
                "The issued SEAL session's security context is not declared; the session is not recorded in core's store"
            );
            return Ok(());
        };
        let mut session = crate::domain::seal_session::SealSession::new(
            agent_id,
            execution_id,
            public_key,
            token.to_string(),
            context,
            tenant_id.clone(),
        )
        .with_attesting_credential(crate::domain::seal_session::AttestingCredential::Issued);
        if let Some(expires_at) = exp.and_then(|exp| chrono::DateTime::from_timestamp(exp, 0)) {
            session.expires_at = expires_at;
        }
        sessions
            .save(session)
            .await
            .context("record the issued SEAL session in core's store")
    }

    /// Attach an output handler service for post-execution egress dispatch (ADR-103).
    pub fn with_output_handler_service(
        mut self,
        service: Arc<dyn crate::application::output_handler_service::OutputHandlerService>,
    ) -> Self {
        self.output_handler_service = Some(service);
        self
    }
}

/// The subject of `identity` when it is a person (a consumer, a tenant member
/// or an operator) or a workload (AEGIS ADR-164 W9: its runs are recorded
/// under its subject), and `None` for a service account or no identity: a
/// service account never becomes the user an execution acts for (AEGIS
/// ADR-132's Update, G2).
pub fn person_sub(identity: Option<&UserIdentity>) -> Option<String> {
    identity.and_then(|id| match id.identity_kind {
        crate::domain::iam::IdentityKind::ServiceAccount { .. } => None,
        crate::domain::iam::IdentityKind::ConsumerUser { .. }
        | crate::domain::iam::IdentityKind::Operator { .. }
        | crate::domain::iam::IdentityKind::TenantUser { .. }
        // A workload's runs are recorded under its subject (AEGIS ADR-164
        // P4), which no person holds: its gated steps follow the run's
        // manifest, and the workspace's approvers answer an `ask` card.
        | crate::domain::iam::IdentityKind::Workload { .. } => Some(id.sub.clone()),
    })
}

/// The identity kind of `identity` when it is the person an execution acts
/// for ([`person_sub`]), recorded with them at start (AEGIS
/// security-audits/014 §5, B's caveat); `None` otherwise. A workflow's agent
/// state the worker starts acts for the workflow's starter; the workflow
/// execution records the starter's kind (`initiating_identity_kind`,
/// migration 097), but the agent state
/// records none, so its caller rebuilds as before.
pub(crate) fn person_kind(
    identity: Option<&UserIdentity>,
) -> Option<crate::domain::iam::IdentityKind> {
    person_sub(identity).and(identity.map(|id| id.identity_kind.clone()))
}

/// The identity an execution's user-scope rate limit is charged to (AEGIS
/// ADR-072 §1/2): the caller when it is not a service account; otherwise the
/// person the execution acts for (`acting_user_sub`: for a workflow's agent
/// state the Temporal worker starts, the workflow's starter), rebuilt as the
/// dispatch gateway rebuilds them (`dispatch.rs`; the policy resolver reads
/// their stored tier); none when no person started it, the tenant scope
/// still charging the run. A service account's own subject is never charged
/// (aegis-architecture W95).
pub(crate) fn rate_limited_person(
    identity: Option<&UserIdentity>,
    acting_user_sub: Option<&str>,
    tenant_id: &TenantId,
) -> Option<UserIdentity> {
    match identity {
        Some(id)
            if !matches!(
                id.identity_kind,
                crate::domain::iam::IdentityKind::ServiceAccount { .. }
            ) =>
        {
            Some(id.clone())
        }
        _ => acting_user_sub.map(|sub| UserIdentity {
            sub: sub.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: crate::domain::iam::IdentityKind::ConsumerUser {
                zaru_tier: crate::domain::iam::ZaruTier::Free,
                tenant_id: tenant_id.clone(),
            },
        }),
    }
}

#[cfg(test)]
mod rate_limited_person_tests {
    use super::*;
    use crate::domain::iam::{IdentityKind, ZaruTier};

    fn identity(sub: &str, identity_kind: IdentityKind) -> UserIdentity {
        UserIdentity {
            sub: sub.to_string(),
            realm_slug: "aegis-system".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind,
        }
    }

    /// W95: the Temporal worker's agent state charges the workflow's
    /// starter, rebuilt as a consumer whose tier the resolver reads; with no
    /// starter nobody is charged at user scope, never the service account.
    #[test]
    fn a_service_account_is_never_charged_its_starter_is() {
        let worker = identity(
            "service-account-aegis-temporal-worker",
            IdentityKind::ServiceAccount {
                client_id: "aegis-temporal-worker".to_string(),
            },
        );
        let tenant = TenantId::consumer();
        let charged = rate_limited_person(Some(&worker), Some("u-starter"), &tenant)
            .expect("the starter is charged");
        assert_eq!(charged.sub, "u-starter");
        assert!(matches!(
            charged.identity_kind,
            IdentityKind::ConsumerUser { .. }
        ));
        assert_eq!(rate_limited_person(Some(&worker), None, &tenant), None);
    }

    /// A person is charged as themselves.
    #[test]
    fn a_person_is_charged_as_themselves() {
        let person = identity(
            "u-person",
            IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Pro,
                tenant_id: TenantId::consumer(),
            },
        );
        assert_eq!(
            rate_limited_person(Some(&person), Some("u-person"), &TenantId::consumer()),
            Some(person)
        );
    }
}

/// A new execution refused because this node is draining (ADR-152 D5.9).
/// Retryable: another node takes it.
#[derive(Debug, thiserror::Error)]
#[error("this node is draining and starts no new executions; try again, another node takes it")]
pub struct NodeDraining;

/// Where placement put a new execution (ADR-152 D5.3).
enum Placed {
    /// A peer claimed it.
    OnPeer(ExecutionId),
    /// It starts here, under the id a failed forward used, if any.
    Here(Option<ExecutionId>),
}

/// Wait for `ends`, all at once and none for longer than `limit`: how many
/// ended what they were for. The database may not answer a stopping node.
async fn ended_within(
    limit: std::time::Duration,
    ends: impl IntoIterator<Item = impl std::future::Future<Output = bool>>,
) -> usize {
    let ends = ends
        .into_iter()
        .map(|end| async move { tokio::time::timeout(limit, end).await.unwrap_or(false) });
    let ended = futures::future::join_all(ends).await;
    ended.into_iter().filter(|ended| *ended).count()
}

/// What a drain did (ADR-152 D5.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrainOutcome {
    pub ended_by_themselves: usize,
    pub ended_by_drain: usize,
}

/// How often a live run on a cluster node reads whether a cancel was
/// recorded on it (ADR-152 D5.4).
pub const RECORDED_CANCEL_POLL: std::time::Duration = std::time::Duration::from_secs(5);

/// This node, and how a cancel reaches another owner (ADR-152 D5.4).
struct ClusterCancel {
    me: crate::domain::cluster::NodeId,
    forwarder: Arc<dyn crate::application::cluster::CancelForwarder>,
}

#[async_trait]
impl crate::application::cluster::OwnedExecutionCanceller for StandardExecutionService {
    async fn cancel_if_owned(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
    ) -> Result<bool> {
        // Supervised here, the local cancel stops the container. One that has
        // ended keeps its end, and what is unfinished below it is cancelled.
        let here = self.cancellation_tokens.contains_key(&execution_id)
            || self
                .get_execution_for_tenant(tenant_id, execution_id)
                .await?
                .is_completed();
        if here {
            self.cancel_execution_for_tenant(tenant_id, execution_id)
                .await?;
        }
        Ok(here)
    }
}

#[cfg(test)]
#[path = "execution_cancel_children_tests.rs"]
mod cancel_children_tests;

#[cfg(test)]
#[path = "execution_remote_tools_tests.rs"]
mod remote_tools_tests;

#[cfg(test)]
#[path = "execution_issued_session_tests.rs"]
mod issued_session_tests;

#[cfg(test)]
#[path = "execution_single_end_tests.rs"]
mod single_end_tests;

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;
    use crate::application::nfs_gateway::EventBusPublisher;
    use crate::domain::agent::{
        Agent, AgentManifest, AgentSpec, ImagePullPolicy, ManifestMetadata, RuntimeConfig,
        TaskConfig, VolumeSpec,
    };
    use crate::domain::execution::ExecutionInput;
    use crate::domain::repository::{AgentRepository, ExecutionRepository, VolumeRepository};
    use crate::domain::runtime::{
        AgentRuntime, InstanceId, InstanceStatus, RuntimeConfig as WorkerRuntimeConfig, TaskInput,
        TaskOutput,
    };
    use crate::domain::storage::StorageProvider;
    use crate::domain::tenant::TenantId as CoreTenantId;
    use crate::domain::volume::{StorageClass, Volume, VolumeBackend};
    use crate::infrastructure::event_bus::EventBus;
    use crate::infrastructure::repositories::{
        InMemoryAgentRepository, InMemoryExecutionRepository, InMemoryVolumeRepository,
    };
    use crate::infrastructure::storage::LocalHostStorageProvider;
    use anyhow::Result;
    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    pub(super) struct TestRuntime {
        pub(super) spawned: Mutex<Vec<WorkerRuntimeConfig>>,
        executed_inputs: Mutex<Vec<TaskInput>>,
        /// Set: a run started from then on goes on and never ends.
        pub(super) never_ends: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl AgentRuntime for TestRuntime {
        async fn spawn(&self, config: WorkerRuntimeConfig) -> Result<InstanceId, RuntimeError> {
            self.spawned.lock().unwrap().push(config);
            Ok(InstanceId::new("test-instance"))
        }

        async fn execute(
            &self,
            _id: &InstanceId,
            input: TaskInput,
        ) -> Result<TaskOutput, RuntimeError> {
            self.executed_inputs.lock().unwrap().push(input);
            if self.never_ends.load(std::sync::atomic::Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            Ok(TaskOutput {
                result: serde_json::Value::String("ok".to_string()),
                logs: Vec::new(),
                tool_calls: Vec::new(),
                exit_code: 0,
                trajectory: vec![],
            })
        }

        async fn terminate(&self, _id: &InstanceId) -> Result<(), RuntimeError> {
            Ok(())
        }

        async fn status(&self, _id: &InstanceId) -> Result<InstanceStatus, RuntimeError> {
            Ok(InstanceStatus {
                id: InstanceId::new("test-instance"),
                state: "running".to_string(),
                uptime_seconds: 0,
                memory_usage_mb: 0,
                cpu_usage_percent: 0.0,
            })
        }
    }

    #[derive(Clone)]
    pub(super) struct TestVolumeService {
        pub(super) volumes: HashMap<VolumeId, Volume>,
    }

    /// The workspace volumes the worker provisioned (CreateWorkspaceVolume)
    /// for the workflow executions `workflow_step_input` names, by id. Every
    /// `TestVolumeService` answers them after its own volumes, as the volume
    /// repository answers every replica: an agent state mounts only a
    /// recorded workspace of its own run (AEGIS ITEM-176). Each id is fresh,
    /// so tests running at once never share one.
    static PROVISIONED_WORKSPACES: Mutex<Option<HashMap<VolumeId, Volume>>> = Mutex::new(None);

    /// Record `volume_id` as the workspace the worker provisioned for
    /// `workflow_execution_id` in the consumer tenant, at the storage path
    /// CreateWorkspaceVolume answers for it.
    fn provision_workspace(volume_id: VolumeId, workflow_execution_id: uuid::Uuid) {
        let tenant_id = CoreTenantId::consumer();
        let mut volume = Volume::new(
            format!("workspace-{workflow_execution_id}"),
            tenant_id.clone(),
            StorageClass::ephemeral_hours(1),
            VolumeBackend::SeaweedFS {
                filer_endpoint: FilerEndpoint::new("http://localhost:8888").unwrap(),
                remote_path: format!("/aegis/volumes/{tenant_id}/{volume_id}"),
            },
            256 * 1024 * 1024,
            VolumeOwnership::workflow(workflow_execution_id),
        )
        .unwrap();
        volume.id = volume_id;
        PROVISIONED_WORKSPACES
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .insert(volume_id, volume);
    }

    #[async_trait]
    impl VolumeService for TestVolumeService {
        async fn create_volume(
            &self,
            _name: String,
            _tenant_id: TenantId,
            _storage_class: StorageClass,
            _size_limit_mb: u64,
            _ownership: VolumeOwnership,
        ) -> Result<VolumeId> {
            anyhow::bail!("not used in test")
        }

        async fn get_volume(&self, id: VolumeId) -> Result<Volume> {
            self.volumes
                .get(&id)
                .cloned()
                .or_else(|| {
                    PROVISIONED_WORKSPACES
                        .lock()
                        .unwrap()
                        .as_ref()
                        .and_then(|provisioned| provisioned.get(&id).cloned())
                })
                .ok_or_else(|| anyhow!("volume {id} not found"))
        }

        async fn list_volumes_by_tenant(&self, tenant_id: TenantId) -> Result<Vec<Volume>> {
            Ok(self
                .volumes
                .values()
                .filter(|volume| volume.tenant_id == tenant_id)
                .cloned()
                .collect())
        }

        async fn list_volumes_by_ownership(
            &self,
            ownership: &VolumeOwnership,
        ) -> Result<Vec<Volume>> {
            Ok(self
                .volumes
                .values()
                .filter(|volume| &volume.ownership == ownership)
                .cloned()
                .collect())
        }

        async fn attach_volume(
            &self,
            _volume_id: VolumeId,
            _instance_id: crate::domain::runtime::InstanceId,
            _mount_point: PathBuf,
            _access_mode: AccessMode,
        ) -> Result<VolumeMount> {
            anyhow::bail!("not used in test")
        }

        async fn detach_volume(
            &self,
            _volume_id: VolumeId,
            _instance_id: crate::domain::runtime::InstanceId,
        ) -> Result<()> {
            anyhow::bail!("not used in test")
        }

        async fn delete_volume(&self, _volume_id: VolumeId) -> Result<()> {
            anyhow::bail!("not used in test")
        }

        async fn get_volume_usage(&self, _volume_id: VolumeId) -> Result<u64> {
            anyhow::bail!("not used in test")
        }

        async fn cleanup_expired_volumes(&self) -> Result<usize> {
            anyhow::bail!("not used in test")
        }

        async fn create_volumes_for_execution(
            &self,
            _execution_id: ExecutionId,
            _tenant_id: TenantId,
            _volume_specs: &[VolumeSpec],
            _storage_mode: &str,
        ) -> Result<Vec<Volume>> {
            anyhow::bail!("not used in test")
        }

        async fn persist_external_volume(
            &self,
            _volume_id: VolumeId,
            _name: String,
            _tenant_id: TenantId,
            _remote_path: String,
            _size_limit_bytes: u64,
            _ownership: VolumeOwnership,
        ) -> Result<()> {
            Ok(())
        }
    }

    pub(super) fn make_agent(name: &str, role: Option<&str>, mount_path: Option<&str>) -> Agent {
        let mut labels = HashMap::new();
        if let Some(role) = role {
            labels.insert("role".to_string(), role.to_string());
        }

        Agent::new(AgentManifest {
            api_version: "100monkeys.ai/v1".to_string(),
            kind: "Agent".to_string(),
            metadata: ManifestMetadata {
                name: name.to_string(),
                version: "1.0.0".to_string(),
                description: Some(format!("{name} description")),
                labels,
                annotations: HashMap::new(),
            },
            spec: AgentSpec {
                runtime: RuntimeConfig {
                    language: None,
                    version: None,
                    image: Some(format!("ghcr.io/example/{name}:latest")),
                    image_pull_policy: ImagePullPolicy::IfNotPresent,
                    isolation: "docker".to_string(),
                    model: "default".to_string(),
                    temperature: None,
                },
                task: Some(TaskConfig {
                    instruction: Some(format!("Run the {name} task")),
                    prompt_template: None,
                    input_data: None,
                }),
                context: Vec::new(),
                contexts: Vec::new(),
                execution: None,
                security: None,
                default_schedule: None,
                tools: Vec::new(),
                env: HashMap::new(),
                volumes: mount_path
                    .map(|path| {
                        vec![VolumeSpec {
                            name: "workspace".to_string(),
                            storage_class: "persistent".to_string(),
                            volume_type: "hostPath".to_string(),
                            provider: None,
                            config: None,
                            mount_path: path.to_string(),
                            access_mode: "read-write".to_string(),
                            size_limit: "1Gi".to_string(),
                            ttl_hours: None,
                        }]
                    })
                    .unwrap_or_default(),
                advanced: None,
                input_schema: None,
                security_context: None,
                output_handler: None,
                program: None,
                profile: None,
            },
        })
    }

    fn make_parent_execution(agent_id: AgentId) -> Execution {
        Execution::new(
            agent_id,
            ExecutionInput {
                intent: Some("parent".to_string()),
                input: serde_json::json!({ "tenant_id": "zaru-consumer" }),
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: None,
                attachments: Vec::new(),
            },
            1,
            "aegis-system-operator".to_string(),
        )
    }

    /// Hands on every trajectory it is given to store.
    struct RecordingCortexPort(tokio::sync::mpsc::UnboundedSender<StoreTrajectoryPatternCommand>);

    #[async_trait]
    impl CortexPatternPort for RecordingCortexPort {
        async fn store_trajectory_pattern(
            &self,
            request: StoreTrajectoryPatternCommand,
        ) -> anyhow::Result<()> {
            let _ = self.0.send(request);
            Ok(())
        }
    }

    /// A trajectory is stored with the tenant whose execution took it.
    #[tokio::test]
    async fn a_trajectory_is_stored_as_its_executions_tenants() {
        let mut exec = make_parent_execution(AgentId::new());
        exec.input.intent = Some("write a file".to_string());
        exec.tenant_id = CoreTenantId::new("other-tenant".to_string()).unwrap();
        exec.start_iteration("try".to_string()).unwrap();
        exec.store_iteration_trajectory(
            1,
            vec![crate::domain::execution::TrajectoryStep {
                tool_name: "fs.write".to_string(),
                arguments_json: "{}".to_string(),
                status: "succeeded".to_string(),
                result_json: None,
                error: None,
            }],
        )
        .unwrap();
        let (sender, mut stored) = tokio::sync::mpsc::unbounded_channel();
        let cortex: Option<Arc<dyn CortexPatternPort>> =
            Some(Arc::new(RecordingCortexPort(sender)));

        StandardExecutionService::store_trajectory_in_cortex(&cortex, &exec);

        let command = tokio::time::timeout(std::time::Duration::from_secs(5), stored.recv())
            .await
            .expect("no trajectory was stored within 5 s")
            .expect("no trajectory was stored");
        assert_eq!(command.tenant_id, "other-tenant");
    }

    /// What the trajectory of a run started with `intent` is stored under, or
    /// `None` when it is not stored.
    async fn stored_signature(intent: Option<&str>) -> Option<String> {
        let mut exec = make_parent_execution(AgentId::new());
        exec.input.intent = intent.map(str::to_string);
        exec.start_iteration("try".to_string()).unwrap();
        let step = crate::domain::execution::TrajectoryStep {
            tool_name: "fs.write".to_string(),
            arguments_json: "{}".to_string(),
            status: "succeeded".to_string(),
            result_json: None,
            error: None,
        };
        exec.store_iteration_trajectory(1, vec![step]).unwrap();
        let (sender, mut stored) = tokio::sync::mpsc::unbounded_channel();
        let cortex: Option<Arc<dyn CortexPatternPort>> =
            Some(Arc::new(RecordingCortexPort(sender)));

        StandardExecutionService::store_trajectory_in_cortex(&cortex, &exec);
        // The channel closes once nothing is left that could store.
        drop(cortex);

        tokio::time::timeout(std::time::Duration::from_secs(5), stored.recv())
            .await
            .expect("the channel neither answered nor closed within 5 s")
            .map(|command| command.task_signature)
    }

    /// A trajectory is filed under the known words of its task, in one order,
    /// so tasks of the same kind meet whatever else each of them says.
    #[tokio::test]
    async fn a_trajectory_is_stored_under_the_known_words_of_its_task() {
        let long = "Fix the failing tests for Quillon Ltd in /srv/quillon/file.py, \
                    then mail ada@quillon.example about order 48213";
        let stored = stored_signature(Some(long)).await;
        assert_eq!(stored.as_deref(), Some("fail fix mail order test"));

        let short = stored_signature(Some("order: mail, test, fix what FAILED")).await;
        assert_eq!(short, stored);
    }

    /// The tool steps of every run are kept: a task with no known word is
    /// filed under `other`.
    #[tokio::test]
    async fn a_trajectory_whose_task_has_no_known_word_is_stored_as_other() {
        for intent in [None, Some(""), Some("Quillon 48213 /srv/file")] {
            let stored = stored_signature(intent).await;
            assert_eq!(stored.as_deref(), Some("other"), "{intent:?}");
        }
    }

    /// Refuses every trajectory, as Cortex does one that is too large.
    struct RefusingCortexPort;

    #[async_trait]
    impl CortexPatternPort for RefusingCortexPort {
        async fn store_trajectory_pattern(
            &self,
            _request: StoreTrajectoryPatternCommand,
        ) -> anyhow::Result<()> {
            anyhow::bail!("the texts are 70000 bytes")
        }
    }

    /// zaru ITEM-2428: the log line of a trajectory that was not stored names
    /// the execution and Cortex's reason, which holds the size, and quotes
    /// neither its task nor its steps.
    #[test]
    fn a_trajectory_that_is_not_stored_is_logged_with_the_reason() {
        let mut exec = make_parent_execution(AgentId::new());
        exec.input.intent = Some("write a file".to_string());
        exec.start_iteration("try".to_string()).unwrap();
        let step = crate::domain::execution::TrajectoryStep {
            tool_name: "fs.write".to_string(),
            arguments_json: "marked-argument".to_string(),
            status: "succeeded".to_string(),
            result_json: None,
            error: None,
        };
        exec.store_iteration_trajectory(1, vec![step]).unwrap();
        let cortex: Option<Arc<dyn CortexPatternPort>> = Some(Arc::new(RefusingCortexPort));

        let ((), log) = crate::presentation::test_log_capture::capture_logs(async {
            StandardExecutionService::store_trajectory_in_cortex(&cortex, &exec);
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
        });

        let line = log
            .lines()
            .find(|line| line.contains("trajectory"))
            .expect("a line about the trajectory");
        let expected = [
            format!("execution_id={}", exec.id.0),
            "steps=1".to_string(),
            "the texts are 70000 bytes".to_string(),
        ];
        for part in expected {
            assert!(line.contains(&part), "{part} is not in: {line}");
        }
        assert!(!line.contains("marked-argument"), "{line}");
        // Core sends the arguments without their values, so a count of its
        // own taken here would name a size Cortex never saw.
        assert!(!line.contains(" bytes="), "{line}");
    }

    /// A validator that answers a score, stops with the error it makes, or
    /// is still at work when the execution's time limit passes.
    enum ScoreOrStop {
        Score(f64),
        Stop(fn() -> anyhow::Error),
        Outlast,
    }

    #[async_trait]
    impl crate::domain::validation::GradientValidator for ScoreOrStop {
        async fn validate(
            &self,
            _ctx: &crate::domain::validation::ValidationContext,
        ) -> Result<crate::domain::validation::GradientResult> {
            match self {
                Self::Score(score) => Ok(crate::domain::validation::GradientResult {
                    score: *score,
                    confidence: 0.9,
                    reasoning: "scored".to_string(),
                    signals: vec![],
                    metadata: HashMap::new(),
                }),
                Self::Stop(stop) => Err(stop()),
                Self::Outlast => std::future::pending().await,
            }
        }
    }

    /// Run one try whose validators are `validators`, in order, and answer the
    /// error it ended with, the stored execution and whether a validation
    /// event was published.
    async fn one_try_validated_by(validators: Vec<ScoreOrStop>) -> (String, Execution, bool) {
        use crate::domain::validation::{ValidationPipeline, ValidatorEntry, ValidatorKind};

        let repo: Arc<InMemoryExecutionRepository> = Arc::new(InMemoryExecutionRepository::new());
        let bus = Arc::new(EventBus::new(64));
        let exec = make_parent_execution(AgentId::new());
        let tenant_id = exec.tenant_id.clone();
        repo.save_for_tenant(&tenant_id, &exec).await.unwrap();
        let monitor = Arc::new(ExecutionMonitor {
            execution_id: exec.id,
            agent_id: exec.agent_id,
            tenant_id: tenant_id.clone(),
            repository: repo.clone(),
            event_bus: bus.clone(),
        });
        let mut receiver = bus.subscribe();
        let config = WorkerRuntimeConfig {
            language: "python".to_string(),
            version: "3.12".to_string(),
            isolation: "process".to_string(),
            env: HashMap::new(),
            issued_env: Default::default(),
            image_pull_policy: ImagePullPolicy::IfNotPresent,
            container_uid: 1000,
            container_gid: 1000,
            resources: crate::domain::runtime::ResourceLimits {
                cpu_millis: None,
                memory_bytes: None,
                disk_bytes: None,
                timeout_seconds: None,
            },
            execution: crate::domain::agent::ExecutionStrategy {
                max_retries: 1,
                ..Default::default()
            },
            volumes: Vec::new(),
            keep_container_on_failure: false,
            image: "python:3.12".to_string(),
            bootstrap_path: None,
            execution_id: exec.id,
            workflow_execution_id: None,
            program_files: Vec::new(),
            program_input: None,
            filesystem: None,
        };
        let pipeline = ValidationPipeline::new(
            validators
                .into_iter()
                .map(|validator| ValidatorEntry {
                    kind: ValidatorKind::Semantic,
                    validator: Box::new(validator),
                    min_score: 0.7,
                    min_confidence: 0.0,
                })
                .collect(),
        );

        let ended = Supervisor::new(Arc::new(TestRuntime::default()))
            .run_loop(
                config,
                exec.input.clone(),
                1,
                monitor,
                CancellationToken::new(),
                Some(Arc::new(pipeline)),
            )
            .await
            .expect_err("a stopped validation passes no try")
            .to_string();

        let mut validation_event = false;
        while let Ok(event) = receiver.try_recv() {
            validation_event |=
                matches!(event, DomainEvent::Execution(ExecutionEvent::Validation(_)));
        }
        let stored = repo
            .find_by_id_for_tenant(&tenant_id, exec.id)
            .await
            .unwrap()
            .unwrap();
        (ended, stored, validation_event)
    }

    fn a_judge_fault() -> anyhow::Error {
        crate::domain::validation::JudgeFault {
            judge_agent: "second-judge".to_string(),
            ran: true,
            reason: "the output is not JSON".to_string(),
            output: "fine".to_string(),
        }
        .into()
    }

    fn a_judges_time_limit() -> anyhow::Error {
        crate::domain::validation::ValidationStopped(
            "Judge 'second-judge' timed out after 2 seconds".to_string(),
        )
        .into()
    }

    /// aegis-architecture ITEM-676 (DEC-17 clause 3): a validator that stops
    /// with an error takes nothing from the ones before it. Their scores are
    /// stored on the iteration; the execution ends as it did, and no
    /// validation is announced, because none was finished.
    #[tokio::test]
    async fn the_scores_before_a_validator_that_errors_are_stored() {
        type Stop = fn() -> anyhow::Error;
        let stops: [(Stop, &str); 2] = [
            (a_judge_fault, "judge fault: judge agent 'second-judge'"),
            (
                a_judges_time_limit,
                "the last attempt failed validation: Judge 'second-judge' timed out after 2 seconds",
            ),
        ];
        for (stop, ending) in stops {
            let (ended, stored, validation_event) =
                one_try_validated_by(vec![ScoreOrStop::Score(0.85), ScoreOrStop::Stop(stop)]).await;

            assert!(ended.contains(ending), "the run ended with: {ended}");
            assert!(!validation_event, "a stopped validation is not announced");
            let results = stored.iterations[0]
                .validation_results
                .as_ref()
                .expect("the first validator's result is stored");
            let scores: Vec<(f64, f64)> = results
                .gradients
                .iter()
                .map(|g| (g.score, g.confidence))
                .collect();
            assert_eq!(scores, vec![(0.85, 0.9)]);
        }
    }

    /// A first validator that errors leaves nothing to store.
    #[tokio::test]
    async fn a_first_validator_that_errors_stores_no_results() {
        let (_, stored, validation_event) =
            one_try_validated_by(vec![ScoreOrStop::Stop(a_judge_fault)]).await;
        assert!(stored.iterations[0].validation_results.is_none());
        assert!(!validation_event);
    }

    /// aegis-architecture ITEM-678 (DEC-17 clause 3): the execution's own time
    /// limit, passing while a validator is at work, takes nothing from the
    /// validators before it. The execution still ends as timed out, and no
    /// validation is announced.
    #[tokio::test(start_paused = true)]
    async fn the_scores_before_the_executions_time_limit_are_stored() {
        let (ended, stored, validation_event) =
            one_try_validated_by(vec![ScoreOrStop::Score(0.85), ScoreOrStop::Outlast]).await;

        assert!(
            ended.starts_with("Execution timed out after "),
            "the run ended with: {ended}"
        );
        assert!(!validation_event, "a stopped validation is not announced");
        let results = stored.iterations[0]
            .validation_results
            .as_ref()
            .expect("the first validator's result is stored");
        assert!(results.stopped, "no verdict on the iteration was reached");
        let scores: Vec<(f64, f64)> = results
            .gradients
            .iter()
            .map(|g| (g.score, g.confidence))
            .collect();
        assert_eq!(scores, vec![(0.85, 0.9)]);
    }

    /// A first validator the time limit cuts off leaves nothing to store.
    #[tokio::test(start_paused = true)]
    async fn a_first_validator_the_time_limit_cuts_off_stores_no_results() {
        let (_, stored, validation_event) = one_try_validated_by(vec![ScoreOrStop::Outlast]).await;
        assert!(stored.iterations[0].validation_results.is_none());
        assert!(!validation_event);
    }

    /// `RefinementApplied` carries the refinement recorded on the failed
    /// iteration (its `code_changes`) where there is one, and the empty diff
    /// as before where there is none.
    #[tokio::test]
    async fn refinement_applied_carries_the_iterations_refinement() {
        use crate::domain::supervisor::SupervisorObserver;
        use crate::infrastructure::event_bus::DomainEvent;

        const SENTENCE: &str = "Your previous answer exceeded the model provider's time limit: \
             the provider ended it after 120.5 s, before it finished, so none of it was kept. \
             Answer this time with a tool call that runs a program to compute the result; do \
             not write the computed result in your text.";
        let repo: Arc<InMemoryExecutionRepository> = Arc::new(InMemoryExecutionRepository::new());
        let bus = Arc::new(EventBus::new(64));
        let agent_id = AgentId::new();

        for (refinement, expected) in [(Some(SENTENCE), SENTENCE), (None, "")] {
            let mut exec = make_parent_execution(agent_id);
            exec.start_iteration("try".to_string()).unwrap();
            if let Some(sentence) = refinement {
                exec.store_refinement(
                    1,
                    crate::domain::execution::CodeDiff {
                        file_path: String::new(),
                        diff: sentence.to_string(),
                    },
                )
                .unwrap();
            }
            let tenant_id = exec.tenant_id.clone();
            repo.save_for_tenant(&tenant_id, &exec).await.unwrap();
            let monitor = ExecutionMonitor {
                execution_id: exec.id,
                agent_id,
                tenant_id,
                repository: repo.clone(),
                event_bus: bus.clone(),
            };
            let mut receiver = bus.subscribe();
            monitor
                .on_iteration_fail(1, "Execution failed: the model call failed")
                .await;
            let diff = loop {
                match receiver.recv().await.unwrap() {
                    DomainEvent::Execution(ExecutionEvent::RefinementApplied {
                        code_diff,
                        iteration_number,
                        ..
                    }) => {
                        assert_eq!(iteration_number, 1);
                        break code_diff.diff;
                    }
                    _ => continue,
                }
            };
            assert_eq!(
                diff, expected,
                "RefinementApplied must carry the iteration's refinement where set and the empty diff otherwise"
            );
        }
    }

    /// AEGIS ADR-141, Update of 2026-10-14, R2: a try its clock ended is
    /// recorded exhausted by the monitor, with the history the next try is
    /// opened from, and `RefinementApplied` carries that history.
    #[tokio::test]
    async fn an_exhausted_try_is_recorded_and_its_refinement_carries_the_history() {
        use crate::domain::supervisor::SupervisorObserver;
        use crate::infrastructure::event_bus::DomainEvent;

        let repo: Arc<InMemoryExecutionRepository> = Arc::new(InMemoryExecutionRepository::new());
        let bus = Arc::new(EventBus::new(64));
        let agent_id = AgentId::new();
        let mut exec = make_parent_execution(agent_id);
        exec.start_iteration("try".to_string()).unwrap();
        exec.store_iteration_trajectory(
            1,
            vec![crate::domain::execution::TrajectoryStep {
                tool_name: "fs.write".to_string(),
                arguments_json: serde_json::json!({"path": "/workspace/a.py", "content": "x"})
                    .to_string(),
                status: "succeeded".to_string(),
                result_json: None,
                error: None,
            }],
        )
        .unwrap();
        let tenant_id = exec.tenant_id.clone();
        repo.save_for_tenant(&tenant_id, &exec).await.unwrap();
        let monitor = ExecutionMonitor {
            execution_id: exec.id,
            agent_id,
            tenant_id: tenant_id.clone(),
            repository: repo.clone(),
            event_bus: bus.clone(),
        };
        let mut receiver = bus.subscribe();
        monitor
            .on_iteration_exhausted(1, crate::domain::execution::ExhaustedBy::Clock)
            .await;
        monitor
            .on_iteration_fail(1, "Execution failed: Execution timed out after 900 seconds")
            .await;
        let constructed = loop {
            match receiver.recv().await.unwrap() {
                DomainEvent::Execution(ExecutionEvent::RefinementApplied {
                    constructed, ..
                }) => break constructed,
                _ => continue,
            }
        };
        let stored = repo
            .find_by_id_for_tenant(&tenant_id, exec.id)
            .await
            .unwrap()
            .unwrap()
            .iterations[0]
            .exhausted
            .clone();
        let mut complaints = Vec::new();
        match &stored {
            Some(crate::domain::execution::Exhaustion {
                by: crate::domain::execution::ExhaustedBy::Clock,
                constructed: Some(history),
            }) if history.files == ["/workspace/a.py"] && history.calls == 1 => {}
            other => complaints.push(format!("the iteration's end is {other:?}")),
        }
        if constructed != stored.and_then(|e| e.constructed) {
            complaints.push(format!("RefinementApplied carried {constructed:?}"));
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    pub(super) async fn wait_for_spawn(runtime: &TestRuntime) -> WorkerRuntimeConfig {
        for _ in 0..20 {
            if let Some(config) = runtime.spawned.lock().unwrap().last().cloned() {
                return config;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("runtime spawn was not observed");
    }

    /// AEGIS ADR-131 U19: every validation pipeline the service builds is
    /// given the judge context the service was given, so a judge's room is
    /// its alias's from the alias table, not the stated default. An output of
    /// 100,000 characters is above the default's 24,576 bytes and within
    /// production's `judge` (256,000 and 16,384).
    #[tokio::test]
    async fn validation_pipelines_are_bounded_by_the_judge_context_the_service_is_given() {
        let tenant_id = CoreTenantId::consumer();
        let mut worker = make_agent("worker", None, None);
        worker.manifest.spec.execution = Some(crate::domain::agent::ExecutionStrategy {
            validation: Some(vec![crate::domain::agent::ValidatorSpec::Semantic {
                judge_agent: "output-judge".to_string(),
                criteria: "the output answers the task".to_string(),
                min_score: 0.7,
                min_confidence: 0.0,
                timeout_seconds: 1,
            }]),
            ..Default::default()
        });
        let mut judge = make_agent("output-judge", Some("judge"), None);
        judge.manifest.spec.runtime.model = "judge".to_string();
        let providers: Vec<crate::domain::node_config::LLMProviderConfig> = serde_yaml::from_str(
            "- name: workers-ai\n  type: openai-compatible\n  endpoint: https://example.invalid/v1\n  \
             models:\n    - {alias: judge, model: gemma, capabilities: [chat], context_window: 256000, max_output_tokens: 16384}\n",
        )
        .unwrap();
        let table = Arc::new(crate::domain::goal::AliasTableJudgeContext::from_providers(
            &providers,
        ));

        async fn service_with(
            tenant_id: &CoreTenantId,
            worker: &Agent,
            judge: &Agent,
            source: Option<Arc<crate::domain::goal::AliasTableJudgeContext>>,
        ) -> Arc<StandardExecutionService> {
            let agent_repo = Arc::new(InMemoryAgentRepository::new());
            agent_repo.save_for_tenant(tenant_id, worker).await.unwrap();
            agent_repo.save_for_tenant(tenant_id, judge).await.unwrap();
            let runtime = Arc::new(TestRuntime::default());
            let mut service = StandardExecutionService::new(
                agent_repo,
                Arc::new(TestVolumeService {
                    volumes: HashMap::new(),
                }),
                Arc::new(Supervisor::new(runtime)),
                Arc::new(InMemoryExecutionRepository::new()),
                Arc::new(EventBus::new(16)),
                Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
            );
            if let Some(source) = source {
                service = service.with_judge_context(source);
            }
            let service = Arc::new(service);
            service.set_child_execution_service(service.clone());
            service
        }
        let ctx = crate::domain::validation::ValidationContext {
            task: "answer the task".to_string(),
            output: "a".repeat(100_000),
            exit_code: 0,
            stderr: String::new(),
            worker_mounts: vec![],
            tool_trajectory: vec![],
            policy_violations: vec![],
        };
        let too_large = |result: Result<crate::domain::validation::ValidationPipelineResult>| {
            result.err().and_then(|e| {
                e.chain()
                    .find_map(|c| c.downcast_ref::<crate::domain::validation::JudgeFault>())
                    .filter(|f| f.reason.contains("The input is too large to judge: "))
                    .map(|f| f.reason.clone())
            })
        };

        let unwired = service_with(&tenant_id, &worker, &judge, None).await;
        let pipeline = unwired
            .validation_pipeline(&worker, ExecutionId::new(), &tenant_id)
            .expect("the worker declares validation");
        let reason = too_large(pipeline.validate(&ctx).await.map_err(|s| s.error))
            .expect("without the table the judge is bounded by the stated default");
        assert!(
            reason.contains("against a limit of 24576 bytes."),
            "{reason}"
        );

        let wired = service_with(&tenant_id, &worker, &judge, Some(table)).await;
        let pipeline = wired
            .validation_pipeline(&worker, ExecutionId::new(), &tenant_id)
            .expect("the worker declares validation");
        assert_eq!(
            too_large(pipeline.validate(&ctx).await.map_err(|s| s.error)),
            None,
            "with the alias table a 100,000-character output fits the judge's model"
        );
    }

    /// aegis-architecture ITEM-297 (DEC-72 CLAUSE-672, CLAUSE-675): an agent
    /// execution whose limit cannot be checked is refused, retryably: the
    /// limit fails closed, never open.
    #[tokio::test]
    async fn an_agent_execution_whose_rate_limit_cannot_be_checked_is_refused() {
        use crate::domain::rate_limit::test_support::{
            unchecked_in, Broken, Exhausted, TenAMinute, Unresolvable,
        };
        use crate::domain::rate_limit::{
            RateLimitEnforcer, RateLimitPolicyResolver, RateLimitResourceType,
        };
        let cases: Vec<(Arc<dyn RateLimitEnforcer>, Arc<dyn RateLimitPolicyResolver>)> = vec![
            (Arc::new(Exhausted), Arc::new(Unresolvable)),
            (Arc::new(Broken), Arc::new(TenAMinute)),
        ];
        for (enforcer, resolver) in cases {
            let runtime = Arc::new(TestRuntime::default());
            let service = StandardExecutionService::new(
                Arc::new(InMemoryAgentRepository::new()),
                Arc::new(TestVolumeService {
                    volumes: HashMap::new(),
                }),
                Arc::new(Supervisor::new(runtime)),
                Arc::new(InMemoryExecutionRepository::new()),
                Arc::new(EventBus::new(16)),
                Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
            )
            .with_rate_limiting(enforcer, resolver);

            let refused = service
                .start_execution_with_id(
                    crate::domain::execution::ExecutionId::new(),
                    crate::domain::agent::AgentId::new(),
                    ExecutionInput {
                        intent: Some("say hello".to_string()),
                        input: serde_json::json!({ "tenant_id": "zaru-consumer" }),
                        workspace_volume_id: None,
                        workspace_volume_mount_path: None,
                        workspace_remote_path: None,
                        workflow_execution_id: None,
                        attachments: Vec::new(),
                    },
                    "zaru-free".to_string(),
                    None,
                )
                .await
                .expect_err("an execution whose limit cannot be checked is refused");

            let unchecked = unchecked_in(&refused)
                .unwrap_or_else(|| panic!("the refusal is not the unchecked one: {refused}"));
            assert_eq!(
                unchecked.resource_type,
                RateLimitResourceType::AgentExecution
            );
        }
    }

    /// aegis-architecture ITEM-297: a start refused at the person's limit,
    /// used up or not checked, started nothing, so the tenant is given its
    /// charge back.
    #[tokio::test]
    async fn an_agent_execution_refused_at_its_person_gives_the_tenants_charge_back() {
        use crate::domain::iam::{IdentityKind, ZaruTier};
        use crate::domain::rate_limit::test_support::{TenAMinute, TenantThenNotThePerson};
        use crate::domain::rate_limit::RateLimitScope;
        let tenant = RateLimitScope::Tenant {
            tenant_id: TenantId::consumer(),
        };
        let person = UserIdentity {
            sub: "a-person".to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Free,
                tenant_id: TenantId::consumer(),
            },
        };
        for used_up in [false, true] {
            let enforcer = Arc::new(TenantThenNotThePerson {
                used_up,
                ..Default::default()
            });
            let service = StandardExecutionService::new(
                Arc::new(InMemoryAgentRepository::new()),
                Arc::new(TestVolumeService {
                    volumes: HashMap::new(),
                }),
                Arc::new(Supervisor::new(Arc::new(TestRuntime::default()))),
                Arc::new(InMemoryExecutionRepository::new()),
                Arc::new(EventBus::new(16)),
                Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
            )
            .with_rate_limiting(enforcer.clone(), Arc::new(TenAMinute));

            service
                .start_execution_with_id(
                    crate::domain::execution::ExecutionId::new(),
                    crate::domain::agent::AgentId::new(),
                    ExecutionInput {
                        intent: Some("say hello".to_string()),
                        input: serde_json::json!({ "tenant_id": "zaru-consumer" }),
                        workspace_volume_id: None,
                        workspace_volume_mount_path: None,
                        workspace_remote_path: None,
                        workflow_execution_id: None,
                        attachments: Vec::new(),
                    },
                    "zaru-free".to_string(),
                    Some(&person),
                )
                .await
                .expect_err("the person's limit refuses the start");

            assert_eq!(*enforcer.charged.lock().unwrap(), vec![tenant.clone()]);
            assert_eq!(
                *enforcer.given_back.lock().unwrap(),
                vec![tenant.clone()],
                "used up: {used_up}"
            );
        }
    }

    /// AEGIS ADR-072 §9 (aegis-architecture ITEM-83): an agent execution an
    /// exhausted window refuses answers the typed refusal, carrying the
    /// resource, the window, its limit, what is left and the retry time, so
    /// the REST answer can be 429 with its headers rather than a 500.
    #[tokio::test]
    async fn a_rate_limited_agent_execution_answers_the_typed_refusal() {
        use crate::domain::rate_limit::test_support::{refusal_in, Exhausted, TenAMinute};
        use crate::domain::rate_limit::{RateLimitBucket, RateLimitResourceType};
        let runtime = Arc::new(TestRuntime::default());
        let service = StandardExecutionService::new(
            Arc::new(InMemoryAgentRepository::new()),
            Arc::new(TestVolumeService {
                volumes: HashMap::new(),
            }),
            Arc::new(Supervisor::new(runtime)),
            Arc::new(InMemoryExecutionRepository::new()),
            Arc::new(EventBus::new(16)),
            Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
        )
        .with_rate_limiting(Arc::new(Exhausted), Arc::new(TenAMinute));

        let refused = service
            .start_execution_with_id(
                crate::domain::execution::ExecutionId::new(),
                crate::domain::agent::AgentId::new(),
                ExecutionInput {
                    intent: Some("say hello".to_string()),
                    input: serde_json::json!({ "tenant_id": "zaru-consumer" }),
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                },
                "zaru-free".to_string(),
                None,
            )
            .await
            .expect_err("an exhausted window refuses the execution");

        let limit = refusal_in(&refused).unwrap_or_else(|| {
            panic!("the refusal carries no rate limit, only the sentence: {refused}")
        });
        assert_eq!(
            (
                &limit.resource_type,
                limit.bucket,
                limit.limit,
                limit.remaining,
                limit.retry_after_seconds
            ),
            (
                &RateLimitResourceType::AgentExecution,
                Some(RateLimitBucket::PerMinute),
                10,
                0,
                42
            )
        );
        assert_eq!(
            refused.to_string(),
            "Rate limit exceeded: this workspace's limit of agent runs a minute (10) is reached. \
             Try again in 42 seconds."
        );
    }

    #[tokio::test]
    async fn judge_inherits_parent_explicit_volumes_as_read_only_mounts() {
        let tenant_id = CoreTenantId::consumer();
        let mut parent_agent = make_agent("worker", None, Some("/workspace/project"));
        // AEGIS ADR-005 O4: a tool-less agent with a read-write volume is refused.
        parent_agent.manifest.spec.tools = vec!["cmd.run".to_string()];
        let judge_agent = make_agent("judge", Some("judge"), None);
        let parent_execution = make_parent_execution(parent_agent.id);

        let storage_root = tempfile::tempdir().unwrap();
        let storage_provider: Arc<dyn StorageProvider> =
            Arc::new(LocalHostStorageProvider::new(storage_root.path()).unwrap());
        let volume_repository: Arc<dyn VolumeRepository> =
            Arc::new(InMemoryVolumeRepository::new());
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let nfs_gateway = Arc::new(NfsGatewayService::new(
            storage_provider.clone(),
            volume_repository,
            Arc::new(EventBusPublisher::new(event_bus.clone())),
            Some(0),
        ));

        let mut parent_volume = Volume::new(
            "workspace".to_string(),
            tenant_id.clone(),
            StorageClass::persistent(),
            VolumeBackend::HostPath {
                path: PathBuf::from("/tmp/worker-volume"),
            },
            1024 * 1024,
            VolumeOwnership::execution(parent_execution.id),
        )
        .unwrap();
        parent_volume.mark_available().unwrap();

        nfs_gateway.register_volume(VolumeRegistration {
            volume_id: parent_volume.id,
            execution_id: parent_execution.id,
            workflow_execution_id: None,
            run_repository: None,
            container_uid: 1000,
            container_gid: 1000,
            policy: FsalAccessPolicy {
                read: vec!["/**".to_string()],
                write: vec!["/**".to_string()],
            },
            mount_point: PathBuf::from("/workspace/project"),
            remote_path: String::new(),
        });

        let agent_repo = Arc::new(InMemoryAgentRepository::new());
        agent_repo
            .save_for_tenant(&tenant_id, &parent_agent)
            .await
            .unwrap();
        agent_repo
            .save_for_tenant(&tenant_id, &judge_agent)
            .await
            .unwrap();

        let execution_repo: Arc<dyn ExecutionRepository> =
            Arc::new(InMemoryExecutionRepository::new());
        execution_repo
            .save_for_tenant(&tenant_id, &parent_execution)
            .await
            .unwrap();

        let runtime = Arc::new(TestRuntime::default());
        let supervisor = Arc::new(Supervisor::new(runtime.clone()));
        let volume_service = Arc::new(TestVolumeService {
            volumes: HashMap::from([(parent_volume.id, parent_volume.clone())]),
        });

        let service = StandardExecutionService::new(
            agent_repo,
            volume_service,
            supervisor,
            execution_repo,
            event_bus,
            Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
        )
        .with_nfs_gateway(nfs_gateway.clone());

        let child_execution_id = service
            .start_child_execution(
                judge_agent.id,
                ExecutionInput {
                    intent: Some("judge".to_string()),
                    input: serde_json::json!({ "tenant_id": "zaru-consumer" }),
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                },
                parent_execution.id,
            )
            .await
            .unwrap();

        let spawned = wait_for_spawn(runtime.as_ref()).await;
        // A child's container is given no bound for the bootstrap's wait
        // either (AEGIS ADR-040); the supervisor bounds its iterations.
        assert!(
            !spawned.env.contains_key("AEGIS_ITERATION_TIMEOUT_SECONDS"),
            "env: {:?}",
            spawned.env
        );
        assert!(!spawned.env.contains_key("AEGIS_LLM_TIMEOUT_SECONDS"));
        assert_eq!(spawned.volumes.len(), 1);
        assert_eq!(
            spawned.volumes[0].mount_point,
            PathBuf::from("/workspace/project")
        );
        assert_eq!(spawned.volumes[0].access_mode, AccessMode::ReadOnly);
        assert!(
            !spawned.volumes[0].remote_path.starts_with("/aegis/seal/"),
            "judge should no longer mount via the SEAL proxy path"
        );

        assert_ne!(spawned.volumes[0].volume_id, parent_volume.id);
        assert_eq!(
            spawned.volumes[0].stored_volume_id(),
            parent_volume.id,
            "the judge's mount does not say whose volume it is of"
        );

        // The judge's end takes away its own registration of the alias and
        // leaves the worker's registration of the worker's volume.
        let registry = nfs_gateway.volume_registry();
        for _ in 0..200 {
            if registry
                .find_all_by_execution(child_execution_id)
                .is_empty()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            registry
                .find_all_by_execution(child_execution_id)
                .is_empty(),
            "the judge's registrations outlived its end"
        );
        assert!(
            registry.holds(parent_volume.id, parent_execution.id),
            "the judge's end took the worker's registration of its volume"
        );
    }

    #[tokio::test]
    async fn judge_fails_fast_when_parent_has_provisioned_volumes_but_no_nfs_gateway() {
        let tenant_id = CoreTenantId::consumer();
        let mut parent_agent = make_agent("worker", None, Some("/workspace/project"));
        // AEGIS ADR-005 O4: a tool-less agent with a read-write volume is refused.
        parent_agent.manifest.spec.tools = vec!["cmd.run".to_string()];
        let judge_agent = make_agent("judge", Some("judge"), None);
        let parent_execution = make_parent_execution(parent_agent.id);

        // Create a provisioned volume owned by the parent execution so the
        // new provisioned-volume-driven path does NOT exit early.
        let mut parent_volume = Volume::new(
            "workspace".to_string(),
            tenant_id.clone(),
            StorageClass::persistent(),
            VolumeBackend::HostPath {
                path: PathBuf::from("/tmp/worker-volume"),
            },
            1024 * 1024,
            VolumeOwnership::execution(parent_execution.id),
        )
        .unwrap();
        parent_volume.mark_available().unwrap();

        let agent_repo = Arc::new(InMemoryAgentRepository::new());
        agent_repo
            .save_for_tenant(&tenant_id, &parent_agent)
            .await
            .unwrap();
        agent_repo
            .save_for_tenant(&tenant_id, &judge_agent)
            .await
            .unwrap();

        let execution_repo = Arc::new(InMemoryExecutionRepository::new());
        execution_repo
            .save_for_tenant(&tenant_id, &parent_execution)
            .await
            .unwrap();

        let runtime = Arc::new(TestRuntime::default());
        let supervisor = Arc::new(Supervisor::new(runtime));
        // No NFS gateway configured, but provisioned volumes exist →
        // should fail with "NFS gateway is not configured".
        let service = StandardExecutionService::new(
            agent_repo,
            Arc::new(TestVolumeService {
                volumes: HashMap::from([(parent_volume.id, parent_volume)]),
            }),
            supervisor,
            execution_repo.clone(),
            Arc::new(EventBus::with_default_capacity()),
            Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
        );

        let err = service
            .start_child_execution(
                judge_agent.id,
                ExecutionInput {
                    intent: Some("judge".to_string()),
                    input: serde_json::json!({ "tenant_id": "zaru-consumer" }),
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                },
                parent_execution.id,
            )
            .await
            .unwrap_err();

        assert!(
            err.to_string().contains("NFS gateway is not configured"),
            "expected NFS gateway error, got: {err}"
        );
        let executions = execution_repo
            .find_recent_for_tenant(&tenant_id, 10, 0)
            .await
            .unwrap();
        assert_eq!(executions.len(), 1);
        assert_eq!(executions[0].id, parent_execution.id);
    }

    /// The service lists a tenant's executions by offset, newest first:
    /// all of them and one agent's, the rows after the first `offset`
    /// (row `executions-list-no-offset-2026-10-21`).
    #[tokio::test]
    async fn list_executions_for_tenant_answers_the_rows_after_the_offset() {
        let tenant_id = CoreTenantId::for_consumer_user("lister").unwrap();
        let agent = AgentId::new();
        let other = AgentId::new();
        let execution_repo = Arc::new(InMemoryExecutionRepository::new());
        let mut all = Vec::new();
        let mut mine = Vec::new();
        for i in 0..6 {
            let owner = if i % 2 == 0 { agent } else { other };
            let mut execution = make_parent_execution(owner);
            execution.tenant_id = tenant_id.clone();
            execution.started_at = chrono::DateTime::from_timestamp(1_760_000_000 + i, 0).unwrap();
            execution_repo
                .save_for_tenant(&tenant_id, &execution)
                .await
                .unwrap();
            all.push(execution.id);
            if owner == agent {
                mine.push(execution.id);
            }
        }
        all.reverse();
        mine.reverse();
        let service = StandardExecutionService::new(
            Arc::new(InMemoryAgentRepository::new()),
            Arc::new(TestVolumeService {
                volumes: HashMap::new(),
            }),
            Arc::new(Supervisor::new(Arc::new(TestRuntime::default()))),
            execution_repo,
            Arc::new(EventBus::new(16)),
            Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
        );
        let ids = |rows: Vec<Execution>| rows.iter().map(|e| e.id).collect::<Vec<_>>();
        let recent = ids(service
            .list_executions_for_tenant(&tenant_id, None, None, 2, 2)
            .await
            .unwrap());
        let agents = ids(service
            .list_executions_for_tenant(&tenant_id, Some(agent), None, 2, 1)
            .await
            .unwrap());
        println!("all, limit 2, offset 2: {recent:?}; agent, limit 2, offset 1: {agents:?}");
        assert_eq!(recent, all[2..4].to_vec());
        assert_eq!(agents, mine[1..3].to_vec());
    }

    /// Mock OutputHandlerService for regression tests.
    struct MockOutputHandlerService {
        result: Mutex<
            Result<Option<String>, crate::application::output_handler_service::OutputHandlerError>,
        >,
    }

    impl MockOutputHandlerService {
        fn returning_ok(output: Option<String>) -> Self {
            Self {
                result: Mutex::new(Ok(output)),
            }
        }

        fn returning_err(msg: &str) -> Self {
            Self {
                result: Mutex::new(Err(
                    crate::application::output_handler_service::OutputHandlerError::Failed(
                        msg.to_string(),
                    ),
                )),
            }
        }
    }

    #[async_trait]
    impl crate::application::output_handler_service::OutputHandlerService for MockOutputHandlerService {
        async fn invoke(
            &self,
            _config: &crate::domain::output_handler::OutputHandlerConfig,
            _final_output: &str,
            _execution_id: Option<&ExecutionId>,
            _tenant_id: &TenantId,
            _intent: Option<&str>,
            _workflow_execution_id: Option<uuid::Uuid>,
        ) -> Result<Option<String>, crate::application::output_handler_service::OutputHandlerError>
        {
            let mut guard = self.result.lock().unwrap();
            // Replace with Err to prevent accidental reuse — tests should only invoke once.
            std::mem::replace(
                &mut *guard,
                Err(
                    crate::application::output_handler_service::OutputHandlerError::Failed(
                        "already consumed".to_string(),
                    ),
                ),
            )
        }
    }

    fn make_agent_with_output_handler(
        name: &str,
        handler: crate::domain::output_handler::OutputHandlerConfig,
    ) -> Agent {
        let mut agent = make_agent(name, None, None);
        agent.manifest.spec.output_handler = Some(handler);
        agent
    }

    /// Wait for the first ExecutionCompleted or ExecutionFailed event on the bus.
    /// The receiver must be created BEFORE triggering the execution.
    async fn wait_for_terminal_event(
        receiver: &mut crate::infrastructure::event_bus::EventReceiver,
    ) -> ExecutionEvent {
        for _ in 0..200 {
            if let Ok(Ok(crate::infrastructure::event_bus::DomainEvent::Execution(ev))) =
                tokio::time::timeout(std::time::Duration::from_millis(50), receiver.recv()).await
            {
                match &ev {
                    ExecutionEvent::ExecutionCompleted { .. }
                    | ExecutionEvent::ExecutionFailed { .. } => return ev,
                    _ => {}
                }
            }
        }
        panic!("timed out waiting for terminal execution event");
    }

    #[tokio::test]
    async fn output_handler_success_replaces_final_output_in_completed_event() {
        let tenant_id = CoreTenantId::consumer();
        let handler = crate::domain::output_handler::OutputHandlerConfig::Agent {
            agent_id: "formatter".to_string(),
            input_template: None,
            timeout_seconds: None,
            required: false,
        };
        let agent = make_agent_with_output_handler("worker", handler);
        let agent_id = agent.id;

        let agent_repo = Arc::new(InMemoryAgentRepository::new());
        agent_repo
            .save_for_tenant(&tenant_id, &agent)
            .await
            .unwrap();

        let execution_repo: Arc<dyn ExecutionRepository> =
            Arc::new(InMemoryExecutionRepository::new());

        let runtime = Arc::new(TestRuntime::default());
        let supervisor = Arc::new(Supervisor::new(runtime.clone()));
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let volume_service = Arc::new(TestVolumeService {
            volumes: HashMap::new(),
        });

        let mock_handler = Arc::new(MockOutputHandlerService::returning_ok(Some(
            "FORMATTED OUTPUT".to_string(),
        )));

        let service = StandardExecutionService::new(
            agent_repo,
            volume_service,
            supervisor,
            execution_repo,
            event_bus.clone(),
            Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
        )
        .with_output_handler_service(mock_handler);

        // Subscribe BEFORE starting execution so we don't miss events.
        let mut receiver = event_bus.subscribe();

        let _exec_id = service
            .start_execution(
                agent_id,
                ExecutionInput {
                    intent: Some("test".to_string()),
                    input: serde_json::json!({ "tenant_id": "zaru-consumer" }),
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                },
                "test-ctx".to_string(),
                None,
            )
            .await
            .unwrap();

        let event = wait_for_terminal_event(&mut receiver).await;
        match event {
            ExecutionEvent::ExecutionCompleted { final_output, .. } => {
                assert_eq!(
                    final_output, "FORMATTED OUTPUT",
                    "ExecutionCompleted should carry the output handler's formatted result"
                );
            }
            other => panic!(
                "Expected ExecutionCompleted with formatted output, got: {:?}",
                other
            ),
        }
    }

    #[tokio::test]
    async fn required_output_handler_failure_publishes_execution_failed() {
        let tenant_id = CoreTenantId::consumer();
        let handler = crate::domain::output_handler::OutputHandlerConfig::Agent {
            agent_id: "formatter".to_string(),
            input_template: None,
            timeout_seconds: None,
            required: true,
        };
        let agent = make_agent_with_output_handler("worker", handler);
        let agent_id = agent.id;

        let agent_repo = Arc::new(InMemoryAgentRepository::new());
        agent_repo
            .save_for_tenant(&tenant_id, &agent)
            .await
            .unwrap();

        let execution_repo: Arc<dyn ExecutionRepository> =
            Arc::new(InMemoryExecutionRepository::new());

        let runtime = Arc::new(TestRuntime::default());
        let supervisor = Arc::new(Supervisor::new(runtime.clone()));
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let volume_service = Arc::new(TestVolumeService {
            volumes: HashMap::new(),
        });

        let mock_handler = Arc::new(MockOutputHandlerService::returning_err("handler crashed"));

        let service = StandardExecutionService::new(
            agent_repo,
            volume_service,
            supervisor,
            execution_repo,
            event_bus.clone(),
            Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
        )
        .with_output_handler_service(mock_handler);

        // Subscribe BEFORE starting execution so we don't miss events.
        let mut receiver = event_bus.subscribe();

        let _exec_id = service
            .start_execution(
                agent_id,
                ExecutionInput {
                    intent: Some("test".to_string()),
                    input: serde_json::json!({ "tenant_id": "zaru-consumer" }),
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                },
                "test-ctx".to_string(),
                None,
            )
            .await
            .unwrap();

        let event = wait_for_terminal_event(&mut receiver).await;
        match event {
            ExecutionEvent::ExecutionFailed { reason, .. } => {
                assert!(
                    reason.contains("Output handler failed"),
                    "Expected failure reason to mention output handler, got: {reason}"
                );
            }
            other => panic!(
                "Expected ExecutionFailed when required output handler fails, got: {:?}",
                other
            ),
        }
    }

    #[test]
    fn extract_context_overrides_rejects_reserved_keys() {
        let err = StandardExecutionService::extract_context_overrides(&serde_json::json!({
            "context_overrides": {
                "instruction": "nope"
            }
        }))
        .unwrap_err();

        assert!(err
            .to_string()
            .contains("Context override key 'instruction' is reserved"));
    }

    #[test]
    fn extract_context_overrides_accepts_object_values() {
        let overrides = StandardExecutionService::extract_context_overrides(&serde_json::json!({
            "context_overrides": {
                "repo": "aegis",
                "metadata": {
                    "owner": "100monkeys"
                }
            }
        }))
        .unwrap();

        assert_eq!(overrides.get("repo"), Some(&serde_json::json!("aegis")));
        assert_eq!(
            overrides.get("metadata"),
            Some(&serde_json::json!({ "owner": "100monkeys" }))
        );
    }

    #[test]
    fn resolve_tenant_from_payload_extracts_tenant_id() {
        let payload = serde_json::json!({ "tenant_id": "acme-corp" });
        let tenant = StandardExecutionService::resolve_tenant_from_payload(&payload).unwrap();
        assert_eq!(tenant.as_str(), "acme-corp");
    }

    #[test]
    fn resolve_tenant_from_payload_errors_when_missing() {
        // Per ADR-097: every execution must carry an explicit tenant_id.
        // No defaulting to zaru-consumer (or any other slug) is permitted.
        let payload = serde_json::json!({ "task": "run" });
        let err = StandardExecutionService::resolve_tenant_from_payload(&payload)
            .expect_err("missing tenant_id must be an error, not a default");
        assert!(
            err.to_string().contains("tenant_id"),
            "error should mention the missing field, got: {err}"
        );
    }

    #[test]
    fn resolve_tenant_from_payload_rejects_legacy_tenant_alias() {
        // The legacy `tenant` key is not accepted; only canonical `tenant_id`.
        let payload = serde_json::json!({ "tenant": "acme-corp" });
        let err = StandardExecutionService::resolve_tenant_from_payload(&payload)
            .expect_err("legacy `tenant` alias must be rejected");
        assert!(
            err.to_string().contains("tenant_id"),
            "error should mention the canonical field name, got: {err}"
        );
    }

    /// ADR-113 regression: dispatch attachments must be merged into the
    /// JSON `input` object before the prompt template renders, so the
    /// generated agent's LLM sees `input.attachments` as part of its
    /// substituted input data. Agent instructions are NOT Handlebars-
    /// rendered at runtime — routing attachments through `input` is the
    /// only mechanism that makes them visible to the LLM.
    #[test]
    fn prepare_execution_input_merges_attachments_into_input_object() {
        // Agent with a prompt template that surfaces the input JSON verbatim
        // so the test can inspect the merged shape.
        let mut agent = make_agent("attachments-consumer", None, None);
        if let Some(task) = agent.manifest.spec.task.as_mut() {
            task.prompt_template = Some("INPUT={{input}}".to_string());
            task.instruction = Some("you are a thing".to_string());
        }

        let attachment = crate::domain::execution::AttachmentRef {
            volume_id: crate::domain::shared_kernel::VolumeId::new(),
            path: "/uploads/sample.pdf".to_string(),
            name: "sample.pdf".to_string(),
            mime_type: "application/pdf".to_string(),
            size: 4096,
            sha256: None,
        };

        let input = ExecutionInput {
            intent: None,
            input: serde_json::json!({
                "tenant_id": "zaru-consumer",
                "task": "summarize"
            }),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: vec![attachment.clone()],
        };

        let (_persisted, runtime) =
            StandardExecutionService::prepare_execution_input(input, &agent).unwrap();
        let rendered = runtime
            .intent
            .as_deref()
            .expect("rendered prompt is stored on runtime intent");

        // The input JSON substituted into the prompt MUST contain the
        // merged attachments alongside the original keys.
        assert!(
            rendered.contains("\"attachments\""),
            "rendered prompt must include merged attachments key: {rendered}"
        );
        assert!(
            rendered.contains("sample.pdf"),
            "rendered prompt must include attachment name: {rendered}"
        );
        assert!(
            rendered.contains("\"tenant_id\""),
            "rendered prompt must preserve original input keys: {rendered}"
        );
        assert!(
            rendered.contains("\"task\""),
            "rendered prompt must preserve original input keys: {rendered}"
        );
        assert!(
            rendered.contains("application/pdf"),
            "rendered prompt must include attachment mime_type: {rendered}"
        );
    }

    /// ADR-113: When the dispatch carries no attachments, the input JSON
    /// must NOT have an `attachments` key spuriously injected.
    #[test]
    fn prepare_execution_input_leaves_input_unchanged_when_no_attachments() {
        let mut agent = make_agent("no-attachments", None, None);
        if let Some(task) = agent.manifest.spec.task.as_mut() {
            task.prompt_template = Some("INPUT={{input}}".to_string());
            task.instruction = Some("hi".to_string());
        }

        let input = ExecutionInput {
            intent: None,
            input: serde_json::json!({ "tenant_id": "zaru-consumer", "k": "v" }),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        };

        let (_persisted, runtime) =
            StandardExecutionService::prepare_execution_input(input, &agent).unwrap();
        let rendered = runtime.intent.as_deref().unwrap();
        assert!(
            !rendered.contains("\"attachments\""),
            "no-attachments dispatch must not inject `attachments` key: {rendered}"
        );
    }

    /// ADR-113: scalar-input policy. When the caller supplies a scalar
    /// `input` (e.g., a bare string) AND the dispatch carries attachments,
    /// the original scalar is preserved under `value` and `attachments`
    /// becomes a sibling, so `input.attachments` is addressable.
    #[test]
    fn prepare_execution_input_wraps_scalar_input_when_attachments_present() {
        let mut agent = make_agent("scalar-input", None, None);
        if let Some(task) = agent.manifest.spec.task.as_mut() {
            task.prompt_template = Some("INPUT={{input}}".to_string());
            task.instruction = Some("hi".to_string());
        }

        let attachment = crate::domain::execution::AttachmentRef {
            volume_id: crate::domain::shared_kernel::VolumeId::new(),
            path: "/uploads/notes.txt".to_string(),
            name: "notes.txt".to_string(),
            mime_type: "text/plain".to_string(),
            size: 12,
            sha256: None,
        };

        // Scalar string, wrapped in {"input": ...} so extract_user_input pulls
        // the scalar back out — that's the path that triggers the wrap policy.
        let input = ExecutionInput {
            intent: None,
            input: serde_json::json!({ "input": "summarize this" }),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: vec![attachment],
        };

        let (_persisted, runtime) =
            StandardExecutionService::prepare_execution_input(input, &agent).unwrap();
        let rendered = runtime.intent.as_deref().unwrap();
        assert!(
            rendered.contains("\"value\""),
            "scalar input must be preserved under `value` key: {rendered}"
        );
        assert!(
            rendered.contains("summarize this"),
            "scalar input value must be preserved verbatim: {rendered}"
        );
        assert!(
            rendered.contains("\"attachments\""),
            "attachments must be merged as sibling of `value`: {rendered}"
        );
        assert!(
            rendered.contains("notes.txt"),
            "attachment fields must be visible: {rendered}"
        );
    }

    /// REGRESSION: Persisted `ExecutionInput.intent` MUST carry the caller's
    /// per-call intent verbatim, never the agent's static manifest
    /// instruction. Previously `prepare_execution_input` overwrote
    /// `input.intent` with the rendered Handlebars prompt — which begins
    /// with `{{instruction}}` — so every execution by the same agent
    /// surfaced the manifest instruction as its `aegis.task.list` summary
    /// regardless of what the user actually asked for.
    #[test]
    fn execution_intent_carries_caller_input_not_manifest_instruction() {
        let mut agent = make_agent("monitor-agent", None, None);
        if let Some(task) = agent.manifest.spec.task.as_mut() {
            task.instruction =
                Some("You are an AEGIS task monitoring agent. 1. Read the task_ids…".to_string());
            task.prompt_template = Some("{{instruction}}\n\nUser: {{input}}".to_string());
        }

        let caller_intent = "Generate a Satisfactory beginner guide".to_string();
        let input = ExecutionInput {
            intent: Some(caller_intent.clone()),
            input: serde_json::json!({"input": "guide content please"}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        };

        let (persisted, runtime) =
            StandardExecutionService::prepare_execution_input(input, &agent).unwrap();

        // Persisted intent: the caller's text, untouched.
        assert_eq!(
            persisted.intent.as_deref(),
            Some(caller_intent.as_str()),
            "persisted intent must equal caller input verbatim, got {:?}",
            persisted.intent
        );
        assert!(
            !persisted
                .intent
                .as_deref()
                .unwrap()
                .contains("AEGIS task monitoring agent"),
            "persisted intent must NOT contain the manifest instruction text"
        );

        // Runtime intent: the rendered prompt for the LLM.
        let rendered = runtime.intent.as_deref().expect("runtime intent populated");
        assert!(
            rendered.contains("AEGIS task monitoring agent"),
            "runtime intent must carry the rendered prompt including the manifest instruction"
        );
    }

    /// REGRESSION: When the caller supplies no intent, persisted intent
    /// MUST be `None` — never silently backfilled with the agent's
    /// manifest instruction.
    #[test]
    fn execution_intent_is_none_when_caller_provides_no_intent() {
        let mut agent = make_agent("judge-agent", None, None);
        if let Some(task) = agent.manifest.spec.task.as_mut() {
            task.instruction =
                Some("You evaluate outputs from agent generation flows.".to_string());
            task.prompt_template = Some("{{instruction}}\n\nUser: {{input}}".to_string());
        }

        let input = ExecutionInput {
            intent: None,
            input: serde_json::json!({"input": "evaluate this"}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        };

        let (persisted, _runtime) =
            StandardExecutionService::prepare_execution_input(input, &agent).unwrap();
        assert!(
            persisted.intent.is_none(),
            "persisted intent must be None when caller provides no intent, got {:?}",
            persisted.intent
        );
    }

    /// REGRESSION: When the gRPC handler routes `ExecuteAgentRequest.input`
    /// into `ExecutionInput.input` under the `workflow_input` key (per the
    /// fix for the dropped-input bug — the validator state of the
    /// builtin-intent-to-execution workflow lost its rendered "File:
    /// /workspace/solution.py..." block because req.input was discarded),
    /// the resulting string MUST flow verbatim into the rendered prompt
    /// via `extract_user_input` (priority 1) and `PromptContext::input()`'s
    /// `Value::String` pass-through branch.
    #[test]
    fn prepare_execution_input_routes_workflow_input_string_into_prompt() {
        let mut agent = make_agent("validator-agent", None, None);
        if let Some(task) = agent.manifest.spec.task.as_mut() {
            task.instruction = Some("You validate code.".to_string());
            task.prompt_template =
                Some("{{instruction}}\n\n## Input context:\n{{input}}\n\nDONE".to_string());
        }

        let workflow_input =
            "File: /workspace/solution.py\nRead /workspace/solution.py using fs.read and validate it.";

        let input = ExecutionInput {
            intent: Some("Validate /workspace/solution.py".to_string()),
            input: serde_json::json!({
                "context_overrides": {},
                "tenant_id": "u-test",
                "workflow_input": workflow_input,
            }),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        };

        let (_persisted, runtime) =
            StandardExecutionService::prepare_execution_input(input, &agent).unwrap();
        let rendered = runtime
            .intent
            .as_deref()
            .expect("runtime intent carries rendered prompt");

        assert!(
            rendered.contains("File: /workspace/solution.py"),
            "rendered prompt must contain the workflow_input string verbatim, got: {rendered}"
        );
        // And it must NOT have collapsed to a JSON dump that hides the path
        // behind a `workflow_input` key — the Value::String pass-through is
        // what makes `{{input}}` render as the raw text.
        assert!(
            !rendered.contains("\"workflow_input\""),
            "rendered prompt must pass workflow_input through as a string, not JSON: {rendered}"
        );
    }

    /// T7: a workflow Agent state's context overrides are the worker's whole
    /// blackboard (`aegis-temporal-worker` sends it as `context_json`), which
    /// carries its own `input` (the workflow's input object) and `intent` (the
    /// workflow's intent). They must not replace the state's own `{{input}}`
    /// and `{{intent}}`: production rendered `[object]` for `{{input}}` and the
    /// code validator never saw its state's input.
    #[test]
    fn render_task_keeps_the_states_input_and_intent_over_context_overrides() {
        let mut agent = make_agent("validator-agent", None, None);
        if let Some(task) = agent.manifest.spec.task.as_mut() {
            task.prompt_template = Some("{{intent}}|{{input}}".to_string());
        }

        let input = ExecutionInput {
            intent: Some("Validate /workspace/solution.py".to_string()),
            input: serde_json::json!({
                "workflow_input": "File: /workspace/solution.py",
                "context_overrides": {
                    "input": { "inputs": { "a": 1 } },
                    "intent": "wf intent",
                },
            }),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        };

        let rendered = StandardExecutionService::render_task(&input, &agent)
            .unwrap()
            .expect("structured input renders the template");

        assert_eq!(
            rendered,
            "Validate /workspace/solution.py|File: /workspace/solution.py"
        );
    }

    /// An agent's prompt template reads the fields of its execution's input
    /// (ADR-092 D9).
    #[test]
    fn render_task_resolves_a_field_of_a_structured_input() {
        let mut agent = make_agent("cloner-agent", None, None);
        if let Some(task) = agent.manifest.spec.task.as_mut() {
            task.prompt_template = Some("Clone {{input.repo_url}}".to_string());
        }
        let input = ExecutionInput {
            intent: None,
            input: serde_json::json!({ "repo_url": "https://example.test/repo" }),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        };
        let rendered = StandardExecutionService::render_task(&input, &agent)
            .unwrap()
            .expect("structured input renders the template");
        assert_eq!(rendered, "Clone https://example.test/repo");
    }

    /// A workflow's Agent state hands its input over as text. Text that is a
    /// JSON object gives the template its fields, and `{{input}}` on its own
    /// stays that text as the state wrote it; the blackboard's own `input`
    /// reaches neither (ADR-092 D9).
    #[test]
    fn render_task_resolves_a_field_of_a_workflow_states_input_and_keeps_its_text() {
        let mut agent = make_agent("cloner-agent", None, None);
        if let Some(task) = agent.manifest.spec.task.as_mut() {
            task.prompt_template = Some("{{input.repo_url}}|{{input}}".to_string());
        }
        let state_input = "{ \"repo_url\": \"https://example.test/repo\",  \"depth\": 1.0 }";
        let input = ExecutionInput {
            intent: None,
            input: serde_json::json!({
                "workflow_input": state_input,
                "context_overrides": { "input": { "repo_url": "the workflow's" } },
            }),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        };
        let rendered = StandardExecutionService::render_task(&input, &agent)
            .unwrap()
            .expect("structured input renders the template");
        assert_eq!(rendered, format!("https://example.test/repo|{state_input}"));
    }

    /// The other context override keys still reach the template as extras.
    #[test]
    fn render_task_still_renders_other_context_override_keys() {
        let mut agent = make_agent("worker", None, None);
        if let Some(task) = agent.manifest.spec.task.as_mut() {
            task.prompt_template = Some("{{input}}|{{language}}".to_string());
        }

        let input = ExecutionInput {
            intent: None,
            input: serde_json::json!({
                "workflow_input": "write it",
                "context_overrides": { "input": { "x": 1 }, "language": "python" },
            }),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        };

        let rendered = StandardExecutionService::render_task(&input, &agent)
            .unwrap()
            .expect("structured input renders the template");

        assert_eq!(rendered, "write it|python");
    }

    /// Build a service over in-memory repositories whose runtime records every
    /// spawn, with an NFS gateway, for the workflow-workspace mount tests.
    pub(super) async fn workspace_mount_service(
        tenant_id: &CoreTenantId,
        agents: &[&Agent],
        volumes: HashMap<VolumeId, Volume>,
        executions: &[&Execution],
    ) -> (
        StandardExecutionService,
        Arc<TestRuntime>,
        Arc<NfsGatewayService>,
    ) {
        let storage_root = tempfile::tempdir().unwrap();
        let storage_provider: Arc<dyn StorageProvider> =
            Arc::new(LocalHostStorageProvider::new(storage_root.path()).unwrap());
        let volume_repository: Arc<dyn VolumeRepository> =
            Arc::new(InMemoryVolumeRepository::new());
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let nfs_gateway = Arc::new(NfsGatewayService::new(
            storage_provider,
            volume_repository,
            Arc::new(EventBusPublisher::new(event_bus.clone())),
            Some(0),
        ));

        let agent_repo = Arc::new(InMemoryAgentRepository::new());
        for agent in agents {
            agent_repo.save_for_tenant(tenant_id, agent).await.unwrap();
        }
        let execution_repo: Arc<dyn ExecutionRepository> =
            Arc::new(InMemoryExecutionRepository::new());
        for execution in executions {
            execution_repo
                .save_for_tenant(tenant_id, execution)
                .await
                .unwrap();
        }

        let runtime = Arc::new(TestRuntime::default());
        let supervisor = Arc::new(Supervisor::new(runtime.clone()));
        let service = StandardExecutionService::new(
            agent_repo,
            Arc::new(TestVolumeService { volumes }),
            supervisor,
            execution_repo,
            event_bus,
            Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
        )
        .with_nfs_gateway(nfs_gateway.clone());

        (service, runtime, nfs_gateway)
    }

    /// The input the worker sends for an Agent state of the workflow
    /// execution `workflow_execution_id`, whose workspace it provisioned as
    /// `workspace_volume_id`.
    pub(super) fn workflow_step_input(
        workspace_volume_id: VolumeId,
        workflow_execution_id: uuid::Uuid,
    ) -> ExecutionInput {
        provision_workspace(workspace_volume_id, workflow_execution_id);
        ExecutionInput {
            intent: Some("write the code".to_string()),
            input: serde_json::json!({
                "tenant_id": "zaru-consumer",
                "workflow_input": "Compute it",
            }),
            workspace_volume_id: Some(workspace_volume_id),
            workspace_volume_mount_path: Some(PathBuf::from("/workspace")),
            workspace_remote_path: Some(format!(
                "/aegis/volumes/zaru-consumer/{workspace_volume_id}"
            )),
            workflow_execution_id: Some(workflow_execution_id),
            attachments: Vec::new(),
        }
    }

    /// T1: an Agent state of a workflow runs in a container whose /workspace is
    /// the workflow's workspace volume, the one fs.* writes to, so a cmd.run
    /// with cwd /workspace sees the files fs.write wrote.
    #[tokio::test]
    async fn workflow_workspace_is_mounted_read_write_in_the_agents_container() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("executor", None, None);
        let (service, runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;

        let workspace = VolumeId::new();
        let workflow_execution_id = uuid::Uuid::new_v4();
        service
            .start_execution(
                agent.id,
                workflow_step_input(workspace, workflow_execution_id),
                "test-ctx".to_string(),
                None,
            )
            .await
            .unwrap();

        let spawned = wait_for_spawn(runtime.as_ref()).await;
        assert_eq!(spawned.volumes.len(), 1, "volumes: {:?}", spawned.volumes);
        assert_eq!(spawned.volumes[0].volume_id, workspace);
        assert_eq!(spawned.volumes[0].mount_point, PathBuf::from("/workspace"));
        assert_eq!(spawned.volumes[0].access_mode, AccessMode::ReadWrite);
        assert_eq!(
            spawned.volumes[0].remote_path,
            format!("/aegis/volumes/zaru-consumer/{workspace}")
        );
        assert_eq!(spawned.workflow_execution_id, Some(workflow_execution_id));
    }

    /// AEGIS ITEM-176: an Agent state's workspace is mounted, and registered
    /// with the gateway, at its volume record's own storage path; a path its
    /// request names (the run's blackboard reaches it) is never taken.
    #[tokio::test]
    async fn a_workflow_workspace_is_mounted_at_its_records_path_never_the_requests() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("executor", None, None);
        let (service, runtime, gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;

        let workspace = VolumeId::new();
        let mut input = workflow_step_input(workspace, uuid::Uuid::new_v4());
        input.workspace_remote_path = Some("/aegis/volumes".to_string());
        service
            .start_execution(agent.id, input, "test-ctx".to_string(), None)
            .await
            .unwrap();

        let record_path = format!("/aegis/volumes/zaru-consumer/{workspace}");
        let spawned = wait_for_spawn(runtime.as_ref()).await;
        assert_eq!(spawned.volumes[0].remote_path, record_path);
        assert_eq!(
            gw.volume_registry()
                .lookup(workspace)
                .map(|context| context.remote_path),
            Some(record_path)
        );
    }

    /// A workspace volume record of the consumer tenant's or another's,
    /// owned as `ownership`, at a storage path no run of the consumer
    /// tenant may reach.
    fn foreign_workspace(tenant_id: &CoreTenantId, ownership: VolumeOwnership) -> Volume {
        Volume::new(
            "workspace".to_string(),
            tenant_id.clone(),
            StorageClass::ephemeral_hours(1),
            VolumeBackend::SeaweedFS {
                filer_endpoint: FilerEndpoint::new("http://localhost:8888").unwrap(),
                remote_path: "/aegis/volumes/other-tenant/theirs".to_string(),
            },
            1024 * 1024,
            ownership,
        )
        .unwrap()
    }

    /// AEGIS ITEM-176: an Agent state of the consumer tenant's workflow
    /// execution `workflow_execution_id`, started with the workspace volume
    /// `workspace`, is refused before anything is registered with the
    /// gateway or spawned.
    async fn assert_workspace_refused(
        volumes: HashMap<VolumeId, Volume>,
        workspace: VolumeId,
        workflow_execution_id: uuid::Uuid,
    ) {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("executor", None, None);
        let (service, runtime, gw) =
            workspace_mount_service(&tenant_id, &[&agent], volumes, &[]).await;
        let input = ExecutionInput {
            intent: Some("write the code".to_string()),
            input: serde_json::json!({
                "tenant_id": "zaru-consumer",
                "workflow_input": "Compute it",
            }),
            workspace_volume_id: Some(workspace),
            workspace_volume_mount_path: Some(PathBuf::from("/workspace")),
            workspace_remote_path: Some("/aegis/volumes".to_string()),
            workflow_execution_id: Some(workflow_execution_id),
            attachments: Vec::new(),
        };

        let refused = service
            .start_execution(agent.id, input, "test-ctx".to_string(), None)
            .await
            .expect_err("a workspace volume that is not the run's is refused");

        assert!(
            refused.to_string().contains("is not this run's"),
            "refusal: {refused}"
        );
        assert!(
            gw.volume_registry().lookup(workspace).is_none(),
            "the volume was registered with the gateway"
        );
        assert!(
            runtime.spawned.lock().unwrap().is_empty(),
            "an agent container was spawned"
        );
    }

    #[tokio::test]
    async fn a_workspace_volume_of_another_tenant_is_refused() {
        let workflow_execution_id = uuid::Uuid::new_v4();
        let other = CoreTenantId::for_consumer_user("item-176-other").unwrap();
        let theirs = foreign_workspace(&other, VolumeOwnership::workflow(workflow_execution_id));
        assert_workspace_refused(
            HashMap::from([(theirs.id, theirs.clone())]),
            theirs.id,
            workflow_execution_id,
        )
        .await;
    }

    #[tokio::test]
    async fn a_workspace_volume_of_another_run_is_refused() {
        let theirs = foreign_workspace(
            &CoreTenantId::consumer(),
            VolumeOwnership::workflow(uuid::Uuid::new_v4()),
        );
        assert_workspace_refused(
            HashMap::from([(theirs.id, theirs.clone())]),
            theirs.id,
            uuid::Uuid::new_v4(),
        )
        .await;
    }

    #[tokio::test]
    async fn a_volume_of_one_execution_is_refused_as_a_workspace() {
        let theirs = foreign_workspace(
            &CoreTenantId::consumer(),
            VolumeOwnership::execution(ExecutionId::new()),
        );
        assert_workspace_refused(
            HashMap::from([(theirs.id, theirs.clone())]),
            theirs.id,
            uuid::Uuid::new_v4(),
        )
        .await;
    }

    #[tokio::test]
    async fn an_unrecorded_workspace_volume_is_refused() {
        assert_workspace_refused(HashMap::new(), VolumeId::new(), uuid::Uuid::new_v4()).await;
    }

    /// A persistent volume of the consumer tenant's, owned by `owner`, as a
    /// workflow declares one for its workspace (ADR-087).
    fn persistent_workspace(owner: &str) -> Volume {
        Volume::new(
            "workspace".to_string(),
            CoreTenantId::consumer(),
            StorageClass::persistent(),
            VolumeBackend::SeaweedFS {
                filer_endpoint: FilerEndpoint::new("http://localhost:8888").unwrap(),
                remote_path: format!("/aegis/volumes/zaru-consumer/of-{owner}"),
            },
            1024 * 1024,
            VolumeOwnership::persistent(owner),
        )
        .unwrap()
    }

    /// Start, as `identity`, an Agent state on the workspace `workspace` in
    /// a workflow execution `starter` started, with `volumes` on record.
    async fn start_on_workspace(
        volumes: &[&Volume],
        workspace: VolumeId,
        starter: Option<&str>,
        identity: &UserIdentity,
    ) -> (
        Result<ExecutionId>,
        Arc<TestRuntime>,
        Arc<NfsGatewayService>,
    ) {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("executor", None, None);
        let (workflows, workflow_execution_id) = workflow_started_by(&tenant_id, starter).await;
        let volumes = volumes
            .iter()
            .map(|volume| (volume.id, (*volume).clone()))
            .collect();
        let (service, runtime, gw) =
            workspace_mount_service(&tenant_id, &[&agent], volumes, &[]).await;
        let service = service.with_workflow_executions(workflows);
        let input = ExecutionInput {
            intent: Some("write the code".to_string()),
            input: serde_json::json!({
                "tenant_id": "zaru-consumer",
                "workflow_input": "Compute it",
            }),
            workspace_volume_id: Some(workspace),
            workspace_volume_mount_path: Some(PathBuf::from("/workspace")),
            workspace_remote_path: None,
            workflow_execution_id: Some(workflow_execution_id),
            attachments: Vec::new(),
        };
        let started = service
            .start_execution(agent.id, input, "test-ctx".to_string(), Some(identity))
            .await;
        (started, runtime, gw)
    }

    /// An Agent state on `workspace`, in a workflow execution `starter`
    /// started, is answered as one on a volume that is not on record, and
    /// nothing is registered with the gateway or spawned.
    async fn assert_answered_as_unrecorded(workspace: &Volume, starter: Option<&str>) {
        let worker = temporal_worker();
        let (unrecorded, _runtime, _gw) =
            start_on_workspace(&[], workspace.id, starter, &worker).await;
        let unrecorded = unrecorded.expect_err("an unrecorded volume is refused");

        let (started, runtime, gw) =
            start_on_workspace(&[workspace], workspace.id, starter, &worker).await;
        let refused = started.expect_err("the workspace is refused");

        assert_eq!(refused.to_string(), unrecorded.to_string());
        assert!(
            gw.volume_registry().lookup(workspace.id).is_none(),
            "the volume was registered with the gateway"
        );
        assert!(
            runtime.spawned.lock().unwrap().is_empty(),
            "an agent container was spawned"
        );
    }

    /// An Agent state on `workspace`, started as `identity` in a workflow
    /// execution `starter` started, has it at `/workspace`, read-write.
    async fn assert_workspace_mounted(
        workspace: &Volume,
        starter: Option<&str>,
        identity: &UserIdentity,
    ) {
        let (started, runtime, gw) =
            start_on_workspace(&[workspace], workspace.id, starter, identity).await;
        started.expect("the person's own workspace is mounted");

        let VolumeBackend::SeaweedFS { remote_path, .. } = &workspace.backend else {
            panic!("the workspace is a SeaweedFS volume");
        };
        let spawned = wait_for_spawn(runtime.as_ref()).await;
        assert_eq!(spawned.volumes.len(), 1, "volumes: {:?}", spawned.volumes);
        assert_eq!(spawned.volumes[0].volume_id, workspace.id);
        assert_eq!(spawned.volumes[0].mount_point, PathBuf::from("/workspace"));
        assert_eq!(spawned.volumes[0].access_mode, AccessMode::ReadWrite);
        assert_eq!(&spawned.volumes[0].remote_path, remote_path);
        assert_eq!(
            gw.volume_registry()
                .lookup(workspace.id)
                .map(|context| context.remote_path),
            Some(remote_path.clone())
        );
    }

    /// ADR-087: the persistent workspace of the person who started the
    /// workflow is mounted in its Agent state, which the worker starts. A
    /// schedule and a webhook start a workflow as their owner, so their runs
    /// are recorded, and mount, the same way.
    #[tokio::test]
    async fn a_persistent_workspace_of_the_workflows_starter_is_mounted() {
        assert_workspace_mounted(
            &persistent_workspace("u-starter"),
            Some("u-starter"),
            &temporal_worker(),
        )
        .await;
    }

    /// A person who starts the Agent state themselves has their own
    /// persistent workspace mounted.
    #[tokio::test]
    async fn a_persistent_workspace_of_the_calling_person_is_mounted() {
        let person = caller(
            "u-person",
            crate::domain::iam::IdentityKind::TenantUser {
                tenant_slug: "zaru-consumer".to_string(),
            },
        );
        assert_workspace_mounted(&persistent_workspace("u-person"), Some("u-person"), &person)
            .await;
    }

    /// ADR-079 SD2: a persistent workspace goes by its owner, in a tenant of
    /// several people as in a person's own.
    #[tokio::test]
    async fn a_persistent_workspace_goes_by_its_owner() {
        assert_answered_as_unrecorded(&persistent_workspace("u-member"), Some("u-starter")).await;
    }

    /// A workflow execution with no person on record has no persistent
    /// workspace.
    #[tokio::test]
    async fn a_persistent_workspace_needs_a_person_on_record() {
        assert_answered_as_unrecorded(&persistent_workspace("u-member"), None).await;
    }

    /// A volume a service keeps is no person's workspace.
    #[tokio::test]
    async fn a_services_volume_is_no_workspace() {
        let kept = persistent_workspace(crate::infrastructure::step_file_store::STEP_FILES_OWNER);
        assert_answered_as_unrecorded(&kept, Some("u-starter")).await;
        assert_answered_as_unrecorded(&kept, None).await;
    }

    /// A workflow execution goes by its starter: a person's Agent state in
    /// one they did not start is answered as in one that is not on record,
    /// with a workspace and without, and nothing is registered with the
    /// gateway or spawned.
    #[tokio::test]
    async fn a_workflow_execution_goes_by_its_starter() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("executor", None, None);
        let person = caller(
            "u-person",
            crate::domain::iam::IdentityKind::TenantUser {
                tenant_slug: "zaru-consumer".to_string(),
            },
        );
        for starter in [Some("u-starter"), None] {
            let (workflows, run) = workflow_started_by(&tenant_id, starter).await;
            let workspace = foreign_workspace(&tenant_id, VolumeOwnership::workflow(run));
            let mut answers = Vec::new();
            for (read, named) in [(true, run), (true, uuid::Uuid::new_v4()), (false, run)] {
                for workspace_volume_id in [Some(workspace.id), None] {
                    let volumes = HashMap::from([(workspace.id, workspace.clone())]);
                    let (service, runtime, gw) =
                        workspace_mount_service(&tenant_id, &[&agent], volumes, &[]).await;
                    let service = if read {
                        service.with_workflow_executions(workflows.clone())
                    } else {
                        service
                    };
                    let input = ExecutionInput {
                        intent: Some("write the code".to_string()),
                        input: serde_json::json!({ "tenant_id": "zaru-consumer" }),
                        workspace_volume_id,
                        workspace_volume_mount_path: Some(PathBuf::from("/workspace")),
                        workspace_remote_path: None,
                        workflow_execution_id: Some(named),
                        attachments: Vec::new(),
                    };
                    let refused = service
                        .start_execution(agent.id, input, "test-ctx".to_string(), Some(&person))
                        .await
                        .expect_err("the workflow execution is not the person's");
                    answers.push(refused.to_string());
                    assert!(
                        gw.volume_registry().lookup(workspace.id).is_none(),
                        "the volume was registered with the gateway"
                    );
                    assert!(
                        runtime.spawned.lock().unwrap().is_empty(),
                        "an agent container was spawned"
                    );
                }
            }
            assert!(
                answers.iter().all(|answer| answer == &answers[0]),
                "answers: {answers:?}"
            );
        }
    }

    /// In a team's tenant a persistent workspace goes by its owner too: it is
    /// mounted in its owner's workflow, and in another member's it is
    /// answered as one that is not on record, whether the worker or the
    /// member starts the Agent state.
    #[tokio::test]
    async fn a_persistent_workspace_in_a_team_is_its_owners() {
        let team = CoreTenantId::new("t-team").unwrap();
        let mut agent = make_agent("executor", None, None);
        agent.tenant_id = team.clone();
        let workspace = foreign_workspace(&team, VolumeOwnership::persistent("u-owner"));

        for starter in ["u-owner", "u-other"] {
            let member = caller(
                starter,
                crate::domain::iam::IdentityKind::TenantUser {
                    tenant_slug: "t-team".to_string(),
                },
            );
            for identity in [temporal_worker(), member] {
                let mut refusals = Vec::new();
                for on_record in [true, false] {
                    let (workflows, run) = workflow_started_by(&team, Some(starter)).await;
                    let volumes = if on_record {
                        HashMap::from([(workspace.id, workspace.clone())])
                    } else {
                        HashMap::new()
                    };
                    let (service, runtime, gw) =
                        workspace_mount_service(&team, &[&agent], volumes, &[]).await;
                    let service = service.with_workflow_executions(workflows);
                    let input = ExecutionInput {
                        intent: Some("write the code".to_string()),
                        input: serde_json::json!({ "tenant_id": "t-team" }),
                        workspace_volume_id: Some(workspace.id),
                        workspace_volume_mount_path: Some(PathBuf::from("/workspace")),
                        workspace_remote_path: None,
                        workflow_execution_id: Some(run),
                        attachments: Vec::new(),
                    };
                    let started = service
                        .start_execution(agent.id, input, "test-ctx".to_string(), Some(&identity))
                        .await;

                    if on_record && starter == "u-owner" {
                        started.expect("the owner's workspace is mounted");
                        let spawned = wait_for_spawn(runtime.as_ref()).await;
                        assert_eq!(spawned.volumes[0].volume_id, workspace.id);
                        continue;
                    }
                    refusals.push(started.expect_err("the workspace is refused").to_string());
                    assert!(
                        gw.volume_registry().lookup(workspace.id).is_none(),
                        "the volume was registered with the gateway"
                    );
                    assert!(
                        runtime.spawned.lock().unwrap().is_empty(),
                        "an agent container was spawned"
                    );
                }
                assert!(
                    refusals.iter().all(|refusal| refusal == &refusals[0]),
                    "refusals: {refusals:?}"
                );
            }
        }
    }

    fn caller(sub: &str, identity_kind: crate::domain::iam::IdentityKind) -> UserIdentity {
        UserIdentity {
            sub: sub.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind,
        }
    }

    fn temporal_worker() -> UserIdentity {
        caller(
            "service-account-aegis-temporal-worker",
            crate::domain::iam::IdentityKind::ServiceAccount {
                client_id: "aegis-temporal-worker".to_string(),
            },
        )
    }

    /// A workflow execution of `tenant_id` started by `starter`.
    async fn workflow_started_by(
        tenant_id: &CoreTenantId,
        starter: Option<&str>,
    ) -> (
        Arc<crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository>,
        uuid::Uuid,
    ) {
        workflow_started_by_a(tenant_id, starter, None).await
    }

    /// A workflow execution of `tenant_id` started by `starter`, an identity
    /// of `kind`.
    async fn workflow_started_by_a(
        tenant_id: &CoreTenantId,
        starter: Option<&str>,
        kind: Option<crate::domain::iam::IdentityKind>,
    ) -> (
        Arc<crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository>,
        uuid::Uuid,
    ) {
        let id = uuid::Uuid::new_v4();
        let repository = Arc::new(
            crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new(),
        );
        let now = Utc::now();
        crate::domain::repository::WorkflowExecutionRepository::save_for_tenant(
            repository.as_ref(),
            tenant_id,
            &crate::domain::workflow::WorkflowExecution {
                key_scopes: None,
                workload_initiator: None,
                seal_attestation: None,
                id: crate::domain::execution::ExecutionId(id),
                workflow_id: crate::domain::workflow::WorkflowId::new(),
                tenant_id: tenant_id.clone(),
                status: crate::domain::execution::ExecutionStatus::Running,
                current_state: crate::domain::workflow::StateName::new("START").unwrap(),
                blackboard: crate::domain::workflow::Blackboard::new(),
                input: serde_json::json!({}),
                state_outputs: HashMap::new(),
                final_output: None,
                started_at: now,
                last_transition_at: now,
                initiating_user_sub: starter.map(str::to_string),
                initiating_identity_kind: kind,
                security_context_name: "aegis-system-operator".to_string(),
                parent_execution_id: None,
                running_states: Vec::new(),
                edge_id: None,
            },
        )
        .await
        .unwrap();
        (repository, id)
    }

    /// AEGIS ADR-132's Update, G2 (the coordinator's settlement (d)): the
    /// Temporal worker starts a workflow's agent state with its own service
    /// account; the agent acts for the person who started the workflow.
    #[tokio::test]
    async fn an_agent_state_the_worker_starts_acts_for_the_person_who_started_the_workflow() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("executor", None, None);
        let (workflows, workflow_execution_id) =
            workflow_started_by(&tenant_id, Some("u-starter")).await;
        let (service, _runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let service = service.with_workflow_executions(workflows);

        let id = service
            .start_execution(
                agent.id,
                workflow_step_input(VolumeId::new(), workflow_execution_id),
                "test-ctx".to_string(),
                Some(&temporal_worker()),
            )
            .await
            .unwrap();

        let execution = service.get_execution_unscoped(id).await.unwrap();
        assert_eq!(execution.initiating_user_sub.as_deref(), Some("u-starter"));
    }

    /// AEGIS security-audits/014: an agent whose manifest names the tenant
    /// users' context, started for a consumer, is refused at start.
    #[tokio::test]
    async fn an_execution_whose_manifest_names_the_tenant_context_is_refused_for_a_consumer() {
        let tenant_id = CoreTenantId::consumer();
        let mut agent = make_agent("executor", None, None);
        agent.manifest.spec.security_context = Some("aegis-tenant-user".to_string());
        let (service, _runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let consumer = caller(
            "u-consumer",
            crate::domain::iam::IdentityKind::ConsumerUser {
                zaru_tier: crate::domain::iam::ZaruTier::Enterprise,
                tenant_id: tenant_id.clone(),
            },
        );

        let mut input = workflow_step_input(VolumeId::new(), uuid::Uuid::new_v4());
        input.workflow_execution_id = None;
        // A run started on its own has no workflow workspace (AEGIS ITEM-176).
        input.workspace_volume_id = None;
        let err = service
            .start_execution(
                agent.id,
                input,
                "zaru-enterprise".to_string(),
                Some(&consumer),
            )
            .await
            .expect_err("a consumer's execution may not run in the tenant context");
        assert!(
            err.to_string().contains("aegis-tenant-user"),
            "refusal: {err}"
        );
    }

    /// AEGIS security-audits/015 PR 1, which replaces 014's pin of the
    /// limitation: a workflow a tenant user started runs an agent state
    /// whose manifest names the tenant users' context; the Temporal worker's
    /// service account starts that state through gRPC `ExecuteAgent` with
    /// the workflow execution id, the path the worker uses. The state starts
    /// in `aegis-tenant-user`, acting for that tenant user, in the workflow.
    #[tokio::test]
    async fn a_tenant_users_workflow_step_the_worker_starts_runs_in_the_tenant_context_as_that_user(
    ) {
        let tenant_id = CoreTenantId::consumer();
        let mut agent = make_agent("executor", None, None);
        agent.manifest.spec.security_context = Some("aegis-tenant-user".to_string());
        let (workflows, workflow_execution_id) = workflow_started_by_a(
            &tenant_id,
            Some("u-tenant"),
            Some(crate::domain::iam::IdentityKind::TenantUser {
                tenant_slug: "acme".to_string(),
            }),
        )
        .await;
        let (service, _runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let service = Arc::new(service.with_workflow_executions(workflows));

        let started = start_step_over_grpc(
            service.clone(),
            &tenant_id,
            &agent,
            Some(workflow_execution_id),
        )
        .await;

        let execution = started.expect("the tenant user's workflow step starts");
        assert_eq!(execution.security_context_name, "aegis-tenant-user");
        assert_eq!(execution.initiating_user_sub.as_deref(), Some("u-tenant"));
        assert_eq!(
            execution.input.workflow_execution_id,
            Some(workflow_execution_id),
            "the step is recorded in its workflow"
        );
    }

    /// The starts with no tenant user behind them stay refused the tenant
    /// users' context (AEGIS security-audits/015 PR 1, the replaced pin): the
    /// worker naming no workflow execution, a start with no identity, and a
    /// step of a workflow whose starter is not a tenant user, or whose
    /// starter's kind was never recorded.
    #[tokio::test]
    async fn a_tenant_context_step_with_no_tenant_user_behind_it_stays_refused() {
        let tenant_id = CoreTenantId::consumer();
        let mut agent = make_agent("executor", None, None);
        agent.manifest.spec.security_context = Some("aegis-tenant-user".to_string());
        let worker = temporal_worker();

        let (service, _runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        for identity in [Some(&worker), None] {
            let mut input = workflow_step_input(VolumeId::new(), uuid::Uuid::new_v4());
            input.workflow_execution_id = None;
            // A run started on its own has no workflow workspace (AEGIS ITEM-176).
            input.workspace_volume_id = None;
            let err = service
                .start_execution(
                    agent.id,
                    input,
                    "aegis-system-agent-runtime".to_string(),
                    identity,
                )
                .await
                .expect_err("a start with no tenant user is refused the tenant context");
            assert!(
                err.to_string().contains("aegis-tenant-user"),
                "refusal: {err}"
            );
        }

        for kind in [
            Some(crate::domain::iam::IdentityKind::ConsumerUser {
                zaru_tier: crate::domain::iam::ZaruTier::Enterprise,
                tenant_id: tenant_id.clone(),
            }),
            Some(crate::domain::iam::IdentityKind::Operator {
                aegis_role: crate::domain::iam::AegisRole::Admin,
            }),
            None,
        ] {
            let (workflows, workflow_execution_id) =
                workflow_started_by_a(&tenant_id, Some("u-starter"), kind.clone()).await;
            let (service, _runtime, _gw) =
                workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
            let service = Arc::new(service.with_workflow_executions(workflows));
            let err =
                start_step_over_grpc(service, &tenant_id, &agent, Some(workflow_execution_id))
                    .await
                    .expect_err("a workflow no tenant user started may not run the tenant context");
            assert!(err.contains("aegis-tenant-user"), "{kind:?}: {err}");
        }
    }

    /// Start `agent` as a workflow step the way the Temporal worker does:
    /// through the gRPC `ExecuteAgent` handler, as the worker's service
    /// account delegating to `tenant_id`, naming `workflow_execution_id`.
    /// Answers the started execution, or the reason the start failed.
    async fn start_step_over_grpc(
        service: Arc<StandardExecutionService>,
        tenant_id: &CoreTenantId,
        agent: &Agent,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> std::result::Result<Execution, String> {
        use crate::application::validation_service::ValidationService;
        use crate::infrastructure::aegis_runtime_proto::aegis_runtime_server::AegisRuntime;
        use crate::infrastructure::aegis_runtime_proto::{execution_event, ExecuteAgentRequest};
        use crate::presentation::grpc::auth_interceptor::GrpcIamAuthInterceptor;
        use crate::presentation::grpc::server::AegisRuntimeService;
        use futures::StreamExt;

        struct Worker;
        #[async_trait]
        impl crate::domain::iam::IdentityProvider for Worker {
            async fn validate_token(
                &self,
                _raw_jwt: &str,
            ) -> std::result::Result<
                crate::domain::iam::ValidatedIdentityToken,
                crate::domain::iam::IamError,
            > {
                Ok(crate::domain::iam::ValidatedIdentityToken {
                    identity: temporal_worker(),
                    issued_at: Utc::now(),
                    expires_at: Utc::now() + chrono::Duration::minutes(10),
                    raw_claims: serde_json::json!({"scope": "agent:execute"}),
                })
            }
            fn resolve_tier(
                &self,
                _token: &crate::domain::iam::ValidatedIdentityToken,
            ) -> std::result::Result<crate::domain::iam::ZaruTier, crate::domain::iam::IamError>
            {
                Ok(crate::domain::iam::ZaruTier::Free)
            }
            fn resolve_role(
                &self,
                _token: &crate::domain::iam::ValidatedIdentityToken,
            ) -> std::result::Result<crate::domain::iam::AegisRole, crate::domain::iam::IamError>
            {
                Err(crate::domain::iam::IamError::MissingClaim {
                    claim: "aegis_role".to_string(),
                })
            }
            fn known_realms(&self) -> Vec<crate::domain::iam::IdentityRealm> {
                Vec::new()
            }
        }

        let execution_service: Arc<dyn ExecutionService> = service.clone();
        let validation = Arc::new(ValidationService::new(
            Arc::new(EventBus::with_default_capacity()),
            execution_service.clone(),
            Arc::new(InMemoryAgentRepository::new()),
        ));
        let grpc = AegisRuntimeService::new(execution_service, validation).with_grpc_auth(
            GrpcIamAuthInterceptor::new(
                Arc::new(Worker),
                &crate::domain::node_config::GrpcAuthConfig {
                    enabled: true,
                    exempt_methods: vec![],
                },
            ),
        );
        let mut request = tonic::Request::new(ExecuteAgentRequest {
            agent_id: agent.id.0.to_string(),
            input: "Compute it".to_string(),
            context_json: String::new(),
            parent_execution_id: None,
            workflow_execution_id: workflow_execution_id.map(|id| id.to_string()),
            security_policy: None,
            tenant_id: String::new(),
            security_context_name: None,
            intent: None,
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            attachments: Vec::new(),
        });
        request
            .metadata_mut()
            .insert("authorization", "Bearer worker-token".parse().unwrap());
        request
            .metadata_mut()
            .insert("x-tenant-id", tenant_id.as_str().parse().unwrap());
        let mut events = grpc
            .execute_agent(request)
            .await
            .map_err(|status| status.message().to_string())?
            .into_inner();
        while let Some(event) =
            tokio::time::timeout(std::time::Duration::from_secs(5), events.next())
                .await
                .map_err(|_| "no event within 5 s".to_string())?
        {
            match event.map_err(|status| status.message().to_string())?.event {
                Some(execution_event::Event::ExecutionFailed(failed)) => {
                    let started = service
                        .list_executions_for_tenant(tenant_id, Some(agent.id), None, 10, 0)
                        .await
                        .unwrap();
                    if started.is_empty() {
                        return Err(failed.reason);
                    }
                    break;
                }
                Some(execution_event::Event::ExecutionStarted(_)) => {
                    let started = service
                        .list_executions_for_tenant(tenant_id, Some(agent.id), None, 10, 0)
                        .await
                        .unwrap();
                    if let Some(execution) = started.into_iter().next() {
                        return Ok(execution);
                    }
                }
                _ => {}
            }
        }
        service
            .list_executions_for_tenant(tenant_id, Some(agent.id), None, 10, 0)
            .await
            .unwrap()
            .into_iter()
            .next()
            .ok_or_else(|| "the stream ended with no execution started".to_string())
    }

    /// The same agent started for a tenant user runs in the tenant context.
    #[tokio::test]
    async fn an_execution_whose_manifest_names_the_tenant_context_starts_for_a_tenant_user() {
        let tenant_id = CoreTenantId::consumer();
        let mut agent = make_agent("executor", None, None);
        agent.manifest.spec.security_context = Some("aegis-tenant-user".to_string());
        let (service, _runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let mut input = workflow_step_input(VolumeId::new(), uuid::Uuid::new_v4());
        input.workflow_execution_id = None;
        // A run started on its own has no workflow workspace (AEGIS ITEM-176).
        input.workspace_volume_id = None;
        let tenant_user = caller(
            "u-tenant",
            crate::domain::iam::IdentityKind::TenantUser {
                tenant_slug: "acme".to_string(),
            },
        );

        let id = service
            .start_execution(
                agent.id,
                input,
                "aegis-tenant-user".to_string(),
                Some(&tenant_user),
            )
            .await
            .expect("a tenant user's execution runs in its own context");
        let execution = service.get_execution_unscoped(id).await.unwrap();
        assert_eq!(execution.security_context_name, "aegis-tenant-user");
    }

    /// A service account is never the user an execution acts for: with no
    /// workflow (or one started by no person) the execution has no user, so
    /// a tool that needs one is refused, never run as the worker.
    #[tokio::test]
    async fn a_service_accounts_subject_is_never_the_acting_user() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("executor", None, None);
        let (service, _runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let mut input = workflow_step_input(VolumeId::new(), uuid::Uuid::new_v4());
        input.workflow_execution_id = None;
        // A run started on its own has no workflow workspace (AEGIS ITEM-176).
        input.workspace_volume_id = None;

        let id = service
            .start_execution(
                agent.id,
                input,
                "test-ctx".to_string(),
                Some(&temporal_worker()),
            )
            .await
            .unwrap();

        let execution = service.get_execution_unscoped(id).await.unwrap();
        assert_eq!(execution.initiating_user_sub, None);
    }

    /// A workflow execution written before migration 041 (no starter) gives
    /// the agent no user.
    #[tokio::test]
    async fn a_workflow_with_no_starter_gives_no_user() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("executor", None, None);
        let (workflows, workflow_execution_id) = workflow_started_by(&tenant_id, None).await;
        let (service, _runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let service = service.with_workflow_executions(workflows);
        let id = service
            .start_execution(
                agent.id,
                workflow_step_input(VolumeId::new(), workflow_execution_id),
                "test-ctx".to_string(),
                Some(&temporal_worker()),
            )
            .await
            .unwrap();
        let execution = service.get_execution_unscoped(id).await.unwrap();
        assert_eq!(execution.initiating_user_sub, None);
    }

    /// An agent state starts only in a workflow execution its tenant has on
    /// record. Another tenant's and one nobody recorded are refused in the
    /// same words, and nothing is recorded or spawned.
    #[tokio::test]
    async fn an_agent_state_starts_only_in_a_workflow_execution_on_record() {
        let tenant_id = CoreTenantId::consumer();
        let other = CoreTenantId::new("other-tenant".to_string()).unwrap();
        let agent = make_agent("executor", None, None);
        let (theirs, their_run) = workflow_started_by(&other, Some("u-elsewhere")).await;
        let (ours, _) = workflow_started_by(&tenant_id, Some("u-starter")).await;
        let mut answers = Vec::new();
        for (workflows, named) in [(theirs, their_run), (ours, uuid::Uuid::new_v4())] {
            let (service, runtime, _gw) =
                workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
            let service = service.with_workflow_executions(workflows);
            let refused = service
                .start_execution(
                    agent.id,
                    workflow_step_input(VolumeId::new(), named),
                    "test-ctx".to_string(),
                    Some(&temporal_worker()),
                )
                .await
                .expect_err("the workflow execution is not on record");
            assert!(
                matches!(
                    refused.downcast_ref::<ExecutionError>(),
                    Some(ExecutionError::Refused(_))
                ),
                "failed, not refused: {refused:#}"
            );
            answers.push(refused.to_string());
            let recorded = service
                .list_executions_for_tenant(&tenant_id, Some(agent.id), None, 10, 0)
                .await
                .unwrap();
            assert!(recorded.is_empty(), "{} recorded", recorded.len());
            assert!(
                runtime.spawned.lock().unwrap().is_empty(),
                "an agent container was spawned"
            );
        }
        assert!(answers[0].contains("has no record"), "{}", answers[0]);
        assert_eq!(answers[0], answers[1]);
    }

    /// Nor does a child start when the workflow execution its parent, or the
    /// first execution above that, runs in is not on record: it is refused
    /// and not recorded, whatever its parent was given.
    #[tokio::test]
    async fn a_child_starts_only_in_a_workflow_execution_on_record() {
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let (workflows, own) = workflow_started_by(&tenant, Some("u-starter")).await;
        for (run, starts) in [(own, true), (uuid::Uuid::new_v4(), false)] {
            let parent_agent = make_agent("parent-worker", None, None);
            let child_agent = make_agent("child-worker", None, None);
            let mut first = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");
            first.input.workflow_execution_id = Some(run);
            first.input.input["contexts"] = serde_json::json!({ "nuclear-notes": CONTEXT_BINDING });
            // A child names no workflow execution of its own: it runs in the
            // first one's.
            let mut below_input = first.input.clone();
            below_input.workflow_execution_id = None;
            let below = Execution::new_child(parent_agent.id, below_input, 1, &first).unwrap();
            let (service, executions) =
                build_child_spawn_service(&tenant, &parent_agent, &child_agent, &first).await;
            executions.save_for_tenant(&tenant, &below).await.unwrap();
            let service = service.with_workflow_executions(workflows.clone());

            for (which, parent) in [("the first", first.id), ("a child", below.id)] {
                let started = service
                    .start_child_execution(
                        child_agent.id,
                        input_with(serde_json::json!({ "task": "read" })),
                        parent,
                    )
                    .await;
                match started {
                    Ok(_) => assert!(starts, "below {which}: a child was started"),
                    Err(e) => {
                        assert!(!starts, "below {which}: {e:#}");
                        assert!(
                            matches!(
                                e.downcast_ref::<ExecutionError>(),
                                Some(ExecutionError::Refused(_))
                            ),
                            "below {which}: failed, not refused: {e:#}"
                        );
                        assert!(
                            e.to_string().contains("has no record"),
                            "below {which}: {e}"
                        );
                    }
                }
            }
            let children = service
                .list_executions_for_tenant(&tenant, Some(child_agent.id), None, 10, 0)
                .await
                .unwrap();
            assert_eq!(children.len(), if starts { 2 } else { 0 });
        }
    }

    /// A person who starts an agent is the user it acts for, as before.
    #[tokio::test]
    async fn a_person_who_starts_an_agent_is_its_acting_user() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("executor", None, None);
        let (workflows, workflow_execution_id) =
            workflow_started_by(&tenant_id, Some("u-person")).await;
        let (service, _runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let service = service.with_workflow_executions(workflows);
        let person = caller(
            "u-person",
            crate::domain::iam::IdentityKind::ConsumerUser {
                zaru_tier: crate::domain::iam::ZaruTier::Free,
                tenant_id: tenant_id.clone(),
            },
        );
        let id = service
            .start_execution(
                agent.id,
                workflow_step_input(VolumeId::new(), workflow_execution_id),
                "test-ctx".to_string(),
                Some(&person),
            )
            .await
            .unwrap();
        let execution = service.get_execution_unscoped(id).await.unwrap();
        assert_eq!(execution.initiating_user_sub.as_deref(), Some("u-person"));
    }

    /// aa ITEM-443: a run holds its own tenant from its start, also in a
    /// store that keeps it as it is given; its judges are checked against it.
    #[tokio::test]
    async fn a_started_run_holds_the_tenant_it_was_started_in() {
        let tenant_id = CoreTenantId::new("t-other").unwrap();
        let mut agent = make_agent("executor", None, None);
        agent.tenant_id = tenant_id.clone();
        let (service, _runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let mut input = workflow_step_input(VolumeId::new(), uuid::Uuid::new_v4());
        input.workflow_execution_id = None;
        // A run started on its own has no workflow workspace (AEGIS ITEM-176).
        input.workspace_volume_id = None;
        input.input = serde_json::json!({ "tenant_id": "t-other" });
        let id = service
            .start_execution(agent.id, input, "test-ctx".to_string(), None)
            .await
            .unwrap();
        let execution = service.get_execution_unscoped(id).await.unwrap();
        assert_eq!(execution.tenant_id, tenant_id);
    }

    fn operator_caller() -> UserIdentity {
        caller(
            "u-operator",
            crate::domain::iam::IdentityKind::Operator {
                aegis_role: crate::domain::iam::AegisRole::Operator,
            },
        )
    }

    /// AEGIS security-audits/014 §5, B's caveat: a run an operator starts
    /// records the operator's kind with its person, and a child run inherits
    /// it as it inherits the person.
    #[tokio::test]
    async fn an_operators_start_records_the_operator_kind_and_its_child_inherits_it() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("executor", None, None);
        let (service, _runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let mut input = workflow_step_input(VolumeId::new(), uuid::Uuid::new_v4());
        input.workflow_execution_id = None;
        // A run started on its own has no workflow workspace (AEGIS ITEM-176).
        input.workspace_volume_id = None;
        let operator = operator_caller();
        let id = service
            .start_execution(
                agent.id,
                input.clone(),
                "aegis-system-operator".to_string(),
                Some(&operator),
            )
            .await
            .unwrap();
        let execution = service.get_execution_unscoped(id).await.unwrap();
        assert_eq!(execution.initiating_user_sub.as_deref(), Some("u-operator"));
        assert_eq!(
            execution.initiating_user_kind,
            Some(operator.identity_kind.clone())
        );
        let child =
            crate::domain::execution::Execution::new_child(agent.id, input, 3, &execution).unwrap();
        assert_eq!(child.initiating_user_kind, Some(operator.identity_kind));
    }

    /// A run with no person records no kind: a service account's own start,
    /// and a workflow's agent state the worker starts for the workflow's
    /// starter (whose kind the workflow execution does not record), rebuild
    /// as they always did.
    #[tokio::test]
    async fn a_run_with_no_person_or_a_workflows_agent_state_records_no_kind() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("executor", None, None);
        let (workflows, workflow_execution_id) =
            workflow_started_by(&tenant_id, Some("u-starter")).await;
        let (service, _runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let service = service.with_workflow_executions(workflows);
        let mut own = workflow_step_input(VolumeId::new(), uuid::Uuid::new_v4());
        own.workflow_execution_id = None;
        // A run started on its own has no workflow workspace (AEGIS ITEM-176).
        own.workspace_volume_id = None;
        for input in [
            own,
            workflow_step_input(VolumeId::new(), workflow_execution_id),
        ] {
            let id = service
                .start_execution(
                    agent.id,
                    input,
                    "test-ctx".to_string(),
                    Some(&temporal_worker()),
                )
                .await
                .unwrap();
            let execution = service.get_execution_unscoped(id).await.unwrap();
            assert_eq!(execution.initiating_user_kind, None);
        }
    }

    /// The kind recorded is the authenticated caller's, never a value the
    /// run's input names.
    #[tokio::test]
    async fn the_recorded_kind_of_a_run_is_never_taken_from_its_input() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("executor", None, None);
        let (service, _runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let person = caller(
            "u-person",
            crate::domain::iam::IdentityKind::ConsumerUser {
                zaru_tier: crate::domain::iam::ZaruTier::Free,
                tenant_id: tenant_id.clone(),
            },
        );
        let mut input = workflow_step_input(VolumeId::new(), uuid::Uuid::new_v4());
        input.workflow_execution_id = None;
        // A run started on its own has no workflow workspace (AEGIS ITEM-176).
        input.workspace_volume_id = None;
        input.input = serde_json::json!({
            "tenant_id": "zaru-consumer",
            "identity_kind": { "Operator": { "aegis_role": "Admin" } },
            "initiating_user_kind": { "Operator": { "aegis_role": "Admin" } },
        });
        let id = service
            .start_execution(agent.id, input, "test-ctx".to_string(), Some(&person))
            .await
            .unwrap();
        let execution = service.get_execution_unscoped(id).await.unwrap();
        assert_eq!(execution.initiating_user_kind, Some(person.identity_kind));
    }

    fn a_workload(
        tenant_id: &CoreTenantId,
    ) -> (
        crate::domain::workload_identity_exchange::WorkloadInitiator,
        UserIdentity,
    ) {
        let initiator = crate::domain::workload_identity_exchange::WorkloadInitiator {
            binding: crate::domain::workload_identity_exchange::MachineTokenBinding {
                id: uuid::Uuid::new_v4(),
                revision: 1,
            },
            issuer: uuid::Uuid::new_v4(),
            src: serde_json::json!({ "sha": "0123abcd" }),
        };
        let sub = initiator.subject(tenant_id);
        let identity = initiator.identity(&sub, tenant_id);
        (initiator, identity)
    }

    /// AEGIS ADR-164 W9: an agent state of a workflow run a workload started
    /// carries the workload, read from the run's record, and a child of it
    /// inherits it; it records no kind (B's caveat), as before.
    #[tokio::test]
    async fn a_workload_started_runs_agent_state_and_its_child_carry_the_workload() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("executor", None, None);
        let (initiator, identity) = a_workload(&tenant_id);
        let (workflows, workflow_execution_id) =
            workflow_started_by(&tenant_id, Some(&identity.sub)).await;
        let mut run =
            crate::domain::repository::WorkflowExecutionRepository::find_by_id_for_tenant(
                workflows.as_ref(),
                &tenant_id,
                crate::domain::execution::ExecutionId(workflow_execution_id),
            )
            .await
            .unwrap()
            .unwrap();
        run.initiating_identity_kind = Some(identity.identity_kind.clone());
        run.workload_initiator = Some(initiator.clone());
        crate::domain::repository::WorkflowExecutionRepository::save_for_tenant(
            workflows.as_ref(),
            &tenant_id,
            &run,
        )
        .await
        .unwrap();
        let (service, _runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let service = service.with_workflow_executions(workflows);
        let input = workflow_step_input(VolumeId::new(), workflow_execution_id);
        let id = service
            .start_execution(
                agent.id,
                input.clone(),
                "test-ctx".to_string(),
                Some(&temporal_worker()),
            )
            .await
            .unwrap();
        let execution = service.get_execution_unscoped(id).await.unwrap();
        assert_eq!(
            execution.initiating_user_sub.as_deref(),
            Some(identity.sub.as_str())
        );
        assert_eq!(execution.workload_initiator.as_ref(), Some(&initiator));
        assert_eq!(execution.initiating_user_kind, None);
        let child =
            crate::domain::execution::Execution::new_child(agent.id, input, 3, &execution).unwrap();
        assert_eq!(child.workload_initiator, Some(initiator));
    }

    /// AEGIS ADR-164 W9: an agent started in a dispatch's scope records the
    /// workload the scope acts for, and a child of it inherits it. A scope
    /// that acts for none records none.
    #[tokio::test]
    async fn an_agent_started_in_a_workloads_scope_records_the_workload() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("executor", None, None);
        let (initiator, identity) = a_workload(&tenant_id);
        let (service, _runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let mut input = workflow_step_input(VolumeId::new(), uuid::Uuid::new_v4());
        input.workflow_execution_id = None;
        input.workspace_volume_id = None;
        input.input = serde_json::json!({});
        for workload in [Some(initiator), None] {
            let scope = crate::domain::iam::TenantScope::new(
                tenant_id.clone(),
                identity.identity_kind.clone(),
            )
            .with_workload(workload.clone());
            let id = service
                .start_execution_in_scope(
                    agent.id,
                    input.clone(),
                    "test-ctx".to_string(),
                    Some(&identity),
                    &scope,
                )
                .await
                .unwrap();
            let execution = service.get_execution_unscoped(id).await.unwrap();
            assert_eq!(execution.workload_initiator, workload);
            let child = crate::domain::execution::Execution::new_child(
                agent.id,
                input.clone(),
                3,
                &execution,
            )
            .unwrap();
            assert_eq!(child.workload_initiator, workload);
        }
    }

    /// A person's run, and a person's agent state of a workflow run, carry
    /// no workload: their rows are as before.
    #[tokio::test]
    async fn a_persons_run_carries_no_workload() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("executor", None, None);
        let (workflows, workflow_execution_id) =
            workflow_started_by(&tenant_id, Some("u-person")).await;
        let (service, _runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let service = service.with_workflow_executions(workflows);
        let person = caller(
            "u-person",
            crate::domain::iam::IdentityKind::ConsumerUser {
                zaru_tier: crate::domain::iam::ZaruTier::Free,
                tenant_id: tenant_id.clone(),
            },
        );
        for identity in [person, temporal_worker()] {
            let id = service
                .start_execution(
                    agent.id,
                    workflow_step_input(VolumeId::new(), workflow_execution_id),
                    "test-ctx".to_string(),
                    Some(&identity),
                )
                .await
                .unwrap();
            let execution = service.get_execution_unscoped(id).await.unwrap();
            assert_eq!(execution.workload_initiator, None);
        }
    }

    /// T2: a manifest volume at the workflow workspace's mount path is not
    /// created for a workflow execution; the workflow's workspace takes its
    /// place, so the Agent state and the later ContainerRun see one volume.
    #[tokio::test]
    async fn manifest_volume_at_the_workspace_path_yields_to_the_workflow_workspace() {
        let tenant_id = CoreTenantId::consumer();
        let mut agent = make_agent("executor", None, Some("/workspace"));
        // AEGIS ADR-005 O4: a tool-less agent with a read-write volume is refused.
        agent.manifest.spec.tools = vec!["cmd.run".to_string()];
        let (service, runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;

        let workspace = VolumeId::new();
        service
            .start_execution(
                agent.id,
                workflow_step_input(workspace, uuid::Uuid::new_v4()),
                "test-ctx".to_string(),
                None,
            )
            .await
            .unwrap();

        let spawned = wait_for_spawn(runtime.as_ref()).await;
        assert_eq!(spawned.volumes.len(), 1, "volumes: {:?}", spawned.volumes);
        assert_eq!(spawned.volumes[0].volume_id, workspace);
        assert_eq!(spawned.volumes[0].mount_point, PathBuf::from("/workspace"));
    }

    /// The bootstrap's wait on the dispatch gateway carries no timeout (AEGIS
    /// ADR-040, "bootstrap.py — Dispatch Loop": "timeout=0 → no timeout
    /// (required for long-running dispatch loops)"), so the container is given
    /// no bound for it: not the iteration's, which the supervisor enforces by
    /// terminating the container, and not one model call's, which the inner
    /// loop enforces.
    #[tokio::test]
    async fn container_env_carries_no_bound_for_the_bootstraps_wait() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("executor", None, None);
        let (service, runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        service
            .start_execution(
                agent.id,
                workflow_step_input(VolumeId::new(), uuid::Uuid::new_v4()),
                "test-ctx".to_string(),
                None,
            )
            .await
            .unwrap();

        let spawned = wait_for_spawn(runtime.as_ref()).await;
        assert!(
            !spawned.env.contains_key("AEGIS_ITERATION_TIMEOUT_SECONDS"),
            "the bootstrap's wait is unbounded (ADR-040): {:?}",
            spawned.env
        );
        assert!(
            !spawned.env.contains_key("AEGIS_LLM_TIMEOUT_SECONDS"),
            "one model call is bounded by the inner loop, not the bootstrap: {:?}",
            spawned.env
        );
    }

    /// A manifest's own iteration bound and model-call bound reach the
    /// supervisor and the inner loop, not the container's environment.
    #[tokio::test]
    async fn manifest_bounds_do_not_reach_the_container_env() {
        let tenant_id = CoreTenantId::consumer();
        let mut agent = make_agent("executor", None, None);
        agent.manifest.spec.execution = Some(crate::domain::agent::ExecutionStrategy {
            iteration_timeout: Some("15m".to_string()),
            llm_timeout_seconds: Some(120),
            ..Default::default()
        });
        let (service, runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        service
            .start_execution(
                agent.id,
                workflow_step_input(VolumeId::new(), uuid::Uuid::new_v4()),
                "test-ctx".to_string(),
                None,
            )
            .await
            .unwrap();

        let spawned = wait_for_spawn(runtime.as_ref()).await;
        assert!(
            !spawned.env.contains_key("AEGIS_ITERATION_TIMEOUT_SECONDS"),
            "env: {:?}",
            spawned.env
        );
        assert!(
            !spawned.env.contains_key("AEGIS_LLM_TIMEOUT_SECONDS"),
            "env: {:?}",
            spawned.env
        );
    }

    /// A judge of a workflow's Agent state reads the workspace its worker wrote
    /// to, read-only, as it reads a worker's own volumes (ADR-049).
    #[tokio::test]
    async fn judge_inherits_the_workflow_workspace_of_its_worker() {
        let tenant_id = CoreTenantId::consumer();
        let parent_agent = make_agent("worker", None, None);
        let judge_agent = make_agent("judge", Some("judge"), None);
        let parent_execution = make_parent_execution(parent_agent.id);
        let workflow_execution_id = uuid::Uuid::new_v4();

        let mut workspace = Volume::new(
            format!("workspace-{}", parent_execution.id),
            tenant_id.clone(),
            StorageClass::persistent(),
            VolumeBackend::HostPath {
                path: PathBuf::from("/tmp/workflow-workspace"),
            },
            1024 * 1024,
            VolumeOwnership::workflow(workflow_execution_id),
        )
        .unwrap();
        workspace.mark_available().unwrap();

        let (service, runtime, gw) = workspace_mount_service(
            &tenant_id,
            &[&parent_agent, &judge_agent],
            HashMap::from([(workspace.id, workspace.clone())]),
            &[&parent_execution],
        )
        .await;
        gw.register_volume(VolumeRegistration {
            volume_id: workspace.id,
            execution_id: parent_execution.id,
            workflow_execution_id: Some(workflow_execution_id),
            run_repository: None,
            container_uid: 1000,
            container_gid: 1000,
            policy: FsalAccessPolicy {
                read: vec!["/**".to_string()],
                write: vec!["/**".to_string()],
            },
            mount_point: PathBuf::from("/workspace"),
            remote_path: String::new(),
        });

        service
            .start_child_execution(
                judge_agent.id,
                ExecutionInput {
                    intent: Some("judge".to_string()),
                    input: serde_json::json!({ "tenant_id": "zaru-consumer" }),
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                },
                parent_execution.id,
            )
            .await
            .unwrap();

        let spawned = wait_for_spawn(runtime.as_ref()).await;
        assert_eq!(spawned.volumes.len(), 1, "volumes: {:?}", spawned.volumes);
        assert_eq!(spawned.volumes[0].mount_point, PathBuf::from("/workspace"));
        assert_eq!(spawned.volumes[0].access_mode, AccessMode::ReadOnly);
    }

    /// An agent whose `input_schema` requires `goal`, as the evaluation set's
    /// `eval-planner-agent` declares it.
    fn make_agent_requiring_goal() -> Agent {
        let mut agent = make_agent("planner", None, None);
        agent.manifest.spec.input_schema = Some(serde_json::json!({
            "type": "object",
            "properties": {
                "goal": { "type": "string" },
                "constraints": { "type": "string" }
            },
            "required": ["goal"]
        }));
        agent
    }

    /// The execution input the gRPC entry builds for a workflow's Agent
    /// state (`server.rs`): the blackboard as `context_overrides`, the tenant,
    /// and the state's rendered input as the string `workflow_input`.
    fn workflow_state_input(
        rendered_input: &str,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> ExecutionInput {
        ExecutionInput {
            intent: None,
            input: serde_json::json!({
                "context_overrides": {
                    "input": { "goal": "the workflow's own input" },
                    "tenant_id": "zaru-consumer"
                },
                "tenant_id": "zaru-consumer",
                "workflow_input": rendered_input,
            }),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id,
            attachments: Vec::new(),
        }
    }

    async fn input_schema_service(agent: &Agent) -> StandardExecutionService {
        let (service, _runtime, _gw) =
            workspace_mount_service(&CoreTenantId::consumer(), &[agent], HashMap::new(), &[]).await;
        service
    }

    /// ADR-092 D7 for a workflow's Agent state: the schema is checked against
    /// the state's own input, which the gRPC entry carries as `workflow_input`.
    /// A state whose input renders the object with `goal` as JSON text starts.
    #[tokio::test]
    async fn workflow_state_input_object_with_the_required_field_starts() {
        let agent = make_agent_requiring_goal();
        let service = input_schema_service(&agent).await;

        service
            .start_execution(
                agent.id,
                workflow_state_input(
                    r#"{"goal": "plan the module", "constraints": "none"}"#,
                    Some(uuid::Uuid::new_v4()),
                ),
                "test-ctx".to_string(),
                None,
            )
            .await
            .expect("a state whose input is the object with goal must start");
    }

    /// A ParallelAgents state's agents reach the gRPC entry without a
    /// workflow execution id; their input is the state's input all the same.
    #[tokio::test]
    async fn parallel_agents_state_input_object_with_the_required_field_starts() {
        let agent = make_agent_requiring_goal();
        let service = input_schema_service(&agent).await;

        service
            .start_execution(
                agent.id,
                workflow_state_input(r#"{"goal": "judge it"}"#, None),
                "test-ctx".to_string(),
                None,
            )
            .await
            .expect("a parallel state's agent whose input is the object with goal must start");
    }

    /// The same state rendering an object without `goal` is refused with the
    /// schema's own sentence.
    #[tokio::test]
    async fn workflow_state_input_object_without_the_required_field_is_refused() {
        let agent = make_agent_requiring_goal();
        let service = input_schema_service(&agent).await;

        let err = service
            .start_execution(
                agent.id,
                workflow_state_input(r#"{"constraints": "none"}"#, Some(uuid::Uuid::new_v4())),
                "test-ctx".to_string(),
                None,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains(r#"Input validation failed: "goal" is a required property"#),
            "got: {err}"
        );
    }

    /// A state whose input renders a plain string, for an agent whose schema
    /// wants an object, is refused with a sentence that says so.
    #[tokio::test]
    async fn workflow_state_input_string_for_an_object_schema_is_refused_as_a_string() {
        let agent = make_agent_requiring_goal();
        let service = input_schema_service(&agent).await;

        let err = service
            .start_execution(
                agent.id,
                workflow_state_input("Goal: plan the module", Some(uuid::Uuid::new_v4())),
                "test-ctx".to_string(),
                None,
            )
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("Input validation failed")
                && message.contains("the workflow state's input is a string")
                && message.contains("input_schema wants an object"),
            "got: {message}"
        );
    }

    /// aegis-architecture ITEM-534: an agent stored with a schema that names the
    /// next definition twice, forty times over, fails its own start at once.
    #[tokio::test]
    async fn an_agent_whose_schema_doubles_at_each_level_fails_its_own_start() {
        let mut agent = make_agent_requiring_goal();
        let mut defs = serde_json::Map::new();
        for n in 0..40 {
            let next = serde_json::json!({ "$ref": format!("#/$defs/d{}", n + 1) });
            defs.insert(
                format!("d{n}"),
                serde_json::json!({ "allOf": [next, next] }),
            );
        }
        defs.insert("d40".to_string(), serde_json::json!({ "type": "string" }));
        agent.manifest.spec.input_schema =
            Some(serde_json::json!({ "$ref": "#/$defs/d0", "$defs": defs }));
        let service = input_schema_service(&agent).await;

        let err = service
            .start_execution(
                agent.id,
                workflow_state_input(r#"{"goal": "plan"}"#, None),
                "test-ctx".to_string(),
                None,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Agent input_schema is invalid")
                && err.to_string().contains("steps"),
            "got: {err}"
        );
    }

    /// aegis-architecture ITEM-229: an agent's `input_schema` that `$ref`s an
    /// `http` URI is refused at start with a sentence naming it, and no
    /// request reaches the URI (SSRF); a nested `file` `$ref` is refused and
    /// nothing of the file reaches the error (local file read).
    #[tokio::test]
    async fn an_agent_input_schema_ref_outside_the_schema_is_refused_never_fetched_or_read() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/s.json", listener.local_addr().unwrap());
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                drop(stream);
            }
        });
        let path = std::env::temp_dir().join(format!("item-229-{}.json", uuid::Uuid::new_v4()));
        std::fs::write(
            &path,
            r#"{"leak": "item-229-file-content-must-not-be-read"}"#,
        )
        .unwrap();
        let file_ref = format!("file://{}#/leak", path.display());

        for schema in [
            serde_json::json!({ "$ref": url.clone() }),
            serde_json::json!({ "type": "object", "properties": { "goal": { "$ref": file_ref.clone() } } }),
        ] {
            let mut agent = make_agent("planner", None, None);
            agent.manifest.spec.input_schema = Some(schema);
            let service = input_schema_service(&agent).await;
            let err = service
                .start_execution(
                    agent.id,
                    ExecutionInput {
                        intent: Some("plan".to_string()),
                        input: serde_json::json!({ "goal": "plan it", "tenant_id": "zaru-consumer" }),
                        workspace_volume_id: None,
                        workspace_volume_mount_path: None,
                        workspace_remote_path: None,
                        workflow_execution_id: None,
                        attachments: Vec::new(),
                    },
                    "test-ctx".to_string(),
                    None,
                )
                .await
                .expect_err("a schema with a $ref outside it must not start");
            let message = err.to_string();
            assert!(message.contains("outside the schema"), "got: {message}");
            assert!(
                !message.contains("item-229-file-content-must-not-be-read"),
                "the file's content must not reach the error: {message}"
            );
        }
        std::fs::remove_file(&path).ok();
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the $ref target must never be fetched"
        );
    }

    /// A direct execution (`aegis.task.execute`: the caller's object with the
    /// tenant added) is validated against that object, as before: with
    /// `goal` it starts, without it it is refused.
    #[tokio::test]
    async fn direct_execution_input_is_validated_as_before() {
        let agent = make_agent_requiring_goal();
        let service = input_schema_service(&agent).await;
        let direct = |input: serde_json::Value| ExecutionInput {
            intent: Some("plan".to_string()),
            input,
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        };

        service
            .start_execution(
                agent.id,
                direct(serde_json::json!({ "goal": "plan it", "tenant_id": "zaru-consumer" })),
                "test-ctx".to_string(),
                None,
            )
            .await
            .expect("a direct execution with goal must start");

        let err = service
            .start_execution(
                agent.id,
                direct(serde_json::json!({ "tenant_id": "zaru-consumer" })),
                "test-ctx".to_string(),
                None,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains(r#"Input validation failed: "goal" is a required property"#),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn cross_tenant_child_spawn_is_rejected() {
        let tenant_id = CoreTenantId::consumer();
        let parent_agent = make_agent("parent-worker", None, None);
        let child_agent = make_agent("child-worker", None, None);

        // Parent execution belongs to zaru-consumer
        let parent_execution = make_parent_execution(parent_agent.id);

        let agent_repo = Arc::new(InMemoryAgentRepository::new());
        agent_repo
            .save_for_tenant(&tenant_id, &parent_agent)
            .await
            .unwrap();
        agent_repo
            .save_for_tenant(&tenant_id, &child_agent)
            .await
            .unwrap();

        let execution_repo: Arc<dyn ExecutionRepository> =
            Arc::new(InMemoryExecutionRepository::new());
        execution_repo
            .save_for_tenant(&tenant_id, &parent_execution)
            .await
            .unwrap();

        let runtime = Arc::new(TestRuntime::default());
        let supervisor = Arc::new(Supervisor::new(runtime.clone()));
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let volume_service = Arc::new(TestVolumeService {
            volumes: HashMap::new(),
        });

        let service = StandardExecutionService::new(
            agent_repo,
            volume_service,
            supervisor,
            execution_repo,
            event_bus,
            Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
        );

        // Attempt child spawn with a different tenant
        let err = service
            .start_child_execution(
                child_agent.id,
                ExecutionInput {
                    intent: Some("child-task".to_string()),
                    input: serde_json::json!({ "tenant_id": "other-tenant" }),
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                },
                parent_execution.id,
            )
            .await
            .unwrap_err();

        // DEC-83 CLAUSE-1040: the parent is read in the child's tenant.
        assert_eq!(
            err.to_string(),
            format!("Parent execution {} not found", parent_execution.id)
        );
    }

    fn make_parent_execution_with_tenant(agent_id: AgentId, tenant_slug: &str) -> Execution {
        Execution::new(
            agent_id,
            ExecutionInput {
                intent: Some("parent".to_string()),
                input: serde_json::json!({ "tenant_id": tenant_slug }),
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: None,
                attachments: Vec::new(),
            },
            1,
            "aegis-system-operator".to_string(),
        )
    }

    async fn build_child_spawn_service(
        tenant: &CoreTenantId,
        parent_agent: &Agent,
        child_agent: &Agent,
        parent_execution: &Execution,
    ) -> (StandardExecutionService, Arc<dyn ExecutionRepository>) {
        let agent_repo = Arc::new(InMemoryAgentRepository::new());
        agent_repo
            .save_for_tenant(tenant, parent_agent)
            .await
            .unwrap();
        agent_repo
            .save_for_tenant(tenant, child_agent)
            .await
            .unwrap();

        let execution_repo: Arc<dyn ExecutionRepository> =
            Arc::new(InMemoryExecutionRepository::new());
        execution_repo
            .save_for_tenant(tenant, parent_execution)
            .await
            .unwrap();

        let runtime = Arc::new(TestRuntime::default());
        let supervisor = Arc::new(Supervisor::new(runtime.clone()));
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let volume_service = Arc::new(TestVolumeService {
            volumes: HashMap::new(),
        });

        let service = StandardExecutionService::new(
            agent_repo,
            volume_service,
            supervisor,
            execution_repo.clone(),
            event_bus,
            Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
        );

        (service, execution_repo)
    }

    #[tokio::test]
    async fn start_child_execution_inherits_parent_tenant_when_child_input_omits_it() {
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let parent_agent = make_agent("parent-worker", None, None);
        let child_agent = make_agent("child-worker", None, None);
        let parent_execution = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");

        let (service, execution_repo) =
            build_child_spawn_service(&tenant, &parent_agent, &child_agent, &parent_execution)
                .await;

        let child_id = service
            .start_child_execution(
                child_agent.id,
                ExecutionInput {
                    intent: Some("child-task".to_string()),
                    input: serde_json::json!({ "task": "do-thing" }),
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                },
                parent_execution.id,
            )
            .await
            .expect("child spawn should inherit parent tenant");

        let child = execution_repo
            .find_by_id_for_tenant(&tenant, child_id)
            .await
            .unwrap()
            .expect("child execution should be persisted under inherited tenant");

        let stored_tenant = child.input.input.get("tenant_id").and_then(|v| v.as_str());
        assert_eq!(
            stored_tenant,
            Some("u-abc123"),
            "child input should have tenant_id injected from parent; got {stored_tenant:?}"
        );
    }

    /// The link to a parent ends when the parent is deleted, so a child's own
    /// record says that who chose the input above it is not known.
    #[tokio::test]
    async fn a_child_records_that_who_chose_its_parents_input_is_not_known() {
        use crate::domain::repository::WorkflowExecutionRepository;
        const KEY: &str = crate::domain::execution::INPUT_CHOOSER_UNKNOWN_KEY;
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let (persons, persons_run) = workflow_started_by(&tenant, Some("u-starter")).await;
        let (unsaid, unsaid_run) = workflow_started_by(&tenant, Some("u-starter")).await;
        let mut run = unsaid
            .find_by_id_for_tenant(&tenant, ExecutionId(unsaid_run))
            .await
            .unwrap()
            .expect("the run");
        run.blackboard.set(
            crate::domain::workflow::INPUT_CHOOSER_UNKNOWN_BLACKBOARD_KEY.to_string(),
            serde_json::json!(true),
        );
        unsaid.save_for_tenant(&tenant, &run).await.unwrap();

        // The case, whether the parent says it itself, its run, the runs the
        // node holds, and whether the child says so.
        for (case, marked, run, runs, unknown) in [
            ("a person's execution", false, None, None, false),
            ("a marked execution", true, None, None, true),
            (
                "a person's run",
                false,
                Some(persons_run),
                Some(persons),
                false,
            ),
            (
                "a run that does not say it",
                false,
                Some(unsaid_run),
                Some(unsaid),
                true,
            ),
        ] {
            let parent_agent = make_agent("parent-worker", None, None);
            let child_agent = make_agent("child-worker", None, None);
            let mut parent = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");
            if marked {
                parent.input.input[KEY] = serde_json::json!(true);
            }
            parent.input.workflow_execution_id = run;
            let (mut service, executions) =
                build_child_spawn_service(&tenant, &parent_agent, &child_agent, &parent).await;
            if let Some(runs) = runs {
                service = service.with_workflow_executions(runs);
            }
            let child_id = service
                .start_child_execution(
                    child_agent.id,
                    ExecutionInput {
                        intent: Some("child-task".to_string()),
                        input: serde_json::json!({ "task": "do-thing" }),
                        workspace_volume_id: None,
                        workspace_volume_mount_path: None,
                        workspace_remote_path: None,
                        workflow_execution_id: None,
                        attachments: Vec::new(),
                    },
                    parent.id,
                )
                .await
                .unwrap_or_else(|e| panic!("the child of {case} starts: {e}"));
            let child = executions
                .find_by_id_for_tenant(&tenant, child_id)
                .await
                .unwrap()
                .expect("the child's record");
            assert_eq!(
                child.input.input.get(KEY) == Some(&serde_json::json!(true)),
                unknown,
                "the child of {case}: {}",
                child.input.input
            );
        }
    }

    /// Keeps what each run was started as, read when its container starts.
    #[derive(Default)]
    struct StartKindRuntime {
        kinds: Mutex<Vec<Option<bool>>>,
    }

    impl StartKindRuntime {
        async fn nth(&self, n: usize) -> Option<bool> {
            for _ in 0..500 {
                if let Some(kind) = self.kinds.lock().unwrap().get(n) {
                    return *kind;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("run {n} started no container")
        }
    }

    #[async_trait]
    impl AgentRuntime for StartKindRuntime {
        async fn spawn(&self, config: WorkerRuntimeConfig) -> Result<InstanceId, RuntimeError> {
            let kind = crate::application::dispatch_capability::DispatchCapabilities::global()
                .started_as_judge(&config.execution_id);
            self.kinds.lock().unwrap().push(kind);
            Ok(InstanceId::new("start-kind-instance"))
        }

        async fn execute(
            &self,
            id: &InstanceId,
            input: TaskInput,
        ) -> Result<TaskOutput, RuntimeError> {
            TestRuntime::default().execute(id, input).await
        }

        async fn terminate(&self, _id: &InstanceId) -> Result<(), RuntimeError> {
            Ok(())
        }

        async fn status(&self, id: &InstanceId) -> Result<InstanceStatus, RuntimeError> {
            TestRuntime::default().status(id).await
        }
    }

    /// A launch keeps what its run was started as beside the run's token, for
    /// a child run and for a top-level one.
    #[tokio::test]
    async fn a_launch_keeps_whether_its_run_was_started_as_a_judge() {
        use crate::application::dispatch_capability::as_judge;
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let parent_agent = make_agent("parent-worker", None, None);
        let mut child_agent = make_agent("child-worker", None, None);
        // A start of its own runs an agent of its own tenant alone.
        child_agent.tenant_id = tenant.clone();
        let parent_execution = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");
        let agent_repo = Arc::new(InMemoryAgentRepository::new());
        for agent in [&parent_agent, &child_agent] {
            agent_repo.save_for_tenant(&tenant, agent).await.unwrap();
        }
        let execution_repo: Arc<dyn ExecutionRepository> =
            Arc::new(InMemoryExecutionRepository::new());
        execution_repo
            .save_for_tenant(&tenant, &parent_execution)
            .await
            .unwrap();
        let runtime = Arc::new(StartKindRuntime::default());
        let service = StandardExecutionService::new(
            agent_repo,
            Arc::new(TestVolumeService {
                volumes: HashMap::new(),
            }),
            Arc::new(Supervisor::new(runtime.clone())),
            execution_repo,
            Arc::new(EventBus::with_default_capacity()),
            Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
        );
        let task = || ExecutionInput {
            intent: Some("task".to_string()),
            input: serde_json::json!({ "tenant_id": "u-abc123" }),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        };
        let context = || "test-ctx".to_string();

        as_judge(service.start_child_execution(child_agent.id, task(), parent_execution.id))
            .await
            .unwrap();
        assert_eq!(runtime.nth(0).await, Some(true), "a judge's child start");
        service
            .start_child_execution(child_agent.id, task(), parent_execution.id)
            .await
            .unwrap();
        assert_eq!(runtime.nth(1).await, Some(false), "another child start");
        as_judge(service.start_execution(child_agent.id, task(), context(), None))
            .await
            .unwrap();
        assert_eq!(runtime.nth(2).await, Some(true), "a judge's own start");
        service
            .start_execution(child_agent.id, task(), context(), None)
            .await
            .unwrap();
        assert_eq!(runtime.nth(3).await, Some(false), "another start");
    }

    #[tokio::test]
    async fn start_child_execution_accepts_explicit_matching_child_tenant() {
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let parent_agent = make_agent("parent-worker", None, None);
        let child_agent = make_agent("child-worker", None, None);
        let parent_execution = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");

        let (service, _repo) =
            build_child_spawn_service(&tenant, &parent_agent, &child_agent, &parent_execution)
                .await;

        service
            .start_child_execution(
                child_agent.id,
                ExecutionInput {
                    intent: Some("child-task".to_string()),
                    input: serde_json::json!({ "tenant_id": "u-abc123" }),
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                },
                parent_execution.id,
            )
            .await
            .expect("matching explicit child tenant should be accepted");
    }

    #[tokio::test]
    async fn start_child_execution_rejects_explicit_mismatched_child_tenant() {
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let parent_agent = make_agent("parent-worker", None, None);
        let child_agent = make_agent("child-worker", None, None);
        let parent_execution = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");

        let (service, _repo) =
            build_child_spawn_service(&tenant, &parent_agent, &child_agent, &parent_execution)
                .await;

        let err = service
            .start_child_execution(
                child_agent.id,
                ExecutionInput {
                    intent: Some("child-task".to_string()),
                    input: serde_json::json!({ "tenant_id": "u-xyz789" }),
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                },
                parent_execution.id,
            )
            .await
            .unwrap_err();

        // DEC-83 CLAUSE-1040: the parent is read in the child's tenant.
        assert_eq!(
            err.to_string(),
            format!("Parent execution {} not found", parent_execution.id)
        );
    }

    /// DEC-83 CLAUSE-1040: a child whose input names its tenant (gRPC
    /// ExecuteAgent writes the caller's, then streams this error to it)
    /// reads its parent in that tenant. A parent of another tenant is
    /// answered as an unknown id is, and its tenant is never named.
    #[tokio::test]
    async fn a_parent_in_another_tenant_is_answered_as_unknown_naming_no_tenant() {
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let parent_agent = make_agent("parent-worker", None, None);
        let child_agent = make_agent("child-worker", None, None);
        let parent_execution = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");

        let (service, _repo) =
            build_child_spawn_service(&tenant, &parent_agent, &child_agent, &parent_execution)
                .await;

        let in_other_tenant = || ExecutionInput {
            intent: Some("child-task".to_string()),
            input: serde_json::json!({ "tenant_id": "u-xyz789" }),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        };
        let foreign = service
            .start_child_execution(child_agent.id, in_other_tenant(), parent_execution.id)
            .await
            .unwrap_err()
            .to_string();
        let unknown_id = crate::domain::execution::ExecutionId::new();
        let unknown = service
            .start_child_execution(child_agent.id, in_other_tenant(), unknown_id)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            foreign,
            format!("Parent execution {} not found", parent_execution.id)
        );
        assert_eq!(unknown, format!("Parent execution {unknown_id} not found"));
        assert!(!foreign.contains("u-abc123"), "{foreign}");
    }

    /// A child's input for the security-context tests below.
    fn child_input() -> ExecutionInput {
        ExecutionInput {
            intent: Some("child-task".to_string()),
            input: serde_json::json!({ "task": "do-thing" }),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        }
    }

    /// AEGIS DEC-103 CLAUSE-859 (ADR-103 D4): an agent handler's child runs
    /// in its manifest's security context, or else in its parent's, as
    /// ADR-102 starts a root execution in its manifest's.
    #[tokio::test]
    async fn a_child_runs_in_its_manifests_security_context_else_its_parents() {
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let parent_agent = make_agent("parent-worker", None, None);
        let parent_execution = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");

        let mut declaring = make_agent("declaring-handler", None, None);
        declaring.manifest.spec.security_context = Some("aegis-system-agent-runtime".to_string());
        let (service, execution_repo) =
            build_child_spawn_service(&tenant, &parent_agent, &declaring, &parent_execution).await;
        let child_id = service
            .start_child_execution(declaring.id, child_input(), parent_execution.id)
            .await
            .expect("the child starts");
        let child = execution_repo
            .find_by_id_for_tenant(&tenant, child_id)
            .await
            .unwrap()
            .expect("the child is recorded");
        assert_eq!(
            child.security_context_name, "aegis-system-agent-runtime",
            "a child whose manifest names a context runs in it, not in its parent's"
        );

        let plain = make_agent("plain-handler", None, None);
        let (service, execution_repo) =
            build_child_spawn_service(&tenant, &parent_agent, &plain, &parent_execution).await;
        let child_id = service
            .start_child_execution(plain.id, child_input(), parent_execution.id)
            .await
            .expect("the child starts");
        let child = execution_repo
            .find_by_id_for_tenant(&tenant, child_id)
            .await
            .unwrap()
            .expect("the child is recorded");
        assert_eq!(
            child.security_context_name, parent_execution.security_context_name,
            "a child whose manifest names no context runs in its parent's"
        );
    }

    /// A child's manifest naming an `aegis-tenant-*` context is refused
    /// unless its parent's person is a tenant user, as at a root start
    /// (AEGIS security-audits/014); nothing is started.
    #[tokio::test]
    async fn a_childs_tenant_context_is_refused_unless_its_parents_person_is_a_tenant_user() {
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let parent_agent = make_agent("parent-worker", None, None);
        let parent_execution = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");
        let mut tenant_context = make_agent("tenant-context-handler", None, None);
        tenant_context.manifest.spec.security_context = Some("aegis-tenant-user".to_string());
        let (service, _repo) =
            build_child_spawn_service(&tenant, &parent_agent, &tenant_context, &parent_execution)
                .await;

        let err = service
            .start_child_execution(tenant_context.id, child_input(), parent_execution.id)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("reserved for tenant users"),
            "expected the tenant-context refusal, got: {err}"
        );
    }

    /// A child runs in its parent's workflow execution: one that names it
    /// starts, also below another child, and one that names any other is
    /// answered as one that names a workflow execution not on record, and is
    /// not recorded.
    #[tokio::test]
    async fn a_child_runs_in_its_parents_workflow_execution() {
        use crate::domain::repository::WorkflowExecutionRepository;
        let tenant = CoreTenantId::consumer();
        let (workflows, own) = workflow_started_by(&tenant, Some("u-person")).await;
        let (others, another) = workflow_started_by(&tenant, Some("u-member")).await;
        let recorded = others
            .find_by_id_for_tenant(&tenant, ExecutionId(another))
            .await
            .unwrap()
            .expect("the other workflow execution");
        workflows.save_for_tenant(&tenant, &recorded).await.unwrap();

        let in_workflow = |run: uuid::Uuid| {
            let mut input = child_input();
            input.input["tenant_id"] = serde_json::json!("zaru-consumer");
            input.workflow_execution_id = Some(run);
            input
        };
        for parents_run in [Some(own), None] {
            let parent_agent = make_agent("parent-worker", None, None);
            let child_agent = make_agent("child-worker", None, None);
            let mut parent = make_parent_execution(parent_agent.id);
            parent.initiating_user_sub = Some("u-person".to_string());
            parent.input.workflow_execution_id = parents_run;
            // A child that names no workflow execution, as a judge's start
            // does: its run is its root's.
            let mut below_input = parent.input.clone();
            below_input.workflow_execution_id = None;
            let below = Execution::new_child(parent_agent.id, below_input, 1, &parent).unwrap();
            let (service, executions) =
                build_child_spawn_service(&tenant, &parent_agent, &child_agent, &parent).await;
            executions.save_for_tenant(&tenant, &below).await.unwrap();
            let service = service.with_workflow_executions(workflows.clone());

            for starter in [parent.id, below.id] {
                let mut answers = Vec::new();
                for named in [another, uuid::Uuid::new_v4()] {
                    let refused = service
                        .start_child_execution(child_agent.id, in_workflow(named), starter)
                        .await
                        .expect_err("the workflow execution is not the parent's");
                    answers.push(refused.to_string());
                }
                assert_eq!(answers[0], answers[1]);
                let children = executions
                    .find_by_agent_for_tenant(&tenant, child_agent.id, 10, 0)
                    .await
                    .unwrap();
                assert!(children.is_empty(), "{} recorded", children.len());
            }

            let Some(run) = parents_run else {
                continue;
            };
            for starter in [parent.id, below.id] {
                let child_id = service
                    .start_child_execution(child_agent.id, in_workflow(run), starter)
                    .await
                    .expect("a child in its parent's workflow execution starts");
                let child = executions
                    .find_by_id_for_tenant(&tenant, child_id)
                    .await
                    .unwrap()
                    .expect("the child is recorded");
                assert_eq!(child.input.workflow_execution_id, Some(run));
            }
        }
    }

    // ── Executions an earlier process left running ─────────────────────────

    /// An execution an earlier orchestrator process started and was running
    /// when that process ended: status Running, one iteration in flight.
    fn execution_left_running(
        agent_id: AgentId,
        tenant_id: &CoreTenantId,
        started_at: chrono::DateTime<Utc>,
    ) -> Execution {
        let mut execution = make_parent_execution(agent_id);
        execution.tenant_id = tenant_id.clone();
        execution.started_at = started_at;
        execution.start();
        execution
            .start_iteration("generate".to_string())
            .expect("first iteration starts");
        execution
    }

    fn drain_execution_events(
        receiver: &mut crate::infrastructure::event_bus::EventReceiver,
    ) -> Vec<ExecutionEvent> {
        let mut events = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            if let DomainEvent::Execution(event) = event {
                events.push(event);
            }
        }
        events
    }

    /// A judge (child) and the worker waiting on it (parent), both left
    /// running by an earlier process, are both ended as failed with the
    /// restart reason, the judge first; each in-flight iteration fails with
    /// the reason; IterationFailed and ExecutionFailed are published for
    /// each. An execution that had already ended is untouched.
    #[tokio::test]
    async fn the_restart_pass_fails_a_judge_and_its_parent_and_leaves_ended_executions_alone() {
        let repo = InMemoryExecutionRepository::new();
        let bus = EventBus::with_default_capacity();
        let tenant = CoreTenantId::for_consumer_user("restart-owner").unwrap();
        let agent_id = AgentId::new();
        let t0 = Utc::now() - chrono::Duration::minutes(10);

        let parent = execution_left_running(agent_id, &tenant, t0);
        let mut judge =
            Execution::new_child(AgentId::new(), parent.input.clone(), 1, &parent).unwrap();
        judge.started_at = t0 + chrono::Duration::seconds(30);
        judge.start();
        judge.start_iteration("judge".to_string()).unwrap();
        let mut done = make_parent_execution(agent_id);
        done.tenant_id = tenant.clone();
        done.start();
        done.complete();
        let done_before = (done.status.clone(), done.ended_at, done.error.clone());

        for e in [&parent, &judge, &done] {
            repo.save_for_tenant(&tenant, e).await.unwrap();
        }

        let mut receiver = bus.subscribe();
        let ended = fail_executions_cut_by_restart(&repo, &bus).await.unwrap();

        assert_eq!(
            ended,
            vec![judge.id, parent.id],
            "the pass must end the judge, then its parent, and nothing else"
        );
        for id in [judge.id, parent.id] {
            let e = repo
                .find_by_id_for_tenant(&tenant, id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                e.status,
                ExecutionStatus::Failed,
                "execution {id} still {:?}",
                e.status
            );
            assert_eq!(
                e.error.as_deref(),
                Some(crate::domain::execution::ORCHESTRATOR_RESTART_FAILURE_REASON)
            );
            assert!(e.ended_at.is_some());
            let last = e.iterations().last().unwrap();
            assert_eq!(
                last.status,
                crate::domain::execution::IterationStatus::Failed
            );
            assert_eq!(
                last.error.as_ref().map(|err| err.message.as_str()),
                Some(crate::domain::execution::ORCHESTRATOR_RESTART_FAILURE_REASON)
            );
        }
        let after = repo
            .find_by_id_for_tenant(&tenant, done.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((after.status, after.ended_at, after.error), done_before);

        let events = drain_execution_events(&mut receiver);
        let failed: Vec<ExecutionId> = events
            .iter()
            .filter_map(|e| match e {
                ExecutionEvent::ExecutionFailed {
                    execution_id,
                    reason,
                    ..
                } => {
                    assert_eq!(
                        reason,
                        crate::domain::execution::ORCHESTRATOR_RESTART_FAILURE_REASON
                    );
                    Some(*execution_id)
                }
                _ => None,
            })
            .collect();
        assert_eq!(failed, vec![judge.id, parent.id]);
        let iteration_failed = events
            .iter()
            .filter(|e| matches!(e, ExecutionEvent::IterationFailed { .. }))
            .count();
        assert_eq!(
            iteration_failed, 2,
            "one IterationFailed per in-flight iteration"
        );
    }

    /// Run twice, the pass changes nothing the second time: no execution is
    /// ended again and no event is published.
    #[tokio::test]
    async fn the_restart_pass_run_twice_changes_nothing_the_second_time() {
        let repo = InMemoryExecutionRepository::new();
        let bus = EventBus::with_default_capacity();
        let tenant = CoreTenantId::for_consumer_user("restart-twice").unwrap();
        let left = execution_left_running(AgentId::new(), &tenant, Utc::now());
        repo.save_for_tenant(&tenant, &left).await.unwrap();

        let first = fail_executions_cut_by_restart(&repo, &bus).await.unwrap();
        assert_eq!(first, vec![left.id]);
        let after_first = repo
            .find_by_id_for_tenant(&tenant, left.id)
            .await
            .unwrap()
            .unwrap();

        let mut receiver = bus.subscribe();
        let second = fail_executions_cut_by_restart(&repo, &bus).await.unwrap();
        assert!(second.is_empty(), "the second pass ended {second:?}");
        assert!(drain_execution_events(&mut receiver).is_empty());
        let after_second = repo
            .find_by_id_for_tenant(&tenant, left.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after_second.ended_at, after_first.ended_at);
        assert_eq!(after_second.status, ExecutionStatus::Failed);
    }

    /// A cancel of an execution that has already ended answers with, and
    /// keeps, its terminal state: the execution the restart pass failed
    /// stays failed with its reason, and no ExecutionCancelled is published.
    #[tokio::test]
    async fn a_cancel_of_an_ended_execution_keeps_its_terminal_state() {
        let tenant = CoreTenantId::consumer();
        let agent = make_agent("worker", None, None);
        let mut ended = execution_left_running(agent.id, &tenant, Utc::now());
        ended.fail_cut_by_restart();
        let (service, _runtime, _gw) =
            workspace_mount_service(&tenant, &[&agent], HashMap::new(), &[&ended]).await;

        let mut receiver = service.event_bus.subscribe();
        service
            .cancel_execution_for_tenant(&tenant, ended.id)
            .await
            .expect("a cancel of an ended execution is not an error");

        let after = service
            .get_execution_for_tenant(&tenant, ended.id)
            .await
            .unwrap();
        assert_eq!(
            after.status,
            ExecutionStatus::Failed,
            "the cancel rewrote it to {:?}",
            after.status
        );
        assert_eq!(
            after.error.as_deref(),
            Some(crate::domain::execution::ORCHESTRATOR_RESTART_FAILURE_REASON)
        );
        assert!(
            drain_execution_events(&mut receiver)
                .iter()
                .all(|e| !matches!(e, ExecutionEvent::ExecutionCancelled { .. })),
            "no ExecutionCancelled for an execution that had already ended"
        );
    }

    /// A cancel naming a tenant the execution is not in is refused before it
    /// touches the run: the running execution's cancellation token is not
    /// tripped, so its supervisor loop goes on, and its state is unchanged.
    /// The owner's own cancel then trips it.
    #[tokio::test]
    async fn a_cancel_from_another_tenant_leaves_the_run_going() {
        let owner = CoreTenantId::for_consumer_user("cancel-owner").unwrap();
        let other = CoreTenantId::for_consumer_user("cancel-other").unwrap();
        let agent = make_agent("worker", None, None);
        let running = execution_left_running(agent.id, &owner, Utc::now());
        let (service, _runtime, _gw) =
            workspace_mount_service(&owner, &[&agent], HashMap::new(), &[&running]).await;
        let token = CancellationToken::new();
        service
            .cancellation_tokens
            .insert(running.id, token.clone());

        let refused = service
            .cancel_execution_for_tenant(&other, running.id)
            .await
            .expect_err("another tenant's cancel is refused");
        println!("another tenant's cancel: {refused}");
        assert!(
            !token.is_cancelled(),
            "a cancel from another tenant tripped the run's cancellation token"
        );
        let after = service
            .get_execution_for_tenant(&owner, running.id)
            .await
            .unwrap();
        assert_eq!(after.status, ExecutionStatus::Running);

        service
            .cancel_execution_for_tenant(&owner, running.id)
            .await
            .expect("the owner's cancel");
        assert!(token.is_cancelled(), "the owner's cancel trips the token");
    }

    // ── The container reaper's ending (ADR-040, Update of 2026-10-04) ───────

    /// A running execution with a recorded bound and an iteration in flight,
    /// started `ago` seconds ago; no supervisor runs it.
    fn running_without_supervisor(
        tenant_id: &CoreTenantId,
        ago: i64,
        bound: Option<u64>,
    ) -> Execution {
        let mut execution = execution_left_running(
            AgentId::new(),
            tenant_id,
            Utc::now() - chrono::Duration::seconds(ago),
        );
        execution.timeout_seconds = bound;
        execution
    }

    /// No supervisor ends the execution; past its 60 s bound and the 600 s
    /// margin, the reaper's ending fails it and its in-flight iteration with
    /// the reaper's reason, saves it under its tenant, and publishes
    /// IterationFailed and ExecutionFailed with that reason.
    #[tokio::test]
    async fn the_reaper_ends_an_execution_that_outlived_its_bound_as_the_restart_pass_does() {
        let repo = InMemoryExecutionRepository::new();
        let bus = EventBus::with_default_capacity();
        let tenant = CoreTenantId::for_consumer_user("reaper-owner").unwrap();
        let execution = running_without_supervisor(&tenant, 60 + 600 + 1, Some(60));
        repo.save_for_tenant(&tenant, &execution).await.unwrap();
        let mut receiver = bus.subscribe();

        let ended = fail_execution_outlived_bound(&repo, &bus, execution.clone(), Utc::now())
            .await
            .unwrap();

        assert!(ended);
        let after = repo
            .find_by_id_for_tenant(&tenant, execution.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.status, ExecutionStatus::Failed);
        assert!(after.ended_at.is_some());
        let reason = after.error.clone().unwrap();
        assert!(
            reason.starts_with(crate::domain::execution::REAPER_OUTLIVED_FAILURE_PREFIX),
            "{reason}"
        );
        assert!(reason.contains("execution bound of 60 s"), "{reason}");
        let last = after.iterations().last().unwrap();
        assert_eq!(
            last.status,
            crate::domain::execution::IterationStatus::Failed
        );
        assert_eq!(last.error.as_ref().unwrap().message, reason);

        let events = drain_execution_events(&mut receiver);
        assert!(
            events.iter().any(|e| matches!(
                e,
                ExecutionEvent::IterationFailed { execution_id, iteration_number: 1, error, .. }
                    if *execution_id == execution.id && error.message == reason
            )),
            "IterationFailed with the reaper's reason: {events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                ExecutionEvent::ExecutionFailed { execution_id, reason: r, .. }
                    if *execution_id == execution.id && *r == reason
            )),
            "ExecutionFailed with the reaper's reason: {events:?}"
        );
    }

    /// Inside its bound and the margin, or with no recorded bound, the
    /// reaper's ending leaves the execution exactly as it is and publishes
    /// nothing.
    #[tokio::test]
    async fn the_reaper_never_ends_an_execution_inside_its_bound_or_without_one() {
        let repo = InMemoryExecutionRepository::new();
        let bus = EventBus::with_default_capacity();
        let tenant = CoreTenantId::for_consumer_user("reaper-inside").unwrap();
        let inside = running_without_supervisor(&tenant, 60 + 600 - 1, Some(60));
        let unbounded = running_without_supervisor(&tenant, 100_000, None);
        let mut receiver = bus.subscribe();

        for execution in [&inside, &unbounded] {
            repo.save_for_tenant(&tenant, execution).await.unwrap();
            let ended = fail_execution_outlived_bound(&repo, &bus, execution.clone(), Utc::now())
                .await
                .unwrap();
            assert!(!ended);
            let after = repo
                .find_by_id_for_tenant(&tenant, execution.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(after.status, ExecutionStatus::Running);
            assert!(after.error.is_none());
        }
        assert!(drain_execution_events(&mut receiver).is_empty());
    }

    /// The supervisor's terminal writes read the record through
    /// `unfinished_execution`: an execution another path already ended is
    /// not handed back, so its status, reason and events stand, as the cancel
    /// path keeps them; a running one is.
    #[tokio::test]
    async fn the_supervisors_ending_leaves_an_execution_already_ended_as_it_is() {
        let repo = InMemoryExecutionRepository::new();
        let tenant = CoreTenantId::for_consumer_user("reaper-first").unwrap();
        let mut ended = running_without_supervisor(&tenant, 60 + 600 + 1, Some(60));
        assert!(ended.fail_outlived_bound(Utc::now()).is_some());
        let running = running_without_supervisor(&tenant, 1, Some(60));
        repo.save_for_tenant(&tenant, &ended).await.unwrap();
        repo.save_for_tenant(&tenant, &running).await.unwrap();

        assert!(unfinished_execution(&repo, &tenant, ended.id)
            .await
            .is_none());
        assert_eq!(
            unfinished_execution(&repo, &tenant, running.id)
                .await
                .map(|e| e.id),
            Some(running.id)
        );
    }

    fn with_timeout(mut agent: Agent, timeout: &str) -> Agent {
        agent.manifest.spec.security = Some(crate::domain::agent::SecurityConfig {
            network: Default::default(),
            filesystem: Default::default(),
            resources: crate::domain::agent::ResourceLimits {
                timeout: Some(timeout.to_string()),
                ..crate::domain::agent::ResourceLimits::default()
            },
        });
        agent
    }

    /// Both start paths record on the execution the bound the supervisor
    /// enforces: the manifest's timeout, or the 1800 s default.
    #[tokio::test]
    async fn both_start_paths_record_the_supervisors_execution_bound() {
        let tenant = CoreTenantId::consumer();
        let bounded = with_timeout(make_agent("bounded-worker", None, None), "90s");
        let unbounded = make_agent("default-worker", None, None);
        let parent_execution = make_parent_execution_with_tenant(bounded.id, "zaru-consumer");
        let (service, execution_repo) =
            build_child_spawn_service(&tenant, &bounded, &unbounded, &parent_execution).await;

        let input = |intent: &str| ExecutionInput {
            intent: Some(intent.to_string()),
            input: serde_json::json!({ "tenant_id": "zaru-consumer" }),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        };

        let root_bounded = service
            .start_execution(bounded.id, input("root"), "test-ctx".to_string(), None)
            .await
            .unwrap();
        let root_default = service
            .start_execution(unbounded.id, input("root"), "test-ctx".to_string(), None)
            .await
            .unwrap();
        let child_default = service
            .start_child_execution(unbounded.id, input("child"), parent_execution.id)
            .await
            .unwrap();
        let child_bounded = service
            .start_child_execution(bounded.id, input("child"), parent_execution.id)
            .await
            .unwrap();

        for (id, expected) in [
            (root_bounded, 90),
            (
                root_default,
                crate::domain::supervisor::DEFAULT_EXECUTION_TIMEOUT_SECONDS,
            ),
            (
                child_default,
                crate::domain::supervisor::DEFAULT_EXECUTION_TIMEOUT_SECONDS,
            ),
            (child_bounded, 90),
        ] {
            let execution = execution_repo
                .find_by_id_for_tenant(&tenant, id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(execution.timeout_seconds, Some(expected), "execution {id}");
        }
    }

    // ── The deadline of an unfinished execution (ADR-040, Update of 2026-12-12)

    /// Every unfinished execution of this process past its deadline is ended
    /// as failed with the sweep's reason and its events, whether it has a
    /// container, a recorded bound or an iteration: a pending one with no
    /// bound past the default deadline, a running one past its own. One
    /// inside its deadline and one already ended are left as they are.
    #[tokio::test]
    async fn the_sweep_ends_every_unfinished_execution_past_its_deadline_and_only_those() {
        let repo = InMemoryExecutionRepository::new();
        let bus = EventBus::with_default_capacity();
        let tenant = CoreTenantId::for_consumer_user("sweep-owner").unwrap();
        let now = Utc::now();

        let mut stuck_pending = execution_left_running(
            AgentId::new(),
            &tenant,
            now - chrono::Duration::seconds(1800 + 600),
        );
        stuck_pending.status = ExecutionStatus::Pending;
        stuck_pending.timeout_seconds = None;
        let stuck_running = running_without_supervisor(&tenant, 60 + 600, Some(60));
        let inside = running_without_supervisor(&tenant, 1800 + 600 - 5, None);
        let mut done = running_without_supervisor(&tenant, 100_000, Some(60));
        done.complete();
        for e in [&stuck_pending, &stuck_running, &inside, &done] {
            repo.save_for_tenant(&tenant, e).await.unwrap();
        }
        let mut receiver = bus.subscribe();

        let mut ended = fail_executions_past_their_deadline(&repo, &bus, Utc::now())
            .await
            .unwrap();
        ended.sort_by_key(|id| id.0);
        let mut expected = vec![stuck_pending.id, stuck_running.id];
        expected.sort_by_key(|id| id.0);
        assert_eq!(ended, expected);

        for id in [stuck_pending.id, stuck_running.id] {
            let after = repo
                .find_by_id_for_tenant(&tenant, id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(after.status, ExecutionStatus::Failed, "execution {id}");
            let reason = after.error.clone().unwrap();
            assert!(
                reason.starts_with(crate::domain::execution::STALE_EXECUTION_FAILURE_PREFIX),
                "{reason}"
            );
        }
        let inside_after = repo
            .find_by_id_for_tenant(&tenant, inside.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(inside_after.status, ExecutionStatus::Running);
        let done_after = repo
            .find_by_id_for_tenant(&tenant, done.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done_after.status, ExecutionStatus::Completed);

        let events = drain_execution_events(&mut receiver);
        for id in [stuck_pending.id, stuck_running.id] {
            assert!(
                events.iter().any(|e| matches!(
                    e,
                    ExecutionEvent::ExecutionFailed { execution_id, .. } if *execution_id == id
                )),
                "ExecutionFailed for {id}: {events:?}"
            );
        }
        assert!(
            events.iter().any(|e| matches!(
                e,
                ExecutionEvent::IterationFailed { execution_id, .. } if *execution_id == stuck_running.id
            )),
            "IterationFailed for the running one: {events:?}"
        );
        assert_eq!(
            repo.count_running(&tenant).await.unwrap(),
            1,
            "only the one inside counts"
        );
    }

    /// A start that fails after its record was saved ends that record as
    /// failed with the start's error, so it never stays pending and counted
    /// against the tenant's executions; the record carries the bound from
    /// its first save.
    #[tokio::test]
    async fn a_start_that_fails_after_its_record_is_saved_ends_that_record() {
        use crate::application::volume_manager::StandardVolumeService;
        let tenant = CoreTenantId::consumer();
        // A volume outside /workspace: the start fails after the first save.
        let mut broken = make_agent("broken-worker", None, Some("/data"));
        broken.manifest.spec.tools = vec!["fs.write".to_string(), "cmd.run".to_string()];
        broken.manifest.spec.volumes[0].volume_type = "local_host".to_string();
        let parent_agent = make_agent("parent-worker", None, None);
        let parent_execution = make_parent_execution_with_tenant(parent_agent.id, "zaru-consumer");
        let (mut service, execution_repo) =
            build_child_spawn_service(&tenant, &parent_agent, &broken, &parent_execution).await;
        // The node makes the volume, so the start gets as far as its path.
        let storage_root = tempfile::tempdir().unwrap();
        let volumes = StandardVolumeService::new(
            Arc::new(InMemoryVolumeRepository::new()),
            Arc::new(LocalHostStorageProvider::new(storage_root.path()).unwrap()),
            Arc::new(EventBus::with_default_capacity()),
            "http://localhost:8888".to_string(),
            "local_host",
        );
        service.volume_service = Arc::new(volumes.unwrap());
        let mut config = crate::domain::node_config::NodeConfigManifest::default();
        config.spec.storage = Some(Default::default());
        service.config = Arc::new(config);
        let id = ExecutionId::new();
        let input = ExecutionInput {
            intent: Some("work".to_string()),
            input: serde_json::json!({ "tenant_id": "zaru-consumer" }),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        };

        let error = service
            .start_execution_with_id(id, broken.id, input, "test-ctx".to_string(), None)
            .await
            .expect_err("the start fails");

        let record = execution_repo
            .find_by_id_for_tenant(&tenant, id)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("the start saved no record; it failed with: {error:#}"));
        assert_eq!(record.status, ExecutionStatus::Failed);
        assert!(record.ended_at.is_some());
        let told = record.error.unwrap_or_default();
        assert!(told.starts_with("Invalid mount path '/data':"), "{told}");
        assert!(error.to_string().ends_with(&told), "{error}: {told}");
        assert_eq!(
            record.timeout_seconds,
            Some(crate::domain::supervisor::DEFAULT_EXECUTION_TIMEOUT_SECONDS)
        );
        assert_eq!(
            execution_repo.count_running(&tenant).await.unwrap(),
            1,
            "only the parent"
        );
    }

    /// An agent execution that starts keeps its charge. One refused before its
    /// record is saved, or failing after it, started nothing, so its charge is
    /// given back before the start answers.
    #[tokio::test]
    async fn an_agent_start_that_starts_nothing_costs_nothing() {
        use crate::domain::rate_limit::test_support::{Tally, TenAMinute};
        let tenant = CoreTenantId::consumer();
        let parent_agent = make_agent("parent-worker", None, None);
        let parent_execution = make_parent_execution_with_tenant(parent_agent.id, "zaru-consumer");
        let worker = make_agent("default-worker", None, None);
        // A volume outside /workspace: the start fails after the first save.
        let mut broken = make_agent("broken-worker", None, Some("/data"));
        broken.manifest.spec.tools = vec!["fs.write".to_string(), "cmd.run".to_string()];
        for (case, agent, asked, starts) in [
            ("it starts", &worker, worker.id, true),
            ("no such agent", &worker, AgentId::new(), false),
            ("it fails after its record", &broken, broken.id, false),
        ] {
            let (service, _execution_repo) =
                build_child_spawn_service(&tenant, &parent_agent, agent, &parent_execution).await;
            let tally = Arc::new(Tally::default());
            let service = service.with_rate_limiting(tally.clone(), Arc::new(TenAMinute));

            let started = service
                .start_execution(
                    asked,
                    input_with(serde_json::json!({ "tenant_id": "zaru-consumer" })),
                    "test-ctx".to_string(),
                    None,
                )
                .await;

            assert_eq!(started.is_ok(), starts, "{case}: {started:?}");
            let given_back = u64::from(!starts);
            assert_eq!(tally.counts(), (1, given_back), "{case}");
        }
    }

    /// A start is told in its own sentence when it was refused or met a limit;
    /// any other error of a start is a fault of the platform.
    #[test]
    fn a_failed_start_has_a_sentence_of_its_own_only_when_it_was_refused() {
        use crate::domain::tenancy::{PlanQuotaReached, TenantQuotaKind};
        let sentence = StandardExecutionService::own_sentence;
        let refused = || ExecutionError::Refused("no such workspace".to_string());
        assert_eq!(
            sentence(&refused().into()).as_deref(),
            Some("no such workspace")
        );
        let beneath = anyhow!("no unit").context(refused());
        assert_eq!(sentence(&beneath).as_deref(), Some("no such workspace"));
        let foreign = ExecutionError::CrossTenantAccessForbidden {
            requested_agent_tenant: "t-theirs".to_string(),
            caller_tenant: "t-mine".to_string(),
        };
        assert_eq!(
            sentence(&foreign.into()).as_deref(),
            Some("the agent belongs to another workspace")
        );
        let reached = PlanQuotaReached {
            kind: TenantQuotaKind::ConcurrentExecutions,
            current: 2,
            limit: 2,
            team: false,
        };
        let told = reached.to_string();
        assert_eq!(sentence(&reached.into()), Some(told));
        let image = crate::domain::for_people::ForPeople("name another image".to_string());
        assert_eq!(
            sentence(&image.into()).as_deref(),
            Some("name another image")
        );
        assert_eq!(sentence(&anyhow!("pool-7f timed out")), None);
        let database = crate::application::tenant_quota::QuotaError::Repository("pool-7f".into());
        assert_eq!(
            sentence(&anyhow::Error::new(database).context("quota")),
            None
        );
    }

    /// A start refused before it saved anything leaves an existing record of
    /// the same id as it is: it ends only what it recorded itself.
    #[tokio::test]
    async fn a_start_refused_before_its_record_is_saved_touches_no_existing_record() {
        let tenant = CoreTenantId::consumer();
        let parent_agent = make_agent("parent-worker", None, None);
        let worker = make_agent("default-worker", None, None);
        let parent_execution = make_parent_execution_with_tenant(parent_agent.id, "zaru-consumer");
        let (service, execution_repo) =
            build_child_spawn_service(&tenant, &parent_agent, &worker, &parent_execution).await;
        let mut existing = execution_left_running(AgentId::new(), &tenant, Utc::now());
        existing.status = ExecutionStatus::Pending;
        execution_repo
            .save_for_tenant(&tenant, &existing)
            .await
            .unwrap();
        let input = ExecutionInput {
            intent: Some("work".to_string()),
            input: serde_json::json!({ "tenant_id": "zaru-consumer" }),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        };

        // No such agent: refused before any record is saved.
        service
            .start_execution_with_id(
                existing.id,
                AgentId::new(),
                input,
                "test-ctx".to_string(),
                None,
            )
            .await
            .expect_err("the start is refused");

        let after = execution_repo
            .find_by_id_for_tenant(&tenant, existing.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.status, ExecutionStatus::Pending);
        assert!(after.error.is_none());
    }

    /// Starts an execution of an agent with no `spec.execution` by the
    /// top-level path (`child: false`) or the child path, and answers the
    /// cap of tries its Execution record holds.
    async fn tries_recorded_without_spec_execution(child: bool) -> u8 {
        let tenant = CoreTenantId::consumer();
        let parent_agent = make_agent("parent-worker", None, None);
        let worker = make_agent("default-worker", None, None);
        assert!(worker.manifest.spec.execution.is_none());
        let parent_execution = make_parent_execution_with_tenant(parent_agent.id, "zaru-consumer");
        let (service, execution_repo) =
            build_child_spawn_service(&tenant, &parent_agent, &worker, &parent_execution).await;
        let input = ExecutionInput {
            intent: Some("work".to_string()),
            input: serde_json::json!({ "tenant_id": "zaru-consumer" }),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        };
        let id = if child {
            service
                .start_child_execution(worker.id, input, parent_execution.id)
                .await
                .unwrap()
        } else {
            service
                .start_execution(worker.id, input, "test-ctx".to_string(), None)
                .await
                .unwrap()
        };
        execution_repo
            .find_by_id_for_tenant(&tenant, id)
            .await
            .unwrap()
            .unwrap()
            .max_iterations
    }

    /// A manifest with no `spec.execution` runs up to the default strategy's
    /// five tries, the count the two-tries check measures it for.
    #[tokio::test]
    async fn a_manifest_without_spec_execution_runs_five_tries() {
        assert_eq!(tries_recorded_without_spec_execution(false).await, 5);
    }

    /// A child whose manifest has no `spec.execution` runs up to five tries,
    /// as at the top level.
    #[tokio::test]
    async fn a_child_without_spec_execution_runs_five_tries() {
        assert_eq!(tries_recorded_without_spec_execution(true).await, 5);
    }

    // ── Declared outputs, end to end (AEGIS ADR-005, Update of 2026-10-06) ───

    /// A worker whose model answers the path of a PDF with no tool call, as
    /// the three runs of Jeshua's PDF request did (9506f85b).
    #[derive(Default)]
    struct ClaimingRuntime;

    #[async_trait]
    impl AgentRuntime for ClaimingRuntime {
        async fn spawn(&self, _config: WorkerRuntimeConfig) -> Result<InstanceId, RuntimeError> {
            Ok(InstanceId::new("claiming-instance"))
        }

        async fn execute(
            &self,
            _id: &InstanceId,
            _input: TaskInput,
        ) -> Result<TaskOutput, RuntimeError> {
            Ok(TaskOutput {
                result: serde_json::Value::String("/workspace/x.pdf".to_string()),
                logs: Vec::new(),
                tool_calls: Vec::new(),
                exit_code: 0,
                trajectory: vec![],
            })
        }

        async fn terminate(&self, _id: &InstanceId) -> Result<(), RuntimeError> {
            Ok(())
        }

        async fn status(&self, _id: &InstanceId) -> Result<InstanceStatus, RuntimeError> {
            Ok(InstanceStatus {
                id: InstanceId::new("claiming-instance"),
                state: "running".to_string(),
                uptime_seconds: 0,
                memory_usage_mb: 0,
                cpu_usage_percent: 0.0,
            })
        }
    }

    /// Test 8. A workflow step's agent runs against a real FSAL over a local
    /// directory: the gateway the daemon builds, with no double of the
    /// reader. Its model answers "/workspace/x.pdf" and writes nothing. With
    /// the manifest declaring the PDF, the execution fails past max retries
    /// with "declared output /workspace/x.pdf does not exist" and each failed
    /// iteration keeps the model's text; with the caller declaring it under
    /// `input.outputs` and the file in the volume, the execution completes
    /// and `produced_files` names it.
    #[tokio::test]
    async fn a_claimed_file_that_is_not_in_the_volume_fails_the_execution_and_one_that_is_is_recorded(
    ) {
        let mut complaints: Vec<String> = Vec::new();
        let tenant_id = CoreTenantId::consumer();

        for file_present in [false, true] {
            let storage_root = tempfile::tempdir().unwrap();
            let storage_provider: Arc<dyn StorageProvider> =
                Arc::new(LocalHostStorageProvider::new(storage_root.path()).unwrap());
            let volume_repository: Arc<dyn VolumeRepository> =
                Arc::new(InMemoryVolumeRepository::new());
            let workflow_execution_id = uuid::Uuid::new_v4();
            let workspace_id = VolumeId::new();
            // The workflow's workspace, on the backend whose files the
            // gateway's storage provider holds, at the remote path the step
            // input names: where the container's writes land.
            let remote_path = format!("/aegis/volumes/zaru-consumer/{workspace_id}");
            let mut workspace = Volume::new(
                "workspace".to_string(),
                tenant_id.clone(),
                StorageClass::persistent(),
                VolumeBackend::SeaweedFS {
                    filer_endpoint: crate::domain::volume::FilerEndpoint::new(
                        "http://localhost:8888",
                    )
                    .unwrap(),
                    remote_path: remote_path.clone(),
                },
                1024 * 1024,
                VolumeOwnership::workflow(workflow_execution_id),
            )
            .unwrap();
            workspace.id = workspace_id;
            workspace.mark_available().unwrap();
            volume_repository.save(&workspace).await.unwrap();
            let volume_dir = storage_root
                .path()
                .join(remote_path.trim_start_matches('/'));
            if file_present {
                std::fs::create_dir_all(&volume_dir).unwrap();
                std::fs::write(volume_dir.join("x.pdf"), b"%PDF-1.7\nan itinerary").unwrap();
            }
            let event_bus = Arc::new(EventBus::with_default_capacity());
            let nfs_gateway = Arc::new(NfsGatewayService::new(
                storage_provider,
                volume_repository,
                Arc::new(EventBusPublisher::new(event_bus.clone())),
                Some(0),
            ));

            let mut agent = make_agent("delivery-itinerary-pdf-agent", None, None);
            let declared = crate::domain::agent::DeclaredOutput {
                path: "/workspace/x.pdf".to_string(),
                min_bytes: Some(8),
                magic: Some("%PDF".to_string()),
            };
            agent.manifest.spec.execution = Some(crate::domain::agent::ExecutionStrategy {
                max_retries: 2,
                outputs: if file_present {
                    Vec::new()
                } else {
                    vec![declared.clone()]
                },
                ..Default::default()
            });
            let agent_repo = Arc::new(InMemoryAgentRepository::new());
            agent_repo
                .save_for_tenant(&tenant_id, &agent)
                .await
                .unwrap();
            let execution_repo: Arc<dyn ExecutionRepository> =
                Arc::new(InMemoryExecutionRepository::new());
            let service = StandardExecutionService::new(
                agent_repo,
                Arc::new(TestVolumeService {
                    volumes: HashMap::new(),
                }),
                Arc::new(Supervisor::new(Arc::new(ClaimingRuntime))),
                execution_repo.clone(),
                event_bus.clone(),
                Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
            )
            .with_nfs_gateway(nfs_gateway);

            let mut input = workflow_step_input(workspace.id, workflow_execution_id);
            if file_present {
                input.input["outputs"] = serde_json::to_value(vec![declared]).unwrap();
            }
            let mut receiver = event_bus.subscribe();
            let execution_id = service
                .start_execution(agent.id, input, "test-ctx".to_string(), None)
                .await
                .unwrap();
            let terminal = wait_for_terminal_event(&mut receiver).await;
            let execution = execution_repo
                .find_by_id_for_tenant(&tenant_id, execution_id)
                .await
                .unwrap()
                .unwrap();
            let iteration_errors: Vec<Option<String>> = execution
                .iterations()
                .iter()
                .map(|i| i.error.as_ref().map(|e| e.message.clone()))
                .collect();
            let iteration_outputs: Vec<Option<String>> = execution
                .iterations()
                .iter()
                .map(|i| i.output.clone())
                .collect();
            println!(
                "file present {file_present}: status {:?}, error {:?}, iteration errors {:?}, \
                 iteration outputs {:?}, produced_files {:?}",
                execution.status,
                execution.error,
                iteration_errors,
                iteration_outputs,
                execution.produced_files()
            );

            let sentence = "declared output /workspace/x.pdf does not exist";
            if file_present {
                if !matches!(terminal, ExecutionEvent::ExecutionCompleted { .. }) {
                    complaints.push(format!("with the file present the run ended {terminal:?}"));
                }
                let expected = vec![crate::domain::execution::ProducedFile {
                    path: "/workspace/x.pdf".to_string(),
                    size_bytes: 21,
                    content_type: "application/pdf".to_string(),
                    volume_id: Some(workspace.id),
                    path_in_volume: Some("/x.pdf".to_string()),
                    declared: true,
                }];
                if execution.produced_files() != expected.as_slice() {
                    complaints.push(format!(
                        "with the file present produced_files was {:?}",
                        execution.produced_files()
                    ));
                }
            } else {
                match &terminal {
                    // The service's own prefix on every supervisor failure.
                    ExecutionEvent::ExecutionFailed { reason, .. }
                        if reason
                            == &format!(
                                "Failed to execute task: Max retries exceeded: {sentence}"
                            ) => {}
                    other => complaints.push(format!("with no file the run ended {other:?}")),
                }
                if iteration_errors != vec![Some(sentence.to_string()); 2] {
                    complaints.push(format!("the iterations failed with {iteration_errors:?}"));
                }
                if iteration_outputs != vec![Some("/workspace/x.pdf".to_string()); 2] {
                    complaints.push(format!(
                        "the failed iterations kept {iteration_outputs:?}, not the model's text"
                    ));
                }
                if !execution.produced_files().is_empty() {
                    complaints.push("a failed execution answered produced files".to_string());
                }
            }
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// AEGIS ADR-164 (zaru Q-127): that who chose an input is not known is
    /// the platform's, never the agent's. So is the run it was started from.
    #[test]
    fn who_chose_the_input_reaches_neither_the_schema_nor_the_prompt() {
        for key in [
            crate::domain::execution::INPUT_CHOOSER_UNKNOWN_KEY,
            crate::domain::execution::STARTED_FROM_INPUT_KEY,
        ] {
            let payload = serde_json::json!({ "topic": "delivery", key: true });
            let topic = serde_json::json!({ "topic": "delivery" });
            for seen in [
                StandardExecutionService::without_caller_outputs(&payload),
                StandardExecutionService::without_contexts(&payload),
            ] {
                assert_eq!(seen.as_ref(), &topic);
            }
        }
    }

    /// I2: a caller's `outputs` are not the agent's input: an agent whose
    /// `input_schema` admits no other key still starts, and malformed or
    /// refused outputs are refused at the start with their reason.
    #[test]
    fn caller_outputs_are_read_refused_and_kept_from_the_input_schema() {
        let mut complaints: Vec<String> = Vec::new();
        let payload = serde_json::json!({
            "topic": "delivery",
            "outputs": [{ "path": "/workspace/x.pdf", "magic": "%PDF" }]
        });
        match StandardExecutionService::caller_outputs(&payload) {
            Ok(outputs) if outputs.len() == 1 && outputs[0].path == "/workspace/x.pdf" => {}
            other => complaints.push(format!("the caller's outputs read as {other:?}")),
        }
        let seen = StandardExecutionService::without_caller_outputs(&payload);
        if seen.as_ref() != &serde_json::json!({ "topic": "delivery" }) {
            complaints.push(format!("the input schema would see {seen}"));
        }
        for (bad, why) in [
            (
                serde_json::json!({ "outputs": "x.pdf" }),
                "must be a list of",
            ),
            (
                serde_json::json!({ "outputs": [{ "path": "/etc/x" }] }),
                "must be a file under /workspace",
            ),
            (
                serde_json::json!({ "outputs": [{ "path": "/workspace/x", "mode": 1 }] }),
                "must be a list of",
            ),
        ] {
            match StandardExecutionService::caller_outputs(&bad) {
                Err(e) if e.to_string().contains(why) => {}
                other => complaints.push(format!("{bad} was not refused ({why}): {other:?}")),
            }
        }
        if !matches!(
            StandardExecutionService::caller_outputs(&serde_json::json!({ "topic": "x" })),
            Ok(outputs) if outputs.is_empty()
        ) {
            complaints.push("an input with no outputs declared some".to_string());
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    // ─── AEGIS ADR-005 O6: an agent O4 or O5 refuses is refused at start ───

    /// `unit-conversion-agent` as it stood on 2026-10-06 before its update to
    /// 1.0.1: `fs.write`, `cmd.run`, `fs.read` and no volume, stored as an
    /// agent deployed before O4 and O5 landed would be.
    fn unit_conversion_agent_earlier_shape() -> Agent {
        let mut agent = make_agent("unit-conversion-agent", None, None);
        agent.manifest.spec.tools = vec![
            "fs.write".to_string(),
            "cmd.run".to_string(),
            "fs.read".to_string(),
        ];
        agent.manifest.spec.task = Some(TaskConfig {
            instruction: Some(
                "You convert between units. Write the conversion as Python to \
                 /workspace/convert.py, run it, and return the printed result."
                    .to_string(),
            ),
            prompt_template: None,
            input_data: None,
        });
        agent
    }

    const UNIT_CONVERSION_REFUSAL: &str = "Execution refused: Agent 'unit-conversion-agent' is \
        refused (tool-requirement/no-volume): it declares fs.write and no read-write volume, so those tools \
        have nothing to write to in a run of its own. Declare a read-write volume with mount_path \
        /workspace; inside a workflow it yields to the workflow's workspace.";

    /// A service over in-memory stores, with the event bus and the execution
    /// store handed back so a test can read what a start left behind.
    async fn refusal_service(
        tenant_id: &CoreTenantId,
        agents: &[&Agent],
        executions: &[&Execution],
    ) -> (
        StandardExecutionService,
        Arc<TestRuntime>,
        Arc<dyn ExecutionRepository>,
        Arc<EventBus>,
    ) {
        let agent_repo = Arc::new(InMemoryAgentRepository::new());
        for agent in agents {
            agent_repo.save_for_tenant(tenant_id, agent).await.unwrap();
        }
        let execution_repo: Arc<dyn ExecutionRepository> =
            Arc::new(InMemoryExecutionRepository::new());
        for execution in executions {
            execution_repo
                .save_for_tenant(tenant_id, execution)
                .await
                .unwrap();
        }
        let runtime = Arc::new(TestRuntime::default());
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let service = StandardExecutionService::new(
            agent_repo,
            Arc::new(TestVolumeService {
                volumes: HashMap::new(),
            }),
            Arc::new(Supervisor::new(runtime.clone())),
            execution_repo.clone(),
            event_bus.clone(),
            Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
        );
        (service, runtime, execution_repo, event_bus)
    }

    /// What a refused start left behind: every execution stored for the
    /// agent, every `ExecutionStarted` published, every container spawned.
    async fn left_behind(
        tenant_id: &CoreTenantId,
        agent_id: AgentId,
        execution_repo: &Arc<dyn ExecutionRepository>,
        events: &mut crate::infrastructure::event_bus::EventReceiver,
        runtime: &TestRuntime,
    ) -> Vec<String> {
        let mut found = Vec::new();
        let stored = execution_repo
            .find_by_agent_for_tenant(tenant_id, agent_id, 100, 0)
            .await
            .unwrap();
        if !stored.is_empty() {
            found.push(format!("{} execution(s) saved", stored.len()));
        }
        while let Ok(event) = events.try_recv() {
            if let crate::infrastructure::event_bus::DomainEvent::Execution(
                ExecutionEvent::ExecutionStarted { execution_id, .. },
            ) = event
            {
                found.push(format!("ExecutionStarted for {execution_id}"));
            }
        }
        let spawned = runtime.spawned.lock().unwrap().len();
        if spawned > 0 {
            found.push(format!("{spawned} container(s) spawned"));
        }
        found
    }

    /// O6 through the start every route shares: an execution of an agent of
    /// `unit-conversion-agent`'s earlier shape is refused with O5's sentence
    /// prefixed "Execution refused: ", and nothing is saved, started or
    /// spawned.
    #[tokio::test]
    async fn o6_an_agent_o5_refuses_is_refused_at_start_and_nothing_starts() {
        let tenant_id = CoreTenantId::consumer();
        let agent = unit_conversion_agent_earlier_shape();
        let (service, runtime, execution_repo, event_bus) =
            refusal_service(&tenant_id, &[&agent], &[]).await;
        let mut events = event_bus.subscribe();

        let mut complaints = Vec::new();
        match service
            .start_execution(
                agent.id,
                ExecutionInput {
                    intent: Some("43 inches in centimeters".to_string()),
                    input: serde_json::json!({ "tenant_id": tenant_id.as_str() }),
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                },
                "test-ctx".to_string(),
                None,
            )
            .await
        {
            Ok(id) => complaints.push(format!("the execution started as {id}")),
            Err(e) => {
                if e.to_string() != UNIT_CONVERSION_REFUSAL {
                    complaints.push(format!("the start answered \"{e}\""));
                }
                if !matches!(
                    e.downcast_ref::<ExecutionError>(),
                    Some(ExecutionError::Refused(_))
                ) {
                    complaints.push("the error is not ExecutionError::Refused".to_string());
                }
            }
        }
        complaints.extend(
            left_behind(
                &tenant_id,
                agent.id,
                &execution_repo,
                &mut events,
                runtime.as_ref(),
            )
            .await,
        );
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// Q2: a start carrying a `workflow_execution_id` runs in the workflow's
    /// workspace, which O5's own sentence says the volume yields to, so O5
    /// does not refuse it.
    #[tokio::test]
    async fn o6_a_workflow_step_of_that_shape_starts_in_the_workflows_workspace() {
        let tenant_id = CoreTenantId::consumer();
        let agent = unit_conversion_agent_earlier_shape();
        let (service, runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;

        let workspace = VolumeId::new();
        service
            .start_execution(
                agent.id,
                workflow_step_input(workspace, uuid::Uuid::new_v4()),
                "test-ctx".to_string(),
                None,
            )
            .await
            .expect("a workflow step of unit-conversion-agent's earlier shape must start");
        let spawned = wait_for_spawn(runtime.as_ref()).await;
        assert_eq!(spawned.volumes[0].volume_id, workspace);
    }

    /// Q2 never exempts O4: a tool-less agent with a read-write volume is
    /// refused as a workflow step too, and nothing starts.
    #[tokio::test]
    async fn o6_an_agent_o4_refuses_is_refused_as_a_workflow_step() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("executor", None, Some("/workspace"));
        let (service, runtime, execution_repo, event_bus) =
            refusal_service(&tenant_id, &[&agent], &[]).await;
        let mut events = event_bus.subscribe();

        let mut complaints = Vec::new();
        match service
            .start_execution(
                agent.id,
                workflow_step_input(VolumeId::new(), uuid::Uuid::new_v4()),
                "test-ctx".to_string(),
                None,
            )
            .await
        {
            Ok(id) => complaints.push(format!("the workflow step started as {id}")),
            Err(e) => {
                let expected = "Execution refused: Agent 'executor' is refused \
                                (tool-requirement/no-tools): its instruction requires writing \
                                files or running commands \
                                and it declares no tools; it declares the read-write volume \
                                'workspace' at /workspace. Declare the tools it needs in \
                                spec.tools (fs.write to write files, cmd.run to run commands).";
                if e.to_string() != expected {
                    complaints.push(format!("the start answered \"{e}\""));
                }
            }
        }
        complaints.extend(
            left_behind(
                &tenant_id,
                agent.id,
                &execution_repo,
                &mut events,
                runtime.as_ref(),
            )
            .await,
        );
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// O6 through the child start (judges, output handlers, a gRPC start with
    /// a parent): the same refusal, and no child is saved, started or spawned.
    #[tokio::test]
    async fn o6_a_child_execution_of_that_shape_is_refused_at_start() {
        let tenant_id = CoreTenantId::consumer();
        let parent_agent = make_agent("parent-worker", None, None);
        let child = unit_conversion_agent_earlier_shape();
        let parent_execution = make_parent_execution_with_tenant(parent_agent.id, "zaru-consumer");
        let (service, runtime, execution_repo, event_bus) =
            refusal_service(&tenant_id, &[&parent_agent, &child], &[&parent_execution]).await;
        let mut events = event_bus.subscribe();

        let mut complaints = Vec::new();
        match service
            .start_child_execution(
                child.id,
                ExecutionInput {
                    intent: Some("43 inches in centimeters".to_string()),
                    input: serde_json::json!({}),
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                },
                parent_execution.id,
            )
            .await
        {
            Ok(id) => complaints.push(format!("the child execution started as {id}")),
            Err(e) => {
                if e.to_string() != UNIT_CONVERSION_REFUSAL {
                    complaints.push(format!("the child start answered \"{e}\""));
                }
            }
        }
        complaints.extend(
            left_behind(
                &tenant_id,
                child.id,
                &execution_repo,
                &mut events,
                runtime.as_ref(),
            )
            .await,
        );
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    // ── Zaru ADR-0055 D14, D16: the dispatch's binding choices ──────────────

    const CONTEXT_BINDING: &str = "4f6b1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e";

    /// An agent declaring the `nuclear-notes` context, `required` as given.
    fn nuclear_notes_reader(required: bool) -> Agent {
        let mut agent = make_agent("nn-reader", None, None);
        agent.manifest.spec.contexts = vec![crate::domain::agent::ContextDeclaration {
            service: "nuclear-notes".to_string(),
            required,
        }];
        agent
    }

    fn input_with(input: serde_json::Value) -> ExecutionInput {
        ExecutionInput {
            intent: Some("read my notes".to_string()),
            input,
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        }
    }

    const REQUIRED_CONTEXT_REFUSAL: &str =
        "Execution refused: agent 'nn-reader' requires a nuclear-notes context and none was chosen";

    /// D16: a required context with no binding chosen, none named or `null`,
    /// is refused at start with the sentence, and nothing starts.
    #[tokio::test]
    async fn a_required_context_left_unfilled_is_refused_at_start_and_nothing_starts() {
        let tenant_id = CoreTenantId::consumer();
        let agent = nuclear_notes_reader(true);
        let (service, runtime, execution_repo, event_bus) =
            refusal_service(&tenant_id, &[&agent], &[]).await;
        let mut events = event_bus.subscribe();

        let mut complaints = Vec::new();
        for (case, input) in [
            (
                "no contexts",
                serde_json::json!({ "tenant_id": tenant_id.as_str() }),
            ),
            (
                "a null choice",
                serde_json::json!({
                    "tenant_id": tenant_id.as_str(),
                    "contexts": { "nuclear-notes": null }
                }),
            ),
            (
                "another server's binding",
                serde_json::json!({
                    "tenant_id": tenant_id.as_str(),
                    "contexts": { "elsewhere": CONTEXT_BINDING }
                }),
            ),
        ] {
            match service
                .start_execution(agent.id, input_with(input), "test-ctx".to_string(), None)
                .await
            {
                Ok(id) => complaints.push(format!("{case}: the execution started as {id}")),
                Err(e) => {
                    if e.to_string() != REQUIRED_CONTEXT_REFUSAL {
                        complaints.push(format!("{case}: the start answered \"{e}\""));
                    }
                    if !matches!(
                        e.downcast_ref::<ExecutionError>(),
                        Some(ExecutionError::Refused(_))
                    ) {
                        complaints
                            .push(format!("{case}: the error is not ExecutionError::Refused"));
                    }
                }
            }
        }
        complaints.extend(
            left_behind(
                &tenant_id,
                agent.id,
                &execution_repo,
                &mut events,
                runtime.as_ref(),
            )
            .await,
        );
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// D16: an optional context runs without a binding; a required one runs
    /// with one, and the persisted input keeps the choice.
    #[tokio::test]
    async fn an_optional_context_runs_unfilled_and_a_required_one_runs_filled() {
        let tenant_id = CoreTenantId::consumer();
        let optional = nuclear_notes_reader(false);
        let (service, _runtime, _repo, _bus) = refusal_service(&tenant_id, &[&optional], &[]).await;
        service
            .start_execution(
                optional.id,
                input_with(serde_json::json!({ "tenant_id": tenant_id.as_str() })),
                "test-ctx".to_string(),
                None,
            )
            .await
            .unwrap_or_else(|e| panic!("an optional context with no binding was refused: {e}"));

        let required = nuclear_notes_reader(true);
        let (service, _runtime, _repo, _bus) = refusal_service(&tenant_id, &[&required], &[]).await;
        let id = service
            .start_execution(
                required.id,
                input_with(serde_json::json!({
                    "tenant_id": tenant_id.as_str(),
                    "contexts": { "nuclear-notes": CONTEXT_BINDING }
                })),
                "test-ctx".to_string(),
                None,
            )
            .await
            .unwrap_or_else(|e| panic!("a required context with a binding was refused: {e}"));
        let execution = service.get_execution_unscoped(id).await.unwrap();
        assert!(
            execution.input.contexts().is_filled("nuclear-notes"),
            "the persisted input lost the choice: {}",
            execution.input.input
        );
    }

    const SECOND_BINDING: &str = "9a8b7c6d-5e4f-4a3b-8c2d-1e0f9a8b7c6d";

    /// AEGIS ADR-132 Update (13) S11a: the refusal of a malformed `contexts`.
    const CONTEXTS_SHAPE_REFUSAL: &str = "Execution refused: 'contexts' must be an object naming, for each server, a binding id, a list of binding ids, or null";

    /// S11a, S11b, S11f: a required context filled with a list of bindings
    /// starts, and the persisted input keeps the list as given.
    #[tokio::test]
    async fn a_required_context_filled_with_a_list_of_bindings_starts() {
        let tenant_id = CoreTenantId::consumer();
        let required = nuclear_notes_reader(true);
        let (service, _runtime, _repo, _bus) = refusal_service(&tenant_id, &[&required], &[]).await;
        let chosen = serde_json::json!([SECOND_BINDING, CONTEXT_BINDING]);
        let id = service
            .start_execution(
                required.id,
                input_with(serde_json::json!({
                    "tenant_id": tenant_id.as_str(),
                    "contexts": { "nuclear-notes": chosen.clone() }
                })),
                "test-ctx".to_string(),
                None,
            )
            .await
            .unwrap_or_else(|e| panic!("a required context filled with a list was refused: {e}"));
        let execution = service.get_execution_unscoped(id).await.unwrap();
        assert_eq!(
            execution.input.input["contexts"]["nuclear-notes"], chosen,
            "the persisted input did not keep the list as given"
        );
        assert!(
            execution.input.contexts().is_filled("nuclear-notes"),
            "a list of bindings did not fill the context"
        );
    }

    /// S11a, S11l: a malformed reserved `contexts` refuses the start on both
    /// paths (the root start, which the HTTP execute route reaches with the
    /// value unchecked, and a child's), and nothing starts.
    #[tokio::test]
    async fn a_malformed_contexts_is_refused_at_both_starts() {
        let tenant = CoreTenantId::consumer();
        let parent_agent = make_agent("parent-worker", None, None);
        let child_agent = make_agent("child-worker", None, None);
        let parent_execution = make_parent_execution_with_tenant(parent_agent.id, "zaru-consumer");
        let (service, _repo) =
            build_child_spawn_service(&tenant, &parent_agent, &child_agent, &parent_execution)
                .await;

        let mut complaints = Vec::new();
        for (case, contexts) in [
            ("an empty list", serde_json::json!({ "nuclear-notes": [] })),
            (
                "a repeated id",
                serde_json::json!({ "nuclear-notes": [CONTEXT_BINDING, CONTEXT_BINDING] }),
            ),
            ("a number", serde_json::json!({ "nuclear-notes": 7 })),
            ("not an object", serde_json::json!([CONTEXT_BINDING])),
        ] {
            let input = input_with(serde_json::json!({
                "tenant_id": "zaru-consumer",
                "contexts": contexts
            }));
            for (path, started) in [
                (
                    "root",
                    service
                        .start_execution(
                            child_agent.id,
                            input.clone(),
                            "test-ctx".to_string(),
                            None,
                        )
                        .await,
                ),
                (
                    "child",
                    service
                        .start_child_execution(child_agent.id, input.clone(), parent_execution.id)
                        .await,
                ),
            ] {
                match started {
                    Ok(id) => complaints.push(format!("{case}, {path}: started as {id}")),
                    Err(e) if e.to_string() == CONTEXTS_SHAPE_REFUSAL => {}
                    Err(e) => complaints.push(format!("{case}, {path}: answered \"{e}\"")),
                }
            }
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// A credential source answering, for `PERSON`, the bindings it holds of
    /// each service, as the credential service names them (S11c).
    struct PersonsBindings(Vec<(&'static str, crate::domain::credential::CredentialBindingId)>);

    const PERSON: &str = "u-context-person";

    #[async_trait::async_trait]
    impl crate::application::credential_service::ToolCredentialSource for PersonsBindings {
        async fn tool_server_credential(
            &self,
            _: &crate::application::credential_service::ToolCallActor<'_>,
            _: &str,
        ) -> anyhow::Result<Option<crate::domain::secrets::SensitiveString>> {
            Ok(None)
        }
        async fn context_bindings(
            &self,
            _: &CoreTenantId,
            user_id: &str,
            server: &str,
        ) -> anyhow::Result<Vec<crate::application::credential_service::ContextBinding>> {
            Ok(self
                .0
                .iter()
                .filter(|(service, _)| user_id == PERSON && *service == server)
                .map(
                    |(_, id)| crate::application::credential_service::ContextBinding {
                        id: *id,
                        name: format!("binding {}", id.0),
                        reach: None,
                    },
                )
                .collect())
        }
    }

    fn the_person(tenant_id: &CoreTenantId) -> UserIdentity {
        UserIdentity {
            sub: PERSON.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: crate::domain::iam::IdentityKind::ConsumerUser {
                zaru_tier: crate::domain::iam::ZaruTier::Free,
                tenant_id: tenant_id.clone(),
            },
        }
    }

    /// S11f, S11l: every binding of every chosen set is the person's own
    /// active one of the provider its key names before anything starts: a
    /// set holding another person's binding, and an id under a server the
    /// node does not know, refuse the start with the sentence naming the
    /// binding by its first eight hex digits, and nothing starts; the
    /// person's own two start; a child is checked as its parent's person.
    #[tokio::test]
    async fn a_chosen_binding_not_the_persons_refuses_the_start() {
        use crate::domain::credential::CredentialBindingId;
        let tenant_id = CoreTenantId::consumer();
        let agent = nuclear_notes_reader(true);
        let (own_a, own_b, others) = (
            CredentialBindingId::new(),
            CredentialBindingId::new(),
            CredentialBindingId::new(),
        );
        let digits = |id: CredentialBindingId| id.0.simple().to_string()[..8].to_string();
        let source = Arc::new(PersonsBindings(vec![
            ("nuclear-notes", own_a),
            ("nuclear-notes", own_b),
        ]));
        let mut parent = make_parent_execution_with_tenant(AgentId::new(), "zaru-consumer");
        parent.initiating_user_sub = Some(PERSON.to_string());
        parent.input.input["contexts"] =
            serde_json::json!({ "nuclear-notes": [own_a.0.to_string(), others.0.to_string()] });
        let (service, runtime, execution_repo, event_bus) =
            refusal_service(&tenant_id, &[&agent], &[&parent]).await;
        service.set_context_bindings(source);
        let mut events = event_bus.subscribe();

        let mut complaints = Vec::new();
        let refused_for = |service: &str, id: CredentialBindingId| {
            format!(
                "Execution refused: context '{}' chosen for {service} is not an active credential of yours for it",
                digits(id)
            )
        };
        for (case, contexts, expected) in [
            (
                "another person's binding in the set",
                serde_json::json!({ "nuclear-notes": [own_a.0.to_string(), others.0.to_string()] }),
                refused_for("nuclear-notes", others),
            ),
            (
                "an id under a server the node does not know",
                serde_json::json!({
                    "nuclear-notes": [own_a.0.to_string()],
                    "elsewhere": own_b.0.to_string()
                }),
                refused_for("elsewhere", own_b),
            ),
        ] {
            match service
                .start_execution(
                    agent.id,
                    input_with(serde_json::json!({
                        "tenant_id": tenant_id.as_str(),
                        "contexts": contexts
                    })),
                    "test-ctx".to_string(),
                    Some(&the_person(&tenant_id)),
                )
                .await
            {
                Ok(id) => complaints.push(format!("{case}: started as {id}")),
                Err(e) if e.to_string() == expected => {}
                Err(e) => complaints.push(format!("{case}: answered \"{e}\"")),
            }
        }
        match service
            .start_child_execution(
                agent.id,
                input_with(serde_json::json!({ "task": "read" })),
                parent.id,
            )
            .await
        {
            Ok(id) => complaints.push(format!("a child taking its parent's set: started as {id}")),
            Err(e) if e.to_string() == refused_for("nuclear-notes", others) => {}
            Err(e) => complaints.push(format!("a child taking its parent's set: answered \"{e}\"")),
        }
        complaints.extend(
            left_behind(
                &tenant_id,
                agent.id,
                &execution_repo,
                &mut events,
                runtime.as_ref(),
            )
            .await,
        );
        if let Err(e) = service
            .start_execution(
                agent.id,
                input_with(serde_json::json!({
                    "tenant_id": tenant_id.as_str(),
                    "contexts": { "nuclear-notes": [own_b.0.to_string(), own_a.0.to_string()] }
                })),
                "test-ctx".to_string(),
                Some(&the_person(&tenant_id)),
            )
            .await
        {
            complaints.push(format!("the person's own two bindings were refused: {e}"));
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// A credential source that holds nothing and knows one connection to be
    /// deleted.
    struct DeletedConnection(crate::domain::credential::CredentialBindingId);

    #[async_trait::async_trait]
    impl crate::application::credential_service::ToolCredentialSource for DeletedConnection {
        async fn tool_server_credential(
            &self,
            _: &crate::application::credential_service::ToolCallActor<'_>,
            _: &str,
        ) -> anyhow::Result<Option<crate::domain::secrets::SensitiveString>> {
            Ok(None)
        }
        async fn is_gone(
            &self,
            id: &crate::domain::credential::CredentialBindingId,
        ) -> anyhow::Result<bool> {
            Ok(id == &self.0)
        }
    }

    /// Zaru ADR-0085 S10: a start that chose a deleted connection, as a
    /// schedule's does, is refused with a sentence that says it no longer
    /// exists.
    #[tokio::test]
    async fn a_chosen_connection_that_was_deleted_is_refused_as_gone() {
        let tenant_id = CoreTenantId::consumer();
        let agent = nuclear_notes_reader(true);
        let deleted = crate::domain::credential::CredentialBindingId::new();
        let (service, _runtime, _repo, _bus) = refusal_service(&tenant_id, &[&agent], &[]).await;
        service.set_context_bindings(Arc::new(DeletedConnection(deleted)));
        let refused = service
            .start_execution(
                agent.id,
                input_with(serde_json::json!({
                    "tenant_id": tenant_id.as_str(),
                    "contexts": { "nuclear-notes": deleted.0.to_string() }
                })),
                "test-ctx".to_string(),
                Some(&the_person(&tenant_id)),
            )
            .await
            .expect_err("a start on a deleted connection");
        assert_eq!(
            refused.to_string(),
            format!(
                "Execution refused: context '{}' chosen for nuclear-notes no longer exists",
                &deleted.0.simple().to_string()[..8]
            )
        );
    }

    /// One profile of `PERSON`'s, for the starts of AEGIS ADR-140 D6.
    struct OneProfile {
        id: uuid::Uuid,
        contexts: serde_json::Map<String, serde_json::Value>,
    }

    #[async_trait::async_trait]
    impl crate::application::profile_service::RunProfiles for OneProfile {
        async fn contexts_of(
            &self,
            _: &CoreTenantId,
            person: Option<&str>,
            id: uuid::Uuid,
        ) -> std::result::Result<
            serde_json::Map<String, serde_json::Value>,
            crate::application::profile_service::ProfileError,
        > {
            if id == self.id && person == Some(PERSON) {
                Ok(self.contexts.clone())
            } else {
                Err(crate::application::profile_service::ProfileError::NotFound)
            }
        }
        async fn admission_of(
            &self,
            _: &CoreTenantId,
            _: Option<&str>,
            _: uuid::Uuid,
        ) -> std::result::Result<
            crate::application::profile_service::ProfileAdmission,
            crate::application::profile_service::ProfileError,
        > {
            Err(crate::application::profile_service::ProfileError::NotFound)
        }
    }

    /// AEGIS ADR-140 D6, D10: a start on a profile is read as the person's
    /// and its two mailboxes are written into `contexts` as the per-server
    /// map, the profile kept from the input schema and the prompt; another
    /// person's profile, an unknown one, and a profile beside chosen
    /// contexts each refuse the start with their sentence; a child inherits
    /// the profile and the bindings written at its parent's start.
    #[tokio::test]
    async fn a_start_on_a_profile_takes_its_bindings_and_a_child_inherits_it() {
        let tenant_id = CoreTenantId::consumer();
        let mut agent = make_agent("schema-closed-profile", None, None);
        agent.manifest.spec.input_schema = Some(serde_json::json!({
            "type": "object",
            "required": ["topic"],
            "properties": {
                "topic": { "type": "string" },
                "tenant_id": { "type": "string" }
            },
            "additionalProperties": false
        }));
        let profile = uuid::Uuid::new_v4();
        let (mailbox_a, mailbox_b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let contexts =
            serde_json::json!({ "imap": [mailbox_a.to_string(), mailbox_b.to_string()] });
        let (service, _runtime, _repo, _bus) = refusal_service(&tenant_id, &[&agent], &[]).await;
        service.set_profiles(Arc::new(OneProfile {
            id: profile,
            contexts: contexts.as_object().unwrap().clone(),
        }));
        let start = |input: serde_json::Value, identity: UserIdentity| {
            let service = &service;
            let agent_id = agent.id;
            async move {
                service
                    .start_execution(
                        agent_id,
                        input_with(input),
                        "test-ctx".to_string(),
                        Some(&identity),
                    )
                    .await
            }
        };
        let mut complaints = Vec::new();
        let id = match start(
            serde_json::json!({
                "topic": "units",
                "tenant_id": tenant_id.as_str(),
                "profile": profile.to_string()
            }),
            the_person(&tenant_id),
        )
        .await
        {
            Ok(id) => Some(id),
            Err(e) => {
                complaints.push(format!("the person's own profile was refused: {e}"));
                None
            }
        };
        if let Some(id) = id {
            let execution = service.get_execution_unscoped(id).await.unwrap();
            if execution.input.input.get("contexts") != Some(&contexts) {
                complaints.push(format!(
                    "the profile's bindings were not written: {}",
                    execution.input.input
                ));
            }
            if execution.input.profile() != Some(profile) {
                complaints.push("the run lost its profile".to_string());
            }
            let prompt = StandardExecutionService::render_task(&execution.input, &agent)
                .unwrap()
                .unwrap_or_default();
            if prompt.contains(&profile.to_string()) {
                complaints.push(format!("the prompt carries the profile: {prompt}"));
            }
            let child = service
                .start_child_execution(
                    agent.id,
                    input_with(serde_json::json!({ "topic": "child" })),
                    id,
                )
                .await;
            match child {
                Ok(child) => {
                    let child = service.get_execution_unscoped(child).await.unwrap();
                    if child.input.profile() != Some(profile)
                        || child.input.input.get("contexts") != Some(&contexts)
                    {
                        complaints.push(format!(
                            "the child did not inherit the profile: {}",
                            child.input.input
                        ));
                    }
                }
                Err(e) => complaints.push(format!("the child was refused: {e}")),
            }
        }
        let mut someone_else = the_person(&tenant_id);
        someone_else.sub = "someone-else".to_string();
        let gone = format!(
            "Execution refused: {}",
            crate::domain::execution::PROFILE_GONE
        );
        for (case, input, identity, expected) in [
            (
                "another person's profile",
                serde_json::json!({ "topic": "x", "tenant_id": tenant_id.as_str(), "profile": profile.to_string() }),
                someone_else,
                gone.clone(),
            ),
            (
                "a deleted or unknown profile",
                serde_json::json!({ "topic": "x", "tenant_id": tenant_id.as_str(), "profile": uuid::Uuid::new_v4().to_string() }),
                the_person(&tenant_id),
                gone.clone(),
            ),
        ] {
            match start(input, identity).await {
                Ok(id) => complaints.push(format!("{case}: started as {id}")),
                Err(e) if e.to_string() == expected => {}
                Err(e) => complaints.push(format!("{case}: answered \"{e}\"")),
            }
        }
        // ADR-140 D10, relaxed (Updates, 2026-12-13): a profile beside a
        // subset of its bindings starts, narrowed to the subset.
        match start(
            serde_json::json!({
                "topic": "x",
                "tenant_id": tenant_id.as_str(),
                "profile": profile.to_string(),
                "contexts": { "imap": mailbox_a.to_string() }
            }),
            the_person(&tenant_id),
        )
        .await
        {
            Ok(id) => {
                let execution = service.get_execution_unscoped(id).await.unwrap();
                if execution.input.input.get("contexts")
                    != Some(&serde_json::json!({ "imap": [mailbox_a.to_string()] }))
                    || execution.input.profile() != Some(profile)
                {
                    complaints.push(format!(
                        "a profile beside a subset of its bindings was not narrowed: {}",
                        execution.input.input
                    ));
                }
            }
            Err(e) => complaints.push(format!(
                "a profile beside a subset of its bindings was refused: {e}"
            )),
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// `PERSON`'s profiles, each its bindings, for the intersection of a
    /// run's profiles (AEGIS ADR-140 Updates, 2026-12-13, D-b revised item
    /// 4 (d)).
    struct SomeProfiles(HashMap<uuid::Uuid, serde_json::Value>);

    #[async_trait::async_trait]
    impl crate::application::profile_service::RunProfiles for SomeProfiles {
        async fn contexts_of(
            &self,
            _: &CoreTenantId,
            person: Option<&str>,
            id: uuid::Uuid,
        ) -> std::result::Result<
            serde_json::Map<String, serde_json::Value>,
            crate::application::profile_service::ProfileError,
        > {
            match (person, self.0.get(&id)) {
                (Some(PERSON), Some(contexts)) => Ok(contexts.as_object().unwrap().clone()),
                _ => Err(crate::application::profile_service::ProfileError::NotFound),
            }
        }
        async fn admission_of(
            &self,
            _: &CoreTenantId,
            _: Option<&str>,
            _: uuid::Uuid,
        ) -> std::result::Result<
            crate::application::profile_service::ProfileAdmission,
            crate::application::profile_service::ProfileError,
        > {
            Err(crate::application::profile_service::ProfileError::NotFound)
        }
    }

    /// ADR-140 Updates, 2026-12-13, D-b revised item 4 (d): an agent whose
    /// definition names a profile, started on a wider one, runs on the
    /// starter's bounded by the definition's, with only the bindings both
    /// hold; a starter who does not own the definition's profile is refused.
    /// A child whose definition names a narrower profile narrows its parent,
    /// and its start event records the inherited bindings it left out.
    #[tokio::test]
    async fn a_definitions_profile_narrows_its_runs_and_a_childs_its_parent() {
        let tenant_id = CoreTenantId::consumer();
        let (wide, narrow) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let (mail_a, mail_b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let mut parent_agent = make_agent("bounded-parent", None, None);
        parent_agent.manifest.spec.profile = Some(wide);
        let mut child_agent = make_agent("bounded-child", None, None);
        child_agent.manifest.spec.profile = Some(narrow);
        let (service, _runtime, _repo, bus) =
            refusal_service(&tenant_id, &[&parent_agent, &child_agent], &[]).await;
        let mut events = bus.subscribe();
        service.set_profiles(Arc::new(SomeProfiles(HashMap::from([
            (
                wide,
                serde_json::json!({ "imap": [mail_a.to_string(), mail_b.to_string()] }),
            ),
            (narrow, serde_json::json!({ "imap": [mail_a.to_string()] })),
        ]))));
        let mut complaints = Vec::new();

        // A starter on Narrow narrows the definition's Wide.
        let parent = service
            .start_execution(
                parent_agent.id,
                input_with(serde_json::json!({
                    "tenant_id": tenant_id.as_str(),
                    "profile": narrow.to_string()
                })),
                "test-ctx".to_string(),
                Some(&the_person(&tenant_id)),
            )
            .await;
        match &parent {
            Ok(id) => {
                let execution = service.get_execution_unscoped(*id).await.unwrap();
                if execution.input.profile_chain().all() != vec![narrow, wide]
                    || execution.input.input.get("contexts")
                        != Some(&serde_json::json!({ "imap": [mail_a.to_string()] }))
                {
                    complaints.push(format!(
                        "a start on Narrow of a definition on Wide was not their intersection: {}",
                        execution.input.input
                    ));
                }
            }
            Err(e) => complaints.push(format!("the start on Narrow was refused: {e}")),
        }

        // A starter on no profile runs on the definition's.
        match service
            .start_execution(
                parent_agent.id,
                input_with(serde_json::json!({ "tenant_id": tenant_id.as_str() })),
                "test-ctx".to_string(),
                Some(&the_person(&tenant_id)),
            )
            .await
        {
            Ok(id) => {
                let execution = service.get_execution_unscoped(id).await.unwrap();
                if execution.input.profile_chain().all() != vec![wide] {
                    complaints.push(format!(
                        "a start on no profile did not run on the definition's: {}",
                        execution.input.input
                    ));
                }
            }
            Err(e) => complaints.push(format!("a start on no profile was refused: {e}")),
        }

        // Someone who does not own the definition's profile is refused.
        let mut someone_else = the_person(&tenant_id);
        someone_else.sub = "someone-else".to_string();
        match service
            .start_execution(
                parent_agent.id,
                input_with(serde_json::json!({ "tenant_id": tenant_id.as_str() })),
                "test-ctx".to_string(),
                Some(&someone_else),
            )
            .await
        {
            Err(e)
                if e.to_string()
                    == format!(
                        "Execution refused: {}",
                        crate::domain::execution::PROFILE_GONE
                    ) => {}
            other => complaints.push(format!(
                "a start by someone not owning the definition's profile was {other:?}"
            )),
        }

        // A child on Narrow of a parent on Wide (and both mailboxes).
        let wide_parent = service
            .start_execution(
                parent_agent.id,
                input_with(serde_json::json!({
                    "tenant_id": tenant_id.as_str(),
                    "profile": wide.to_string()
                })),
                "test-ctx".to_string(),
                Some(&the_person(&tenant_id)),
            )
            .await;
        if let Ok(wide_parent) = wide_parent {
            while events.try_recv().is_ok() {}
            match service
                .start_child_execution(
                    child_agent.id,
                    input_with(serde_json::json!({ "topic": "child" })),
                    wide_parent,
                )
                .await
            {
                Ok(child) => {
                    let execution = service.get_execution_unscoped(child).await.unwrap();
                    if execution.input.profile_chain().all() != vec![wide, narrow]
                        || execution.input.input.get("contexts")
                            != Some(&serde_json::json!({ "imap": [mail_a.to_string()] }))
                    {
                        complaints.push(format!(
                            "the child on Narrow did not narrow its parent on Wide: {}",
                            execution.input.input
                        ));
                    }
                    let mut recorded = None;
                    while let Ok(event) = events.try_recv() {
                        if let crate::infrastructure::event_bus::DomainEvent::Execution(
                            ExecutionEvent::ExecutionStarted {
                                execution_id,
                                connections_dropped,
                                ..
                            },
                        ) = event
                        {
                            if execution_id == child {
                                recorded = Some(connections_dropped);
                            }
                        }
                    }
                    let expected = vec![crate::domain::execution::DroppedConnection {
                        server: "imap".to_string(),
                        binding_id: mail_b.to_string(),
                        reason: crate::domain::execution::CONNECTION_NOT_IN_EVERY_PROFILE
                            .to_string(),
                    }];
                    if recorded.as_ref() != Some(&expected) {
                        complaints.push(format!(
                            "the child's start event did not record the binding it left out: \
                             {recorded:?}"
                        ));
                    }
                }
                Err(e) => complaints.push(format!("the child was refused: {e}")),
            }
        } else {
            complaints.push(format!("the parent on Wide was refused: {wide_parent:?}"));
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// D14: the agent's input schema and its rendered prompt never see the
    /// reserved `contexts`; the persisted input keeps it.
    #[tokio::test]
    async fn the_contexts_are_kept_from_the_input_schema_and_the_prompt() {
        let tenant_id = CoreTenantId::consumer();
        let mut agent = make_agent("schema-closed", None, None);
        agent.manifest.spec.input_schema = Some(serde_json::json!({
            "type": "object",
            "required": ["topic"],
            "properties": {
                "topic": { "type": "string" },
                "tenant_id": { "type": "string" }
            },
            "additionalProperties": false
        }));
        let (service, _runtime, _repo, _bus) = refusal_service(&tenant_id, &[&agent], &[]).await;
        let id = service
            .start_execution(
                agent.id,
                input_with(serde_json::json!({
                    "topic": "units",
                    "tenant_id": tenant_id.as_str(),
                    "contexts": { "nuclear-notes": CONTEXT_BINDING }
                })),
                "test-ctx".to_string(),
                None,
            )
            .await
            .unwrap_or_else(|e| panic!("the input schema saw the contexts: {e}"));
        let execution = service.get_execution_unscoped(id).await.unwrap();
        assert!(
            execution.input.contexts().is_filled("nuclear-notes"),
            "the persisted input lost the choice: {}",
            execution.input.input
        );
        let prompt = StandardExecutionService::render_task(&execution.input, &agent)
            .unwrap()
            .unwrap_or_default();
        assert!(
            !prompt.contains(CONTEXT_BINDING) && !prompt.contains("\"contexts\""),
            "the rendered prompt carries the contexts: {prompt}"
        );
        assert!(
            prompt.contains("units"),
            "the prompt lost the input: {prompt}"
        );
    }

    /// D14: an agent state with no choices of its own takes its workflow
    /// execution's, as it takes its person.
    #[tokio::test]
    async fn an_agent_state_takes_its_workflow_executions_contexts() {
        let tenant_id = CoreTenantId::consumer();
        let agent = nuclear_notes_reader(true);
        let workflow_execution_id = uuid::Uuid::new_v4();
        let workflows = Arc::new(
            crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new(),
        );
        let now = Utc::now();
        let contexts = serde_json::json!({ "nuclear-notes": CONTEXT_BINDING });
        crate::domain::repository::WorkflowExecutionRepository::save_for_tenant(
            workflows.as_ref(),
            &tenant_id,
            &crate::domain::workflow::WorkflowExecution {
                key_scopes: None,
                workload_initiator: None,
                seal_attestation: None,
                id: crate::domain::execution::ExecutionId(workflow_execution_id),
                workflow_id: crate::domain::workflow::WorkflowId::new(),
                tenant_id: tenant_id.clone(),
                status: crate::domain::execution::ExecutionStatus::Running,
                current_state: crate::domain::workflow::StateName::new("START").unwrap(),
                blackboard: crate::domain::workflow::Blackboard::new(),
                input: serde_json::json!({ "topic": "units", "contexts": contexts }),
                state_outputs: HashMap::new(),
                final_output: None,
                started_at: now,
                last_transition_at: now,
                initiating_user_sub: Some("u-starter".to_string()),
                initiating_identity_kind: None,
                security_context_name: "aegis-system-operator".to_string(),
                parent_execution_id: None,
                running_states: Vec::new(),
                edge_id: None,
            },
        )
        .await
        .unwrap();
        let (service, _runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let service = service.with_workflow_executions(workflows);

        let id = service
            .start_execution(
                agent.id,
                workflow_step_input(VolumeId::new(), workflow_execution_id),
                "test-ctx".to_string(),
                Some(&temporal_worker()),
            )
            .await
            .unwrap_or_else(|e| panic!("the state did not take its workflow's contexts: {e}"));
        let execution = service.get_execution_unscoped(id).await.unwrap();
        assert_eq!(
            execution.input.input.get("contexts"),
            Some(&contexts),
            "the state's persisted input lacks its workflow's contexts"
        );
    }

    /// D14: a child with no choices of its own takes its parent's.
    #[tokio::test]
    async fn a_child_execution_takes_its_parents_contexts() {
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let parent_agent = make_agent("parent-worker", None, None);
        let child_agent = nuclear_notes_reader(true);
        let contexts = serde_json::json!({ "nuclear-notes": CONTEXT_BINDING });
        let mut parent_execution = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");
        parent_execution.input.input["contexts"] = contexts.clone();
        let (service, execution_repo) =
            build_child_spawn_service(&tenant, &parent_agent, &child_agent, &parent_execution)
                .await;

        let child_id = service
            .start_child_execution(
                child_agent.id,
                input_with(serde_json::json!({ "task": "read" })),
                parent_execution.id,
            )
            .await
            .unwrap_or_else(|e| panic!("the child did not take its parent's contexts: {e}"));
        let child = execution_repo
            .find_by_id_for_tenant(&tenant, child_id)
            .await
            .unwrap()
            .expect("the child was persisted");
        assert_eq!(
            child.input.input.get("contexts"),
            Some(&contexts),
            "the child's persisted input lacks its parent's contexts"
        );
    }

    /// A prompt's template is its author's text: it renders apart from the
    /// thread that serves the start, a child's too.
    #[tokio::test]
    async fn a_prompt_renders_apart_from_the_serving_thread() {
        use crate::infrastructure::template_rendering::rendered_on_this_thread;
        let before = rendered_on_this_thread();

        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("worker", None, None);
        let (service, _runtime, _repo, _bus) = refusal_service(&tenant_id, &[&agent], &[]).await;
        service
            .start_execution(
                agent.id,
                input_with(serde_json::json!({
                    "topic": "units",
                    "tenant_id": tenant_id.as_str()
                })),
                "test-ctx".to_string(),
                None,
            )
            .await
            .expect("the start");
        assert_eq!(rendered_on_this_thread(), before, "a start");

        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let parent = make_parent_execution_with_tenant(agent.id, "u-abc123");
        let child = make_agent("child-worker", None, None);
        let (service, _repo) = build_child_spawn_service(&tenant, &agent, &child, &parent).await;
        service
            .start_child_execution(
                child.id,
                input_with(serde_json::json!({ "task": "read" })),
                parent.id,
            )
            .await
            .expect("the child's start");
        assert_eq!(rendered_on_this_thread(), before, "a child's start");
    }

    /// The conversation a run was started from (AEGIS ADR-126, Update of
    /// 2026-10-07 (2), clause 3).
    const RUN_CONVERSATION: &str = "6c1f0b52-8a3e-4d7b-9f21-0e5d4c3b2a19";

    /// Clause 3: the agent's input schema and its rendered prompt never see
    /// the reserved `conversation_id`; the persisted input keeps it.
    #[tokio::test]
    async fn the_conversation_is_kept_from_the_input_schema_and_the_prompt() {
        let tenant_id = CoreTenantId::consumer();
        let mut agent = make_agent("schema-closed", None, None);
        agent.manifest.spec.input_schema = Some(serde_json::json!({
            "type": "object",
            "required": ["topic"],
            "properties": {
                "topic": { "type": "string" },
                "tenant_id": { "type": "string" }
            },
            "additionalProperties": false
        }));
        let (service, _runtime, _repo, _bus) = refusal_service(&tenant_id, &[&agent], &[]).await;
        let started = service
            .start_execution(
                agent.id,
                input_with(serde_json::json!({
                    "topic": "units",
                    "tenant_id": tenant_id.as_str(),
                    "conversation_id": RUN_CONVERSATION
                })),
                "test-ctx".to_string(),
                None,
            )
            .await;
        let mut complaints = Vec::new();
        match started {
            Err(e) => complaints.push(format!("the input schema saw the conversation: {e}")),
            Ok(id) => {
                let execution = service.get_execution_unscoped(id).await.unwrap();
                if execution.input.input.get("conversation_id")
                    != Some(&serde_json::json!(RUN_CONVERSATION))
                {
                    complaints.push(format!(
                        "the persisted input lost the conversation: {}",
                        execution.input.input
                    ));
                }
            }
        }
        let prompt = StandardExecutionService::render_task(
            &input_with(serde_json::json!({
                "topic": "units",
                "conversation_id": RUN_CONVERSATION
            })),
            &agent,
        )
        .unwrap()
        .unwrap_or_default();
        if prompt.contains(RUN_CONVERSATION) || prompt.contains("\"conversation_id\"") {
            complaints.push(format!(
                "the rendered prompt carries the conversation: {prompt}"
            ));
        }
        if !prompt.contains("units") {
            complaints.push(format!("the prompt lost the input: {prompt}"));
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// Clause 3: an agent state with no conversation of its own takes its
    /// workflow execution's, as it takes its contexts.
    #[tokio::test]
    async fn an_agent_state_takes_its_workflow_executions_conversation() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("state-worker", None, None);
        let workflow_execution_id = uuid::Uuid::new_v4();
        let workflows = Arc::new(
            crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new(),
        );
        let now = Utc::now();
        crate::domain::repository::WorkflowExecutionRepository::save_for_tenant(
            workflows.as_ref(),
            &tenant_id,
            &crate::domain::workflow::WorkflowExecution {
                key_scopes: None,
                workload_initiator: None,
                seal_attestation: None,
                id: crate::domain::execution::ExecutionId(workflow_execution_id),
                workflow_id: crate::domain::workflow::WorkflowId::new(),
                tenant_id: tenant_id.clone(),
                status: crate::domain::execution::ExecutionStatus::Running,
                current_state: crate::domain::workflow::StateName::new("START").unwrap(),
                blackboard: crate::domain::workflow::Blackboard::new(),
                input: serde_json::json!({
                    "topic": "units",
                    "contexts": { "nuclear-notes": CONTEXT_BINDING },
                    "repositories": [],
                    "conversation_id": RUN_CONVERSATION
                }),
                state_outputs: HashMap::new(),
                final_output: None,
                started_at: now,
                last_transition_at: now,
                initiating_user_sub: Some("u-starter".to_string()),
                initiating_identity_kind: None,
                security_context_name: "aegis-system-operator".to_string(),
                parent_execution_id: None,
                running_states: Vec::new(),
                edge_id: None,
            },
        )
        .await
        .unwrap();
        let (service, _runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let service = service.with_workflow_executions(workflows);

        // The state carries contexts and repositories of its own, so only
        // the conversation can send the start to its workflow's input.
        let mut input = workflow_step_input(VolumeId::new(), workflow_execution_id);
        if let serde_json::Value::Object(map) = &mut input.input {
            map.insert(
                "contexts".to_string(),
                serde_json::json!({ "nuclear-notes": null }),
            );
            map.insert("repositories".to_string(), serde_json::json!([]));
        }
        let id = service
            .start_execution(
                agent.id,
                input,
                "test-ctx".to_string(),
                Some(&temporal_worker()),
            )
            .await
            .unwrap_or_else(|e| panic!("the state did not start: {e}"));
        let execution = service.get_execution_unscoped(id).await.unwrap();
        assert_eq!(
            execution.input.input.get("conversation_id"),
            Some(&serde_json::json!(RUN_CONVERSATION)),
            "the state's persisted input lacks its workflow's conversation: {}",
            execution.input.input
        );
    }

    /// Clause 3: a child with no conversation of its own takes its parent's.
    #[tokio::test]
    async fn a_child_execution_takes_its_parents_conversation() {
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let parent_agent = make_agent("parent-worker", None, None);
        let child_agent = make_agent("child-worker", None, None);
        let mut parent_execution = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");
        parent_execution.input.input["conversation_id"] = serde_json::json!(RUN_CONVERSATION);
        let (service, execution_repo) =
            build_child_spawn_service(&tenant, &parent_agent, &child_agent, &parent_execution)
                .await;

        let child_id = service
            .start_child_execution(
                child_agent.id,
                input_with(serde_json::json!({ "task": "read" })),
                parent_execution.id,
            )
            .await
            .unwrap_or_else(|e| panic!("the child did not start: {e}"));
        let child = execution_repo
            .find_by_id_for_tenant(&tenant, child_id)
            .await
            .unwrap()
            .expect("the child was persisted");
        assert_eq!(
            child.input.input.get("conversation_id"),
            Some(&serde_json::json!(RUN_CONVERSATION)),
            "the child's persisted input lacks its parent's conversation: {}",
            child.input.input
        );
    }

    /// An agent carrying a two-file program, run with `cmd.run`.
    fn program_agent(name: &str) -> Agent {
        let mut agent = make_agent(name, None, None);
        agent.manifest.spec.tools = vec!["cmd.run".to_string()];
        agent.manifest.spec.program = Some(crate::domain::agent::ProgramSpec {
            files: vec![
                crate::domain::agent::ProgramFile {
                    path: "solve.py".to_string(),
                    content: "print(7.5)\n".to_string(),
                    executable: false,
                },
                crate::domain::agent::ProgramFile {
                    path: "bin/run.sh".to_string(),
                    content: "python /opt/aegis/program/solve.py\n".to_string(),
                    executable: true,
                },
            ],
            run: "python /opt/aegis/program/solve.py".to_string(),
            sample_input: None,
        });
        agent
    }

    /// What a spawn was given of the agent's program, or why it differs.
    fn program_complaints(
        path: &str,
        spawned: &WorkerRuntimeConfig,
        agent: &Agent,
        input: &serde_json::Value,
    ) -> Vec<String> {
        let mut complaints = Vec::new();
        let files = &agent.manifest.spec.program.as_ref().unwrap().files;
        if &spawned.program_files != files {
            complaints.push(format!("{path}: program_files {:?}", spawned.program_files));
        }
        let placed: Option<serde_json::Value> = spawned
            .program_input
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok());
        if placed.as_ref() != Some(input) {
            complaints.push(format!("{path}: program_input {:?}", spawned.program_input));
        }
        complaints
    }

    /// T4, AEGIS ADR-005 O7b: both start paths give the spawn the program
    /// the agent carries and the execution's input; an agent carrying none
    /// is given neither.
    #[tokio::test]
    async fn both_start_paths_give_the_spawn_the_program_and_the_input() {
        let mut complaints = Vec::new();
        let tenant_id = CoreTenantId::consumer();
        let input = serde_json::json!({ "tenant_id": "zaru-consumer", "amounts": [3, 4.5] });

        // do_start_execution
        let agent = program_agent("sum-agent");
        let (service, runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        service
            .start_execution(
                agent.id,
                input_with(input.clone()),
                "test-ctx".to_string(),
                None,
            )
            .await
            .unwrap();
        let spawned = wait_for_spawn(runtime.as_ref()).await;
        complaints.extend(program_complaints("start", &spawned, &agent, &input));

        let plain = make_agent("plain-agent", None, None);
        let (service, runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&plain], HashMap::new(), &[]).await;
        service
            .start_execution(
                plain.id,
                input_with(input.clone()),
                "test-ctx".to_string(),
                None,
            )
            .await
            .unwrap();
        let spawned = wait_for_spawn(runtime.as_ref()).await;
        if !spawned.program_files.is_empty() || spawned.program_input.is_some() {
            complaints.push(format!(
                "a plain agent was given {:?} {:?}",
                spawned.program_files, spawned.program_input
            ));
        }

        // start_child_execution
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let parent_agent = make_agent("parent-worker", None, None);
        let child_agent = program_agent("child-sum-agent");
        let parent_execution = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");
        let agent_repo = Arc::new(InMemoryAgentRepository::new());
        for agent in [&parent_agent, &child_agent] {
            agent_repo.save_for_tenant(&tenant, agent).await.unwrap();
        }
        let execution_repo: Arc<dyn ExecutionRepository> =
            Arc::new(InMemoryExecutionRepository::new());
        execution_repo
            .save_for_tenant(&tenant, &parent_execution)
            .await
            .unwrap();
        let runtime = Arc::new(TestRuntime::default());
        let service = StandardExecutionService::new(
            agent_repo,
            Arc::new(TestVolumeService {
                volumes: HashMap::new(),
            }),
            Arc::new(Supervisor::new(runtime.clone())),
            execution_repo,
            Arc::new(EventBus::with_default_capacity()),
            Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
        );
        let child_input = serde_json::json!({ "amounts": [1, 2] });
        service
            .start_child_execution(
                child_agent.id,
                input_with(child_input.clone()),
                parent_execution.id,
            )
            .await
            .unwrap();
        let spawned = wait_for_spawn(runtime.as_ref()).await;
        let mut expected = child_input.clone();
        // The child inherits its parent's tenant into its input.
        if let Some(tenant_id) = spawned
            .program_input
            .as_deref()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .and_then(|placed| placed.get("tenant_id").cloned())
        {
            expected["tenant_id"] = tenant_id;
        }
        complaints.extend(program_complaints(
            "child",
            &spawned,
            &child_agent,
            &expected,
        ));

        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    // ── AEGIS ADR-136 G3 to G5: a run's repositories ────────────────────────

    const REPOSITORY_BINDING: &str = "7d1c2b3a-4e5f-4a6b-8c7d-9e0f1a2b3c4d";

    /// What the start paths asked of a run's repositories, answered as G4a
    /// and G5a describe: the default branch filled in, one tree mounted at
    /// `/workspace/app`.
    struct RecordingRunRepositories {
        refuse: Option<String>,
        volume: VolumeId,
        prepared: Mutex<Vec<(Option<String>, uuid::Uuid)>>,
        mounted: Mutex<Vec<(Option<String>, uuid::Uuid, serde_json::Value)>>,
        released: Mutex<Vec<uuid::Uuid>>,
        taken: Mutex<Vec<uuid::Uuid>>,
        resolved: Mutex<Vec<(Option<String>, crate::domain::iam::ZaruTier)>>,
        /// The GitHub choice each resolution was given (Zaru ADR-0071 D1 (d)).
        github_choices: Mutex<Vec<crate::domain::execution::ServerChoice>>,
    }

    impl RecordingRunRepositories {
        fn new(refuse: Option<&str>) -> Arc<Self> {
            Arc::new(Self {
                refuse: refuse.map(str::to_string),
                volume: VolumeId::new(),
                prepared: Mutex::new(Vec::new()),
                mounted: Mutex::new(Vec::new()),
                released: Mutex::new(Vec::new()),
                taken: Mutex::new(Vec::new()),
                resolved: Mutex::new(Vec::new()),
                github_choices: Mutex::new(Vec::new()),
            })
        }

        async fn wait_for_release(&self, run: uuid::Uuid) -> bool {
            for _ in 0..100 {
                if self.released.lock().unwrap().contains(&run) {
                    return true;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            false
        }
    }

    #[async_trait]
    impl crate::application::git_repo_service::RunRepositories for RecordingRunRepositories {
        /// Each repository named by its URL stands for [`REPOSITORY_BINDING`].
        async fn resolve_requested(
            &self,
            _tenant_id: &TenantId,
            person: Option<&str>,
            tier: crate::domain::iam::ZaruTier,
            github: &crate::domain::execution::ServerChoice,
            requested: Vec<crate::domain::git_repo::RequestedRepository>,
        ) -> std::result::Result<
            Vec<crate::domain::git_repo::RunRepository>,
            crate::application::git_repo_service::RunRepositoryError,
        > {
            self.github_choices.lock().unwrap().push(github.clone());
            self.resolved
                .lock()
                .unwrap()
                .push((person.map(str::to_string), tier));
            Ok(requested
                .into_iter()
                .map(|entry| match entry {
                    crate::domain::git_repo::RequestedRepository::Binding(entry) => entry,
                    crate::domain::git_repo::RequestedRepository::Url(by_url) => {
                        crate::domain::git_repo::RunRepository {
                            binding_id: crate::domain::git_repo::GitRepoBindingId(
                                uuid::Uuid::parse_str(REPOSITORY_BINDING).unwrap(),
                            ),
                            branch: by_url.branch,
                            author: None,
                            label: None,
                            git_ref: None,
                            started_from: None,
                            tree_reset: None,
                            purge: None,
                            test_globs: None,
                            tests: None,
                        }
                    }
                })
                .collect())
        }

        async fn prepare_for_run(
            &self,
            _tenant_id: &TenantId,
            person: Option<&str>,
            run: uuid::Uuid,
            entries: &[crate::domain::git_repo::RunRepository],
        ) -> std::result::Result<
            Vec<crate::domain::git_repo::RunRepository>,
            crate::application::git_repo_service::RunRepositoryError,
        > {
            self.prepared
                .lock()
                .unwrap()
                .push((person.map(str::to_string), run));
            if let Some(sentence) = &self.refuse {
                return Err(
                    crate::application::git_repo_service::RunRepositoryError::Refused(
                        sentence.clone(),
                    ),
                );
            }
            Ok(entries
                .iter()
                .map(|entry| crate::domain::git_repo::RunRepository {
                    binding_id: entry.binding_id,
                    branch: Some(
                        entry
                            .branch
                            .clone()
                            .unwrap_or_else(|| crate::domain::git_repo::default_work_branch(run)),
                    ),
                    author: entry.author.clone(),
                    label: None,
                    git_ref: None,
                    started_from: None,
                    tree_reset: None,
                    purge: None,
                    test_globs: None,
                    tests: None,
                })
                .collect())
        }

        async fn mounts_for_run(
            &self,
            _tenant_id: &TenantId,
            person: Option<&str>,
            run: uuid::Uuid,
            entries: &[crate::domain::git_repo::RunRepository],
        ) -> std::result::Result<
            Vec<crate::application::git_repo_service::RunMount>,
            crate::application::git_repo_service::RunRepositoryError,
        > {
            self.mounted.lock().unwrap().push((
                person.map(str::to_string),
                run,
                serde_json::to_value(entries).unwrap(),
            ));
            Ok(vec![crate::application::git_repo_service::RunMount {
                label: "app".to_string(),
                mount: VolumeMount::new(
                    self.volume,
                    PathBuf::from("/workspace/app"),
                    AccessMode::ReadWrite,
                    FilerEndpoint::new("http://filer:8888").unwrap(),
                    "/aegis/seaweedfs/app/repo".to_string(),
                ),
            }])
        }

        fn release_run(&self, run: uuid::Uuid) {
            self.released.lock().unwrap().push(run);
        }

        /// One preparation for a run it prepared, answered once.
        fn take_prepared(
            &self,
            run: uuid::Uuid,
        ) -> Vec<crate::application::git_repo_service::PreparedRepository> {
            let mut taken = self.taken.lock().unwrap();
            let prepared = self
                .prepared
                .lock()
                .unwrap()
                .iter()
                .any(|(_, prepared)| *prepared == run);
            if !prepared || taken.contains(&run) {
                return Vec::new();
            }
            taken.push(run);
            vec![crate::application::git_repo_service::PreparedRepository {
                label: "app".to_string(),
                branch: crate::domain::git_repo::default_work_branch(run),
                started_from: "0123456789abcdef0123456789abcdef01234567".to_string(),
                created: true,
                tree_reset: crate::domain::git_repo::TreeReset::None,
                removed: Vec::new(),
                removed_count: None,
                tests: None,
                remote_used: None,
                prepared_at: Utc::now(),
            }]
        }
    }

    /// A volume service that records every volume it is asked to delete.
    struct DeleteRecordingVolumeService {
        inner: TestVolumeService,
        deleted: Mutex<Vec<VolumeId>>,
    }

    #[async_trait]
    impl VolumeService for DeleteRecordingVolumeService {
        async fn create_volume(
            &self,
            name: String,
            tenant_id: TenantId,
            storage_class: StorageClass,
            size_limit_mb: u64,
            ownership: VolumeOwnership,
        ) -> Result<VolumeId> {
            self.inner
                .create_volume(name, tenant_id, storage_class, size_limit_mb, ownership)
                .await
        }
        async fn get_volume(&self, id: VolumeId) -> Result<Volume> {
            self.inner.get_volume(id).await
        }
        async fn list_volumes_by_tenant(&self, tenant_id: TenantId) -> Result<Vec<Volume>> {
            self.inner.list_volumes_by_tenant(tenant_id).await
        }
        async fn list_volumes_by_ownership(
            &self,
            ownership: &VolumeOwnership,
        ) -> Result<Vec<Volume>> {
            self.inner.list_volumes_by_ownership(ownership).await
        }
        async fn attach_volume(
            &self,
            volume_id: VolumeId,
            instance_id: crate::domain::runtime::InstanceId,
            mount_point: PathBuf,
            access_mode: AccessMode,
        ) -> Result<VolumeMount> {
            self.inner
                .attach_volume(volume_id, instance_id, mount_point, access_mode)
                .await
        }
        async fn detach_volume(
            &self,
            volume_id: VolumeId,
            instance_id: crate::domain::runtime::InstanceId,
        ) -> Result<()> {
            self.inner.detach_volume(volume_id, instance_id).await
        }
        async fn delete_volume(&self, volume_id: VolumeId) -> Result<()> {
            self.deleted.lock().unwrap().push(volume_id);
            Ok(())
        }
        async fn get_volume_usage(&self, volume_id: VolumeId) -> Result<u64> {
            self.inner.get_volume_usage(volume_id).await
        }
        async fn cleanup_expired_volumes(&self) -> Result<usize> {
            self.inner.cleanup_expired_volumes().await
        }
        async fn create_volumes_for_execution(
            &self,
            execution_id: ExecutionId,
            tenant_id: TenantId,
            volume_specs: &[VolumeSpec],
            storage_mode: &str,
        ) -> Result<Vec<Volume>> {
            self.inner
                .create_volumes_for_execution(execution_id, tenant_id, volume_specs, storage_mode)
                .await
        }
        async fn persist_external_volume(
            &self,
            volume_id: VolumeId,
            name: String,
            tenant_id: TenantId,
            remote_path: String,
            size_limit_bytes: u64,
            ownership: VolumeOwnership,
        ) -> Result<()> {
            self.inner
                .persist_external_volume(
                    volume_id,
                    name,
                    tenant_id,
                    remote_path,
                    size_limit_bytes,
                    ownership,
                )
                .await
        }
    }

    fn repository_person() -> UserIdentity {
        caller(
            "u-person",
            crate::domain::iam::IdentityKind::ConsumerUser {
                zaru_tier: crate::domain::iam::ZaruTier::Free,
                tenant_id: CoreTenantId::consumer(),
            },
        )
    }

    fn repositories_input() -> ExecutionInput {
        input_with(serde_json::json!({
            "tenant_id": "zaru-consumer",
            "task": "fix the bug",
            "repositories": [{ "binding_id": REPOSITORY_BINDING }],
        }))
    }

    /// AEGIS ADR-141 F2a: a root execution naming its repository by URL
    /// has it resolved to a binding, for its person and their tier, before
    /// the run is prepared; the persisted input keeps the binding.
    #[tokio::test]
    async fn a_root_start_naming_its_repository_by_url_is_resolved_before_it_is_prepared() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("fixer", None, None);
        let agent_repo = Arc::new(InMemoryAgentRepository::new());
        agent_repo
            .save_for_tenant(&tenant_id, &agent)
            .await
            .unwrap();
        let runtime = Arc::new(TestRuntime::default());
        let service = StandardExecutionService::new(
            agent_repo,
            Arc::new(TestVolumeService {
                volumes: HashMap::new(),
            }),
            Arc::new(Supervisor::new(runtime.clone())),
            Arc::new(InMemoryExecutionRepository::new()),
            Arc::new(EventBus::with_default_capacity()),
            Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
        )
        .shared();
        let repositories = RecordingRunRepositories::new(None);
        service.set_repositories(repositories.clone());

        let id = service
            .start_execution(
                agent.id,
                input_with(serde_json::json!({
                    "tenant_id": "zaru-consumer",
                    "task": "fix the bug",
                    "repositories": [{ "url": "https://github.com/100monkeys-ai/aegis-examples.git" }],
                })),
                "test-ctx".to_string(),
                Some(&repository_person()),
            )
            .await
            .unwrap_or_else(|e| panic!("the run naming its repository by URL did not start: {e}"));
        wait_for_spawn(runtime.as_ref()).await;

        assert_eq!(
            *repositories.resolved.lock().unwrap(),
            vec![(
                Some("u-person".to_string()),
                crate::domain::iam::ZaruTier::Free
            )],
            "the URL was not resolved once, for the run's person and tier"
        );
        let execution = service.get_execution_unscoped(id).await.unwrap();
        assert_eq!(
            execution.input.input.get("repositories"),
            Some(&serde_json::json!([{
                "binding_id": REPOSITORY_BINDING,
                "branch": crate::domain::git_repo::default_work_branch(id.0),
            }])),
            "the persisted input does not keep the binding the URL resolved to"
        );
    }

    /// AEGIS ADR-136 G5b, G13a: the run's preparation is one
    /// `RepositoryPrepared` row of its root execution, after its start, with
    /// what the preparation did; taken once.
    #[tokio::test]
    async fn a_runs_preparation_is_one_row_published_after_its_start() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("fixer", None, None);
        let agent_repo = Arc::new(InMemoryAgentRepository::new());
        agent_repo
            .save_for_tenant(&tenant_id, &agent)
            .await
            .unwrap();
        let runtime = Arc::new(TestRuntime::default());
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let mut events = event_bus.subscribe();
        let service = StandardExecutionService::new(
            agent_repo,
            Arc::new(TestVolumeService {
                volumes: HashMap::new(),
            }),
            Arc::new(Supervisor::new(runtime.clone())),
            Arc::new(InMemoryExecutionRepository::new()),
            event_bus,
            Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
        )
        .shared();
        let repositories = RecordingRunRepositories::new(None);
        service.set_repositories(repositories.clone());

        let id = service
            .start_execution(
                agent.id,
                repositories_input(),
                "test-ctx".to_string(),
                Some(&repository_person()),
            )
            .await
            .unwrap_or_else(|e| panic!("the run with a repository did not start: {e}"));
        wait_for_spawn(runtime.as_ref()).await;

        let mut seen = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let crate::infrastructure::event_bus::DomainEvent::Execution(event) = event {
                seen.push(event);
            }
        }
        let started = seen.iter().position(|e| {
            matches!(e, ExecutionEvent::ExecutionStarted { execution_id, .. } if *execution_id == id)
        });
        let prepared: Vec<(usize, &ExecutionEvent)> = seen
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e, ExecutionEvent::RepositoryPrepared { .. }))
            .collect();
        let branch = crate::domain::git_repo::default_work_branch(id.0);
        match (started, prepared.as_slice()) {
            (
                Some(started),
                [(
                    at,
                    ExecutionEvent::RepositoryPrepared {
                        execution_id,
                        agent_id,
                        label,
                        branch: row_branch,
                        created,
                        ..
                    },
                )],
            ) if *at > started
                && *execution_id == id
                && *agent_id == agent.id
                && label == "app"
                && *row_branch == branch
                && *created => {}
            _ => panic!(
                "the run's preparation was not one row after its start: started at {started:?}, rows {prepared:?}"
            ),
        }
    }

    /// G4, G5a: a root execution prepares its run's repositories (its own
    /// id is the run), mounts the tree at `/workspace/<label>` in its
    /// container, keeps the run's default branch in its persisted input,
    /// deletes no volume of the binding, and releases the run when it ends.
    #[tokio::test]
    async fn a_runs_repository_is_mounted_at_workspace_label_and_released_when_it_ends() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("fixer", None, None);
        let agent_repo = Arc::new(InMemoryAgentRepository::new());
        agent_repo
            .save_for_tenant(&tenant_id, &agent)
            .await
            .unwrap();
        let runtime = Arc::new(TestRuntime::default());
        let volumes = Arc::new(DeleteRecordingVolumeService {
            inner: TestVolumeService {
                volumes: HashMap::new(),
            },
            deleted: Mutex::new(Vec::new()),
        });
        let service = StandardExecutionService::new(
            agent_repo,
            volumes.clone(),
            Arc::new(Supervisor::new(runtime.clone())),
            Arc::new(InMemoryExecutionRepository::new()),
            Arc::new(EventBus::with_default_capacity()),
            Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
        )
        .shared();
        let repositories = RecordingRunRepositories::new(None);
        service.set_repositories(repositories.clone());

        let id = service
            .start_execution(
                agent.id,
                repositories_input(),
                "test-ctx".to_string(),
                Some(&repository_person()),
            )
            .await
            .unwrap_or_else(|e| panic!("the run with a repository did not start: {e}"));

        let mut complaints = Vec::new();
        let spawned = wait_for_spawn(runtime.as_ref()).await;
        match spawned
            .volumes
            .iter()
            .find(|m| m.volume_id == repositories.volume)
        {
            Some(mount) => {
                if mount.mount_point != *"/workspace/app"
                    || mount.access_mode != AccessMode::ReadWrite
                    || mount.remote_path != "/aegis/seaweedfs/app/repo"
                {
                    complaints.push(format!(
                        "the repository is not the tree at /workspace/app, read-write: {mount:?}"
                    ));
                }
            }
            None => complaints.push(format!(
                "the container mounts no repository: {:?}",
                spawned.volumes
            )),
        }
        if repositories.prepared.lock().unwrap().as_slice()
            != [(Some("u-person".to_string()), id.0)]
        {
            complaints.push(format!(
                "the run was not prepared once, for its person, as itself: {:?}",
                repositories.prepared.lock().unwrap()
            ));
        }
        let execution = service.get_execution_unscoped(id).await.unwrap();
        let expected = serde_json::json!([{
            "binding_id": REPOSITORY_BINDING,
            "branch": crate::domain::git_repo::default_work_branch(id.0),
        }]);
        if execution.input.input.get("repositories") != Some(&expected) {
            complaints.push(format!(
                "the persisted input does not keep the run's default branch: {:?}",
                execution.input.input.get("repositories")
            ));
        }
        if !repositories.wait_for_release(id.0).await {
            complaints.push("the run's repositories were not released when it ended".to_string());
        }
        if !volumes.deleted.lock().unwrap().is_empty() {
            complaints.push(format!(
                "the run deleted volumes: {:?}",
                volumes.deleted.lock().unwrap()
            ));
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// The record of `id` once it has `Failed`, within 10 seconds: a run's
    /// preparation runs after its start answered.
    async fn failed_record(
        service: &StandardExecutionService,
        tenant_id: &CoreTenantId,
        id: ExecutionId,
    ) -> Execution {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let record = service
                .get_execution_for_tenant(tenant_id, id)
                .await
                .unwrap_or_else(|e| panic!("the execution {id} has no record: {e}"));
            if record.status == ExecutionStatus::Failed {
                return record;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the execution {id} stayed {:?}",
                record.status
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// AEGIS DEC-44 clauses 1 and 3: an agent that names an image, and no
    /// language or version, runs to its end in a container of that image,
    /// with the bootstrap path its manifest gives, or none.
    #[tokio::test]
    async fn an_agent_from_a_custom_image_runs_to_its_end_in_that_image() {
        let tenant_id = CoreTenantId::consumer();
        for bootstrap_path in [None, Some("/opt/agent/bootstrap.py".to_string())] {
            let mut agent = make_agent("custom", None, None);
            agent.manifest.spec.runtime.image = Some("ghcr.io/example/custom:v1".to_string());
            agent.manifest.spec.advanced =
                bootstrap_path
                    .clone()
                    .map(|path| crate::domain::agent::AdvancedConfig {
                        warm_pool_size: 0,
                        startup_script: None,
                        health_check: None,
                        bootstrap_path: Some(path),
                    });
            assert_eq!(
                agent.manifest.spec.runtime.runtime_type(),
                crate::domain::agent::RuntimeType::Custom
            );
            let (service, runtime, _execution_repo, _event_bus) =
                refusal_service(&tenant_id, &[&agent], &[]).await;
            let service = service.shared();

            let id = service
                .start_execution(
                    agent.id,
                    input_with(serde_json::json!({
                        "tenant_id": "zaru-consumer",
                        "task": "say hello",
                    })),
                    "test-ctx".to_string(),
                    Some(&repository_person()),
                )
                .await
                .unwrap_or_else(|e| panic!("the agent did not start: {e}"));
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
            let record = loop {
                let record = service
                    .get_execution_for_tenant(&tenant_id, id)
                    .await
                    .unwrap_or_else(|e| panic!("the execution {id} has no record: {e}"));
                if record.is_completed() {
                    break record;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the execution {id} stayed {:?}",
                    record.status
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            };

            assert_eq!(
                record.status,
                ExecutionStatus::Completed,
                "{:?}",
                record.error
            );
            let spawned: Vec<(String, Option<String>)> = runtime
                .spawned
                .lock()
                .unwrap()
                .iter()
                .map(|config| (config.image.clone(), config.bootstrap_path.clone()))
                .collect();
            assert_eq!(
                spawned,
                [("ghcr.io/example/custom:v1".to_string(), bootstrap_path)]
            );
        }
    }

    /// An agent's image is named in full, as a step's is, and under no path
    /// kept for another workspace; one named otherwise starts no container.
    #[tokio::test]
    async fn an_agent_whose_image_is_not_named_in_full_starts_no_container() {
        crate::domain::step_image::tests::hold_this_process();
        let tenant_id = CoreTenantId::consumer();
        for image in [
            "registry.kept.test/base/app:1",
            "oci:/srv/app",
            "docker://example/custom:v1",
            "localhost/aegis-run/8c4e7f3a-1d2b-4c5e-9f6a-7b8c9d0e1f2a/app",
        ] {
            let mut agent = make_agent("custom", None, None);
            agent.manifest.spec.runtime.image = Some(image.to_string());
            let (service, runtime, _execution_repo, _event_bus) =
                refusal_service(&tenant_id, &[&agent], &[]).await;
            let service = service.shared();
            let started = service
                .start_execution(
                    agent.id,
                    input_with(serde_json::json!({
                        "tenant_id": "zaru-consumer",
                        "task": "say hello",
                    })),
                    "test-ctx".to_string(),
                    Some(&repository_person()),
                )
                .await;
            // The start answers before the image is read, or with its refusal.
            let sentence = match started {
                Ok(id) => failed_record(&service, &tenant_id, id)
                    .await
                    .error
                    .unwrap_or_default(),
                Err(e) => format!("{e:#}"),
            };
            assert!(sentence.contains("image "), "{image}: {sentence}");
            assert!(runtime.spawned.lock().unwrap().is_empty(), "{image}");
        }
    }

    /// G4: a run whose start fails after its repositories were prepared
    /// releases them (here, no image can be resolved for the agent), and
    /// the run is `Failed`.
    #[tokio::test]
    async fn the_hold_is_released_when_the_run_fails() {
        let tenant_id = CoreTenantId::consumer();
        let mut agent = make_agent("fixer", None, None);
        agent.manifest.spec.runtime.image = None;
        agent.manifest.spec.runtime.language = Some("python".to_string());
        agent.manifest.spec.runtime.version = Some("3.11".to_string());
        let (service, runtime, _execution_repo, _event_bus) =
            refusal_service(&tenant_id, &[&agent], &[]).await;
        let service = service.shared();
        let repositories = RecordingRunRepositories::new(None);
        service.set_repositories(repositories.clone());

        let id = service
            .start_execution(
                agent.id,
                repositories_input(),
                "test-ctx".to_string(),
                Some(&repository_person()),
            )
            .await
            .unwrap_or_else(|e| panic!("the start did not answer its execution: {e}"));
        failed_record(&service, &tenant_id, id).await;

        let prepared: Vec<uuid::Uuid> = repositories
            .prepared
            .lock()
            .unwrap()
            .iter()
            .map(|(_, run)| *run)
            .collect();
        assert_eq!(prepared.len(), 1, "the run was not prepared: {prepared:?}");
        assert!(
            repositories.released.lock().unwrap().contains(&prepared[0]),
            "the failed run's repositories were not released"
        );
        assert_eq!(runtime.spawned.lock().unwrap().len(), 0);
    }

    /// A run whose repositories are refused after its start answered started
    /// nothing, so its tenant's charge and its person's are given back.
    #[tokio::test]
    async fn a_run_whose_preparation_fails_costs_nothing() {
        use crate::domain::rate_limit::test_support::{Tally, TenAMinute};
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("fixer", None, None);
        let (service, _runtime, _execution_repo, _event_bus) =
            refusal_service(&tenant_id, &[&agent], &[]).await;
        let tally = Arc::new(Tally::default());
        let service = service
            .with_rate_limiting(tally.clone(), Arc::new(TenAMinute))
            .shared();
        service.set_repositories(RecordingRunRepositories::new(Some("not one of yours")));

        let id = service
            .start_execution(
                agent.id,
                repositories_input(),
                "test-ctx".to_string(),
                Some(&repository_person()),
            )
            .await
            .unwrap_or_else(|e| panic!("the start did not answer its execution: {e}"));
        failed_record(&service, &tenant_id, id).await;

        // The record is saved as failed just before the charges are returned.
        for _ in 0..100 {
            if tally.counts() == (2, 2) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("made and given back: {:?}", tally.counts());
    }

    /// G3: a refusal of the run's repositories, met after the start
    /// answered, fails the run in the refusal's own words: its record
    /// `Failed` with the sentence, `ExecutionFailed` published with it, and
    /// nothing spawned.
    #[tokio::test]
    async fn a_refused_repository_fails_the_run_in_its_words_and_nothing_spawns() {
        const SENTENCE: &str = "repository '7d1c2b3a' is not one of yours";
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("fixer", None, None);
        let (service, runtime, _execution_repo, event_bus) =
            refusal_service(&tenant_id, &[&agent], &[]).await;
        let service = service.shared();
        service.set_repositories(RecordingRunRepositories::new(Some(SENTENCE)));
        let mut events = event_bus.subscribe();

        let id = service
            .start_execution(
                agent.id,
                repositories_input(),
                "test-ctx".to_string(),
                Some(&repository_person()),
            )
            .await
            .unwrap_or_else(|e| panic!("the start did not answer its execution: {e}"));
        let record = failed_record(&service, &tenant_id, id).await;

        assert_eq!(record.error.as_deref(), Some(SENTENCE));
        let mut failed_with = None;
        while let Ok(event) = events.try_recv() {
            if let crate::infrastructure::event_bus::DomainEvent::Execution(
                ExecutionEvent::ExecutionFailed {
                    execution_id,
                    reason,
                    ..
                },
            ) = event
            {
                if execution_id == id {
                    failed_with = Some(reason);
                }
            }
        }
        assert_eq!(
            failed_with.as_deref(),
            Some(SENTENCE),
            "ExecutionFailed was not published with the sentence"
        );
        assert_eq!(
            runtime.spawned.lock().unwrap().len(),
            0,
            "a container was spawned"
        );
    }

    /// G3: a reserved `repositories` of any other shape is refused at both
    /// starts with the sentence.
    #[tokio::test]
    async fn a_malformed_repositories_is_refused_at_both_starts() {
        const REFUSAL: &str = "Execution refused: 'repositories' must be a list of objects naming a binding_id or a url and, optionally, a ref, a branch and, for a url, a history of \"full\"";
        let tenant = CoreTenantId::consumer();
        let parent_agent = make_agent("parent-worker", None, None);
        let child_agent = make_agent("fixer", None, None);
        let parent_execution = make_parent_execution_with_tenant(parent_agent.id, "zaru-consumer");
        let (service, _execution_repo) =
            build_child_spawn_service(&tenant, &parent_agent, &child_agent, &parent_execution)
                .await;
        service.set_repositories(RecordingRunRepositories::new(None));
        let malformed = serde_json::json!({ "tenant_id": "zaru-consumer", "task": "fix", "repositories": "app" });

        let mut complaints = Vec::new();
        match service
            .start_execution(
                child_agent.id,
                input_with(malformed.clone()),
                "test-ctx".to_string(),
                Some(&repository_person()),
            )
            .await
        {
            Err(e) if e.to_string() == REFUSAL => {}
            other => complaints.push(format!("the root start answered {other:?}")),
        }
        match service
            .start_child_execution(child_agent.id, input_with(malformed), parent_execution.id)
            .await
        {
            Err(e) if e.to_string() == REFUSAL => {}
            other => complaints.push(format!("the child start answered {other:?}")),
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// Carbon Forge ADR-0217 D2.4, Update of 2026-12-22: save the workflow
    /// execution of a proposed run whose input names a person's profile,
    /// connections, repositories and conversation.
    async fn save_proposed_workflow_execution(
        workflows: &crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository,
        tenant_id: &CoreTenantId,
        workflow_execution_id: uuid::Uuid,
    ) {
        let now = Utc::now();
        crate::domain::repository::WorkflowExecutionRepository::save_for_tenant(
            workflows,
            tenant_id,
            &crate::domain::workflow::WorkflowExecution {
                key_scopes: None,
                workload_initiator: None,
                seal_attestation: None,
                id: crate::domain::execution::ExecutionId(workflow_execution_id),
                workflow_id: crate::domain::workflow::WorkflowId::new(),
                tenant_id: tenant_id.clone(),
                status: crate::domain::execution::ExecutionStatus::Running,
                current_state: crate::domain::workflow::StateName::new("START").unwrap(),
                blackboard: crate::domain::workflow::Blackboard::new(),
                input: serde_json::json!({
                    "topic": "units",
                    "carbon_pipeline": { "proposed": true },
                    "profile": uuid::Uuid::new_v4().to_string(),
                    "contexts": { "nuclear-notes": CONTEXT_BINDING },
                    "repositories": [],
                    "conversation_id": RUN_CONVERSATION
                }),
                state_outputs: HashMap::new(),
                final_output: None,
                started_at: now,
                last_transition_at: now,
                initiating_user_sub: Some("u-starter".to_string()),
                initiating_identity_kind: None,
                security_context_name: "aegis-system-operator".to_string(),
                parent_execution_id: None,
                running_states: Vec::new(),
                edge_id: None,
            },
        )
        .await
        .unwrap();
    }

    /// Carbon Forge ADR-0217 D2.4, Update of 2026-12-22: an agent state of
    /// a proposed run takes none of its workflow execution's profile,
    /// connections, repositories or conversation.
    #[tokio::test]
    async fn an_agent_state_of_a_proposed_run_takes_no_profile_and_no_connections() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("state-worker", None, None);
        let workflow_execution_id = uuid::Uuid::new_v4();
        let workflows = Arc::new(
            crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new(),
        );
        save_proposed_workflow_execution(workflows.as_ref(), &tenant_id, workflow_execution_id)
            .await;
        let (service, _runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let service = service.with_workflow_executions(workflows);

        let id = service
            .start_execution(
                agent.id,
                workflow_step_input(VolumeId::new(), workflow_execution_id),
                "test-ctx".to_string(),
                Some(&temporal_worker()),
            )
            .await
            .unwrap_or_else(|e| panic!("the state of a proposed run did not start: {e}"));
        let execution = service.get_execution_unscoped(id).await.unwrap();
        for key in crate::domain::proposed_run::PERSON_INPUT_KEYS {
            assert!(
                execution.input.input.get(*key).is_none(),
                "the state of a proposed run took its workflow's {key}: {}",
                execution.input.input
            );
        }
    }

    /// Update of 2026-12-22: an agent state of a proposed run whose agent's
    /// definition names a profile is refused before it starts.
    #[tokio::test]
    async fn an_agent_state_of_a_proposed_run_whose_agent_names_a_profile_is_refused() {
        let tenant_id = CoreTenantId::consumer();
        let mut agent = make_agent("state-worker", None, None);
        agent.manifest.spec.profile = Some(uuid::Uuid::new_v4());
        let workflow_execution_id = uuid::Uuid::new_v4();
        let workflows = Arc::new(
            crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new(),
        );
        save_proposed_workflow_execution(workflows.as_ref(), &tenant_id, workflow_execution_id)
            .await;
        let (service, _runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let service = service.with_workflow_executions(workflows);

        match service
            .start_execution(
                agent.id,
                workflow_step_input(VolumeId::new(), workflow_execution_id),
                "test-ctx".to_string(),
                Some(&temporal_worker()),
            )
            .await
        {
            Ok(_) => panic!("the state of a proposed run started on its agent's profile"),
            Err(e) => assert!(
                e.to_string().contains("proposed run"),
                "refused for another reason: {e}"
            ),
        }
    }

    /// Start, as the worker does, an agent state on a persistent volume of
    /// "u-starter", who started its workflow execution: a proposed run, or
    /// one of the trunk. The volume is on record, or not.
    async fn start_a_state_on_a_kept_volume(
        proposed: bool,
        on_record: bool,
    ) -> (
        Result<ExecutionId>,
        VolumeId,
        Arc<TestRuntime>,
        Arc<NfsGatewayService>,
    ) {
        let tenant_id = CoreTenantId::consumer();
        let (workflows, workflow_execution_id) = if proposed {
            let id = uuid::Uuid::new_v4();
            let workflows = Arc::new(
                crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new(),
            );
            save_proposed_workflow_execution(workflows.as_ref(), &tenant_id, id).await;
            (workflows, id)
        } else {
            workflow_started_by(&tenant_id, Some("u-starter")).await
        };
        start_a_state_of_a_run(workflows, workflow_execution_id, on_record).await
    }

    /// Start, as the worker does, an agent state of the workflow execution
    /// `workflow_execution_id` on a persistent volume of "u-starter", which
    /// is on record, or not.
    async fn start_a_state_of_a_run(
        workflows: Arc<crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository>,
        workflow_execution_id: uuid::Uuid,
        on_record: bool,
    ) -> (
        Result<ExecutionId>,
        VolumeId,
        Arc<TestRuntime>,
        Arc<NfsGatewayService>,
    ) {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("state-worker", None, None);
        let mut kept = Volume::new(
            "workspace".to_string(),
            tenant_id.clone(),
            StorageClass::persistent(),
            VolumeBackend::SeaweedFS {
                filer_endpoint: FilerEndpoint::new("http://localhost:8888").unwrap(),
                remote_path: "/aegis/volumes/zaru-consumer/kept".to_string(),
            },
            1024 * 1024,
            VolumeOwnership::persistent("u-starter"),
        )
        .unwrap();
        // The same id each time, so that two refusals can be compared.
        kept.id = VolumeId(uuid::Uuid::from_u128(0x2026_1230));
        let volumes = if on_record {
            HashMap::from([(kept.id, kept.clone())])
        } else {
            HashMap::new()
        };
        let (service, runtime, gw) =
            workspace_mount_service(&tenant_id, &[&agent], volumes, &[]).await;
        let service = service.with_workflow_executions(workflows);
        let input = ExecutionInput {
            intent: Some("write the code".to_string()),
            input: serde_json::json!({ "tenant_id": "zaru-consumer" }),
            workspace_volume_id: Some(kept.id),
            workspace_volume_mount_path: Some(PathBuf::from("/workspace")),
            workspace_remote_path: None,
            workflow_execution_id: Some(workflow_execution_id),
            attachments: Vec::new(),
        };
        let started = service
            .start_execution(
                agent.id,
                input,
                "test-ctx".to_string(),
                Some(&temporal_worker()),
            )
            .await;
        (started, kept.id, runtime, gw)
    }

    /// Carbon Forge ADR-0217 D2.4, Update of 2026-12-30: an agent state of a
    /// proposed run mounts no persistent volume, whether it is on record or
    /// not; nothing is registered with the gateway or spawned.
    #[tokio::test]
    async fn an_agent_state_of_a_proposed_run_mounts_no_persistent_volume() {
        let mut answers = Vec::new();
        for on_record in [true, false] {
            let (started, volume, runtime, gw) =
                start_a_state_on_a_kept_volume(true, on_record).await;
            let refused = started
                .expect_err("a proposed run's state started on a persistent volume")
                .to_string();
            assert!(refused.contains("no persistent volume"), "{refused}");
            answers.push(refused);
            assert!(
                gw.volume_registry().lookup(volume).is_none(),
                "the volume was registered with the gateway"
            );
            assert!(
                runtime.spawned.lock().unwrap().is_empty(),
                "an agent container was spawned"
            );
        }
        assert_eq!(answers[0], answers[1]);
    }

    /// The same state in a run of the trunk has its starter's volume at
    /// `/workspace`.
    #[tokio::test]
    async fn an_agent_state_of_a_trunks_run_mounts_its_starters_volume() {
        let (started, volume, runtime, _gw) = start_a_state_on_a_kept_volume(false, true).await;
        started.expect("a trunk's run starts on its starter's volume");
        let spawned = wait_for_spawn(runtime.as_ref()).await;
        assert_eq!(spawned.volumes.len(), 1, "volumes: {:?}", spawned.volumes);
        assert_eq!(spawned.volumes[0].volume_id, volume);
        assert_eq!(spawned.volumes[0].mount_point, PathBuf::from("/workspace"));
    }

    /// The same holds for a run that only its workload's token marks: a run
    /// of a lane's own pipeline file, and a shadow run (ADR-0229 D1.3).
    #[tokio::test]
    async fn an_agent_state_of_a_run_its_token_marks_mounts_no_persistent_volume() {
        let tenant_id = CoreTenantId::consumer();
        for src in [
            serde_json::json!({
                "iss": crate::domain::workload_identity::CARBON_FORGE_ISSUER,
                "sub": "carbon-forge:instance:i:workspace:w:tree:t:pipeline:ci",
                "run_on": "lane",
                "pipeline_from": "lane",
            }),
            serde_json::json!({ "deploy_environment": false }),
        ] {
            let (mut initiator, _) = a_workload(&tenant_id);
            initiator.src = src.clone();
            let (workflows, workflow_execution_id) =
                workflow_started_by(&tenant_id, Some("u-starter")).await;
            let mut run =
                crate::domain::repository::WorkflowExecutionRepository::find_by_id_for_tenant(
                    workflows.as_ref(),
                    &tenant_id,
                    crate::domain::execution::ExecutionId(workflow_execution_id),
                )
                .await
                .unwrap()
                .unwrap();
            run.workload_initiator = Some(initiator);
            crate::domain::repository::WorkflowExecutionRepository::save_for_tenant(
                workflows.as_ref(),
                &tenant_id,
                &run,
            )
            .await
            .unwrap();

            let (started, volume, runtime, gw) =
                start_a_state_of_a_run(workflows, workflow_execution_id, true).await;
            let refused = match started {
                Ok(_) => panic!("a state of the run {src} started on a persistent volume"),
                Err(e) => e.to_string(),
            };
            assert!(refused.contains("no persistent volume"), "{src}: {refused}");
            assert!(
                gw.volume_registry().lookup(volume).is_none(),
                "{src}: the volume was registered with the gateway"
            );
            assert!(
                runtime.spawned.lock().unwrap().is_empty(),
                "{src}: an agent container was spawned"
            );
        }
    }

    /// An agent that runs commands and declares a persistent volume under
    /// `/workspace`.
    fn agent_with_a_volume(name: &str) -> Agent {
        let mut agent = make_agent(name, None, Some("/workspace/data"));
        agent.manifest.spec.tools = vec!["cmd.run".to_string()];
        agent
    }

    /// Update of 2026-12-30: an agent whose definition declares a persistent
    /// volume is not started in a proposed run, as a state of it or as an
    /// agent that one of its agents started.
    #[tokio::test]
    async fn an_agent_declaring_a_persistent_volume_is_refused_in_a_proposed_run() {
        let tenant_id = CoreTenantId::consumer();
        let agent = agent_with_a_volume("state-worker");
        let workflow_execution_id = uuid::Uuid::new_v4();
        let workflows = Arc::new(
            crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new(),
        );
        save_proposed_workflow_execution(workflows.as_ref(), &tenant_id, workflow_execution_id)
            .await;
        let (service, runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let service = service.with_workflow_executions(workflows);

        let state = workflow_step_input(VolumeId::new(), workflow_execution_id);
        let mut started_by_its_agent = input_with(serde_json::json!({
            "tenant_id": "zaru-consumer",
            "task": "read",
        }));
        started_by_its_agent.input[crate::domain::execution::STARTED_FROM_INPUT_KEY] =
            serde_json::json!({ "as": "proposed", "run": workflow_execution_id.to_string() });
        for (what, input) in [
            ("a state", state),
            ("an agent's agent", started_by_its_agent),
        ] {
            let refused = match service
                .start_execution(
                    agent.id,
                    input,
                    "test-ctx".to_string(),
                    Some(&temporal_worker()),
                )
                .await
            {
                Ok(_) => panic!("{what} of a proposed run started with a persistent volume"),
                Err(e) => e.to_string(),
            };
            assert!(
                refused.contains("no persistent volume"),
                "{what}: {refused}"
            );
            assert!(refused.contains("state-worker"), "{what}: {refused}");
        }
        assert!(
            runtime.spawned.lock().unwrap().is_empty(),
            "an agent container was spawned"
        );
    }

    /// Update of 2026-12-30: nor is one started there as a child.
    #[tokio::test]
    async fn a_child_declaring_a_persistent_volume_is_refused_in_a_proposed_run() {
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let parent_agent = make_agent("parent-worker", None, None);
        let child_agent = agent_with_a_volume("child-worker");
        let workflow_execution_id = uuid::Uuid::new_v4();
        let workflows = Arc::new(
            crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new(),
        );
        save_proposed_workflow_execution(workflows.as_ref(), &tenant, workflow_execution_id).await;
        let mut parent_execution = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");
        parent_execution.input.workflow_execution_id = Some(workflow_execution_id);
        let (service, _execution_repo) =
            build_child_spawn_service(&tenant, &parent_agent, &child_agent, &parent_execution)
                .await;
        let service = service.with_workflow_executions(workflows);

        let refused = match service
            .start_child_execution(
                child_agent.id,
                input_with(serde_json::json!({ "task": "read" })),
                parent_execution.id,
            )
            .await
        {
            Ok(_) => panic!("the child in a proposed run started with a persistent volume"),
            Err(e) => e.to_string(),
        };
        assert!(refused.contains("no persistent volume"), "{refused}");
        assert!(refused.contains("child-worker"), "{refused}");
    }

    /// Update of 2026-12-30: nor below a child, however far up the run is
    /// named: by the first agent's own input, or by the workflow execution it
    /// is in. The records are as the database answers them, each naming only
    /// its parent.
    #[tokio::test]
    async fn a_childs_child_declaring_a_persistent_volume_is_refused_in_a_proposed_run() {
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let run = uuid::Uuid::new_v4();
        for by_its_input in [true, false] {
            let first_agent = make_agent("first-worker", None, None);
            let parent_agent = make_agent("parent-worker", None, None);
            let child_agent = agent_with_a_volume("child-worker");
            let workflows = Arc::new(
                crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new(),
            );
            save_proposed_workflow_execution(workflows.as_ref(), &tenant, run).await;
            let mut first = make_parent_execution_with_tenant(first_agent.id, "u-abc123");
            if by_its_input {
                first.input.input[crate::domain::execution::STARTED_FROM_INPUT_KEY] =
                    serde_json::json!({ "as": "proposed", "run": run.to_string() });
            } else {
                first.input.workflow_execution_id = Some(run);
            }
            let mut parent = Execution::new_child(
                parent_agent.id,
                input_with(serde_json::json!({ "tenant_id": "u-abc123", "task": "read" })),
                1,
                &first,
            )
            .unwrap();
            parent.hierarchy.path = vec![parent.id];
            let (service, executions) =
                build_child_spawn_service(&tenant, &parent_agent, &child_agent, &parent).await;
            executions.save_for_tenant(&tenant, &first).await.unwrap();
            let service = service.with_workflow_executions(workflows);

            let refused = match service
                .start_child_execution(
                    child_agent.id,
                    input_with(serde_json::json!({ "task": "read" })),
                    parent.id,
                )
                .await
            {
                Ok(_) => panic!("by its input {by_its_input}: a child's child was started"),
                Err(e) => e.to_string(),
            };
            assert!(
                refused.contains("no persistent volume"),
                "by its input {by_its_input}: {refused}"
            );
            assert!(refused.contains("child-worker"), "{refused}");
        }
    }

    /// Update of 2026-12-30: an agent that declares a persistent volume needs
    /// its run on record: a state, a child, and a child whose parent's parent
    /// has no record.
    #[tokio::test]
    async fn an_agent_declaring_a_persistent_volume_needs_its_run_on_record() {
        let no_runs = || {
            Arc::new(
                crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new(),
            )
        };
        let tenant_id = CoreTenantId::consumer();
        let agent = agent_with_a_volume("state-worker");
        let (service, runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let service = service.with_workflow_executions(no_runs());
        let refused = match service
            .start_execution(
                agent.id,
                workflow_step_input(VolumeId::new(), uuid::Uuid::new_v4()),
                "test-ctx".to_string(),
                Some(&temporal_worker()),
            )
            .await
        {
            Ok(_) => panic!("a state of a run with no record was started"),
            Err(e) => e.to_string(),
        };
        assert!(refused.contains("has no record"), "{refused}");
        assert!(
            runtime.spawned.lock().unwrap().is_empty(),
            "an agent container was spawned"
        );

        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let parent_agent = make_agent("parent-worker", None, None);
        let child_agent = agent_with_a_volume("child-worker");
        let mut in_a_run = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");
        in_a_run.input.workflow_execution_id = Some(uuid::Uuid::new_v4());
        let unrecorded = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");
        let below_it = Execution::new_child(
            parent_agent.id,
            input_with(serde_json::json!({ "tenant_id": "u-abc123", "task": "read" })),
            1,
            &unrecorded,
        )
        .unwrap();
        for (what, parent) in [
            ("a parent in a run with no record", in_a_run),
            ("a parent whose parent has no record", below_it),
        ] {
            let (service, _executions) =
                build_child_spawn_service(&tenant, &parent_agent, &child_agent, &parent).await;
            let service = service.with_workflow_executions(no_runs());
            let refused = match service
                .start_child_execution(
                    child_agent.id,
                    input_with(serde_json::json!({ "task": "read" })),
                    parent.id,
                )
                .await
            {
                Ok(_) => panic!("the child of {what} was started"),
                Err(e) => e.to_string(),
            };
            assert!(refused.contains("has no record"), "{what}: {refused}");
        }
    }

    /// Update of 2026-12-22: a child in a proposed run takes none of its
    /// parent's connections.
    #[tokio::test]
    async fn a_child_in_a_proposed_run_takes_no_connections_from_its_parent() {
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let parent_agent = make_agent("parent-worker", None, None);
        let child_agent = make_agent("child-worker", None, None);
        let workflow_execution_id = uuid::Uuid::new_v4();
        let workflows = Arc::new(
            crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new(),
        );
        save_proposed_workflow_execution(workflows.as_ref(), &tenant, workflow_execution_id).await;
        let mut parent_execution = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");
        parent_execution.input.workflow_execution_id = Some(workflow_execution_id);
        parent_execution.input.input["contexts"] =
            serde_json::json!({ "nuclear-notes": CONTEXT_BINDING });
        let (service, execution_repo) =
            build_child_spawn_service(&tenant, &parent_agent, &child_agent, &parent_execution)
                .await;
        let service = service.with_workflow_executions(workflows);

        let child_id = service
            .start_child_execution(
                child_agent.id,
                input_with(serde_json::json!({ "task": "read" })),
                parent_execution.id,
            )
            .await
            .unwrap_or_else(|e| panic!("the child in a proposed run did not start: {e}"));
        let child = execution_repo
            .find_by_id_for_tenant(&tenant, child_id)
            .await
            .unwrap()
            .expect("the child was persisted");
        assert!(
            child.input.input.get("contexts").is_none(),
            "the child in a proposed run took its parent's contexts: {}",
            child.input.input
        );
    }

    /// Update of 2026-12-22: a child in a proposed run whose agent's
    /// definition names a profile is refused before it starts.
    #[tokio::test]
    async fn a_child_in_a_proposed_run_whose_agent_names_a_profile_is_refused() {
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let parent_agent = make_agent("parent-worker", None, None);
        let mut child_agent = make_agent("child-worker", None, None);
        child_agent.manifest.spec.profile = Some(uuid::Uuid::new_v4());
        let workflow_execution_id = uuid::Uuid::new_v4();
        let workflows = Arc::new(
            crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new(),
        );
        save_proposed_workflow_execution(workflows.as_ref(), &tenant, workflow_execution_id).await;
        let mut parent_execution = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");
        parent_execution.input.workflow_execution_id = Some(workflow_execution_id);
        let (service, _execution_repo) =
            build_child_spawn_service(&tenant, &parent_agent, &child_agent, &parent_execution)
                .await;
        let service = service.with_workflow_executions(workflows);

        match service
            .start_child_execution(
                child_agent.id,
                input_with(serde_json::json!({ "task": "read" })),
                parent_execution.id,
            )
            .await
        {
            Ok(_) => panic!("the child in a proposed run started on its agent's profile"),
            Err(e) => assert!(
                e.to_string().contains("proposed run"),
                "refused for another reason: {e}"
            ),
        }
    }

    /// A child of `above` as the database answers it: its record names its
    /// parent, and its path only itself.
    fn stored_child(agent_id: AgentId, above: &Execution) -> Execution {
        let mut child = Execution::new_child(
            agent_id,
            input_with(serde_json::json!({ "tenant_id": "u-abc123", "task": "read" })),
            1,
            above,
        )
        .unwrap();
        child.hierarchy.path = vec![child.id];
        child.hierarchy.depth = 1;
        child
    }

    /// AEGIS ADR-136 G4a: an execution is in the run of the topmost execution
    /// above it, however far up that is. One above it that has no record is an
    /// error.
    #[tokio::test]
    async fn an_execution_is_in_the_run_of_the_topmost_one_above_it() {
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let agent = make_agent("worker", None, None);
        let run = uuid::Uuid::new_v4();
        for in_a_run in [true, false] {
            let mut first = make_parent_execution_with_tenant(agent.id, "u-abc123");
            first.input.workflow_execution_id = in_a_run.then_some(run);
            let second = stored_child(agent.id, &first);
            let third = stored_child(agent.id, &second);
            let (service, executions) =
                build_child_spawn_service(&tenant, &agent, &agent, &first).await;
            executions.save_for_tenant(&tenant, &second).await.unwrap();
            executions.save_for_tenant(&tenant, &third).await.unwrap();
            let expected = if in_a_run { run } else { first.id.0 };
            for (which, execution) in [("first", &first), ("second", &second), ("third", &third)] {
                assert_eq!(
                    service.run_of(execution).await.unwrap(),
                    expected,
                    "in a workflow's run {in_a_run}: the {which} execution"
                );
            }
        }

        let unrecorded = make_parent_execution_with_tenant(agent.id, "u-abc123");
        let second = stored_child(agent.id, &unrecorded);
        let third = stored_child(agent.id, &second);
        let (service, executions) =
            build_child_spawn_service(&tenant, &agent, &agent, &second).await;
        executions.save_for_tenant(&tenant, &third).await.unwrap();
        for (which, execution) in [("second", &second), ("third", &third)] {
            let error = match service.run_of(execution).await {
                Ok(run) => panic!("the {which} execution is said to be in the run {run}"),
                Err(e) => e.to_string(),
            };
            assert!(error.contains("has no record"), "the {which}: {error}");
        }
    }

    /// Carbon Forge ADR-0217 D2.4, Update of 2026-12-22: an agent started
    /// below a child in a proposed run is given no connections.
    #[tokio::test]
    async fn a_childs_child_in_a_proposed_run_is_given_no_connections() {
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let parent_agent = make_agent("parent-worker", None, None);
        let child_agent = make_agent("child-worker", None, None);
        let run = uuid::Uuid::new_v4();
        let workflows = Arc::new(
            crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new(),
        );
        save_proposed_workflow_execution(workflows.as_ref(), &tenant, run).await;
        let mut first = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");
        first.input.workflow_execution_id = Some(run);
        let parent = stored_child(parent_agent.id, &first);
        let (service, executions) =
            build_child_spawn_service(&tenant, &parent_agent, &child_agent, &parent).await;
        executions.save_for_tenant(&tenant, &first).await.unwrap();
        let service = service.with_workflow_executions(workflows);

        let refused = match service
            .start_child_execution(
                child_agent.id,
                input_with(serde_json::json!({
                    "task": "read",
                    "contexts": { "nuclear-notes": CONTEXT_BINDING },
                })),
                parent.id,
            )
            .await
        {
            Ok(_) => panic!("a child's child in a proposed run started with a connection"),
            Err(e) => e.to_string(),
        };
        assert!(refused.contains("proposed run"), "{refused}");
        assert!(refused.contains("child-worker"), "{refused}");
    }

    /// What an agent can be given of its person, each as an input that names
    /// it, or as a profile in the agent's definition.
    fn things_of_a_person(tenant: &str) -> Vec<(&'static str, Agent, ExecutionInput)> {
        let agent = || make_agent("child-worker", None, None);
        let plain = || input_with(serde_json::json!({ "tenant_id": tenant, "task": "read" }));
        let mut on_a_profile = agent();
        on_a_profile.manifest.spec.profile = Some(uuid::Uuid::new_v4());
        let mut connected = plain();
        connected.input["contexts"] = serde_json::json!({ "nuclear-notes": CONTEXT_BINDING });
        let mut with_a_repository = plain();
        with_a_repository.input["repositories"] =
            serde_json::json!([{ "binding_id": REPOSITORY_BINDING, "branch": "fix/the-bug" }]);
        let mut with_a_file = plain();
        with_a_file.attachments = vec![crate::domain::execution::AttachmentRef {
            volume_id: VolumeId::new(),
            path: "/notes.txt".to_string(),
            name: "notes.txt".to_string(),
            mime_type: "text/plain".to_string(),
            size: 5,
            sha256: None,
        }];
        vec![
            ("a profile", on_a_profile, plain()),
            ("contexts", agent(), connected),
            ("repositories", agent(), with_a_repository),
            ("attachments", agent(), with_a_file),
        ]
    }

    /// Carbon Forge ADR-0217 D2.4 and ADR-0229 D1.3: an agent that an agent of
    /// a proposed or a shadow run started, which is in no workflow execution
    /// itself, is given nothing of its person: no profile, no connections, no
    /// repositories and no attachments. Nothing is prepared or spawned.
    #[tokio::test]
    async fn an_agent_started_from_a_proposed_or_a_shadow_run_is_given_nothing_of_its_person() {
        let tenant_id = CoreTenantId::consumer();
        let mut wrong = Vec::new();
        for held_as in ["proposed", "shadow"] {
            for (thing, agent, mut input) in things_of_a_person("zaru-consumer") {
                input.input[crate::domain::execution::STARTED_FROM_INPUT_KEY] =
                    serde_json::json!({ "as": held_as });
                let (service, runtime, _gw) =
                    workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
                let repositories = RecordingRunRepositories::new(None);
                service.set_repositories(repositories.clone());
                let said = match service
                    .start_execution(
                        agent.id,
                        input,
                        "test-ctx".to_string(),
                        Some(&repository_person()),
                    )
                    .await
                {
                    Ok(_) => "started".to_string(),
                    Err(e) => e.to_string(),
                };
                let prepared = repositories.prepared.lock().unwrap().len();
                let spawned = runtime.spawned.lock().unwrap().len();
                if !said.contains(&format!("a {held_as} run's agent"))
                    || !said.contains(thing)
                    || (prepared, spawned) != (0, 0)
                {
                    wrong.push(format!(
                        "{held_as}, {thing}: {said} ({prepared} prepared, {spawned} spawned)"
                    ));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// Nor is a child below it, or below an agent of the run itself, whatever
    /// says how the run is held: the first agent's own input, the run's input
    /// or only the run's token. The records are as the database answers them,
    /// each naming only its parent.
    #[tokio::test]
    async fn a_childs_child_of_a_proposed_or_a_shadow_run_is_given_nothing_of_its_person() {
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let run = uuid::Uuid::new_v4();
        let mut wrong = Vec::new();
        for (by, held_as) in [
            ("its first agent's input", "proposed"),
            ("its input", "proposed"),
            ("its token", "shadow"),
        ] {
            for (thing, child_agent, input) in things_of_a_person("u-abc123") {
                let workflows = Arc::new(
                    crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new(),
                );
                save_proposed_workflow_execution(workflows.as_ref(), &tenant, run).await;
                if by == "its token" {
                    mark_only_by_its_token(workflows.as_ref(), &tenant, run).await;
                }
                let parent_agent = make_agent("parent-worker", None, None);
                let mut first = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");
                if by == "its first agent's input" {
                    first.input.input[crate::domain::execution::STARTED_FROM_INPUT_KEY] =
                        serde_json::json!({ "as": held_as, "run": run.to_string() });
                } else {
                    first.input.workflow_execution_id = Some(run);
                }
                let parent = stored_child(parent_agent.id, &first);
                let (service, executions) =
                    build_child_spawn_service(&tenant, &parent_agent, &child_agent, &parent).await;
                executions.save_for_tenant(&tenant, &first).await.unwrap();
                let service = service.with_workflow_executions(workflows);
                let repositories = RecordingRunRepositories::new(None);
                service.set_repositories(repositories.clone());
                let said = match service
                    .start_child_execution(child_agent.id, input, parent.id)
                    .await
                {
                    Ok(_) => "started".to_string(),
                    Err(e) => e.to_string(),
                };
                let mounted = repositories.mounted.lock().unwrap().len();
                if !said.contains(&format!("a {held_as} run's agent"))
                    || !said.contains(thing)
                    || mounted != 0
                {
                    wrong.push(format!("by {by}, {thing}: {said} ({mounted} mounted)"));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// Make the workflow execution `run` one that its input does not mark and
    /// its workload's token says is a shadow run.
    async fn mark_only_by_its_token(
        workflows: &crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository,
        tenant_id: &CoreTenantId,
        run: uuid::Uuid,
    ) {
        use crate::domain::repository::WorkflowExecutionRepository;
        let mut record = workflows
            .find_by_id_for_tenant(tenant_id, ExecutionId(run))
            .await
            .unwrap()
            .unwrap();
        record.input["carbon_pipeline"] = serde_json::json!({});
        let (mut initiator, _) = a_workload(tenant_id);
        initiator.src = serde_json::json!({ "deploy_environment": false });
        record.workload_initiator = Some(initiator);
        workflows.save_for_tenant(tenant_id, &record).await.unwrap();
    }

    /// An agent state of a shadow run that only its workload's token marks
    /// takes none of its workflow execution's profile, connections,
    /// repositories or conversation.
    #[tokio::test]
    async fn an_agent_state_of_a_run_its_token_marks_takes_nothing_of_its_person() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("state-worker", None, None);
        let run = uuid::Uuid::new_v4();
        let workflows = Arc::new(
            crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new(),
        );
        save_proposed_workflow_execution(workflows.as_ref(), &tenant_id, run).await;
        mark_only_by_its_token(workflows.as_ref(), &tenant_id, run).await;
        let (service, _runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let service = service.with_workflow_executions(workflows);

        let id = service
            .start_execution(
                agent.id,
                workflow_step_input(VolumeId::new(), run),
                "test-ctx".to_string(),
                Some(&temporal_worker()),
            )
            .await
            .unwrap_or_else(|e| panic!("the state of a shadow run did not start: {e}"));
        let execution = service.get_execution_unscoped(id).await.unwrap();
        for key in crate::domain::proposed_run::PERSON_INPUT_KEYS {
            assert!(
                execution.input.input.get(*key).is_none(),
                "the state of a shadow run took its workflow's {key}: {}",
                execution.input.input
            );
        }
    }

    /// G3, G4a: a child's child mounts the repositories it takes under the
    /// run of the topmost execution.
    #[tokio::test]
    async fn a_childs_child_mounts_the_repositories_of_its_run() {
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let parent_agent = make_agent("parent-worker", None, None);
        let child_agent = make_agent("fixer", None, None);
        let repositories_value = serde_json::json!([{
            "binding_id": REPOSITORY_BINDING,
            "branch": "fix/the-bug",
        }]);
        let run = uuid::Uuid::new_v4();
        let mut first = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");
        first.input.workflow_execution_id = Some(run);
        let mut parent = stored_child(parent_agent.id, &first);
        parent.input.input["repositories"] = repositories_value.clone();
        parent.initiating_user_sub = Some("u-abc123".to_string());
        let (service, executions) =
            build_child_spawn_service(&tenant, &parent_agent, &child_agent, &parent).await;
        executions.save_for_tenant(&tenant, &first).await.unwrap();
        let repositories = RecordingRunRepositories::new(None);
        service.set_repositories(repositories.clone());

        service
            .start_child_execution(
                child_agent.id,
                input_with(serde_json::json!({ "task": "fix" })),
                parent.id,
            )
            .await
            .unwrap_or_else(|e| panic!("the child's child did not start: {e}"));
        let mounted = repositories.mounted.lock().unwrap().clone();
        assert_eq!(
            mounted,
            vec![(Some("u-abc123".to_string()), run, repositories_value)]
        );
    }

    /// `MAX_RECURSIVE_DEPTH` counts every execution above a child, and not
    /// only the one its parent's record names: the last start it allows is
    /// made, and the next is refused.
    #[tokio::test]
    async fn the_depth_of_a_child_counts_every_execution_above_it() {
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let agent = make_agent("worker", None, None);
        let mut line = vec![make_parent_execution_with_tenant(agent.id, "u-abc123")];
        for _ in 0..crate::domain::execution::MAX_RECURSIVE_DEPTH {
            let next = stored_child(agent.id, line.last().unwrap());
            line.push(next);
        }
        let (service, executions) =
            build_child_spawn_service(&tenant, &agent, &agent, &line[0]).await;
        for execution in &line[1..] {
            executions
                .save_for_tenant(&tenant, execution)
                .await
                .unwrap();
        }
        let child = || input_with(serde_json::json!({ "task": "read" }));

        let deepest = &line[line.len() - 1];
        let above_it = &line[line.len() - 2];
        service
            .start_child_execution(agent.id, child(), above_it.id)
            .await
            .unwrap_or_else(|e| panic!("a child at the depth limit did not start: {e}"));
        let refused = match service
            .start_child_execution(agent.id, child(), deepest.id)
            .await
        {
            Ok(_) => panic!("a child past the depth limit started"),
            Err(e) => e.to_string(),
        };
        assert!(refused.contains("Maximum recursive depth"), "{refused}");
    }

    /// G3, G4a: an agent state with no repositories of its own takes its
    /// workflow execution's and mounts them under the workflow's run,
    /// without preparing them again.
    #[tokio::test]
    async fn an_agent_state_takes_its_workflow_executions_repositories() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("fixer", None, None);
        let workflow_execution_id = uuid::Uuid::new_v4();
        let workflows = Arc::new(
            crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new(),
        );
        let now = Utc::now();
        let repositories_value = serde_json::json!([{
            "binding_id": REPOSITORY_BINDING,
            "branch": crate::domain::git_repo::default_work_branch(workflow_execution_id),
        }]);
        crate::domain::repository::WorkflowExecutionRepository::save_for_tenant(
            workflows.as_ref(),
            &tenant_id,
            &crate::domain::workflow::WorkflowExecution {
                key_scopes: None,
                workload_initiator: None,
                seal_attestation: None,
                id: crate::domain::execution::ExecutionId(workflow_execution_id),
                workflow_id: crate::domain::workflow::WorkflowId::new(),
                tenant_id: tenant_id.clone(),
                status: crate::domain::execution::ExecutionStatus::Running,
                current_state: crate::domain::workflow::StateName::new("START").unwrap(),
                blackboard: crate::domain::workflow::Blackboard::new(),
                input: serde_json::json!({ "topic": "fix", "repositories": repositories_value }),
                state_outputs: HashMap::new(),
                final_output: None,
                started_at: now,
                last_transition_at: now,
                initiating_user_sub: Some("u-starter".to_string()),
                initiating_identity_kind: None,
                security_context_name: "aegis-system-operator".to_string(),
                parent_execution_id: None,
                running_states: Vec::new(),
                edge_id: None,
            },
        )
        .await
        .unwrap();
        let (service, runtime, _gw) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let service = service.with_workflow_executions(workflows);
        let repositories = RecordingRunRepositories::new(None);
        service.set_repositories(repositories.clone());

        let id = service
            .start_execution(
                agent.id,
                workflow_step_input(VolumeId::new(), workflow_execution_id),
                "test-ctx".to_string(),
                Some(&temporal_worker()),
            )
            .await
            .unwrap_or_else(|e| panic!("the state did not take its workflow's repositories: {e}"));

        let mut complaints = Vec::new();
        let execution = service.get_execution_unscoped(id).await.unwrap();
        if execution.input.input.get("repositories") != Some(&repositories_value) {
            complaints.push(format!(
                "the state's persisted input lacks its workflow's repositories: {:?}",
                execution.input.input.get("repositories")
            ));
        }
        if !repositories.prepared.lock().unwrap().is_empty() {
            complaints.push("the state prepared the run's repositories again".to_string());
        }
        let mounted = repositories.mounted.lock().unwrap().clone();
        if mounted
            != vec![(
                Some("u-starter".to_string()),
                workflow_execution_id,
                repositories_value.clone(),
            )]
        {
            complaints.push(format!(
                "the state did not mount under its workflow's run: {mounted:?}"
            ));
        }
        let spawned = wait_for_spawn(runtime.as_ref()).await;
        if !spawned
            .volumes
            .iter()
            .any(|m| m.mount_point == *"/workspace/app")
        {
            complaints.push(format!(
                "the state's container has no repository: {:?}",
                spawned.volumes
            ));
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// G3, G4a: a child with no repositories of its own takes its parent's
    /// and mounts them under its parent's run.
    #[tokio::test]
    async fn a_child_execution_takes_its_parents_repositories() {
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let parent_agent = make_agent("parent-worker", None, None);
        let child_agent = make_agent("fixer", None, None);
        let repositories_value = serde_json::json!([{
            "binding_id": REPOSITORY_BINDING,
            "branch": "fix/the-bug",
        }]);
        let mut parent_execution = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");
        parent_execution.input.input["repositories"] = repositories_value.clone();
        parent_execution.initiating_user_sub = Some("u-abc123".to_string());
        let (service, execution_repo) =
            build_child_spawn_service(&tenant, &parent_agent, &child_agent, &parent_execution)
                .await;
        let repositories = RecordingRunRepositories::new(None);
        service.set_repositories(repositories.clone());

        let child_id = service
            .start_child_execution(
                child_agent.id,
                input_with(serde_json::json!({ "task": "fix" })),
                parent_execution.id,
            )
            .await
            .unwrap_or_else(|e| panic!("the child did not take its parent's repositories: {e}"));

        let mut complaints = Vec::new();
        let child = execution_repo
            .find_by_id_for_tenant(&tenant, child_id)
            .await
            .unwrap()
            .expect("the child was persisted");
        if child.input.input.get("repositories") != Some(&repositories_value) {
            complaints.push(format!(
                "the child's persisted input lacks its parent's repositories: {:?}",
                child.input.input.get("repositories")
            ));
        }
        let mounted = repositories.mounted.lock().unwrap().clone();
        if mounted
            != vec![(
                Some("u-abc123".to_string()),
                parent_execution.id.0,
                repositories_value.clone(),
            )]
        {
            complaints.push(format!(
                "the child did not mount under its parent's run: {mounted:?}"
            ));
        }
        if !repositories.prepared.lock().unwrap().is_empty() {
            complaints.push("the child prepared the run's repositories again".to_string());
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// The run's repositories of `execution` as its registrations name them:
    /// each registered mount point with its `run_repository`, in order.
    fn registered_run_repositories(
        gateway: &NfsGatewayService,
        execution: ExecutionId,
    ) -> Vec<(PathBuf, Option<String>)> {
        let mut registered: Vec<(PathBuf, Option<String>)> = gateway
            .volume_registry()
            .find_all_by_execution(execution)
            .into_iter()
            .map(|ctx| (ctx.mount_point, ctx.run_repository))
            .collect();
        registered.sort();
        registered
    }

    /// AEGIS ADR-141, Update of 2026-10-15 (1): a workflow's agent state whose
    /// run holds a repository registers its mount `/workspace/<label>` as the
    /// run's repository, and its own `/workspace` as none.
    #[tokio::test]
    async fn a_workflow_agent_states_repository_mounts_are_registered_as_the_runs_repository() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("coder", None, None);
        let workflow_execution_id = uuid::Uuid::new_v4();
        let workflows = Arc::new(
            crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new(),
        );
        let now = Utc::now();
        crate::domain::repository::WorkflowExecutionRepository::save_for_tenant(
            workflows.as_ref(),
            &tenant_id,
            &crate::domain::workflow::WorkflowExecution {
                key_scopes: None,
                workload_initiator: None,
                seal_attestation: None,
                id: crate::domain::execution::ExecutionId(workflow_execution_id),
                workflow_id: crate::domain::workflow::WorkflowId::new(),
                tenant_id: tenant_id.clone(),
                status: crate::domain::execution::ExecutionStatus::Running,
                current_state: crate::domain::workflow::StateName::new("CODE").unwrap(),
                blackboard: crate::domain::workflow::Blackboard::new(),
                input: serde_json::json!({
                    "task": "fix",
                    "repositories": [{
                        "binding_id": REPOSITORY_BINDING,
                        "branch": crate::domain::git_repo::default_work_branch(workflow_execution_id),
                    }],
                }),
                state_outputs: HashMap::new(),
                final_output: None,
                started_at: now,
                last_transition_at: now,
                initiating_user_sub: Some("u-starter".to_string()),
                initiating_identity_kind: None,
                security_context_name: "aegis-system-operator".to_string(),
                parent_execution_id: None,
                running_states: Vec::new(),
                edge_id: None,
            },
        )
        .await
        .unwrap();
        let (service, runtime, gateway) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let service = service.with_workflow_executions(workflows);
        service.set_repositories(RecordingRunRepositories::new(None));

        let id = service
            .start_execution(
                agent.id,
                workflow_step_input(VolumeId::new(), workflow_execution_id),
                "test-ctx".to_string(),
                Some(&temporal_worker()),
            )
            .await
            .unwrap_or_else(|e| panic!("the agent state did not start: {e}"));
        wait_for_spawn(runtime.as_ref()).await;

        assert_eq!(
            registered_run_repositories(&gateway, id),
            vec![
                (PathBuf::from("/workspace"), None),
                (PathBuf::from("/workspace/app"), Some("app".to_string())),
            ],
            "the agent state's repository mount is not registered as the run's repository"
        );
        assert_eq!(
            gateway.volume_registry().run_repository_mounts(id),
            vec![PathBuf::from("/workspace/app")]
        );
    }

    /// AEGIS ADR-141, Update of 2026-10-15 (4): a root agent execution given
    /// repositories registers their mounts as none of a run's, so its
    /// `/workspace` stays writable.
    #[tokio::test]
    async fn a_root_agent_execution_with_repositories_is_not_confined() {
        let tenant_id = CoreTenantId::consumer();
        let agent = make_agent("fixer", None, None);
        let (service, runtime, gateway) =
            workspace_mount_service(&tenant_id, &[&agent], HashMap::new(), &[]).await;
        let service = service.shared();
        service.set_repositories(RecordingRunRepositories::new(None));

        let id = service
            .start_execution(
                agent.id,
                repositories_input(),
                "test-ctx".to_string(),
                Some(&repository_person()),
            )
            .await
            .unwrap_or_else(|e| panic!("the root execution did not start: {e}"));
        wait_for_spawn(runtime.as_ref()).await;

        assert_eq!(
            registered_run_repositories(&gateway, id),
            vec![(PathBuf::from("/workspace/app"), None)],
            "the root execution's repository mount is registered as a run's repository"
        );
        assert!(gateway
            .volume_registry()
            .run_repository_mounts(id)
            .is_empty());
    }

    // Zaru ADR-0071 D3 and D1 (d): a child never widens its parent's
    // choice; a repository by URL only through the run's GitHub binding.
    /// ADR-152 D5.4: an execution repository whose runs one other node owns,
    /// recording cancels; everything else delegates to the in-memory one.
    use crate::domain::repository::RepositoryError;

    struct OwnedElsewhere {
        inner: InMemoryExecutionRepository,
        owner: Option<crate::domain::cluster::NodeId>,
        requested: std::sync::atomic::AtomicBool,
        /// The run completes between a cancel's read of it and its write.
        completes_meanwhile: std::sync::atomic::AtomicBool,
        /// Holds back the write of a run's end.
        slow_end: Option<Arc<SlowCopy>>,
    }

    #[async_trait]
    impl ExecutionRepository for OwnedElsewhere {
        async fn save_for_tenant(
            &self,
            t: &CoreTenantId,
            e: &Execution,
        ) -> Result<(), RepositoryError> {
            self.inner.save_for_tenant(t, e).await
        }
        async fn end_for_tenant(
            &self,
            t: &CoreTenantId,
            e: &Execution,
        ) -> Result<bool, RepositoryError> {
            if let Some(slow) = &self.slow_end {
                slow.begun.notify_one();
                slow.may_end.notified().await;
            }
            self.inner.end_for_tenant(t, e).await
        }
        async fn find_by_id_for_tenant(
            &self,
            t: &CoreTenantId,
            id: ExecutionId,
        ) -> Result<Option<Execution>, RepositoryError> {
            self.inner.find_by_id_for_tenant(t, id).await
        }
        async fn find_by_agent_for_tenant(
            &self,
            t: &CoreTenantId,
            a: AgentId,
            l: usize,
            o: usize,
        ) -> Result<Vec<Execution>, RepositoryError> {
            self.inner.find_by_agent_for_tenant(t, a, l, o).await
        }
        async fn find_by_workflow_for_tenant(
            &self,
            t: &CoreTenantId,
            w: crate::domain::workflow::WorkflowId,
            l: usize,
            o: usize,
        ) -> Result<Vec<Execution>, RepositoryError> {
            self.inner.find_by_workflow_for_tenant(t, w, l, o).await
        }
        async fn find_by_workflow_execution_for_tenant(
            &self,
            t: &CoreTenantId,
            w: uuid::Uuid,
        ) -> Result<Vec<Execution>, RepositoryError> {
            self.inner.find_by_workflow_execution_for_tenant(t, w).await
        }
        async fn find_recent_for_tenant(
            &self,
            t: &CoreTenantId,
            l: usize,
            o: usize,
        ) -> Result<Vec<Execution>, RepositoryError> {
            self.inner.find_recent_for_tenant(t, l, o).await
        }
        async fn list_recent_all_paginated(
            &self,
            l: usize,
            o: usize,
        ) -> Result<Vec<Execution>, RepositoryError> {
            self.inner.list_recent_all_paginated(l, o).await
        }
        async fn delete_for_tenant(
            &self,
            t: &CoreTenantId,
            id: ExecutionId,
        ) -> Result<(), RepositoryError> {
            self.inner.delete_for_tenant(t, id).await
        }
        async fn count_by_agent_for_tenant(
            &self,
            t: &CoreTenantId,
            a: AgentId,
        ) -> Result<i64, RepositoryError> {
            self.inner.count_by_agent_for_tenant(t, a).await
        }
        async fn find_by_id_unscoped(
            &self,
            id: ExecutionId,
        ) -> Result<Option<Execution>, RepositoryError> {
            self.inner.find_by_id_unscoped(id).await
        }
        async fn count_running(&self, t: &CoreTenantId) -> Result<u64, RepositoryError> {
            self.inner.count_running(t).await
        }
        async fn request_cancel(
            &self,
            t: &CoreTenantId,
            id: ExecutionId,
        ) -> Result<Option<Option<crate::domain::cluster::NodeId>>, RepositoryError> {
            self.requested
                .store(true, std::sync::atomic::Ordering::SeqCst);
            if self
                .completes_meanwhile
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                if let Some(mut run) = self.inner.find_by_id_unscoped(id).await? {
                    run.complete();
                    self.inner.save_for_tenant(t, &run).await?;
                }
            }
            Ok(Some(self.owner))
        }
        async fn cancel_requested(&self, _id: ExecutionId) -> Result<bool, RepositoryError> {
            Ok(self.requested.load(std::sync::atomic::Ordering::SeqCst))
        }
        async fn unfinished_below_for_tenant(
            &self,
            t: &CoreTenantId,
            id: ExecutionId,
        ) -> Result<Vec<ExecutionId>, RepositoryError> {
            self.inner.unfinished_below_for_tenant(t, id).await
        }
    }

    #[derive(Default)]
    struct RecordingForwarder {
        forwarded: std::sync::Mutex<Vec<(crate::domain::cluster::NodeId, ExecutionId)>>,
    }

    #[async_trait]
    impl crate::application::cluster::CancelForwarder for RecordingForwarder {
        async fn forward(
            &self,
            owner: crate::domain::cluster::NodeId,
            id: ExecutionId,
            _t: &CoreTenantId,
        ) -> anyhow::Result<bool> {
            self.forwarded.lock().unwrap().push((owner, id));
            Ok(true)
        }
    }

    fn cluster_service(repo: Arc<OwnedElsewhere>) -> StandardExecutionService {
        StandardExecutionService::new(
            Arc::new(InMemoryAgentRepository::new()),
            Arc::new(TestVolumeService {
                volumes: HashMap::new(),
            }),
            Arc::new(Supervisor::new(Arc::new(TestRuntime::default()))),
            repo,
            Arc::new(EventBus::new(16)),
            Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
        )
    }

    async fn running_in(repo: &OwnedElsewhere, tenant: &CoreTenantId) -> Execution {
        let mut e = Execution::new(
            AgentId::new(),
            ExecutionInput {
                intent: Some("work".to_string()),
                input: serde_json::json!({}),
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: None,
                attachments: Vec::new(),
            },
            3,
            "aegis-system-operator".to_string(),
        );
        e.tenant_id = tenant.clone();
        e.start();
        repo.inner.save_for_tenant(tenant, &e).await.unwrap();
        e
    }

    /// The record of a run goes only after the run and every run below it
    /// have ended.
    #[tokio::test]
    async fn the_record_of_a_run_that_has_not_ended_is_not_removed() {
        let tenant = CoreTenantId::for_consumer_user("remove-ended").unwrap();
        let repo = Arc::new(OwnedElsewhere {
            inner: InMemoryExecutionRepository::new(),
            owner: None,
            requested: Default::default(),
            completes_meanwhile: Default::default(),
            slow_end: None,
        });
        let service = cluster_service(repo.clone());
        let mut run = running_in(&repo, &tenant).await;
        let mut below = running_in(&repo, &tenant).await;
        below.hierarchy.parent_execution_id = Some(run.id);
        repo.save_for_tenant(&tenant, &below).await.unwrap();

        for (status, words) in [
            (
                ExecutionStatus::Pending,
                "The run has not ended yet. Cancel it first.",
            ),
            (
                ExecutionStatus::Running,
                "The run has not ended yet. Cancel it first.",
            ),
            (
                ExecutionStatus::Cancelled,
                "A run that this run started has not ended yet. Cancel it first.",
            ),
        ] {
            run.status = status;
            repo.save_for_tenant(&tenant, &run).await.unwrap();
            let refused = service
                .delete_execution_for_tenant(&tenant, run.id)
                .await
                .unwrap_err();
            assert_eq!(refused.to_string(), words);
            assert!(repo.find_by_id_unscoped(run.id).await.unwrap().is_some());
        }

        below.status = ExecutionStatus::Cancelled;
        repo.save_for_tenant(&tenant, &below).await.unwrap();
        service
            .delete_execution_for_tenant(&tenant, run.id)
            .await
            .unwrap();
        assert!(repo.find_by_id_unscoped(run.id).await.unwrap().is_none());
    }

    /// A cancel of a run another node owns is recorded and forwarded to the
    /// owner; this node does not end it (the owner does).
    #[tokio::test]
    async fn a_cancel_of_a_run_another_node_owns_is_recorded_and_forwarded() {
        let tenant = CoreTenantId::for_consumer_user("cancel-forward").unwrap();
        let (me, owner) = (
            crate::domain::cluster::NodeId::new(),
            crate::domain::cluster::NodeId::new(),
        );
        let repo = Arc::new(OwnedElsewhere {
            inner: InMemoryExecutionRepository::new(),
            owner: Some(owner),
            requested: Default::default(),
            completes_meanwhile: Default::default(),
            slow_end: None,
        });
        let run = running_in(&repo, &tenant).await;
        let service = cluster_service(repo.clone());
        let forwarder = Arc::new(RecordingForwarder::default());
        service.set_cluster_cancel(me, forwarder.clone()).unwrap();

        service
            .cancel_execution_for_tenant(&tenant, run.id)
            .await
            .unwrap();

        assert!(
            repo.requested.load(std::sync::atomic::Ordering::SeqCst),
            "the cancel is recorded"
        );
        assert_eq!(
            *forwarder.forwarded.lock().unwrap(),
            vec![(owner, run.id)],
            "forwarded to the owner"
        );
        assert_eq!(
            repo.find_by_id_unscoped(run.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            ExecutionStatus::Running,
            "the owner ends it, not this node"
        );
    }

    /// A run this process supervises is cancelled here, as before.
    #[tokio::test]
    async fn a_cancel_of_a_run_supervised_here_is_not_forwarded() {
        let tenant = CoreTenantId::for_consumer_user("cancel-local").unwrap();
        let repo = Arc::new(OwnedElsewhere {
            inner: InMemoryExecutionRepository::new(),
            owner: Some(crate::domain::cluster::NodeId::new()),
            requested: Default::default(),
            completes_meanwhile: Default::default(),
            slow_end: None,
        });
        let run = running_in(&repo, &tenant).await;
        let service = cluster_service(repo.clone());
        let forwarder = Arc::new(RecordingForwarder::default());
        service
            .set_cluster_cancel(crate::domain::cluster::NodeId::new(), forwarder.clone())
            .unwrap();
        let token = CancellationToken::new();
        service.cancellation_tokens.insert(run.id, token.clone());

        service
            .cancel_execution_for_tenant(&tenant, run.id)
            .await
            .unwrap();

        assert!(token.is_cancelled(), "the local supervisor is told to stop");
        assert!(
            forwarder.forwarded.lock().unwrap().is_empty(),
            "nothing forwarded"
        );
        assert_eq!(
            repo.find_by_id_unscoped(run.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            ExecutionStatus::Cancelled
        );
    }

    /// A run that completes between a cancel's read of its record and the
    /// cancel's write stays completed, and no cancel is told.
    #[tokio::test]
    async fn a_cancel_of_a_run_that_ended_meanwhile_leaves_its_end() {
        let tenant = CoreTenantId::for_consumer_user("cancel-late").unwrap();
        let repo = Arc::new(OwnedElsewhere {
            inner: InMemoryExecutionRepository::new(),
            owner: None,
            requested: Default::default(),
            completes_meanwhile: std::sync::atomic::AtomicBool::new(true),
            slow_end: None,
        });
        let run = running_in(&repo, &tenant).await;
        let service = cluster_service(repo.clone());
        service
            .set_cluster_cancel(
                crate::domain::cluster::NodeId::new(),
                Arc::new(RecordingForwarder::default()),
            )
            .unwrap();
        let mut receiver = service.event_bus.subscribe();

        service
            .cancel_execution_for_tenant(&tenant, run.id)
            .await
            .expect("a cancel that comes too late is not an error");

        let after = repo.find_by_id_unscoped(run.id).await.unwrap().unwrap();
        assert_eq!(after.status, ExecutionStatus::Completed);
        assert!(drain_execution_events(&mut receiver)
            .iter()
            .all(|e| !matches!(e, ExecutionEvent::ExecutionCancelled { .. })));
    }

    /// The owner stops a live run when a cancel is recorded on it, even when
    /// no forward arrived: within one poll of the record.
    #[tokio::test(start_paused = true)]
    async fn a_recorded_cancel_stops_a_live_run_on_its_owner() {
        let repo = Arc::new(OwnedElsewhere {
            inner: InMemoryExecutionRepository::new(),
            owner: None,
            requested: Default::default(),
            completes_meanwhile: Default::default(),
            slow_end: None,
        });
        let service = cluster_service(repo.clone());
        service
            .set_cluster_cancel(
                crate::domain::cluster::NodeId::new(),
                Arc::new(RecordingForwarder::default()),
            )
            .unwrap();
        let id = ExecutionId::new();
        let token = CancellationToken::new();
        service.cancellation_tokens.insert(id, token.clone());
        service.watch_recorded_cancel(id, token.clone());

        tokio::time::sleep(RECORDED_CANCEL_POLL * 2).await;
        assert!(!token.is_cancelled(), "nothing recorded: the run goes on");
        repo.requested
            .store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(RECORDED_CANCEL_POLL + std::time::Duration::from_millis(100)).await;
        assert!(
            token.is_cancelled(),
            "stopped within one poll of the record"
        );
    }

    /// A running execution below `parent`, as its start records it.
    async fn running_below(
        repo: &OwnedElsewhere,
        tenant: &CoreTenantId,
        parent: &Execution,
    ) -> Execution {
        let mut child =
            Execution::new_child(AgentId::new(), parent.input.clone(), 3, parent).unwrap();
        child.tenant_id = tenant.clone();
        child.start();
        repo.inner.save_for_tenant(tenant, &child).await.unwrap();
        child
    }

    /// A cancel of a run supervised here reaches a run below it on another
    /// node as any cancel does: recorded, and forwarded to the owner.
    #[tokio::test]
    async fn a_cancel_reaches_a_run_below_that_another_node_owns() {
        let tenant = CoreTenantId::for_consumer_user("cancel-below-elsewhere").unwrap();
        let owner = crate::domain::cluster::NodeId::new();
        let repo = Arc::new(OwnedElsewhere {
            inner: InMemoryExecutionRepository::new(),
            owner: Some(owner),
            requested: Default::default(),
            completes_meanwhile: Default::default(),
            slow_end: None,
        });
        let run = running_in(&repo, &tenant).await;
        let below = running_below(&repo, &tenant, &run).await;
        let service = cluster_service(repo.clone());
        let forwarder = Arc::new(RecordingForwarder::default());
        service
            .set_cluster_cancel(crate::domain::cluster::NodeId::new(), forwarder.clone())
            .unwrap();
        service
            .cancellation_tokens
            .insert(run.id, CancellationToken::new());

        service
            .cancel_execution_for_tenant(&tenant, run.id)
            .await
            .unwrap();

        assert!(
            repo.requested.load(std::sync::atomic::Ordering::SeqCst),
            "the cancel of the run below is recorded"
        );
        assert_eq!(
            *forwarder.forwarded.lock().unwrap(),
            vec![(owner, below.id)],
            "and forwarded to its owner"
        );
    }

    /// A cancel the owner finds recorded on a run reaches the runs below it,
    /// as one that was forwarded does.
    #[tokio::test(start_paused = true)]
    async fn a_recorded_cancel_reaches_the_runs_below() {
        let tenant = CoreTenantId::for_consumer_user("recorded-cancel-below").unwrap();
        let repo = Arc::new(OwnedElsewhere {
            inner: InMemoryExecutionRepository::new(),
            owner: None,
            requested: std::sync::atomic::AtomicBool::new(true),
            completes_meanwhile: Default::default(),
            slow_end: None,
        });
        let run = running_in(&repo, &tenant).await;
        let below = running_below(&repo, &tenant, &run).await;
        let service = cluster_service(repo.clone()).shared();
        service
            .set_cluster_cancel(
                crate::domain::cluster::NodeId::new(),
                Arc::new(RecordingForwarder::default()),
            )
            .unwrap();
        let (token, below_token) = (CancellationToken::new(), CancellationToken::new());
        service.cancellation_tokens.insert(run.id, token.clone());
        service
            .cancellation_tokens
            .insert(below.id, below_token.clone());
        service.watch_recorded_cancel(run.id, token.clone());

        tokio::time::sleep(RECORDED_CANCEL_POLL * 2).await;

        assert!(token.is_cancelled(), "the run is stopped");
        assert!(below_token.is_cancelled(), "so is the run below it");
        for id in [run.id, below.id] {
            let record = repo.find_by_id_unscoped(id).await.unwrap().unwrap();
            assert_eq!(record.status, ExecutionStatus::Cancelled);
        }
    }

    /// A forwarder that answers what the test says, in turn.
    struct Answers {
        answers: std::sync::Mutex<std::collections::VecDeque<anyhow::Result<bool>>>,
        asked: std::sync::Mutex<Vec<ExecutionId>>,
    }

    #[async_trait]
    impl crate::application::cluster::CancelForwarder for Answers {
        async fn forward(
            &self,
            _owner: crate::domain::cluster::NodeId,
            id: ExecutionId,
            _t: &CoreTenantId,
        ) -> anyhow::Result<bool> {
            self.asked.lock().unwrap().push(id);
            self.answers
                .lock()
                .unwrap()
                .pop_front()
                .expect("no further cancel is forwarded")
        }
    }

    /// Cancel a run another node owns, with a run below it, where the
    /// forwards are answered `answers`: the two runs, those asked for and
    /// the caller's answer.
    async fn cancel_owned_elsewhere(
        answers: Vec<anyhow::Result<bool>>,
    ) -> (Execution, Execution, Vec<ExecutionId>, Result<()>) {
        let tenant = CoreTenantId::for_consumer_user("cancel-answers").unwrap();
        let repo = Arc::new(OwnedElsewhere {
            inner: InMemoryExecutionRepository::new(),
            owner: Some(crate::domain::cluster::NodeId::new()),
            requested: Default::default(),
            completes_meanwhile: Default::default(),
            slow_end: None,
        });
        let run = running_in(&repo, &tenant).await;
        let below = running_below(&repo, &tenant, &run).await;
        let service = cluster_service(repo).shared();
        let forwarder = Arc::new(Answers {
            answers: std::sync::Mutex::new(answers.into()),
            asked: Default::default(),
        });
        service
            .set_cluster_cancel(crate::domain::cluster::NodeId::new(), forwarder.clone())
            .unwrap();

        let answer = service.cancel_execution_for_tenant(&tenant, run.id).await;

        let asked = forwarder.asked.lock().unwrap().clone();
        (run, below, asked, answer)
    }

    /// An owner that no longer runs the run stops nothing below it, so the
    /// node that was asked does.
    #[tokio::test]
    async fn a_run_below_one_its_owner_no_longer_runs_is_cancelled_too() {
        let (run, below, asked, answer) = cancel_owned_elsewhere(vec![Ok(false), Ok(true)]).await;
        answer.unwrap();
        assert_eq!(asked, vec![run.id, below.id]);
    }

    /// What the owner could not cancel below the run is the caller's answer.
    #[tokio::test]
    async fn what_the_owner_left_below_a_run_is_told_to_the_caller() {
        use crate::application::cluster::LeftBelow;
        let told = LeftBelow {
            execution_id: ExecutionId::new(),
            left: vec![ExecutionId::new()],
        };
        let (.., answer) = cancel_owned_elsewhere(vec![Err(told.clone().into())]).await;
        let error = answer.expect_err("a run goes on");
        assert_eq!(error.downcast_ref::<LeftBelow>(), Some(&told), "{error}");
    }

    /// An owner that answers that it could not end the run is no success: the
    /// caller is told, and the runs below are cancelled from here.
    #[tokio::test]
    async fn a_run_its_owner_could_not_end_is_told_and_the_runs_below_are_cancelled() {
        use crate::application::cluster::{LeftBelow, OwnerCouldNotEnd};
        let execution_id = ExecutionId::new();
        let answers = vec![Err(OwnerCouldNotEnd { execution_id }.into()), Ok(true)];
        let (run, below, asked, answer) = cancel_owned_elsewhere(answers).await;
        let error = answer.expect_err("the run's end is not on record");
        assert!(error.to_string().contains(&run.id.to_string()), "{error}");
        assert!(!error.is::<LeftBelow>(), "the run's end is not on record");
        assert_eq!(asked, vec![run.id, below.id]);
    }

    /// An owner that is not reached finds the cancel on the record, so that
    /// stays no error.
    #[tokio::test]
    async fn a_cancel_that_does_not_reach_the_owner_is_left_to_the_record() {
        let answers = vec![Err(anyhow!("the owner did not answer"))];
        let (run, _, asked, answer) = cancel_owned_elsewhere(answers).await;
        answer.unwrap();
        assert_eq!(asked, vec![run.id]);
    }

    fn drain_service(repo: Arc<InMemoryExecutionRepository>) -> StandardExecutionService {
        StandardExecutionService::new(
            Arc::new(InMemoryAgentRepository::new()),
            Arc::new(TestVolumeService {
                volumes: HashMap::new(),
            }),
            Arc::new(Supervisor::new(Arc::new(TestRuntime::default()))),
            repo,
            Arc::new(EventBus::new(16)),
            Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
        )
    }

    /// A database that does not answer holds the stop no longer than the
    /// time for it, and keeps no other run from being ended.
    #[tokio::test(start_paused = true)]
    async fn a_run_that_cannot_be_ended_holds_up_neither_the_stop_nor_the_other_runs() {
        use futures::FutureExt;
        let limit = std::time::Duration::from_secs(2);
        let ends = vec![
            std::future::pending::<bool>().boxed(),
            std::future::ready(true).boxed(),
            std::future::ready(false).boxed(),
        ];
        let ended = tokio::time::timeout(limit * 2, ended_within(limit, ends)).await;
        assert_eq!(ended, Ok(1));
    }

    /// ADR-152 D5.9: a draining node starts no new execution, retryably.
    #[tokio::test]
    async fn a_draining_node_refuses_a_new_execution() {
        let service = drain_service(Arc::new(InMemoryExecutionRepository::new()));
        assert_eq!(
            service
                .drain(std::time::Duration::ZERO)
                .await
                .ended_by_drain,
            0
        );
        let refused = service
            .start_execution(
                AgentId::new(),
                ExecutionInput {
                    intent: Some("work".to_string()),
                    input: serde_json::json!({}),
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                },
                "aegis-system-operator".to_string(),
                None,
            )
            .await
            .unwrap_err();
        assert!(
            refused.downcast_ref::<NodeDraining>().is_some(),
            "{refused}"
        );
    }

    /// ADR-152, Update `node-drain-2027-01-01`: a drain an operator ordered
    /// refuses new work, ends no run that goes on, and is over when it is
    /// ended; a stop that began meanwhile is not.
    #[tokio::test]
    async fn an_ordered_drain_refuses_new_work_and_ends_no_run() {
        let service = drain_service(Arc::new(InMemoryExecutionRepository::new()));
        let (orders, ordered) = tokio::sync::watch::channel(true);
        service.follow_drain_orders(ordered).unwrap();
        let going_on = CancellationToken::new();
        service
            .cancellation_tokens
            .insert(ExecutionId::new(), going_on.clone());
        let refused = |service: &StandardExecutionService| {
            let start = service.start_execution(
                AgentId::new(),
                ExecutionInput {
                    intent: Some("work".to_string()),
                    input: serde_json::json!({ "tenant_id": "zaru-consumer" }),
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                },
                "aegis-system-operator".to_string(),
                None,
            );
            futures::executor::block_on(start)
                .expect_err("no such agent")
                .downcast_ref::<NodeDraining>()
                .is_some()
        };
        assert!(refused(&service), "drained");
        assert!(!going_on.is_cancelled(), "the drain ended a run");

        orders.send_replace(false);
        assert!(!refused(&service), "the drain is ended");

        service.cancellation_tokens.clear();
        service.drain(std::time::Duration::ZERO).await;
        orders.send_replace(true);
        orders.send_replace(false);
        assert!(refused(&service), "it is stopping");
    }

    /// A judge belongs to work this node has begun, and its mark is this
    /// process's, so a draining node still starts it, as it starts a child.
    #[tokio::test]
    async fn a_draining_node_does_not_refuse_a_judge_as_new_work() {
        let service = drain_service(Arc::new(InMemoryExecutionRepository::new()));
        service.drain(std::time::Duration::ZERO).await;
        let refused = crate::application::dispatch_capability::as_judge(service.start_execution(
            AgentId::new(),
            ExecutionInput {
                intent: Some("judge".to_string()),
                input: serde_json::json!({ "tenant_id": "zaru-consumer" }),
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: None,
                attachments: Vec::new(),
            },
            "aegis-system-operator".to_string(),
            None,
        ))
        .await
        .expect_err("no such agent");
        assert!(
            refused.downcast_ref::<NodeDraining>().is_none(),
            "{refused}"
        );
    }

    /// A run that ends inside the drain time ends by itself; one still
    /// running when it runs out is ended `node_drained` and stopped.
    #[tokio::test(start_paused = true)]
    async fn the_drain_waits_for_its_runs_then_ends_the_rest_node_drained() {
        let repo = Arc::new(InMemoryExecutionRepository::new());
        let service = Arc::new(drain_service(repo.clone()));
        let tenant = CoreTenantId::for_consumer_user("drain").unwrap();
        let mut stays = Execution::new(
            AgentId::new(),
            ExecutionInput {
                intent: Some("work".to_string()),
                input: serde_json::json!({}),
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: None,
                attachments: Vec::new(),
            },
            3,
            "aegis-system-operator".to_string(),
        );
        stays.tenant_id = tenant.clone();
        stays.start();
        repo.save_for_tenant(&tenant, &stays).await.unwrap();
        let ends = ExecutionId::new();
        let (stays_token, ends_token) = (CancellationToken::new(), CancellationToken::new());
        service
            .cancellation_tokens
            .insert(stays.id, stays_token.clone());
        service.cancellation_tokens.insert(ends, ends_token.clone());
        let tokens = service.cancellation_tokens.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            tokens.remove(&ends);
        });

        let outcome = service.drain(std::time::Duration::from_secs(5)).await;

        assert_eq!(
            outcome,
            DrainOutcome {
                ended_by_themselves: 1,
                ended_by_drain: 1
            }
        );
        assert!(
            stays_token.is_cancelled(),
            "the run left at the end is stopped"
        );
        assert!(
            !ends_token.is_cancelled(),
            "the run that ended by itself is not touched"
        );
        let ended = repo.find_by_id_unscoped(stays.id).await.unwrap().unwrap();
        assert_eq!(ended.status, ExecutionStatus::Failed);
        assert_eq!(
            ended.error.as_deref(),
            Some(crate::domain::execution::NODE_DRAINED_FAILURE_REASON)
        );
        assert!(crate::domain::execution::NODE_DRAINED_FAILURE_REASON.starts_with("node_drained:"));
    }

    /// Stands in for the copying of a finished run's files, or for the write
    /// of a run's end.
    #[derive(Default)]
    struct SlowCopy {
        begun: tokio::sync::Notify,
        may_end: tokio::sync::Notify,
        ended: std::sync::atomic::AtomicBool,
        panics: bool,
    }

    #[async_trait]
    impl crate::application::file_operations_service::KeepsMadeFiles for SlowCopy {
        async fn keep(&self, _: &Execution) {
            self.begun.notify_one();
            assert!(!self.panics, "the copy panics");
            self.may_end.notified().await;
            self.ended.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// A node on which the agent of one run is done and `copy` has begun with
    /// the run's files, and what the node publishes.
    async fn node_copying(
        copy: Arc<SlowCopy>,
    ) -> (
        Arc<StandardExecutionService>,
        crate::infrastructure::event_bus::EventReceiver,
    ) {
        let tenant = CoreTenantId::consumer();
        let agent = make_agent("worker", None, None);
        let agents = Arc::new(InMemoryAgentRepository::new());
        agents.save_for_tenant(&tenant, &agent).await.unwrap();
        let bus = Arc::new(EventBus::with_default_capacity());
        let service = Arc::new(StandardExecutionService::new(
            agents,
            Arc::new(TestVolumeService {
                volumes: HashMap::new(),
            }),
            Arc::new(Supervisor::new(Arc::new(TestRuntime::default()))),
            Arc::new(InMemoryExecutionRepository::new()),
            bus.clone(),
            Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
        ));
        service.set_made_files(copy.clone());
        let events = bus.subscribe();
        service
            .start_execution(
                agent.id,
                ExecutionInput {
                    intent: Some("test".to_string()),
                    input: serde_json::json!({ "tenant_id": "zaru-consumer" }),
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                },
                "test-ctx".to_string(),
                None,
            )
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), copy.begun.notified())
            .await
            .expect("the agent is done and the run's files are copied");
        (service, events)
    }

    /// A stopping node lets a run whose agent is done copy its files and tell
    /// its end.
    #[tokio::test]
    async fn the_drain_waits_until_the_files_of_a_finished_run_are_copied() {
        let copy = Arc::new(SlowCopy::default());
        let (service, mut events) = node_copying(copy.clone()).await;

        let node = service.clone();
        let stop =
            tokio::spawn(async move { node.drain(std::time::Duration::from_secs(10)).await });
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        assert!(!stop.is_finished(), "the node did not wait for the copy");
        copy.may_end.notify_one();
        let outcome = stop.await.unwrap();

        assert!(copy.ended.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            outcome,
            DrainOutcome {
                ended_by_themselves: 1,
                ended_by_drain: 0
            }
        );
        let told = wait_for_terminal_event(&mut events).await;
        assert!(
            matches!(told, ExecutionEvent::ExecutionCompleted { .. }),
            "{told:?}"
        );
    }

    /// A copy that does not end holds the stop no longer than the drain time,
    /// and one that panicked does not hold it.
    #[tokio::test]
    async fn a_copy_holds_the_stop_no_longer_than_the_drain_time() {
        for (panics, drain_time) in [(false, 1), (true, 60)] {
            let copy = Arc::new(SlowCopy {
                panics,
                ..SlowCopy::default()
            });
            let (service, _events) = node_copying(copy.clone()).await;

            let stop = service.drain(std::time::Duration::from_secs(drain_time));
            tokio::time::timeout(std::time::Duration::from_secs(10), stop)
                .await
                .unwrap_or_else(|_| panic!("the stop hangs; the copy panics: {panics}"));

            assert!(!copy.ended.load(std::sync::atomic::Ordering::SeqCst));
        }
    }

    /// A stopping node lets a child whose agent is done write its end, also
    /// when its parent does not run any more.
    #[tokio::test]
    async fn the_drain_waits_until_the_end_of_a_child_is_written() {
        let tenant = CoreTenantId::from_string("u-abc123").unwrap();
        let parent_agent = make_agent("parent-worker", None, None);
        let child_agent = make_agent("child-worker", None, None);
        let parent_execution = make_parent_execution_with_tenant(parent_agent.id, "u-abc123");
        let agents = Arc::new(InMemoryAgentRepository::new());
        for agent in [&parent_agent, &child_agent] {
            agents.save_for_tenant(&tenant, agent).await.unwrap();
        }
        let slow = Arc::new(SlowCopy::default());
        let repo = Arc::new(OwnedElsewhere {
            inner: InMemoryExecutionRepository::new(),
            owner: None,
            requested: std::sync::atomic::AtomicBool::new(false),
            completes_meanwhile: std::sync::atomic::AtomicBool::new(false),
            slow_end: Some(slow.clone()),
        });
        repo.save_for_tenant(&tenant, &parent_execution)
            .await
            .unwrap();
        let service = Arc::new(StandardExecutionService::new(
            agents,
            Arc::new(TestVolumeService {
                volumes: HashMap::new(),
            }),
            Arc::new(Supervisor::new(Arc::new(TestRuntime::default()))),
            repo.clone(),
            Arc::new(EventBus::with_default_capacity()),
            Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
        ));
        let child_id = service
            .start_child_execution(
                child_agent.id,
                ExecutionInput {
                    intent: Some("test".to_string()),
                    input: serde_json::json!({}),
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                },
                parent_execution.id,
            )
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), slow.begun.notified())
            .await
            .expect("the child's agent is done and its end is being written");

        let node = service.clone();
        let stop =
            tokio::spawn(async move { node.drain(std::time::Duration::from_secs(10)).await });
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        assert!(!stop.is_finished(), "the node did not wait for the child");
        slow.may_end.notify_one();
        stop.await.unwrap();

        let child = repo
            .find_by_id_for_tenant(&tenant, child_id)
            .await
            .unwrap()
            .expect("the child is recorded");
        assert_eq!(child.status, ExecutionStatus::Completed);
    }

    /// ADR-152 D5.2: when a write finds an execution adopted from under
    /// this node, the fence handler cancels that execution's token, which
    /// stops its supervisor and removes its container; no other run is
    /// touched.
    #[tokio::test]
    async fn the_fence_handler_stops_the_fenced_execution_only() {
        let service = StandardExecutionService::new(
            Arc::new(InMemoryAgentRepository::new()),
            Arc::new(TestVolumeService {
                volumes: HashMap::new(),
            }),
            Arc::new(Supervisor::new(Arc::new(TestRuntime::default()))),
            Arc::new(InMemoryExecutionRepository::new()),
            Arc::new(EventBus::new(16)),
            Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
        );
        let (fenced, other) = (ExecutionId::new(), ExecutionId::new());
        let (fenced_token, other_token) = (CancellationToken::new(), CancellationToken::new());
        service
            .cancellation_tokens
            .insert(fenced, fenced_token.clone());
        service
            .cancellation_tokens
            .insert(other, other_token.clone());

        let handler = service.fence_handler();
        handler(fenced);
        handler(ExecutionId::new());

        assert!(
            fenced_token.is_cancelled(),
            "the fenced run's supervisor is told to stop"
        );
        assert!(!other_token.is_cancelled(), "another run keeps going");
    }

    mod deny_by_default_orchestrator_2 {
        use super::*;
        include!("deny_by_default_orchestrator_2_execution_tests.rs");
    }
}

/// The refusal of a run started by another run (a child, or a workflow's
/// agent state) whose own choice for `server` names a binding its parent
/// did not choose (Zaru ADR-0071 D3: it never widens its parent's choice).
pub fn child_widens_sentence(server: &str) -> String {
    format!(
        "A run started by another run can only use connections that run chose; the connection chosen for '{server}' is not one of them."
    )
}

/// How long the copy of the files a run made may hold back the run's end.
const KEEP_MADE_FILES_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

struct ExecutionMonitor {
    execution_id: ExecutionId,
    agent_id: AgentId,
    tenant_id: TenantId,
    repository: Arc<dyn ExecutionRepository>,
    event_bus: Arc<EventBus>,
}

/// Reads a declared output through the FSAL, authorised as the execution
/// itself and routed per volume backend, exactly as the container's NFS reads
/// are (AEGIS ADR-005, Update of 2026-10-06, O2).
struct FsalOutputReader {
    fsal: Arc<crate::domain::fsal::AegisFSAL>,
}

#[async_trait]
impl DeclaredOutputReader for FsalOutputReader {
    async fn read_head(
        &self,
        location: &OutputLocation,
        head_len: usize,
    ) -> std::result::Result<Option<OutputHead>, String> {
        use crate::domain::fsal::{AegisFileHandle, FsalError};
        use crate::domain::storage::{FileType, StorageError};

        let not_found = |error: &FsalError| {
            matches!(
                error,
                FsalError::Storage(StorageError::FileNotFound(_) | StorageError::NotFound(_))
            )
        };
        let attributes = match self
            .fsal
            .getattr(
                location.execution_id,
                location.volume_id,
                &location.path_in_volume,
                location.container_uid,
                location.container_gid,
                location.workflow_execution_id,
            )
            .await
        {
            Ok(attributes) => attributes,
            Err(error) if not_found(&error) => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        if attributes.file_type != FileType::File {
            return Ok(None);
        }
        let length = head_len.min(usize::try_from(attributes.size).unwrap_or(usize::MAX));
        let head = if length == 0 {
            Vec::new()
        } else {
            let policy = FsalAccessPolicy {
                read: vec!["/**".to_string()],
                write: Vec::new(),
            };
            // As the execution first; a workflow's workspace volume answers
            // to the workflow execution that owns it.
            let as_execution = AegisFileHandle::new(
                location.execution_id,
                location.volume_id,
                &location.path_in_volume,
            );
            match self
                .fsal
                .read(&as_execution, &location.path_in_volume, &policy, 0, length)
                .await
            {
                Ok(head) => head,
                Err(FsalError::UnauthorizedAccess { .. })
                    if location.workflow_execution_id.is_some() =>
                {
                    let as_workflow = AegisFileHandle::new_for_workflow(
                        location.workflow_execution_id.unwrap_or_default(),
                        location.volume_id,
                        &location.path_in_volume,
                    );
                    self.fsal
                        .read(&as_workflow, &location.path_in_volume, &policy, 0, length)
                        .await
                        .map_err(|error| error.to_string())?
                }
                Err(error) => return Err(error.to_string()),
            }
        };
        Ok(Some(OutputHead {
            size_bytes: attributes.size,
            head,
            content_type: crate::application::file_operations_service::guess_content_type(
                &location.path_in_volume,
            ),
        }))
    }
}

impl ExecutionMonitor {
    /// Store `results` on the iteration, so that `Iteration.validation_results`
    /// is populated.
    async fn store_validation_results(
        &self,
        iteration: u8,
        results: &crate::domain::validation::ValidationResults,
    ) {
        if let Ok(Some(mut exec)) = self
            .repository
            .find_by_id_for_tenant(&self.tenant_id, self.execution_id)
            .await
        {
            if let Err(e) = exec.store_validation_results(iteration, results.clone()) {
                tracing::warn!(
                    "Failed to store validation results for execution {} iteration {}: {}",
                    self.execution_id,
                    iteration,
                    e
                );
            } else {
                let _ = self
                    .repository
                    .save_for_tenant(&self.tenant_id, &exec)
                    .await;
            }
        }
    }
}

#[async_trait]
impl SupervisorObserver for ExecutionMonitor {
    async fn on_iteration_start(&self, iteration: u8, action: &str) {
        let now = Utc::now();

        metrics::counter!("aegis_execution_iterations_total").increment(1);

        // Update DB
        if let Ok(Some(mut exec)) = self
            .repository
            .find_by_id_for_tenant(&self.tenant_id, self.execution_id)
            .await
        {
            {
                let _ = exec.start_iteration(action.to_string());
            }
            let _ = self
                .repository
                .save_for_tenant(&self.tenant_id, &exec)
                .await;
        }
        // Emit Event
        self.event_bus
            .record_execution_event(ExecutionEvent::IterationStarted {
                execution_id: self.execution_id,
                agent_id: self.agent_id,
                iteration_number: iteration,
                action: action.to_string(),
                started_at: now,
            })
            .await;
    }

    async fn on_console_output(&self, iteration: u8, stream: &str, content: &str) {
        let now = Utc::now();
        self.event_bus
            .record_execution_event(ExecutionEvent::ConsoleOutput {
                execution_id: self.execution_id,
                agent_id: self.agent_id,
                iteration_number: iteration,
                stream: stream.to_string(),
                content: if stream == "stdout" {
                    crate::domain::agent_output::shown_in_an_event(content)
                } else {
                    content.to_string()
                },
                timestamp: now,
            })
            .await;
    }

    async fn on_iteration_complete(&self, iteration: u8, output: &str, _exit_code: i64) {
        let now = Utc::now();
        if let Ok(Some(mut exec)) = self
            .repository
            .find_by_id_for_tenant(&self.tenant_id, self.execution_id)
            .await
        {
            exec.complete_iteration(output.to_string());
            let _ = self
                .repository
                .save_for_tenant(&self.tenant_id, &exec)
                .await;
        }
        self.event_bus
            .publish_execution_event(ExecutionEvent::IterationCompleted {
                execution_id: self.execution_id,
                agent_id: self.agent_id,
                iteration_number: iteration,
                output: output.to_string(),
                completed_at: now,
            });
    }

    async fn on_iteration_fail(&self, iteration: u8, error: &str) {
        let now = Utc::now();
        // Map string error to IterationError
        let iter_error = crate::domain::execution::IterationError {
            message: error.to_string(),
            details: None,
        };

        // The refinement the next try is given, where the iteration has one
        // (its `code_changes`, recorded by the inner loop before the try
        // failed); otherwise the empty diff.
        let mut refinement = None;
        // The history the next try is opened from, where the iteration ran
        // out of its budget (AEGIS ADR-141, Update of 2026-10-14, R2).
        let mut constructed = None;
        if let Ok(Some(mut exec)) = self
            .repository
            .find_by_id_for_tenant(&self.tenant_id, self.execution_id)
            .await
        {
            exec.fail_iteration(iter_error.clone());
            let failed = exec.iterations().iter().find(|i| i.number == iteration);
            refinement = failed.and_then(|i| i.code_changes.clone());
            constructed = failed
                .and_then(|i| i.exhausted.as_ref())
                .and_then(|e| e.constructed.clone());
            let _ = self
                .repository
                .save_for_tenant(&self.tenant_id, &exec)
                .await;
        }

        self.event_bus
            .publish_execution_event(ExecutionEvent::IterationFailed {
                execution_id: self.execution_id,
                agent_id: self.agent_id,
                iteration_number: iteration,
                error: iter_error,
                failed_at: now,
            });

        // Emit RefinementApplied to signal that a retry/refinement cycle is about to begin.
        // code_diff is the iteration's refinement where it has one, else empty; Cortex fields
        // will be populated once the Cortex gRPC interface returns pattern metadata.
        self.event_bus
            .publish_execution_event(ExecutionEvent::RefinementApplied {
                execution_id: self.execution_id,
                agent_id: self.agent_id,
                iteration_number: iteration,
                code_diff: refinement.unwrap_or(crate::domain::execution::CodeDiff {
                    file_path: String::new(),
                    diff: String::new(),
                }),
                applied_at: now,
                cortex_pattern_id: None,
                cortex_pattern_category: None,
                cortex_success_score: None,
                cortex_solution_approach: None,
                constructed,
            });
    }

    async fn on_iteration_exhausted(
        &self,
        iteration: u8,
        by: crate::domain::execution::ExhaustedBy,
    ) {
        if let Ok(Some(mut exec)) = self
            .repository
            .find_by_id_for_tenant(&self.tenant_id, self.execution_id)
            .await
        {
            let constructed = crate::domain::execution::ConstructedHistory::after(
                exec.iterations(),
                iteration,
                Utc::now(),
            );
            if exec
                .store_constructed_history(
                    iteration,
                    crate::domain::execution::Exhaustion {
                        by,
                        constructed: Some(constructed),
                    },
                )
                .is_ok()
            {
                let _ = self
                    .repository
                    .save_for_tenant(&self.tenant_id, &exec)
                    .await;
            }
        }
    }

    async fn on_instance_spawned(
        &self,
        iteration: u8,
        instance_id: &crate::domain::runtime::InstanceId,
    ) {
        let now = Utc::now();
        self.event_bus
            .publish_execution_event(ExecutionEvent::InstanceSpawned {
                execution_id: self.execution_id,
                agent_id: self.agent_id,
                iteration_number: iteration,
                instance_id: instance_id.clone(),
                spawned_at: now,
            });
    }

    async fn on_instance_terminated(
        &self,
        iteration: u8,
        instance_id: &crate::domain::runtime::InstanceId,
    ) {
        let now = Utc::now();
        self.event_bus
            .publish_execution_event(ExecutionEvent::InstanceTerminated {
                execution_id: self.execution_id,
                agent_id: self.agent_id,
                iteration_number: iteration,
                instance_id: instance_id.clone(),
                terminated_at: now,
            });
    }

    async fn on_outputs_verified(
        &self,
        iteration: u8,
        produced: &[crate::domain::execution::ProducedFile],
    ) {
        if let Ok(Some(mut exec)) = self
            .repository
            .find_by_id_for_tenant(&self.tenant_id, self.execution_id)
            .await
        {
            if let Err(e) = exec.store_produced_files(iteration, produced.to_vec()) {
                tracing::warn!(
                    "Failed to store produced files for execution {} iteration {}: {}",
                    self.execution_id,
                    iteration,
                    e
                );
            }
            let _ = self
                .repository
                .save_for_tenant(&self.tenant_id, &exec)
                .await;
        }
    }

    async fn on_outputs_missing(&self, iteration: u8, output: &str, reason: &str) {
        // The iteration keeps what the model answered, then fails (O2).
        if let Ok(Some(mut exec)) = self
            .repository
            .find_by_id_for_tenant(&self.tenant_id, self.execution_id)
            .await
        {
            exec.record_iteration_output(output.to_string());
            let _ = self
                .repository
                .save_for_tenant(&self.tenant_id, &exec)
                .await;
        }
        self.on_iteration_fail(iteration, reason).await;
    }

    async fn on_validation_complete(
        &self,
        iteration: u8,
        results: &crate::domain::validation::ValidationResults,
        passed: bool,
    ) {
        // Derive score + confidence from the pipeline result for the event payload.
        // Prefer the last validator's raw score for richness; fall back to a
        // binary 1.0/0.0 based on `passed`.
        let (score, confidence) = match results.last_gradient() {
            Some(g) => (g.score, g.confidence),
            None => (if passed { 1.0 } else { 0.0 }, 1.0),
        };

        self.event_bus
            .publish_execution_event(ExecutionEvent::Validation(
                crate::domain::events::ValidationEvent::GradientValidationPerformed {
                    execution_id: self.execution_id,
                    agent_id: self.agent_id,
                    iteration_number: iteration,
                    score,
                    confidence,
                    validated_at: Utc::now(),
                },
            ));

        self.store_validation_results(iteration, results).await;
    }

    async fn on_validation_stopped(
        &self,
        iteration: u8,
        results: &crate::domain::validation::ValidationResults,
    ) {
        self.store_validation_results(iteration, results).await;
    }
}

/// What an agent's `input_schema` is checked against (ADR-092 D7): a direct
/// caller's input as given, or a workflow state's own input.
enum SchemaInstance<'a> {
    Direct(&'a JsonValue),
    WorkflowState(JsonValue),
}

impl SchemaInstance<'_> {
    fn value(&self) -> &JsonValue {
        match self {
            Self::Direct(value) => value,
            Self::WorkflowState(value) => value,
        }
    }
}

impl StandardExecutionService {
    /// Extract structured user input from `ExecutionInput.input` (ADR-092).
    ///
    /// Returns a `serde_json::Value` preserving the original structure so that
    /// Handlebars can resolve `{{input}}` (string) or `{{input.KEY}}`
    /// (dot-notation into objects) natively.
    ///
    /// Priority order:
    /// 1. Direct string → return as `Value::String`
    /// 2. Object with `workflow_input` key → return that value as-is
    /// 3. Object with `input` key → return that value as-is
    /// 4. Any other object → return the entire object as-is
    /// 5. Null → error
    /// 6. Other scalars → return as-is
    fn extract_user_input(input: &serde_json::Value) -> Result<serde_json::Value> {
        match input {
            // Direct string value — pass through
            serde_json::Value::String(_) => Ok(input.clone()),

            // Object — check for special keys in priority order
            serde_json::Value::Object(map) => {
                // Priority 1: workflow_input (from WorkflowEngine)
                if let Some(value) = map.get("workflow_input") {
                    if value.is_null() {
                        return Err(ExecutionError::InvalidExecutionInput(
                            "workflow_input value cannot be null".to_string(),
                        )
                        .into());
                    }
                    return Ok(value.clone());
                }

                // Priority 2: input (from CLI/direct calls)
                if let Some(value) = map.get("input") {
                    if value.is_null() {
                        return Err(ExecutionError::InvalidExecutionInput(
                            "Input value cannot be null".to_string(),
                        )
                        .into());
                    }
                    return Ok(value.clone());
                }

                // Fallback: return the entire object as-is (structured input)
                Ok(input.clone())
            }

            // Null or empty
            serde_json::Value::Null => Err(ExecutionError::InvalidExecutionInput(
                "Input is null or empty".to_string(),
            )
            .into()),

            // Other types (bool, number, array): return as-is
            _ => Ok(input.clone()),
        }
    }

    /// The value an agent's `input_schema` is checked against (ADR-092 D7).
    ///
    /// A workflow state's agent (an Agent or ParallelAgents state through the
    /// gRPC entry, which the Temporal worker calls) carries the state's own
    /// input under `workflow_input`, beside the blackboard (`context_overrides`)
    /// and the tenant; that input is what `extract_user_input` hands the agent,
    /// so it is what the schema is checked against, never the wrapper. The
    /// worker renders every state input as text, so text that is a JSON object
    /// is checked as that object. Any other execution input (a direct caller's)
    /// is checked as given.
    fn input_schema_instance(input: &JsonValue) -> Result<SchemaInstance<'_>> {
        if input.get("workflow_input").is_none() {
            return Ok(SchemaInstance::Direct(input));
        }
        let state_input = Self::extract_user_input(input)?;
        if let JsonValue::String(text) = &state_input {
            if let Ok(object @ JsonValue::Object(_)) = serde_json::from_str::<JsonValue>(text) {
                return Ok(SchemaInstance::WorkflowState(object));
            }
        }
        Ok(SchemaInstance::WorkflowState(state_input))
    }

    /// Why a declared tool that is not in the `ToolRouter` index stops the
    /// start, or `None` when it is a tool of one of the node's remote servers.
    ///
    /// A remote tool is `<server>.<tool>` with `<server>` named in
    /// `seal_gateway.remote_servers`, by the rule the call is routed by
    /// (`tool_invocation_service::gateway`). It passes here: whether its call
    /// is made is decided at the call, by the agent's security context and
    /// the person's granted binding, else `CREDENTIAL_BINDING_REQUIRED`
    /// (AEGIS ADR-132 H3, Update (6)). With no `seal_gateway` the refusal is
    /// the one this check has always given.
    fn undeclarable_tool(
        tool: &str,
        seal_gateway: Option<&crate::domain::node_config::SealGatewayConfig>,
    ) -> Option<String> {
        let unavailable = format!(
            "Agent requested tool '{tool}' but it is not available in the current node configuration"
        );
        let Some(gateway) = seal_gateway else {
            return Some(format!("{unavailable}."));
        };
        let servers = gateway.remote_servers.join(", ");
        match tool.split_once('.') {
            Some((server, name))
                if !name.is_empty() && gateway.remote_servers.iter().any(|s| s == server) =>
            {
                None
            }
            Some((server, _)) => Some(format!(
                "{unavailable}: it is no tool of this node, and '{server}' is not one of its \
                 remote servers (seal_gateway.remote_servers: [{servers}])."
            )),
            None => Some(format!(
                "{unavailable}: it is no tool of this node, and it names no remote server \
                 (a remote server's tool is '<server>.<tool>'; seal_gateway.remote_servers: \
                 [{servers}])."
            )),
        }
    }

    /// Whether a JSON Schema admits only objects at its root (`type: object`,
    /// or a type list naming `object` and not `string`).
    fn schema_wants_object(schema: &JsonValue) -> bool {
        match schema.get("type") {
            Some(JsonValue::String(kind)) => kind == "object",
            Some(JsonValue::Array(kinds)) => {
                kinds.iter().any(|k| k == "object") && !kinds.iter().any(|k| k == "string")
            }
            _ => false,
        }
    }

    fn validate_context_override_keys(map: &JsonMap<String, JsonValue>) -> Result<()> {
        if let Some(key) = map.keys().find(|key| {
            Self::RESERVED_CONTEXT_OVERRIDE_KEYS
                .iter()
                .any(|reserved| reserved == key)
        }) {
            return Err(ExecutionError::InvalidExecutionInput(format!(
                "Context override key '{key}' is reserved and cannot be overridden"
            ))
            .into());
        }

        Ok(())
    }

    /// The outputs a caller declares for one execution: the reserved key
    /// `outputs` of its input, each `{path, min_bytes?, magic?}` (AEGIS
    /// ADR-005, Update of 2026-10-06, O1), refused as the manifest's are.
    fn caller_outputs(
        payload: &serde_json::Value,
    ) -> Result<Vec<crate::domain::agent::DeclaredOutput>> {
        let Some(outputs) = payload.get("outputs") else {
            return Ok(Vec::new());
        };
        let outputs: Vec<crate::domain::agent::DeclaredOutput> =
            serde_json::from_value(outputs.clone()).map_err(|e| {
                ExecutionError::InvalidExecutionInput(format!(
                    "input.outputs must be a list of {{path, min_bytes, magic}}: {e}"
                ))
            })?;
        if let Some(refusal) = outputs.iter().find_map(|output| output.refusal()) {
            return Err(
                ExecutionError::InvalidExecutionInput(format!("input.outputs: {refusal}")).into(),
            );
        }
        Ok(outputs)
    }

    /// The input as the agent's `input_schema` sees it: without the caller's
    /// reserved `outputs`, `contexts`, `conversation_id` and `profile`, which
    /// are the platform's, not the agent's (Zaru ADR-0055 D14 for
    /// `contexts`; AEGIS ADR-126, Update of 2026-10-07 (2), clause 3 for
    /// `conversation_id`; AEGIS ADR-140 D6 for `profile`).
    fn without_caller_outputs(payload: &JsonValue) -> std::borrow::Cow<'_, JsonValue> {
        match payload {
            JsonValue::Object(map)
                if map.contains_key("outputs")
                    || map.contains_key(crate::domain::execution::STARTED_FROM_INPUT_KEY)
                    || map.contains_key(crate::domain::execution::CONTEXTS_INPUT_KEY)
                    || map.contains_key(crate::domain::git_repo::REPOSITORIES_INPUT_KEY)
                    || map.contains_key(crate::domain::execution::CONVERSATION_INPUT_KEY)
                    || map.contains_key(crate::domain::execution::PROFILE_INPUT_KEY)
                    || map.contains_key(crate::domain::execution::PROFILE_BOUNDS_INPUT_KEY)
                    || map.contains_key(crate::domain::execution::INPUT_CHOOSER_UNKNOWN_KEY) =>
            {
                let mut map = map.clone();
                map.remove(crate::domain::execution::INPUT_CHOOSER_UNKNOWN_KEY);
                map.remove(crate::domain::execution::PROFILE_BOUNDS_INPUT_KEY);
                map.remove("outputs");
                map.remove(crate::domain::execution::STARTED_FROM_INPUT_KEY);
                map.remove(crate::domain::execution::CONTEXTS_INPUT_KEY);
                map.remove(crate::domain::git_repo::REPOSITORIES_INPUT_KEY);
                map.remove(crate::domain::execution::CONVERSATION_INPUT_KEY);
                map.remove(crate::domain::execution::PROFILE_INPUT_KEY);
                std::borrow::Cow::Owned(JsonValue::Object(map))
            }
            _ => std::borrow::Cow::Borrowed(payload),
        }
    }

    /// The input without the reserved `contexts` (Zaru ADR-0055 D14),
    /// `repositories` (AEGIS ADR-136 G3) and `conversation_id` (AEGIS
    /// ADR-126, Update of 2026-10-07 (2), clause 3) and `profile` (AEGIS
    /// ADR-140 D6): the rendered prompt never carries the dispatch's binding
    /// choices, the run's repositories, the conversation it was started from
    /// or its profile.
    fn without_contexts(payload: &JsonValue) -> std::borrow::Cow<'_, JsonValue> {
        match payload {
            JsonValue::Object(map)
                if map.contains_key(crate::domain::execution::CONTEXTS_INPUT_KEY)
                    || map.contains_key(crate::domain::execution::STARTED_FROM_INPUT_KEY)
                    || map.contains_key(crate::domain::git_repo::REPOSITORIES_INPUT_KEY)
                    || map.contains_key(crate::domain::execution::CONVERSATION_INPUT_KEY)
                    || map.contains_key(crate::domain::execution::PROFILE_INPUT_KEY)
                    || map.contains_key(crate::domain::execution::PROFILE_BOUNDS_INPUT_KEY)
                    || map.contains_key(crate::domain::execution::INPUT_CHOOSER_UNKNOWN_KEY) =>
            {
                let mut map = map.clone();
                map.remove(crate::domain::execution::INPUT_CHOOSER_UNKNOWN_KEY);
                map.remove(crate::domain::execution::PROFILE_BOUNDS_INPUT_KEY);
                map.remove(crate::domain::execution::STARTED_FROM_INPUT_KEY);
                map.remove(crate::domain::execution::CONTEXTS_INPUT_KEY);
                map.remove(crate::domain::git_repo::REPOSITORIES_INPUT_KEY);
                map.remove(crate::domain::execution::CONVERSATION_INPUT_KEY);
                map.remove(crate::domain::execution::PROFILE_INPUT_KEY);
                std::borrow::Cow::Owned(JsonValue::Object(map))
            }
            _ => std::borrow::Cow::Borrowed(payload),
        }
    }

    fn extract_context_overrides(
        payload: &serde_json::Value,
    ) -> Result<JsonMap<String, JsonValue>> {
        let serde_json::Value::Object(map) = payload else {
            return Ok(JsonMap::new());
        };

        let overrides = map.get("context_overrides").cloned();

        match overrides {
            None | Some(JsonValue::Null) => Ok(JsonMap::new()),
            Some(JsonValue::Object(map)) => {
                Self::validate_context_override_keys(&map)?;
                Ok(map)
            }
            Some(_) => Err(ExecutionError::InvalidExecutionInput(
                "Context overrides must be a JSON object".to_string(),
            )
            .into()),
        }
    }

    /// The task text an agent's worker is given for `input` (ADR-092): the
    /// agent's prompt template rendered with `{{instruction}}`, the caller's
    /// `{{intent}}` and the structured `{{input}}`, or the caller's intent
    /// as-is when there is no structured input to render.
    ///
    /// The template receives three first-class variables:
    /// - `{{intent}}` — caller-supplied free-text (from `ExecutionInput.intent`)
    /// - `{{input}}` / `{{input.KEY}}` — structured user input
    /// - `{{instruction}}` — agent's task instruction from the manifest
    ///
    /// The template controls layout; the caller's `intent` is passed through
    /// unmodified (no hardcoded prepend logic).
    ///
    /// A workflow state's input arrives as text. Text that is a JSON object
    /// with fields gives the template those fields as `{{input.KEY}}`, as it
    /// gives `input_schema` the object (`input_schema_instance`); `{{input}}`
    /// on its own stays the text as the state wrote it.
    ///
    /// The `context_overrides` object's keys are further template variables,
    /// with one precedence: an override never replaces a first-class
    /// variable. Its `input` and `intent` keys are left out, so `{{input}}`
    /// and `{{intent}}` are always the caller's; `instruction`,
    /// `iteration_number` and `previous_error` are refused outright
    /// (`RESERVED_CONTEXT_OVERRIDE_KEYS`). A workflow's Agent state is the
    /// case this exists for: the Temporal worker sends the whole blackboard
    /// as the overrides, whose own `input` (the workflow's input object) and
    /// `intent` (the workflow's intent) are not the state's.
    ///
    /// This is the one rendering: the worker's prompt, the outer-loop judges'
    /// `task` (the supervisor's `ValidationContext.task`) and the inner-loop
    /// tool judge's `task` are all this text, the last rendered again from
    /// the persisted `ExecutionInput`, which is why the persisted copy keeps
    /// the caller's input exactly as given.
    pub(crate) fn render_task(
        input: &ExecutionInput,
        agent: &crate::domain::agent::Agent,
    ) -> Result<Option<String>> {
        let context_overrides = Self::extract_context_overrides(&input.input)?;

        // Attempt to extract structured user input.
        // The dispatch's binding choices are the platform's (Zaru ADR-0055
        // D14): the prompt never sees them.
        let user_input_result = Self::extract_user_input(&Self::without_contexts(&input.input));
        let has_input = user_input_result.is_ok();

        if has_input {
            const DEFAULT_PROMPT_TEMPLATE: &str = "{{instruction}}{{#if intent}}\n\nTask: {{intent}}{{/if}}\n\nUser: {{input}}\nAgent:";

            let task_spec = agent
                .manifest
                .spec
                .task
                .as_ref()
                .ok_or(ExecutionError::MissingPromptTemplate)?;

            let prompt_template = task_spec
                .prompt_template
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_PROMPT_TEMPLATE);

            let agent_instruction = task_spec
                .instruction
                .as_ref()
                .or(agent.manifest.metadata.description.as_ref())
                .map(|s| s.as_str())
                .unwrap_or("");

            let mut user_input = user_input_result?;

            // ADR-113: Surface dispatch attachments inside the input JSON so the
            // agent's LLM can reference `input.attachments` directly. Agent
            // instructions are NOT Handlebars-rendered at runtime, so we route
            // the data through the JSON input field. The rendered prompt then
            // contains `{{input}}` substituted with a JSON object that includes
            // an `attachments` array.
            if !input.attachments.is_empty() {
                let attachments_json = serde_json::to_value(&input.attachments).map_err(|e| {
                    ExecutionError::InvalidExecutionInput(format!(
                        "failed to serialize attachments: {e}"
                    ))
                })?;
                match &mut user_input {
                    serde_json::Value::Object(obj) => {
                        obj.insert("attachments".to_string(), attachments_json);
                    }
                    other => {
                        // Non-object input (scalar string, array, etc.): wrap
                        // into an object preserving the original under `value`
                        // and adding `attachments` as a sibling. This keeps the
                        // attachments addressable as `input.attachments` in
                        // template contexts.
                        let original = std::mem::replace(other, serde_json::Value::Null);
                        let mut wrapper = serde_json::Map::new();
                        wrapper.insert("value".to_string(), original);
                        wrapper.insert("attachments".to_string(), attachments_json);
                        user_input = serde_json::Value::Object(wrapper);
                    }
                }
            }

            // Build PromptContext with intent as a first-class template variable.
            // The template controls layout — no hardcoded prepend logic.
            // A workflow state's input arrives as text. Text that is a JSON
            // object with fields gives the template those fields, as it gives
            // `input_schema` the object (`input_schema_instance`).
            let state_fields = match &user_input {
                serde_json::Value::String(text) if input.input.get("workflow_input").is_some() => {
                    match serde_json::from_str::<serde_json::Value>(text) {
                        Ok(serde_json::Value::Object(fields)) if !fields.is_empty() => Some(fields),
                        _ => None,
                    }
                }
                _ => None,
            };
            let context = PromptContext::new().instruction(agent_instruction);
            let mut context = match (state_fields, user_input) {
                (Some(fields), serde_json::Value::String(text)) => {
                    context.input_text_with_fields(text, fields)
                }
                (_, user_input) => context.input(user_input),
            }
            .iteration_number(1);

            // Pass caller's intent into the template context so `{{intent}}` resolves.
            if let Some(ref caller_intent) = input.intent {
                context = context.intent(caller_intent.clone());
            }

            // The overrides never replace the first-class variables (see the
            // doc comment): a workflow's blackboard carries its own `input`
            // and `intent`, which would otherwise win over the state's.
            context.extras = context_overrides
                .into_iter()
                .filter(|(key, _)| !Self::FIRST_CLASS_TEMPLATE_KEYS.contains(&key.as_str()))
                .collect();

            let template_engine = PromptTemplateEngine::new();
            let rendered_prompt_local = template_engine
                .render(prompt_template, &context)
                .map_err(|e| ExecutionError::PromptRenderFailed(e.to_string()))?;

            return Ok(Some(rendered_prompt_local));
        }
        // Only intent was supplied — no template to render. The worker
        // receives the caller's intent as-is.
        Ok(input.intent.clone())
    }

    /// Prepare execution input for both persistence and runtime dispatch.
    ///
    /// Returns `(persisted, runtime)`:
    /// - `persisted` is the caller's input exactly as given: its `intent`
    ///   unchanged, so it accurately represents what the user asked for, and
    ///   its `input` without the normalised `context_overrides`, so that
    ///   [`Self::render_task`] over it yields the runtime prompt again. This
    ///   is the copy stored on the `Execution` aggregate and surfaced by
    ///   introspection tools such as `aegis.task.list`.
    /// - `runtime` carries the rendered prompt ([`Self::render_task`]) on its
    ///   `intent` field and the validated `context_overrides` object in its
    ///   `input`. The supervisor reads this as the prompt to send to the LLM.
    ///   It is NEVER persisted.
    ///
    /// Conflating the two — overwriting `persisted.intent` with the rendered
    /// prompt — caused every execution by the same agent to surface the
    /// agent's static manifest instruction as its summary regardless of
    /// per-call user input.
    /// The program `agent` carries and the execution's `input` as JSON text,
    /// placed beside it in each container (AEGIS ADR-005 O7b); nothing for
    /// an agent that carries none.
    pub(crate) fn program_for(
        agent: &crate::domain::agent::Agent,
        input: &JsonValue,
    ) -> (Vec<crate::domain::agent::ProgramFile>, Option<String>) {
        match &agent.manifest.spec.program {
            Some(program) => (program.files.clone(), Some(input.to_string())),
            None => (Vec::new(), None),
        }
    }

    /// [`Self::prepare_execution_input`] in `tenant`'s turn, apart from the
    /// threads that serve everybody: the template is its author's text.
    async fn prepare_input_apart(
        tenant: &TenantId,
        input: ExecutionInput,
        agent: &crate::domain::agent::Agent,
    ) -> Result<(ExecutionInput, ExecutionInput)> {
        let agent = agent.clone();
        work_apart::run(tenant, move || Self::prepare_execution_input(input, &agent)).await?
    }

    pub(crate) fn prepare_execution_input(
        input: ExecutionInput,
        agent: &crate::domain::agent::Agent,
    ) -> Result<(ExecutionInput, ExecutionInput)> {
        let context_overrides = Self::extract_context_overrides(&input.input)?;
        let rendered_prompt = Self::render_task(&input, agent)?;

        let persisted = input.clone();

        let mut runtime = input;
        if let serde_json::Value::Object(input_obj) = &mut runtime.input {
            input_obj.insert(
                "context_overrides".to_string(),
                JsonValue::Object(context_overrides),
            );
        }
        runtime.intent = rendered_prompt;

        Ok((persisted, runtime))
    }
}

// Private execution lifecycle helpers for StandardExecutionService.
impl StandardExecutionService {
    /// AEGIS ADR-005 O6: an execution of an agent that O4 or O5 refuses today
    /// is refused at start, before any record or container, with the rule's
    /// sentence (`Execution refused: <sentence>`), so an agent deployed before
    /// the rule landed cannot run in the shape it refuses. A start carrying a
    /// `workflow_execution_id` runs in the workflow's workspace, which O5's own
    /// sentence says the volume yields to, so O5 does not refuse it (Q2); O4
    /// always does. O4 is the only clause that refuses an agent declaring no
    /// tools, and O5 the only one that refuses an agent declaring some
    /// (`tool_requirement::check`).
    fn refuse_at_start(agent: &crate::domain::agent::Agent, input: &ExecutionInput) -> Result<()> {
        let Some(refusal) = crate::domain::tool_requirement::refusal_of(agent) else {
            return Ok(());
        };
        let refused_by_o5 = !agent.manifest.spec.tools.is_empty();
        if refused_by_o5 && input.workflow_execution_id.is_some() {
            return Ok(());
        }
        Err(ExecutionError::Refused(refusal.to_string()).into())
    }

    /// Zaru ADR-0055 D5, D16: an agent declaring a required context is
    /// refused at start, before any record or container, when its dispatch
    /// chose no binding for that service (none named, or `null`).
    fn refuse_unfilled_context(
        agent: &crate::domain::agent::Agent,
        input: &ExecutionInput,
    ) -> Result<()> {
        let contexts = input.contexts();
        if let Some(unfilled) = agent
            .manifest
            .spec
            .contexts
            .iter()
            .find(|declared| declared.required && !contexts.is_filled(declared.service.trim()))
        {
            return Err(ExecutionError::Refused(format!(
                "agent '{}' requires a {} context and none was chosen",
                agent.manifest.metadata.name,
                unfilled.service.trim()
            ))
            .into());
        }
        Ok(())
    }

    /// The remote servers' former names (Carbon Forge ADR-0198, Update of
    /// 2026-10-21, R3 step 1), as `seal_gateway.remote_servers` names them;
    /// none without a gateway.
    fn former_names(&self) -> crate::domain::node_config::FormerNames {
        self.config
            .spec
            .seal_gateway
            .as_ref()
            .map(|gateway| gateway.former_names())
            .unwrap_or_default()
    }

    /// `agent` with its manifest's `spec.tools` and `spec.contexts[].service`
    /// reading each remote server by its own name (Carbon Forge ADR-0198,
    /// Update of 2026-10-21, R3 step 1).
    fn with_former_names(
        &self,
        mut agent: crate::domain::agent::Agent,
    ) -> crate::domain::agent::Agent {
        agent.manifest = self.former_names().manifest(agent.manifest);
        agent
    }

    /// Read the start's `contexts` keys by each server's own name (Carbon
    /// Forge ADR-0198, Update of 2026-10-21, R3 step 1), before any check
    /// reads them; a server chosen for twice in ways that cannot both stand
    /// refuses the start with the sentence naming both keys. A `contexts`
    /// that is not an object is left to the shape check.
    fn resolve_former_contexts(&self, input: &mut ExecutionInput) -> Result<()> {
        let names = self.former_names();
        if names.is_empty() {
            return Ok(());
        }
        let key = crate::domain::execution::CONTEXTS_INPUT_KEY;
        if let JsonValue::Object(map) = &mut input.input {
            if let Some(JsonValue::Object(contexts)) = map.get(key) {
                let resolved = names
                    .contexts(contexts.clone())
                    .map_err(ExecutionError::Refused)?;
                map.insert(key.to_string(), JsonValue::Object(resolved));
            }
        }
        Ok(())
    }

    /// `from` (a workflow execution's or a parent's input) with its
    /// recorded `contexts` read by each server's own name, as the start it
    /// is inherited by reads its own (Carbon Forge ADR-0198, Update of
    /// 2026-10-21, R3 step 1).
    fn with_former_contexts(&self, mut from: JsonValue) -> JsonValue {
        let names = self.former_names();
        if names.is_empty() {
            return from;
        }
        let key = crate::domain::execution::CONTEXTS_INPUT_KEY;
        if let JsonValue::Object(map) = &mut from {
            if let Some(JsonValue::Object(contexts)) = map.get(key) {
                if let Ok(resolved) = names.contexts(contexts.clone()) {
                    map.insert(key.to_string(), JsonValue::Object(resolved));
                }
            }
        }
        from
    }

    /// AEGIS ADR-132 Update (13) S11a, S11l: a reserved `contexts` of any
    /// shape but S11a's refuses the start, on every path, the HTTP execute
    /// route's (which inserts the value unchecked) included.
    fn refuse_malformed_contexts(input: &ExecutionInput) -> Result<()> {
        if let Some(contexts) = input
            .input
            .get(crate::domain::execution::CONTEXTS_INPUT_KEY)
        {
            crate::domain::execution::check_contexts_shape(contexts)
                .map_err(|sentence| ExecutionError::Refused(sentence.to_string()))?;
        }
        Ok(())
    }

    /// AEGIS ADR-132 Update (13) S11f, S11l: before any record or
    /// container, every binding of every chosen set is checked once as Zaru
    /// ADR-0055 D15 checks a chosen binding (the person's own, in the
    /// tenant, of the provider its key names, Active); the first that fails
    /// refuses the start, named by its first eight hex digits (a binding
    /// that fails is never among the person's active ones, so it has no
    /// other name); one that was deleted is said to be (Zaru ADR-0085
    /// S10). A key the node does not know is checked the same. With
    /// no source wired, the call-time check alone stands.
    async fn refuse_unusable_contexts(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        input: &ExecutionInput,
    ) -> Result<()> {
        let Some(source) = self.context_bindings.get() else {
            return Ok(());
        };
        for (service, choice) in input.contexts().servers() {
            let crate::domain::execution::ServerChoice::Bindings(chosen) = choice else {
                continue;
            };
            let usable = match person {
                Some(person) => source
                    .context_bindings(tenant_id, person, service)
                    .await
                    .context("reading the bindings a start's dispatch chose")?,
                None => Vec::new(),
            };
            if let Some(unusable) = chosen
                .iter()
                .find(|id| !usable.iter().any(|binding| &binding.id == *id))
            {
                let gone = source
                    .is_gone(unusable)
                    .await
                    .context("reading whether a chosen binding was deleted")?;
                let why = if gone {
                    "no longer exists"
                } else {
                    "is not an active credential of yours for it"
                };
                return Err(ExecutionError::Refused(format!(
                    "context '{}' chosen for {service} {why}",
                    crate::application::credential_service::binding_digits(unusable)
                ))
                .into());
            }
        }
        Ok(())
    }

    /// Keep `from`'s dispatch choices on `input` when it carries none of its
    /// own (Zaru ADR-0055 D14): an agent state takes its workflow
    /// execution's, a child its parent's, as each takes its person. A
    /// choice of its own never widens `from`'s (Zaru ADR-0071 D3): server by
    /// server it names only bindings `from` chose, or `null`; anything wider
    /// refuses the start with [`child_widens_sentence`]. With no `from` (a
    /// run started on its own) there is nothing to inherit or to widen.
    fn inherit_contexts(input: &mut ExecutionInput, from: Option<&JsonValue>) -> Result<()> {
        use crate::domain::execution::{ExecutionContexts, ServerChoice};
        let key = crate::domain::execution::CONTEXTS_INPUT_KEY;
        let Some(from) = from else {
            return Ok(());
        };
        if let Some(own) = input.input.get(key) {
            let parent = ExecutionContexts::from_value(from.get(key));
            let child = ExecutionContexts::from_value(Some(own));
            for (server, choice) in child.servers() {
                let within = match (choice, parent.server(server)) {
                    (ServerChoice::NotGiven | ServerChoice::None, _) => true,
                    (ServerChoice::Bindings(chosen), ServerChoice::Bindings(allowed)) => {
                        chosen.iter().all(|id| allowed.contains(id))
                    }
                    (ServerChoice::Bindings(_), _) => false,
                };
                if !within {
                    return Err(ExecutionError::Refused(child_widens_sentence(server)).into());
                }
            }
            return Ok(());
        }
        let Some(contexts) = from.get(key) else {
            return Ok(());
        };
        if let JsonValue::Object(map) = &mut input.input {
            map.insert(key.to_string(), contexts.clone());
        }
        Ok(())
    }

    /// Keep `from`'s conversation on `input` when it carries none of its own
    /// (AEGIS ADR-126, Update of 2026-10-07 (2), clause 3): an agent state
    /// takes its workflow execution's, a child its parent's, as each takes
    /// its contexts.
    fn inherit_conversation(input: &mut ExecutionInput, from: Option<&JsonValue>) {
        let key = crate::domain::execution::CONVERSATION_INPUT_KEY;
        let Some(conversation) = from.and_then(|from| from.get(key)) else {
            return;
        };
        if let JsonValue::Object(map) = &mut input.input {
            map.entry(key.to_string())
                .or_insert_with(|| conversation.clone());
        }
    }

    /// Say on a child's `input` that who chose it is not known when that holds
    /// for its `parent` (AEGIS ADR-164, zaru Q-127): the parent says so
    /// itself, or its workflow run does, or that run cannot be read. The
    /// child's own record says it, because its link to the parent ends when
    /// the parent is deleted.
    async fn inherit_input_chooser(
        &self,
        tenant_id: &TenantId,
        input: &mut ExecutionInput,
        parent: &Execution,
    ) {
        let unknown = parent.input.input_chooser_unknown()
            || match parent.input.workflow_execution_id {
                Some(run) => {
                    let run = match &self.workflow_executions {
                        Some(runs) => runs
                            .find_by_id_for_tenant(tenant_id, ExecutionId(run))
                            .await
                            .ok()
                            .flatten(),
                        None => None,
                    };
                    run.is_none_or(|run| {
                        run.input_chooser() == crate::domain::workflow::InputChooser::Unknown
                    })
                }
                None => false,
            };
        if !unknown {
            return;
        }
        if !input.input.is_object() {
            let original = std::mem::replace(&mut input.input, JsonValue::Null);
            input.input = serde_json::json!({ "input": original });
        }
        if let JsonValue::Object(map) = &mut input.input {
            map.insert(
                crate::domain::execution::INPUT_CHOOSER_UNKNOWN_KEY.to_string(),
                JsonValue::Bool(true),
            );
        }
    }

    /// Keep `from`'s profile on `input` when it carries none of its own
    /// (AEGIS ADR-140 D6): an agent state takes its workflow execution's, a
    /// child its parent's, as each takes its contexts.
    fn inherit_profile(input: &mut ExecutionInput, from: Option<&JsonValue>) {
        use crate::domain::execution::ProfileChain;
        let Some(from) = from else {
            return;
        };
        // A value that cannot be read is left for the start to refuse.
        let (Ok(inherited), Ok(own)) = (
            ProfileChain::from_input(from),
            ProfileChain::from_input(&input.input),
        ) else {
            return;
        };
        if inherited.is_empty() {
            return;
        }
        let mut chain = inherited.chosen(own.primary());
        for bound in own.bounds() {
            chain = chain.narrowed_by(Some(*bound));
        }
        chain.write_into(&mut input.input);
    }

    /// AEGIS ADR-140 D6; Updates, 2026-12-13, D-b revised item 4 (d): the
    /// run's profiles, its own (the starter's, or those inherited from its
    /// workflow execution or parent) bounded by its definition's
    /// `definition`, each read as `person`'s (one of another person's, or
    /// one deleted, refuses the start with "The profile chosen for this run
    /// no longer exists."). Its `contexts` become the bindings every one of
    /// them holds, narrowed by any the input names; answers the inherited
    /// or stored bindings left out, for the start event.
    async fn resolve_profiles(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        definition: Option<uuid::Uuid>,
        input: &mut ExecutionInput,
    ) -> Result<Vec<crate::domain::execution::DroppedConnection>> {
        use crate::application::profile_chain::{resolve_start, ChainRefusal};
        let profiles = self.run_profiles.get().map(|profiles| profiles.as_ref());
        match resolve_start(profiles, tenant_id, person, definition, &mut input.input).await {
            Ok(dropped) => Ok(dropped),
            Err(ChainRefusal::Refused(sentence)) => Err(ExecutionError::Refused(sentence).into()),
            Err(failed @ ChainRefusal::Failed(_)) => Err(anyhow!("{failed}")),
        }
    }

    /// Keep `from`'s repositories on `input` when it carries none of its own
    /// (AEGIS ADR-136 G3): an agent state takes its workflow execution's, a
    /// child its parent's, as each takes its contexts.
    fn inherit_repositories(input: &mut ExecutionInput, from: Option<&JsonValue>) {
        let key = crate::domain::git_repo::REPOSITORIES_INPUT_KEY;
        let Some(repositories) = from.and_then(|from| from.get(key)) else {
            return;
        };
        if let JsonValue::Object(map) = &mut input.input {
            map.entry(key.to_string())
                .or_insert_with(|| repositories.clone());
        }
    }

    /// AEGIS ADR-136 G3: a reserved `repositories` of any other shape
    /// refuses the start, on every path, the HTTP execute route's (which
    /// inserts the value unchecked) included.
    fn refuse_malformed_repositories(input: &ExecutionInput) -> Result<()> {
        Self::requested_repositories(input).map(|_| ())
    }

    /// The repositories an input carries as a caller may give them: by
    /// binding, or by URL until the run is prepared (AEGIS ADR-141 F2a).
    fn requested_repositories(
        input: &ExecutionInput,
    ) -> Result<Vec<crate::domain::git_repo::RequestedRepository>> {
        match input
            .input
            .get(crate::domain::git_repo::REPOSITORIES_INPUT_KEY)
        {
            None => Ok(Vec::new()),
            Some(value) => crate::domain::git_repo::parse_requested_repositories(value)
                .map_err(|sentence| ExecutionError::Refused(sentence.to_string()).into()),
        }
    }

    /// The run's repositories an input carries, read as G3 admits them.
    fn run_repository_entries(
        input: &ExecutionInput,
    ) -> Result<Vec<crate::domain::git_repo::RunRepository>> {
        match input
            .input
            .get(crate::domain::git_repo::REPOSITORIES_INPUT_KEY)
        {
            None => Ok(Vec::new()),
            Some(value) => crate::domain::git_repo::parse_run_repositories(value)
                .map_err(|sentence| ExecutionError::Refused(sentence.to_string()).into()),
        }
    }

    /// An agent runs only in a workflow execution that `tenant_id` has on
    /// record: what it may use is read there. One that is named and not found
    /// refuses the start, and another tenant's is answered in the same words.
    /// A node that keeps no workflow executions has none to ask.
    async fn refuse_unrecorded_run(
        &self,
        tenant_id: &TenantId,
        named: Option<uuid::Uuid>,
    ) -> Result<()> {
        let (Some(run), Some(workflow_executions)) = (named, &self.workflow_executions) else {
            return Ok(());
        };
        let recorded = workflow_executions
            .find_by_id_for_tenant(tenant_id, ExecutionId(run))
            .await
            .context("reading the workflow execution an agent runs in")?;
        if recorded.is_some() {
            return Ok(());
        }
        Err(ExecutionError::Refused(
            "the workflow execution this agent runs in has no record, so it was not started"
                .to_string(),
        )
        .into())
    }

    /// The run an execution belongs to (AEGIS ADR-136 G4a): its root's
    /// workflow execution, or its root agent execution.
    async fn run_of(&self, execution: &Execution) -> Result<uuid::Uuid> {
        Ok(execution.run_below(&self.executions_above(execution).await?))
    }

    /// The mounts of a run's repositories in one of its agent executions
    /// (AEGIS ADR-136 G3, G4, G5). With `prepare`, the run starts here: its
    /// entries are checked, held and their work branches checked out first,
    /// and each entry's branch is written back into `input`, so every state
    /// and child reads the same one (G5a). Every refusal is G3's words.
    /// Before it is prepared, a repository named by its URL becomes a
    /// binding of the person's, counted against `identity`'s tier (AEGIS
    /// ADR-141 F2a); a run already prepared carries bindings only.
    /// A run already prepared whose record has ended (its workflow
    /// execution's, else its root agent execution's status is Completed,
    /// Failed or Cancelled) mounts nothing: its end released its
    /// repositories, and a mount would take the hold back with no later end
    /// to release it (G4).
    async fn run_repository_mounts(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        identity: Option<&UserIdentity>,
        run: uuid::Uuid,
        prepare: bool,
        input: &mut ExecutionInput,
    ) -> Result<Vec<crate::application::git_repo_service::RunMount>> {
        use crate::application::git_repo_service::RunRepositoryError;
        let requested = Self::requested_repositories(input)?;
        if requested.is_empty() {
            return Ok(Vec::new());
        }
        let Some(repositories) = self.run_repositories.get() else {
            return Err(ExecutionError::Refused(
                "this node has no git repository service, so a run cannot be given repositories"
                    .to_string(),
            )
            .into());
        };
        let refused = |e: RunRepositoryError| -> anyhow::Error {
            match e {
                RunRepositoryError::Refused(sentence) => ExecutionError::Refused(sentence).into(),
                RunRepositoryError::Failed(e) => {
                    anyhow!("preparing the run's repositories failed: {e}")
                }
            }
        };
        let entries = if prepare {
            // Zaru ADR-0071 D1 (d): a URL only through the GitHub binding the
            // run named (its profile's bindings are written there first).
            let github = input
                .contexts()
                .server(crate::application::git_repo_service::GITHUB_PROVIDER);
            let entries = repositories
                .resolve_requested(
                    tenant_id,
                    person,
                    crate::application::git_repo_service::zaru_tier_of(identity),
                    &github,
                    requested,
                )
                .await
                .map_err(refused)?;
            let filled = repositories
                .prepare_for_run(tenant_id, person, run, &entries)
                .await
                .map_err(refused)?;
            if let JsonValue::Object(map) = &mut input.input {
                map.insert(
                    crate::domain::git_repo::REPOSITORIES_INPUT_KEY.to_string(),
                    serde_json::to_value(&filled)?,
                );
            }
            filled
        } else {
            // A run already prepared carries bindings only.
            let workflow_execution = match &self.workflow_executions {
                Some(workflow_executions) => workflow_executions
                    .find_by_id_for_tenant(tenant_id, ExecutionId(run))
                    .await
                    .context("reading the run's workflow execution")?,
                None => None,
            };
            let status = match workflow_execution {
                Some(workflow_execution) => Some(workflow_execution.status),
                None => self
                    .repository
                    .find_by_id_for_tenant(tenant_id, ExecutionId(run))
                    .await
                    .context("reading the run's root execution")?
                    .map(|root| root.status),
            };
            if matches!(
                status,
                Some(
                    ExecutionStatus::Completed
                        | ExecutionStatus::Failed
                        | ExecutionStatus::Cancelled
                )
            ) {
                return Err(ExecutionError::Refused(
                    "this run has ended, so its repositories are released".to_string(),
                )
                .into());
            }
            Self::run_repository_entries(input)?
        };
        match repositories
            .mounts_for_run(tenant_id, person, run, &entries)
            .await
        {
            Ok(mounts) => Ok(mounts),
            Err(e) => {
                if prepare {
                    repositories.release_run(run);
                }
                Err(refused(e))
            }
        }
    }

    /// The workflow execution an agent runs in, read in the agent's tenant,
    /// when it carries a `workflow_execution_id` that is on record.
    async fn workflow_execution_of(
        &self,
        tenant_id: &TenantId,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<Option<crate::domain::workflow::WorkflowExecution>> {
        let (Some(workflow_execution_id), Some(workflow_executions)) =
            (workflow_execution_id, &self.workflow_executions)
        else {
            return Ok(None);
        };
        workflow_executions
            .find_by_id_for_tenant(
                tenant_id,
                crate::domain::execution::ExecutionId(workflow_execution_id),
            )
            .await
            .context("reading the workflow execution an agent runs in")
    }

    /// The input of [`Self::workflow_execution_of`].
    async fn workflow_execution_input(
        &self,
        tenant_id: &TenantId,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<Option<JsonValue>> {
        let workflow_execution = self
            .workflow_execution_of(tenant_id, workflow_execution_id)
            .await?;
        Ok(workflow_execution.map(|w| w.input))
    }

    /// A workflow execution goes by its starter: a caller who is a person or
    /// a workload ([`person_sub`]) starts an agent state only in one that
    /// `tenant_id` records as started by them. One another started, one with
    /// no starter on record and one that is not on record are answered in the
    /// same words. A service account (the Temporal worker) starts the states
    /// of every workflow, as its starter ([`Self::acting_user_sub`]).
    async fn refuse_anothers_workflow(
        &self,
        identity: Option<&UserIdentity>,
        tenant_id: &TenantId,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<()> {
        let (Some(caller), Some(run)) = (person_sub(identity), workflow_execution_id) else {
            return Ok(());
        };
        let recorded = match &self.workflow_executions {
            Some(workflow_executions) => workflow_executions
                .find_by_id_for_tenant(tenant_id, ExecutionId(run))
                .await
                .context("reading the workflow execution an agent state runs in")?,
            None => None,
        };
        if recorded.is_some_and(|w| w.initiating_user_sub.as_deref() == Some(caller.as_str())) {
            return Ok(());
        }
        Err(ExecutionError::Refused(
            "the workflow execution this agent state names is not one you started: a person \
             starts an agent state only in their own"
                .to_string(),
        )
        .into())
    }

    /// Whether an agent execution is in a run that mounts no persistent
    /// volume, and which (Carbon Forge ADR-0217 D2.4, Update of 2026-12-30):
    /// by `input` and `workload`, its own, or else by the record of the
    /// workflow execution `run`. A run with no record is an error, never one
    /// that may.
    async fn held_run(
        &self,
        tenant_id: &TenantId,
        input: &JsonValue,
        workload: Option<&crate::domain::workload_identity_exchange::WorkloadInitiator>,
        run: Option<uuid::Uuid>,
    ) -> Result<Option<crate::domain::proposed_run::HeldRun>> {
        use crate::domain::proposed_run::HeldRun;
        if let Some(held) = HeldRun::of(input, workload) {
            return Ok(Some(held));
        }
        match (self.workflow_execution_of(tenant_id, run).await?, run) {
            (Some(record), _) => Ok(HeldRun::of(
                &record.input,
                record.workload_initiator.as_ref(),
            )),
            (None, Some(run)) if self.workflow_executions.is_some() => Err(anyhow!("workflow execution {run} has no record, so whether its agents may have a persistent volume is not known")),
            (None, _) => Ok(None),
        }
    }

    /// What an agent execution is held as by what is on record: its own
    /// `input` and `workload`, or else the workflow execution `run`.
    async fn held_if_on_record(
        &self,
        tenant_id: &TenantId,
        input: &JsonValue,
        workload: Option<&crate::domain::workload_identity_exchange::WorkloadInitiator>,
        run: Option<uuid::Uuid>,
    ) -> Result<Option<crate::domain::proposed_run::HeldRun>> {
        use crate::domain::proposed_run::HeldRun;
        if let Some(held) = HeldRun::of(input, workload) {
            return Ok(Some(held));
        }
        Ok(self
            .workflow_execution_of(tenant_id, run)
            .await?
            .and_then(|run| HeldRun::of(&run.input, run.workload_initiator.as_ref())))
    }

    /// [`Self::held_run`] for what `execution` starts: by `execution` or any
    /// of `above`, every execution above it ([`Self::executions_above`]).
    async fn held_from(
        &self,
        tenant_id: &TenantId,
        execution: &Execution,
        above: &[Execution],
    ) -> Result<Option<crate::domain::proposed_run::HeldRun>> {
        for at in std::iter::once(execution).chain(above) {
            let held = self
                .held_run(
                    tenant_id,
                    &at.input.input,
                    at.workload_initiator.as_ref(),
                    at.input.workflow_execution_id,
                )
                .await?;
            if held.is_some() {
                return Ok(held);
            }
        }
        Ok(None)
    }

    /// [`Self::held_from`] by [`Self::held_if_on_record`].
    async fn held_from_if_on_record(
        &self,
        tenant_id: &TenantId,
        execution: &Execution,
        above: &[Execution],
    ) -> Result<Option<crate::domain::proposed_run::HeldRun>> {
        for at in std::iter::once(execution).chain(above) {
            let held = self
                .held_if_on_record(
                    tenant_id,
                    &at.input.input,
                    at.workload_initiator.as_ref(),
                    at.input.workflow_execution_id,
                )
                .await?;
            if held.is_some() {
                return Ok(held);
            }
        }
        Ok(None)
    }

    /// ADR-072: dual-scope — charge one execution to the person it acts for:
    /// the caller, or, for a workflow's agent state the Temporal worker
    /// starts, the workflow's starter (AEGIS ADR-100; ADR-132's Update, G2),
    /// never the service account (W95). Refused with the limit that is used
    /// up (ADR-072 §9), or as unchecked when it cannot be checked
    /// (aegis-architecture ITEM-297). Answers what was charged, or nothing
    /// when it acts for no person.
    async fn charge_person(
        &self,
        enforcer: &Arc<dyn crate::domain::rate_limit::RateLimitEnforcer>,
        resolver: &Arc<dyn crate::domain::rate_limit::RateLimitPolicyResolver>,
        identity: Option<&UserIdentity>,
        tenant_id: &TenantId,
        agent_id: AgentId,
        input: &ExecutionInput,
    ) -> Result<
        Option<(
            crate::domain::rate_limit::RateLimitScope,
            crate::domain::rate_limit::RateLimitPolicy,
        )>,
    > {
        use crate::domain::rate_limit::{
            RateLimitExceeded, RateLimitResourceType, RateLimitScope, RateLimitUnchecked,
        };

        let acting_sub = self
            .acting_user_sub(identity, tenant_id, input.workflow_execution_id)
            .await?;
        let Some(person) = rate_limited_person(identity, acting_sub.as_deref(), tenant_id) else {
            return Ok(None);
        };
        let scope = RateLimitScope::User {
            tenant_id: tenant_id.clone(),
            user_id: person.sub.clone(),
        };
        let resource_type = RateLimitResourceType::AgentExecution;
        let policy = match resolver
            .resolve_policy(&person, tenant_id, &resource_type)
            .await
        {
            Ok(policy) => policy,
            Err(e) => {
                tracing::warn!(
                    user_id = %person.sub,
                    error = %e,
                    "User-scoped rate limit policy resolution failed: the execution is refused (aegis-architecture ITEM-297)"
                );
                return Err(RateLimitUnchecked::new(resource_type, scope).into());
            }
        };
        match enforcer.check_and_increment(&scope, &policy, 1).await {
            Ok(decision) if !decision.allowed => {
                tracing::warn!(
                    user_id = %person.sub,
                    tenant_id = %tenant_id.as_str(),
                    agent_id = %agent_id,
                    bucket = ?decision.exhausted_bucket,
                    "User-scoped rate limit exceeded for AgentExecution"
                );
                // ADR-072 §9: the refusal carries its limit, so a transport
                // answers 429 with it rather than reading this sentence.
                Err(RateLimitExceeded::from_decision(&decision, &policy).into())
            }
            Ok(_) => Ok(Some((scope, policy))),
            Err(e) => {
                tracing::warn!(
                    user_id = %person.sub,
                    error = %e,
                    "User-scoped rate limit enforcement error: the execution is refused (aegis-architecture ITEM-297)"
                );
                Err(RateLimitUnchecked::new(resource_type, scope.clone()).into())
            }
        }
    }

    /// Shared implementation for `start_execution` and `start_execution_with_id`.
    /// When `imported_id` is `Some`, the execution re-uses a pre-assigned identity
    /// (cluster forwarding). When `None`, a fresh ID is generated locally.
    /// `workload` is the one the start's scope acts for; without one, the run
    /// takes its workflow run's ([`Self::acting_workload`]).
    ///
    /// The start is charged before it begins, so starts at the same moment
    /// cannot pass a limit, and the charge is given back when no execution
    /// starts.
    async fn do_start_execution(
        &self,
        imported_id: Option<ExecutionId>,
        agent_id: AgentId,
        input: ExecutionInput,
        security_context_name: String,
        identity: Option<&UserIdentity>,
        workload: Option<crate::domain::workload_identity_exchange::WorkloadInitiator>,
    ) -> Result<ExecutionId> {
        let mut charge = StartCharge::default();
        let started = self
            .start_charged(
                imported_id,
                agent_id,
                input,
                security_context_name,
                identity,
                workload,
                &mut charge,
            )
            .await;
        charge.settle().await;
        started
    }

    /// [`Self::do_start_execution`], adding to `charge` what the start is
    /// charged and keeping that once the supervisor has the execution.
    #[allow(clippy::too_many_arguments)]
    async fn start_charged(
        &self,
        imported_id: Option<ExecutionId>,
        agent_id: AgentId,
        input: ExecutionInput,
        security_context_name: String,
        identity: Option<&UserIdentity>,
        workload: Option<crate::domain::workload_identity_exchange::WorkloadInitiator>,
        charge: &mut StartCharge,
    ) -> Result<ExecutionId> {
        let execution_id = imported_id.unwrap_or_default();
        // The scopes its start was stamped with (aa ITEM-417), taken out
        // before the input is read or recorded.
        let mut input = input;
        let stamped_scopes = crate::domain::api_scope::take_key_scopes(&mut input.input);
        // A judge is part of work this node has begun, as a child run is.
        let judge = crate::application::dispatch_capability::starting_a_judge();
        let draining = || !judge && self.takes_no_new_work();
        if draining() {
            return Err(anyhow!(NodeDraining));
        }
        // On the list first, and then the look: a stop that begins meanwhile
        // either waits for this start or is seen here.
        let starting = Starting::begin(&self.starting, execution_id);
        if draining() {
            return Err(anyhow!(NodeDraining));
        }
        let tenant_id = Self::resolve_tenant_from_input(&input)?;

        // Before anything is charged, read or taken from the workflow
        // execution the request names.
        self.refuse_anothers_workflow(identity, &tenant_id, input.workflow_execution_id)
            .await?;

        // 0a. Quota check (ADR-056): enforce per-tenant concurrent execution limit.
        if let Some(quota_svc) = &self.quota_service {
            quota_svc
                .check_execution_quota(&tenant_id)
                .await
                .map_err(crate::application::tenant_quota::QuotaError::into_refusal)?;
        }

        // Before anything is charged or taken from the workflow execution.
        self.refuse_unrecorded_run(&tenant_id, input.workflow_execution_id)
            .await?;

        // 0. Rate limit check (ADR-072): enforce AgentExecution quota at tenant scope
        if let (Some(enforcer), Some(resolver)) =
            (&self.rate_limit_enforcer, &self.rate_limit_resolver)
        {
            use crate::domain::rate_limit::{
                RateLimitExceeded, RateLimitResourceType, RateLimitScope,
            };

            *charge = StartCharge::through(enforcer);
            let scope = RateLimitScope::Tenant {
                tenant_id: tenant_id.clone(),
            };

            // The tenant scope's identity: the resolver holds a tenant user to
            // the tier `tenant_id` is held to (its quotas' tier), so a Free
            // person's own tenant is held to Free (aegis-architecture W95).
            let default_identity = crate::domain::iam::UserIdentity {
                sub: "tenant-scope".to_string(),
                realm_slug: "aegis-system".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: crate::domain::iam::IdentityKind::TenantUser {
                    tenant_slug: tenant_id.as_str().to_string(),
                },
            };

            let resource_type = RateLimitResourceType::AgentExecution;

            match resolver
                .resolve_policy(&default_identity, &tenant_id, &resource_type)
                .await
            {
                Ok(policy) => match enforcer.check_and_increment(&scope, &policy, 1).await {
                    Ok(decision) if !decision.allowed => {
                        tracing::warn!(
                            tenant_id = %tenant_id.as_str(),
                            agent_id = %agent_id,
                            bucket = ?decision.exhausted_bucket,
                            "Rate limit exceeded for AgentExecution"
                        );
                        // ADR-072 §9: the refusal carries its limit, so a transport
                        // answers 429 with it rather than reading this sentence.
                        let refused = RateLimitExceeded::from_decision(&decision, &policy);
                        return Err(refused.into());
                    }
                    Err(e) => {
                        tracing::warn!(
                            tenant_id = %tenant_id.as_str(),
                            error = %e,
                            "Rate limit enforcement error: the execution is refused (aegis-architecture ITEM-297)"
                        );
                        return Err(crate::domain::rate_limit::RateLimitUnchecked::new(
                            resource_type.clone(),
                            scope.clone(),
                        )
                        .into());
                    }
                    Ok(_) => charge.add(scope.clone(), policy.clone()),
                },
                Err(e) => {
                    tracing::warn!(
                        tenant_id = %tenant_id.as_str(),
                        error = %e,
                        "Rate limit policy resolution failed: the execution is refused (aegis-architecture ITEM-297)"
                    );
                    return Err(crate::domain::rate_limit::RateLimitUnchecked::new(
                        resource_type.clone(),
                        scope.clone(),
                    )
                    .into());
                }
            }

            // A start refused at its person started nothing, so the tenant is
            // given its charge back (aegis-architecture ITEM-297).
            if let Some((scope, policy)) = self
                .charge_person(enforcer, resolver, identity, &tenant_id, agent_id, &input)
                .await?
            {
                charge.add(scope, policy);
            }
        }

        // 1. Fetch Agent
        let agent = self
            .agent_service
            .get_agent_visible(&tenant_id, agent_id)
            .await?;
        // Carbon Forge ADR-0198, Update of 2026-10-21, R3 step 1: the
        // manifest's tools and contexts read each server by its own name.
        let agent = self.with_former_names(agent);

        // AEGIS ADR-148, A10: an archived agent version stays readable, and
        // a new run naming it is refused with the name's active version. A
        // workflow's own step runs the agent its definition names.
        if agent.status == crate::domain::agent::AgentStatus::Archived
            && input.workflow_execution_id.is_none()
        {
            let active_version = match self
                .agent_service
                .lookup_agent_visible_for_tenant(&tenant_id, &agent.name)
                .await?
            {
                Some(active_id) => Some(
                    self.agent_service
                        .get_agent_visible(&tenant_id, active_id)
                        .await?
                        .manifest
                        .metadata
                        .version,
                ),
                None => None,
            };
            return Err(
                crate::domain::repository::ArchivedTarget::agent(&agent, active_version).into(),
            );
        }

        // Gap-056-7: Cross-tenant access guard.
        //
        // `get_agent_visible` may return a system-tier agent (from the `aegis-system` tenant)
        // that is globally visible. Non-system agents must belong to the requesting tenant.
        // System agents are always accessible by any authenticated tenant.
        if !agent.tenant_id.is_system() && agent.tenant_id != tenant_id {
            return Err(
                crate::domain::execution::ExecutionError::CrossTenantAccessForbidden {
                    requested_agent_tenant: agent.tenant_id.as_str().to_string(),
                    caller_tenant: tenant_id.as_str().to_string(),
                }
                .into(),
            );
        }

        // AEGIS ADR-005 O6: an agent O4 or O5 refuses is refused before anything starts.
        Self::refuse_at_start(&agent, &input)?;

        // Zaru ADR-0055 D14: an agent state with no binding choices of its
        // own takes its workflow execution's; then D16: a required context
        // left unfilled refuses the start.
        // AEGIS ADR-136 G3: so does it take its workflow execution's
        // repositories.
        // Carbon Forge ADR-0198, Update of 2026-10-21, R3 step 1: the start's
        // own choices read each server by its own name.
        self.resolve_former_contexts(&mut input)?;
        // AEGIS ADR-140 D10: a run started on its own carries one profile or
        // raw bindings, never both; an agent state takes both from its
        // workflow execution and is not asked again.
        if input.workflow_execution_id.is_none() {
            crate::domain::execution::check_profile_choice(&input.input)
                .map_err(|sentence| ExecutionError::Refused(sentence.to_string()))?;
        }
        // Carbon Forge ADR-0217 D2.4, Update of 2026-12-30: an agent of a
        // proposed or a shadow run has no persistent volume: its definition
        // declares none, and its workspace is the run's own. Which run it is in
        // is asked only where one of the two is not so.
        let declares_one = agent
            .manifest
            .spec
            .volumes
            .iter()
            .any(crate::domain::proposed_run::outlasts_its_run);
        let workspace_is_not_the_runs =
            match input.workspace_volume_id {
                None => false,
                Some(volume_id) => !self.volume_service.get_volume(volume_id).await.is_ok_and(
                    |volume| match volume.ownership {
                        VolumeOwnership::WorkflowExecution {
                            workflow_execution_id,
                        } => Some(workflow_execution_id) == input.workflow_execution_id,
                        _ => false,
                    },
                ),
            };
        if declares_one || workspace_is_not_the_runs {
            let held = self
                .held_run(
                    &tenant_id,
                    &input.input,
                    workload.as_ref(),
                    input.workflow_execution_id,
                )
                .await?;
            if let Some(held) = held {
                if let Some(sentence) =
                    held.agent_volume_refusal(&agent.name, &agent.manifest.spec.volumes)
                {
                    return Err(ExecutionError::Refused(sentence).into());
                }
                if workspace_is_not_the_runs {
                    return Err(ExecutionError::Refused(held.workspace_refusal()).into());
                }
            }
        }
        // Carbon Forge ADR-0217 D2.4, Update of 2026-12-22: an agent state of
        // a proposed or a shadow run, and an agent started from one, acts with
        // no person's profile, connections or files, so it names none and
        // takes none from its workflow execution.
        let held = self
            .held_if_on_record(
                &tenant_id,
                &input.input,
                workload.as_ref(),
                input.workflow_execution_id,
            )
            .await?;
        if let Some(sentence) = held.and_then(|held| {
            held.agent_person_refusal(
                &agent.name,
                agent.manifest.spec.profile,
                &input.input,
                &input.attachments,
            )
        }) {
            return Err(ExecutionError::Refused(sentence).into());
        }
        // Zaru ADR-0071 D3: an agent state's own choice is checked against
        // its workflow execution's whenever it has one.
        if input.workflow_execution_id.is_some()
            || input
                .input
                .get(crate::domain::execution::CONTEXTS_INPUT_KEY)
                .is_none()
            || input
                .input
                .get(crate::domain::git_repo::REPOSITORIES_INPUT_KEY)
                .is_none()
            || input
                .input
                .get(crate::domain::execution::CONVERSATION_INPUT_KEY)
                .is_none()
            || input
                .input
                .get(crate::domain::execution::PROFILE_INPUT_KEY)
                .is_none()
            || input
                .input
                .get(crate::domain::execution::PROFILE_BOUNDS_INPUT_KEY)
                .is_none()
        {
            let workflow_input = self
                .workflow_execution_input(&tenant_id, input.workflow_execution_id)
                .await?
                .map(|from| self.with_former_contexts(from));
            let workflow_input = match workflow_input {
                Some(from) if held.is_some() => {
                    Some(crate::domain::proposed_run::without_person(&from))
                }
                other => other,
            };
            Self::inherit_contexts(&mut input, workflow_input.as_ref())?;
            Self::inherit_repositories(&mut input, workflow_input.as_ref());
            // AEGIS ADR-126, Update of 2026-10-07 (2), clause 3: and so does
            // it take the conversation its workflow was started from.
            Self::inherit_conversation(&mut input, workflow_input.as_ref());
            // AEGIS ADR-140 D6: and its profile.
            Self::inherit_profile(&mut input, workflow_input.as_ref());
        }
        // AEGIS ADR-140 D6; Updates, 2026-12-13, D-b revised item 4 (d):
        // the run's profiles (the starter's or its workflow's, and the
        // agent definition's), each read as the acting person's; the run's
        // bindings are those every one holds, narrowed by any it names.
        let connections_dropped = {
            let person = self
                .acting_user_sub(identity, &tenant_id, input.workflow_execution_id)
                .await?;
            self.resolve_profiles(
                &tenant_id,
                person.as_deref(),
                agent.manifest.spec.profile,
                &mut input,
            )
            .await?
        };
        Self::refuse_malformed_contexts(&input)?;
        self.resolve_former_contexts(&mut input)?;
        Self::refuse_malformed_repositories(&input)?;
        Self::refuse_unfilled_context(&agent, &input)?;

        // AEGIS security-audits/014: a manifest's aegis-tenant-* context runs
        // only for a tenant user, whoever registered the agent; a workflow's
        // agent state, which the worker's service account starts, is judged
        // by the workflow's starter (security-audits/015).
        if let Some(manifest_context) = agent.manifest.spec.security_context.as_deref() {
            let acting_kind = self
                .acting_identity_kind(identity, &tenant_id, input.workflow_execution_id)
                .await?;
            crate::domain::security_context::refuse_tenant_context_unless_tenant_user(
                manifest_context,
                acting_kind.as_ref(),
            )
            .map_err(|refusal| ForPeople(format!("Forbidden: {refusal}")))?;
        }

        // ADR-102: Use manifest-declared security_context if present; otherwise use caller's context.
        let security_context_name = agent
            .manifest
            .spec
            .security_context
            .as_deref()
            .map(|s| s.to_string())
            .unwrap_or(security_context_name);

        // AEGIS ADR-005, Update of 2026-10-06, O1: the outputs a caller adds
        // for this execution, under the reserved key `outputs` of its input.
        // Like a dispatch's attachments, they are not the agent's own input:
        // the schema below never sees them.
        let caller_outputs = Self::caller_outputs(&input.input)?;

        // ADR-092 D7: Validate structured input against agent's declared input_schema.
        // The `intent` field is excluded from schema validation. A workflow state's
        // agent is checked against the state's own input (`input_schema_instance`);
        // any other caller's `input.input` is checked as given.
        if let Some(schema) = &agent.manifest.spec.input_schema {
            // aegis-architecture ITEM-229: local references only, nothing
            // outside the schema fetched or read.
            let schema_input = Self::without_caller_outputs(&input.input);
            let instance = Self::input_schema_instance(&schema_input)?;
            if let SchemaInstance::WorkflowState(serde_json::Value::String(_)) = &instance {
                if Self::schema_wants_object(schema) {
                    return Err(ExecutionError::InvalidExecutionInput(
                        "Input validation failed: the workflow state's input is a string, and \
                         the agent's input_schema wants an object; render the state's input \
                         as a JSON object"
                            .to_string(),
                    )
                    .into());
                }
            }
            let (schema, value) = (schema.clone(), instance.value().clone());
            let check = move || check_tenant_value(&schema, &value);
            if let Err(unmet) = work_apart::run(&tenant_id, check).await? {
                return Err(ExecutionError::InvalidExecutionInput(unmet.told("Agent")).into());
            }
        }

        // 1.5 Validate that every tool the agent declares is in the ToolRouter
        // index or belongs to one of the node's remote servers (AEGIS ADR-132):
        // a remote tool's admission is decided at its call, not here.
        if let Some(router) = &self.tool_router {
            let available_tools = router
                .list_tools()
                .await
                .context("Failed to query tool router")?;

            for req_tool in &agent.manifest.spec.tools {
                if available_tools.iter().any(|t| &t.name == req_tool) {
                    continue;
                }
                if let Some(refusal) =
                    Self::undeclarable_tool(req_tool, self.config.spec.seal_gateway.as_ref())
                {
                    return Err(ExecutionError::InvalidExecutionInput(refusal).into());
                }
            }
        }

        // AEGIS ITEM-176: a workflow workspace is the volume record the
        // request names, refused unless it is this tenant's and this run's,
        // or its person's, and mounted at the record's own storage path. A
        // path the request carries is never taken: a run's blackboard
        // reaches it.
        input.workspace_remote_path = match input.workspace_volume_id {
            Some(volume_id) => {
                let person = self
                    .acting_user_sub(identity, &tenant_id, input.workflow_execution_id)
                    .await?;
                Some(
                    self.workspace_volume_path(
                        &tenant_id,
                        volume_id,
                        input.workflow_execution_id,
                        person.as_deref(),
                    )
                    .await?,
                )
            }
            None => None,
        };

        // Extract workspace volume fields before input is consumed by prepare_execution_input.
        let workspace_volume_id = input.workspace_volume_id;
        let workspace_volume_mount_path = input.workspace_volume_mount_path.clone();
        let workspace_remote_path = input.workspace_remote_path.clone();
        let workflow_execution_id = input.workflow_execution_id;

        // 2. Prepare execution input (render prompt template if needed).
        // `persisted_input` carries the caller's untouched intent and is what
        // the Execution aggregate stores; `runtime_input` carries the
        // rendered prompt and is handed to the supervisor only.
        let (persisted_input, runtime_input) =
            Self::prepare_input_apart(&tenant_id, input, &agent).await?;
        let (program_files, program_input) = Self::program_for(&agent, &persisted_input.input);

        // 3. Create Execution Record: its cap is the agent's tries (AEGIS
        // ADR-005, Update of 2026-10-21, E1).
        let max_retries = u8::try_from(agent.manifest.tries()).unwrap_or(u8::MAX);

        // Retain a copy before `security_context_name` is moved into the Execution (ADR-088 §A8).
        let seal_security_context = security_context_name.clone();

        let mut execution = Execution::new_with_id(
            execution_id,
            agent_id,
            persisted_input.clone(),
            max_retries,
            security_context_name,
        );
        // Its judges are held to it (aa ITEM-443). A store in memory keeps
        // the run as it is given here.
        execution.tenant_id = tenant_id.clone();
        // The supervisor's bound on this execution, recorded from its first
        // save, so every record of it carries its deadline (ADR-040).
        execution.timeout_seconds = Some(agent.manifest.execution_bound_seconds());

        // Persist the acting person's sub for later recovery by the dispatch
        // gateway: never a service account's (AEGIS ADR-132's Update, G2).
        execution.initiating_user_sub = self
            .acting_user_sub(identity, &tenant_id, persisted_input.workflow_execution_id)
            .await?;
        // With the person, their identity kind, from the authenticated
        // caller only (AEGIS security-audits/014 §5, B's caveat).
        execution.initiating_user_kind = person_kind(identity);
        // The workload it was started for: its start's scope's, else the one
        // its workflow run was started by, carried to the run's agent states
        // (AEGIS ADR-164 W9). The kind is not: a workflow's agent state
        // records none (B's caveat).
        execution.workload_initiator = match workload {
            Some(workload) => Some(workload),
            None => {
                self.acting_workload(identity, &tenant_id, persisted_input.workflow_execution_id)
                    .await?
            }
        };
        // aa ITEM-417: the scopes of the key behind the start, its workflow
        // run's among them.
        execution.key_scopes = crate::domain::api_scope::narrower_scopes(
            stamped_scopes,
            self.workflow_key_scopes(identity, &tenant_id, persisted_input.workflow_execution_id)
                .await?,
        );
        // AEGIS ADR-132 Update (13) S11f: every chosen binding is the
        // person's own active one before anything is recorded.
        self.refuse_unusable_contexts(
            &tenant_id,
            execution.initiating_user_sub.as_deref(),
            &persisted_input,
        )
        .await?;

        let rest = StartRest {
            tenant_id: tenant_id.clone(),
            agent,
            agent_id,
            caller_outputs,
            seal_security_context,
            workspace_volume_id,
            workspace_volume_mount_path,
            workspace_remote_path,
            workflow_execution_id,
            persisted_input,
            runtime_input,
            program_files,
            program_input,
            max_retries,
            execution,
            judge,
            identity: identity.cloned(),
            connections_dropped,
        };
        // A root agent execution whose run is given repositories prepares
        // them first: a URL's clone, each work branch checked out, which
        // take as long as the repositories do. That runs in a task of its
        // own, after the record is saved, so the start answers the
        // execution's id at once and a caller that stops waiting never cuts
        // a preparation short; a preparation that fails fails the execution
        // with its reason.
        //
        // Either way the record is saved before the rest of the start, so a
        // start that fails after it is ended, never left pending and counted
        // against the tenant's executions (ADR-040, Update of 2026-12-12).
        if let Some(how) = self
            .workflow_run_stopped(&tenant_id, workflow_execution_id)
            .await?
        {
            return Err(ExecutionError::Refused(format!(
                "the workflow execution {how}; nothing more is started in it"
            ))
            .into());
        }
        let prepares_repositories = workflow_execution_id.is_none()
            && !Self::requested_repositories(&rest.execution.input)?.is_empty();
        let this = if prepares_repositories {
            let Some(this) = self.this.upgrade() else {
                return Err(anyhow!("the execution service was not shared"));
            };
            Some(this)
        } else {
            None
        };
        // The time of a stop was up before anything was recorded.
        if starting.token.is_cancelled() {
            return Err(anyhow!(NodeDraining));
        }
        self.repository
            .save_for_tenant(&tenant_id, &rest.execution)
            .await?;
        let token = starting.token.clone();
        let Some(this) = this else {
            if let Err(e) = self.finish_start(rest, token).await {
                return Err(self
                    .fail_unstarted(&tenant_id, execution_id, agent_id, e)
                    .await);
            }
            charge.keep();
            return Ok(execution_id);
        };
        let mut charge = std::mem::take(charge);
        tokio::spawn(async move {
            let _starting = starting;
            match this.finish_start(rest, token).await {
                Ok(()) => charge.keep(),
                Err(e) => {
                    this.fail_unstarted(&tenant_id, execution_id, agent_id, e)
                        .await;
                    charge.settle().await;
                }
            }
        });
        Ok(execution_id)
    }

    /// The storage path of the workflow workspace `volume_id` an agent state
    /// is started with (AEGIS ITEM-176): its volume record's own, and only
    /// when the record is `tenant_id`'s and is the run's, owned by its
    /// workflow execution, or a persistent volume of `person` (a workflow's
    /// declared persistent workspace, ADR-087), the one the execution acts
    /// for ([`Self::acting_user_sub`]). Anything else is refused, in the
    /// words of a volume that is not on record, before a volume is
    /// registered with the gateway or persisted.
    async fn workspace_volume_path(
        &self,
        tenant_id: &TenantId,
        volume_id: VolumeId,
        workflow_execution_id: Option<uuid::Uuid>,
        person: Option<&str>,
    ) -> Result<String> {
        let refused = || -> anyhow::Error {
            ExecutionError::Refused(format!(
                "the workspace volume {volume_id} is not this run's: an agent state mounts \
                 only its own workflow execution's workspace or a persistent volume of the \
                 person it acts for"
            ))
            .into()
        };
        let Ok(volume) = self.volume_service.get_volume(volume_id).await else {
            return Err(refused());
        };
        let the_runs = match &volume.ownership {
            VolumeOwnership::WorkflowExecution {
                workflow_execution_id: owner,
            } => Some(*owner) == workflow_execution_id,
            VolumeOwnership::Persistent { .. } => {
                crate::application::file_operations_service::open_to(&volume, person)
            }
            VolumeOwnership::Execution { .. } => false,
        };
        if &volume.tenant_id != tenant_id || !the_runs {
            return Err(refused());
        }
        use crate::domain::volume::VolumeBackend;
        Ok(match &volume.backend {
            VolumeBackend::SeaweedFS { remote_path, .. } => remote_path.clone(),
            VolumeBackend::HostPath { path } => path.to_string_lossy().into_owned(),
            VolumeBackend::OpenDal { .. } | VolumeBackend::Seal { .. } => {
                format!("/aegis/volumes/{}/{}", volume.tenant_id, volume.id)
            }
        })
    }

    /// What a start that failed says of itself, when the person can act on it:
    /// a refusal, an input that does not fit, an archived agent, a limit that
    /// was reached, or one that could not be checked just now, and any other
    /// sentence made for people.
    /// None: a fault of the platform, whose words no one is told.
    pub(crate) fn own_sentence(error: &anyhow::Error) -> Option<String> {
        use crate::domain::rate_limit::{RateLimitExceeded, RateLimitUnchecked};
        use crate::domain::repository::ArchivedTarget;
        use crate::domain::tenancy::PlanQuotaReached;
        if let Some(refused) = error.downcast_ref::<ExecutionError>() {
            return Some(match refused {
                ExecutionError::Refused(sentence)
                | ExecutionError::InvalidExecutionInput(sentence) => sentence.clone(),
                ExecutionError::CrossTenantSpawnForbidden { .. }
                | ExecutionError::CrossTenantAccessForbidden { .. } => {
                    "the agent belongs to another workspace".to_string()
                }
                other => other.to_string(),
            });
        }
        if let Some(reached) = error.downcast_ref::<PlanQuotaReached>() {
            return Some(reached.to_string());
        }
        if let Some(archived) = error.downcast_ref::<ArchivedTarget>() {
            return Some(archived.to_string());
        }
        if let Some(ForPeople(sentence)) = error.downcast_ref::<ForPeople>() {
            return Some(sentence.clone());
        }
        if let Some(unchecked) = error.downcast_ref::<RateLimitUnchecked>() {
            return Some(unchecked.to_string());
        }
        let limit = error.downcast_ref::<RateLimitExceeded>();
        limit.map(ToString::to_string)
    }

    /// Ends an execution whose start failed after its record was saved (its
    /// run's preparation, or anything after it, before the supervisor took
    /// it), on either path, in the request or in its own task: `Failed` with
    /// the reason, and `ExecutionFailed` published, which also releases the
    /// run's repositories (AEGIS ADR-136 G4). It is never left pending and
    /// counted against the tenant's executions (ADR-040, Update of
    /// 2026-12-12). Answers the error as the caller is told it: one with no
    /// sentence of its own says what the record says.
    async fn fail_unstarted(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
        agent_id: AgentId,
        error: anyhow::Error,
    ) -> anyhow::Error {
        let (reason, error) = match Self::own_sentence(&error) {
            Some(sentence) => (sentence, error),
            None => {
                let told = platform_fault_of_a_run(execution_id, &format!("{error:#}"));
                (told.clone(), error.context(ForPeople(told)))
            }
        };
        tracing::warn!(%execution_id, %reason, "an execution's start failed after its record was saved");
        let Some(mut execution) =
            unfinished_execution(self.repository.as_ref(), tenant_id, execution_id).await
        else {
            return error;
        };
        execution.fail(reason.clone());
        if end_once(self.repository.as_ref(), tenant_id, &execution).await {
            self.event_bus
                .publish_execution_event(ExecutionEvent::ExecutionFailed {
                    execution_id,
                    agent_id,
                    reason,
                    total_iterations: 0,
                    failed_at: Utc::now(),
                });
        }
        error
    }

    /// The start of an execution from its run's repositories on: prepared
    /// (or mounted, for a workflow's agent state), recorded, its SEAL
    /// session made and its container handed to the supervisor's task.
    /// `cancellation_token` stops the run from its start on.
    async fn finish_start(
        &self,
        rest: StartRest,
        cancellation_token: CancellationToken,
    ) -> Result<()> {
        let StartRest {
            tenant_id,
            agent,
            agent_id,
            caller_outputs,
            seal_security_context,
            workspace_volume_id,
            workspace_volume_mount_path,
            workspace_remote_path,
            workflow_execution_id,
            persisted_input,
            runtime_input,
            program_files,
            program_input,
            max_retries,
            mut execution,
            judge,
            identity,
            connections_dropped,
        } = rest;
        let identity = identity.as_ref();
        let execution_id = execution.id;

        // AEGIS ADR-136 G3 to G5: the run's repositories, before any record
        // or container. A root agent execution is its own run and prepares
        // them (checked, held, each work branch checked out); a workflow's
        // agent state mounts under its workflow execution's run.
        let run = workflow_execution_id.unwrap_or(execution_id.0);
        let prepares_run = workflow_execution_id.is_none();
        let person = execution.initiating_user_sub.clone();
        let repository_mounts = self
            .run_repository_mounts(
                &tenant_id,
                person.as_deref(),
                identity,
                run,
                prepares_run,
                &mut execution.input,
            )
            .await?;
        // Until the supervisor's task owns it, an early return releases the
        // run's repositories (G4: however the run ends).
        let release_guard = crate::application::git_repo_service::RunHoldGuard::new(
            self.run_repositories
                .get()
                .filter(|_| prepares_run && !repository_mounts.is_empty())
                .cloned(),
            run,
        );

        // 3. Save initial state
        self.repository
            .save_for_tenant(&tenant_id, &execution)
            .await?;

        // Emit Started Event
        self.event_bus
            .publish_execution_event(ExecutionEvent::ExecutionStarted {
                execution_id,
                agent_id,
                started_at: Utc::now(),
                connections_dropped,
            });
        // AEGIS ADR-136 G5b, G13a: the run's repository preparation, as rows
        // of the run's first agent execution (its root, or a workflow's first
        // agent state); later ones find nothing left to take.
        if !repository_mounts.is_empty() {
            if let Some(repositories) = self.run_repositories.get() {
                for prepared in repositories.take_prepared(run) {
                    let row = |execution_id| ExecutionEvent::RepositoryPrepared {
                        execution_id,
                        agent_id,
                        label: prepared.label.clone(),
                        branch: prepared.branch.clone(),
                        started_from: prepared.started_from.clone(),
                        created: prepared.created,
                        tree_reset: prepared.tree_reset,
                        removed: prepared.removed.clone(),
                        removed_count: prepared.removed_count,
                        tests: prepared.tests.clone(),
                        remote_used: prepared.remote_used.clone(),
                        prepared_at: prepared.prepared_at,
                    };
                    self.event_bus.publish_execution_event(row(execution_id));
                    // AEGIS ADR-141's Update of 2026-10-15 (2): a workflow's
                    // agent state's row is also a row of the workflow run,
                    // so the run's logs carry it.
                    if let Some(workflow_execution_id) = workflow_execution_id {
                        self.event_bus
                            .publish_execution_event(row(ExecutionId(workflow_execution_id)));
                    }
                }
            }
        }

        metrics::counter!("aegis_executions_total", "kind" => "root", "status" => "started")
            .increment(1);
        metrics::gauge!("aegis_execution_active").increment(1.0);

        // --- SEAL session pre-creation (ADR-088 §A8) ---
        //
        // Generate an ephemeral Ed25519 keypair, mint a JWT with enriched claims,
        // POST the session to the SEAL gateway, and capture credentials for injection
        // into the container environment. If the gateway is unreachable or the token
        // issuer is not configured the execution proceeds — the agent can still attest
        // manually via POST /v1/seal/attest.
        // The session is posted further down, once the run's volumes are
        // registered: the gateway is told them with it. Core records it
        // after that.
        let mut issued_session = None;
        let seal_credentials: Option<(String, String)> = if let (Some(_), Some(token_issuer)) =
            (&self.seal_gateway_client, &self.token_issuer)
        {
            use base64::engine::general_purpose::STANDARD;
            use base64::Engine;
            use ed25519_dalek::SigningKey;

            // 1. Generate ephemeral Ed25519 keypair
            let signing_key =
                SigningKey::generate(&mut ed25519_dalek::rand_core::UnwrapErr(getrandom::SysRng));
            let public_key_bytes = signing_key.verifying_key().to_bytes();
            let public_key_b64 = STANDARD.encode(public_key_bytes);
            let private_key_b64 = STANDARD.encode(signing_key.to_bytes());

            // 2. Build and mint JWT

            let container_id_str = String::new(); // populated post-start if available
            let mut claims = crate::application::ports::AttestationTokenClaims {
                agent_id: agent_id.0.to_string(),
                execution_id: execution_id.0.to_string(),
                security_context: seal_security_context.clone(),
                iss: None,
                // aud, exp and iat: the issuer's, from spec.seal.
                aud: None,
                exp: None,
                iat: None,
                nbf: None,
                jti: Some(uuid::Uuid::new_v4().to_string()),
                task_summary: None,
                sub: agent_id.0.to_string(),
                scp: seal_security_context.clone(),
                wid: if container_id_str.is_empty() {
                    execution_id.0.to_string()
                } else {
                    container_id_str
                },
                tenant_id: Some(tenant_id.as_str().to_string()),
            };

            match token_issuer.issue(&mut claims).await {
                Ok(token) => {
                    // 3. The gateway's session
                    // Derive allowed_tool_patterns from the agent manifest's spec.tools.
                    // An empty tools list (system agents with no declared restrictions)
                    // falls back to ["*"]. Attestation will overwrite this session with
                    // manifest-derived patterns via the same logic; the two must agree.
                    let mut pre_create_tool_patterns = if agent.manifest.spec.tools.is_empty() {
                        vec!["*".to_string()]
                    } else {
                        agent.manifest.spec.tools.clone()
                    };
                    // Zaru ADR-0055 D16: each declared context the dispatch
                    // filled adds its server's tools.
                    crate::domain::agent::add_filled_context_patterns(
                        &mut pre_create_tool_patterns,
                        &agent.manifest.spec.contexts,
                        &persisted_input.contexts(),
                    );
                    let session_request = crate::application::ports::SealSessionCreateRequest {
                        execution_id: execution_id.0.to_string(),
                        agent_id: agent_id.0.to_string(),
                        security_context: seal_security_context.clone(),
                        public_key_b64: public_key_b64.clone(),
                        security_token: token.as_str().into(),
                        session_status: "Active".to_string(),
                        // The session lives as long as its token.
                        expires_at: claims
                            .exp
                            .and_then(|exp| chrono::DateTime::from_timestamp(exp, 0))
                            .unwrap_or_else(chrono::Utc::now)
                            .to_rfc3339(),
                        allowed_tool_patterns: pre_create_tool_patterns,
                        volumes: None,
                    };

                    issued_session = Some((session_request, public_key_bytes.to_vec(), claims.exp));

                    Some((private_key_b64, token))
                }
                Err(e) => {
                    tracing::warn!(
                        execution_id = %execution_id,
                        error = %e,
                        "Failed to mint SEAL token for session pre-creation; agent can still attest manually"
                    );
                    None
                }
            }
        } else {
            None
        };

        // 4. Spawn Runtime
        let mut env = agent.manifest.spec.env.clone();

        // Inject instruction from default task if available
        if let Some(task_spec) = &agent.manifest.spec.task {
            if let Some(instr) = &task_spec.instruction {
                env.insert("AEGIS_AGENT_INSTRUCTION".to_string(), instr.clone());
            }
            // Inject prompt template if specified
            if let Some(prompt_tpl) = &task_spec.prompt_template {
                env.insert("AEGIS_PROMPT_TEMPLATE".to_string(), prompt_tpl.clone());
            }
        }
        // Fallback to description if not set above
        if !env.contains_key("AEGIS_AGENT_INSTRUCTION") {
            if let Some(desc) = &agent.manifest.metadata.description {
                env.insert("AEGIS_AGENT_INSTRUCTION".to_string(), desc.clone());
            }
        }

        // Inject other metadata
        env.insert("AEGIS_AGENT_ID".to_string(), agent_id.0.to_string());
        env.insert("AEGIS_EXECUTION_ID".to_string(), execution_id.0.to_string());
        // The container's capability on the dispatch gateway, revoked when
        // the supervising task below ends (dispatch_capability).
        let dispatch_grant = crate::application::dispatch_capability::DispatchCapabilities::global(
        )
        .mint_for(execution_id, tenant_id.clone(), judge);
        env.insert(
            crate::application::dispatch_capability::DISPATCH_TOKEN_ENV.to_string(),
            dispatch_grant.token().to_string(),
        );

        // The runtime adds AEGIS_ORCHESTRATOR_URL: the network layer's address
        // on the run's network, known once the agent is placed (ADR-169 D9).

        // bootstrap.py waits on the dispatch gateway with no timeout (ADR-040),
        // so no bound is passed to it: the supervisor bounds the iteration and
        // the execution by terminating the container, and the inner loop
        // bounds each model call by llm_timeout_seconds (inner_loop_service).

        // Inject model alias so bootstrap.py routes this agent's LLM calls to the
        // model the node configuration maps that alias to (`spec.llm_providers`).
        // Falls back to "default" when spec.runtime.model is not set in the manifest.
        env.insert(
            "AEGIS_MODEL_ALIAS".to_string(),
            agent.manifest.spec.runtime.model.clone(),
        );

        // The pre-created SEAL credentials (ADR-088 §A8) are issued beside
        // `env`, not in it: the env guard refuses AEGIS_SEAL_* from a manifest
        // (AEGIS_SEAL_PRIVATE_KEY is also the orchestrator's own issuer key),
        // and the runtime adds issued credentials after it filters.
        let mut issued_env = crate::domain::runtime::IssuedEnv::default();
        if let Some((private_key, token)) = seal_credentials {
            issued_env
                .0
                .insert("AEGIS_SEAL_PRIVATE_KEY".to_string(), private_key);
            issued_env.0.insert("AEGIS_SEAL_TOKEN".to_string(), token);
        }

        // Convert resource limits from domain format to runtime format
        let execution_timeout_seconds = agent.manifest.execution_bound_seconds();
        let resources = if let Some(security) = &agent.manifest.spec.security {
            crate::domain::runtime::ResourceLimits {
                cpu_millis: Some(security.resources.cpu),
                memory_bytes: security.resources.memory_bytes(),
                disk_bytes: security.resources.disk_bytes(),
                timeout_seconds: security.resources.parse_timeout_seconds(),
            }
        } else {
            crate::domain::runtime::ResourceLimits {
                cpu_millis: None,
                memory_bytes: None,
                disk_bytes: None,
                timeout_seconds: None,
            }
        };

        // The workflow's workspace volume (ADR-087), when this execution is a
        // workflow's Agent state: mounted read-write at its mount path in the
        // agent's container, so cmd.run sees what fs.* writes. A manifest
        // volume at the same path is not created for this execution; the
        // workflow's workspace takes its place, so every state of the workflow
        // and its ContainerRun steps see one volume.
        let workflow_workspace = workspace_volume_id.and_then(|vol_id| {
            let mount_path = workspace_volume_mount_path
                .clone()
                .unwrap_or_else(|| PathBuf::from("/workspace"));
            // The volume record's own storage path, which the start resolved
            // and checked as this run's (AEGIS ITEM-176).
            let remote_path = workspace_remote_path.clone()?;
            Some(VolumeMount::new(
                vol_id,
                mount_path,
                AccessMode::ReadWrite,
                FilerEndpoint::new(self.filer_url()).expect("valid fallback filer endpoint"),
                remote_path,
            ))
        });
        // AEGIS ADR-147 C4: a workflow run's tree, at /workspace in each of
        // its agent states, registered as the run's own volume; a manifest
        // volume at the same path yields to it as to the workflow workspace.
        let tree_mount = match (workflow_execution_id, self.run_trees.get()) {
            (Some(run), Some(trees)) => trees
                .mount_for_execution(
                    &tenant_id,
                    run,
                    execution_id,
                    crate::domain::run_tree::RUN_TREE_MOUNT,
                    false,
                )
                .await
                .map_err(|e| -> anyhow::Error {
                    match e {
                        crate::domain::run_tree::RunTreeError::Refused(sentence) => {
                            ExecutionError::Refused(sentence).into()
                        }
                        crate::domain::run_tree::RunTreeError::Unavailable(e)
                        | crate::domain::run_tree::RunTreeError::Failed(e) => {
                            anyhow!("mounting the run's tree failed: {e}")
                        }
                    }
                })?,
            _ => None,
        };
        let manifest_volume_specs = agent
            .manifest
            .spec
            .volumes
            .iter()
            .filter(|spec| match &tree_mount {
                Some(tree)
                    if spec.mount_path.trim_end_matches('/')
                        == tree.mount_point.to_string_lossy().trim_end_matches('/') =>
                {
                    tracing::info!(
                        "Volume '{}' at {} yields to the run's tree {} for execution {}",
                        spec.name,
                        spec.mount_path,
                        tree.volume_id,
                        execution_id.0
                    );
                    false
                }
                _ => true,
            })
            .filter(|spec| match &workflow_workspace {
                Some(workspace) => {
                    let declared = spec.mount_path.trim_end_matches('/');
                    let workflow = workspace.mount_point.to_string_lossy();
                    if declared == workflow.trim_end_matches('/') {
                        tracing::info!(
                            "Volume '{}' at {} yields to the workflow workspace {} for execution {}",
                            spec.name,
                            spec.mount_path,
                            workspace.volume_id,
                            execution_id.0
                        );
                        false
                    } else {
                        true
                    }
                }
                None => true,
            })
            .cloned()
            .collect::<Vec<_>>();

        // Create volumes from manifest if specified
        tracing::info!(
            "Checking for volumes in agent manifest: {} volume(s) specified",
            agent.manifest.spec.volumes.len()
        );
        let mut volume_mounts = if !manifest_volume_specs.is_empty() {
            tracing::info!("Creating volumes for execution {}", execution_id.0);

            // Get storage config from node config
            let storage_config = self
                .config
                .spec
                .storage
                .as_ref()
                .ok_or_else(|| anyhow!("Storage configuration not found in node config"))?;

            tracing::debug!("Storage config: backend={}", storage_config.backend);

            // Create volumes using volume service
            let volumes = self
                .volume_service
                .create_volumes_for_execution(
                    execution_id,
                    tenant_id.clone(),
                    &manifest_volume_specs,
                    &storage_config.backend,
                )
                .await?;

            tracing::info!("Successfully created {} volume(s)", volumes.len());

            // Build VolumeMount objects from created volumes
            volumes
                .iter()
                .map(|volume| {
                    // Find corresponding spec to get mount_path and access_mode
                    let spec = manifest_volume_specs
                        .iter()
                        .find(|s| s.name == volume.name)
                        .expect("Volume spec not found for created volume");

                    let access_mode = match spec.access_mode.as_str() {
                        "read-only" => AccessMode::ReadOnly,
                        _ => AccessMode::ReadWrite,
                    };

                    volume.to_mount(PathBuf::from(&spec.mount_path), access_mode)
                })
                .collect::<Vec<VolumeMount>>()
        } else {
            Vec::new()
        };

        // AEGIS ADR-136 G4: each of the run's repositories at
        // `/workspace/<label>`, beside the manifest's own volumes. A
        // workflow's agent state registers them as its run's repositories,
        // under which alone it writes (AEGIS ADR-141, Update of 2026-10-15);
        // a root execution is not confined.
        let run_repository_labels: std::collections::HashMap<PathBuf, String> =
            if workflow_execution_id.is_some() {
                repository_mounts
                    .iter()
                    .map(|m| (m.mount.mount_point.clone(), m.label.clone()))
                    .collect()
            } else {
                std::collections::HashMap::new()
            };
        volume_mounts.extend(repository_mounts.into_iter().map(|m| m.mount));
        // The tree's registration, as its run's, was made with its mount.
        let tree_volume = tree_mount.as_ref().map(|tree| tree.volume_id);
        volume_mounts.extend(tree_mount);

        // Mount policy: all mount points must live under /workspace, and must not overlap.
        if !volume_mounts.is_empty() || workflow_workspace.is_some() {
            let mut mount_paths = volume_mounts
                .iter()
                .chain(workflow_workspace.iter())
                .map(|m| m.mount_point.to_string_lossy().to_string())
                .collect::<Vec<String>>();
            mount_paths.sort();

            for path in &mount_paths {
                if !(path == "/workspace" || path.starts_with("/workspace/")) {
                    return Err(ExecutionError::Refused(format!(
                        "Invalid mount path '{path}': all mounts must be /workspace or /workspace/*"
                    ))
                    .into());
                }
            }

            for i in 0..mount_paths.len() {
                for j in (i + 1)..mount_paths.len() {
                    let a = mount_paths[i].trim_end_matches('/');
                    let b = mount_paths[j].trim_end_matches('/');
                    if a == "/workspace" || b == "/workspace" {
                        continue;
                    }
                    if a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
                    {
                        return Err(ExecutionError::Refused(format!(
                            "Overlapping mount paths are not allowed: '{}' and '{}'",
                            mount_paths[i], mount_paths[j]
                        ))
                        .into());
                    }
                }
            }
        }

        // Register each volume with the NFS gateway BEFORE the container mounts it (ADR-036)
        // This populates the in-memory volume_registry so the NFS server can authorize requests.
        if let Some(ref gw) = self.nfs_gateway {
            for mount in volume_mounts
                .iter()
                .filter(|mount| Some(mount.volume_id) != tree_volume)
            {
                // The manifest's declared paths in this volume; none: no
                // access (aegis-architecture ITEM-6, Q-34).
                let policy = FsalAccessPolicy::from_manifest(
                    agent.manifest.spec.security.as_ref().map(|s| &s.filesystem),
                    &mount.mount_point,
                );
                gw.register_volume(VolumeRegistration {
                    volume_id: mount.volume_id,
                    execution_id,
                    workflow_execution_id: None,
                    run_repository: run_repository_labels.get(&mount.mount_point).cloned(),
                    container_uid: 1000,
                    container_gid: 1000,
                    policy,
                    mount_point: mount.mount_point.clone(),
                    remote_path: mount.remote_path.clone(),
                });
                tracing::info!(
                    "Registered volume {} with NFS gateway for execution {}",
                    mount.volume_id,
                    execution_id
                );
            }
        }

        // The workflow's workspace volume, which the start checked as this
        // run's and whose path is its record's own (AEGIS ITEM-176), is
        // registered with the NFS gateway so fs.* tools can access it.
        // This volume already exists — we only need to register it, not create it.
        // We also persist a Volume record to the DB so AegisFSAL::authorize_inner finds it
        // on any replica (HA correctness — the NFS registry is in-memory/node-local).
        if let Some(workspace) = &workflow_workspace {
            let vol_id = workspace.volume_id;
            let mount_path = workspace.mount_point.clone();
            let remote_path = workspace.remote_path.clone();

            if let Some(ref gw) = self.nfs_gateway {
                let policy = FsalAccessPolicy::from_manifest(
                    agent.manifest.spec.security.as_ref().map(|s| &s.filesystem),
                    &mount_path,
                );
                gw.register_volume(VolumeRegistration {
                    volume_id: vol_id,
                    execution_id,
                    workflow_execution_id,
                    run_repository: None,
                    container_uid: 1000,
                    container_gid: 1000,
                    policy,
                    mount_point: mount_path,
                    remote_path: remote_path.clone(),
                });
                tracing::info!(
                    "Registered workflow workspace volume {} for execution {}",
                    vol_id,
                    execution_id
                );
            }

            // Persist to DB regardless of NFS gateway presence so FSAL can
            // authorize the volume on any replica. Use WorkflowExecution ownership
            // when a workflow_execution_id is present — this prevents ContainerRun
            // steps from overwriting ownership with their own execution_id.
            const WORKSPACE_SIZE_BYTES: u64 = 256 * 1024 * 1024; // 256 MiB default
            let ownership = match workflow_execution_id {
                Some(wf_id) => VolumeOwnership::workflow(wf_id),
                None => VolumeOwnership::execution(execution_id),
            };
            self.volume_service
                .persist_external_volume(
                    vol_id,
                    format!("workspace-{}", execution_id),
                    tenant_id.clone(),
                    remote_path,
                    WORKSPACE_SIZE_BYTES,
                    ownership,
                )
                .await
                .context("Failed to persist workspace volume to DB")?;
        }

        // The run's volumes are registered, and its container is not started:
        // the gateway learns the session and the volumes it may mount for it
        // (zaru ITEM-1795).
        if let (Some(gateway_client), Some((mut session, public_key, exp))) =
            (&self.seal_gateway_client, issued_session)
        {
            let token = session.security_token.clone();
            session.volumes = Some(self.nfs_gateway.as_ref().map_or_else(Vec::new, |gw| {
                gw.volume_registry()
                    .find_all_by_execution(execution_id)
                    .into_iter()
                    .map(|held| crate::application::ports::SealSessionVolume {
                        volume_id: held.volume_id.to_string(),
                        mount_path: held.mount_point.to_string_lossy().to_string(),
                        read_only: held.policy.write.is_empty(),
                    })
                    .collect()
            }));
            if let Err(e) = gateway_client.create_session(session).await {
                tracing::warn!(
                    execution_id = %execution_id,
                    error = %e,
                    "The SEAL gateway did not take the run's session; it is sent again until it does"
                );
            }
            // Core's own store too, with the same token, key and expiry: a
            // container reaches only the orchestrator, and core's
            // /v1/seal/invoke finds a session there. After the gateway, for
            // core's record is what ends the gateway's session with the run
            // (ended_run_sessions): made first, it could be marked ended
            // before the gateway has a session to end.
            if let Err(e) = self
                .record_issued_session(
                    agent_id,
                    execution_id,
                    &tenant_id,
                    &seal_security_context,
                    public_key,
                    token.expose(),
                    exp,
                )
                .await
            {
                // Nothing else would end it.
                if let Err(error) = gateway_client
                    .end_session(&execution_id.0.to_string())
                    .await
                {
                    tracing::warn!(
                        execution_id = %execution_id,
                        %error,
                        "The SEAL gateway did not end the session of a run that does not start; it ends with its token"
                    );
                }
                return Err(e);
            }
        }

        let runtime_config = crate::domain::runtime::RuntimeConfig {
            language: agent
                .manifest
                .spec
                .runtime
                .language
                .clone()
                .unwrap_or_default(),
            version: agent
                .manifest
                .spec
                .runtime
                .version
                .clone()
                .unwrap_or_default(),
            isolation: agent.manifest.spec.runtime.isolation.clone(),
            env,
            issued_env,
            image_pull_policy: agent.manifest.spec.runtime.image_pull_policy,
            resources,
            // The manifest's declared outputs and the caller's for this
            // execution, checked by the supervisor (ADR-005, Update of
            // 2026-10-06, O1 and O2).
            execution: {
                let mut execution = agent.manifest.spec.execution.clone().unwrap_or_default();
                execution.outputs.extend(caller_outputs);
                execution
            },
            // The workflow's workspace first, so a manifest volume under it is
            // bound on top of it.
            volumes: workflow_workspace
                .into_iter()
                .chain(volume_mounts)
                .collect(),
            container_uid: 1000,
            container_gid: 1000,
            keep_container_on_failure: std::env::var("AEGIS_KEEP_CONTAINER")
                .map(|v| v.to_lowercase() == "true")
                .unwrap_or(false),
            // Resolve container image (ADR-043: StandardRuntime, ADR-044: CustomRuntime).
            // CustomRuntime: spec.runtime.image, named in full, where the
            // tenant may name it.
            // StandardRuntime: registry maps language+version → slim tag (e.g. python:3.11-slim).
            image: if let Some(custom_image) = agent.manifest.spec.runtime.image.as_deref() {
                tracing::info!("CustomRuntime image: {}", custom_image);
                crate::domain::step_image::of_this_node()
                    .admit(custom_image, &tenant_id)
                    .map_err(ForPeople)?
            } else {
                let language = agent
                    .manifest
                    .spec
                    .runtime
                    .language
                    .as_deref()
                    .unwrap_or("");
                let version = agent.manifest.spec.runtime.version.as_deref().unwrap_or("");
                if let Some(ref registry) = self.runtime_registry {
                    match registry.resolve_to_run(language, version) {
                        Ok(img) => {
                            tracing::info!(
                                "Resolved StandardRuntime image for {}/{}: {}",
                                language,
                                version,
                                img
                            );
                            img
                        }
                        Err(e) => {
                            tracing::error!("StandardRuntime validation failed: {}", e);
                            return Err(ForPeople(format!(
                                "Unsupported Standard Runtime: {language} {version}. {e}"
                            ))
                            .into());
                        }
                    }
                } else {
                    return Err(anyhow!(
                        "StandardRuntime registry not configured; cannot resolve image for \
                         language='{language}' version='{version}'. Call `.with_runtime_registry()` when \
                         building StandardExecutionService."
                    ));
                }
            },
            // Forward custom bootstrap path from spec.advanced (ADR-044).
            // None → orchestrator copies its own bootstrap into the container (StandardRuntime).
            // Some(path) → bootstrap already present in image; skip injection, exec at path.
            bootstrap_path: agent
                .manifest
                .spec
                .advanced
                .as_ref()
                .and_then(|a| a.bootstrap_path.clone()),
            // The program the agent carries and the execution's input (AEGIS
            // ADR-005 O7b).
            program_files,
            program_input,
            filesystem: agent
                .manifest
                .spec
                .security
                .as_ref()
                .map(|s| s.filesystem.clone()),
            // Attach execution_id so ContainerRuntime can correlate image events (ADR-045).
            execution_id,
            workflow_execution_id,
        };

        // The supervisor's bound on this execution, recorded so the container
        // reaper can end it once it has outlived it (ADR-040).
        execution.timeout_seconds = Some(execution_timeout_seconds);
        execution.start();
        self.repository
            .save_for_tenant(&tenant_id, &execution)
            .await?;

        // 5. Run Supervisor Loop
        let supervisor = self.supervisor.clone();
        let repository = self.repository.clone();
        let workflow_runs = self.workflow_executions.clone();
        let event_bus = self.event_bus.clone();
        let exec_input = runtime_input;
        let tenant_id_for_task = tenant_id.clone();

        let monitor = Arc::new(ExecutionMonitor {
            execution_id,
            agent_id,
            tenant_id: tenant_id_for_task.clone(),
            repository: repository.clone(),
            event_bus: event_bus.clone(),
        });

        // Build gradient validation pipeline from manifest config (ADR-017).
        let validation_pipeline = self.validation_pipeline(&agent, execution_id, &tenant_id);

        // The run's token is on the list from here on, so cancel_execution() can
        // signal the Supervisor loop to stop cooperatively.
        self.cancellation_tokens
            .insert(execution_id, cancellation_token.clone());
        self.watch_recorded_cancel(execution_id, cancellation_token.clone());
        let token_entry = TokenEntry {
            tokens: self.cancellation_tokens.clone(),
            execution_id,
        };
        self.stop_if_cancelled_while_starting(
            &tenant_id,
            execution_id,
            agent_id,
            None,
            workflow_execution_id,
            &cancellation_token,
        )
        .await;
        let stopped = cancellation_token.clone();
        let cortex_client = self.cortex_client.clone();
        let start_time = Utc::now();

        // ADR-103: Capture output handler config and service for post-completion dispatch.
        let agent_output_handler = agent.manifest.spec.output_handler.clone();
        let output_handler_service = self.output_handler_service.clone();
        let made_files = self.made_files.get().cloned();
        let tenant_id_for_output_handler = tenant_id.clone();
        // Output handler templates use `{{intent}}` to reference the
        // caller's per-call intent, not the rendered LLM prompt.
        let intent_for_handler = persisted_input.intent.clone();

        tokio::spawn(async move {
            // The run's repositories are released when this task ends,
            // however the execution ends (AEGIS ADR-136 G4).
            let _release_guard = release_guard;
            // So is the container's dispatch token.
            let _dispatch_grant = dispatch_grant;
            let _token_entry = token_entry;
            let result = supervisor
                .run_loop(
                    runtime_config,
                    exec_input,
                    max_retries as u32,
                    monitor,
                    cancellation_token,
                    validation_pipeline,
                )
                .await;

            let duration = Utc::now() - start_time;
            let duration_seconds = duration.num_milliseconds() as f64 / 1000.0;
            metrics::gauge!("aegis_execution_active").decrement(1.0);

            match result {
                Ok(final_output) => {
                    metrics::counter!(
                        "aegis_executions_total",
                        "kind" => "root",
                        "status" => "completed"
                    )
                    .increment(1);
                    metrics::histogram!(
                        "aegis_execution_duration_seconds",
                        "kind" => "root",
                        "status" => "completed"
                    )
                    .record(duration_seconds);
                    // The run goes on until its output handler has ended.
                    if let Some(mut exec) =
                        unfinished_execution(repository.as_ref(), &tenant_id_for_task, execution_id)
                            .await
                    {
                        // ADR-103: Invoke output handler BEFORE the end is recorded and told,
                        // so that the handler's formatted output is what downstream consumers
                        // see, and a required handler that fails is the run's one end.
                        let mut effective_output = final_output.clone();
                        if let (Some(handler), Some(svc)) =
                            (&agent_output_handler, &output_handler_service)
                        {
                            exec.allow_for_output_handler(handler.longest_seconds(), Utc::now());
                            if let Err(e) =
                                repository.save_for_tenant(&tenant_id_for_task, &exec).await
                            {
                                tracing::warn!(
                                    execution_id = %execution_id,
                                    error = %e,
                                    "the time for the run's output handler was not recorded"
                                );
                            }
                            let handled = tokio::select! {
                                handled = svc.invoke(
                                    handler,
                                    &final_output,
                                    Some(&execution_id),
                                    &tenant_id_for_output_handler,
                                    intent_for_handler.as_deref(),
                                    None,
                                ) => Some(handled),
                                _ = stopped.cancelled() => None,
                            };
                            let Some(handled) = handled else {
                                end_cancelled(
                                    repository.as_ref(),
                                    workflow_runs.as_deref(),
                                    &event_bus,
                                    &tenant_id_for_task,
                                    execution_id,
                                    "Cancelled via cancellation token",
                                )
                                .await;
                                return;
                            };
                            // The record as it is now: the handler took its time.
                            exec = match unfinished_execution(
                                repository.as_ref(),
                                &tenant_id_for_task,
                                execution_id,
                            )
                            .await
                            {
                                Some(exec) => exec,
                                None => return,
                            };
                            match handled {
                                Ok(Some(formatted_output)) => {
                                    effective_output = formatted_output;
                                }
                                Ok(None) => {
                                    // Handler produced no output — use raw final_output.
                                }
                                Err(e) if handler.is_required() => {
                                    tracing::error!(
                                        execution_id = %execution_id,
                                        "Required output handler failed — marking execution failed: {}",
                                        e
                                    );
                                    let reason = format!("Output handler failed: {e}");
                                    exec.fail(reason.clone());
                                    if end_once(repository.as_ref(), &tenant_id_for_task, &exec)
                                        .await
                                    {
                                        event_bus.publish_execution_event(
                                            ExecutionEvent::ExecutionFailed {
                                                execution_id,
                                                agent_id,
                                                reason,
                                                total_iterations: exec.iterations().len() as u8,
                                                failed_at: Utc::now(),
                                            },
                                        );
                                    }
                                    return;
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        execution_id = %execution_id,
                                        "Optional output handler failed (fire-and-forget): {}",
                                        e
                                    );
                                }
                            }
                        }

                        // Before the end is recorded and told: a workflow's workspace
                        // may be deleted from then on.
                        if let Some(made_files) = &made_files {
                            let kept = made_files.keep(&exec);
                            if tokio::time::timeout(KEEP_MADE_FILES_WAIT, kept)
                                .await
                                .is_err()
                            {
                                tracing::warn!(
                                    execution_id = %execution_id,
                                    "the files the run made were not copied in time"
                                );
                            }
                        }

                        exec.complete();
                        if end_once(repository.as_ref(), &tenant_id_for_task, &exec).await {
                            StandardExecutionService::store_trajectory_in_cortex(
                                &cortex_client,
                                &exec,
                            );
                            event_bus.publish_execution_event(ExecutionEvent::ExecutionCompleted {
                                execution_id,
                                agent_id,
                                final_output: effective_output,
                                total_iterations: exec.iterations().len() as u8,
                                completed_at: Utc::now(),
                            });
                        }
                    }
                }
                Err(RuntimeError::TimedOut(timeout_secs)) => {
                    metrics::counter!(
                        "aegis_executions_total",
                        "kind" => "root",
                        "status" => "timed_out"
                    )
                    .increment(1);
                    metrics::histogram!(
                        "aegis_execution_duration_seconds",
                        "kind" => "root",
                        "status" => "timed_out"
                    )
                    .record(duration_seconds);
                    // Execution timed out — emit specific timeout event
                    if let Some(mut exec) =
                        unfinished_execution(repository.as_ref(), &tenant_id_for_task, execution_id)
                            .await
                    {
                        exec.fail(format!("Execution timed out after {timeout_secs} seconds"));
                        let total_iterations = exec.iterations().len() as u8;
                        if end_once(repository.as_ref(), &tenant_id_for_task, &exec).await {
                            event_bus.publish_execution_event(ExecutionEvent::ExecutionTimedOut {
                                execution_id,
                                agent_id,
                                timeout_seconds: timeout_secs,
                                total_iterations,
                                timed_out_at: Utc::now(),
                            });
                        }
                    }
                }
                Err(RuntimeError::Cancelled) => {
                    metrics::counter!(
                        "aegis_executions_total",
                        "kind" => "root",
                        "status" => "cancelled"
                    )
                    .increment(1);
                    metrics::histogram!(
                        "aegis_execution_duration_seconds",
                        "kind" => "root",
                        "status" => "cancelled"
                    )
                    .record(duration_seconds);
                    // Execution was cancelled — its end is usually written by
                    // cancel_execution(); written here if the token was triggered
                    // externally.
                    end_cancelled(
                        repository.as_ref(),
                        workflow_runs.as_deref(),
                        &event_bus,
                        &tenant_id_for_task,
                        execution_id,
                        "Cancelled via cancellation token",
                    )
                    .await;
                }
                Err(e) => {
                    metrics::counter!(
                        "aegis_executions_total",
                        "kind" => "root",
                        "status" => "failed"
                    )
                    .increment(1);
                    metrics::histogram!(
                        "aegis_execution_duration_seconds",
                        "kind" => "root",
                        "status" => "failed"
                    )
                    .record(duration_seconds);
                    // Update to failed (generic failure)
                    if let Some(mut exec) =
                        unfinished_execution(repository.as_ref(), &tenant_id_for_task, execution_id)
                            .await
                    {
                        exec.fail(e.to_string());
                        let total_iterations = exec.iterations().len() as u8;
                        if end_once(repository.as_ref(), &tenant_id_for_task, &exec).await {
                            event_bus.publish_execution_event(ExecutionEvent::ExecutionFailed {
                                execution_id,
                                agent_id,
                                reason: e.to_string(),
                                total_iterations,
                                failed_at: Utc::now(),
                            });
                        }
                    }
                }
            }
        });

        Ok(())
    }
}

#[async_trait]
impl ExecutionService for StandardExecutionService {
    async fn start_execution(
        &self,
        agent_id: AgentId,
        input: ExecutionInput,
        security_context_name: String,
        identity: Option<&UserIdentity>,
    ) -> Result<ExecutionId> {
        // That a run is a judge is known to this process alone, so a judge
        // runs here, as a judge started as a child does.
        let imported = if crate::application::dispatch_capability::starting_a_judge() {
            None
        } else {
            match self
                .place_on_peer(agent_id, &input, &security_context_name, identity)
                .await
            {
                Placed::OnPeer(id) => return Ok(id),
                Placed::Here(imported) => imported,
            }
        };
        self.do_start_execution(
            imported,
            agent_id,
            input,
            security_context_name,
            identity,
            None,
        )
        .await
    }

    /// A start for a workload is recorded with it, and runs here: a start
    /// placed on a peer names its caller and no workload.
    async fn start_execution_in_scope(
        &self,
        agent_id: AgentId,
        input: ExecutionInput,
        security_context_name: String,
        identity: Option<&UserIdentity>,
        scope: &crate::domain::iam::TenantScope,
    ) -> Result<ExecutionId> {
        let input = input_in_scope(input, scope)?;
        if scope.workload.is_none() {
            return self
                .start_execution(agent_id, input, security_context_name, identity)
                .await;
        }
        self.do_start_execution(
            None,
            agent_id,
            input,
            security_context_name,
            identity,
            scope.workload.clone(),
        )
        .await
    }

    async fn start_execution_with_id(
        &self,
        execution_id: ExecutionId,
        agent_id: AgentId,
        input: ExecutionInput,
        security_context_name: String,
        identity: Option<&UserIdentity>,
    ) -> Result<ExecutionId> {
        self.do_start_execution(
            Some(execution_id),
            agent_id,
            input,
            security_context_name,
            identity,
            None,
        )
        .await
    }

    async fn get_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<Execution> {
        StandardExecutionService::get_execution_for_tenant(self, tenant_id, id).await
    }

    async fn get_execution_record_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<Execution> {
        self.repository
            .find_record_for_tenant(tenant_id, id)
            .await?
            .ok_or_else(|| anyhow!("Execution not found"))
    }

    async fn get_execution_unscoped(&self, id: ExecutionId) -> Result<Execution> {
        self.repository
            .find_by_id_unscoped(id)
            .await?
            .ok_or_else(|| anyhow!("Execution not found"))
    }

    async fn find_execution_unscoped(&self, id: ExecutionId) -> Result<Option<Execution>> {
        Ok(self.repository.find_by_id_unscoped(id).await?)
    }

    async fn get_iterations_for_tenant(
        &self,
        tenant_id: &TenantId,
        exec_id: ExecutionId,
    ) -> Result<Vec<Iteration>> {
        StandardExecutionService::get_iterations_for_tenant(self, tenant_id, exec_id).await
    }

    async fn cancel_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<()> {
        StandardExecutionService::cancel_execution_for_tenant(self, tenant_id, id).await
    }

    async fn stream_execution(
        &self,
        id: ExecutionId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ExecutionEvent>> + Send>>> {
        let receiver = self.event_bus.subscribe_execution(id);

        let stream = futures::stream::unfold(receiver, |mut receiver| async move {
            match receiver.recv().await {
                Ok(event) => Some((Ok(event), receiver)),
                Err(EventBusError::Closed) => None,
                Err(e) => Some((Err(anyhow::Error::new(e)), receiver)),
            }
        });

        Ok(Box::pin(stream))
    }

    async fn stream_agent_events(
        &self,
        _id: AgentId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<DomainEvent>> + Send>>> {
        // Agent event streaming is implemented in daemon/server.rs::stream_agent_events_handler
        // which subscribes to EventBus directly. This trait method returns empty for interface compliance.
        Ok(Box::pin(futures::stream::empty()))
    }

    async fn list_executions_for_tenant(
        &self,
        tenant_id: &TenantId,
        agent_id: Option<AgentId>,
        workflow_id: Option<crate::domain::workflow::WorkflowId>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>> {
        StandardExecutionService::list_executions_for_tenant(
            self,
            tenant_id,
            agent_id,
            workflow_id,
            limit,
            offset,
        )
        .await
    }

    async fn list_execution_rows(
        &self,
        of: &ExecutionsOf,
        with_intent: bool,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<ExecutionListRow>> {
        Ok(self
            .repository
            .list_rows(of, with_intent, limit, offset)
            .await?)
    }

    async fn start_child_execution(
        &self,
        agent_id: AgentId,
        mut input: ExecutionInput,
        parent_execution_id: ExecutionId,
    ) -> Result<ExecutionId> {
        // Cross-tenant spawn check (ADR-056 Phase 3): child executions must
        // belong to the same tenant as their parent. Per ADR-097, child
        // executions inherit the parent's per-user tenant when not explicitly
        // set; only an *explicit* mismatched tenant on the child is a
        // rejection. Falling back to the consumer-slug default and then
        // comparing would mis-fire for parents in per-user tenants.
        let child_explicit_tenant = input
            .input
            .get("tenant_id")
            .and_then(|v| v.as_str())
            .or_else(|| input.input.get("tenant").and_then(|v| v.as_str()))
            .map(str::to_owned);
        let child_tenant_id = child_explicit_tenant
            .map(|child_str| {
                TenantId::from_string(&child_str)
                    .map_err(|e| anyhow!("Invalid child tenant '{child_str}': {e}"))
            })
            .transpose()?;

        // 1. Fetch parent to validate hierarchy depth and build child hierarchy.
        // A child whose input names its tenant (a start from a request: gRPC
        // ExecuteAgent writes the caller's) reads its parent in that tenant,
        // so another tenant's parent is answered as an unknown one and its
        // tenant is never named (DEC-83 CLAUSE-1040: an unscoped lookup never
        // takes an id from a request). With none named, the id is an
        // orchestrator-provisioned one (a judge's or a swarm child's parent),
        // read unscoped; the returned execution carries its own tenant_id.
        let mut parent = match &child_tenant_id {
            Some(tenant) => {
                self.repository
                    .find_by_id_for_tenant(tenant, parent_execution_id)
                    .await?
            }
            None => {
                self.repository
                    .find_by_id_unscoped(parent_execution_id)
                    .await?
            }
        }
        .ok_or_else(|| anyhow!("Parent execution {parent_execution_id} not found"))?;
        let parent_tenant_id = Self::resolve_tenant_from_input(&parent.input)?;
        // A child carries its parent's key scopes (`Execution::new_child`),
        // never its own input's (aa ITEM-417).
        let _ = crate::domain::api_scope::take_key_scopes(&mut input.input);

        // The parent was read in the child's tenant; an input naming another
        // tenant than its record's is still refused, naming only the child's.
        if let Some(child_tenant_id) = &child_tenant_id {
            if &parent_tenant_id != child_tenant_id {
                return Err(anyhow!(
                    "Cross-tenant spawn forbidden: the parent execution is not in tenant '{}'",
                    child_tenant_id.as_str()
                ));
            }
        }

        // A child runs in its parent's workflow execution. Any other it names
        // is answered in the same words, on record or not: none is looked up.
        if let Some(named) = input.workflow_execution_id {
            if self.run_of(&parent).await? != named {
                return Err(ExecutionError::Refused(
                    "the workflow execution this child execution names is not its parent's: a \
                     child runs in its parent's"
                        .to_string(),
                )
                .into());
            }
        }

        // Inherit parent's tenant by writing it onto the child input before
        // downstream runtime config building reads it.
        if let JsonValue::Object(map) = &mut input.input {
            map.insert(
                "tenant_id".to_string(),
                JsonValue::String(parent_tenant_id.as_str().to_string()),
            );
        }

        let tenant_id = parent_tenant_id;

        let above = self.executions_above(&parent).await?;
        parent.place_below(&above);
        if !parent.can_spawn_child() {
            return Err(anyhow!(
                "Maximum recursive depth reached at depth {}; cannot spawn child from execution {}",
                parent.depth(),
                parent_execution_id
            ));
        }

        // The workflow execution the child runs in: the one it names, its
        // parent's, and the one of the first execution above them, whose id
        // is the run's own when it is in none.
        let first = parent.hierarchy.path.first().copied().unwrap_or(parent.id);
        let run = self.run_of(&parent).await?;
        let of_the_first = (run != first.0 && run != parent.id.0).then_some(run);
        let mut named = vec![
            input.workflow_execution_id,
            parent.input.workflow_execution_id,
            of_the_first,
        ];
        named.dedup();
        for run in named {
            self.refuse_unrecorded_run(&tenant_id, run).await?;
        }

        let told_to_stop = self.was_told_to_stop(parent_execution_id);
        if told_to_stop || parent.status == ExecutionStatus::Cancelled {
            return Err(anyhow!(
                "Execution {parent_execution_id} was cancelled; nothing more is started below it"
            ));
        }
        if parent.status == ExecutionStatus::Failed {
            return Err(anyhow!(
                "Execution {parent_execution_id} has failed; nothing more is started below it"
            ));
        }

        // 2. Fetch judge agent.
        let agent = self
            .agent_service
            .get_agent_visible(&tenant_id, agent_id)
            .await?;
        // Carbon Forge ADR-0198, Update of 2026-10-21, R3 step 1.
        let agent = self.with_former_names(agent);
        // AEGIS ADR-005 O6: an agent O4 or O5 refuses is refused before anything starts.
        Self::refuse_at_start(&agent, &input)?;
        // AEGIS ADR-103 D4 (DEC-103 CLAUSE-859): a child runs in its own
        // manifest's security context when it names one (below), as ADR-102
        // starts a root execution. A manifest's aegis-tenant-* context is
        // refused unless the parent's person is a tenant user, as at a root
        // start (security-audits/014).
        if let Some(manifest_context) = agent.manifest.spec.security_context.as_deref() {
            crate::domain::security_context::refuse_tenant_context_unless_tenant_user(
                manifest_context,
                parent.initiating_user_kind.as_ref(),
            )
            .map_err(|refusal| anyhow!("Forbidden: {refusal}"))?;
        }
        // Carbon Forge ADR-0217 D2.4, Update of 2026-12-30: a child in a
        // proposed or a shadow run declares no persistent volume. Which run it
        // is in is asked only of one that does.
        if agent
            .manifest
            .spec
            .volumes
            .iter()
            .any(crate::domain::proposed_run::outlasts_its_run)
        {
            let held = self.held_from(&tenant_id, &parent, &above).await?;
            if let Some(sentence) = held.and_then(|held| {
                held.agent_volume_refusal(&agent.name, &agent.manifest.spec.volumes)
            }) {
                return Err(ExecutionError::Refused(sentence).into());
            }
        }
        // Carbon Forge ADR-0217 D2.4, Update of 2026-12-22: a child in a
        // proposed or a shadow run, or below an agent started from one, acts,
        // as the run's agent states do, with no person's profile, connections
        // or files, so it names none and takes none from its parent.
        let held = self
            .held_from_if_on_record(&tenant_id, &parent, &above)
            .await?;
        let parent_input = match held {
            Some(held) => {
                if let Some(sentence) = held.agent_person_refusal(
                    &agent.name,
                    agent.manifest.spec.profile,
                    &input.input,
                    &input.attachments,
                ) {
                    return Err(ExecutionError::Refused(sentence).into());
                }
                crate::domain::proposed_run::without_person(&parent.input.input)
            }
            None => parent.input.input.clone(),
        };
        // Zaru ADR-0055 D14: a child with no binding choices of its own takes
        // its parent's; D16: a required context left unfilled refuses it.
        self.resolve_former_contexts(&mut input)?;
        Self::inherit_contexts(
            &mut input,
            Some(&self.with_former_contexts(parent_input.clone())),
        )?;
        // AEGIS ADR-126, Update of 2026-10-07 (2), clause 3: and its
        // parent's conversation.
        Self::inherit_conversation(&mut input, Some(&parent_input));
        // AEGIS ADR-140 D6: and its parent's profiles, bounded by its own
        // definition's (Updates, 2026-12-13, D-b revised item 4 (d)).
        Self::inherit_profile(&mut input, Some(&parent_input));
        // AEGIS ADR-164 (zaru Q-127): and whether who chose its input is
        // known.
        self.inherit_input_chooser(&tenant_id, &mut input, &parent)
            .await;
        let connections_dropped = self
            .resolve_profiles(
                &tenant_id,
                parent.initiating_user_sub.as_deref(),
                agent.manifest.spec.profile,
                &mut input,
            )
            .await?;
        Self::refuse_malformed_contexts(&input)?;
        self.resolve_former_contexts(&mut input)?;
        Self::refuse_unfilled_context(&agent, &input)?;
        // AEGIS ADR-132 Update (13) S11f: a child acts for its parent's
        // person, and every binding it chose or took is checked as theirs.
        self.refuse_unusable_contexts(&tenant_id, parent.initiating_user_sub.as_deref(), &input)
            .await?;
        // AEGIS ADR-136 G3, G4: a child takes its parent's repositories and
        // mounts them under its run's hold, without checking out again.
        Self::inherit_repositories(&mut input, Some(&parent_input));
        Self::refuse_malformed_repositories(&input)?;
        let run = self.run_of(&parent).await?;
        let repository_mounts = self
            .run_repository_mounts(
                &tenant_id,
                parent.initiating_user_sub.as_deref(),
                None,
                run,
                false,
                &mut input,
            )
            .await?;
        // 3. Prepare input (render judge's prompt template). The persisted
        // copy preserves the caller's intent; the runtime copy carries the
        // rendered prompt for the supervisor.
        let (persisted_input, runtime_input) =
            Self::prepare_input_apart(&tenant_id, input, &agent).await?;
        let (program_files, program_input) = Self::program_for(&agent, &persisted_input.input);

        // 4. Create child execution record with hierarchy; its cap is the
        // agent's tries (AEGIS ADR-005, Update of 2026-10-21, E1).
        let max_retries = u8::try_from(agent.manifest.tries()).unwrap_or(u8::MAX);

        let parent_agent_id = parent.agent_id;

        let mut child_execution = crate::domain::execution::Execution::new_child(
            agent_id,
            persisted_input.clone(),
            max_retries,
            &parent,
        )
        .map_err(|e| anyhow!("Failed to create child execution: {e}"))?;
        // AEGIS ADR-103 D4 (DEC-103 CLAUSE-859): its manifest's security
        // context, checked above, or else its parent's.
        if let Some(manifest_context) = agent.manifest.spec.security_context.as_deref() {
            child_execution.security_context_name = manifest_context.to_string();
        }
        let child_execution_id = child_execution.id;

        self.event_bus
            .publish_execution_event(ExecutionEvent::ChildExecutionSpawned {
                execution_id: parent_execution_id,
                agent_id: parent_agent_id,
                parent_execution_id,
                child_execution_id,
                child_agent_id: agent_id,
                spawned_at: Utc::now(),
            });

        // 5. Build runtime config.
        let mut env = agent.manifest.spec.env.clone();
        if let Some(task_spec) = &agent.manifest.spec.task {
            if let Some(instr) = &task_spec.instruction {
                env.insert("AEGIS_AGENT_INSTRUCTION".to_string(), instr.clone());
            }
            if let Some(prompt_tpl) = &task_spec.prompt_template {
                env.insert("AEGIS_PROMPT_TEMPLATE".to_string(), prompt_tpl.clone());
            }
        }
        if !env.contains_key("AEGIS_AGENT_INSTRUCTION") {
            if let Some(desc) = &agent.manifest.metadata.description {
                env.insert("AEGIS_AGENT_INSTRUCTION".to_string(), desc.clone());
            }
        }
        env.insert("AEGIS_AGENT_ID".to_string(), agent_id.0.to_string());
        env.insert(
            "AEGIS_EXECUTION_ID".to_string(),
            child_execution_id.0.to_string(),
        );
        let dispatch_grant =
            crate::application::dispatch_capability::DispatchCapabilities::global()
                .mint(child_execution_id, tenant_id.clone());
        env.insert(
            crate::application::dispatch_capability::DISPATCH_TOKEN_ENV.to_string(),
            dispatch_grant.token().to_string(),
        );

        // Inject model alias so bootstrap.py routes this child agent's LLM calls to the
        // model the node configuration maps that alias to (`spec.llm_providers`).
        // Falls back to "default" when spec.runtime.model is not set in the manifest.
        env.insert(
            "AEGIS_MODEL_ALIAS".to_string(),
            agent.manifest.spec.runtime.model.clone(),
        );

        let execution_timeout_seconds = agent.manifest.execution_bound_seconds();
        let resources = if let Some(security) = &agent.manifest.spec.security {
            crate::domain::runtime::ResourceLimits {
                cpu_millis: Some(security.resources.cpu),
                memory_bytes: security.resources.memory_bytes(),
                disk_bytes: security.resources.disk_bytes(),
                timeout_seconds: security.resources.parse_timeout_seconds(),
            }
        } else {
            crate::domain::runtime::ResourceLimits {
                cpu_millis: None,
                memory_bytes: None,
                disk_bytes: None,
                timeout_seconds: None,
            }
        };

        let image = if let Some(custom_image) = agent.manifest.spec.runtime.image.as_deref() {
            crate::domain::step_image::of_this_node()
                .admit(custom_image, &tenant_id)
                .map_err(anyhow::Error::msg)?
        } else {
            let language = agent
                .manifest
                .spec
                .runtime
                .language
                .as_deref()
                .unwrap_or("");
            let version = agent.manifest.spec.runtime.version.as_deref().unwrap_or("");
            if let Some(ref reg) = self.runtime_registry {
                reg.resolve_to_run(language, version).map_err(|e| {
                    anyhow!("Unsupported Standard Runtime for judge: {language} {version}. {e}")
                })?
            } else {
                return Err(anyhow!(
                    "StandardRuntime registry not configured; cannot resolve judge agent image"
                ));
            }
        };

        let judge_inherited_mounts: Vec<VolumeMount> = {
            let is_judge = agent
                .manifest
                .metadata
                .labels
                .get("role")
                .map(|s| s.as_str())
                == Some("judge");
            if is_judge {
                self.build_judge_inherited_mounts(
                    &tenant_id,
                    parent_execution_id,
                    child_execution_id,
                    agent.manifest.spec.security.as_ref().map(|s| &s.filesystem),
                )
                .await?
            } else {
                Vec::new()
            }
        };

        // Provision the judge's own declared volumes from its manifest (mirrors start_execution logic).
        let mut own_volume_mounts = if !agent.manifest.spec.volumes.is_empty() {
            tracing::info!(
                "Creating volumes for child execution {}",
                child_execution_id.0
            );

            let storage_config = self
                .config
                .spec
                .storage
                .as_ref()
                .ok_or_else(|| anyhow!("Storage configuration not found in node config"))?;

            let volumes = self
                .volume_service
                .create_volumes_for_execution(
                    child_execution_id,
                    tenant_id.clone(),
                    &agent.manifest.spec.volumes,
                    &storage_config.backend,
                )
                .await?;

            tracing::info!(
                "Successfully created {} own volume(s) for child execution",
                volumes.len()
            );

            volumes
                .iter()
                .map(|volume| {
                    let spec = agent
                        .manifest
                        .spec
                        .volumes
                        .iter()
                        .find(|s| s.name == volume.name)
                        .expect("Volume spec not found for created volume");

                    let access_mode = match spec.access_mode.as_str() {
                        "read-only" => AccessMode::ReadOnly,
                        _ => AccessMode::ReadWrite,
                    };

                    volume.to_mount(PathBuf::from(&spec.mount_path), access_mode)
                })
                .collect::<Vec<VolumeMount>>()
        } else {
            Vec::new()
        };

        // AEGIS ADR-136 G4: the run's repositories at `/workspace/<label>`,
        // checked with the child's own volumes. The mounts from
        // `declared_mounts` on are the run's, not the child's own.
        let declared_mounts = own_volume_mounts.len();
        own_volume_mounts.extend(repository_mounts.into_iter().map(|m| m.mount));

        // Validate own volume mount paths (must be under /workspace, no overlaps with each other
        // or with inherited mounts).
        if !own_volume_mounts.is_empty() {
            let inherited_paths: Vec<String> = judge_inherited_mounts
                .iter()
                .map(|m| m.mount_point.to_string_lossy().to_string())
                .collect();

            for (index, mount) in own_volume_mounts.iter().enumerate() {
                let path = mount.mount_point.to_string_lossy().to_string();
                if !(path == "/workspace" || path.starts_with("/workspace/")) {
                    return Err(ExecutionError::Refused(format!(
                        "Invalid mount path '{path}': all mounts must be /workspace or /workspace/*"
                    ))
                    .into());
                }
                // AEGIS ADR-136 G4: a run's repository may sit beneath an
                // inherited mount, as it sat beneath the parent's own
                // `/workspace` volume the judge inherits; a child's own
                // declared volume may not.
                let is_run_repository = index >= declared_mounts;
                // Own volumes must not overlap with inherited mount paths.
                for inh in &inherited_paths {
                    let a = path.trim_end_matches('/');
                    let b = inh.trim_end_matches('/');
                    let nested_under_inherited = a.starts_with(&format!("{b}/"));
                    if a == b
                        || (nested_under_inherited && !is_run_repository)
                        || b.starts_with(&format!("{a}/"))
                    {
                        return Err(anyhow!(
                            "Child execution own mount '{}' overlaps with inherited mount '{}'",
                            path,
                            inh
                        ));
                    }
                }
            }

            // Check own mounts for mutual overlaps (skip /workspace root).
            let mut own_paths: Vec<String> = own_volume_mounts
                .iter()
                .map(|m| m.mount_point.to_string_lossy().to_string())
                .collect();
            own_paths.sort();
            for i in 0..own_paths.len() {
                for j in (i + 1)..own_paths.len() {
                    let a = own_paths[i].trim_end_matches('/');
                    let b = own_paths[j].trim_end_matches('/');
                    if a == "/workspace" || b == "/workspace" {
                        continue;
                    }
                    if a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
                    {
                        return Err(ExecutionError::Refused(format!(
                            "Overlapping mount paths are not allowed: '{}' and '{}'",
                            own_paths[i], own_paths[j]
                        ))
                        .into());
                    }
                }
            }
        }

        // Register own volumes with the NFS gateway (ADR-036).
        if let Some(ref gw) = self.nfs_gateway {
            for mount in &own_volume_mounts {
                let policy = FsalAccessPolicy::from_manifest(
                    agent.manifest.spec.security.as_ref().map(|s| &s.filesystem),
                    &mount.mount_point,
                );
                gw.register_volume(VolumeRegistration {
                    volume_id: mount.volume_id,
                    execution_id: child_execution_id,
                    workflow_execution_id: None,
                    run_repository: None,
                    container_uid: 1000,
                    container_gid: 1000,
                    policy,
                    mount_point: mount.mount_point.clone(),
                    remote_path: mount.remote_path.clone(),
                });
                tracing::info!(
                    "Registered own volume {} with NFS gateway for child execution {}",
                    mount.volume_id,
                    child_execution_id
                );
            }
        }

        // Merge inherited mounts and own mounts. Inherited mounts take precedence for
        // overlapping paths (validated above to not overlap, so this is a simple concat).
        let all_volumes = {
            let mut merged = judge_inherited_mounts.clone();
            merged.extend(own_volume_mounts);
            merged
        };

        let runtime_config = crate::domain::runtime::RuntimeConfig {
            language: agent
                .manifest
                .spec
                .runtime
                .language
                .clone()
                .unwrap_or_default(),
            version: agent
                .manifest
                .spec
                .runtime
                .version
                .clone()
                .unwrap_or_default(),
            isolation: agent.manifest.spec.runtime.isolation.clone(),
            env,
            issued_env: Default::default(),
            image_pull_policy: agent.manifest.spec.runtime.image_pull_policy,
            resources,
            execution: agent.manifest.spec.execution.clone().unwrap_or_default(),
            volumes: all_volumes,
            container_uid: 1000,
            container_gid: 1000,
            keep_container_on_failure: std::env::var("AEGIS_KEEP_CONTAINER")
                .map(|v| v.to_lowercase() == "true")
                .unwrap_or(false),
            image,
            bootstrap_path: agent
                .manifest
                .spec
                .advanced
                .as_ref()
                .and_then(|a| a.bootstrap_path.clone()),
            // The program the agent carries and the execution's input (AEGIS
            // ADR-005 O7b).
            program_files,
            program_input,
            filesystem: agent
                .manifest
                .spec
                .security
                .as_ref()
                .map(|s| s.filesystem.clone()),
            execution_id: child_execution_id,
            workflow_execution_id: None,
        };

        // The supervisor's bound on this execution, recorded so the container
        // reaper can end it once it has outlived it (ADR-040).
        child_execution.timeout_seconds = Some(execution_timeout_seconds);
        child_execution.start();

        // 6. Run Supervisor loop in background task.
        let supervisor = self.supervisor.clone();
        let repository = self.repository.clone();
        let workflow_runs = self.workflow_executions.clone();
        let event_bus = self.event_bus.clone();
        let monitor = Arc::new(ExecutionMonitor {
            execution_id: child_execution_id,
            agent_id,
            tenant_id: tenant_id.clone(),
            repository: repository.clone(),
            event_bus: event_bus.clone(),
        });

        // Judge agents may declare their own (nested) validation steps.
        let validation_pipeline = self.validation_pipeline(&agent, child_execution_id, &tenant_id);

        let cancellation_token = CancellationToken::new();
        let start = ChildStart {
            tenant_id: tenant_id.clone(),
            child: child_execution,
            parent: parent_execution_id,
            workflow_run: persisted_input.workflow_execution_id,
            connections_dropped,
            token: cancellation_token.clone(),
        };
        let token_entry = TokenEntry {
            tokens: self.cancellation_tokens.clone(),
            execution_id: child_execution_id,
        };
        let cortex_client = self.cortex_client.clone();
        let tenant_id_for_task = tenant_id.clone();
        let parent_execution_id_for_task = parent_execution_id;
        let parent_agent_id_for_task = parent_agent_id;
        let nfs_gateway_for_task = self.nfs_gateway.clone();

        let run = async move {
            // The container's dispatch token is revoked when this task ends.
            let _dispatch_grant = dispatch_grant;
            let _token_entry = token_entry;
            let result = supervisor
                .run_loop(
                    runtime_config,
                    runtime_input,
                    max_retries as u32,
                    monitor,
                    cancellation_token,
                    validation_pipeline,
                )
                .await;

            // The child's end takes away its own volume registrations and
            // only its own: the agent it judged keeps its registrations of
            // the same volumes (ADR-036's registry, per execution).
            if let Some(gateway) = nfs_gateway_for_task.as_ref() {
                gateway.deregister_execution(child_execution_id);
            }

            match result {
                Ok(final_output) => {
                    if let Some(mut exec) = unfinished_execution(
                        repository.as_ref(),
                        &tenant_id_for_task,
                        child_execution_id,
                    )
                    .await
                    {
                        exec.complete();
                        let total_iterations = exec.iterations().len() as u8;
                        if end_once(repository.as_ref(), &tenant_id_for_task, &exec).await {
                            StandardExecutionService::store_trajectory_in_cortex(
                                &cortex_client,
                                &exec,
                            );

                            let completed_at = Utc::now();
                            event_bus.publish_execution_event(ExecutionEvent::ExecutionCompleted {
                                execution_id: child_execution_id,
                                agent_id,
                                final_output: final_output.clone(),
                                total_iterations,
                                completed_at,
                            });

                            event_bus.publish_execution_event(
                                ExecutionEvent::ChildExecutionCompleted {
                                    execution_id: parent_execution_id_for_task,
                                    agent_id: parent_agent_id_for_task,
                                    child_execution_id,
                                    outcome: final_output,
                                    completed_at,
                                },
                            );
                        }
                    }
                }
                Err(RuntimeError::TimedOut(timeout_secs)) => {
                    if let Some(mut exec) = unfinished_execution(
                        repository.as_ref(),
                        &tenant_id_for_task,
                        child_execution_id,
                    )
                    .await
                    {
                        exec.fail(format!("Execution timed out after {timeout_secs} seconds"));
                        let total_iterations = exec.iterations().len() as u8;
                        if end_once(repository.as_ref(), &tenant_id_for_task, &exec).await {
                            event_bus.publish_execution_event(ExecutionEvent::ExecutionTimedOut {
                                execution_id: child_execution_id,
                                agent_id,
                                timeout_seconds: timeout_secs,
                                total_iterations,
                                timed_out_at: Utc::now(),
                            });
                        }
                    }
                }
                Err(RuntimeError::Cancelled) => {
                    end_cancelled(
                        repository.as_ref(),
                        workflow_runs.as_deref(),
                        &event_bus,
                        &tenant_id_for_task,
                        child_execution_id,
                        "Cancelled",
                    )
                    .await;
                }
                Err(e) => {
                    if let Some(mut exec) = unfinished_execution(
                        repository.as_ref(),
                        &tenant_id_for_task,
                        child_execution_id,
                    )
                    .await
                    {
                        exec.fail(e.to_string());
                        let total_iterations = exec.iterations().len() as u8;
                        if end_once(repository.as_ref(), &tenant_id_for_task, &exec).await {
                            event_bus.publish_execution_event(ExecutionEvent::ExecutionFailed {
                                execution_id: child_execution_id,
                                agent_id,
                                reason: e.to_string(),
                                total_iterations,
                                failed_at: Utc::now(),
                            });
                        }
                    }
                }
            }
        };

        // In a task of its own, on which the caller only waits: a caller that
        // goes away leaves no record that reads "running" and that nobody
        // runs.
        match self.this.upgrade() {
            Some(this) => tokio::spawn(async move { this.record_and_run(start, run).await })
                .await
                .context("the start's task did not finish")??,
            None => self.record_and_run(start, run).await?,
        }
        Ok(child_execution_id)
    }

    async fn delete_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<()> {
        StandardExecutionService::delete_execution_for_tenant(self, tenant_id, id).await
    }

    async fn record_llm_interaction(
        &self,
        execution_id: ExecutionId,
        iteration: u8,
        interaction: crate::domain::execution::LlmInteraction,
    ) -> Result<()> {
        if let Some(mut exec) = self.repository.find_record_unscoped(execution_id).await? {
            let tenant_id = exec.tenant_id.clone();
            if let Err(e) = exec.add_llm_interaction(iteration, interaction) {
                tracing::warn!(
                    "Failed to record LLM interaction for execution {} iteration {}: {}",
                    execution_id.0,
                    iteration,
                    e
                );
            } else {
                self.repository.save_for_tenant(&tenant_id, &exec).await?;
            }
        }
        Ok(())
    }

    async fn store_iteration_trajectory(
        &self,
        execution_id: ExecutionId,
        iteration: u8,
        trajectory: Vec<crate::domain::execution::TrajectoryStep>,
    ) -> Result<()> {
        if let Some(mut exec) = self.repository.find_by_id_unscoped(execution_id).await? {
            let tenant_id = exec.tenant_id.clone();
            if let Err(e) = exec.store_iteration_trajectory(iteration, trajectory) {
                tracing::warn!(
                    "Failed to record trajectory for execution {} iteration {}: {}",
                    execution_id.0,
                    iteration,
                    e
                );
            } else {
                self.repository.save_for_tenant(&tenant_id, &exec).await?;
            }
        }
        Ok(())
    }

    async fn store_policy_violation(
        &self,
        execution_id: ExecutionId,
        tool_name: String,
    ) -> Result<()> {
        if let Some(mut exec) = self.repository.find_record_unscoped(execution_id).await? {
            let tenant_id = exec.tenant_id.clone();
            exec.add_policy_violation(tool_name);
            self.repository.save_for_tenant(&tenant_id, &exec).await?;
        }
        Ok(())
    }

    async fn record_refinement(
        &self,
        execution_id: ExecutionId,
        iteration: u8,
        refinement: crate::domain::execution::CodeDiff,
    ) -> Result<()> {
        if let Some(mut exec) = self.repository.find_record_unscoped(execution_id).await? {
            let tenant_id = exec.tenant_id.clone();
            if let Err(e) = exec.store_refinement(iteration, refinement) {
                tracing::warn!(
                    "Failed to record the refinement for execution {} iteration {}: {}",
                    execution_id.0,
                    iteration,
                    e
                );
            } else {
                self.repository.save_for_tenant(&tenant_id, &exec).await?;
            }
        }
        Ok(())
    }

    async fn record_constructed_history(
        &self,
        execution_id: ExecutionId,
        iteration: u8,
        exhaustion: crate::domain::execution::Exhaustion,
    ) -> Result<()> {
        if let Some(mut exec) = self.repository.find_record_unscoped(execution_id).await? {
            let tenant_id = exec.tenant_id.clone();
            if let Err(e) = exec.store_constructed_history(iteration, exhaustion) {
                tracing::warn!(
                    "Failed to record the constructed history for execution {} iteration {}: {}",
                    execution_id.0,
                    iteration,
                    e
                );
            } else {
                self.repository.save_for_tenant(&tenant_id, &exec).await?;
            }
        }
        Ok(())
    }

    async fn record_execution_event(&self, event: ExecutionEvent) {
        self.event_bus.record_execution_event(event).await;
    }
}

impl StandardExecutionService {
    fn store_trajectory_in_cortex(
        cortex_client_opt: &Option<Arc<dyn CortexPatternPort>>,
        exec: &Execution,
    ) {
        if let Some(cortex) = cortex_client_opt {
            if let Some(last_iter) = exec.iterations().last() {
                if let Some(trajectory) = last_iter.trajectory.clone() {
                    if !trajectory.is_empty() {
                        let score = last_iter
                            .validation_results
                            .as_ref()
                            .and_then(|vr| vr.last_gradient())
                            .map(|g| g.score)
                            .unwrap_or(1.0);

                        let task = exec.input.intent.as_deref().unwrap_or_default();
                        let task_signature = crate::domain::task_signature::task_signature(task);
                        let steps = trajectory
                            .into_iter()
                            .enumerate()
                            .map(|(i, step)| TrajectoryStepCommand {
                                tool_name: step.tool_name,
                                arguments_json: step.arguments_json,
                                order_index: i as u32,
                            })
                            .collect();

                        let req = StoreTrajectoryPatternCommand {
                            task_signature,
                            steps,
                            success_score: score,
                            tenant_id: exec.tenant_id.to_string(),
                        };

                        let execution_id = exec.id.0;
                        let steps = req.steps.len();

                        let cortex_clone = cortex.clone();
                        tokio::spawn(async move {
                            if let Err(e) = cortex_clone.store_trajectory_pattern(req).await {
                                tracing::warn!(
                                    %execution_id,
                                    steps,
                                    error = %e,
                                    "Failed to store trajectory pattern in Cortex"
                                );
                            }
                        });
                    }
                }
            }
        }
    }
}

use super::attachment_args::parse_attachments;
use super::*;

/// Whether the execution's last try answered and a judge rejected the
/// answer (AEGIS ADR-141, Update of 2026-10-21, clause 15): the status stays
/// `failed` and `last_output` the answer, and `answer_rejected` says why.
fn answer_rejected(exec: &crate::domain::execution::Execution) -> bool {
    exec.iterations().last().is_some_and(|last| {
        last.output.is_some()
            && last
                .validation_results
                .as_ref()
                .and_then(|results| results.semantic.as_ref())
                .is_some_and(|semantic| !semantic.success)
    })
}

impl ToolInvocationService {
    /// Whether this read reaches every tenant: an active operator
    /// escalation and no `tenant_id` named (AEGIS ADR-129 D17). A named
    /// tenant is read as that tenant, through `enforce_tenant_arg`.
    pub(super) fn reads_every_tenant(
        args: &Value,
        scope: &crate::domain::iam::TenantScope,
    ) -> bool {
        scope.is_escalated() && args.get("tenant_id").is_none() && args.get("tenant").is_none()
    }

    /// An escalated operator's read of execution `exec_id` in whatever
    /// tenant holds it (AEGIS ADR-129 D17): the store's explicit, audited
    /// operator lookup, opened by the scope's escalation, never an unscoped
    /// read of an id the call carried (AEGIS DEC-83 c7). An id no tenant
    /// holds answers "Execution not found", as the scoped read does.
    pub(super) async fn execution_for_operator(
        &self,
        scope: &crate::domain::iam::TenantScope,
        exec_id: crate::domain::execution::ExecutionId,
    ) -> anyhow::Result<crate::domain::execution::Execution> {
        let operator = crate::domain::repository::OperatorRead::of_scope(scope)
            .ok_or_else(|| anyhow::anyhow!("Execution not found"))?;
        let repo = self.execution_repository.as_ref().ok_or_else(|| {
            anyhow::anyhow!("the execution store is not configured for the operator lookup")
        })?;
        repo.find_by_id_for_operator(&operator, exec_id)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .ok_or_else(|| anyhow::anyhow!("Execution not found"))
    }

    /// The record of run `exec_id` of `tenant_id`, where the caller is shown
    /// it ([`RunsShown`](crate::application::run_access::RunsShown)). A run
    /// they are not shown is answered as one the tenant does not hold.
    async fn run_shown_to(
        &self,
        caller: Option<&crate::domain::iam::UserIdentity>,
        scope: &crate::domain::iam::TenantScope,
        tenant_id: &crate::domain::tenant::TenantId,
        exec_id: crate::domain::execution::ExecutionId,
    ) -> anyhow::Result<crate::domain::execution::Execution> {
        let run = self
            .execution_service
            .get_execution_record_for_tenant(tenant_id, exec_id)
            .await?;
        let shown =
            crate::application::run_access::RunsShown::for_dispatch(scope, caller, tenant_id);
        if !shown.holds(&run) {
            anyhow::bail!("Execution not found");
        }
        Ok(run)
    }

    pub(super) async fn invoke_aegis_task_execute_tool(
        &self,
        args: &mut Value,
        _security_context: &crate::domain::security_context::SecurityContext,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let agent_ref = args
            .get("agent_id")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(
                    "aegis.task.execute requires 'agent_id' string".to_string(),
                )
            })?;

        // AEGIS ADR-131 U6: the goal this execution is started for, checked
        // before anything starts.
        let goal_id = match self
            .goal_for_start("aegis.task.execute", args, caller_identity, _scope)
            .await?
        {
            Ok(goal_id) => goal_id,
            Err(refused) => return Ok(refused),
        };

        let mut input = args.get("input").cloned().unwrap_or(serde_json::json!({}));
        let intent = args
            .get("intent")
            .and_then(|v| v.as_str())
            .map(String::from);
        let version = args
            .get("version")
            .and_then(|v| v.as_str())
            .map(str::to_string);

        // ADR-113: parse attachments from the SEAL JSON-RPC tool call args so
        // they reach `ExecutionInput.attachments` and get merged into
        // `input.attachments` by `prepare_execution_input` downstream.
        let attachments = parse_attachments(args)?;
        // Zaru ADR-0055 D14: the dispatch's binding choices ride in the
        // input's reserved key `contexts`.
        super::context_args::carry_contexts(args, &mut input)?;
        super::repository_args::carry_repositories(args, &mut input)?;
        // AEGIS ADR-126, Update of 2026-10-07 (2), clauses 3 and 3a: the
        // conversation the run was started from, only as the facade wrote it.
        super::context_args::carry_conversation(args, &mut input);
        super::context_args::carry_started_from(args, &mut input);
        // AEGIS ADR-164 (zaru Q-127): and whether who chose it is known.
        super::context_args::carry_input_unknown(args, &mut input);

        // The run's tenant is the verified one (`enforce_tenant_arg`: the
        // caller's, or an ADR-100 / ADR-129 D17 named one), written over any
        // `tenant_id` the caller put inside `input`: `do_start_execution`
        // takes the run's tenant from that key (ITEM-116).
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        super::bind_input_tenant(&mut input, &tenant_id);

        let agent_id = if let Ok(uuid) = uuid::Uuid::parse_str(&agent_ref) {
            if version.is_some() {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.task.execute",
                    "error": "version parameter is only supported when identifying agents by name, not UUID"
                })));
            }
            crate::domain::agent::AgentId(uuid)
        } else if let Some(ver) = version {
            match self
                .agent_lifecycle
                .lookup_agent_for_tenant_with_version(&tenant_id, &agent_ref, &ver)
                .await
            {
                Ok(Some(id)) => id,
                Ok(None) => {
                    return Ok(ToolInvocationResult::Direct(serde_json::json!({
                        "tool": "aegis.task.execute",
                        "error": format!("Agent '{agent_ref}' version '{ver}' not found")
                    })));
                }
                Err(e) => {
                    return Ok(ToolInvocationResult::Direct(serde_json::json!({
                        "tool": "aegis.task.execute",
                        "error": format!("Agent '{agent_ref}' version '{ver}' not found: {e}")
                    })));
                }
            }
        } else {
            match self
                .agent_lifecycle
                .lookup_agent_visible_for_tenant(&tenant_id, &agent_ref)
                .await
            {
                Ok(Some(id)) => id,
                _ => {
                    return Ok(ToolInvocationResult::Direct(serde_json::json!({
                        "tool": "aegis.task.execute",
                        "error": format!("Agent '{agent_ref}' not found")
                    })));
                }
            }
        };

        match self
            .execution_service
            .start_execution_in_scope(
                agent_id,
                crate::domain::execution::ExecutionInput {
                    intent,
                    input,
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments,
                },
                "aegis-system-agent-runtime".to_string(),
                caller_identity,
                _scope,
            )
            .await
        {
            Ok(exec_id) => {
                if let Some(closed) = self
                    .bind_to_goal(
                        goal_id,
                        &exec_id.to_string(),
                        crate::domain::goal::BoundKind::Agent,
                    )
                    .await
                {
                    return Ok(ToolInvocationResult::Direct(closed));
                }
                Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.task.execute",
                    "execution_id": exec_id.to_string(),
                    "status": "started"
                })))
            }
            Err(e) => {
                // AEGIS ADR-005 O6: a refused start answers the refusal itself.
                let error = match e.downcast_ref::<crate::domain::execution::ExecutionError>() {
                    Some(refused @ crate::domain::execution::ExecutionError::Refused(_)) => {
                        refused.to_string()
                    }
                    _ => format!("Failed to start task execution: {e}"),
                };
                Ok(ToolInvocationResult::Direct(
                    super::start_refusals::start_refused("aegis.task.execute", error, &e),
                ))
            }
        }
    }

    pub(super) async fn invoke_aegis_task_status_tool(
        &self,
        args: &mut Value,
        caller: Option<&crate::domain::iam::UserIdentity>,
        scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        // ADR-097: bind/verify the requested tenant against the authenticated
        // scope before any execution data is touched. Without this gate any
        // caller could read any tenant's execution by guessing its UUID.
        let all_tenants = Self::reads_every_tenant(args, scope);
        let tenant_id = Self::enforce_tenant_arg(args, scope)?;

        let exec_id_str = args
            .get("execution_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(
                    "aegis.task.status requires 'execution_id' string".to_string(),
                )
            })?;

        let exec_id = crate::domain::execution::ExecutionId(
            uuid::Uuid::parse_str(exec_id_str)
                .map_err(|e| SealSessionError::InvalidArguments(format!("Invalid UUID: {e}")))?,
        );

        let fetched = if all_tenants {
            // AEGIS ADR-129 D17: under an active escalation, any tenant's
            // execution by its id, as the REST route reads it for an operator,
            // through the operator lookup (AEGIS DEC-83 c7).
            self.execution_for_operator(scope, exec_id).await
        } else {
            self.run_shown_to(caller, scope, &tenant_id, exec_id).await
        };
        match fetched {
            Ok(exec) => {
                let last_iter = exec.iterations().last();
                Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.task.status",
                    "execution_id": exec_id_str,
                    "agent_id": exec.agent_id.0.to_string(),
                    "tenant_id": exec.tenant_id.as_str(),
                    "started_by": exec.started_by(),
                    "status": format!("{:?}", exec.status).to_lowercase(),
                    "started_at": exec.started_at,
                    "ended_at": exec.ended_at,
                    "iteration_count": exec.iterations().len(),
                    "last_output": last_iter.and_then(|i| i.output.as_ref()),
                    "produced_files": exec.produced_files(),
                    "last_error": last_iter.and_then(|i| i.error.as_ref().map(|e| format!("{e:?}"))),
                    "error": exec.error,
                    "answer_rejected": answer_rejected(&exec)
                })))
            }
            Err(e) => Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.task.status",
                "error": format!("Failed to get execution: {e}")
            }))),
        }
    }

    /// Blocking poll tool — waits for an execution to reach a terminal state.
    /// Polls every `poll_interval_seconds` (default 10s, at least 1s) up to
    /// `timeout_seconds` (default and at most 600s).
    /// Returns the final execution status, output, and error (if any).
    pub(super) async fn invoke_aegis_task_wait_tool(
        &self,
        args: &mut Value,
        caller: Option<&crate::domain::iam::UserIdentity>,
        scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        // ADR-097: bind/verify the requested tenant against the authenticated
        // scope before any execution data is touched. Without this gate any
        // caller could poll any tenant's execution by guessing its UUID.
        let tenant_id = Self::enforce_tenant_arg(args, scope)?;

        let exec_id_str = args
            .get("execution_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(
                    "aegis.task.wait requires 'execution_id' string".to_string(),
                )
            })?;

        let exec_id = crate::domain::execution::ExecutionId(
            uuid::Uuid::parse_str(exec_id_str)
                .map_err(|e| SealSessionError::InvalidArguments(format!("Invalid UUID: {e}")))?,
        );

        let bounds = super::wait_bounds(args, 10, 600);
        let timeout = bounds.timeout_secs;

        loop {
            match self.run_shown_to(caller, scope, &tenant_id, exec_id).await {
                Ok(exec) => {
                    let status_str = format!("{:?}", exec.status).to_lowercase();
                    let is_terminal = matches!(
                        exec.status,
                        crate::domain::execution::ExecutionStatus::Completed
                            | crate::domain::execution::ExecutionStatus::Failed
                            | crate::domain::execution::ExecutionStatus::Cancelled
                    );

                    if is_terminal {
                        let last_iter = exec.iterations().last();
                        return Ok(ToolInvocationResult::Direct(serde_json::json!({
                            "tool": "aegis.task.wait",
                            "execution_id": exec_id_str,
                            "agent_id": exec.agent_id.0.to_string(),
                            "status": status_str,
                            "started_at": exec.started_at,
                            "ended_at": exec.ended_at,
                            "iteration_count": exec.iterations().len(),
                            "last_output": last_iter.and_then(|i| i.output.as_ref()),
                            "produced_files": exec.produced_files(),
                            "last_error": last_iter.and_then(|i| i.error.as_ref().map(|e| format!("{e:?}"))),
                            "error": exec.error,
                            "answer_rejected": answer_rejected(&exec)
                        })));
                    }

                    if std::time::Instant::now() >= bounds.deadline {
                        return Ok(ToolInvocationResult::Direct(serde_json::json!({
                            "tool": "aegis.task.wait",
                            "execution_id": exec_id_str,
                            "status": status_str,
                            "timed_out": true,
                            "message": format!("Execution still {} after {}s timeout", status_str, timeout),
                            "iteration_count": exec.iterations().len()
                        })));
                    }

                    tokio::time::sleep(bounds.pause()).await;
                }
                Err(e) => {
                    return Ok(ToolInvocationResult::Direct(serde_json::json!({
                        "tool": "aegis.task.wait",
                        "execution_id": exec_id_str,
                        "error": format!("Failed to get execution: {e}")
                    })));
                }
            }
        }
    }

    pub(super) async fn invoke_aegis_task_logs_tool(
        &self,
        args: &mut Value,
        caller: Option<&crate::domain::iam::UserIdentity>,
        scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        // ADR-097: bind/verify the requested tenant against the authenticated
        // scope before any execution data is touched. Without this gate any
        // caller could read any tenant's execution events by guessing its UUID.
        let all_tenants = Self::reads_every_tenant(args, scope);
        let tenant_id = Self::enforce_tenant_arg(args, scope)?;

        let exec_id_str = args
            .get("execution_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(
                    "aegis.task.logs requires 'execution_id' string".to_string(),
                )
            })?;

        let exec_id = crate::domain::execution::ExecutionId(
            uuid::Uuid::parse_str(exec_id_str).map_err(|e| {
                SealSessionError::InvalidArguments(format!(
                    "aegis.task.logs: invalid execution_id UUID: {e}"
                ))
            })?,
        );

        let limit: usize = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| (n as usize).min(200))
            .unwrap_or(50);
        let offset: usize = args
            .get("offset")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(0);

        // The gate is here: `run_shown_to` answers an error for a run that
        // is not the tenant's or that the caller is not shown, so its UUID
        // cannot reach the unscoped events query below.
        let fetched = if all_tenants {
            // AEGIS ADR-129 D17: under an active escalation, any tenant's,
            // through the operator lookup (AEGIS DEC-83 c7).
            self.execution_for_operator(scope, exec_id).await
        } else {
            self.run_shown_to(caller, scope, &tenant_id, exec_id).await
        };
        let execution = match fetched {
            Ok(execution) => execution,
            Err(error) => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.task.logs",
                    "error": format!("Failed to fetch execution: {error}")
                })));
            }
        };

        let repo = match &self.workflow_execution_repo {
            Some(repo) => repo.clone(),
            None => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.task.logs",
                    "error": "Workflow execution repository not configured"
                })));
            }
        };

        let events = match repo.find_events_by_execution(exec_id, limit, offset).await {
            Ok(events) => events,
            Err(error) => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.task.logs",
                    "error": format!("Failed to fetch execution events: {error}")
                })));
            }
        };

        Ok(ToolInvocationResult::Direct(serde_json::json!({
            "tool": "aegis.task.logs",
            "execution_id": exec_id_str,
            "agent_id": execution.agent_id.0.to_string(),
            "status": format!("{:?}", execution.status).to_lowercase(),
            "events": events,
            "total": events.len(),
            "limit": limit,
            "offset": offset,
        })))
    }

    /// Handler for `aegis.task.list`: a page of the tenant's runs, or of one
    /// agent's, of those the caller is shown
    /// ([`RunsShown`](crate::application::run_access::RunsShown)).
    pub(super) async fn invoke_aegis_task_list_tool(
        &self,
        args: &mut Value,
        caller: Option<&crate::domain::iam::UserIdentity>,
        scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        use crate::domain::repository::{ExecutionsOf, ListPage};
        // ADR-097: bind/verify the requested tenant against the authenticated
        // scope and thread it through the repository query. Prior to this
        // fix the captured tenant was discarded and the handler invoked the
        // unscoped `list_executions`, which routed to the global
        // `TenantId::consumer()` singleton — leaking every consumer-tier
        // execution across all callers.
        let all_tenants = Self::reads_every_tenant(args, scope);
        let tenant_id = Self::enforce_tenant_arg(args, scope)?;

        let agent_id = args
            .get("agent_id")
            .and_then(|v| v.as_str())
            .and_then(|s| uuid::Uuid::parse_str(s).ok())
            .map(crate::domain::agent::AgentId);

        /// The most executions one page holds.
        const LONGEST_PAGE: u64 = 200;
        let asked = |name: &str| args.get(name).and_then(|v| v.as_u64());
        let limit = asked("limit").unwrap_or(20).min(LONGEST_PAGE) as usize;
        let offset = asked("offset").unwrap_or(0) as usize;

        // One row more than the page says whether another page follows.
        let listed = if all_tenants && agent_id.is_none() {
            // AEGIS ADR-129 D17: under an active escalation and without an
            // `agent_id`, the most recent executions of every tenant, each
            // carrying its `tenant_id`, as the REST route lists them for an
            // operator.
            match &self.execution_repository {
                Some(repo) => repo
                    .list_rows(&ExecutionsOf::EveryTenant, true, limit + 1, offset)
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}")),
                None => Err(anyhow::anyhow!(
                    "the execution store is not configured for the all-tenant list"
                )),
            }
        } else {
            let shown =
                crate::application::run_access::RunsShown::for_dispatch(scope, caller, &tenant_id);
            match shown.list_in(&tenant_id, agent_id) {
                Some(of) => {
                    self.execution_service
                        .list_execution_rows(&of, true, limit + 1, offset)
                        .await
                }
                None => Ok(Vec::new()),
            }
        };
        match listed {
            Ok(rows) => {
                let page = ListPage::of(rows, limit, offset);
                let entries: Vec<serde_json::Value> = page
                    .rows
                    .iter()
                    .map(|e| {
                        serde_json::json!({
                            "id": e.id.0.to_string(),
                            "agent_id": e.agent_id.0.to_string(),
                            "tenant_id": e.tenant_id.as_str(),
                            "started_by": e.started_by,
                            "status": format!("{:?}", e.status).to_lowercase(),
                            "started_at": e.started_at,
                            "ended_at": e.ended_at,
                            "iteration_count": e.iteration_count,
                            "summary": super::summary::summarize_intent(&e.intent_start),
                        })
                    })
                    .collect();

                Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.task.list",
                    "count": entries.len(),
                    "executions": entries,
                    "limit": limit,
                    "offset": offset,
                    "next_offset": page.next_offset,
                })))
            }
            Err(e) => Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.task.list",
                "error": format!("Failed to list executions: {e}")
            }))),
        }
    }

    pub(super) async fn invoke_aegis_task_cancel_tool(
        &self,
        args: &mut Value,
        scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        // ADR-097: bind/verify the requested tenant against the authenticated
        // scope before any execution data is touched. Without this gate any
        // caller could cancel any tenant's execution by guessing its UUID.
        let tenant_id = Self::enforce_tenant_arg(args, scope)?;

        let exec_id_str = args
            .get("execution_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(
                    "aegis.task.cancel requires 'execution_id' string".to_string(),
                )
            })?;

        let exec_id = crate::domain::execution::ExecutionId(
            uuid::Uuid::parse_str(exec_id_str)
                .map_err(|e| SealSessionError::InvalidArguments(format!("Invalid UUID: {e}")))?,
        );

        // AEGIS ADR-131 U39: the cancel ends this one execution and leaves
        // the goal it is bound to as it was, so the corrected execution can
        // start next under the same goal; `aegis.goal.cancel` ends the goal.
        let cancel = self
            .execution_service
            .cancel_execution_for_tenant(&tenant_id, exec_id)
            .await;
        // The execution has stopped also when a run below it could not be
        // cancelled; the answer then names what is left as well.
        let left = match cancel.map_err(|e| e.downcast::<crate::application::cluster::LeftBelow>())
        {
            Ok(()) => None,
            Err(Ok(left)) => Some(left),
            Err(Err(e)) => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.task.cancel",
                    "cancelled": false,
                    "error": format!("Failed to cancel execution: {e}")
                })));
            }
        };
        // A cancel of an execution that had already ended leaves it as it
        // was; the answer carries the state the execution is in after the
        // cancel, so the caller sees "failed" (with the reason in
        // aegis.task.status) rather than a cancellation that did not happen.
        let mut answer = match self
            .execution_service
            .get_execution_for_tenant(&tenant_id, exec_id)
            .await
        {
            Ok(exec) => serde_json::json!({
                "tool": "aegis.task.cancel",
                "cancelled": exec.status == crate::domain::execution::ExecutionStatus::Cancelled,
                "status": format!("{:?}", exec.status).to_lowercase(),
                "execution_id": exec_id_str
            }),
            Err(_) => serde_json::json!({
                "tool": "aegis.task.cancel",
                "cancelled": true,
                "execution_id": exec_id_str
            }),
        };
        if let Some(left) = left {
            let ids: Vec<String> = left.left.iter().map(ToString::to_string).collect();
            answer["left_running"] = serde_json::json!(ids);
            answer["error"] = serde_json::json!(left.to_string());
        }
        Ok(ToolInvocationResult::Direct(answer))
    }

    /// Handler for `aegis.task.remove`: asks who may remove the record first
    /// and whether the run has ended second, so that nobody else learns that
    /// there is a run.
    pub(super) async fn invoke_aegis_task_remove_tool(
        &self,
        args: &mut Value,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        // ADR-097: bind/verify the requested tenant against the authenticated
        // scope before any execution data is touched. Without this gate any
        // caller could delete any tenant's execution by guessing its UUID.
        let tenant_id = Self::enforce_tenant_arg(args, scope)?;

        let exec_id_str = args
            .get("execution_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(
                    "aegis.task.remove requires 'execution_id' string".to_string(),
                )
            })?;

        let exec_id = crate::domain::execution::ExecutionId(
            uuid::Uuid::parse_str(exec_id_str)
                .map_err(|e| SealSessionError::InvalidArguments(format!("Invalid UUID: {e}")))?,
        );

        let not_removed = |why: &str| {
            Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.task.remove",
                "removed": false,
                "error": format!("Failed to remove execution: {why}")
            })))
        };

        let run = match self
            .execution_service
            .get_execution_record_for_tenant(&tenant_id, exec_id)
            .await
        {
            Ok(run) => Some(run),
            Err(error) if error.is::<crate::domain::repository::RepositoryError>() => {
                tracing::error!(%error, execution = %exec_id, "a run to remove could not be read");
                return not_removed("the run could not be read");
            }
            Err(_) => None,
        };
        let may = match &run {
            Some(run) => {
                crate::application::run_access::may_remove_run(
                    caller_identity,
                    scope.decides_approvals(),
                    &tenant_id,
                    run.initiating_user_sub.as_deref(),
                )
                .await
            }
            None => false,
        };
        if !may {
            return not_removed("Execution not found");
        }

        match self
            .execution_service
            .delete_execution_for_tenant(&tenant_id, exec_id)
            .await
        {
            Ok(_) => Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.task.remove",
                "removed": true,
                "execution_id": exec_id_str
            }))),
            Err(error) => match error.downcast_ref::<crate::domain::execution::ExecutionError>() {
                Some(refusal) => not_removed(&refusal.to_string()),
                None => {
                    tracing::error!(%error, execution = %exec_id, "a run could not be removed");
                    not_removed("the run could not be deleted")
                }
            },
        }
    }
}

impl ToolInvocationService {
    /// The profile of the definition a starting tool names (AEGIS ADR-140
    /// Updates, 2026-12-13, D-b revised item 4 (d)): the agent
    /// `aegis.task.execute` names, or the workflow `aegis.workflow.run`
    /// names, resolved as the tool resolves it. `None` for any other tool,
    /// for a definition with no profile, and for one not found, whose own
    /// call then answers for itself.
    pub(super) async fn definition_profile_of(
        &self,
        tool_name: &str,
        args: &Value,
        tenant_id: &crate::domain::tenant::TenantId,
    ) -> Option<uuid::Uuid> {
        let version = args.get("version").and_then(|v| v.as_str());
        match tool_name {
            "aegis.task.execute" => {
                let agent_ref = args.get("agent_id").and_then(|v| v.as_str())?;
                let agent_id = if let Ok(uuid) = uuid::Uuid::parse_str(agent_ref) {
                    crate::domain::agent::AgentId(uuid)
                } else if let Some(version) = version {
                    self.agent_lifecycle
                        .lookup_agent_for_tenant_with_version(tenant_id, agent_ref, version)
                        .await
                        .ok()
                        .flatten()?
                } else {
                    self.agent_lifecycle
                        .lookup_agent_visible_for_tenant(tenant_id, agent_ref)
                        .await
                        .ok()
                        .flatten()?
                };
                self.agent_lifecycle
                    .get_agent_visible(tenant_id, agent_id)
                    .await
                    .ok()?
                    .manifest
                    .spec
                    .profile
            }
            "aegis.workflow.run" => {
                let name = args.get("name").and_then(|v| v.as_str())?;
                self.workflow_for_run(tenant_id, name, version)
                    .await?
                    .spec
                    .profile
            }
            _ => None,
        }
    }
}

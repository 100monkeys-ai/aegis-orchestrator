// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The tool invocation service's half of the approval gate (AEGIS ADR-126):
//! the run of a stored call on its user's approval, and the tool
//! `aegis.approval.status`.

use super::*;
use crate::application::tool_approval_service::{ApprovedCallRunner, ToolApprovalError};
use crate::domain::iam::{IdentityKind, TenantScope, UserIdentity};
use crate::domain::tool_approval::{ToolApprovalId, ToolApprovalRequest};

impl ToolInvocationService {
    /// Run a stored call through the dispatch stages after the gate (the
    /// inner-loop judge, then dispatch), with the stored arguments, as the
    /// request's user, under the security context the call was evaluated
    /// under, looked up by name now, and under the stored choice of bindings
    /// (its profile, else its contexts). The agent's iteration has ended, so
    /// the run carries iteration 0 and no tool history, as a SEAL call does.
    async fn run_stored_call(&self, request: &ToolApprovalRequest) -> Result<Value, String> {
        // AEGIS ADR-157 D4, D6: a workflow's own host action runs here as
        // that run's step, with its arguments and under its placement, never
        // as the MCP tool of the same name; the run's authority (ADR-142),
        // not a security context, is what admits it.
        if let Some(outcome) = self.workflow_host_action_on_approval(request).await {
            return outcome;
        }
        // So does a workflow's own `tool_call`: its run's record says which
        // connections it chose.
        if let Some(outcome) = self.workflow_tool_call_on_approval(request).await {
            return outcome;
        }
        // An agent's registration of a manifest declaring `unattended`: the
        // person's approval of its card registers that manifest (AEGIS
        // ADR-164, Update of 2026-12-16, item 3).
        if request.tool_name == crate::domain::tool_approval::REGISTRATION_CONSENT_TOOL {
            return self.register_on_consent(request).await;
        }
        // A person's one answer for the read tools of an own server's
        // provider registration (AEGIS DEC-137 c10).
        if request.tool_name == crate::domain::tool_approval::PROVIDER_READS_TOOL {
            return self.confirm_reads_on_approval(request).await;
        }
        let security_context = self
            .security_context_repo
            .find_by_name(&request.security_context_name)
            .await
            .map_err(|e| {
                format!(
                    "Failed to load security context '{}': {e}",
                    request.security_context_name
                )
            })?
            .ok_or_else(|| {
                format!(
                    "Security context '{}' no longer exists",
                    request.security_context_name
                )
            })?;
        // A workload's call runs as that workload, never as a consumer
        // (AEGIS ADR-164 W9).
        let identity = match super::facade::recorded_caller(
            &request.user_sub,
            None,
            request.workload_initiator.as_ref(),
            &request.tenant_id,
        ) {
            Some(workload) => workload,
            None => UserIdentity {
                sub: request.user_sub.clone(),
                realm_slug: "zaru-consumer".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::ConsumerUser {
                    // The person's tier now (AEGIS ADR-081, Update of 2026-12-12).
                    zaru_tier: self
                        .person_tier(&request.user_sub, &security_context)
                        .await
                        .map_err(|e| e.to_string())?,
                    tenant_id: request.tenant_id.clone(),
                },
            },
        };
        let tenant_scope =
            TenantScope::new(request.tenant_id.clone(), identity.identity_kind.clone())
                .with_workload(request.workload_initiator.clone())
                .with_card_answered()
                // What the approved call starts carries the scopes of the
                // key behind it (aa ITEM-417).
                .with_key_scopes(request.key_scopes.clone());
        let chain = stored_chain(request);
        let call_contexts = self
            .stored_choice(request, &chain)
            .await
            .map_err(|e| e.to_string())?;
        // AEGIS ADR-140 D6: the stored call of a person's own server names
        // the connection it was approved on; its profiles, read now, still
        // have to hold it.
        if chain.primary().is_some() && self.admits_own_servers(&security_context.name) {
            if let Some(family) = self.own_server_family(&request.tool_name) {
                let stored = request
                    .arguments
                    .get("_own_mcp_binding")
                    .and_then(Value::as_str);
                let held = match call_contexts.as_ref().map(|held| held.server(family)) {
                    Some(crate::domain::execution::ServerChoice::Bindings(ids)) => ids
                        .iter()
                        .any(|id| stored == Some(id.0.to_string().as_str())),
                    _ => false,
                };
                if !held {
                    return Err(crate::domain::own_mcp::binding_required_sentence(family));
                }
            }
        }
        // AEGIS ADR-140 D7: the profiles of the call's run are asked again
        // now, for the tool and for the connections they hold.
        let held_now = self
            .profiles_at_answer(&request.tenant_id, request.execution_id, &request.tool_name)
            .await?;
        let invocation_id = ToolInvocationId::new();
        let started_at = Instant::now();
        self.publish_invocation_requested(
            invocation_id,
            request.execution_id,
            request.agent_id,
            &request.tool_name,
            &request.arguments,
        );
        tracing::info!(
            approval_id = %request.id,
            tool_name = %request.tool_name,
            user_sub = %request.user_sub,
            "Running a stored tool call on its user's approval"
        );
        // Where the call's run has its files from is read again: a yes does
        // not lift what such a run is refused.
        if let Some(sentence) = self
            .run_origin_refusal(
                &tenant_scope,
                request.execution_id,
                &request.tool_name,
                &request.arguments,
            )
            .await
        {
            return Err(sentence);
        }
        // A workflow's own apply of a provider state runs as its run's step:
        // only the run's record says which connections it chose.
        if let Some(outcome) = self.workflow_provider_state_on_approval(request).await {
            return outcome;
        }
        // AEGIS ADR-147 C5: a run's tree landing is answered here, for the
        // workflow's own landing step and its person only.
        if request.tool_name == crate::infrastructure::tool_router::TREE_LAND_TOOL {
            if !security_context.permits_tool_name(&request.tool_name) {
                return Err(format!(
                    "security context '{}' does not permit tool '{}'",
                    security_context.name, request.tool_name
                ));
            }
            return self
                .tree_land_for_interpreter(
                    &request.tenant_id,
                    request.execution_id,
                    &request.user_sub,
                    &request.arguments,
                )
                .await
                .map_err(|e| e.to_string());
        }
        // AEGIS ADR-149 C2: a run's archive push is answered here, for the
        // workflow's own push step and its person only.
        if request.tool_name == crate::infrastructure::tool_router::ARCHIVE_PUSH_TOOL {
            if !security_context.permits_tool_name(&request.tool_name) {
                return Err(format!(
                    "security context '{}' does not permit tool '{}'",
                    security_context.name, request.tool_name
                ));
            }
            return self
                .archive_push_for_interpreter(
                    &request.tenant_id,
                    request.execution_id,
                    &request.user_sub,
                    &request.arguments,
                )
                .await
                .map_err(|e| e.to_string());
        }
        // A secret's write or delete runs here, on its person's answer, with
        // the value held for it; never through the dispatch of the tool.
        if super::secrets::changes_a_secret(&request.tool_name) {
            if !security_context.permits_tool_name(&request.tool_name) {
                return Err(format!(
                    "security context '{}' does not permit tool '{}'",
                    security_context.name, request.tool_name
                ));
            }
            if let Some(outcome) = self.secret_call_on_approval(request).await {
                return outcome;
            }
        }
        // AEGIS ADR-164 W2: a workload identity change runs here, on its
        // person's answer, every rule checked again; never through the
        // dispatch of the tool.
        if super::identity::identity_change(&request.tool_name).is_some() {
            if !security_context.permits_tool_name(&request.tool_name) {
                return Err(format!(
                    "security context '{}' does not permit tool '{}'",
                    security_context.name, request.tool_name
                ));
            }
            if let Some(outcome) = self.identity_call_on_approval(request).await {
                return outcome;
            }
        }
        let dispatch = self.dispatch_after_gate(
            &request.agent_id,
            request.execution_id,
            &tenant_scope,
            &security_context,
            request.tool_name.clone(),
            request.arguments.clone(),
            0,
            Vec::new(),
            Some(&identity),
            invocation_id,
            started_at,
            call_contexts.as_ref(),
            &chain,
        );
        match super::facade::at_answer(request.execution_id, held_now, dispatch).await {
            Ok(ToolInvocationResult::Direct(value)) => Ok(value),
            // A tool that runs inside the agent's container (cmd.run) needs
            // the live container, which ended with its iteration.
            Ok(ToolInvocationResult::DispatchRequired(_)) => Err(format!(
                "tool '{}' runs inside the agent's container, which has ended; \
                 an approved call of it cannot be run by the orchestrator",
                request.tool_name
            )),
            Err(e) => Err(e.to_string()),
        }
    }
}

#[async_trait::async_trait]
impl ApprovedCallRunner for ToolInvocationService {
    /// Run the stored call. An apply of a provider state that is no longer
    /// what its card showed makes no call, and its person is asked again.
    async fn run_approved_call(&self, request: &ToolApprovalRequest) -> Result<Value, String> {
        let outcome = self.run_stored_call(request).await;
        self.or_asked_again(request, outcome).await
    }

    /// A workflow's own fleet step that names this member's own host is run
    /// by a member on another host (AEGIS ADR-157 D6, Placement).
    async fn is_for_another_member(&self, request: &ToolApprovalRequest) -> bool {
        self.approved_step_is_another_members(request).await
    }

    /// A workflow's own apply is told from what each host recorded, a review
    /// that runs nothing is answered, and of any other call nothing is known.
    async fn take_up_lost_call(
        &self,
        request: &ToolApprovalRequest,
    ) -> Option<Result<Value, String>> {
        if request.tool_name == crate::domain::tool_approval::ENVIRONMENT_ENTER_TOOL {
            return self.workflow_host_action_on_approval(request).await;
        }
        self.take_up_host_apply(request).await
    }

    /// Only the card of a provider state's apply names a connection that can
    /// become one for something else.
    async fn still_as_on_its_card(&self, request: &ToolApprovalRequest) -> bool {
        request.tool_name != "aegis.provider_state.apply"
            || self
                .app_of_card_stands(&request.tenant_id, &request.user_sub, &request.arguments)
                .await
    }

    /// Read as the run reads it (`gateway_acting`): the choice of the
    /// execution's record where it has one, else the stored call's own. A
    /// workflow's own step has its run's; of a run that is gone, as of a
    /// record that cannot be read, nothing is said.
    async fn connections_of(
        &self,
        request: &ToolApprovalRequest,
    ) -> Option<Vec<crate::domain::credential::CredentialBindingId>> {
        let (server, _) = self.remote_tool_of(&request.tool_name)?;
        let choice = if request.is_workflow_tool_call() {
            let of_run = self
                .contexts_of_run(&request.tenant_id, request.execution_id)
                .await;
            if matches!(of_run, Ok(None)) {
                return None;
            }
            of_run
        } else {
            match self.execution_record(request.execution_id).await {
                Ok(Some(execution)) => Ok(Some(
                    self.remote_tool_former_names
                        .execution_contexts(execution.input.contexts()),
                )),
                Ok(None) => self.stored_choice(request, &stored_chain(request)).await,
                Err(e) => Err(e),
            }
        };
        let contexts = match choice {
            Ok(contexts) => contexts,
            Err(e) => {
                tracing::warn!(
                    approval_id = %request.id,
                    error = %e,
                    "The connections of a waiting call could not be read"
                );
                return None;
            }
        };
        Some(match contexts.unwrap_or_default().server(server) {
            crate::domain::execution::ServerChoice::Bindings(ids) => ids,
            _ => Vec::new(),
        })
    }
}

/// The profiles a stored call was made on.
pub(super) fn stored_chain(
    request: &ToolApprovalRequest,
) -> crate::domain::execution::ProfileChain {
    crate::domain::execution::ProfileChain::of(
        request.profile_id,
        request.profile_bounds.iter().copied(),
    )
}

impl ToolInvocationService {
    /// ADR-126, Update of 2026-10-14, clause 2: the stored call acts under
    /// the choice it was made with: its profiles, resolved to the bindings
    /// every one holds as a start resolves them (AEGIS ADR-140 D6; Updates,
    /// 2026-12-13), else its stored contexts. A binding no longer the
    /// person's own active one is refused at dispatch with D15's sentence,
    /// and so is a server its profiles name no usable binding of; a call
    /// that stored neither takes the grant path.
    pub(super) async fn stored_choice(
        &self,
        request: &ToolApprovalRequest,
        chain: &crate::domain::execution::ProfileChain,
    ) -> Result<Option<crate::domain::execution::ExecutionContexts>, SealSessionError> {
        Ok(match (chain.primary(), &request.contexts) {
            (Some(_), _) => Some(
                self.chain_contexts(&request.tenant_id, Some(request.user_sub.as_str()), chain)
                    .await?
                    .named_only(),
            ),
            (None, Some(contexts)) => Some(
                crate::domain::execution::ExecutionContexts::from_value(Some(contexts)),
            ),
            (None, None) => None,
        })
    }

    /// `aegis.approval.status` (ADR-126 D4): the status and result of one
    /// gated call, for the call's own user only.
    pub(super) async fn invoke_aegis_approval_status_tool(
        &self,
        args: &Value,
        caller_identity: Option<&UserIdentity>,
        tenant_scope: &TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let approvals = self.tool_approval_service.as_ref().ok_or_else(|| {
            SealSessionError::ConfigurationError(
                "aegis.approval.status: the approval gate is not configured".to_string(),
            )
        })?;
        let raw = args
            .get("approval_id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(
                    "required field 'approval_id' is missing or not a string".to_string(),
                )
            })?;
        let id = ToolApprovalId::from_string(raw).map_err(|e| {
            SealSessionError::InvalidArguments(format!("invalid approval_id '{raw}': {e}"))
        })?;
        let not_found = || SealSessionError::NotFound(format!("approval request {raw}"));
        let user_sub = caller_identity
            .map(|i| i.sub.as_str())
            .ok_or_else(not_found)?;
        let request = approvals
            .get_for_user(id, &tenant_scope.authenticated_tenant, user_sub)
            .await
            .map_err(|e| match e {
                ToolApprovalError::NotFound => not_found(),
                other => SealSessionError::InternalError(other.to_string()),
            })?;
        Ok(ToolInvocationResult::Direct(serde_json::json!({
            "approval_id": request.id.to_string(),
            "status": request.status.as_str(),
            "tool_name": request.tool_name,
            "summary": request.summary,
            "created_at": request.created_at,
            "decided_at": request.decided_at,
            "result": request.result,
            "error": request.error,
            "standing_allow_warning": request.standing_allow_warning(),
        })))
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Intent-to-execution pipeline tool handlers (ADR-087).

use super::attachment_args::parse_attachments;
use super::*;
use std::time::Instant;

impl ToolInvocationService {
    /// `aegis.execute.intent` with its optional `goal_id` (AEGIS ADR-131
    /// U6): the goal is checked before the pipeline starts, and the pipeline
    /// execution the handler answers is bound to it.
    pub(super) async fn invoke_aegis_execute_intent_for_goal(
        &self,
        args: &mut Value,
        security_context: &crate::domain::security_context::SecurityContext,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let goal_id = match self
            .goal_for_start("aegis.execute.intent", args, caller_identity, scope)
            .await?
        {
            Ok(goal_id) => goal_id,
            Err(refused) => return Ok(refused),
        };
        let result = self
            .invoke_aegis_execute_intent_tool(args, security_context, caller_identity, scope)
            .await?;
        if let ToolInvocationResult::Direct(answer) = &result {
            if let Some(pipeline) = answer.get("pipeline_execution_id").and_then(Value::as_str) {
                if let Some(closed) = self
                    .bind_to_goal(goal_id, pipeline, crate::domain::goal::BoundKind::Workflow)
                    .await
                {
                    return Ok(ToolInvocationResult::Direct(closed));
                }
            }
        }
        Ok(result)
    }

    /// Handle `aegis.execute.intent` — start the intent-to-execution
    /// pipeline as the person who called the tool, its initiator: the agents
    /// its states run act for that person (AEGIS ADR-132 H6); a service
    /// account or no caller records none.
    pub(super) async fn invoke_aegis_execute_intent_tool(
        &self,
        args: &mut Value,
        security_context: &crate::domain::security_context::SecurityContext,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let intent = args.get("intent").and_then(|v| v.as_str()).ok_or_else(|| {
            SealSessionError::InvalidArguments(
                "aegis.execute.intent requires 'intent' string".to_string(),
            )
        })?;

        let mut inputs = args.get("inputs").cloned().unwrap_or(serde_json::json!({}));

        // ADR-113: route attachments from the SEAL JSON-RPC tool call args into
        // the workflow `inputs` JSON under the canonical `attachments` key so
        // any agent spawned by the resulting workflow execution sees them at
        // `input.attachments` — the same convention applied by
        // `prepare_execution_input` for direct agent dispatches.
        let attachments = parse_attachments(args)?;
        if !attachments.is_empty() {
            let attachments_json = serde_json::to_value(&attachments).map_err(|e| {
                SealSessionError::InternalError(format!(
                    "Failed to serialize attachments for intent pipeline: {e}"
                ))
            })?;
            match inputs.as_object_mut() {
                Some(obj) => {
                    obj.insert("attachments".to_string(), attachments_json);
                }
                None => {
                    let original = std::mem::replace(&mut inputs, serde_json::Value::Null);
                    let mut wrapper = serde_json::Map::new();
                    wrapper.insert("value".to_string(), original);
                    wrapper.insert("attachments".to_string(), attachments_json);
                    inputs = serde_json::Value::Object(wrapper);
                }
            }
        }

        let volume_id = args
            .get("volume_id")
            .and_then(|v| v.as_str())
            .map(String::from);

        // ADR-087 D4: Free tier users may not supply a persistent volume_id.
        // Reject before any WorkflowExecution record is created.
        if volume_id.is_some() {
            let tier = super::caller_tier(caller_identity, security_context);
            if tier == Some(crate::domain::iam::ZaruTier::Free) {
                return Err(SealSessionError::InvalidArguments(
                    "volume_id is not available on the Free tier".to_string(),
                ));
            }
        }

        let language = args
            .get("language")
            .and_then(|v| v.as_str())
            .unwrap_or("python");
        let timeout_seconds = args
            .get("timeout_seconds")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32);

        // Build IntentExecutionInput and serialize as workflow input
        let pipeline_input = crate::domain::workflow::IntentExecutionInput {
            intent: intent.to_string(),
            inputs,
            volume_id,
            language: serde_json::from_value(serde_json::json!(language)).unwrap_or_default(),
            timeout_seconds,
        };

        let lang = pipeline_input.language;
        let inputs_json = pipeline_input.inputs.to_string();
        let mut input = serde_json::to_value(&pipeline_input).map_err(|e| {
            SealSessionError::InternalError(format!(
                "Failed to serialize IntentExecutionInput: {e}"
            ))
        })?;

        // Inject derived fields so Handlebars templates in the workflow YAML can resolve them
        if let Some(obj) = input.as_object_mut() {
            obj.insert(
                "container_image".to_string(),
                serde_json::json!(lang.container_image()),
            );
            obj.insert(
                "runner".to_string(),
                serde_json::json!(lang.runner_command()),
            );
            obj.insert(
                "language_ext".to_string(),
                serde_json::json!(lang.file_extension()),
            );
            obj.insert("inputs_json".to_string(), serde_json::json!(inputs_json));
        }
        // Zaru ADR-0055 D14: the dispatch's binding choices ride at the top
        // of the pipeline's input, in the reserved key `contexts`.
        super::context_args::carry_contexts(args, &mut input)?;
        super::repository_args::carry_repositories(args, &mut input)?;
        // AEGIS ADR-126, Update of 2026-10-07 (2), clauses 3 and 3a: the
        // conversation the run was started from, only as the facade wrote it.
        super::context_args::carry_conversation(args, &mut input);
        super::context_args::carry_started_from(args, &mut input);

        let start_use_case = match &self.start_workflow_execution_use_case {
            Some(uc) => uc,
            None => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.execute.intent",
                    "error": "Workflow execution service not configured"
                })));
            }
        };

        // Metric labels — `tenant_id` is intentionally NOT a Prometheus label
        // (audit 002 finding 4.26: per-tenant labels are a cardinality bomb
        // and disclose tenant IDs to scrapers).
        let language_label = format!("{lang:?}").to_lowercase();

        // ADR-087 §Observability: increment pipeline starts counter.
        metrics::counter!(
            "zaru_intent_pipeline_starts_total",
            "language" => language_label.clone()
        )
        .increment(1);

        let pipeline_start = Instant::now();

        let result = start_use_case
            .start_execution_for_tenant(
                &tenant_id,
                crate::application::start_workflow_execution::StartWorkflowExecutionRequest {
                    key_scopes: _scope.key_scopes.clone(),
                    // AEGIS ADR-164 W9: a run a workload starts records it.
                    workload_initiator: _scope.workload.clone(),
                    seal_attestation: _scope.seal_attestation.clone(),
                    workflow_id: "builtin-intent-to-execution".to_string(),
                    input,
                    blackboard: super::context_args::blackboard_of_unknown_input(args),
                    version: None,
                    tenant_id: Some(tenant_id.clone()),
                    security_context_name: Some("aegis-system-agent-runtime".to_string()),
                    intent: Some(intent.to_string()),
                },
                caller_identity,
            )
            .await;

        // ADR-087 §Observability: record pipeline start latency with outcome label.
        let elapsed = pipeline_start.elapsed().as_secs_f64();
        let outcome = if result.is_ok() { "success" } else { "failed" };
        metrics::histogram!(
            "zaru_intent_pipeline_duration_seconds",
            "language" => language_label,
            "outcome" => outcome
        )
        .record(elapsed);

        match result {
            Ok(started) => Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.execute.intent",
                "pipeline_execution_id": started.execution_id,
                "status": "started",
                "stream_url": format!("/v1/executions/{}/stream", started.execution_id)
            }))),
            Err(e) => Ok(ToolInvocationResult::Direct(
                super::start_refusals::start_refused(
                    "aegis.execute.intent",
                    format!("Failed to start intent execution pipeline: {e:#}"),
                    &e,
                ),
            )),
        }
    }

    /// Handle `aegis.execute.status` — check pipeline execution status.
    pub(super) async fn invoke_aegis_execute_status_tool(
        &self,
        args: &mut Value,
        _scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let execution_id_str = args
            .get("pipeline_execution_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(
                    "aegis.execute.status requires 'pipeline_execution_id' string".to_string(),
                )
            })?;

        let execution_id = crate::domain::execution::ExecutionId(
            uuid::Uuid::parse_str(execution_id_str).map_err(|error| {
                SealSessionError::InvalidArguments(format!(
                    "aegis.execute.status: invalid pipeline_execution_id UUID: {error}"
                ))
            })?,
        );

        let repo = match &self.workflow_execution_repo {
            Some(repo) => repo,
            None => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.execute.status",
                    "error": "Workflow execution repository not configured"
                })));
            }
        };

        match repo.find_by_id_for_tenant(&tenant_id, execution_id).await {
            Ok(Some(execution)) => {
                let status_str = format!("{:?}", execution.status).to_lowercase();
                let mut response = serde_json::json!({
                    "tool": "aegis.execute.status",
                    "pipeline_execution_id": execution_id_str,
                    "status": status_str,
                    "current_state": execution.current_state.as_str(),
                    "started_at": execution.started_at,
                });

                // Include final_result on completion
                if matches!(
                    execution.status,
                    crate::domain::execution::ExecutionStatus::Completed
                ) {
                    if let Some(result) = execution.blackboard.data().get("final_result") {
                        response["final_result"] = result.clone();
                    }
                }

                // Include reason on failure
                if matches!(
                    execution.status,
                    crate::domain::execution::ExecutionStatus::Failed
                ) {
                    if let Some(reason) = execution.blackboard.data().get("failure_reason") {
                        response["reason"] = reason.clone();
                    }
                }

                Ok(ToolInvocationResult::Direct(response))
            }
            Ok(None) => Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.execute.status",
                "error": format!("Pipeline execution '{execution_id_str}' not found")
            }))),
            Err(error) => Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.execute.status",
                "error": format!("Failed to query pipeline execution: {error}")
            }))),
        }
    }
}

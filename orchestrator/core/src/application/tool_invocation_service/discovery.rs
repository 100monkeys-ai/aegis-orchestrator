// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Discovery Tool Handlers (ADR-075)
//!
//! MCP tool invocation handlers for `aegis.agent.search` and `aegis.workflow.search`.
//! These tools provide semantic search over deployed agents and workflows using
//! the `DiscoveryService` application port. Enterprise feature — returns a clear
//! error when discovery is not configured.

use super::*;

/// AEGIS ITEM-81, defence in depth: a search answers only the caller's own
/// resources, and platform templates only when the caller asked for them,
/// whatever the index returned. The index is asked for exactly this scope
/// (DEC-75 CLAUSE-698); this holds the line if a filter there ever drops it.
fn retain_caller_scope(
    results: &mut Vec<crate::domain::discovery::DiscoveryResult>,
    caller_tenant: &str,
    include_platform_templates: bool,
) {
    results.retain(|r| {
        r.tenant_id == caller_tenant || (include_platform_templates && r.is_platform_template)
    });
}

impl ToolInvocationService {
    pub(super) async fn invoke_aegis_agent_search_tool(
        &self,
        args: &mut Value,
        security_context: &crate::domain::security_context::SecurityContext,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        // ADR-097: enforce tenant scope BEFORE consulting infrastructure so a
        // cross-tenant request is rejected even when discovery is not
        // configured on this node.
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;

        let discovery = self.discovery_service.as_ref().ok_or_else(|| {
            SealSessionError::InternalError(
                "Discovery service not configured — this is an enterprise feature. \
                 Configure spec.discovery in aegis-config.yaml to enable semantic search."
                    .into(),
            )
            .answered(crate::domain::seal_session::CallerAnswer::Internal(
                crate::domain::seal_session::InternalFailure::Unavailable,
            ))
        })?;

        let query_text = args.get("query").and_then(|v| v.as_str()).ok_or_else(|| {
            SealSessionError::InvalidArguments(
                "aegis.agent.search requires 'query' parameter".into(),
            )
        })?;

        let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as u32;
        let min_score = args
            .get("min_score")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.3);
        let include_templates = args
            .get("include_platform_templates")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        let label_filters = args
            .get("labels")
            .and_then(|v| v.as_object())
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();

        let status_filter = args
            .get("status")
            .and_then(|v| v.as_str())
            .map(String::from);

        let query = crate::domain::discovery::DiscoveryQuery {
            query: query_text.to_string(),
            limit,
            min_score,
            label_filters,
            status_filter,
            include_platform_templates: include_templates,
        };

        // A person's search is held to their tier (AEGIS ADR-081, Update of
        // 2026-12-12); a session with no person to its SecurityContext's, a
        // non-Zaru context (operators, service accounts) at Enterprise level.
        let tier = super::caller_tier(caller_identity, security_context)
            .unwrap_or(crate::domain::iam::ZaruTier::Enterprise);

        let mut response = discovery
            .search_agents(&tenant_id, &tier, query)
            .await
            .map_err(|e| SealSessionError::InternalError(format!("Agent search failed: {e}")))?;
        retain_caller_scope(&mut response.results, tenant_id.as_str(), include_templates);

        let mut results: Vec<serde_json::Value> = response
            .results
            .iter()
            .map(|r| {
                serde_json::json!({
                    "agent_id": r.resource_id,
                    "name": r.name,
                    "version": r.version,
                    "description": r.description,
                    "labels": r.labels,
                    "similarity_score": r.similarity_score,
                    "relevance_score": r.relevance_score,
                    "tenant_id": r.tenant_id,
                    "is_platform_template": r.is_platform_template,
                    "updated_at": r.updated_at.to_rfc3339(),
                    "input_schema": r.input_schema.as_ref().and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok()),
                })
            })
            .collect();

        // AEGIS ADR-005 O6: an agent O4 or O5 refuses says so, so a caller
        // never dispatches it. The index holds no manifest: each result's
        // agent is read as the caller sees it; one not found carries nothing.
        for (entry, r) in results.iter_mut().zip(&response.results) {
            let Ok(uuid) = uuid::Uuid::parse_str(&r.resource_id) else {
                continue;
            };
            match self
                .agent_lifecycle
                .get_agent_visible(&tenant_id, crate::domain::agent::AgentId(uuid))
                .await
            {
                Ok(agent) => {
                    if let Some(refusal) = crate::domain::tool_requirement::refusal_of(&agent) {
                        entry["refused"] = serde_json::Value::String(refusal.to_string());
                    }
                }
                Err(error) => tracing::warn!(
                    agent_id = %r.resource_id,
                    %error,
                    "aegis.agent.search: indexed agent not read; no refused answered"
                ),
            }
        }

        Ok(ToolInvocationResult::Direct(serde_json::json!({
            "tool": "aegis.agent.search",
            "search_mode": "semantic",
            "count": results.len(),
            "total_indexed": response.total_indexed,
            "query_time_ms": response.query_time_ms,
            "results": results,
        })))
    }

    pub(super) async fn invoke_aegis_workflow_search_tool(
        &self,
        args: &mut Value,
        security_context: &crate::domain::security_context::SecurityContext,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        // ADR-097: enforce tenant scope BEFORE consulting infrastructure so a
        // cross-tenant request is rejected even when discovery is not
        // configured on this node.
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;

        let discovery = self.discovery_service.as_ref().ok_or_else(|| {
            SealSessionError::InternalError(
                "Discovery service not configured — this is an enterprise feature. \
                 Configure spec.discovery in aegis-config.yaml to enable semantic search."
                    .into(),
            )
            .answered(crate::domain::seal_session::CallerAnswer::Internal(
                crate::domain::seal_session::InternalFailure::Unavailable,
            ))
        })?;

        let query_text = args.get("query").and_then(|v| v.as_str()).ok_or_else(|| {
            SealSessionError::InvalidArguments(
                "aegis.workflow.search requires 'query' parameter".into(),
            )
        })?;

        let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as u32;
        let min_score = args
            .get("min_score")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.3);
        let include_templates = args
            .get("include_platform_templates")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        let label_filters = args
            .get("labels")
            .and_then(|v| v.as_object())
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();

        // Workflows do not have a status filter
        let query = crate::domain::discovery::DiscoveryQuery {
            query: query_text.to_string(),
            limit,
            min_score,
            label_filters,
            status_filter: None,
            include_platform_templates: include_templates,
        };

        // A person's search is held to their tier (AEGIS ADR-081, Update of
        // 2026-12-12); a session with no person to its SecurityContext's, a
        // non-Zaru context (operators, service accounts) at Enterprise level.
        let tier = super::caller_tier(caller_identity, security_context)
            .unwrap_or(crate::domain::iam::ZaruTier::Enterprise);

        let mut response = discovery
            .search_workflows(&tenant_id, &tier, query)
            .await
            .map_err(|e| SealSessionError::InternalError(format!("Workflow search failed: {e}")))?;
        retain_caller_scope(&mut response.results, tenant_id.as_str(), include_templates);

        let results: Vec<serde_json::Value> = response
            .results
            .iter()
            .map(|r| {
                serde_json::json!({
                    "workflow_id": r.resource_id,
                    "name": r.name,
                    "version": r.version,
                    "description": r.description,
                    "labels": r.labels,
                    "similarity_score": r.similarity_score,
                    "relevance_score": r.relevance_score,
                    "tenant_id": r.tenant_id,
                    "is_platform_template": r.is_platform_template,
                    "updated_at": r.updated_at.to_rfc3339(),
                    "input_schema": r.input_schema.as_ref().and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok()),
                })
            })
            .collect();

        Ok(ToolInvocationResult::Direct(serde_json::json!({
            "tool": "aegis.workflow.search",
            "search_mode": "semantic",
            "count": results.len(),
            "total_indexed": response.total_indexed,
            "query_time_ms": response.query_time_ms,
            "results": results,
        })))
    }
}

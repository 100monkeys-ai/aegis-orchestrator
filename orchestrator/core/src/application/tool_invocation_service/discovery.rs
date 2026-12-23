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

/// What a caller of a search tool reads while search is unavailable.
fn search_unavailable(shown: SealSessionError, list_tool: &str) -> SealSessionError {
    shown.answered(
        crate::domain::seal_session::CallerAnswer::SearchUnavailable(format!(
            "Search is unavailable right now. Use {list_tool}, or try again later."
        )),
    )
}

/// This node has no `spec.cortex.grpc_url`.
fn search_not_configured(list_tool: &str) -> SealSessionError {
    search_unavailable(
        SealSessionError::InternalError(
            "no Cortex service is configured (spec.cortex.grpc_url), so there is no search".into(),
        ),
        list_tool,
    )
}

/// A search that did not answer: said to be unavailable when Cortex could not
/// be asked, else an internal failure.
fn search_failed(kind: &str, list_tool: &str, error: anyhow::Error) -> SealSessionError {
    let unavailable = crate::application::discovery_service::SearchUnavailable::is(&error);
    let shown = SealSessionError::InternalError(format!("{kind} search failed: {error}"));
    if unavailable {
        tracing::warn!(%error, "{kind} search is unavailable");
        search_unavailable(shown, list_tool)
    } else {
        shown
    }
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

        let discovery = self
            .discovery_service
            .as_ref()
            .ok_or_else(|| search_not_configured("aegis.agent.list"))?;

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
            .map_err(|e| search_failed("Agent", "aegis.agent.list", e))?;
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

        let discovery = self
            .discovery_service
            .as_ref()
            .ok_or_else(|| search_not_configured("aegis.workflow.list"))?;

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
            .map_err(|e| search_failed("Workflow", "aegis.workflow.list", e))?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::discovery_service::SearchUnavailable;

    /// zaru ITEM-1899: the caller reads that search is unavailable and what
    /// to use meanwhile, never an empty list or the operator's detail.
    #[test]
    fn a_search_that_cannot_be_asked_says_so_and_names_the_list() {
        let down = SearchUnavailable("Mk7-address: connection refused".into());
        for error in [
            search_failed("Agent", "aegis.agent.list", down.into()),
            search_not_configured("aegis.agent.list"),
        ] {
            let refusal = error.refusal();
            assert_eq!(refusal.http_status, 503);
            assert_eq!(refusal.code, "SERVICE_UNAVAILABLE");
            assert_eq!(
                refusal.message,
                "Search is unavailable right now. Use aegis.agent.list, or try again later."
            );
        }
    }

    #[test]
    fn a_search_that_failed_stays_an_internal_failure() {
        let error = search_failed(
            "Workflow",
            "aegis.workflow.list",
            anyhow::anyhow!("bad query"),
        );
        assert_eq!(error.refusal().code, "INTERNAL_ERROR");
    }
}

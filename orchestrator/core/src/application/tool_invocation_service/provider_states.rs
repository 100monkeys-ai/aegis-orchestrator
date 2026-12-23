// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The `aegis.provider_state.*` tools (AEGIS ADR-157 D11, its Update of
//! 2026-12-07 P4): provider states and the workspace's provider
//! registrations through MCP, for Zaru, agents and workflows, over the same
//! ProviderStateService the `/v1/provider-states` and
//! `/v1/provider-registrations` routes use, in the call's tenant.

use super::*;
use crate::application::provider_state_service::ProviderStateError;
use crate::domain::iam::{TenantScope, UserIdentity};
use crate::domain::provider_registration::{ProviderRegistration, ProviderRegistrationSpec};
use crate::domain::provider_state::{ProviderState, ProviderStateManifest};
use serde_json::json;

pub(super) const PROVIDER_STATE_TOOLS: [&str; 12] = [
    "aegis.provider_state.list",
    "aegis.provider_state.get",
    "aegis.provider_state.create",
    "aegis.provider_state.update",
    "aegis.provider_state.archive",
    "aegis.provider_state.validate",
    "aegis.provider_state.plan",
    "aegis.provider_state.apply",
    "aegis.provider_state.provider.list",
    "aegis.provider_state.provider.get",
    "aegis.provider_state.provider.put",
    "aegis.provider_state.provider.delete",
];

const NO_PROVIDER_STATES: &str = "Provider state is not available on this node.";

const TEAM_REGISTRATION_REFUSED: &str =
    "In a team's workspace only the team's owner or an admin can add, change or remove a provider registration.";

fn state_view(s: &ProviderState) -> Value {
    json!({
        "name": s.name,
        "version": s.version,
        "status": s.status.as_str(),
        "description": s.manifest.metadata.description,
        "provider": s.manifest.spec.provider,
        "resources": s.manifest.spec.resources.len(),
        "manifest_yaml": s.manifest_yaml,
        "created_by": s.created_by,
        "created_at": s.created_at.to_rfc3339(),
    })
}

fn registration_view(r: &ProviderRegistration) -> Value {
    let mut v = serde_json::to_value(&r.spec).unwrap_or(Value::Null);
    if let Some(o) = v.as_object_mut() {
        o.insert("scope".into(), json!(r.scope()));
        o.insert("created_by".into(), json!(r.created_by));
        o.insert("created_at".into(), json!(r.created_at.to_rfc3339()));
        o.insert("updated_at".into(), json!(r.updated_at.to_rfc3339()));
    }
    v
}

fn text_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("`{key}` is required."))
}

/// A registration given as an object, or as the JSON text of one (a
/// rendered argument).
fn registration_arg(args: &Value) -> Result<ProviderRegistrationSpec, String> {
    let value = match args.get("registration") {
        Some(Value::String(s)) => serde_json::from_str(s)
            .map_err(|e| format!("`registration` is not a JSON object: {e}"))?,
        Some(v @ Value::Object(_)) => v.clone(),
        _ => {
            return Err("`registration` is required: an object with name, server and kinds.".into())
        }
    };
    serde_json::from_value(value).map_err(|e| format!("`registration` is not a registration: {e}"))
}

impl ToolInvocationService {
    /// Run one `aegis.provider_state.*` tool in the call's tenant. A plan or
    /// an apply calls the registration's server as the caller, with the
    /// binding the call's conversation chose for it (AEGIS ADR-132 S7).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn invoke_aegis_provider_state_tool(
        &self,
        tool_name: &str,
        args: &mut Value,
        execution_id: crate::domain::execution::ExecutionId,
        agent_id: AgentId,
        caller_identity: Option<&UserIdentity>,
        scope: &TenantScope,
        call_contexts: Option<&crate::domain::execution::ExecutionContexts>,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let tenant = Self::enforce_tenant_arg(args, scope)?;
        let answer = self
            .provider_state_answer(
                tool_name,
                args,
                execution_id,
                agent_id,
                caller_identity,
                &tenant,
                call_contexts,
            )
            .await;
        Ok(ToolInvocationResult::Direct(match answer {
            Ok(body) => body,
            Err(sentence) => json!({ "tool": tool_name, "error": sentence }),
        }))
    }

    /// DEC-159 c3 (aegis-architecture ITEM-213): in a team's workspace a
    /// provider registration is stored, replaced or removed only by an
    /// active owner or admin of the team, as an edge host is enrolled
    /// (ADR-111 c8) and a team secret is written. A call with no person (a
    /// run) is refused: nothing tells whose authority it carries. A
    /// personal workspace is its own person's, which the tenant gate has
    /// already held the call to.
    async fn may_write_registrations_in(
        &self,
        tenant: &TenantId,
        caller: Option<&UserIdentity>,
    ) -> Result<(), String> {
        if !tenant.is_team() {
            return Ok(());
        }
        let holds = match caller {
            None => false,
            Some(person) => {
                crate::application::registration_authority::holds_registration_authority(
                    self.team_repo.as_deref(),
                    self.membership_repo.as_deref(),
                    &person.sub,
                    tenant,
                )
                .await
            }
        };
        if holds {
            Ok(())
        } else {
            Err(TEAM_REGISTRATION_REFUSED.to_string())
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn provider_state_answer(
        &self,
        tool_name: &str,
        args: &Value,
        execution_id: crate::domain::execution::ExecutionId,
        agent_id: AgentId,
        caller_identity: Option<&UserIdentity>,
        tenant: &TenantId,
        call_contexts: Option<&crate::domain::execution::ExecutionContexts>,
    ) -> Result<Value, String> {
        let service = self
            .provider_state_service
            .as_ref()
            .ok_or_else(|| NO_PROVIDER_STATES.to_string())?;
        let actor = caller_identity
            .map(|i| i.sub.clone())
            .unwrap_or_else(|| format!("execution:{execution_id}"));
        let err = |e: ProviderStateError| e.to_string();
        match tool_name {
            "aegis.provider_state.list" => {
                let list = service.list(tenant).await.map_err(err)?;
                Ok(json!({ "provider_states": list.iter().map(state_view).collect::<Vec<_>>() }))
            }
            "aegis.provider_state.get" => {
                let s = service
                    .get(tenant, text_arg(args, "name")?)
                    .await
                    .map_err(err)?;
                Ok(json!({ "provider_state": state_view(&s) }))
            }
            "aegis.provider_state.create" => {
                let saved = service
                    .register(tenant, text_arg(args, "manifest_yaml")?, &actor)
                    .await
                    .map_err(err)?;
                Ok(json!({ "provider_state": state_view(&saved) }))
            }
            "aegis.provider_state.update" => {
                let name = text_arg(args, "name")?;
                let yaml = text_arg(args, "manifest_yaml")?;
                let manifest = ProviderStateManifest::from_yaml(yaml)?;
                if manifest.metadata.name != name {
                    return Err(format!(
                        "the manifest names {:?}, not {name:?}",
                        manifest.metadata.name
                    ));
                }
                service.get(tenant, name).await.map_err(err)?;
                let saved = service.register(tenant, yaml, &actor).await.map_err(err)?;
                Ok(json!({ "provider_state": state_view(&saved) }))
            }
            "aegis.provider_state.archive" => {
                let name = text_arg(args, "name")?;
                service.archive(tenant, name).await.map_err(err)?;
                Ok(json!({ "archived": name }))
            }
            "aegis.provider_state.validate" => {
                let problems = service
                    .validate(tenant, text_arg(args, "manifest_yaml")?)
                    .await;
                Ok(json!({ "valid": problems.is_empty(), "problems": problems }))
            }
            "aegis.provider_state.plan" | "aegis.provider_state.apply" => {
                let check = tool_name == "aegis.provider_state.plan";
                let state = service
                    .get(tenant, text_arg(args, "name")?)
                    .await
                    .map_err(err)?;
                // An approved apply writes only the version its card showed.
                let moved = !check
                    && super::host_states::approved_pin(args).is_some_and(|pin| {
                        pin.version != state.version
                            || pin.manifest_sha256
                                != crate::domain::host_state::manifest_sha256(&state.manifest_yaml)
                    });
                if moved {
                    return Err(
                        crate::application::tools::builtin_calendar::CHANGED_SINCE_APPROVED
                            .to_string(),
                    );
                }
                let (server, calls) = service.calls(tenant, &state, check).await.map_err(err)?;
                let acting = self
                    .gateway_acting(
                        agent_id,
                        execution_id,
                        tenant,
                        caller_identity,
                        call_contexts,
                    )
                    .await;
                Ok(self
                    .provider_state_report(
                        execution_id.0,
                        tenant,
                        &acting,
                        &state.name,
                        state.version,
                        &server,
                        calls,
                        check,
                    )
                    .await)
            }
            "aegis.provider_state.provider.list" => {
                let list = service.list_providers(tenant).await.map_err(err)?;
                Ok(json!({ "providers": list.iter().map(registration_view).collect::<Vec<_>>() }))
            }
            "aegis.provider_state.provider.get" => {
                let r = service
                    .get_provider(tenant, text_arg(args, "name")?)
                    .await
                    .map_err(err)?;
                Ok(json!({ "provider": registration_view(&r) }))
            }
            "aegis.provider_state.provider.put" => {
                self.may_write_registrations_in(tenant, caller_identity)
                    .await?;
                let saved = service
                    .save_provider(tenant, registration_arg(args)?, &actor)
                    .await
                    .map_err(err)?;
                Ok(json!({ "provider": registration_view(&saved) }))
            }
            "aegis.provider_state.provider.delete" => {
                self.may_write_registrations_in(tenant, caller_identity)
                    .await?;
                let name = text_arg(args, "name")?;
                service.remove_provider(tenant, name).await.map_err(err)?;
                Ok(json!({ "deleted": name }))
            }
            other => Err(format!("unknown tool {other}")),
        }
    }
}

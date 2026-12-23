// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The workload identity tools (AEGIS ADR-164 W2): `aegis.identity.list`,
//! and the four changes, `aegis.identity.issuer.put`,
//! `aegis.identity.issuer.delete`, `aegis.identity.binding.put` and
//! `aegis.identity.binding.delete`; and a Carbon tree's publish bindings
//! (AEGIS ADR-174 D6, Update of 2026-12-22), `aegis.publish.binding.list`
//! and its two changes, `aegis.publish.binding.put` and
//! `aegis.publish.binding.delete`, kept beside the registry and changed
//! through the same gate by the same people; and the tenant's deploy
//! environments (Carbon Forge ADR-0217 D3.9), `aegis.environment.list`,
//! `aegis.environment.put` and `aegis.environment.delete`, likewise.
//!
//! A change is a person's own call through their session. It is checked as
//! it arrives (the caller's role, and every rule a record must meet), and
//! the record as it stands is put beside its arguments for the approval
//! card. It waits for its person's answer, or for a standing allow the
//! person granted after its warning: the four are
//! [`IDENTITY_WARNED_TOOLS`](crate::domain::tool_approval::IDENTITY_WARNED_TOOLS)
//! (ADR-164, Update of 2026-12-16, item 1). It runs only on that answer or
//! allow, checked again, and is written with its audit row; reached any
//! other way it changes nothing.

use super::*;
use crate::application::workload_identity_service::{
    RegistryChangeKind, WorkloadIdentityService, CURRENT_ARGUMENT,
};
use crate::domain::iam::TenantScope;
use crate::domain::tool_approval::ToolApprovalRequest;
use serde_json::json;

pub(super) const IDENTITY_LIST_TOOL: &str = "aegis.identity.list";
pub(super) const ISSUER_PUT_TOOL: &str = "aegis.identity.issuer.put";
pub(super) const ISSUER_DELETE_TOOL: &str = "aegis.identity.issuer.delete";
pub(super) const BINDING_PUT_TOOL: &str = "aegis.identity.binding.put";
pub(super) const BINDING_DELETE_TOOL: &str = "aegis.identity.binding.delete";
pub(super) const PUBLISH_BINDING_LIST_TOOL: &str = "aegis.publish.binding.list";
pub(super) const PUBLISH_BINDING_PUT_TOOL: &str = "aegis.publish.binding.put";
pub(super) const PUBLISH_BINDING_DELETE_TOOL: &str = "aegis.publish.binding.delete";
pub(super) const ENVIRONMENT_LIST_TOOL: &str = "aegis.environment.list";
pub(super) const ENVIRONMENT_PUT_TOOL: &str = "aegis.environment.put";
pub(super) const ENVIRONMENT_DELETE_TOOL: &str = "aegis.environment.delete";

pub(super) const IDENTITY_TOOLS: [&str; 11] = [
    IDENTITY_LIST_TOOL,
    ISSUER_PUT_TOOL,
    ISSUER_DELETE_TOOL,
    BINDING_PUT_TOOL,
    BINDING_DELETE_TOOL,
    PUBLISH_BINDING_LIST_TOOL,
    PUBLISH_BINDING_PUT_TOOL,
    PUBLISH_BINDING_DELETE_TOOL,
    ENVIRONMENT_LIST_TOOL,
    ENVIRONMENT_PUT_TOOL,
    ENVIRONMENT_DELETE_TOOL,
];

const NO_IDENTITY: &str = "Workload identity is not available on this node.";

/// The change a tool makes, for the four that change the registry.
pub(super) fn identity_change(tool_name: &str) -> Option<RegistryChangeKind> {
    match tool_name {
        ISSUER_PUT_TOOL => Some(RegistryChangeKind::IssuerPut),
        ISSUER_DELETE_TOOL => Some(RegistryChangeKind::IssuerDelete),
        BINDING_PUT_TOOL => Some(RegistryChangeKind::BindingPut),
        BINDING_DELETE_TOOL => Some(RegistryChangeKind::BindingDelete),
        PUBLISH_BINDING_PUT_TOOL => Some(RegistryChangeKind::PublishBindingPut),
        PUBLISH_BINDING_DELETE_TOOL => Some(RegistryChangeKind::PublishBindingDelete),
        ENVIRONMENT_PUT_TOOL => Some(RegistryChangeKind::EnvironmentPut),
        ENVIRONMENT_DELETE_TOOL => Some(RegistryChangeKind::EnvironmentDelete),
        _ => None,
    }
}

impl ToolInvocationService {
    /// The registry the `aegis.identity.*` tools read and change.
    pub fn with_workload_identity(mut self, service: Arc<WorkloadIdentityService>) -> Self {
        self.workload_identity = Some(service);
        self
    }

    /// The registry the `/v1/identity/*` routes list.
    pub fn workload_identity(&self) -> Option<Arc<WorkloadIdentityService>> {
        self.workload_identity.clone()
    }

    /// A binding put's security context must be one this node knows.
    async fn known_security_context(&self, args: &Value) -> Result<(), String> {
        let Some(name) = args.get("security_context").and_then(Value::as_str) else {
            return Ok(());
        };
        match self.security_context_repo.find_by_name(name).await {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(format!(
                "`security_context` {name:?} is no security context of this node."
            )),
            Err(e) => Err(format!(
                "The security context {name:?} could not be read: {e}"
            )),
        }
    }

    /// Check a registry change as its call arrives, before anything records
    /// it, and put the record as it stands beside its arguments for the
    /// approval card. Any other tool is unchanged.
    pub(super) async fn admit_identity_change(
        &self,
        tool_name: &str,
        args: &mut Value,
        tenant: &TenantId,
        person: Option<&str>,
    ) -> Result<(), SealSessionError> {
        let Some(kind) = identity_change(tool_name) else {
            return Ok(());
        };
        let refused = SealSessionError::InvalidArguments;
        let service = self
            .workload_identity
            .as_ref()
            .ok_or_else(|| refused(NO_IDENTITY.to_string()))?;
        let person = person
            .filter(|p| !p.is_empty())
            .ok_or_else(|| refused(format!("{tool_name} needs a person to approve it")))?;
        if kind == RegistryChangeKind::BindingPut {
            self.known_security_context(args).await.map_err(refused)?;
        }
        let current = service
            .admit(kind, tenant, person, args)
            .await
            .map_err(refused)?;
        if let Some(map) = args.as_object_mut() {
            map.insert(CURRENT_ARGUMENT.to_string(), current);
        }
        Ok(())
    }

    /// One identity tool past the gate. The list answers the tenant's
    /// issuers and bindings, naming the tenant it read (ITEM-1306), so a
    /// caller can see which workspace its session acts in; a change reached
    /// here has no answer of its person's and changes nothing.
    pub(super) async fn invoke_aegis_identity_tool(
        &self,
        tool_name: &str,
        scope: &TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let tenant = &scope.authenticated_tenant;
        let answer = match (tool_name, self.workload_identity.as_ref()) {
            (_, None) => Err(NO_IDENTITY.to_string()),
            (IDENTITY_LIST_TOOL, Some(service)) => {
                match (service.issuers(tenant).await, service.bindings(tenant).await) {
                    (Ok(issuers), Ok(bindings)) => {
                        Ok(json!({
                            "tenant": tenant.as_str(),
                            "issuers": issuers,
                            "bindings": bindings,
                        }))
                    }
                    (Err(e), _) | (_, Err(e)) => Err(e),
                }
            }
            (PUBLISH_BINDING_LIST_TOOL, Some(service)) => {
                service.publish_bindings(tenant).await.map(|bindings| {
                    json!({
                        "tenant": tenant.as_str(),
                        "publish_bindings": bindings,
                    })
                })
            }
            (ENVIRONMENT_LIST_TOOL, Some(service)) => {
                service.environments(tenant).await.map(|environments| {
                    json!({
                        "tenant": tenant.as_str(),
                        "environments": environments,
                    })
                })
            }
            (_, Some(_)) => Err(format!(
                "{tool_name} runs only on its person's answer to its approval request; nothing was changed"
            )),
        };
        Ok(ToolInvocationResult::Direct(match answer {
            Ok(body) => body,
            Err(sentence) => json!({ "tool": tool_name, "error": sentence }),
        }))
    }

    /// A registry change, run on its person's answer to its stored request:
    /// as that person, in the request's tenant, every rule checked again.
    /// None for any other stored call.
    pub(super) async fn identity_call_on_approval(
        &self,
        request: &ToolApprovalRequest,
    ) -> Option<std::result::Result<Value, String>> {
        let kind = identity_change(&request.tool_name)?;
        let Some(service) = self.workload_identity.as_ref() else {
            return Some(Err(NO_IDENTITY.to_string()));
        };
        if kind == RegistryChangeKind::BindingPut {
            if let Err(e) = self.known_security_context(&request.arguments).await {
                return Some(Err(e));
            }
        }
        Some(
            service
                .apply(
                    kind,
                    &request.tenant_id,
                    &request.user_sub,
                    &request.arguments,
                )
                .await,
        )
    }
}

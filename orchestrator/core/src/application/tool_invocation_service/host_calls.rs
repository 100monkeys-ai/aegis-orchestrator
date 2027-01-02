// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A tool call that names an enrolled host in its `target` (AEGIS ADR-117
//! §D). It runs its tool on that host, as `aegis.edge.fleet.invoke` does on
//! the hosts it names, so it is asked of the same people and admitted by the
//! same profiles (aegis-architecture ITEM-513).

use super::facade::edge_refusal;
use super::*;
use crate::application::edge::fleet::EdgeFleetResolver;
use crate::application::tool_approval_service::RunApproval;
use crate::domain::edge::{EdgeRouterError, EdgeSelector, EdgeTarget};
use crate::domain::execution::ExecutionId;
use crate::domain::seal_session::CallerAnswer;
use crate::domain::shared_kernel::NodeId;
use crate::domain::tool_approval::{ApprovalContract, HOST_OF_A_CALL};
use crate::domain::workflow::StepApproval;

/// The tool that runs another on the hosts it names.
pub(super) const FLEET_INVOKE: &str = "aegis.edge.fleet.invoke";

impl ToolInvocationService {
    /// The host `args` names: `target.edge_node_id`, else the one host
    /// `target.edge_selector` matches. `None` when it names none.
    pub(super) async fn host_named_by(
        resolver: &EdgeFleetResolver,
        tenant: &TenantId,
        args: &Value,
    ) -> Option<Result<NodeId, SealSessionError>> {
        let target = args.get("target")?;
        if let Some(node) = target
            .get("edge_node_id")
            .and_then(Value::as_str)
            .and_then(|id| NodeId::from_string(id).ok())
        {
            return Some(Ok(node));
        }
        let selector: EdgeSelector =
            match serde_json::from_value(target.get("edge_selector")?.clone()) {
                Ok(selector) => selector,
                Err(e) => {
                    return Some(Err(SealSessionError::MalformedPayload(format!(
                        "edge_selector parse: {e}"
                    ))));
                }
            };
        Some(
            match resolver
                .resolve(tenant, &EdgeTarget::Selector(selector))
                .await
            {
                Ok(nodes) if nodes.len() == 1 => Ok(nodes[0]),
                Ok(_) => {
                    let message = "edge_selector matched multiple nodes; use \
                         aegis.edge.fleet.invoke for fan-out (\
                         MultiTargetRequiresFleetTool)";
                    Err(
                        SealSessionError::InternalError(message.to_string()).answered(
                            CallerAnswer::InvalidArguments(format!(
                                "Invalid tool arguments: {message}"
                            )),
                        ),
                    )
                }
                Err(e) => Err(edge_refusal("edge resolve", e)),
            },
        )
    }

    /// The host a call would be sent to, written into its `target` by its id
    /// and its name, so that its person reads it and a yes is for that host
    /// and no other a selector matches later. Answers what the gate is asked
    /// with: a standing choice is for the one host, and the card shows it
    /// first. `None` for a call that names no host. A host that is not the
    /// tenant's is refused here, before anyone is asked.
    pub(super) async fn pin_host(
        &self,
        tool_name: &str,
        args: &mut Value,
        tenant: &TenantId,
        execution_id: ExecutionId,
    ) -> Result<Option<ApprovalContract>, SealSessionError> {
        // A secret's or an identity's change runs from its stored request
        // and never goes to a host.
        // A fleet tool is the controller's, whatever `target` it names.
        if self.edge_dispatcher.is_none()
            || crate::infrastructure::tool_router::runs_on_the_controller(tool_name)
            || super::secrets::changes_a_secret(tool_name)
            || super::identity::identity_change(tool_name).is_some()
        {
            return Ok(None);
        }
        let Some(resolver) = self.edge_resolver.as_ref() else {
            return Ok(None);
        };
        let Some(node) = Self::host_named_by(resolver, tenant, args).await else {
            return Ok(None);
        };
        let node_id = node?;
        let id = node_id.to_string();
        let Some(name) = resolver.host_names(tenant).await.remove(&id) else {
            return Err(edge_refusal(
                "edge resolve",
                EdgeRouterError::CrossTenantAccessDenied {
                    node_id,
                    tenant: tenant.as_str().to_string(),
                },
            ));
        };
        // No yes sends an agent of a narrowed run to a host (AEGIS ADR-169),
        // so its person is not asked.
        let on_a_host = format!("{tool_name} on an enrolled host");
        if let Some(sentence) = self
            .refused_when_narrowed(tenant, execution_id, &on_a_host)
            .await
        {
            return Err(SealSessionError::InvalidArguments(sentence.clone())
                .answered(CallerAnswer::RunNetworkNarrowed(sentence)));
        }
        if let Some(target) = args.get_mut("target").and_then(Value::as_object_mut) {
            target.remove("edge_selector");
            target.insert("edge_node_id".to_string(), Value::String(id));
            target.insert("host".to_string(), Value::String(name));
        }
        let others = args
            .as_object()
            .into_iter()
            .flat_map(|args| args.keys())
            .filter(|key| *key != "target")
            .cloned();
        Ok(Some(ApprovalContract {
            binding_argument: Some(HOST_OF_A_CALL.to_string()),
            approval_summary: Some(
                std::iter::once("target".to_string())
                    .chain(others)
                    .collect(),
            ),
            ..ApprovalContract::default()
        }))
    }

    /// How a workflow run's manifest decides an agent's call. A call sent to
    /// a host is unattended only where the manifest says so of
    /// [`FLEET_INVOKE`], and of the tool too when it is a gated one.
    pub(super) async fn run_approval_of_call(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
        tool_name: &str,
        args: &Value,
        by_a_machine: bool,
        sent_to_host: bool,
    ) -> Option<RunApproval> {
        if !sent_to_host || self.tool_router.requires_approval(tool_name) {
            let own = self
                .approval_of_agent_call(tenant_id, execution_id, tool_name, args, by_a_machine)
                .await;
            let unattended = own
                .as_ref()
                .is_some_and(|run| run.approval == StepApproval::Unattended);
            if !sent_to_host || !unattended {
                return own;
            }
        }
        self.approval_of_agent_call(tenant_id, execution_id, FLEET_INVOKE, args, by_a_machine)
            .await
    }
}

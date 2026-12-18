// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The hub-and-spoke tools (ADR-157 D10): a tenant's spokes, daemon release
//! and bootstrap through a hub, for Zaru, agents and workflows, over the
//! services the `/v1/edge/spokes` and `/v1/edge/daemon-releases` routes use.
//!
//! Every call acts in its caller's tenant: a spoke of another tenant is never
//! read, and a hub reaches only its own tenant's spokes. A release or a
//! bootstrap runs on the hub under the edge's own security context, attested
//! as the caller through this MCP call (D12), and waits for its person's
//! approval: it changes hosts. A tenant's hub rings are declared and read
//! here too, over the service the `/v1/edge/rings` routes use.

use super::*;
use crate::application::edge::issue_enrollment_token::{EnrollmentCaller, EnrollmentTokenIssuer};
use crate::application::edge::manage_rings::RingView;
use crate::application::edge::manage_spokes::{ManageSpokesService, SpokeError};
use crate::application::host_state_service::HostStatePrincipal;
use crate::domain::edge_ring::HubRingDeclaration;
use crate::domain::edge_spoke::{DaemonRelease, Spoke, SpokeRegistration};
use crate::domain::iam::{TenantScope, UserIdentity};
use crate::domain::shared_kernel::NodeId;
use crate::infrastructure::cluster::call_attestation::{
    CallAttestation, ISSUE_ENROLLMENT_TOKEN_METHOD,
};
use serde_json::json;

/// Replace the edge daemons a target names, each by a different hub.
pub(super) const DAEMON_RELEASE_TOOL: &str = "aegis.edge.daemon.release";

pub(super) const EDGE_SPOKE_TOOLS: [&str; 6] = [
    "aegis.edge.spoke.register",
    "aegis.edge.spoke.list",
    "aegis.edge.spoke.get",
    "aegis.edge.spoke.delete",
    "aegis.edge.spoke.bootstrap",
    DAEMON_RELEASE_TOOL,
];

/// A tenant's hub rings (ADR-157 Update R1 to R6): declared over its hubs
/// once each member is a spoke of every other member's hub, and read.
pub(super) const EDGE_RING_TOOLS: [&str; 3] = [
    "aegis.edge.ring.declare",
    "aegis.edge.ring.list",
    "aegis.edge.ring.get",
];

const NO_RINGS: &str = "Hub rings are not available on this node.";
const NO_SPOKES: &str = "Spokes are not available on this node.";
const NO_HOST_STATES: &str = "Daemon release and bootstrap are not available on this node.";

/// A spoke as the tools answer it: its key is a path, never a key.
pub(super) fn spoke_view(s: &Spoke) -> Value {
    json!({
        "id": s.id.to_string(),
        "name": s.name,
        "hub": s.hub.to_string(),
        "address": s.address,
        "port": s.port,
        "user": s.user,
        "host_key": s.host_key.to_line(),
        "ssh_key": s.ssh_key,
        "tags": s.tags,
        "labels": s.labels,
        "daemon": s.daemon.map(|d| d.to_string()),
        "created_by": s.created_by,
        "created_at": s.created_at.to_rfc3339(),
    })
}

fn spoke_id(args: &Value) -> Result<NodeId, String> {
    let raw = args
        .get("spoke_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "`spoke_id` is required.".to_string())?;
    NodeId::from_string(raw.trim()).map_err(|_| format!("`spoke_id` {raw:?} is not a spoke id."))
}

fn release_arg(args: &Value) -> Result<DaemonRelease, String> {
    let release = args
        .get("release")
        .ok_or_else(|| "`release` is required: { url, sha256 }.".to_string())?;
    serde_json::from_value(release.clone())
        .map_err(|e| format!("`release` must be {{ url, sha256 }}: {e}"))
}

fn spoke_sentence(e: SpokeError) -> String {
    e.to_string()
}

impl ToolInvocationService {
    /// The spokes the `aegis.edge.spoke.*` tools manage, the service the
    /// `/v1/edge/spokes` routes use (ADR-157 D10).
    pub fn with_spoke_service(mut self, service: Arc<ManageSpokesService>) -> Self {
        self.spoke_service = Some(service);
        self
    }

    /// The issuer `aegis.edge.spoke.bootstrap` takes its enrollment token
    /// from, the one `/v1/edge/enrollment-tokens` uses.
    pub fn with_ring_service(
        mut self,
        service: Arc<crate::application::edge::manage_rings::ManageRingsService>,
    ) -> Self {
        self.ring_service = Some(service);
        self
    }

    pub fn with_enrollment_token_issuer(mut self, issuer: Arc<dyn EnrollmentTokenIssuer>) -> Self {
        self.enrollment_token_issuer = Some(issuer);
        self
    }

    /// Run one hub-and-spoke tool in the call's tenant.
    pub(super) async fn invoke_aegis_edge_spoke_tool(
        &self,
        tool_name: &str,
        args: &mut Value,
        execution_id: crate::domain::execution::ExecutionId,
        caller_identity: Option<&UserIdentity>,
        scope: &TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let tenant = Self::enforce_tenant_arg(args, scope)?;
        let answer = self
            .edge_spoke_answer(tool_name, args, execution_id, caller_identity, &tenant)
            .await;
        Ok(ToolInvocationResult::Direct(match answer {
            Ok(body) => body,
            Err(sentence) => json!({ "tool": tool_name, "error": sentence }),
        }))
    }

    async fn edge_spoke_answer(
        &self,
        tool_name: &str,
        args: &Value,
        execution_id: crate::domain::execution::ExecutionId,
        caller_identity: Option<&UserIdentity>,
        tenant: &TenantId,
    ) -> Result<Value, String> {
        let actor = caller_identity
            .map(|i| i.sub.clone())
            .unwrap_or_else(|| format!("execution:{execution_id}"));
        const VIA: &str = "seal_session";
        let principal = HostStatePrincipal::Attested {
            principal: actor.clone(),
            via: VIA,
            reference: execution_id.to_string(),
        };
        let rings = || {
            self.ring_service
                .as_ref()
                .ok_or_else(|| NO_RINGS.to_string())
        };
        let spokes = || {
            self.spoke_service
                .as_ref()
                .ok_or_else(|| NO_SPOKES.to_string())
        };
        let host_states = || {
            self.host_state_service
                .as_ref()
                .ok_or_else(|| NO_HOST_STATES.to_string())
        };
        match tool_name {
            "aegis.edge.spoke.register" => {
                let mut fields = args.as_object().cloned().unwrap_or_default();
                fields.remove("tenant_id");
                fields.remove("tenant");
                let registration: SpokeRegistration = serde_json::from_value(Value::Object(fields))
                    .map_err(|e| format!("the spoke is not valid: {e}"))?;
                let spoke = spokes()?
                    .register(tenant, registration, &actor)
                    .await
                    .map_err(spoke_sentence)?;
                Ok(json!({ "spoke": spoke_view(&spoke) }))
            }
            "aegis.edge.ring.declare" => {
                let mut fields = args.as_object().cloned().unwrap_or_default();
                fields.remove("tenant_id");
                fields.remove("tenant");
                let declaration: HubRingDeclaration = serde_json::from_value(Value::Object(fields))
                    .map_err(|e| format!("the ring is not valid: {e}"))?;
                let state = rings()?
                    .declare(tenant, declaration, &actor)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(json!({ "ring": RingView::of(&state) }))
            }
            "aegis.edge.ring.list" => {
                let list = rings()?.list(tenant).await.map_err(|e| e.to_string())?;
                Ok(json!({ "rings": list.iter().map(RingView::of).collect::<Vec<_>>() }))
            }
            "aegis.edge.ring.get" => {
                let raw = args.get("ring_id").and_then(Value::as_str).unwrap_or("");
                let id =
                    uuid::Uuid::parse_str(raw).map_err(|_| format!("{raw:?} is not a ring id"))?;
                let state = rings()?.get(tenant, &id).await.map_err(|e| e.to_string())?;
                Ok(json!({ "ring": RingView::of(&state) }))
            }
            "aegis.edge.spoke.list" => {
                let list = spokes()?.list(tenant).await.map_err(spoke_sentence)?;
                Ok(json!({ "spokes": list.iter().map(spoke_view).collect::<Vec<_>>() }))
            }
            "aegis.edge.spoke.get" => {
                let spoke = spokes()?
                    .get(tenant, &spoke_id(args)?)
                    .await
                    .map_err(spoke_sentence)?;
                Ok(json!({ "spoke": spoke_view(&spoke) }))
            }
            "aegis.edge.spoke.delete" => {
                let id = spoke_id(args)?;
                spokes()?
                    .delete(tenant, &id)
                    .await
                    .map_err(spoke_sentence)?;
                Ok(json!({ "deleted": id.to_string() }))
            }
            "aegis.edge.spoke.bootstrap" => {
                let id = spoke_id(args)?;
                let release = release_arg(args)?;
                let ssh_hub = args
                    .get("ssh_hub")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let service = host_states()?;
                // A token is issued only for a spoke of the caller's own
                // tenant: a spoke it cannot read gets none.
                spokes()?.get(tenant, &id).await.map_err(spoke_sentence)?;
                let issuer = self
                    .enrollment_token_issuer
                    .as_ref()
                    .ok_or_else(|| "Enrollment is not available on this node.".to_string())?;
                // The call holds no person's token: the orchestrator attests
                // it to the relay, for this method, tenant and principal
                // alone, once, for at most a minute (ADR-157 D12).
                let reference = execution_id.to_string();
                let attestation = CallAttestation::new(
                    &actor,
                    VIA,
                    &reference,
                    tenant,
                    ISSUE_ENROLLMENT_TOKEN_METHOD,
                );
                let issued = issuer
                    .issue(tenant, &actor, EnrollmentCaller::Attested(&attestation))
                    .await
                    .map_err(|e| {
                        format!("no enrollment token could be issued for this call: {e}")
                    })?;
                tracing::info!(
                    principal = %attestation.principal,
                    via = %attestation.via,
                    reference = %attestation.reference,
                    tenant = %attestation.tenant,
                    nonce = %attestation.nonce,
                    "enrollment token issued on the orchestrator's SEAL attestation"
                );
                let host = service
                    .bootstrap_spoke(tenant, &id, &release, &issued.token, ssh_hub, &principal)
                    .await
                    .map_err(|e| e.to_string())?;
                let mut record = serde_json::to_value(host).map_err(|e| e.to_string())?;
                // The run's record names the attestation the token was
                // issued on; the token itself never appears.
                record["enrollment_attestation"] = json!({
                    "principal": attestation.principal,
                    "via": attestation.via,
                    "reference": attestation.reference,
                    "tenant": attestation.tenant,
                    "nonce": attestation.nonce,
                });
                Ok(record)
            }
            DAEMON_RELEASE_TOOL => {
                let target: crate::domain::edge::EdgeTarget = serde_json::from_value(
                    args.get("target")
                        .cloned()
                        .ok_or_else(|| "`target` is required.".to_string())?,
                )
                .map_err(|_| {
                    "`target` must be an edge target: a node, a group, a selector or All"
                        .to_string()
                })?;
                let release = release_arg(args)?;
                let run = host_states()?
                    .release_daemons(tenant, &target, &release, &principal)
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::to_value(run).map_err(|e| e.to_string())
            }
            other => Err(format!("unknown tool {other}")),
        }
    }
}

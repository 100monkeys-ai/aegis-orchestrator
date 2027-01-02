// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A person's one answer for the `read` tools of an own MCP server that a
//! provider registration names (AEGIS DEC-137 c10; aegis-architecture
//! ITEM-522): the card that asks for it, what their yes stores, and whether
//! it stands when a plan is about to call.

use super::gateway::GatewayActing;
use super::*;
use crate::application::provider_state_service::ProviderStateError;
use crate::application::tool_approval_service::{GateOutcome, GatedCall};
use crate::domain::credential::CredentialBindingId;
use crate::domain::provider_read_confirmation::{OwnServer, ReadConfirmation, ReadGrant};
use crate::domain::provider_registration::ProviderRegistration;
use crate::domain::provider_state::ProviderState;
use crate::domain::tool_approval::{
    ApprovalContract, ToolApprovalPolicyEffect, ToolApprovalRequest, ToolApprovalStatus,
    PROVIDER_READS_TOOL,
};
use serde_json::json;

/// The context the card is stored under. There is none of that name, so
/// nothing but the person's yes to it runs under the card.
const READS_CARD_CONTEXT: &str = "aegis-system-provider-reads";

const CARD_WAITS: &str = "Plans through this provider call nothing until you confirm its read tools: a card is waiting for you in your approvals on the web.";

/// How the report says that a read was not made.
const NOT_CALLED: &str = "not checked";

const CHANGED_SINCE_THE_CARD: &str =
    "nothing was confirmed: the provider, its server or the credential changed after this card was made; plan again to be asked with what they are now";

const NOT_IN_THE_WORKSPACE: &str =
    "only a person who belongs to this workspace now confirms what their plans call here";

impl ToolInvocationService {
    /// Whether `registration`'s tools are called on an own MCP server.
    pub(super) fn is_on_own_server(&self, registration: &ProviderRegistration) -> bool {
        registration.tenant_id.is_some()
            && registration.spec.uses_server()
            && self
                .own_server_family(&format!("{}.read", registration.spec.server))
                .is_some()
    }

    /// `state`'s registration, where its tools are called on an own MCP
    /// server. One that cannot be read is an error, never "no own server".
    pub(super) async fn own_registration(
        &self,
        tenant: &TenantId,
        state: &ProviderState,
    ) -> Result<Option<ProviderRegistration>, ProviderStateError> {
        let Some(service) = &self.provider_state_service else {
            return Ok(None);
        };
        match service.registration_of(tenant, state).await {
            Ok(registration) => {
                Ok(Some(registration).filter(|registration| self.is_on_own_server(registration)))
            }
            Err(ProviderStateError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// What `person`'s yes to `registration` covers as everything is stored
    /// now, with the credential `chosen`.
    async fn grant_of(
        &self,
        tenant: &TenantId,
        person: &str,
        registration: &ProviderRegistration,
        chosen: Option<CredentialBindingId>,
    ) -> Result<ReadGrant, String> {
        let server = &registration.spec.server;
        let none = || crate::domain::own_mcp::binding_required_sentence(server);
        let source = self.tool_credentials.as_ref().ok_or_else(none)?;
        let own = source
            .own_mcp_server(tenant, person, server, chosen)
            .await
            .map_err(|e| format!("the server '{server}' could not be read: {e}"))?
            .ok_or_else(none)?;
        ReadGrant::of(registration, own)
    }

    /// Whether `person` belongs to `tenant`'s workspace now: it is their own,
    /// or a team's of which they are an active member. A workspace this
    /// cannot tell of, and a store that cannot be read, answer no.
    async fn belongs_to(&self, person: &str, tenant: &TenantId) -> bool {
        if !tenant.is_team() {
            return TenantId::for_consumer_user(person).is_ok_and(|own| &own == tenant);
        }
        let (Some(teams), Some(members)) = (&self.team_repo, &self.membership_repo) else {
            return false;
        };
        let Ok(Some(team)) = teams.find_by_tenant_id(tenant).await else {
            return false;
        };
        members
            .find_active_for_user(person)
            .await
            .unwrap_or_default()
            .iter()
            .any(|m| m.team_id == team.id)
    }

    /// Whether `person` said "always deny" to a tool of `grant` on its
    /// credential, in any profile. Choices that cannot be read deny.
    async fn denies_a_read(&self, tenant: &TenantId, person: &str, grant: &ReadGrant) -> bool {
        let Some(approvals) = &self.tool_approval_service else {
            return false;
        };
        let Ok(choices) = approvals.list_policies(tenant, person).await else {
            return true;
        };
        let binding = grant.own.binding_id.to_string();
        choices.iter().any(|choice| {
            choice.effect == ToolApprovalPolicyEffect::Deny
                && choice.binding_id.as_ref().is_none_or(|b| *b == binding)
                && grant
                    .reads
                    .iter()
                    .any(|r| choice.tool_name == format!("{}.{}", grant.server, r.tool))
        })
    }

    /// The standing yes under which `acting`'s person may have a plan call
    /// `registration`'s read tools, with what it covers; else the sentence
    /// that says why nothing is called. Everything is compared as it is
    /// stored now. The yes of nobody else is looked at, and nothing is asked
    /// here, so a run with no person at a screen does not wait.
    pub(super) async fn standing_reads(
        &self,
        tenant: &TenantId,
        acting: &GatewayActing,
        registration: &ProviderRegistration,
    ) -> Result<(ReadGrant, ReadConfirmation), String> {
        let person = acting
            .user_id
            .as_deref()
            .ok_or("this call acts for no person, so nobody confirmed its reads")?;
        let service = self
            .provider_state_service
            .as_ref()
            .ok_or("provider states are not available on this node")?;
        let chosen = self
            .chosen_for_own_server(tenant, acting, person, &registration.spec.server)
            .await
            .map_err(|e| e.to_string())?;
        let grant = self.grant_of(tenant, person, registration, chosen).await?;
        if !self.belongs_to(person, tenant).await {
            return Err(NOT_IN_THE_WORKSPACE.to_string());
        }
        if self.denies_a_read(tenant, person, &grant).await {
            return Err(format!(
                "you chose \"Always deny\" for a read tool of '{}'; take that choice back to plan through it",
                grant.server
            ));
        }
        let confirmation = service
            .reads_confirmed(tenant, person, &grant)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                format!(
                    "you have not confirmed the read tools of the provider {} as they are now; plan it yourself in a conversation, and confirm them on the card in your approvals on the web",
                    grant.registration
                )
            })?;
        Ok((grant, confirmation))
    }

    /// Ask `acting`'s person to confirm `registration`'s read tools, unless
    /// their yes stands. The answer says where the question is: `confirmed`,
    /// `approval_pending` with the card's id, or `not_confirmed` with why
    /// there is no card.
    pub(super) async fn ask_for_reads(
        &self,
        tenant: &TenantId,
        acting: &GatewayActing,
        registration: &ProviderRegistration,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> Value {
        let refused = |why: String| json!({ "status": "not_confirmed", "message": why });
        let why = match self.standing_reads(tenant, acting, registration).await {
            Ok((_, confirmation)) => {
                return json!({
                    "status": "confirmed",
                    "confirmation_id": confirmation.id,
                })
            }
            Err(why) => why,
        };
        let (Some(person), Some(approvals)) =
            (acting.user_id.as_deref(), &self.tool_approval_service)
        else {
            return refused(why);
        };
        let server = &registration.spec.server;
        let grant = match self
            .chosen_for_own_server(tenant, acting, person, server)
            .await
        {
            Ok(chosen) => self.grant_of(tenant, person, registration, chosen).await,
            Err(e) => Err(e.to_string()),
        };
        let grant = match grant {
            Ok(grant) => grant,
            Err(e) => return refused(e),
        };
        if !self.belongs_to(person, tenant).await
            || self.denies_a_read(tenant, person, &grant).await
        {
            return refused(why);
        }
        let card = grant.card();
        let pending = |id: Value| {
            json!({
                "status": "approval_pending", "approval_id": id, "message": CARD_WAITS,
            })
        };
        // One card for one question, however often the person plans.
        let waiting = approvals
            .list_for_user(tenant, person, Some(ToolApprovalStatus::Pending))
            .await
            .unwrap_or_default();
        if let Some(same) = waiting.iter().find(|r| {
            r.tool_name == PROVIDER_READS_TOOL
                && r.user_sub == person
                && r.arguments.get("covers_sha256") == card.get("covers_sha256")
        }) {
            return pending(json!(same.id.to_string()));
        }
        let summary = [
            "provider",
            "provider_version",
            "server",
            "address",
            "credential",
            "reads",
            "warning",
        ];
        let outcome = approvals
            .gate(GatedCall {
                // The card's answer stores a person's yes and starts nothing
                // that could carry a key's scopes.
                key_scopes: None,
                tenant_id: tenant,
                user_sub: Some(person),
                execution_id,
                agent_id: acting.agent_id,
                tool_name: PROVIDER_READS_TOOL,
                arguments: &card,
                security_context_name: READS_CARD_CONTEXT,
                conversation_id: None,
                profile_id: None,
                contexts: None,
                contract: ApprovalContract {
                    binding_argument: None,
                    version_argument: None,
                    approval_summary: Some(summary.map(str::to_string).to_vec()),
                },
                profile_bounds: &[],
                run_approval: None,
                workload: None,
            })
            .await;
        match outcome {
            Ok(GateOutcome::Pending { result }) => {
                pending(result.get("approval_id").cloned().unwrap_or(Value::Null))
            }
            // No standing choice answers the card, so the gate always holds it.
            Ok(_) => refused(why),
            Err(e) => refused(e.to_string()),
        }
    }

    /// Store the yes a person gave on `request`'s card, where the provider,
    /// its server and the credential are still what the card showed.
    pub(super) async fn confirm_reads_on_approval(
        &self,
        request: &ToolApprovalRequest,
    ) -> Result<Value, String> {
        let (tenant, person) = (&request.tenant_id, request.user_sub.as_str());
        let text = |name: &str| request.arguments.get(name).and_then(Value::as_str);
        let service = self
            .provider_state_service
            .as_ref()
            .ok_or("provider states are not available on this node")?;
        if !self.belongs_to(person, tenant).await {
            return Err(NOT_IN_THE_WORKSPACE.to_string());
        }
        let provider = text("provider").ok_or("the card names no provider")?;
        let credential = text("credential_id")
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .ok_or("the card names no credential")?;
        let stands = service
            .get_provider(tenant, provider)
            .await
            .map_err(|e| e.to_string())?;
        // A state may go through an earlier version than the one that stands. A
        // card made before cards named theirs is for that one.
        let shown = request.arguments.get("provider_version");
        let shown = shown
            .and_then(Value::as_i64)
            .and_then(|version| i32::try_from(version).ok());
        let registration = match shown {
            Some(version) if version != stands.version => service
                .provider_version(tenant, stands.id, version)
                .await
                .map_err(|e| format!("{CHANGED_SINCE_THE_CARD} ({e})"))?,
            _ => stands,
        };
        let grant = self
            .grant_of(
                tenant,
                person,
                &registration,
                Some(CredentialBindingId(credential)),
            )
            .await
            .map_err(|e| format!("{CHANGED_SINCE_THE_CARD} ({e})"))?;
        if text("covers_sha256") != Some(grant.sha256().as_str()) {
            return Err(CHANGED_SINCE_THE_CARD.to_string());
        }
        let confirmation = service
            .confirm_reads(tenant, person, &grant, request.id.0)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "confirmed": { "provider": grant.registration, "confirmation_id": confirmation.id }
        }))
    }
}

impl ToolInvocationService {
    /// The own server `tool` may be called on now, its person's yes standing
    /// and the call recorded under it, or why it is not called. Asked before
    /// each read of a plan and of an apply: an apply may have waited days for
    /// its approval since the calls were made out. The call is given this
    /// server and is not sent to another.
    pub(super) async fn own_read(
        &self,
        tenant: &TenantId,
        acting: &GatewayActing,
        registration: &ProviderRegistration,
        tool: &str,
    ) -> Result<OwnServer, String> {
        self.record_own_read(tenant, acting, registration, tool)
            .await
            .map_err(|why| format!("{NOT_CALLED}: {why}"))
    }

    async fn record_own_read(
        &self,
        tenant: &TenantId,
        acting: &GatewayActing,
        registration: &ProviderRegistration,
        tool: &str,
    ) -> Result<OwnServer, String> {
        let service = self
            .provider_state_service
            .as_ref()
            .ok_or("provider states are not available on this node")?;
        let name = &registration.spec.name;
        // The arguments were made out through this version, which may be
        // removed since.
        let now = service
            .registration_at(tenant, &registration.pin())
            .await
            .map_err(|e| e.to_string())?;
        let (grant, confirmation) = self.standing_reads(tenant, acting, &now).await?;
        if !grant.reads.iter().any(|r| r.tool == tool) {
            return Err(format!("{tool} is no read tool of the provider {name}"));
        }
        service
            .record_read(&confirmation, tool)
            .await
            .map_err(|e| format!("the call could not be recorded: {e}"))?;
        Ok(grant.own)
    }
}

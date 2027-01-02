// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What an apply of a provider state is made through (AEGIS ADR-157 D11): its
//! registration and its version, the server, the credential and every call.
//! The card of an apply shows it and keeps its digest. The approved apply
//! compares that with what stands when it is its turn, and where it differs,
//! makes no call and asks again.

use super::gateway::GatewayActing;
use super::host_states::moved_since_card;
use super::provider_states::PROVIDER_STATE_APPLY;
use super::*;
use crate::application::credential_service::ContextBinding;
use crate::application::refusal_cause::{refused, refused_by, RefusalCause};
use crate::application::tools::builtin_calendar::CHANGED_SINCE_APPROVED;
use crate::domain::app_connection::AppConnection;
use crate::domain::execution::{ExecutionContexts, ServerChoice};
use crate::domain::provider_api::APP_CONNECTION;
use crate::domain::provider_lists::list_operations;
use crate::domain::provider_read_confirmation::{shown_address, OwnServer};
use crate::domain::provider_registration::{
    KindMapping, KindVia, ProviderCall, ProviderRegistration,
};
use crate::domain::provider_state::ProviderState;
use crate::domain::tool_approval::{ToolApprovalId, ToolApprovalRequest};
use serde_json::json;

/// The digest of what an apply's card showed, kept with the stored call. The
/// underscore keeps it off the card.
const APPROVED_APPLY: &str = "_approved_apply";

const SHOWN_CREDENTIAL: &str = "credential";

/// What the card shows of an apply, each written over the caller's own.
const SHOWN: [&str; 8] = [
    "provider",
    "server",
    "address",
    "tools",
    "fixed_arguments",
    SHOWN_CREDENTIAL,
    "not_covered",
    APPROVED_APPLY,
];

const NO_CREDENTIAL: &str = "none: these calls carry no connection of yours";

const NOT_COVERED: &str = "what the provider's own server does with these calls: its program can \
     change without this platform seeing it";

/// The refusal of an approved apply whose card kept no digest, as one made
/// before cards had it.
const NO_CALLS_KEPT: &str = "nothing was applied: this approval does not say which calls it is \
     for, because its card was made before cards said so; ask for the apply again";

/// A connection, by its id and its name.
type Named = (uuid::Uuid, String);

/// One apply of a provider state, as everything it is made through stands.
pub(super) struct ProviderApply {
    pub(super) registration: ProviderRegistration,
    pub(super) calls: Vec<(String, ProviderCall)>,
    /// The own MCP server its tools are called on, as its connection is stored.
    pub(super) own: Option<OwnServer>,
    /// The connections its calls of the server's tools may carry.
    on_server: Vec<Named>,
    /// Those its calls of a platform's stored API may carry.
    on_api: Vec<Named>,
}

impl ProviderApply {
    fn calls_the_server(&self) -> bool {
        self.calls.iter().any(|(_, call)| !call.on_api())
    }

    /// The digest of all of it. The registration's spec is in it beside its
    /// version: a platform's is also changed by a migration.
    fn sha256(&self) -> String {
        let calls: Vec<Value> = self
            .calls
            .iter()
            .map(|(id, call)| match call {
                ProviderCall::Execute { tool, args } => json!([id, "execute", tool, args]),
                ProviderCall::Converge(c) => json!([
                    id,
                    "converge",
                    c.api.as_ref().map(|api| api.covered()),
                    c.read,
                    c.create,
                    c.update,
                    c.delete,
                    c.identity,
                    c.declared,
                    c.object_argument,
                    c.absent,
                    c.present,
                ]),
                ProviderCall::NotChecked(_) => json!([id, "not checked"]),
            })
            .collect();
        let own = self.own.as_ref().map(|own| {
            json!([
                own.binding_id,
                own.label,
                own.address,
                own.template,
                own.secret_replaced_at,
            ])
        });
        let covers = json!([
            self.registration.id,
            self.registration.version,
            self.registration.spec,
            own,
            self.on_server,
            self.on_api,
            calls,
        ]);
        crate::domain::run_tree::sha256_hex(covers.to_string().as_bytes())
    }

    /// Write it into `args`, the arguments of the apply of `state`, over
    /// anything the caller gave.
    pub(super) fn show(
        &self,
        state: &ProviderState,
        app: Option<&AppConnection>,
        args: &mut Value,
    ) {
        let Some(map) = args.as_object_mut() else {
            return;
        };
        for given in SHOWN {
            map.remove(given);
        }
        let spec = &self.registration.spec;
        let used: Vec<&KindMapping> = spec
            .kinds
            .iter()
            .filter(|mapped| {
                state.manifest.spec.resources.iter().any(|resource| {
                    resource.get("kind").and_then(Value::as_str) == Some(mapped.kind.as_str())
                })
            })
            .collect();
        let mut tools: Vec<&str> = Vec::new();
        for tool in used.iter().flat_map(|kind| tools_of(kind)) {
            if !tools.contains(&tool) {
                tools.push(tool);
            }
        }
        let fixed: Vec<Value> = used
            .iter()
            .filter_map(|kind| match &kind.via {
                KindVia::Tools {
                    shape: Some(shape), ..
                } => Some(json!({ "kind": kind.kind, "shape": shape })),
                _ => None,
            })
            .collect();
        let mut credentials: Vec<String> = self
            .on_server
            .iter()
            .chain(&self.on_api)
            .map(|(_, name)| name.clone())
            .collect();
        credentials.extend(app.map(AppConnection::shown));
        let credential = match credentials.is_empty() {
            true => NO_CREDENTIAL.to_string(),
            false => credentials.join(", "),
        };

        map.insert(
            "provider".to_string(),
            json!(format!(
                "{}, version {} ({})",
                spec.name,
                self.registration.version,
                self.registration.scope()
            )),
        );
        if !spec.server.is_empty() {
            map.insert("server".to_string(), json!(spec.server));
        }
        if let Some(own) = &self.own {
            map.insert("address".to_string(), json!(shown_address(&own.address)));
        }
        map.insert("tools".to_string(), json!(tools));
        if !fixed.is_empty() {
            map.insert("fixed_arguments".to_string(), json!(fixed));
        }
        map.insert(SHOWN_CREDENTIAL.to_string(), json!(credential));
        map.insert("not_covered".to_string(), json!(NOT_COVERED));
        map.insert(APPROVED_APPLY.to_string(), json!(self.sha256()));
    }

    /// `acting` held to the connection this was compared with: where the
    /// newest would be looked for, this one is named, or none.
    pub(super) fn held_by(&self, acting: &GatewayActing) -> GatewayActing {
        let mut acting = acting.clone();
        if !self.calls_the_server() {
            return acting;
        }
        let server = &self.registration.spec.server;
        let choice = match (self.on_server.as_slice(), acting.contexts.server(server)) {
            // A run that named nothing for the server reaches none already.
            (_, ServerChoice::NotGiven) if acting.has_execution_record => return acting,
            ([], _) => Value::Null,
            ([(id, _)], ServerChoice::NotGiven) => json!(id),
            _ => return acting,
        };
        let choice = ExecutionContexts::from_value(Some(&json!({ (server.clone()): choice })));
        acting.contexts = acting.contexts.overlaid_by(&choice);
        acting
    }
}

/// Every tool or operation `kind` names.
fn tools_of(kind: &KindMapping) -> Vec<&str> {
    match &kind.via {
        KindVia::Code { tool, .. } => vec![tool.as_str()],
        KindVia::Tools {
            find,
            sets,
            read,
            create,
            update,
            delete,
            ..
        } => {
            let mut tools = vec![read.as_str()];
            tools.extend(
                list_operations(find.as_deref(), sets)
                    .into_iter()
                    .map(|operation| operation.id),
            );
            tools.extend(
                [create, update, delete]
                    .into_iter()
                    .filter_map(|tool| tool.as_deref()),
            );
            tools
        }
    }
}

/// The report of an apply that made no call, and why.
pub(super) fn nothing_applied(name: &str, version: i32, why: &str) -> Value {
    json!({
        "name": name, "version": version, "check": false,
        "changed": 0, "failed": 1, "resources": [], "error": why,
    })
}

/// The card that was asked in place of the one `answer` is of.
pub(super) fn asked_in_its_place(tool: &str, answer: &Value) -> Option<ToolApprovalId> {
    if tool != PROVIDER_STATE_APPLY {
        return None;
    }
    let id = answer.get("asked_again")?.as_str()?;
    ToolApprovalId::from_string(id).ok()
}

/// `now`, the own server a call is about to reach, where it is still the one
/// the apply's card named, if it has a card.
pub(super) fn same_server(
    on_card: Option<&OwnServer>,
    now: OwnServer,
) -> Result<Option<OwnServer>, String> {
    match on_card {
        Some(shown) if *shown != now => Err(CHANGED_SINCE_APPROVED.to_string()),
        _ => Ok(Some(now)),
    }
}

/// Whether `card` says that its calls carry no connection.
fn names_no_credential(card: &Value) -> bool {
    let shown = card.get(SHOWN_CREDENTIAL).and_then(Value::as_str);
    shown == Some(NO_CREDENTIAL)
}

impl ToolInvocationService {
    /// What an apply of `state` as `acting` is made through now.
    pub(super) async fn apply_through(
        &self,
        tenant: &TenantId,
        acting: &GatewayActing,
        state: &ProviderState,
    ) -> Result<ProviderApply, String> {
        let service = self
            .provider_state_service
            .as_ref()
            .ok_or("provider states are not available on this node")?;
        let made_out = service.apply_calls(tenant, state).await;
        let (registration, calls) = made_out.map_err(refused_by)?;
        let mut apply = ProviderApply {
            registration,
            calls,
            own: None,
            on_server: Vec::new(),
            on_api: Vec::new(),
        };
        let spec = &apply.registration.spec;
        if apply.calls_the_server() {
            if self.is_on_own_server(&apply.registration) {
                let own = self.own_server_of(tenant, acting, &spec.server);
                apply.own = own.await?;
                if let Some(own) = &apply.own {
                    let named = (own.binding_id, own.label.clone());
                    apply.on_server.push(named);
                }
            } else {
                let named = self.connections_for(tenant, acting, &spec.server, true);
                apply.on_server = named.await?;
            }
        }
        // A workspace's API carries none, and an App's is named by the apply.
        let provider = spec.connection.clone().unwrap_or_default();
        let of_platform = apply.registration.tenant_id.is_none();
        let on_api = apply.calls.iter().any(|(_, call)| call.on_api());
        if on_api && of_platform && !provider.is_empty() && provider != APP_CONNECTION {
            let named = self.connections_for(tenant, acting, &provider, false);
            apply.on_api = named.await?;
        }
        Ok(apply)
    }

    /// The own server `server` as the connection `acting` reaches it by is
    /// stored; none where it reaches none.
    async fn own_server_of(
        &self,
        tenant: &TenantId,
        acting: &GatewayActing,
        server: &str,
    ) -> Result<Option<OwnServer>, String> {
        let (Some(person), Some(source)) =
            (acting.user_id.as_deref(), self.tool_credentials.as_ref())
        else {
            return Ok(None);
        };
        let Ok(chosen) = self
            .chosen_for_own_server(tenant, acting, person, server)
            .await
        else {
            return Ok(None);
        };
        source
            .own_mcp_server(tenant, person, server, chosen)
            .await
            .map_err(|e| format!("the server '{server}' could not be read: {e}"))
    }

    /// The person's active connections for `server` that `acting` chose; with
    /// `or_newest`, their newest for a call of no run that chose nothing.
    async fn connections_for(
        &self,
        tenant: &TenantId,
        acting: &GatewayActing,
        server: &str,
        or_newest: bool,
    ) -> Result<Vec<Named>, String> {
        let Some(person) = acting.user_id.as_deref() else {
            return Ok(Vec::new());
        };
        let chosen = match acting.contexts.server(server) {
            ServerChoice::Bindings(ids) => Some(ids),
            ServerChoice::NotGiven if or_newest && !acting.has_execution_record => None,
            _ => return Ok(Vec::new()),
        };
        // Oldest first.
        let mut mine = self
            .person_bindings(tenant, person, server)
            .await
            .map_err(|e| e.to_string())?
            .unwrap_or_default();
        match chosen {
            Some(ids) => mine.retain(|binding| ids.contains(&binding.id)),
            None => mine = mine.pop().into_iter().collect(),
        }
        let named = |binding: ContextBinding| (binding.id.0, binding.name);
        Ok(mine.into_iter().map(named).collect())
    }

    /// The apply of the state `name` whose `card` its person said yes to, as
    /// it is made now, or why none of it is: another version of the state,
    /// registration, server, credential or call is not what they read.
    pub(super) async fn as_on_its_card(
        &self,
        tenant: &TenantId,
        acting: &GatewayActing,
        name: &str,
        card: &Value,
    ) -> Result<ProviderApply, String> {
        let approved = card
            .get(APPROVED_APPLY)
            .and_then(Value::as_str)
            .ok_or(NO_CALLS_KEPT)?;
        let service = self
            .provider_state_service
            .as_ref()
            .ok_or("provider states are not available on this node")?;
        let state = service.get(tenant, name).await.map_err(refused_by)?;
        let changed = || refused(RefusalCause::Conflict, CHANGED_SINCE_APPROVED.to_string());
        if moved_since_card(card, &state) {
            return Err(changed());
        }
        let now = self.apply_through(tenant, acting, &state).await?;
        if now.sha256() == approved {
            Ok(now)
        } else {
            Err(changed())
        }
    }

    /// `outcome` of the approved call `request`; where it is an apply that
    /// made no call because something changed since its card, with the card
    /// that now asks about what stands.
    pub(super) async fn or_asked_again(
        &self,
        request: &ToolApprovalRequest,
        outcome: Result<Value, String>,
    ) -> Result<Value, String> {
        let said = match &outcome {
            Ok(answer) => answer.get("error").and_then(Value::as_str),
            Err(why) => Some(why.as_str()),
        };
        if request.tool_name != PROVIDER_STATE_APPLY || said != Some(CHANGED_SINCE_APPROVED) {
            return outcome;
        }
        match self.ask_to_apply_again(request).await {
            Ok(id) => Ok(json!({
                "tool": request.tool_name,
                "error": CHANGED_SINCE_APPROVED,
                "asked_again": id.to_string(),
            })),
            Err(why) => {
                tracing::info!(
                    approval_id = %request.id,
                    %why,
                    "An apply that changed since its card is not asked again"
                );
                outcome
            }
        }
    }

    async fn ask_to_apply_again(
        &self,
        request: &ToolApprovalRequest,
    ) -> Result<ToolApprovalId, String> {
        let approvals = self
            .tool_approval_service
            .as_ref()
            .ok_or("this node has no approval store")?;
        let tenant = &request.tenant_id;
        let mut args = request.arguments.clone();
        if Self::tenant_named_in(&args).is_some_and(|named| named != tenant.as_str()) {
            return Err("it acts in another workspace than its card's".to_string());
        }
        let acting = self.acting_of_apply(request).await?;
        self.show_state_to_apply(PROVIDER_STATE_APPLY, tenant, &mut args)
            .await?;
        self.show_plan_to_apply(tenant, request.execution_id.0, &acting, &mut args)
            .await?;
        // What its run may no longer use is no question for its person.
        if names_no_credential(&args) && !names_no_credential(&request.arguments) {
            return Err("it has no connection to be made with now".to_string());
        }
        let contract = self.tool_router.approval_contract(PROVIDER_STATE_APPLY);
        approvals
            .ask_again(request, args, &contract)
            .await
            .map_err(|e| e.to_string())
    }

    /// Whom the approved apply `request` acts for, and with which connections,
    /// read as its own run reads them.
    async fn acting_of_apply(
        &self,
        request: &ToolApprovalRequest,
    ) -> Result<GatewayActing, String> {
        if self.is_a_steps_apply(request).await? {
            return self.acting_of_step(request).await;
        }
        let chain = super::approvals::stored_chain(request);
        let chosen = self
            .stored_choice(request, &chain)
            .await
            .map_err(|e| e.to_string())?;
        let (tenant, run) = (&request.tenant_id, request.execution_id);
        let held = self.profiles_at_answer(tenant, run, PROVIDER_STATE_APPLY);
        let held = held.await?;
        let acting = self.gateway_acting(request.agent_id, run, tenant, None, chosen.as_ref());
        let mut acting = super::facade::at_answer(run, held, acting).await;
        acting.user_id = Some(request.user_sub.clone());
        Ok(acting)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The server can change after the apply was compared with its card and
    /// before a call of it is made.
    #[test]
    fn a_call_reaches_only_the_server_its_card_named() {
        let shown = OwnServer {
            binding_id: uuid::Uuid::from_u128(2),
            label: "Work".into(),
            address: "https://mcp.example.com/".into(),
            template: None,
            secret_replaced_at: None,
        };
        let mut moved = shown.clone();
        moved.address = "https://other.example.com/".into();

        let same = same_server(Some(&shown), shown.clone());
        assert_eq!(same, Ok(Some(shown.clone())));
        let refused = same_server(Some(&shown), moved.clone());
        assert_eq!(refused, Err(CHANGED_SINCE_APPROVED.to_string()));
        // A plan has no card.
        assert_eq!(same_server(None, moved.clone()), Ok(Some(moved)));
    }

    /// Another tool's answer does not say which card its step waits on.
    #[test]
    fn only_an_applys_answer_names_a_second_card() {
        let id = ToolApprovalId::new();
        let answer = json!({ "asked_again": id.to_string() });
        let next = asked_in_its_place(PROVIDER_STATE_APPLY, &answer);
        assert_eq!(next, Some(id));
        assert_eq!(asked_in_its_place("aegis.git.push", &answer), None);
        assert_eq!(asked_in_its_place(PROVIDER_STATE_APPLY, &json!({})), None);
    }
}

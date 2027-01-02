// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The `aegis.provider_state.*` tools (AEGIS ADR-157 D11, its Update of
//! 2026-12-07 P4): provider states and the workspace's provider
//! registrations through MCP, for Zaru, agents and workflows, over the same
//! ProviderStateService the `/v1/provider-states` and
//! `/v1/provider-registrations` routes use, in the call's tenant.

use super::*;
use crate::application::provider_state_service::{ProviderStateError, TEAM_PROVIDERS_NOTE};
use crate::application::refusal_cause::{invalid, refused, refused_by, refused_with, RefusalCause};
use crate::application::registration_authority::authority_in;
use crate::application::tool_approval_service::RunApproval;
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

/// The one gated tool of the family.
pub(super) const PROVIDER_STATE_APPLY: &str = "aegis.provider_state.apply";

const NO_PROVIDER_STATES: &str = "Provider state is not available on this node.";

const TEAM_REGISTRATION_REFUSED: &str =
    "In a team's workspace only the team's owner or an admin can add, change or remove a provider registration.";

const TEAM_STATE_REFUSED: &str =
    "In a team's workspace only the team's owner or an admin can create, change, archive or apply a provider state.";

/// The tools that change a workspace's provider states or what they stand
/// for; the rest read.
fn changes_provider_states(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "aegis.provider_state.create"
            | "aegis.provider_state.update"
            | "aegis.provider_state.archive"
            | "aegis.provider_state.apply"
    )
}

fn state_view(s: &ProviderState) -> Value {
    json!({
        "name": s.name,
        "version": s.version,
        "status": s.status.as_str(),
        "description": s.manifest.metadata.description,
        "provider": s.manifest.spec.provider,
        "provider_version": s.registration.as_ref().map(|r| r.version),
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
        o.insert("version".into(), json!(r.version));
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
        .ok_or_else(|| invalid(format!("`{key}` is required.")))
}

/// A registration given as an object, or as the JSON text of one (a
/// rendered argument).
fn registration_arg(args: &Value) -> Result<ProviderRegistrationSpec, String> {
    let value = match args.get("registration") {
        Some(Value::String(s)) => serde_json::from_str(s).map_err(|e| {
            format!(
                "`registration` is not JSON, at line {}, column {}",
                e.line(),
                e.column()
            )
        })?,
        Some(v @ Value::Object(_)) => v.clone(),
        _ => {
            return Err("`registration` is required: an object with name, kinds, and server unless every kind has an api.".into())
        }
    };
    crate::infrastructure::manifest_refusal::from_json(value)
        .map_err(|why| format!("`registration` cannot be taken: {why}"))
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
                scope,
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
        self.held_to_managers(
            tenant,
            caller.map(|person| person.sub.as_str()),
            TEAM_REGISTRATION_REFUSED,
        )
        .await
        .map_err(str::to_string)
    }

    /// Hold `person` to the role of an active owner or admin in a team's
    /// workspace: `refused` for anyone else and for a call that names no
    /// one, and a sentence of its own when the role cannot be read. A
    /// personal workspace is its own person's.
    pub(super) async fn held_to_managers(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        refused: &'static str,
    ) -> Result<(), &'static str> {
        if !tenant.is_team() {
            return Ok(());
        }
        let Some(person) = person else {
            return Err(refused_with(RefusalCause::Forbidden, refused));
        };
        let holds = authority_in(
            self.team_repo.as_deref(),
            self.membership_repo.as_deref(),
            person,
            tenant,
        )
        .await
        .map_err(|unread| refused_with(RefusalCause::Unavailable, unread))?;
        if holds {
            Ok(())
        } else {
            Err(refused_with(RefusalCause::Forbidden, refused))
        }
    }

    /// Whether `caller` sees `tenant`'s own registrations (DEC-159 c3): in a
    /// team's workspace its active owner and admins do; a plain member, a
    /// machine and a call that names no one do not. An error when the role
    /// cannot be read.
    async fn sees_registrations_in(
        &self,
        tenant: &TenantId,
        caller: Option<&UserIdentity>,
    ) -> Result<bool, String> {
        if !tenant.is_team() {
            return Ok(true);
        }
        let Some(person) = caller else {
            return Ok(false);
        };
        authority_in(
            self.team_repo.as_deref(),
            self.membership_repo.as_deref(),
            &person.sub,
            tenant,
        )
        .await
        .map_err(|unread| refused(RefusalCause::Unavailable, unread.to_string()))
    }

    /// The refusal of a change to `tenant`'s provider states by `person`
    /// (DEC-159 c3): in a team's workspace they are its active owner's or
    /// admins', as its host states are. A call that names no one is refused.
    /// `None` when it may go on; a personal workspace is its own person's.
    pub(super) async fn refuse_team_state_change(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
    ) -> Option<&'static str> {
        self.held_to_managers(tenant, person, TEAM_STATE_REFUSED)
            .await
            .err()
    }

    /// `run`, how a run's workflow version decides its call of `tool`, held
    /// for a saved state's apply in a team to who stored the version of the
    /// state that `args` names and, for a provider state, who wrote the
    /// team's registration it goes through last: it goes on unattended when
    /// each is an active owner or admin of the team, and asks when one is
    /// anyone else or cannot be told.
    pub(super) async fn held_to_who_stored_it(
        &self,
        tenant: &TenantId,
        tool: &str,
        args: &Value,
        run: RunApproval,
    ) -> RunApproval {
        use crate::domain::workflow::StepApproval;
        if run.approval != StepApproval::Unattended || !tenant.is_team() {
            return run;
        }
        let by_a_manager = match tool {
            PROVIDER_STATE_APPLY => self.a_manager_stored(tenant, args).await,
            super::host_states::HOST_STATE_APPLY => {
                let pin = super::host_states::approved_pin(args);
                self.a_manager_stored_host_state(tenant, args, pin).await
            }
            _ => true,
        };
        if by_a_manager {
            return run;
        }
        tracing::info!(
            tenant_id = %tenant.as_str(),
            workflow_id = %run.workflow_id,
            tool,
            "An unattended apply asks: its version or its registration is not known to be an owner's or an admin's"
        );
        RunApproval {
            approval: StepApproval::Ask,
            ..run
        }
    }

    /// Whether the version of the provider state that `args` names is the
    /// active one and was stored by a person who is an active owner or admin
    /// of the team `tenant`, and so was the version of the registration it
    /// goes through, unless that is the platform's. What cannot be read is
    /// not.
    async fn a_manager_stored(&self, tenant: &TenantId, args: &Value) -> bool {
        let (Some(service), Some(name)) = (
            self.provider_state_service.as_ref(),
            args.get("name").and_then(Value::as_str),
        ) else {
            return false;
        };
        let Ok(state) = service.get(tenant, name).await else {
            return false;
        };
        if args.get("version").and_then(Value::as_i64) != Some(i64::from(state.version)) {
            return false;
        }
        let Ok(registration) = service.registration_of(tenant, &state).await else {
            return false;
        };
        let mut writers = vec![state.created_by];
        if registration.tenant_id.is_some() {
            let Some(writer) = registration.updated_by else {
                return false;
            };
            writers.push(writer);
        }
        for writer in &writers {
            let holds = authority_in(
                self.team_repo.as_deref(),
                self.membership_repo.as_deref(),
                writer,
                tenant,
            )
            .await
            .unwrap_or(false);
            if !holds {
                return false;
            }
        }
        true
    }

    /// [`Self::run_approval_of_agent_call`], with `args` read for the version
    /// of a saved state the call applies. The run is one of `tenant`, the
    /// call's session's; the state is the tenant's that `args` names, where
    /// they name one, as its apply is. `by_a_machine` when the call acts for
    /// a workload: it holds no role in a team, so what it changes there of
    /// the team's provider states, host states or edge estate goes on only on
    /// a manager's yes, and its call asks for one whatever started the run.
    pub(super) async fn approval_of_agent_call(
        &self,
        tenant: &TenantId,
        execution_id: crate::domain::execution::ExecutionId,
        tool: &str,
        args: &Value,
        by_a_machine: bool,
    ) -> Option<RunApproval> {
        let run = self
            .run_approval_of_agent_call(tenant, execution_id, tool)
            .await?;
        let named = Self::tenant_named_in(args).map(TenantId::from_string);
        let state_tenant = match &named {
            None => tenant,
            Some(Ok(named)) => named,
            // The dispatch refuses a name that is no tenant's.
            Some(Err(_)) => return Some(run),
        };
        if by_a_machine
            && state_tenant.is_team()
            && (changes_provider_states(tool)
                || super::host_states::changes_host_states(tool)
                || super::edge_spokes::changes_the_edge_estate(tool))
        {
            return Some(RunApproval {
                approval: crate::domain::workflow::StepApproval::Ask,
                ..run
            });
        }
        Some(
            self.held_to_who_stored_it(state_tenant, tool, args, run)
                .await,
        )
    }

    /// Whether a machine's call of a gated tool is here on a manager's yes
    /// (ADR-164 W9): its card goes to the managers of the team, and the run
    /// of the call on their answer says so. A call the gate let through
    /// unattended raised no card, so it is not one.
    fn a_manager_answered_provider_state_change(
        &self,
        tool_name: &str,
        scope: &TenantScope,
    ) -> bool {
        scope.workload.is_some()
            && scope.card_answered
            && self.tool_router.requires_approval(tool_name)
    }

    /// DEC-159 c1: a registration names a server its person may call here:
    /// one they have an active connection to, or an own MCP server that is
    /// theirs or shared with them in this workspace (ADR-137). A
    /// registration that names no server is answered for its shape when it
    /// is saved. A node with no credential source knows of no connection and
    /// asks nothing.
    async fn refuse_unconnected_server(
        &self,
        tenant: &TenantId,
        caller: Option<&UserIdentity>,
        server: &str,
    ) -> Result<(), String> {
        let Some(source) = self.tool_credentials.as_ref() else {
            return Ok(());
        };
        if server.is_empty() {
            return Ok(());
        }
        let connected = match caller {
            None => false,
            Some(person) => {
                self.person_bindings(tenant, &person.sub, server)
                    .await
                    .map_err(|e| e.to_string())?
                    .is_some_and(|bindings| !bindings.is_empty())
                    || (self.own_server_family(&format!("{server}.call")).is_some()
                        && source
                            .own_mcp_handover(tenant, &person.sub, server, None)
                            .await
                            .map_err(|e| {
                                tracing::warn!(server = %server, error = %e, "an own server named by a registration could not be read");
                                format!("The server {server:?} could not be read; nothing was stored.")
                            })?
                            .is_some())
            }
        };
        if connected {
            Ok(())
        } else {
            Err(invalid(format!(
                "You have no active connection to the server {server:?} in this workspace. Connect it first; nothing was stored."
            )))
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
        scope: &TenantScope,
        call_contexts: Option<&crate::domain::execution::ExecutionContexts>,
    ) -> Result<Value, String> {
        let service = self
            .provider_state_service
            .as_ref()
            .ok_or_else(|| NO_PROVIDER_STATES.to_string())?;
        if changes_provider_states(tool_name)
            && !self.a_manager_answered_provider_state_change(tool_name, scope)
        {
            if let Some(refused) = self
                .refuse_team_state_change(tenant, caller_identity.map(|i| i.sub.as_str()))
                .await
            {
                return Err(refused.to_string());
            }
        }
        let actor = caller_identity
            .map(|i| i.sub.clone())
            .unwrap_or_else(|| format!("execution:{execution_id}"));
        let err = refused_by::<ProviderStateError>;
        match tool_name {
            "aegis.provider_state.list" => {
                let list = service.list(tenant).await.map_err(err)?;
                Ok(json!({ "provider_states": list.iter().map(state_view).collect::<Vec<_>>() }))
            }
            // The active version, or the stored one `version` names; with
            // `against`, also what changed from that version to the one
            // shown (zaru ITEM-2333).
            "aegis.provider_state.get" => {
                use crate::domain::state_versions::{choose, version_number};
                let name = text_arg(args, "name")?;
                let version = version_number(args.get("version"), "version")?;
                let against = version_number(args.get("against"), "against")?;
                let stored = service.versions(tenant, name).await.map_err(err)?;
                let chosen = choose(name, &stored, version, against)?;
                let shown = service
                    .version(tenant, name, chosen.version)
                    .await
                    .map_err(err)?;
                let mut answer =
                    json!({ "provider_state": state_view(&shown), "versions": chosen.versions });
                if let Some(compared) = chosen.compared {
                    answer["compared"] = compared;
                }
                Ok(answer)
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
                let manifest = ProviderStateManifest::from_yaml(yaml).map_err(invalid)?;
                if manifest.metadata.name != name {
                    return Err(invalid(format!(
                        "the provider state is not valid: metadata.name must be {name:?}"
                    )));
                }
                let problems = service.validate(tenant, yaml).await;
                if !problems.is_empty() {
                    return Err(err(ProviderStateError::Invalid(problems)));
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
                let yaml = text_arg(args, "manifest_yaml")?;
                let whole = self.sees_registrations_in(tenant, caller_identity).await?;
                let problems = if whole {
                    service.validate(tenant, yaml).await
                } else {
                    service.validate_on_platform(tenant, yaml).await
                };
                Ok(json!({ "valid": problems.is_empty(), "problems": problems }))
            }
            "aegis.provider_state.plan" | "aegis.provider_state.apply" => {
                let check = tool_name == "aegis.provider_state.plan";
                let detailed = super::host_states::wants_detail(args.get("verbosity"))?;
                let state = service
                    .get(tenant, text_arg(args, "name")?)
                    .await
                    .map_err(err)?;
                // An approved apply writes only the version its card showed.
                if !check && super::host_states::moved_since_card(args, &state) {
                    return Err(refused(
                        RefusalCause::Conflict,
                        crate::application::tools::builtin_calendar::CHANGED_SINCE_APPROVED
                            .to_string(),
                    ));
                }
                let mut acting = self
                    .gateway_acting(
                        agent_id,
                        execution_id,
                        tenant,
                        caller_identity,
                        call_contexts,
                    )
                    .await;
                let named = super::app_connections::named_in(args);
                acting.app = self
                    .named_app(tenant, acting.user_id.as_deref(), &state, named)
                    .await?;
                let own = self.own_registration(tenant, &state).await.map_err(err)?;
                let for_person = acting.user_id.as_deref();
                let (server, calls) = match &own {
                    Some(_) => {
                        service
                            .calls_on_own_server(tenant, &state, for_person, check)
                            .await
                    }
                    None => service.calls(tenant, &state, for_person, check).await,
                }
                .map_err(err)?;
                // Nor other calls than those its yes was given for.
                let found = if check {
                    None
                } else {
                    let app = acting.app.as_ref();
                    super::host_states::approved_objects(args, &server, &calls, app)?
                };
                let mut report = self
                    .provider_state_in_turn(
                        execution_id.0,
                        tenant,
                        &acting,
                        &state.name,
                        state.version,
                        &server,
                        own.as_ref(),
                        calls,
                        check,
                        found,
                        Some(args),
                    )
                    .await;
                // A person at a screen is asked; a run is only told.
                let ask = !acting.has_execution_record && report.get("not_checked").is_some();
                if let Some(registration) = own.as_ref().filter(|_| ask) {
                    report["reads"] = self
                        .ask_for_reads(tenant, &acting, registration, execution_id)
                        .await;
                }
                if !detailed {
                    crate::application::host_state_service::without_detail(&mut report);
                }
                Ok(report)
            }
            "aegis.provider_state.provider.list" => {
                let views = |list: Vec<ProviderRegistration>| {
                    list.iter().map(registration_view).collect::<Vec<_>>()
                };
                if self.sees_registrations_in(tenant, caller_identity).await? {
                    let list = service.list_providers(tenant).await.map_err(err)?;
                    Ok(json!({ "providers": views(list) }))
                } else {
                    let list = service.list_platform_providers(tenant).await.map_err(err)?;
                    Ok(json!({ "providers": views(list), "note": TEAM_PROVIDERS_NOTE }))
                }
            }
            "aegis.provider_state.provider.get" => {
                let name = text_arg(args, "name")?;
                let r = if self.sees_registrations_in(tenant, caller_identity).await? {
                    service.get_provider(tenant, name).await
                } else {
                    service.get_platform_provider(tenant, name).await
                }
                .map_err(err)?;
                Ok(json!({ "provider": registration_view(&r) }))
            }
            "aegis.provider_state.provider.put" => {
                self.may_write_registrations_in(tenant, caller_identity)
                    .await?;
                let spec = registration_arg(args).map_err(invalid)?;
                self.refuse_unconnected_server(tenant, caller_identity, &spec.server)
                    .await?;
                let saved = service
                    .save_provider(tenant, spec, &actor)
                    .await
                    .map_err(err)?;
                let mut answer = json!({ "provider": registration_view(&saved) });
                // The person whose credential its plans would use is asked
                // now, not at the first plan (AEGIS DEC-137 c10).
                if self.is_on_own_server(&saved) {
                    let acting = self
                        .gateway_acting(
                            agent_id,
                            execution_id,
                            tenant,
                            caller_identity,
                            call_contexts,
                        )
                        .await;
                    answer["reads"] = self
                        .ask_for_reads(tenant, &acting, &saved, execution_id)
                        .await;
                }
                Ok(answer)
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A registration that cannot be read is refused by the place, given as
    /// an object or as text.
    #[test]
    fn a_registration_is_refused_by_the_place() {
        let kind = json!({ "kind": "cornerstone", "mode": "tools", "identity": "cornerstone" });
        let registration = json!({ "name": "s", "server": "s", "kinds": [kind] });
        for (given, says) in [
            (registration.clone(), "kinds, entry 1: "),
            (json!(registration.to_string()), "kinds, entry 1: "),
            (
                json!({ "name": ["cornerstone"] }),
                "`registration` cannot be taken",
            ),
            (
                json!("{\"name\": cornerstone"),
                "is not JSON, at line 1, column ",
            ),
        ] {
            let why = registration_arg(&json!({ "registration": given })).unwrap_err();
            assert!(why.contains(says), "{why}");
            assert!(!why.contains("cornerstone"), "{why}");
        }
    }
}

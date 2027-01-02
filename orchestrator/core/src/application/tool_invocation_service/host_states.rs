// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The `aegis.host_state.*` tools (ADR-157 D2): host state through MCP, for
//! Zaru, agents and workflows, over the same HostStateService the
//! `/v1/host-states` routes use.

use super::app_connections::{named_in, NAMED_CONNECTION};
use super::fleet_contexts::{card_of, NO_FLEET_HOSTS_KEPT};
use super::gateway::GatewayActing;
use super::host_state_compare::Compared;
use super::*;
use crate::application::host_state_service::{
    ApplyCard, ApprovedHost, HostStateError, HostStatePrincipal, HostStateService,
};
use crate::application::refusal_cause::{invalid, refused, refused_by, RefusalCause};
use crate::domain::app_connection::AppConnection;
use crate::domain::host_state::{with_vars, HostStateManifest, HostStatePin};
use crate::domain::iam::{TenantScope, UserIdentity};
use crate::domain::provider_registration::{
    calls_sha256, Found, ProviderCall, ToolConverge, ToolStep,
};
use serde_json::json;

/// Why a change to a team's host states is refused for this caller
/// (ADR-111 clause 8; aegis-architecture ITEM-312).
const TEAM_HOST_STATE_CHANGE_REFUSED: &str =
    "In a team's workspace only the team's owner or an admin can create, update, apply or archive its host states.";

/// The host-state tools that change a workspace's host states or its hosts:
/// in a team's workspace each is the team's owner's or an admin's
/// (aegis-architecture ITEM-312, as ITEM-16, ITEM-183, ITEM-213 and
/// ITEM-303 decided for enrolment, host-state secrets, provider
/// registrations and the edge estate). List, get, validate and plan stay
/// open to members.
pub(super) fn changes_host_states(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "aegis.host_state.create"
            | "aegis.host_state.update"
            | "aegis.host_state.apply"
            | "aegis.host_state.archive"
    )
}

pub(super) const HOST_STATE_TOOLS: [&str; 8] = [
    "aegis.host_state.create",
    "aegis.host_state.update",
    "aegis.host_state.get",
    "aegis.host_state.list",
    "aegis.host_state.validate",
    "aegis.host_state.plan",
    "aegis.host_state.apply",
    "aegis.host_state.archive",
];

const NO_HOST_STATES: &str = "Host state is not available on this node.";

/// The answer of a step that ran `run`, whose `result` says it. A run fails a
/// step that answers a sentence, so only a run that failed answers one; a run
/// that left a host out says so in its result's `summary`.
fn host_state_answer(
    run: &crate::application::host_state_service::HostStateRun,
    result: Value,
) -> HostActionAnswer {
    let ok = run.failed_hosts == 0;
    HostActionAnswer {
        ok,
        result,
        sentence: run.summary.clone().filter(|_| !ok),
    }
}

fn view(s: &crate::domain::host_state::HostState) -> Value {
    json!({
        "name": s.name,
        "version": s.version,
        "status": s.status.as_str(),
        "description": s.manifest.metadata.description,
        "target": s.manifest.spec.target,
        "resources": s.manifest.spec.resources.len(),
        "manifest_yaml": s.manifest_yaml,
        "created_by": s.created_by,
        "created_at": s.created_at.to_rfc3339(),
    })
}

/// The gated applies of a saved state. The call names only the state, so
/// its card shows the version and the manifest a yes applies, and the
/// approved call applies no other (AEGIS ADR-151).
pub(super) const SAVED_STATE_APPLIES: [&str; 2] =
    ["aegis.host_state.apply", "aegis.provider_state.apply"];

/// The tool a host state's apply waits at the approval gate as.
pub(super) const HOST_STATE_APPLY: &str = "aegis.host_state.apply";

/// The version an apply's card showed, by its number and its manifest's
/// digest; none for a call that carries none.
pub(super) fn approved_pin(args: &Value) -> Option<HostStatePin> {
    let version = i32::try_from(args.get("version")?.as_i64()?).ok()?;
    let manifest = args.get("manifest_yaml")?.as_str()?;
    Some(HostStatePin {
        version,
        manifest_sha256: crate::domain::host_state::manifest_sha256(manifest),
    })
}

/// Whether `state` is another version than the card of `args` showed.
pub(super) fn moved_since_card(
    args: &Value,
    state: &crate::domain::provider_state::ProviderState,
) -> bool {
    approved_pin(args).is_some_and(|pin| {
        pin.version != state.version
            || pin.manifest_sha256
                != crate::domain::host_state::manifest_sha256(&state.manifest_yaml)
    })
}

/// What the plan on the card of `args` found, for an apply that calls a stored
/// API; none without a card or without such a call. An apply whose card was
/// for other calls or for another App's connection, or has no plan, is
/// refused.
pub(super) fn approved_objects<'a>(
    args: &'a Value,
    server: &str,
    calls: &[(String, ProviderCall)],
    app: Option<&AppConnection>,
) -> Result<Option<&'a Value>, String> {
    if approved_pin(args).is_none() || !calls.iter().any(|(_, call)| call.on_api()) {
        return Ok(None);
    }
    let approved = args.get(APPROVED_CALLS).and_then(Value::as_str);
    let calls = calls_sha256(server, calls);
    let now = app.map_or(calls.clone(), |app| app.covering(&calls));
    args.get(APPROVED_OBJECTS)
        .filter(|found| found.is_object())
        .filter(|_| approved == Some(now.as_str()))
        .map(Some)
        .ok_or_else(|| {
            refused(
                RefusalCause::Conflict,
                crate::application::tools::builtin_calendar::CHANGED_SINCE_APPROVED.to_string(),
            )
        })
}

/// The stored call's own list of the hosts its card named. The underscore
/// keeps it off the card, which shows them as text.
pub(super) const APPROVED_HOSTS: &str = "_approved_hosts";

/// The version the card of a step with `vars` was made from, kept the same
/// way; null for a step whose version comes from its tree's file.
const APPROVED_FROM: &str = "_approved_from";

/// The digest of the calls a provider state's apply was approved for, kept the
/// same way, where they are operations of a stored API.
pub(super) const APPROVED_CALLS: &str = "_approved_calls";

/// What the plan on that apply's card found, by the resource's id: null for
/// one the card says was not checked, a word for one whose plan failed. The
/// card itself shows the plan under [`SHOWN_PLAN`].
pub(super) const APPROVED_OBJECTS: &str = "_approved_objects";
const SHOWN_PLAN: &str = "plan";
/// The part of a resource's `diff` in a plan's report that says what a write
/// leaves out.
const LEAVES_OUT: &str = "leaves_out";
/// The App's connection of the apply as its person reads it: its label, its App
/// and its installation.
pub(super) const SHOWN_APP: &str = "app";

/// The refusal of an approved apply whose card kept no list of its hosts, as
/// one made before cards had it.
const NO_HOSTS_KEPT: &str = "nothing was applied: this approval does not say which hosts it is \
     for, because its card was made before cards named them; ask for the apply again";

/// Whether a plan or an apply asks for the detailed report.
pub(super) fn wants_detail(verbosity: Option<&Value>) -> Result<bool, String> {
    match verbosity.map(|v| v.as_str().unwrap_or_default()) {
        None | Some("normal") => Ok(false),
        Some("detailed") => Ok(true),
        Some(_) => Err(invalid("`verbosity` is `normal` or `detailed`".to_string())),
    }
}

/// The hosts a call's card named; none for a call that had no card.
pub(super) fn approved_hosts(stored: Option<&Value>) -> Result<Option<Vec<ApprovedHost>>, String> {
    stored
        .map(|hosts| serde_json::from_value(hosts.clone()))
        .transpose()
        .map_err(|e| format!("the hosts this call was approved for cannot be read: {e}"))
}

/// Write `card` into `args`, over anything the caller gave.
fn show_card(args: &mut Value, card: ApplyCard) {
    if let Some(map) = args.as_object_mut() {
        map.insert("hosts".to_string(), json!(card.hosts));
        map.insert("secrets".to_string(), json!(card.secrets));
        match card.host_vars {
            Some(values) => map.insert("host_vars".to_string(), json!(values)),
            None => map.remove("host_vars"),
        };
        map.insert(APPROVED_HOSTS.to_string(), json!(card.approved));
    }
}

/// Why an apply did nothing, as its person reads it.
fn apply_refusal(e: HostStateError) -> String {
    match e {
        HostStateError::Moved(_) => refused(
            RefusalCause::Conflict,
            crate::application::tools::builtin_calendar::CHANGED_SINCE_APPROVED.to_string(),
        ),
        other => refused_by(other),
    }
}

impl ToolInvocationService {
    /// Write the version and the manifest `args`' state stands on into
    /// `args`, over any the caller gave, before the gate stores the call; for
    /// a host state also the hosts and the secrets of its card. A state that
    /// does not exist is refused, so no person is asked about it.
    pub(super) async fn show_state_to_apply(
        &self,
        tool_name: &str,
        tenant: &crate::domain::shared_kernel::TenantId,
        args: &mut Value,
    ) -> Result<(), String> {
        let Some(name) = args.get("name").and_then(Value::as_str).map(str::to_string) else {
            return Ok(());
        };
        let (version, manifest_yaml) = if tool_name == "aegis.host_state.apply" {
            let Some(service) = self.host_state_service.as_ref() else {
                return Ok(());
            };
            let state = service.get(tenant, &name).await.map_err(refused_by)?;
            let card = service
                .apply_card(tenant, &state.manifest.spec)
                .await
                .map_err(refused_by)?;
            show_card(args, card);
            (state.version, state.manifest_yaml)
        } else {
            let Some(service) = self.provider_state_service.as_ref() else {
                return Ok(());
            };
            let state = service.get(tenant, &name).await.map_err(refused_by)?;
            let calls = service.api_calls_sha256(tenant, &state).await;
            // The connection itself is looked up with the plan, where the calls
            // could be made out.
            let app = self.takes_app(tenant, &state).await;
            if app && calls.is_none() {
                let refused = service.calls(tenant, &state, None, false).await;
                return Err(refused.err().map_or_else(
                    || "its calls could not be made out; ask for the apply again".to_string(),
                    refused_by,
                ));
            }
            if !app {
                // Refuses one that is named.
                self.named_app(tenant, None, &state, named_in(args)).await?;
            }
            if let Some(map) = args.as_object_mut() {
                for given in [APPROVED_CALLS, APPROVED_OBJECTS, SHOWN_PLAN, SHOWN_APP] {
                    map.remove(given);
                }
                if !app {
                    map.remove(NAMED_CONNECTION);
                }
                if let Some(calls) = calls {
                    map.insert(APPROVED_CALLS.to_string(), json!(calls));
                }
            }
            (state.version, state.manifest_yaml)
        };
        if let Some(map) = args.as_object_mut() {
            map.insert("version".to_string(), json!(version));
            map.insert("manifest_yaml".to_string(), json!(manifest_yaml));
        }
        Ok(())
    }

    /// Write into `args` what the apply they ask for is made through
    /// ([`super::provider_applies`]). Where [`Self::show_state_to_apply`] found
    /// operations of a stored API in it, plan it too, and write the plan and
    /// what it found into `args`: its person reads which objects a yes changes,
    /// and the approved call changes no others.
    pub(super) async fn show_plan_to_apply(
        &self,
        tenant: &TenantId,
        run: uuid::Uuid,
        acting: &GatewayActing,
        args: &mut Value,
    ) -> Result<(), String> {
        let name = args.get("name").and_then(Value::as_str);
        let (Some(service), Some(name)) = (self.provider_state_service.as_ref(), name) else {
            return Ok(());
        };
        let state = service.get(tenant, name).await.map_err(refused_by)?;
        if args.get("version") != Some(&json!(state.version)) {
            return Err(
                "the state changed while its plan was made; ask for the apply again".into(),
            );
        }
        let app = self
            .named_app(tenant, acting.user_id.as_deref(), &state, named_in(args))
            .await?;
        let acting = &GatewayActing {
            app,
            ..acting.clone()
        };
        let through = self.apply_through(tenant, acting, &state).await?;
        through.show(&state, acting.app.as_ref(), args);
        if args.get(APPROVED_CALLS).is_none() {
            return Ok(());
        }
        let (server, mut calls) = service
            .calls(tenant, &state, acting.user_id.as_deref(), true)
            .await
            .map_err(refused_by)?;
        let shown =
            |call: &ProviderCall| call.on_api() || matches!(call, ProviderCall::NotChecked(_));
        // A yes writes these too, and nothing looks at them first.
        let not_planned: Vec<String> = calls
            .iter()
            .filter(|(_, call)| !shown(call))
            .map(|(id, _)| format!("{id}: not planned: written through server {server}"))
            .collect();
        calls.retain(|(_, call)| shown(call));
        let wide: Vec<&str> = calls
            .iter()
            .filter(|(_, call)| call.for_every_repository())
            .map(|(id, _)| id.as_str())
            .collect();
        let every_repository = (!wide.is_empty()).then(|| {
            format!(
                "{}: the App's token is for every repository the App is installed on",
                wide.join(", ")
            )
        });
        let report = self
            .provider_state_report(
                run,
                tenant,
                acting,
                &state.name,
                state.version,
                &server,
                None,
                calls,
                true,
                None,
                None,
            )
            .await;
        // What any of them leaves out stands first. The card's text is cut at
        // its end, so a plan that is longer asks nobody.
        let most = crate::domain::tool_approval::SUMMARY_ARGUMENT_CHARS;
        let too_long = |said: &[String]| said.join(", ").chars().count() > most;
        let mut left_out = Vec::new();
        let mut plan = Vec::new();
        let mut objects = serde_json::Map::new();
        for resource in report["resources"].as_array().into_iter().flatten() {
            let text = |field: &str| resource[field].as_str().unwrap_or_default().to_string();
            let (id, status) = (text("id"), text("status"));
            let (diff, leaves_out) = (text("diff"), text(LEAVES_OUT));
            let rest = if leaves_out.is_empty() {
                diff.as_str()
            } else {
                left_out.push(format!("{id}: {leaves_out}"));
                let rest = diff.strip_prefix(leaves_out.as_str()).unwrap_or(&diff);
                rest.trim_start_matches("; ")
            };
            plan.push(format!("{id}: {status}: {rest}"));
            let found = match status.as_str() {
                "not_checked" => Value::Null,
                _ => resource.get("found").cloned().unwrap_or(json!("failed")),
            };
            objects.insert(id, found);
        }
        if too_long(&left_out) {
            return Err(format!(
                "this apply would leave out more of what the provider holds in {} objects than one card can show, so nobody was asked; declare those fields, or apply fewer objects at once",
                left_out.len()
            ));
        }
        left_out.extend(plan);
        left_out.extend(not_planned);
        left_out.extend(every_repository);
        if too_long(&left_out) {
            return Err(format!(
                "the plan of this apply is longer than the {most} characters one card shows, so nobody was asked and nothing was changed; apply fewer changes at once"
            ));
        }
        if let Some(map) = args.as_object_mut() {
            map.insert(SHOWN_PLAN.to_string(), json!(left_out));
            map.insert(APPROVED_OBJECTS.to_string(), Value::Object(objects));
            if let Some(app) = &acting.app {
                // The id as it is stored: a standing choice is kept under it.
                map.insert(NAMED_CONNECTION.to_string(), json!(app.id.0.to_string()));
                map.insert(SHOWN_APP.to_string(), json!(app.shown()));
                let calls = map.get(APPROVED_CALLS).and_then(Value::as_str);
                let covered = app.covering(calls.unwrap_or_default());
                map.insert(APPROVED_CALLS.to_string(), json!(covered));
            }
        }
        Ok(())
    }

    /// The card of a step that makes the version it applies, from its tree's
    /// file or by its `vars`: its hosts and its secrets, written into
    /// `shown`. The step's own arguments say which version that is.
    async fn show_state_it_makes(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        run: uuid::Uuid,
        args: &serde_json::Map<String, Value>,
        shown: &mut Value,
    ) -> Result<(), String> {
        let name = args.get("name").and_then(Value::as_str);
        let (Some(service), Some(name)) = (self.host_state_service.as_ref(), name) else {
            return Ok(());
        };
        let valid = |yaml: &str| {
            HostStateManifest::parse(yaml)
                .map_err(|p| format!("the host state is not valid: {}", p.join("; ")))
        };
        let (manifest, from) = if let Some(path) = args.get("path").and_then(Value::as_str) {
            let given = self
                .host_state_of_tree(tenant, run, name, path, args)
                .await?;
            (valid(&given.yaml)?, None)
        } else {
            let vars = match arg_json(args, "vars") {
                Some(vars) => {
                    string_vars(&vars).ok_or("`vars` must be a JSON object of strings")?
                }
                None => Default::default(),
            };
            let active = service.get(tenant, name).await.map_err(|e| e.to_string())?;
            let from = HostStatePin::of(&active);
            let manifest = match with_vars(&active.manifest_yaml, &vars)? {
                Some(yaml) => valid(&yaml)?,
                // Registered already: a check that is newer does not stop it.
                None => active.manifest,
            };
            (manifest, Some(from))
        };
        let card = service
            .apply_card(tenant, &manifest.spec)
            .await
            .map_err(|e| e.to_string())?;
        show_card(shown, card);
        if let Some(map) = shown.as_object_mut() {
            map.insert(APPROVED_FROM.to_string(), json!(from));
        }
        Ok(())
    }
}

fn text_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| invalid(format!("`{key}` is required.")))
}

impl ToolInvocationService {
    /// The host state service the `aegis.host_state.*` tools use, the one
    /// the `/v1/host-states` routes use (ADR-157 D2).
    pub fn with_host_state_service(mut self, service: Arc<HostStateService>) -> Self {
        self.host_state_service = Some(service);
        self
    }

    /// Where a secret a workflow's step on an edge names in its env is read
    /// (AEGIS ADR-162 D10, zaru ITEM-818).
    pub fn with_run_secrets(
        mut self,
        secrets: Arc<dyn crate::domain::workspace_secrets::RunSecrets>,
    ) -> Self {
        self.run_secrets = Some(secrets);
        self
    }

    pub fn with_provider_state_service(
        mut self,
        service: Arc<crate::application::provider_state_service::ProviderStateService>,
    ) -> Self {
        self.provider_state_service = Some(service);
        self
    }

    /// Run one `aegis.host_state.*` tool in the call's tenant. A plan or an
    /// apply is attested as the caller's, through this MCP call (D12).
    pub(super) async fn invoke_aegis_host_state_tool(
        &self,
        tool_name: &str,
        args: &mut Value,
        execution_id: crate::domain::execution::ExecutionId,
        caller_identity: Option<&UserIdentity>,
        scope: &TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let tenant = Self::enforce_tenant_arg(args, scope)?;
        let answer = self
            .host_state_answer(
                tool_name,
                args,
                execution_id,
                caller_identity,
                &tenant,
                scope,
            )
            .await;
        Ok(ToolInvocationResult::Direct(match answer {
            Ok(body) => body,
            Err(sentence) => json!({ "tool": tool_name, "error": sentence }),
        }))
    }

    /// Whether this call is one of a machine's that a manager of the team
    /// said yes to (ADR-164 W9). A machine's call of a tool that waits at
    /// the approval gate takes no standing allow: it is past the gate only
    /// once a person who is then a manager of the team answers its card,
    /// and the run of the call on their answer says so. A call the gate let
    /// through unattended raised no card, so it is not one.
    fn a_manager_answered_host_state_change(&self, tool_name: &str, scope: &TenantScope) -> bool {
        scope.workload.is_some()
            && scope.card_answered
            && self.tool_router.requires_approval(tool_name)
    }

    /// ADR-111 clause 8 (aegis-architecture ITEM-312): in a team's
    /// workspace only an active owner or admin changes its host states, or
    /// a machine of the team's on the yes of one of its managers. A call
    /// that names no one is refused.
    async fn may_change_host_states_in(
        &self,
        tool_name: &str,
        caller: Option<&UserIdentity>,
        tenant: &crate::domain::shared_kernel::TenantId,
        scope: &TenantScope,
    ) -> Result<(), String> {
        if !tenant.is_team() || self.a_manager_answered_host_state_change(tool_name, scope) {
            return Ok(());
        }
        self.held_to_managers(
            tenant,
            caller.map(|person| person.sub.as_str()),
            TEAM_HOST_STATE_CHANGE_REFUSED,
        )
        .await
        .map_err(str::to_string)
    }

    async fn host_state_answer(
        &self,
        tool_name: &str,
        args: &Value,
        execution_id: crate::domain::execution::ExecutionId,
        caller_identity: Option<&UserIdentity>,
        tenant: &crate::domain::shared_kernel::TenantId,
        scope: &TenantScope,
    ) -> Result<Value, String> {
        if tool_name == "aegis.host_state.validate" {
            let problems = HostStateService::validate(text_arg(args, "manifest_yaml")?);
            return Ok(json!({ "valid": problems.is_empty(), "problems": problems }));
        }
        if changes_host_states(tool_name) {
            self.may_change_host_states_in(tool_name, caller_identity, tenant, scope)
                .await?;
        }
        let service = self
            .host_state_service
            .as_ref()
            .ok_or_else(|| NO_HOST_STATES.to_string())?;
        let actor = caller_identity
            .map(|i| i.sub.clone())
            .unwrap_or_else(|| format!("execution:{execution_id}"));
        let err = refused_by::<HostStateError>;
        match tool_name {
            "aegis.host_state.create" => {
                let saved = service
                    .register(tenant, text_arg(args, "manifest_yaml")?, &actor)
                    .await
                    .map_err(err)?;
                Ok(json!({ "host_state": view(&saved) }))
            }
            "aegis.host_state.update" => {
                let name = text_arg(args, "name")?;
                let yaml = text_arg(args, "manifest_yaml")?;
                let manifest = HostStateManifest::parse(yaml)
                    .map_err(|p| refused_by(HostStateError::Invalid(p)))?;
                if manifest.metadata.name != name {
                    return Err(invalid(format!(
                        "the host state is not valid: metadata.name must be {name:?}"
                    )));
                }
                service.get(tenant, name).await.map_err(err)?;
                let saved = service.register(tenant, yaml, &actor).await.map_err(err)?;
                Ok(json!({ "host_state": view(&saved) }))
            }
            // The active version, or the stored one `version` names; with
            // `against`, also what changed from that version to the one
            // shown (zaru ITEM-2333).
            "aegis.host_state.get" => {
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
                let mut answer = json!({ "host_state": view(&shown), "versions": chosen.versions });
                if let Some(compared) = chosen.compared {
                    answer["compared"] = compared;
                }
                Ok(answer)
            }
            "aegis.host_state.list" => {
                let list = service.list(tenant).await.map_err(err)?;
                Ok(json!({ "host_states": list.iter().map(view).collect::<Vec<_>>() }))
            }
            "aegis.host_state.archive" => {
                let name = text_arg(args, "name")?;
                service.archive(tenant, name).await.map_err(err)?;
                Ok(json!({ "archived": name }))
            }
            "aegis.host_state.plan" | "aegis.host_state.apply" => {
                let principal = HostStatePrincipal::Attested {
                    principal: actor.clone(),
                    via: "seal_session",
                    reference: execution_id.to_string(),
                };
                let plan = tool_name == "aegis.host_state.plan";
                let detailed = wants_detail(args.get("verbosity"))?;
                let (pin, card) = if plan {
                    (None, None)
                } else {
                    (
                        approved_pin(args),
                        approved_hosts(args.get(APPROVED_HOSTS))?,
                    )
                };
                if pin.is_some() && card.is_none() {
                    return Err(refused(RefusalCause::Conflict, NO_HOSTS_KEPT.to_string()));
                }
                let run = service
                    .run_on(
                        tenant,
                        text_arg(args, "name")?,
                        plan,
                        &principal,
                        pin.as_ref(),
                        card.as_deref(),
                    )
                    .await
                    .map_err(apply_refusal)?;
                let mut run = service.told(tenant, run).await;
                if !detailed {
                    run = run.without_detail();
                }
                serde_json::to_value(run).map_err(|e| e.to_string())
            }
            other => Err(format!("unknown tool {other}")),
        }
    }
}

/// What a workflow's host action answers (ADR-157 D4): its result, whether
/// it did what it was asked, and a refusal sentence when it did not act.
#[derive(Debug, Clone, Default)]
pub struct HostActionAnswer {
    pub result: Value,
    pub ok: bool,
    pub sentence: Option<String>,
}

impl HostActionAnswer {
    pub(super) fn refused(sentence: impl Into<String>) -> Self {
        Self {
            result: Value::Null,
            ok: false,
            sentence: Some(sentence.into()),
        }
    }

    /// The answer as an approval request records its outcome.
    fn to_value(&self) -> Value {
        json!({ "result": self.result, "ok": self.ok, "sentence": self.sentence })
    }

    /// An answer read back from an approval request's recorded outcome.
    fn from_value(v: &Value) -> Self {
        Self {
            ok: v.get("ok").and_then(Value::as_bool).unwrap_or(false),
            sentence: v
                .get("sentence")
                .and_then(Value::as_str)
                .map(str::to_string),
            result: v.get("result").cloned().unwrap_or(Value::Null),
        }
    }
}

/// A workflow's own gated host action, as its stored call holds it.
struct ApprovedStep {
    action: &'static str,
    args: serde_json::Map<String, Value>,
    /// The run, as the hosts read who the action is for.
    principal: HostStatePrincipal,
    /// Why it may not run now, though it was approved.
    refused: Option<HostActionAnswer>,
}

/// The internal action by which a run reads its gated host action's
/// outcome (ADR-126 D4); a workflow never names it.
const HOST_ACTION_OUTCOME: &str = "host_action_outcome";

/// The internal action by which a run enters the deploy environment its
/// state names (Carbon Forge ADR-0217 D3.9); a workflow never names it.
const ENVIRONMENT_ENTER: &str = "environment_enter";

/// The internal actions by which a run's state takes room on a server before
/// it starts its containers, and gives it back when it has ended (AEGIS
/// ADR-152, Update `steps-by-size-2026-12-23`); a workflow never names them.
const STEP_ROOM_TAKE: &str = "step_room_take";
const STEP_ROOM_GIVE_BACK: &str = "step_room_give_back";

/// How long a run waits before it asks again while another of its states
/// raises its environment's review.
const CARD_RAISING_SECONDS: i64 = 5;

/// Where a run stands at its state's environment, as its worker reads it:
/// `ok` lets the state start; `approval_pending` names the review to wait
/// for and `wait_seconds` how long to wait, after which it asks again; a
/// sentence alone refuses the state.
fn environment_answer(
    step: crate::application::deploy_environment_service::EnvironmentStep,
) -> HostActionAnswer {
    use crate::application::deploy_environment_service::EnvironmentStep;
    let wait = |seconds: i64| HostActionAnswer {
        ok: false,
        result: json!({ "wait_seconds": seconds }),
        sentence: None,
    };
    match step {
        EnvironmentStep::NotNamed => HostActionAnswer {
            ok: true,
            ..Default::default()
        },
        EnvironmentStep::Entered {
            environment,
            reviewed_by,
        } => HostActionAnswer {
            ok: true,
            result: json!({ "environment": environment, "reviewed_by": reviewed_by }),
            sentence: None,
        },
        EnvironmentStep::AwaitingReview { approval_id } => awaiting_approval(
            &approval_id,
            crate::domain::tool_approval::ENVIRONMENT_ENTER_TOOL,
        ),
        EnvironmentStep::RaisingCard => wait(CARD_RAISING_SECONDS),
        EnvironmentStep::WaitUntil(at) => wait((at - chrono::Utc::now()).num_seconds().max(0) + 1),
        EnvironmentStep::Refused(sentence) => HostActionAnswer::refused(sentence),
    }
}

/// Why a daemon release step is refused in a team's workspace (ADR-111
/// clause 8).
const TEAM_DAEMON_RELEASE_REFUSED: &str =
    "In a team's workspace only a run of the team's owner or an admin can release an edge daemon.";

/// The changing host actions and the tool each waits at the approval gate
/// as, so a person's "always allow" for that tool lets their deploys run.
const HOST_ACTION_GATE_TOOLS: [(&str, &str); 3] = [
    ("host_state_apply", "aegis.host_state.apply"),
    ("edge_fleet_invoke", "aegis.edge.fleet.invoke"),
    (
        "edge_daemon_release",
        super::edge_spokes::DAEMON_RELEASE_TOOL,
    ),
];

/// Why a step applying a host state is refused in a team's workspace
/// (ADR-111 clause 8).
const TEAM_HOST_STATE_STEP_REFUSED: &str =
    "In a team's workspace only a run of the team's owner or an admin can apply a host state.";

/// Why a proposed run's step applying a host state is refused (Carbon Forge
/// ADR-0217 D2.4).
const PROPOSED_RUN_APPLIES_NO_HOST_STATE: &str =
    "This run is a proposed change, and a proposed run applies no host state: land it first.";

/// Why a step is refused that makes a version of a host state, or plans or
/// applies one that names a secret, in a run that carries a lane's code or
/// whose token does not say where its files come from (Carbon Forge ADR-0217,
/// Update of 2026-12-23, C1, C4).
const LANE_RUN_KEEPS_TO_SAVED_STATES: &str =
    "This run is not known to run landed files. Such a run makes no version of a host state, \
     and plans and applies none that names a secret: land the lane, then run it from the trunk \
     or a cut.";

/// Why a shadow run's step applying a host state is refused (Carbon Forge
/// ADR-0229 D1.3).
const SHADOW_RUN_APPLIES_NO_HOST_STATE: &str =
    "This run shadows its tree's old CI, and a shadow run applies no host state.";

/// Why an approved step whose run's record could not be read is not run.
const APPROVED_RUN_NOT_READ: &str =
    "nothing was changed: the run this approval is for could not be read; ask for it again";

fn host_action_gate_tool(action: &str) -> Option<&'static str> {
    HOST_ACTION_GATE_TOOLS
        .iter()
        .find(|(name, _)| *name == action)
        .map(|(_, tool)| *tool)
}

/// A gated host action waiting for its person: the approval the run waits
/// on, read again by [`HOST_ACTION_OUTCOME`].
fn awaiting_approval(approval_id: &str, tool: &str) -> HostActionAnswer {
    HostActionAnswer {
        ok: false,
        result: json!({ "approval_pending": { "approval_id": approval_id, "tool": tool } }),
        sentence: Some(format!(
            "{tool} waits for the run's person to answer approval {approval_id}"
        )),
    }
}

/// A team's `host-admin` step waiting for the team's owner or an admin.
fn awaiting_manager(approval_id: &str, tool: &str) -> HostActionAnswer {
    HostActionAnswer {
        sentence: Some(format!(
            "{tool} waits for the team's owner or an admin to answer approval {approval_id}"
        )),
        ..awaiting_approval(approval_id, tool)
    }
}

/// Why a team's `host-admin` step approved on a card that was its starter's
/// own to answer is not run.
const HOST_ADMIN_STEP_ASKS_A_MANAGER: &str =
    "The team's owner or an admin answers this step, and its card asked its starter; run it again.";

fn not_approved(status: crate::domain::tool_approval::ToolApprovalStatus) -> String {
    format!("approval request {}; nothing was changed", status.as_str())
}

/// A rendered argument: a template renders to a string, so a JSON-shaped
/// value (a target, a tool's args) is read back as JSON.
/// What a workflow's `tool_call` may not name: AEGIS's own tools, which a
/// workflow reaches through their own actions (host states, fleets,
/// repositories) under their own rules.
fn tool_call_target(tool: &str) -> Result<(&str, &str), String> {
    let Some((server, name)) = tool.split_once('.') else {
        return Err(format!(
            "`tool` {tool:?} must be <server>.<tool>, e.g. cloudflare.execute"
        ));
    };
    if server.is_empty() || name.is_empty() {
        return Err(format!("`tool` {tool:?} must be <server>.<tool>"));
    }
    if server == "aegis" || server == "host" || server == "cmd" || server == "fs" {
        return Err(format!(
            "`tool_call` reaches remote servers; {tool} is AEGIS's own: use its action (host_state_apply, edge_fleet_invoke, …)"
        ));
    }
    Ok((server, name))
}

pub(super) fn arg_json(args: &serde_json::Map<String, Value>, key: &str) -> Option<Value> {
    match args.get(key)? {
        Value::String(s) => serde_json::from_str(s)
            .ok()
            .or_else(|| Some(Value::String(s.clone()))),
        other => Some(other.clone()),
    }
}

/// The actions beside an apply whose card names the hosts its yes is for.
fn names_hosts_on_its_card(action: &str) -> bool {
    matches!(action, "edge_fleet_invoke" | "edge_daemon_release")
}

/// The security context a fleet step's command runs under on each host: the
/// one it names, else `host-admin`.
fn fleet_step_context(args: &serde_json::Map<String, Value>) -> &str {
    args.get("security_context")
        .and_then(Value::as_str)
        .unwrap_or(crate::domain::host_state::DEFAULT_HOST_CONTEXT)
}

/// Send each of `calls` once the one before it succeeded, and answer as the
/// last one sent did. A step is one call, except a checkout sent in parts
/// (zaru ITEM-818): one that fails ends it, and its answer says which.
async fn in_order<F, Fut>(calls: Vec<Value>, send: F) -> HostActionAnswer
where
    F: Fn(Value) -> Fut,
    Fut: std::future::Future<Output = HostActionAnswer>,
{
    let count = calls.len();
    let mut answer = HostActionAnswer::refused("the step sends nothing");
    for (i, call) in calls.into_iter().enumerate() {
        answer = send(call).await;
        if !answer.ok {
            if count > 1 {
                let failed = format!("part {} of {count} of the checkout failed", i + 1);
                answer.sentence = Some(match answer.sentence {
                    Some(why) => format!("{failed}: {why}"),
                    None => failed,
                });
            }
            break;
        }
    }
    answer
}

fn arg_u64(args: &serde_json::Map<String, Value>, key: &str, default: u64) -> u64 {
    match args.get(key) {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(default),
        _ => default,
    }
}

impl ToolInvocationService {
    /// Run one of a workflow's host actions (ADR-157 D4) in its run's
    /// tenant, attested as the run (D12).
    ///
    /// `state` is the run's state this step is, as the worker names it: a
    /// claim the approval gate checks against the run's manifest.
    pub async fn run_host_action(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        run: uuid::Uuid,
        state: Option<&str>,
        action: &str,
        args_json: &str,
    ) -> HostActionAnswer {
        // Before every refusal of a host action: taking room acts on no host.
        if action == STEP_ROOM_TAKE || action == STEP_ROOM_GIVE_BACK {
            return self.step_room(tenant, run, state, action, args_json).await;
        }
        let args: serde_json::Map<String, Value> = match serde_json::from_str(args_json) {
            Ok(Value::Object(m)) => m,
            _ => return HostActionAnswer::refused("the action's arguments are not a JSON object"),
        };
        if let Some(refused) = self
            .host_action_environment(tenant, run, state, action, &args)
            .await
        {
            return refused;
        }
        super::storage::RUN_STEP
            .scope(
                super::storage::RunStep {
                    state: state.map(str::to_string),
                    action: action.to_string(),
                    arg_keys: Some(args.keys().cloned().collect()),
                },
                self.host_action_of_step(tenant, run, action, args),
            )
            .await
    }

    /// Give states room on servers through `rooms` (AEGIS ADR-152, Update
    /// `steps-by-size-2026-12-23`).
    pub fn with_step_rooms(mut self, rooms: Arc<crate::application::step_room::StepRooms>) -> Self {
        self.step_rooms = Some(rooms);
        self
    }

    /// The answer of a [`STEP_ROOM_TAKE`] or [`STEP_ROOM_GIVE_BACK`]. `ok`
    /// lets the state start, on the member `node_id` names where one is
    /// named; `wait_seconds` says when to ask again, and the sentence what
    /// the state waits for; a sentence alone refuses the state.
    async fn step_room(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        run: uuid::Uuid,
        state: Option<&str>,
        action: &str,
        args_json: &str,
    ) -> HostActionAnswer {
        use crate::application::step_room::RoomAnswer;
        let ok = HostActionAnswer {
            ok: true,
            ..Default::default()
        };
        let Some(state) = state else {
            return HostActionAnswer::refused("a step takes room by its state's name");
        };
        // A node with no database places nothing: its steps run as they come.
        let Some(rooms) = self.step_rooms.as_ref() else {
            return ok;
        };
        if action == STEP_ROOM_GIVE_BACK {
            rooms.give_back(tenant, run, state).await;
            return ok;
        }
        let args: Value = serde_json::from_str(args_json).unwrap_or_default();
        let only = match args.get("only_node") {
            None => None,
            Some(named) => match named.as_str().map(uuid::Uuid::parse_str) {
                Some(Ok(id)) => Some(crate::domain::cluster::NodeId(id)),
                _ => return HostActionAnswer::refused("`only_node` is not a node's id"),
            },
        };
        match rooms.take(tenant, run, state, only).await {
            RoomAnswer::NotNeeded | RoomAnswer::Here => ok,
            RoomAnswer::On(node) => HostActionAnswer {
                result: json!({ "node_id": node.0 }),
                ..ok
            },
            RoomAnswer::Waits {
                ask_again,
                sentence,
            } => HostActionAnswer {
                ok: false,
                result: json!({ "wait_seconds": ask_again.as_secs() }),
                sentence: Some(sentence),
            },
            RoomAnswer::Refused(sentence) => HostActionAnswer::refused(sentence),
        }
    }

    /// Say in a run's status what it waits for, through `waiting` (DEC-117
    /// clause 16). Wired once at startup; a second call is ignored.
    pub fn set_waiting_runs(
        &self,
        waiting: Arc<crate::application::edge::run_placement::WaitingRuns>,
    ) {
        let _ = self.waiting_runs.set(waiting);
    }

    /// `{since, sentence}` while `run` waits for a runner that is off or
    /// busy, as a run's status answers it, else `None`.
    pub async fn waiting_for_runner(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        run: uuid::Uuid,
    ) -> Option<Value> {
        self.waiting_runs.get()?.of(tenant, run).await
    }

    /// The states of `run` that have no room on a server yet, as a run's
    /// status answers them. A state waits as a whole, so `step`, which names
    /// one of its containers, is null.
    pub async fn waiting_for_room(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        run: uuid::Uuid,
    ) -> Vec<Value> {
        let Some(rooms) = self.step_rooms.as_ref() else {
            return Vec::new();
        };
        rooms
            .waiting(tenant, run)
            .await
            .iter()
            .map(|waiting| {
                json!({
                    "state": waiting.state,
                    "step": null,
                    "memory_bytes": waiting.room.memory_bytes,
                    "cpu_millis": waiting.room.cpu_millis,
                    "since": waiting.since.to_rfc3339(),
                    "sentence": crate::domain::step_room::waiting_sentence(waiting),
                })
            })
            .collect()
    }

    /// Enter deploy environments through `gate` (Carbon Forge ADR-0217
    /// D3.9).
    pub fn with_environment_gate(
        mut self,
        gate: Arc<crate::application::deploy_environment_service::EnvironmentGate>,
    ) -> Self {
        self.environment_gate = Some(gate);
        self
    }

    /// The answer of a run's [`ENVIRONMENT_ENTER`], or the refusal of a host
    /// action whose state's environment the run has not entered (Carbon
    /// Forge ADR-0217 D3.9); `None` lets the action go on.
    async fn host_action_environment(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        run: uuid::Uuid,
        state: Option<&str>,
        action: &str,
        args: &serde_json::Map<String, Value>,
    ) -> Option<HostActionAnswer> {
        use crate::application::deploy_environment_service::StateEnvironments;
        if action == ENVIRONMENT_ENTER {
            let (Some(gate), Some(state)) = (self.environment_gate.as_ref(), state) else {
                return Some(HostActionAnswer::refused(
                    "this node has no deploy environments, so a state that names one is not run",
                ));
            };
            let run_ends_at = args
                .get("run_ends_at")
                .and_then(Value::as_str)
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                .map(|at| at.with_timezone(&chrono::Utc));
            return Some(environment_answer(
                gate.enter(tenant, run, state, run_ends_at).await,
            ));
        }
        // The outcome of a review is read before its run has entered.
        if action == HOST_ACTION_OUTCOME {
            return None;
        }
        let (gate, state) = (self.environment_gate.as_ref()?, state?);
        gate.admitted(tenant, run, state)
            .await
            .err()
            .map(HostActionAnswer::refused)
    }

    async fn host_action_of_step(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        run: uuid::Uuid,
        action: &str,
        args: serde_json::Map<String, Value>,
    ) -> HostActionAnswer {
        if action == "http_check" {
            // zaru ITEM-1690: only a step of the tenant's own run checks a
            // URL, and only a public one.
            if let Some(refused) = self.refuse_unknown_run(tenant, run).await {
                return refused;
            }
            return http_check(&args).await;
        }
        if action == "tool_call" {
            return self.tool_call(tenant, run, &args, StepGate::Asks).await;
        }
        if action == "provider_state_plan" || action == "provider_state_apply" {
            return self
                .provider_state_run(tenant, run, &args, action == "provider_state_plan")
                .await;
        }
        if action == "agent_create" {
            return self.agent_create_run(tenant, run, &args).await;
        }
        if action == "workflow_create" {
            return self.workflow_create_run(tenant, run, &args).await;
        }
        // A run waiting on its gated step reads the outcome on any node: a
        // create run's consent card needs no host states (aa ITEM-74).
        if self.host_state_service.is_none() && action != HOST_ACTION_OUTCOME {
            return HostActionAnswer::refused(NO_HOST_STATES);
        }
        // The run's person: who the run acts for, attested to the edges (D12)
        // and the one whose approval a changing action waits for.
        let execution = match self.workflow_execution_repo.as_ref() {
            Some(executions) => match executions
                .find_by_id_for_tenant(tenant, crate::domain::execution::ExecutionId(run))
                .await
            {
                Ok(Some(execution)) => execution,
                Ok(None) => return HostActionAnswer::refused(format!("no workflow run {run}")),
                Err(e) => return HostActionAnswer::refused(e.to_string()),
            },
            None => {
                return HostActionAnswer::refused("the workflow execution store is not configured")
            }
        };
        let person = execution.initiating_user_sub.clone().unwrap_or_default();
        let principal = HostStatePrincipal::Attested {
            principal: if person.is_empty() {
                format!("workflow_run:{run}")
            } else {
                person.clone()
            },
            via: "workflow_run",
            reference: run.to_string(),
        };
        // The run reads a gated step's outcome here while its person has
        // not answered (ADR-126 D2: the call answers at once).
        if action == HOST_ACTION_OUTCOME {
            return self.host_action_outcome(tenant, run, &person, &args).await;
        }
        if let Some(refused) = self
            .refuse_step_by_origin(tenant, action, &args, &execution)
            .await
        {
            return refused;
        }
        if let Some(refused) = self.refuse_team_release(tenant, action, &execution).await {
            return refused;
        }
        // ADR-157 D6, Placement: a step that would act on this node's own
        // host is refused before any person is asked; the worker places it
        // on another member.
        if let Some(refused) = self.host_action_placement(tenant, action, &args).await {
            return refused;
        }
        if let Some(refused) = self.refuse_team_apply(tenant, run, action, &person).await {
            return refused;
        }
        // A changing action waits at the approval gate as the tool it is,
        // so a person's "always allow" for it lets their deploys run alone.
        let Some(tool) = host_action_gate_tool(action) else {
            return self
                .host_action_now(tenant, run, action, &args, &principal, None)
                .await;
        };
        // A deploy's apply of its tree's file is compared with its hosts
        // first (AEGIS ADR-157): a person is asked only about a difference.
        let args = match self
            .compare_before_asking(tenant, &execution, action, args, &principal)
            .await
        {
            Compared::Answer(answer) => return answer,
            Compared::Ask(args) => args,
        };
        self.host_action_at_gate(tenant, &execution, &person, tool, action, &args, &principal)
            .await
    }

    /// The refusal of `action` when its run may not do it, by where the run's
    /// files come from; `None` when it may go on. A proposed run and a shadow
    /// run act on no host and plan and apply no host state. A run that carries
    /// a lane's code makes no version of a host state, by a file of its tree or
    /// by `vars`, and plans and applies none that names a secret or that cannot
    /// be read.
    async fn refuse_step_by_origin(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        action: &str,
        args: &serde_json::Map<String, Value>,
        execution: &crate::domain::workflow::WorkflowExecution,
    ) -> Option<HostActionAnswer> {
        use super::unlanded_runs::{step_refusal, Unlanded};
        let applies = action == "host_state_apply";
        if !applies {
            if let Some(refused) = step_refusal(execution, action) {
                return Some(HostActionAnswer::refused(refused));
            }
            if action != "host_state_plan" {
                return None;
            }
        }
        match Unlanded::of_run(execution)? {
            Unlanded::Proposed => {
                return Some(HostActionAnswer::refused(
                    PROPOSED_RUN_APPLIES_NO_HOST_STATE,
                ))
            }
            Unlanded::Shadow => {
                return Some(HostActionAnswer::refused(SHADOW_RUN_APPLIES_NO_HOST_STATE))
            }
            Unlanded::Lane => {}
        }
        let refused = Some(HostActionAnswer::refused(LANE_RUN_KEEPS_TO_SAVED_STATES));
        if applies && (args.contains_key("path") || args.contains_key("vars")) {
            return refused;
        }
        let name = args.get("name").and_then(Value::as_str)?;
        match self.host_state_service.as_ref()?.get(tenant, name).await {
            Ok(state) if state.manifest.spec.secrets.is_empty() => None,
            Ok(_) => refused,
            Err(e) => Some(HostActionAnswer::refused(apply_refusal(e))),
        }
    }

    /// ADR-111 clause 8: in a team's workspace a daemon release step is the
    /// owner's or an admin's, as the tool is, whichever person's run it is
    /// in. The refusal of any other person's, or `None` when it may go on. A
    /// workload's run has no person: its team's managers answer its card or
    /// registered its version to run unattended (ADR-164 W9).
    async fn refuse_team_release(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        action: &str,
        execution: &crate::domain::workflow::WorkflowExecution,
    ) -> Option<HostActionAnswer> {
        if action != "edge_daemon_release"
            || !tenant.is_team()
            || execution.workload_initiator.is_some()
        {
            return None;
        }
        self.held_to_managers(
            tenant,
            execution.initiating_user_sub.as_deref(),
            TEAM_DAEMON_RELEASE_REFUSED,
        )
        .await
        .err()
        .map(HostActionAnswer::refused)
    }

    /// The refusal of a step whose run is not `tenant`'s workflow run, or
    /// `None` when it is (zaru ITEM-1690).
    async fn refuse_unknown_run(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        run: uuid::Uuid,
    ) -> Option<HostActionAnswer> {
        let Some(executions) = self.workflow_execution_repo.as_ref() else {
            return Some(HostActionAnswer::refused(
                "the workflow execution store is not configured",
            ));
        };
        match executions
            .find_by_id_for_tenant(tenant, crate::domain::execution::ExecutionId(run))
            .await
        {
            Ok(Some(_)) => None,
            Ok(None) => Some(HostActionAnswer::refused(format!("no workflow run {run}"))),
            Err(e) => Some(HostActionAnswer::refused(e.to_string())),
        }
    }

    /// The refusal of a change to `tenant`'s host states by `person`
    /// (ADR-111 clause 8): in a team's workspace they are its active owner's
    /// or admins'. A call that names no one is refused. `None` when it may go
    /// on; a personal workspace is its own person's.
    pub(super) async fn refuse_team_host_state_change(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        person: Option<&str>,
    ) -> Option<&'static str> {
        self.held_to_managers(tenant, person, TEAM_HOST_STATE_CHANGE_REFUSED)
            .await
            .err()
    }

    /// Whether `pin` is the active version of the host state that `args`
    /// name, stored by a person who is an active owner or admin of the team
    /// `tenant`. What cannot be read is not, and neither is a version that no
    /// person stored.
    pub(super) async fn a_manager_stored_host_state(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        args: &Value,
        pin: Option<HostStatePin>,
    ) -> bool {
        let (Some(service), Some(name), Some(pin)) = (
            self.host_state_service.as_ref(),
            args.get("name").and_then(Value::as_str),
            pin,
        ) else {
            return false;
        };
        let Ok(state) = service.get(tenant, name).await else {
            return false;
        };
        if pin != HostStatePin::of(&state) {
            return false;
        }
        crate::application::registration_authority::authority_in(
            self.team_repo.as_deref(),
            self.membership_repo.as_deref(),
            &state.created_by,
            tenant,
        )
        .await
        .unwrap_or(false)
    }

    /// `run`, how the run's workflow version decides its step, held in a
    /// team's workspace to who stored the version of the host state the step
    /// applies, or the one a step with `vars` starts from, as its card
    /// `shown` carries it: the step goes on unattended for a version of an
    /// active owner's or admin's, and asks for any other. A step that names
    /// its tree's file applies no stored version and is decided as before.
    async fn step_held_to_who_stored_it(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        action: &str,
        args: &serde_json::Map<String, Value>,
        shown: &Value,
        run: crate::application::tool_approval_service::RunApproval,
    ) -> crate::application::tool_approval_service::RunApproval {
        use crate::domain::workflow::StepApproval;
        if action != "host_state_apply"
            || run.approval != StepApproval::Unattended
            || !tenant.is_team()
            || args.get("path").and_then(Value::as_str).is_some()
        {
            return run;
        }
        let pin = if args.contains_key("path") || args.contains_key("vars") {
            shown
                .get(APPROVED_FROM)
                .and_then(|from| serde_json::from_value::<HostStatePin>(from.clone()).ok())
        } else {
            approved_pin(shown)
        };
        if self.a_manager_stored_host_state(tenant, shown, pin).await {
            return run;
        }
        tracing::info!(
            tenant_id = %tenant.as_str(),
            workflow_id = %run.workflow_id,
            "An unattended host state apply asks: its version is not known to be an owner's or an admin's"
        );
        crate::application::tool_approval_service::RunApproval {
            approval: StepApproval::Ask,
            ..run
        }
    }

    /// ADR-111 clause 8: in a team's workspace a step applying a host state
    /// is the owner's or an admin's, as the tool is. The refusal of a run of
    /// anyone else's, or `None` when it may go on. A workload's run has no
    /// person: its team's managers answer its card or registered its version
    /// to run unattended (ADR-164 W9).
    async fn refuse_team_apply(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        run: uuid::Uuid,
        action: &str,
        person: &str,
    ) -> Option<HostActionAnswer> {
        if action != "host_state_apply" || !tenant.is_team() {
            return None;
        }
        let run = crate::domain::execution::ExecutionId(run);
        let refused = self
            .held_to_managers(tenant, Some(person), TEAM_HOST_STATE_STEP_REFUSED)
            .await
            .err()?;
        match self.workload_of_run(tenant, run).await {
            Ok(Some(_)) => None,
            Ok(None) => Some(HostActionAnswer::refused(refused)),
            Err(sentence) => Some(HostActionAnswer::refused(sentence)),
        }
    }

    /// A changing host action at the approval gate (ADR-126 D2): run at once
    /// when the tool is not gated or the person's standing choice allows it;
    /// refused when the tool is gated and the node has no approval store; refused on their standing denial; else
    /// stored as pending and answered at once with its approval id, which
    /// the run waits on by [`HOST_ACTION_OUTCOME`]. The run's wait for its
    /// person is the workflow's, never this call's.
    #[allow(clippy::too_many_arguments)]
    async fn host_action_at_gate(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        run: &crate::domain::workflow::WorkflowExecution,
        person: &str,
        tool: &str,
        action: &str,
        args: &serde_json::Map<String, Value>,
        principal: &HostStatePrincipal,
    ) -> HostActionAnswer {
        use crate::application::tool_approval_service::{GateOutcome, GatedCall};
        use crate::domain::tool_approval::ToolApprovalStatus;

        let execution = run.id;
        let managers = self
            .is_team_host_admin_step(tenant, execution, action, args)
            .await;
        let gated = managers || self.tool_router.requires_approval(tool);
        let outcome = match &self.tool_approval_service {
            Some(approvals) if gated => {
                let mut arguments = Value::Object(args.clone());
                super::unlanded_runs::say_lane_on_step_card(run, &mut arguments);
                // Its card names the context, given or not.
                if managers {
                    arguments["security_context"] = json!(fleet_step_context(args));
                }
                if action == "edge_fleet_invoke" {
                    let context = fleet_step_context(args);
                    if let Err(sentence) = self
                        .show_hosts_that_may_refuse(tenant, "tool", context, &mut arguments)
                        .await
                    {
                        return HostActionAnswer::refused(sentence);
                    }
                }
                if names_hosts_on_its_card(action) {
                    let tool_key = (action == "edge_fleet_invoke").then_some("tool");
                    if let Err(sentence) = self
                        .show_hosts_of_call(tenant, tool_key, &mut arguments)
                        .await
                    {
                        return HostActionAnswer::refused(sentence);
                    }
                }
                // A step that sets `vars` makes the version it applies, so its
                // card shows those instead of the version and the manifest;
                // one that names its tree's file carries that file's text and
                // the plan already.
                if action == "host_state_apply" {
                    let shown = if args.contains_key("path") || args.contains_key("vars") {
                        self.show_state_it_makes(tenant, execution.0, args, &mut arguments)
                            .await
                    } else {
                        self.show_state_to_apply(tool, tenant, &mut arguments).await
                    };
                    if let Err(sentence) = shown {
                        return HostActionAnswer::refused(sentence);
                    }
                }
                // The run's profile (AEGIS ADR-140 D9; Updates, 2026-12-13,
                // D-b revised item 1 (f)).
                let profile_id = match self.profile_of_run(tenant, execution).await {
                    Ok(profile_id) => profile_id,
                    Err(sentence) => return HostActionAnswer::refused(sentence),
                };
                // AEGIS ADR-164 P4: a step of a run a workload started follows
                // its manifest version; under `ask` its card goes to the
                // workspace's approvers (Update of 2026-12-16, item 3).
                let workload = match self.workload_of_run(tenant, execution).await {
                    Ok(workload) => workload,
                    Err(sentence) => return HostActionAnswer::refused(sentence),
                };
                let key_scopes = self.key_scopes_of_run(tenant, execution).await;
                match approvals
                    .gate(GatedCall {
                        key_scopes: key_scopes.as_deref(),
                        workload: workload.as_ref(),
                        tenant_id: tenant,
                        user_sub: Some(person).filter(|p| !p.is_empty()),
                        execution_id: execution,
                        agent_id: crate::domain::agent::AgentId(uuid::Uuid::nil()),
                        tool_name: tool,
                        arguments: &arguments,
                        security_context_name: if managers {
                            crate::domain::tool_approval::TEAM_HOST_ADMIN_STEP_CONTEXT
                        } else {
                            super::storage::LANDING_SECURITY_CONTEXT
                        },
                        conversation_id: None,
                        profile_id,
                        contexts: None,
                        contract: self.tool_router.approval_contract(tool),
                        profile_bounds: &[],
                        run_approval: Some(
                            self.step_held_to_who_stored_it(
                                tenant,
                                action,
                                args,
                                &arguments,
                                self.run_approval_of_step(tenant, execution, tool).await,
                            )
                            .await,
                        ),
                    })
                    .await
                {
                    Ok(outcome) => Some(outcome),
                    Err(e) => return HostActionAnswer::refused(e.to_string()),
                }
            }
            None if gated => {
                return HostActionAnswer::refused(
                    crate::application::tool_approval_service::no_approval_store(tool),
                )
            }
            _ => None,
        };
        match outcome {
            None => {
                self.host_action_now(tenant, execution.0, action, args, principal, None)
                    .await
            }
            // An apply may replace this node, and with it the worker's
            // request: a member runs it apart, and the run waits for its
            // outcome as for one a person approved.
            Some(GateOutcome::Proceed { approval_id }) if action == "host_state_apply" => {
                let Some(approvals) = &self.tool_approval_service else {
                    return HostActionAnswer::refused(
                        "the approval gate is not configured on this node",
                    );
                };
                match approvals.queue_run(approval_id).await {
                    Ok(()) => HostActionAnswer {
                        sentence: Some(format!(
                            "{tool} is allowed without a question and runs as {approval_id}"
                        )),
                        ..awaiting_approval(&approval_id.to_string(), tool)
                    },
                    Err(e) => HostActionAnswer::refused(e.to_string()),
                }
            }
            Some(GateOutcome::Proceed { approval_id }) => {
                let answer = self
                    .host_action_now(tenant, execution.0, action, args, principal, None)
                    .await;
                if let Some(approvals) = &self.tool_approval_service {
                    if let Err(e) = approvals
                        .record_outcome(approval_id, &Ok(answer.to_value()))
                        .await
                    {
                        tracing::warn!(approval_id = %approval_id, error = %e, "Failed to record the outcome of an auto-allowed host action");
                    }
                }
                answer
            }
            Some(GateOutcome::Denied { .. }) => {
                HostActionAnswer::refused(not_approved(ToolApprovalStatus::AutoDenied))
            }
            Some(GateOutcome::Pending { result }) => {
                match result.get("approval_id").and_then(Value::as_str) {
                    Some(approval_id) if managers => awaiting_manager(approval_id, tool),
                    Some(approval_id) => awaiting_approval(approval_id, tool),
                    None => HostActionAnswer::refused("the approval gate answered no approval id"),
                }
            }
        }
    }

    /// The outcome of the run's gated host action `approval_id` (ADR-126
    /// D4): still pending, running on its approval, its result once run, or
    /// the refusal of a denied or expired request. Only the run's own
    /// request, read as its person, is answered.
    async fn host_action_outcome(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        run: uuid::Uuid,
        person: &str,
        args: &serde_json::Map<String, Value>,
    ) -> HostActionAnswer {
        use crate::domain::tool_approval::{ToolApprovalId, ToolApprovalStatus};

        let Some(approvals) = self.tool_approval_service.as_ref() else {
            return HostActionAnswer::refused("the approval gate is not configured on this node");
        };
        let Some(approval_id) = args
            .get("approval_id")
            .and_then(Value::as_str)
            .and_then(|id| ToolApprovalId::from_string(id).ok())
        else {
            return HostActionAnswer::refused("`approval_id` is required");
        };
        let request = match approvals.get_for_user(approval_id, tenant, person).await {
            Ok(request) if request.execution_id.0 == run => request,
            Ok(_) => {
                return HostActionAnswer::refused(format!(
                    "approval {approval_id} is not this run's"
                ))
            }
            Err(e) => return HostActionAnswer::refused(e.to_string()),
        };
        // A create run's consent card ends the run CREATED or NOT_CREATED
        // (AEGIS DEC-54 C3, C4; aa ITEM-74).
        if request.tool_name == crate::domain::tool_approval::REGISTRATION_CONSENT_TOOL {
            return consent_card_outcome(&approval_id.to_string(), request);
        }
        match request.status {
            ToolApprovalStatus::Pending if request.is_team_host_admin_step() => {
                awaiting_manager(&approval_id.to_string(), &request.tool_name)
            }
            ToolApprovalStatus::Pending => {
                awaiting_approval(&approval_id.to_string(), &request.tool_name)
            }
            ToolApprovalStatus::ApprovedOnce
            | ToolApprovalStatus::ApprovedAlways
            | ToolApprovalStatus::AutoAllowed => match (request.result, request.error) {
                (Some(result), _) => HostActionAnswer::from_value(&result),
                (None, Some(error)) => HostActionAnswer::refused(error),
                (None, None) => HostActionAnswer {
                    ok: false,
                    result: json!({ "approval_running": {
                        "approval_id": approval_id.to_string(),
                        "tool": request.tool_name,
                    } }),
                    sentence: Some(format!(
                        "approval {approval_id} was answered; its call is running"
                    )),
                },
            },
            status => HostActionAnswer::refused(not_approved(status)),
        }
    }

    /// Whether the team's owner or an admin answers this step of a run
    /// (ADR-111 clause 8; aegis-architecture ITEM-303): a fleet step in a
    /// team's workspace under `host-admin`, or under any context but its
    /// starter's plan's, which their own fleet call carries: the plan they are
    /// on now, never the context the run is recorded under. What a context
    /// allows is written on each host and not known here, so a name of the
    /// team's own counts as `host-admin` does. A workload's run asks the same
    /// people already (ADR-164 W9). A run or a plan that cannot be read is
    /// asked of them.
    async fn is_team_host_admin_step(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        execution: crate::domain::execution::ExecutionId,
        action: &str,
        args: &serde_json::Map<String, Value>,
    ) -> bool {
        if !tenant.is_team() || action != "edge_fleet_invoke" {
            return false;
        }
        let found = match self.workflow_execution_repo.as_ref() {
            Some(runs) => runs
                .find_by_id_for_tenant(tenant, execution)
                .await
                .ok()
                .flatten(),
            None => None,
        };
        let Some(found) = found else {
            return true;
        };
        if found.workload_initiator.is_some() {
            return false;
        }
        let plan = match (&self.person_tiers, &found.initiating_user_sub) {
            (Some(tiers), Some(person)) => tiers.tier_of(person).await.ok(),
            _ => None,
        };
        plan.is_none_or(|plan| fleet_step_context(args) != plan.to_security_context_name())
    }

    /// ADR-157 D6, Placement: the refusal of a host-state apply or a fleet
    /// invoke that would act on this node's own host, as the worker reads
    /// it to place the step on another member; none for any other step. A
    /// fleet invoke that no member may run is refused outright, with what to
    /// write instead, so the worker does not send it from member to member.
    async fn host_action_placement(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        action: &str,
        args: &serde_json::Map<String, Value>,
    ) -> Option<HostActionAnswer> {
        use crate::application::host_state_service::FleetPlacement;

        let service = self.host_state_service.as_ref()?;
        let refusal = match action {
            "host_state_apply" => {
                let name = args.get("name").and_then(Value::as_str)?;
                let refused = service.check_apply_placement(tenant, name).await.err()?;
                refused.to_string()
            }
            "edge_fleet_invoke" => match self.fleet_step_placement(tenant, args).await {
                FleetPlacement::Here => return None,
                FleetPlacement::Elsewhere(sentence) => sentence,
                FleetPlacement::Nowhere(sentence) => {
                    return Some(HostActionAnswer::refused(sentence))
                }
            },
            _ => return None,
        };
        Some(HostActionAnswer {
            ok: false,
            result: json!({ "placement_refused": { "sentence": refusal } }),
            sentence: Some(refusal),
        })
    }

    /// ADR-157 D6, Placement: where the fleet step with `args` may run from.
    /// Here, when its target cannot be read: its run says so.
    async fn fleet_step_placement(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        args: &serde_json::Map<String, Value>,
    ) -> crate::application::host_state_service::FleetPlacement {
        let target =
            arg_json(args, "target").map(serde_json::from_value::<crate::domain::edge::EdgeTarget>);
        match (self.host_state_service.as_ref(), target) {
            (Some(service), Some(Ok(target))) => service.fleet_placement(tenant, &target).await,
            _ => crate::application::host_state_service::FleetPlacement::Here,
        }
    }

    /// Whether the approved call `request` is a workflow's own fleet step
    /// that this member may not run and a member on another host may
    /// (ADR-157 D6, Placement). A step that is refused now for another
    /// reason, or that no member may run, is answered here.
    pub(super) async fn approved_step_is_another_members(
        &self,
        request: &crate::domain::tool_approval::ToolApprovalRequest,
    ) -> bool {
        use crate::application::host_state_service::FleetPlacement;

        if host_action_gate_tool("edge_fleet_invoke") != Some(request.tool_name.as_str()) {
            return false;
        }
        let step = match self.approved_step(request).await {
            Ok(Some(step)) if step.refused.is_none() => step,
            _ => return false,
        };
        let placement = self
            .fleet_step_placement(&request.tenant_id, &step.args)
            .await;
        matches!(placement, FleetPlacement::Elsewhere(_))
    }

    /// A workflow's own gated host action, run on its person's approval
    /// (ADR-126 D4) as that run's step: its arguments as the run gave them
    /// (a deploy's `vars` included), attested as the run (ADR-157 D12), and
    /// under its placement (D6). None for any other stored call.
    pub(super) async fn workflow_host_action_on_approval(
        &self,
        request: &crate::domain::tool_approval::ToolApprovalRequest,
    ) -> Option<Result<Value, String>> {
        // Carbon Forge ADR-0217 D3.9: a reviewed run enters its environment
        // when it asks again; the answer itself runs nothing.
        if request.tool_name == crate::domain::tool_approval::ENVIRONMENT_ENTER_TOOL {
            return Some(Ok(HostActionAnswer {
                ok: true,
                result: json!({ "environment": request.arguments.get("environment") }),
                sentence: None,
            }
            .to_value()));
        }
        let step = match self.approved_step(request).await {
            Ok(step) => step?,
            // Whose step it is cannot be told, so it is not run.
            Err(e) => {
                tracing::warn!(error = %e, "the run of an approved step could not be read");
                let refused = HostActionAnswer::refused(APPROVED_RUN_NOT_READ);
                return Some(Ok(refused.to_value()));
            }
        };
        let answer = match step.refused {
            Some(refused) => refused,
            None => {
                self.host_action_now(
                    &request.tenant_id,
                    request.execution_id.0,
                    step.action,
                    &step.args,
                    &step.principal,
                    Some(request.id.0),
                )
                .await
            }
        };
        Some(Ok(answer.to_value()))
    }

    /// The workflow's own gated host action that `request` holds, and whether
    /// it may run now. None for any other stored call.
    async fn approved_step(
        &self,
        request: &crate::domain::tool_approval::ToolApprovalRequest,
    ) -> Result<Option<ApprovedStep>, crate::domain::repository::RepositoryError> {
        let action = HOST_ACTION_GATE_TOOLS
            .iter()
            .find(|(_, tool)| *tool == request.tool_name)
            .map(|(action, _)| *action);
        let (Some(action), Some(executions)) = (action, self.workflow_execution_repo.as_ref())
        else {
            return Ok(None);
        };
        let found = executions
            .find_by_id_for_tenant(&request.tenant_id, request.execution_id)
            .await?;
        let own = found
            .filter(|run| run.initiating_user_sub.as_deref() == Some(request.user_sub.as_str()));
        let (Some(execution), Some(args)) = (own, request.arguments.as_object()) else {
            return Ok(None);
        };
        Ok(Some(ApprovedStep {
            action,
            args: args.clone(),
            principal: HostStatePrincipal::Attested {
                principal: request.user_sub.clone(),
                via: "workflow_run",
                reference: request.execution_id.0.to_string(),
            },
            refused: self
                .refuse_approved_step(request, action, args, &execution)
                .await,
        }))
    }

    /// The refusal of a step that was approved and may not run now, or `None`
    /// when it may. A run that has ended runs no step. A role is the person's
    /// now, not when the step was stored.
    async fn refuse_approved_step(
        &self,
        request: &crate::domain::tool_approval::ToolApprovalRequest,
        action: &str,
        args: &serde_json::Map<String, Value>,
        execution: &crate::domain::workflow::WorkflowExecution,
    ) -> Option<HostActionAnswer> {
        if !goes_on(execution) {
            return Some(HostActionAnswer::refused(HOST_STEP_RUN_ENDED));
        }
        let (tenant, run) = (&request.tenant_id, request.execution_id);
        if !request.is_team_host_admin_step()
            && self
                .is_team_host_admin_step(tenant, run, action, args)
                .await
        {
            return Some(HostActionAnswer::refused(HOST_ADMIN_STEP_ASKS_A_MANAGER));
        }
        if let Some(refused) = self
            .refuse_step_by_origin(tenant, action, args, execution)
            .await
        {
            return Some(refused);
        }
        if let Some(refused) = self.refuse_team_release(tenant, action, execution).await {
            return Some(refused);
        }
        if action == "host_state_apply" && !args.contains_key(APPROVED_HOSTS) {
            return Some(HostActionAnswer::refused(NO_HOSTS_KEPT));
        }
        if names_hosts_on_its_card(action) && !args.contains_key(APPROVED_HOSTS) {
            return Some(HostActionAnswer::refused(NO_FLEET_HOSTS_KEPT));
        }
        self.refuse_team_apply(tenant, run.0, action, &request.user_sub)
            .await
    }

    /// The outcome of an approved call whose node was replaced: a workflow's
    /// own apply, from what each of its hosts recorded; the hosts with no
    /// record are applied now if the step may still run, and an apply that
    /// opened none starts now. Of any other call nothing is known. None when
    /// the records could not be read: it is asked again.
    pub(super) async fn take_up_host_apply(
        &self,
        request: &crate::domain::tool_approval::ToolApprovalRequest,
    ) -> Option<Result<Value, String>> {
        use crate::application::host_state_service::TakenUp;
        use crate::application::tool_approval_service::OUTCOME_NOT_KNOWN;

        let not_known = || Some(Err(OUTCOME_NOT_KNOWN.to_string()));
        let step = match self.approved_step(request).await {
            Ok(Some(step)) if step.action == "host_state_apply" => step,
            Ok(_) => return not_known(),
            Err(e) => {
                tracing::warn!(approval_id = %request.id, error = %e, "The run of a lost call could not be read");
                return None;
            }
        };
        let Some(service) = self.host_state_service.as_ref() else {
            return not_known();
        };
        let (tenant, run) = (&request.tenant_id, request.execution_id.0);
        let (card, refused) = match approved_hosts(step.args.get(APPROVED_HOSTS)) {
            Ok(card) => (card, step.refused),
            Err(sentence) => (None, Some(HostActionAnswer::refused(sentence))),
        };
        let why = refused
            .as_ref()
            .map(|refused| refused.sentence.clone().unwrap_or_default());
        let taken = service
            .take_up(tenant, &step.principal, request.id.0, card.as_deref(), why)
            .await;
        let answer = match taken {
            Ok(TakenUp::Run { run: told, stopped }) => {
                let mut told = service.told(tenant, *told).await;
                if !matches!(wants_detail(step.args.get("verbosity")), Ok(true)) {
                    told = told.without_detail();
                }
                let mut result = serde_json::to_value(&told).unwrap_or(Value::Null);
                result["taken_up"] = json!(true);
                let source = self
                    .source_of_apply(tenant, run, &step.args, told.version)
                    .await;
                if let Some(source) = source {
                    result["source"] = source;
                }
                match stopped {
                    Some(why) => HostActionAnswer {
                        ok: false,
                        result,
                        sentence: Some(told.summary.unwrap_or(why)),
                    },
                    None => host_state_answer(&told, result),
                }
            }
            Ok(TakenUp::NotStarted) => match refused {
                Some(refused) => refused,
                None => {
                    let approval = Some(request.id.0);
                    self.host_action_now(
                        tenant,
                        run,
                        step.action,
                        &step.args,
                        &step.principal,
                        approval,
                    )
                    .await
                }
            },
            Ok(TakenUp::NotKnown) => return not_known(),
            Err(e) => {
                tracing::warn!(approval_id = %request.id, error = %e, "A lost apply's records could not be read");
                return None;
            }
        };
        Some(Ok(answer.to_value()))
    }

    /// What the apply of `version` from a file of its run's tree records of
    /// that file ([`tree_source`]); whether that apply registered it is not
    /// known here. None for an apply that names no file, or once another
    /// version is active.
    async fn source_of_apply(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        run: uuid::Uuid,
        args: &serde_json::Map<String, Value>,
        version: i32,
    ) -> Option<Value> {
        let path = args.get("path").and_then(Value::as_str)?;
        let name = args.get("name").and_then(Value::as_str)?;
        let service = self.host_state_service.as_ref()?;
        let state = service.get(tenant, name).await.ok()?;
        if state.version != version {
            return None;
        }
        let given = self.host_state_of_tree(tenant, run, name, path, args).await;
        let cut = self.cut_of_run(tenant, run).await;
        let mut source = given.ok()?.source(cut, &HostStatePin::of(&state), false);
        source["registered"] = Value::Null;
        Some(source)
    }

    /// Run a host action of the run `run` at once: the gate, when it applies,
    /// has passed. `approval` is the approval it runs on, by which an apply's
    /// rows are found again if this node is replaced.
    async fn host_action_now(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        run: uuid::Uuid,
        action: &str,
        args: &serde_json::Map<String, Value>,
        principal: &HostStatePrincipal,
        approval: Option<uuid::Uuid>,
    ) -> HostActionAnswer {
        if self.host_state_service.is_none() {
            return HostActionAnswer::refused(NO_HOST_STATES);
        }
        // ADR-157 D6: checked again here, before `vars` set a version or a
        // secret is read. A fleet step run on its approval was left for
        // another member where the one that took the answer may not run it
        // (`approved_step_is_another_members`); one that no member may run
        // is refused here.
        if let Some(refused) = self.host_action_placement(tenant, action, args).await {
            return refused;
        }
        if action != "edge_fleet_invoke" {
            return self
                .placed_host_action(tenant, run, action, args, principal, approval)
                .await;
        }
        // AEGIS ADR-162 D10 (zaru ITEM-818): the values the step's env names
        // are read only now, past its approval, whose card and record keep
        // the references, and leave no trace in its answer.
        if let Some(refused) = self.refuse_undeclared_edge_env(tenant, run, args).await {
            return refused;
        }
        let mut args = args.clone();
        let store = self.run_secrets.as_ref();
        let secrets = match super::edge_step_secrets::fill(store, tenant, run, &mut args).await {
            Ok(secrets) => secrets,
            Err(sentence) => return HostActionAnswer::refused(sentence),
        };
        let answer = self
            .placed_host_action(tenant, run, action, &args, principal, approval)
            .await;
        super::edge_step_secrets::scrubbed(answer, &secrets)
    }

    /// The refusal of an edge step whose `env_additions` hold a secret that
    /// its run's manifest does not name there, or `None` when it may go on
    /// (aegis-architecture ITEM-584).
    pub(super) async fn refuse_undeclared_edge_env(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        run: uuid::Uuid,
        args: &serde_json::Map<String, Value>,
    ) -> Option<HostActionAnswer> {
        let step = arg_json(args, "args")?;
        let env = step.get("env_additions")?.as_object()?;
        let names_a_secret = |text: &str| crate::domain::workspace_secrets::openings(text) > 0;
        if !env.values().filter_map(Value::as_str).any(names_a_secret) {
            return None;
        }
        let found = match (
            self.workflow_execution_repo.as_ref(),
            self.workflow_repository.as_ref(),
        ) {
            (Some(runs), Some(workflows)) => {
                let run = crate::domain::execution::ExecutionId(run);
                match runs.find_by_id_for_tenant(tenant, run).await {
                    Ok(Some(found)) => workflows
                        .find_by_id_for_tenant(tenant, found.workflow_id)
                        .await
                        .ok()
                        .flatten(),
                    _ => None,
                }
            }
            _ => None,
        };
        let Some(workflow) = found else {
            return Some(HostActionAnswer::refused(
                "the manifest of the step's run could not be read, so its ((secret.…)) is not read",
            ));
        };
        let state = super::storage::RUN_STEP
            .try_with(|step| step.state.clone())
            .ok()
            .flatten();
        (!workflow.declares_edge_env(state.as_deref(), env)).then(|| {
            HostActionAnswer::refused(
                "the step's env_additions hold a ((secret.…)) that the workflow's manifest does not name there, and a run's input never names a secret: take the reference out of the input, write it in the manifest in the env_additions of the step that uses it, in full where the workflow has an agent, and register the workflow again",
            )
        })
    }

    /// Run a host action this node may run: its placement has been checked.
    async fn placed_host_action(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        run: uuid::Uuid,
        action: &str,
        args: &serde_json::Map<String, Value>,
        principal: &HostStatePrincipal,
        approval: Option<uuid::Uuid>,
    ) -> HostActionAnswer {
        let Some(service) = self.host_state_service.as_ref() else {
            return HostActionAnswer::refused(NO_HOST_STATES);
        };
        match action {
            "host_state_plan" | "host_state_apply" => {
                let Some(name) = args.get("name").and_then(Value::as_str) else {
                    return HostActionAnswer::refused("`name` is required");
                };
                // The version `vars` made, which is then the one applied.
                let mut made = None;
                if action == "host_state_apply" {
                    // ADR-157 Update `host-state-from-the-cut-2026-12-22`: a
                    // deploy applies exactly the HostState file its run's tree
                    // holds.
                    if let Some(path) = args.get("path").and_then(Value::as_str) {
                        return self
                            .host_state_apply_from_tree(
                                tenant, run, name, path, args, principal, approval,
                            )
                            .await;
                    }
                    if let Some(vars) = arg_json(args, "vars") {
                        let Some(vars) = string_vars(&vars) else {
                            return HostActionAnswer::refused(
                                "`vars` must be a JSON object of strings",
                            );
                        };
                        let HostStatePrincipal::Attested {
                            principal: actor, ..
                        } = principal;
                        let from = args.get(APPROVED_FROM).cloned().unwrap_or_default();
                        let from: Option<HostStatePin> = match serde_json::from_value(from) {
                            Ok(from) => from,
                            Err(e) => {
                                return HostActionAnswer::refused(format!(
                                    "the version this apply was approved from cannot be read: {e}"
                                ))
                            }
                        };
                        match service
                            .set_vars(tenant, name, vars, from.as_ref(), actor)
                            .await
                        {
                            Ok(state) => made = Some(HostStatePin::of(&state)),
                            Err(e) => return HostActionAnswer::refused(apply_refusal(e)),
                        }
                    }
                }
                let plan = action == "host_state_plan";
                let detailed = match wants_detail(args.get("verbosity")) {
                    Ok(detailed) => detailed,
                    Err(sentence) => return HostActionAnswer::refused(sentence),
                };
                let pin = if plan {
                    None
                } else {
                    made.or_else(|| approved_pin(&Value::Object(args.clone())))
                };
                let card = match approved_hosts(args.get(APPROVED_HOSTS)) {
                    Ok(card) => card.filter(|_| !plan),
                    Err(sentence) => return HostActionAnswer::refused(sentence),
                };
                let (pin, card) = (pin.as_ref(), card.as_deref());
                let ran = match approval.filter(|_| !plan) {
                    Some(approval) => {
                        service
                            .run_approved(tenant, name, principal, pin, card, approval)
                            .await
                    }
                    None => {
                        service
                            .run_on(tenant, name, plan, principal, pin, card)
                            .await
                    }
                };
                match ran {
                    Ok(r) => {
                        let mut r = service.told(tenant, r).await;
                        if !detailed {
                            r = r.without_detail();
                        }
                        host_state_answer(&r, serde_json::to_value(&r).unwrap_or(Value::Null))
                    }
                    Err(e) => HostActionAnswer::refused(apply_refusal(e)),
                }
            }
            "edge_fleet_invoke" => {
                let target: crate::domain::edge::EdgeTarget =
                    match arg_json(args, "target").map(serde_json::from_value) {
                        Some(Ok(t)) => t,
                        _ => return HostActionAnswer::refused(
                            "`target` must be an edge target: a node, a group, a selector or All",
                        ),
                    };
                let Some(tool) = args.get("tool").and_then(Value::as_str) else {
                    return HostActionAnswer::refused("`tool` is required");
                };
                let tool_args = arg_json(args, "args").unwrap_or_else(|| json!({}));
                // ADR-157 D4 (zaru ITEM-729 v14): a checkout's files are read
                // by the orchestrator from the run's verified tree, never by
                // the host and never from the step.
                let calls = if tool == crate::domain::run_tree::HOST_CHECKOUT_TOOL {
                    match self.run_tree_checkout(tenant, run, &tool_args).await {
                        Ok(parts) => parts,
                        Err(sentence) => return HostActionAnswer::refused(sentence),
                    }
                } else {
                    vec![tool_args]
                };
                let context = fleet_step_context(args);
                let mode = match args.get("mode").and_then(Value::as_str) {
                    Some("parallel") => crate::domain::edge_fleet::FleetMode::Parallel,
                    _ => crate::domain::edge_fleet::FleetMode::Sequential,
                };
                let card = match card_of(approval.is_some(), args.get(APPROVED_HOSTS)) {
                    Ok(card) => card,
                    Err(sentence) => return HostActionAnswer::refused(sentence),
                };
                let (target, card) = (&target, card.as_deref());
                in_order(calls, |tool_args| {
                    let mode = mode.clone();
                    async move {
                        match service
                            .invoke_fleet_on(
                                tenant, target, tool, tool_args, context, mode, principal, card,
                            )
                            .await
                        {
                            Ok(f) => HostActionAnswer {
                                ok: f.hosts.iter().all(|h| h.ok),
                                result: json!({
                                    "fleet_command_id": f.fleet_command_id.0.to_string(),
                                    "hosts": f.hosts,
                                    "skipped": f.skipped,
                                }),
                                sentence: None,
                            },
                            Err(e) => HostActionAnswer::refused(e.to_string()),
                        }
                    }
                })
                .await
            }
            "edge_daemon_release" => {
                let target: crate::domain::edge::EdgeTarget =
                    match arg_json(args, "target").map(serde_json::from_value) {
                        Some(Ok(t)) => t,
                        _ => return HostActionAnswer::refused(
                            "`target` must be an edge target: a node, a group, a selector or All",
                        ),
                    };
                let (Some(url), Some(sha256)) = (
                    args.get("url").and_then(Value::as_str),
                    args.get("sha256").and_then(Value::as_str),
                ) else {
                    return HostActionAnswer::refused("`url` and `sha256` are required");
                };
                let release = crate::domain::edge_spoke::DaemonRelease {
                    url: url.trim().to_string(),
                    sha256: sha256.trim().to_string(),
                };
                let card = match card_of(approval.is_some(), args.get(APPROVED_HOSTS)) {
                    Ok(card) => card,
                    Err(sentence) => return HostActionAnswer::refused(sentence),
                };
                match service
                    .release_daemons_on(tenant, &target, &release, principal, card.as_deref())
                    .await
                {
                    Ok(r) => HostActionAnswer {
                        ok: r.failed_hosts == 0,
                        result: serde_json::to_value(&r).unwrap_or(Value::Null),
                        sentence: None,
                    },
                    Err(e) => HostActionAnswer::refused(e.to_string()),
                }
            }
            other => HostActionAnswer::refused(format!("unknown host action {other}")),
        }
    }
}

impl ToolInvocationService {
    /// A deploy's apply of the HostState file `path` of its run's tree (AEGIS
    /// ADR-157 Update `host-state-from-the-cut-2026-12-22`): the file as the
    /// run's start verified it (H2), with the step's `vars` set, registered
    /// as `name`'s next version unless that version is already active, under
    /// `aegis.host_state.update`'s validation (H3), then exactly that version
    /// applied by its digest (H4). The answer records the run's cut, its
    /// tree, the file and the version applied (H5).
    #[allow(clippy::too_many_arguments)]
    async fn host_state_apply_from_tree(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        run: uuid::Uuid,
        name: &str,
        path: &str,
        args: &serde_json::Map<String, Value>,
        principal: &HostStatePrincipal,
        approval: Option<uuid::Uuid>,
    ) -> HostActionAnswer {
        let Some(service) = self.host_state_service.as_ref() else {
            return HostActionAnswer::refused(NO_HOST_STATES);
        };
        let card = match approved_hosts(args.get(APPROVED_HOSTS)) {
            Ok(card) => card,
            Err(sentence) => return HostActionAnswer::refused(sentence),
        };
        let detailed = match wants_detail(args.get("verbosity")) {
            Ok(detailed) => detailed,
            Err(sentence) => return HostActionAnswer::refused(sentence),
        };
        let given = match self.host_state_of_tree(tenant, run, name, path, args).await {
            Ok(given) => given,
            Err(sentence) => return HostActionAnswer::refused(sentence),
        };
        if let Err(sentence) = given.check_approved(args) {
            return HostActionAnswer::refused(sentence);
        }
        let HostStatePrincipal::Attested {
            principal: actor, ..
        } = principal;
        let (state, registered) = match service
            .register_unless_active(tenant, name, &given.yaml, actor)
            .await
        {
            Ok(saved) => saved,
            Err(e) => return HostActionAnswer::refused(e.to_string()),
        };
        let pin = HostStatePin::of(&state);
        let source = given.source(self.cut_of_run(tenant, run).await, &pin, registered);
        let (pin, card) = (Some(&pin), card.as_deref());
        let ran = match approval {
            Some(approval) => {
                service
                    .run_approved(tenant, name, principal, pin, card, approval)
                    .await
            }
            None => {
                service
                    .run_on(tenant, name, false, principal, pin, card)
                    .await
            }
        };
        match ran {
            Ok(r) => {
                let mut r = service.told(tenant, r).await;
                if !detailed {
                    r = r.without_detail();
                }
                let mut result = serde_json::to_value(&r).unwrap_or(Value::Null);
                if let Value::Object(fields) = &mut result {
                    fields.insert("source".to_string(), source);
                }
                host_state_answer(&r, result)
            }
            Err(e) => HostActionAnswer {
                ok: false,
                result: json!({ "source": source }),
                sentence: Some(e.to_string()),
            },
        }
    }

    /// The cut a Carbon pipeline's run was started on, as Carbon Forge signed
    /// it in the run's token; none for any other run, whatever its input says.
    pub(super) async fn cut_of_run(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        run: uuid::Uuid,
    ) -> Option<String> {
        let execution = self
            .workflow_execution_repo
            .as_ref()?
            .find_by_id_for_tenant(tenant, crate::domain::execution::ExecutionId(run))
            .await
            .ok()??;
        execution.signed_cut().map(str::to_string)
    }
}

/// `vars` as a step gives them: a JSON object of strings, else none.
pub(super) fn string_vars(vars: &Value) -> Option<std::collections::BTreeMap<String, String>> {
    vars.as_object()?
        .iter()
        .map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
        .collect()
}

/// What a deploy's apply records of the file it applied (AEGIS ADR-157
/// Update `host-state-from-the-cut-2026-12-22`, H5): the run's cut, its tree,
/// the file's path and SHA-256, and the version applied, by its digest.
/// `cut_known` is false when the run's token signed no cut.
pub(super) fn tree_source(
    tree: &crate::domain::run_tree::RunTree,
    cut: Option<String>,
    path: &str,
    file_sha256: &str,
    pin: &HostStatePin,
    registered: bool,
) -> Value {
    json!({
        "cut_known": cut.is_some(),
        "cut": cut,
        "tree": {
            "workspace": tree.workspace,
            "path": tree.path,
            "revision": tree.revision,
            "lane": tree.lane,
            "release": tree.release,
            "composition_hash": tree.composition_hash,
        },
        "path": path,
        "sha256": file_sha256,
        "version": pin.version,
        "manifest_sha256": pin.manifest_sha256,
        "registered": registered,
    })
}

/// Where an http_check may go (zaru ITEM-1690): an https URL whose host
/// resolves, once, to public addresses only, as a webhook's must (ADR-103
/// D2, ITEM-1473). Answers the URL, its host and the addresses the check is
/// pinned to, or the refusal.
async fn http_check_destination(
    url: &str,
) -> Result<(reqwest::Url, String, Vec<std::net::SocketAddr>), String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("`url` is not a URL: {e}"))?;
    if parsed.scheme() != "https" {
        return Err("`url` must be an https URL".to_string());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "`url` names no host".to_string())?
        .to_string();
    let port = parsed.port_or_known_default().unwrap_or(443);
    let lookup = host.trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((lookup, port))
        .await
        .map_err(|e| format!("{host} did not resolve: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("{host} resolved to no address"));
    }
    use crate::application::output_handler_service::webhook_ip_is_forbidden;
    if let Some(internal) = addrs.iter().find(|addr| webhook_ip_is_forbidden(addr.ip())) {
        return Err(format!(
            "{host} resolves to {}, an internal address (loopback, private, link-local or \
             reserved)",
            internal.ip()
        ));
    }
    Ok((parsed, host, addrs))
}

/// A rollout's health gate: `url` answering `expect_status`, tried
/// `attempts` times `interval_secs` apart. Only an https URL whose host
/// resolves to public addresses is checked, pinned to those addresses, and
/// no redirect is followed (zaru ITEM-1690).
async fn http_check(args: &serde_json::Map<String, Value>) -> HostActionAnswer {
    let Some(url) = args.get("url").and_then(Value::as_str) else {
        return HostActionAnswer::refused("`url` is required");
    };
    let (target, host, addrs) = match http_check_destination(url).await {
        Ok(destination) => destination,
        Err(sentence) => return HostActionAnswer::refused(sentence),
    };
    let expect = arg_u64(args, "expect_status", 200) as u16;
    let attempts = arg_u64(args, "attempts", 10).clamp(1, 60);
    let interval = std::time::Duration::from_secs(arg_u64(args, "interval_secs", 6).clamp(1, 60));
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(&host, &addrs)
        .build()
    {
        Ok(c) => c,
        Err(e) => return HostActionAnswer::refused(e.to_string()),
    };
    let mut last = None;
    for attempt in 1..=attempts {
        let status = client
            .get(target.clone())
            .send()
            .await
            .map(|r| r.status().as_u16())
            .ok();
        last = status;
        if status == Some(expect) {
            return HostActionAnswer {
                ok: true,
                result: json!({ "url": url, "status": expect, "attempts": attempt }),
                sentence: None,
            };
        }
        if attempt < attempts {
            tokio::time::sleep(interval).await;
        }
    }
    HostActionAnswer {
        ok: false,
        result: json!({ "url": url, "status": last, "attempts": attempts, "expected": expect }),
        sentence: Some(format!(
            "{url} did not answer {expect} after {attempts} attempts"
        )),
    }
}

/// The connections the steps of `execution` reach remote servers with: those
/// its `contexts` chose, and none for a proposed or a shadow run (Carbon Forge
/// ADR-0217 D2.4, ADR-0229 D1.3). Its record keeps them, because the run's tree
/// is read through the one chosen for Carbon Forge.
fn contexts_of_steps(
    execution: &crate::domain::workflow::WorkflowExecution,
) -> crate::domain::execution::ExecutionContexts {
    use crate::domain::execution::{ExecutionContexts, CONTEXTS_INPUT_KEY};
    use crate::domain::proposed_run::HeldRun;
    if HeldRun::of(&execution.input, execution.workload_initiator.as_ref()).is_some() {
        return ExecutionContexts::default();
    }
    ExecutionContexts::from_value(execution.input.get(CONTEXTS_INPUT_KEY))
}

/// The most a resource's `diff` holds in a provider state's report: a failure
/// repeats what the server answered, which may be megabytes.
const MAX_DIFF_CHARS: usize = 2000;

/// `diff` within [`MAX_DIFF_CHARS`]; a longer one ends by saying how much of
/// it is not shown.
fn cut_diff(diff: String) -> String {
    let length = diff.chars().count();
    if length <= MAX_DIFF_CHARS {
        return diff;
    }
    let said = |hidden: usize| format!("… cut here: {hidden} more characters are not shown");
    let room = MAX_DIFF_CHARS - said(length).chars().count();
    let shown: String = diff.chars().take(room).collect();
    shown + &said(length - room)
}

/// The one write that takes a read object to what is declared.
pub(super) struct ProviderWrite {
    pub(super) tool: String,
    pub(super) args: Value,
    /// What the report says of it, made and only planned.
    pub(super) did: String,
    pub(super) would: String,
}

/// What `converge` writes over `have`, or the `(status, diff)` of a resource
/// that is written nothing.
pub(super) fn write_of(
    converge: &ToolConverge,
    have: Option<&Value>,
) -> Result<ProviderWrite, (String, String)> {
    let (tool, args, did, would) = match converge.decide(have) {
        ToolStep::InPlace => return Err(("ok".into(), "in place".into())),
        ToolStep::AbsentAlready => return Err(("ok".into(), "absent".into())),
        ToolStep::Refused(sentence) => return Err(("failed".into(), sentence)),
        ToolStep::Create(args) => (
            converge.create.clone().unwrap_or_default(),
            args,
            "created".to_string(),
            "would create".to_string(),
        ),
        ToolStep::Update { args, fields } => (
            converge.update.clone().unwrap_or_default(),
            args,
            format!("set {}", fields.join(", ")),
            format!("would set {}", fields.join(", ")),
        ),
        ToolStep::Delete(args) => (
            converge.delete.clone().unwrap_or_default(),
            args,
            "deleted".to_string(),
            "would delete".to_string(),
        ),
    };
    Ok(ProviderWrite {
        tool,
        args,
        did,
        would,
    })
}

/// One provider object's report, from `cloudflare.execute`'s answer: the
/// generated code returns `{status, diff}`, which the gateway hands back as
/// the value itself or as MCP text content holding it.
fn provider_report(answer: &Value) -> (String, String) {
    match provider_answer(answer) {
        Some(v) => (
            v.get("status")
                .and_then(Value::as_str)
                .unwrap_or("failed")
                .to_string(),
            v.get("diff")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        ),
        None => ("failed".into(), format!("the provider answered {answer}")),
    }
}

/// The value the generated code returned, wherever `answer` holds it.
fn provider_answer(answer: &Value) -> Option<Value> {
    if answer.get("status").is_some() {
        Some(answer.clone())
    } else {
        answer
            .get("content")
            .and_then(Value::as_array)
            .and_then(|c| c.iter().find_map(|x| x.get("text").and_then(Value::as_str)))
            .and_then(|t| serde_json::from_str::<Value>(t).ok())
    }
}

/// A provider state as a workflow run's step plans or applies it.
struct RunsProviderState {
    state: crate::domain::provider_state::ProviderState,
    execution: crate::domain::workflow::WorkflowExecution,
    person: String,
    acting: GatewayActing,
    own: Option<crate::domain::provider_registration::ProviderRegistration>,
    server: String,
    calls: Vec<(String, ProviderCall)>,
}

impl ToolInvocationService {
    /// The state `name` with its calls, for a step of `run`: as the run's
    /// person, with the connections the run's `contexts` chose and the App's
    /// connection the step itself `named`. An apply is held to the person's
    /// role as it is now, before its card and after it, and either step to the
    /// run's profiles, which list the tool of its name. After its card, the run
    /// must not have ended, and its profiles must hold the connections it chose.
    /// A proposed or a shadow run plans and applies none.
    async fn provider_state_of_run(
        &self,
        tenant: &TenantId,
        run: uuid::Uuid,
        name: &str,
        named: Option<&str>,
        check: bool,
        gate: StepGate,
    ) -> Result<RunsProviderState, String> {
        let service = self
            .provider_state_service
            .as_ref()
            .ok_or("provider states need the orchestrator's database")?;
        let state = service.get(tenant, name).await.map_err(|e| e.to_string())?;
        let execution = self
            .workflow_execution_repo
            .as_ref()
            .ok_or("the workflow execution store is not configured")?
            .find_by_id_for_tenant(tenant, crate::domain::execution::ExecutionId(run))
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no workflow run {run}"))?;
        let tool = match check {
            true => "aegis.provider_state.plan",
            false => "aegis.provider_state.apply",
        };
        if let Some(refused) = super::unlanded_runs::step_refusal(&execution, tool) {
            return Err(refused);
        }
        if let Some(refused) = self.step_tool_refusal(tenant, &execution, tool).await {
            return Err(refused);
        }
        if gate == StepGate::Approved && !goes_on(&execution) {
            return Err(STEP_RUN_ENDED.to_string());
        }
        let person = execution.initiating_user_sub.clone().unwrap_or_default();
        // A step's apply is held as the tool is (DEC-159 c3). A workload's
        // run has no person: its team's managers answer its card or
        // registered its version to run unattended (ADR-164 W9).
        if !check && execution.workload_initiator.is_none() {
            if let Some(refused) = self.refuse_team_state_change(tenant, Some(&person)).await {
                return Err(refused.to_string());
            }
        }
        let mut acting = Self::run_acting(
            Some(person.as_str()),
            Some(execution.workflow_id.as_uuid()),
            self.remote_tool_former_names
                .execution_contexts(contexts_of_steps(&execution)),
        );
        if gate == StepGate::Approved {
            acting.contexts = self
                .contexts_still_held(tenant, &execution, &acting.contexts)
                .await?;
        }
        acting.app = self
            .named_app(tenant, acting.user_id.as_deref(), &state, named)
            .await?;
        let own = self
            .own_registration(tenant, &state)
            .await
            .map_err(|e| e.to_string())?;
        let for_person = acting.user_id.as_deref();
        let (server, calls) = match &own {
            Some(_) => {
                service
                    .calls_on_own_server(tenant, &state, for_person, check)
                    .await
            }
            None => service.calls(tenant, &state, for_person, check).await,
        }
        .map_err(|e| e.to_string())?;
        Ok(RunsProviderState {
            state,
            execution,
            person,
            acting,
            own,
            server,
            calls,
        })
    }

    /// A workflow's own `provider_state_apply`, run on its person's approval as
    /// that run's step. None for any other stored call, an agent's apply
    /// inside a workflow included.
    pub(super) async fn workflow_provider_state_on_approval(
        &self,
        request: &crate::domain::tool_approval::ToolApprovalRequest,
    ) -> Option<Result<Value, String>> {
        if request.tool_name != "aegis.provider_state.apply" {
            return None;
        }
        match self.is_a_steps_apply(request).await {
            Ok(true) => Some(self.approved_provider_state_of_run(request).await),
            Ok(false) => None,
            Err(e) => Some(Err(e)),
        }
    }

    /// Whether the apply `request` is a workflow run's own step, not an
    /// agent's call: its execution is a run of its person.
    pub(super) async fn is_a_steps_apply(
        &self,
        request: &crate::domain::tool_approval::ToolApprovalRequest,
    ) -> Result<bool, String> {
        let Some(runs) = self.workflow_execution_repo.as_ref() else {
            return Ok(false);
        };
        let run = runs
            .find_by_id_for_tenant(&request.tenant_id, request.execution_id)
            .await
            .map_err(|e| e.to_string())?;
        let person = Some(request.user_sub.as_str());
        Ok(run.is_some_and(|run| run.initiating_user_sub.as_deref() == person))
    }

    /// Whom the step of the answered card `request` acts for now, or why it may
    /// not go on.
    pub(super) async fn acting_of_step(
        &self,
        request: &crate::domain::tool_approval::ToolApprovalRequest,
    ) -> Result<GatewayActing, String> {
        let args = &request.arguments;
        let (tenant, run) = (&request.tenant_id, request.execution_id.0);
        let (name, named) = (text_arg(args, "name")?, named_in(args));
        let this = self
            .provider_state_of_run(tenant, run, name, named, false, StepGate::Approved)
            .await?;
        Ok(this.acting)
    }

    async fn approved_provider_state_of_run(
        &self,
        request: &crate::domain::tool_approval::ToolApprovalRequest,
    ) -> Result<Value, String> {
        let args = &request.arguments;
        let (tenant, run) = (&request.tenant_id, request.execution_id.0);
        let (name, named) = (text_arg(args, "name")?, named_in(args));
        let this = self
            .provider_state_of_run(tenant, run, name, named, false, StepGate::Approved)
            .await?;
        if approved_pin(args).is_none() || moved_since_card(args, &this.state) {
            return Err(
                crate::application::tools::builtin_calendar::CHANGED_SINCE_APPROVED.to_string(),
            );
        }
        let app = this.acting.app.as_ref();
        let approved = approved_objects(args, &this.server, &this.calls, app)?;
        let detailed = wants_detail(args.get("verbosity"))?;
        let mut result = self
            .provider_state_in_turn(
                run,
                tenant,
                &this.acting,
                &this.state.name,
                this.state.version,
                &this.server,
                this.own.as_ref(),
                this.calls,
                false,
                approved,
                Some(args),
            )
            .await;
        if !detailed {
            crate::application::host_state_service::without_detail(&mut result);
        }
        Ok(result)
    }

    /// Plan or apply a registered provider state (AEGIS ADR-157 D11): each
    /// resource's kind is resolved through the provider registration the
    /// state names, on that registration's server, as the run's person and
    /// with the binding the run's `contexts` chose for that server. A `code`
    /// kind is one call of the server's code tool with generated code; a
    /// `tools` kind is read, then converged with the kind's own tools. A
    /// plan only reads. An apply waits at the approval gate once, for the
    /// whole state, then writes each resource's difference and stops at the
    /// first that fails.
    async fn provider_state_run(
        &self,
        tenant: &TenantId,
        run: uuid::Uuid,
        args: &serde_json::Map<String, Value>,
        check: bool,
    ) -> HostActionAnswer {
        let Some(name) = args.get("name").and_then(Value::as_str) else {
            return HostActionAnswer::refused("`name` is required");
        };
        let named = args
            .get(NAMED_CONNECTION)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|named| !named.is_empty());
        let detailed = match wants_detail(args.get("verbosity")) {
            Ok(detailed) => detailed,
            Err(sentence) => return HostActionAnswer::refused(sentence),
        };
        let RunsProviderState {
            state,
            execution,
            person,
            acting,
            own,
            server,
            calls,
        } = match self
            .provider_state_of_run(tenant, run, name, named, check, StepGate::Asks)
            .await
        {
            Ok(found) => found,
            Err(sentence) => return HostActionAnswer::refused(sentence),
        };
        let version = state.version;
        let mut card =
            json!({ "name": name, "version": version, "manifest_yaml": state.manifest_yaml });
        super::unlanded_runs::say_lane_on_step_card(&execution, &mut card);
        if detailed {
            card["verbosity"] = json!("detailed");
        }
        if !check {
            if calls.iter().any(|(_, call)| call.on_api()) {
                card[APPROVED_CALLS] = json!(calls_sha256(&server, &calls));
            }
            if let Some(named) = named {
                card[NAMED_CONNECTION] = json!(named);
            }
            let shown = self
                .show_plan_to_apply(tenant, run, &acting, &mut card)
                .await;
            if let Err(sentence) = shown {
                return HostActionAnswer::refused(sentence);
            }
        }
        let approved = card.get(APPROVED_OBJECTS).cloned();
        let shown = card.clone();
        let go = || async {
            Ok(self
                .provider_state_in_turn(
                    run,
                    tenant,
                    &acting,
                    name,
                    version,
                    &server,
                    own.as_ref(),
                    calls,
                    check,
                    approved.as_ref(),
                    Some(&shown),
                )
                .await)
        };
        let outcome = if check {
            go().await.map(super::storage::GatedLanding::Landed)
        } else {
            self.land_at_gate(
                tenant,
                crate::domain::execution::ExecutionId(run),
                &person,
                "aegis.provider_state.apply",
                card,
                go,
            )
            .await
            .map_err(|e| SealSessionError::InternalError(e.to_string()))
        };
        match outcome {
            Ok(super::storage::GatedLanding::Landed(mut result)) => {
                if !detailed {
                    crate::application::host_state_service::without_detail(&mut result);
                }
                HostActionAnswer {
                    ok: result.get("failed").and_then(Value::as_u64) == Some(0),
                    sentence: None,
                    result,
                }
            }
            Ok(super::storage::GatedLanding::NotApproved(sentence)) => HostActionAnswer::refused(
                sentence.replace("nothing was landed", "nothing was changed"),
            ),
            Err(e) => HostActionAnswer::refused(e.to_string()),
        }
    }
}

impl ToolInvocationService {
    /// Run a provider state's calls on its registration's `server`, as
    /// `acting`, in order: a `code` kind through the server's code tool, a
    /// `tools` kind read and then converged. A plan only reads; an apply
    /// stops at the first resource that fails. The workflow actions and the
    /// `aegis.provider_state.plan` and `apply` tools share it. `own` is the
    /// registration when `server` is an own MCP server: each read then needs
    /// its person's standing yes (AEGIS DEC-137 c10), and an apply that may
    /// not look has failed. `approved` is what the plan on an apply's card
    /// found of each resource of a stored API, none without a card. `on_card`
    /// is the own server that card named: no call goes to another.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn provider_state_report(
        &self,
        execution: uuid::Uuid,
        tenant: &TenantId,
        acting: &GatewayActing,
        name: &str,
        version: i32,
        server: &str,
        own: Option<&crate::domain::provider_registration::ProviderRegistration>,
        calls: Vec<(String, ProviderCall)>,
        check: bool,
        approved: Option<&Value>,
        on_card: Option<&crate::domain::provider_read_confirmation::OwnServer>,
    ) -> Value {
        let service = self.provider_state_service.as_ref().filter(|_| !check);
        if let Some((service, person)) = service.zip(acting.user_id.as_deref()) {
            let recorded = service
                .record_apply(tenant, person, name, version, server, &calls)
                .await;
            if let Err(e) = recorded {
                return json!({
                    "name": name, "version": version, "check": check,
                    "changed": 0, "failed": 1, "resources": [],
                    "error": format!("nothing was changed: the apply could not be recorded: {e}"),
                });
            }
        }
        let mut results = Vec::new();
        let (mut changed, mut failed, mut not_checked) = (0usize, 0usize, 0usize);
        for (id, call) in calls {
            let started = std::time::Instant::now();
            let mut seen = Found::default();
            let mut found = None;
            let mut leaves_out = None;
            let (status, diff) = match call {
                ProviderCall::Execute { tool, args } => match self
                    .call_provider_tool(execution, tenant, acting, server, &tool, args, on_card)
                    .await
                {
                    Ok(answer) => {
                        seen = self.found_by_code(tenant, &answer);
                        provider_report(&answer)
                    }
                    Err(e) => ("failed".to_string(), e.to_string()),
                },
                ProviderCall::Converge(mut converge) if converge.api.is_some() => {
                    match converge.api.take() {
                        Some(api) => {
                            // One its card does not speak of is not approved.
                            let approved = approved
                                .map(|all| all.get(&id).cloned().unwrap_or(json!("not planned")));
                            let outcome = self
                                .api_converge(
                                    execution,
                                    tenant,
                                    acting,
                                    converge,
                                    &api,
                                    check,
                                    approved.as_ref(),
                                )
                                .await;
                            match outcome {
                                Ok(outcome) => {
                                    found = Some(outcome.found);
                                    leaves_out = outcome.leaves_out;
                                    (outcome.status.to_string(), outcome.diff)
                                }
                                Err(why) => ("failed".to_string(), why),
                            }
                        }
                        None => ("failed".to_string(), "its kind names no api".to_string()),
                    }
                }
                ProviderCall::Converge(converge) => {
                    let confirmed = match own {
                        Some(own) => self
                            .own_read(tenant, acting, own, &converge.read)
                            .await
                            .and_then(|now| super::provider_applies::same_server(on_card, now)),
                        None => Ok(None),
                    };
                    match confirmed {
                        Err(sentence) => ("not_checked".to_string(), sentence),
                        Ok(confirmed) => {
                            self.provider_converge(
                                execution,
                                tenant,
                                acting,
                                server,
                                &converge,
                                confirmed.as_ref(),
                                check,
                                &mut seen,
                            )
                            .await
                        }
                    }
                }
                ProviderCall::NotChecked(sentence) => ("not_checked".to_string(), sentence),
            };
            match status.as_str() {
                "changed" => changed += 1,
                "not_checked" => {
                    not_checked += 1;
                    if !check {
                        failed += 1;
                    }
                }
                "ok" => {}
                _ => failed += 1,
            }
            // A provider may repeat what it was sent.
            let diff = match self.provider_state_service.as_ref() {
                Some(service) => service.hide(tenant, diff),
                None => diff,
            };
            let took_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let mut result = json!({
                "id": id, "status": status, "diff": cut_diff(diff),
                "equal": seen.equal, "took_ms": took_ms,
            });
            if status != "ok" && !seen.changes.is_empty() {
                result["changes"] = json!(seen.changes);
            }
            if let Some(found) = found {
                result["found"] = found;
            }
            if let Some(leaves_out) = leaves_out {
                result[LEAVES_OUT] = json!(leaves_out);
            }
            results.push(result);
            if failed > 0 && !check {
                break;
            }
        }
        let mut report = json!({
            "name": name, "version": version, "check": check,
            "changed": changed, "failed": failed, "resources": results,
        });
        if not_checked > 0 {
            report["not_checked"] = json!(not_checked);
        }
        if let Some(app) = &acting.app {
            report[NAMED_CONNECTION] = json!({ "id": app.id.0, "label": app.label });
        }
        report
    }
}

impl ToolInvocationService {
    /// What a `code` kind's `answer` found, as a report of `tenant`'s run may
    /// hold it. Each value is hidden while it is whole: one that is cut is not
    /// known again.
    fn found_by_code(&self, tenant: &TenantId, answer: &Value) -> Found {
        let Some(mut answer) = provider_answer(answer) else {
            return Found::default();
        };
        if let Some(service) = self.provider_state_service.as_ref() {
            let fields = answer.get_mut("differs").and_then(Value::as_array_mut);
            for field in fields.into_iter().flatten() {
                for side in ["from", "to"] {
                    if let Some(Value::String(text)) = field.get_mut(side) {
                        *text = service.hide(tenant, std::mem::take(text));
                    }
                }
            }
        }
        Found::answered(&answer)
    }

    /// One `tools` resource of a provider state: read it by its identity,
    /// then (applying) create, update or delete only its difference. A read
    /// that fails is a failure, never "absent". `confirmed` is the own server
    /// the read's yes was compared with; a change goes to the same one. `seen`
    /// takes what the read said of each declared field.
    #[allow(clippy::too_many_arguments)]
    async fn provider_converge(
        &self,
        run: uuid::Uuid,
        tenant: &TenantId,
        acting: &GatewayActing,
        server: &str,
        converge: &ToolConverge,
        confirmed: Option<&crate::domain::provider_read_confirmation::OwnServer>,
        check: bool,
        seen: &mut Found,
    ) -> (String, String) {
        let read = match self
            .call_provider_tool(
                run,
                tenant,
                acting,
                server,
                &converge.read,
                converge.identity.clone(),
                confirmed,
            )
            .await
        {
            Ok(answer) => converge.read_answer(&answer),
            Err(e) => Err(e.to_string()),
        };
        let have = match read {
            Ok(have) => have,
            Err(e) => return ("failed".into(), e),
        };
        *seen = converge.found(have.as_ref());
        let ProviderWrite {
            tool,
            args,
            did,
            would,
        } = match write_of(converge, have.as_ref()) {
            Ok(write) => write,
            Err(done) => return done,
        };
        if check {
            return ("changed".into(), would);
        }
        match self
            .call_provider_tool(run, tenant, acting, server, &tool, args, confirmed)
            .await
        {
            Ok(answer) if answer.get("isError").and_then(Value::as_bool) == Some(true) => (
                "failed".into(),
                format!(
                    "{tool} failed: {}",
                    answer.get("content").cloned().unwrap_or(answer)
                ),
            ),
            Ok(_) => ("changed".into(), did),
            Err(e) => ("failed".into(), e.to_string()),
        }
    }
}

/// Where a run's own step stands at the approval gate.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StepGate {
    /// The step comes from the run: a gated tool waits for its person.
    Asks,
    /// Its person approved the step's stored card.
    Approved,
}

/// Why an approved card that does not say it is a workflow step's is not run.
const STEP_CARD_NOT_MARKED: &str = "nothing was called: this approval does not say that it is \
     for a workflow's step, because its card was made before cards said so; run the step again";

/// Why an approved step is not run when its person has no such run.
const STEP_RUN_NOT_FOUND: &str = "nothing was called: the run this approval is for was not found";

/// Why an approved step of a run that has ended is not run.
const STEP_RUN_ENDED: &str = "nothing was called: the run this step is part of has ended";

/// Why an approved host action of a run that has ended is not run. It is also
/// said of the hosts left of an apply that had begun, so it does not say that
/// nothing was done.
const HOST_STEP_RUN_ENDED: &str =
    "the run this step is part of has ended, so nothing more of the step is run";

/// Whether `run` has not ended.
fn goes_on(run: &crate::domain::workflow::WorkflowExecution) -> bool {
    use crate::domain::execution::ExecutionStatus;
    matches!(
        run.status,
        ExecutionStatus::Pending | ExecutionStatus::Running
    )
}

impl ToolInvocationService {
    /// A workflow's own `tool_call`, run on its person's approval as that
    /// run's step ([`Self::tool_call`]). `None` for any other stored call, an
    /// agent's call of the same tool inside a workflow included.
    pub(super) async fn workflow_tool_call_on_approval(
        &self,
        request: &crate::domain::tool_approval::ToolApprovalRequest,
    ) -> Option<Result<Value, String>> {
        if !request.is_workflow_tool_call() {
            // The platform calls a remote server's tool at the gate for a
            // step alone, so such a card is an older step's, whether its run
            // is still there or not.
            let an_older_steps = request.agent_id.0.is_nil()
                && request.security_context_name == super::storage::LANDING_SECURITY_CONTEXT
                && tool_call_target(&request.tool_name).is_ok();
            return an_older_steps.then(|| Err(STEP_CARD_NOT_MARKED.to_string()));
        }
        let found = match self.workflow_execution_repo.as_ref() {
            Some(runs) => {
                runs.find_by_id_for_tenant(&request.tenant_id, request.execution_id)
                    .await
            }
            None => Ok(None),
        };
        match found {
            Ok(Some(run))
                if run.initiating_user_sub.as_deref() == Some(request.user_sub.as_str()) => {}
            Ok(_) => return Some(Err(STEP_RUN_NOT_FOUND.to_string())),
            Err(e) => {
                tracing::warn!(error = %e, "the run of an approved step could not be read");
                return Some(Err(APPROVED_RUN_NOT_READ.to_string()));
            }
        }
        let Some(step) = request.arguments.as_object() else {
            return Some(Err(STEP_CARD_NOT_MARKED.to_string()));
        };
        let (tenant, run) = (&request.tenant_id, request.execution_id.0);
        let answer = self.tool_call(tenant, run, step, StepGate::Approved).await;
        Some(if answer.ok {
            Ok(answer.result)
        } else {
            Err(answer.sentence.unwrap_or_default())
        })
    }

    /// Whom the profiles of `execution` are read as: its person, and for a
    /// workload's run, which has none, the owner of its profile `primary`, as
    /// its start reads them (AEGIS ADR-164 W6).
    async fn reader_of_profiles(
        &self,
        tenant: &TenantId,
        execution: &crate::domain::workflow::WorkflowExecution,
        primary: uuid::Uuid,
    ) -> Option<String> {
        match (&execution.workload_initiator, self.run_profiles.as_ref()) {
            (Some(_), Some(profiles)) => profiles.owner_of(tenant, primary).await,
            _ => execution.initiating_user_sub.clone(),
        }
    }

    /// Why `execution`'s own step may not call `tool`, or `None` when it may:
    /// every profile of the run, its own and those bounding it, lists the tool,
    /// read as the step runs (AEGIS ADR-140 D7; Updates, 2026-12-13). A run on
    /// no profile is bounded by none. Asked before the approval gate, so that no
    /// person is asked for a call that may not be made, and again after their
    /// answer.
    async fn step_tool_refusal(
        &self,
        tenant: &TenantId,
        execution: &crate::domain::workflow::WorkflowExecution,
        tool: &str,
    ) -> Option<String> {
        let chain = match crate::domain::execution::ProfileChain::from_input(&execution.input) {
            Ok(chain) => chain,
            Err(sentence) => return Some(sentence.to_string()),
        };
        let person = self
            .reader_of_profiles(tenant, execution, chain.primary()?)
            .await;
        let contexts = self
            .remote_tool_former_names
            .execution_contexts(contexts_of_steps(execution));
        self.step_profile_refusal(
            tenant,
            person.as_deref(),
            &chain,
            tool,
            execution.id,
            &contexts,
        )
        .await
    }

    /// `contexts`, the choices of `execution`, without the connections that a
    /// profile of the run, its own or one bounding it, does not hold now
    /// (AEGIS ADR-140 D6; Updates, 2026-12-13); as they are for a run on no
    /// profile. `Err` says why they could not be read.
    async fn contexts_still_held(
        &self,
        tenant: &TenantId,
        execution: &crate::domain::workflow::WorkflowExecution,
        contexts: &crate::domain::execution::ExecutionContexts,
    ) -> Result<crate::domain::execution::ExecutionContexts, String> {
        let chain = crate::domain::execution::ProfileChain::from_input(&execution.input)?;
        let Some(primary) = chain.primary() else {
            return Ok(contexts.clone());
        };
        let person = self.reader_of_profiles(tenant, execution, primary).await;
        let held = self
            .chain_contexts(tenant, person.as_deref(), &chain)
            .await
            .map_err(|e| e.to_string())?;
        Ok(contexts.narrowed_by(&held))
    }

    /// The connections the workflow run `run` chose, from its record; `None`
    /// when there is no such run.
    pub(super) async fn contexts_of_run(
        &self,
        tenant: &TenantId,
        run: crate::domain::execution::ExecutionId,
    ) -> Result<Option<crate::domain::execution::ExecutionContexts>, SealSessionError> {
        let Some(runs) = self.workflow_execution_repo.as_ref() else {
            return Ok(None);
        };
        let found = runs
            .find_by_id_for_tenant(tenant, run)
            .await
            .map_err(|e| SealSessionError::InternalError(e.to_string()))?;
        Ok(found.map(|run| {
            self.remote_tool_former_names.execution_contexts(
                crate::domain::execution::ExecutionContexts::from_value(
                    run.input.get(crate::domain::execution::CONTEXTS_INPUT_KEY),
                ),
            )
        }))
    }
}

impl ToolInvocationService {
    /// A workflow's `tool_call` (AEGIS ADR-157 D11): `tool` on its remote
    /// server, with `args`, as the run's person and with the binding the
    /// run's own `contexts` chose for that server, so a server the run chose
    /// nothing for is reached with none of the person's credentials. Carbon
    /// Forge, the run's tree server, is called with the run's execution
    /// token as every run's Carbon Forge call is; a proposed or a shadow run
    /// calls no other server. Every profile of the run lists the tool
    /// ([`Self::step_tool_refusal`]). A tool the configuration
    /// gates waits at the approval gate as the run's person, or runs at once
    /// where the run's registered manifest declares it `unattended`; a
    /// person's standing "always allow" is not asked for a run's step (AEGIS
    /// ADR-164, Update of 2026-12-16, item 3). Approved, the step comes here
    /// again with its stored arguments, so it is held to its run's record in
    /// the same way, and to the run's profiles, their tools and their
    /// connections, as they are then. A run that has ended calls nothing.
    async fn tool_call(
        &self,
        tenant: &TenantId,
        run: uuid::Uuid,
        args: &serde_json::Map<String, Value>,
        gate: StepGate,
    ) -> HostActionAnswer {
        let Some(tool) = args.get("tool").and_then(Value::as_str) else {
            return HostActionAnswer::refused("`tool` is required");
        };
        let (server, name) = match tool_call_target(tool) {
            Ok(target) => target,
            Err(sentence) => return HostActionAnswer::refused(sentence),
        };
        let call_args = match arg_json(args, "args") {
            None => json!({}),
            Some(Value::Object(o)) => Value::Object(o),
            Some(_) => return HostActionAnswer::refused("`args` must be a JSON object"),
        };
        let Some(executions) = self.workflow_execution_repo.as_ref() else {
            return HostActionAnswer::refused("the workflow execution store is not configured");
        };
        let execution = match executions
            .find_by_id_for_tenant(tenant, crate::domain::execution::ExecutionId(run))
            .await
        {
            Ok(Some(execution)) => execution,
            Ok(None) => return HostActionAnswer::refused(format!("no workflow run {run}")),
            Err(e) => return HostActionAnswer::refused(e.to_string()),
        };
        // aa ITEM-417: the step is held to the scopes the run carries.
        if let Some(held) = execution.key_scopes.as_deref() {
            if let Err(sentence) = crate::domain::api_scope::ApiScope::run_may_call(held, tool) {
                return HostActionAnswer::refused(sentence);
            }
        }
        let person = execution.initiating_user_sub.clone().unwrap_or_default();
        let contexts = self
            .remote_tool_former_names
            .execution_contexts(contexts_of_steps(&execution));
        let acting = Self::run_acting(
            Some(person.as_str()),
            Some(execution.workflow_id.as_uuid()),
            contexts,
        );
        let tree_server = self.run_tree_server() == Some(server);
        if !tree_server {
            if let Some(refused) = super::unlanded_runs::connection_refusal(&execution, tool) {
                return HostActionAnswer::refused(refused);
            }
        }
        if let Some(refused) = self.step_tool_refusal(tenant, &execution, tool).await {
            return HostActionAnswer::refused(refused);
        }
        let mut acting = acting;
        if gate == StepGate::Approved {
            if !goes_on(&execution) {
                return HostActionAnswer::refused(STEP_RUN_ENDED);
            }
            // The tree server takes the run's token, never a connection.
            if !tree_server && acting.contexts.is_filled(server) {
                acting.contexts = match self
                    .contexts_still_held(tenant, &execution, &acting.contexts)
                    .await
                {
                    Ok(contexts) => contexts,
                    Err(sentence) => return HostActionAnswer::refused(sentence),
                };
            }
        }
        let call = || async {
            if tree_server {
                self.invoke_remote_tool_for_run(
                    run,
                    tenant,
                    &acting,
                    server,
                    name,
                    call_args.clone(),
                )
                .await
            } else {
                self.invoke_remote_tool_with_binding_for_run(
                    run,
                    tenant,
                    &acting,
                    server,
                    name,
                    call_args.clone(),
                )
                .await
            }
        };
        if gate == StepGate::Approved {
            return match call().await {
                Ok(result) => HostActionAnswer {
                    ok: true,
                    result,
                    sentence: None,
                },
                Err(e) => HostActionAnswer::refused(e.to_string()),
            };
        }
        let gated = self
            .land_at_gate_as(
                crate::domain::tool_approval::WORKFLOW_TOOL_CALL_CONTEXT,
                tenant,
                crate::domain::execution::ExecutionId(run),
                &person,
                tool,
                json!({ "tool": tool, "args": call_args }),
                call,
            )
            .await;
        match gated {
            Ok(super::storage::GatedLanding::Landed(result)) => HostActionAnswer {
                ok: true,
                result,
                sentence: None,
            },
            Ok(super::storage::GatedLanding::NotApproved(sentence)) => {
                HostActionAnswer::refused(sentence)
            }
            Err(e) => HostActionAnswer::refused(e.to_string()),
        }
    }
}

impl ToolInvocationService {
    /// A run's `workflow_create`, the step of the run `aegis.workflow.create`
    /// starts: `request`, the tool's arguments as one JSON object, checked,
    /// judged as part of the run and registered in the run's tenant when its
    /// judges pass it. A manifest not registered fails the step with the
    /// reason.
    async fn workflow_create_run(
        &self,
        tenant: &TenantId,
        run: uuid::Uuid,
        args: &serde_json::Map<String, Value>,
    ) -> HostActionAnswer {
        if let Err(refused) = self.the_platforms_create_run(tenant, run).await {
            return refused;
        }
        let Some(request) = arg_json(args, "request") else {
            return HostActionAnswer::refused("`request` is required");
        };
        let request = match super::workflows::WorkflowCreateRequest::from_args(&request) {
            Ok(request) => request,
            Err(e) => return HostActionAnswer::refused(e.to_string()),
        };
        // The run's person, whom a consent card asks: from the run's own
        // record, never from the request it carries.
        let (person, key_scopes) = match self.workflow_execution_repo.as_ref() {
            Some(executions) => match executions
                .find_by_id_for_tenant(tenant, crate::domain::execution::ExecutionId(run))
                .await
            {
                Ok(Some(execution)) => (execution.initiating_user_sub, execution.key_scopes),
                Ok(None) => return HostActionAnswer::refused(format!("no workflow run {run}")),
                Err(e) => return HostActionAnswer::refused(e.to_string()),
            },
            None => {
                return HostActionAnswer::refused("the workflow execution store is not configured")
            }
        };
        // aa ITEM-417: the step is held to the scopes the run carries, and a
        // generate run's workflow is stored only as a new one.
        let only_new = match crate::domain::api_scope::ApiScope::stores_only_new(
            key_scopes.as_deref(),
            "aegis.workflow.create",
            &[crate::domain::api_scope::STORES_GENERATED_WORKFLOW],
        ) {
            Ok(only_new) => only_new,
            Err(sentence) => return HostActionAnswer::refused(sentence),
        };
        match self
            .judge_and_register_workflow(tenant, run, person.as_deref(), &request, only_new)
            .await
        {
            Ok(answer) => workflow_create_answer(answer),
            Err(e) => HostActionAnswer::refused(e.to_string()),
        }
    }
}

impl ToolInvocationService {
    /// `run` is a run in `tenant` of the platform's
    /// [`WORKFLOW_CREATE_WORKFLOW_NAME`](super::workflows::WORKFLOW_CREATE_WORKFLOW_NAME),
    /// the run `aegis.workflow.create` starts once its caller passed the
    /// tool's admission and its checks. Any other run, a tenant's own
    /// workflow of that name among them, may not register a workflow by it,
    /// and neither may one that a proposed or a shadow run started.
    async fn the_platforms_create_run(
        &self,
        tenant: &TenantId,
        run: uuid::Uuid,
    ) -> Result<(), HostActionAnswer> {
        let name = super::workflows::WORKFLOW_CREATE_WORKFLOW_NAME;
        let Some(executions) = self.workflow_execution_repo.as_ref() else {
            return Err(HostActionAnswer::refused(
                "the workflow execution store is not configured",
            ));
        };
        let execution = match executions
            .find_by_id_for_tenant(tenant, crate::domain::execution::ExecutionId(run))
            .await
        {
            Ok(Some(execution)) => execution,
            Ok(None) => return Err(HostActionAnswer::refused(format!("no workflow run {run}"))),
            Err(e) => return Err(HostActionAnswer::refused(e.to_string())),
        };
        if let Some(refused) = super::unlanded_runs::step_refusal(&execution, "workflow_create") {
            return Err(HostActionAnswer::refused(refused));
        }
        let Some(workflows) = self.workflow_repository.as_ref() else {
            return Err(HostActionAnswer::refused(
                "the workflow registry is not configured",
            ));
        };
        match workflows
            .find_by_id_for_tenant(&TenantId::system(), execution.workflow_id)
            .await
        {
            Ok(Some(workflow)) if workflow.metadata.name == name => Ok(()),
            Ok(_) => Err(HostActionAnswer::refused(format!(
                "workflow_create runs only as the step of the platform's {name}, the run aegis.workflow.create starts; call aegis.workflow.create to create a workflow"
            ))),
            Err(e) => Err(HostActionAnswer::refused(e.to_string())),
        }
    }
}

/// `aegis.workflow.create`'s answer as the step's: done when it registered
/// the workflow, waiting when it raised its consent card, else failed with
/// the reason it gives.
fn workflow_create_answer(answer: Value) -> HostActionAnswer {
    if answer.get("deployed").and_then(Value::as_bool) == Some(true) {
        return HostActionAnswer {
            ok: true,
            result: answer,
            sentence: None,
        };
    }
    // A raised consent card is not the step done (AEGIS DEC-54 C3, C4; aa
    // ITEM-74): the run waits on the card by `host_action_outcome`, durably,
    // and ends CREATED once the person's approval registered the manifest,
    // or NOT_CREATED when they deny it or it expires.
    if answer.get("status").and_then(Value::as_str) == Some("approval_pending") {
        if let Some(approval_id) = answer
            .get("approval_id")
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            let tool = crate::domain::tool_approval::REGISTRATION_CONSENT_TOOL;
            let mut result = answer;
            result["approval_pending"] = json!({ "approval_id": approval_id, "tool": tool });
            return HostActionAnswer {
                ok: false,
                result,
                sentence: Some(format!(
                    "{tool} waits for the run's person to answer approval {approval_id}"
                )),
            };
        }
    }
    let text = |value: &Value| value.as_str().map(str::to_string);
    let semantic = &answer["semantic_validation"];
    let sentence = text(&answer["error"])
        .or_else(|| text(&answer["deterministic_validation"]["error"]))
        .or_else(|| {
            // Judges that could not produce a verdict are not a verdict
            // (zaru ITEM-757): the reason says so, with their error.
            text(&semantic["error"]).map(|error| {
                if semantic["judged"] == Value::Bool(false) {
                    format!("its judges could not produce a verdict: {error}")
                } else {
                    error
                }
            })
        })
        .or_else(|| {
            semantic.get("score").map(|score| {
                let verdict = format!(
                    "its judges scored it {score} with confidence {}, below min_score {} or min_confidence {}",
                    semantic["confidence"],
                    semantic["thresholds"]["min_score"],
                    semantic["thresholds"]["min_confidence"],
                );
                // Each judge's own reason, and the execution that gave it:
                // a score alone tells nobody what to change.
                let reasons = semantic["judges"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(judge_reason);
                std::iter::once(verdict).chain(reasons).collect::<Vec<_>>().join("; ")
            })
        })
        .or_else(|| {
            answer["errors"].as_array().map(|errors| {
                errors
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("; ")
            })
        })
        .filter(|sentence| !sentence.is_empty())
        .unwrap_or_else(|| "the workflow was not registered".to_string());
    HostActionAnswer {
        ok: false,
        result: answer,
        sentence: Some(format!("not created: {sentence}")),
    }
}

/// The most characters of one judge's reasoning a refusal's sentence carries:
/// the bound a dispatch's sentence has. A person reads the sentence on a
/// card; the whole reasoning stays in the answer's
/// `semantic_validation.judges`.
const JUDGE_REASONING_CHARS: usize = crate::application::goal_service::DISPATCH_SENTENCE_CHARS;

/// `reasoning` within [`JUDGE_REASONING_CHARS`], saying how much was cut and
/// where the whole of it is.
fn bounded_reasoning(reasoning: &str) -> String {
    let length = reasoning.chars().count();
    if length <= JUDGE_REASONING_CHARS {
        return reasoning.to_string();
    }
    let kept: String = reasoning.chars().take(JUDGE_REASONING_CHARS).collect();
    format!(
        "{kept}… ({} more characters cut; semantic_validation.judges has it whole)",
        length - JUDGE_REASONING_CHARS
    )
}

/// One judge's reason in a refusal's sentence, naming the judge's execution
/// where its verdict names one; none for a judge that gave no reasoning. The
/// reasoning is cut to [`JUDGE_REASONING_CHARS`].
fn judge_reason(judge: &Value) -> Option<String> {
    let reasoning = judge["reasoning"].as_str().map(str::trim)?;
    if reasoning.is_empty() {
        return None;
    }
    let reasoning = bounded_reasoning(reasoning);
    let score = &judge["score"];
    Some(match judge["execution_id"].as_str() {
        Some(execution) => format!("judge execution {execution} scored it {score}: {reasoning}"),
        None => format!("a judge scored it {score}: {reasoning}"),
    })
}

/// The outcome of a create run's consent card, read while the run waits on
/// it (AEGIS DEC-54 C3, C4; aa ITEM-74): still waiting while its person has
/// not answered; the workflow their approval registered; else not created,
/// with the failed consent check, or the registration's own refusal, as the
/// reason.
fn consent_card_outcome(
    approval_id: &str,
    request: crate::domain::tool_approval::ToolApprovalRequest,
) -> HostActionAnswer {
    use crate::domain::tool_approval::ToolApprovalStatus;

    match request.status {
        ToolApprovalStatus::Pending => awaiting_approval(approval_id, &request.tool_name),
        ToolApprovalStatus::ApprovedOnce
        | ToolApprovalStatus::ApprovedAlways
        | ToolApprovalStatus::AutoAllowed => match (request.result, request.error) {
            (Some(result), _) if result["registered"].is_object() => HostActionAnswer {
                ok: true,
                result: json!({
                    "tool": "aegis.workflow.create",
                    "deployed": true,
                    "approval_id": approval_id,
                    "workflow": result["registered"].clone(),
                }),
                sentence: None,
            },
            (_, Some(error)) => HostActionAnswer::refused(format!("not created: {error}")),
            (Some(result), None) => HostActionAnswer::refused(format!(
                "not created: the approved registration answered no workflow: {result}"
            )),
            (None, None) => HostActionAnswer {
                ok: false,
                result: json!({ "approval_running": {
                    "approval_id": approval_id,
                    "tool": request.tool_name,
                } }),
                sentence: Some(format!(
                    "approval {approval_id} was answered; its registration is running"
                )),
            },
        },
        status => HostActionAnswer::refused(format!(
            "not created: the consent check failed: the person's consent card {approval_id} was {}, so nothing was registered",
            status.as_str()
        )),
    }
}

impl ToolInvocationService {
    /// A run's `agent_create` (AEGIS ADR-142, Update of 2026-12-16): the
    /// manifest `manifest` registered in the run's tenant, as the run's
    /// person, through `aegis.agent.create`'s own path. It waits at the
    /// approval gate as that tool, gated exactly as the tool is; on the
    /// person's approval the gate runs the stored call. A manifest the tool
    /// does not deploy fails the step with the tool's own reason. A proposed
    /// or a shadow run registers none.
    async fn agent_create_run(
        &self,
        tenant: &TenantId,
        run: uuid::Uuid,
        args: &serde_json::Map<String, Value>,
    ) -> HostActionAnswer {
        let Some(manifest) = args
            .get("manifest")
            .and_then(Value::as_str)
            .filter(|m| !m.trim().is_empty())
        else {
            return HostActionAnswer::refused("`manifest` is required");
        };
        let Some(executions) = self.workflow_execution_repo.as_ref() else {
            return HostActionAnswer::refused("the workflow execution store is not configured");
        };
        let execution = match executions
            .find_by_id_for_tenant(tenant, crate::domain::execution::ExecutionId(run))
            .await
        {
            Ok(Some(execution)) => execution,
            Ok(None) => return HostActionAnswer::refused(format!("no workflow run {run}")),
            Err(e) => return HostActionAnswer::refused(e.to_string()),
        };
        if let Some(refused) = super::unlanded_runs::step_refusal(&execution, "agent_create") {
            return HostActionAnswer::refused(refused);
        }
        let person = execution.initiating_user_sub.clone().unwrap_or_default();
        let key_scopes = execution.key_scopes.clone();
        // aa ITEM-417: the step is held to the scopes the run carries.
        if let Some(held) = key_scopes.as_deref() {
            if let Err(sentence) =
                crate::domain::api_scope::ApiScope::run_may_call(held, "aegis.agent.create")
            {
                return HostActionAnswer::refused(sentence);
            }
        }
        let arguments = json!({ "manifest_yaml": manifest });
        let register = || async {
            let scope = TenantScope::new(
                tenant.clone(),
                crate::domain::iam::IdentityKind::ServiceAccount {
                    client_id: format!("workflow_run:{run}"),
                },
            )
            .with_key_scopes(key_scopes.clone());
            let mut call = arguments.clone();
            match self
                .invoke_aegis_agent_create_tool(&mut call, &scope, None)
                .await?
            {
                ToolInvocationResult::Direct(answer) => Ok(answer),
                _ => Err(SealSessionError::InternalError(
                    "aegis.agent.create answered no result".to_string(),
                )),
            }
        };
        let outcome = self
            .land_at_gate(
                tenant,
                crate::domain::execution::ExecutionId(run),
                &person,
                "aegis.agent.create",
                arguments.clone(),
                register,
            )
            .await;
        match outcome {
            Ok(super::storage::GatedLanding::Landed(answer)) => agent_create_answer(answer),
            Ok(super::storage::GatedLanding::NotApproved(sentence)) => HostActionAnswer::refused(
                sentence.replace("nothing was landed", "nothing was registered"),
            ),
            Err(e) => HostActionAnswer::refused(e.to_string()),
        }
    }
}

/// `aegis.agent.create`'s answer as the step's: done when it deployed, else
/// failed with the tool's own reason (its errors, or its conflict's error).
fn agent_create_answer(answer: Value) -> HostActionAnswer {
    if answer.get("deployed").and_then(Value::as_bool) == Some(true) {
        return HostActionAnswer {
            ok: true,
            result: answer,
            sentence: None,
        };
    }
    let reasons: Vec<String> = answer
        .get("errors")
        .and_then(Value::as_array)
        .map(|errors| {
            errors
                .iter()
                .filter_map(|e| e.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let sentence = if !reasons.is_empty() {
        reasons.join("; ")
    } else if let Some(error) = answer.get("error").and_then(Value::as_str) {
        error.to_string()
    } else {
        "the agent was not registered".to_string()
    };
    HostActionAnswer {
        ok: false,
        result: answer,
        sentence: Some(sentence),
    }
}

#[cfg(test)]
mod host_action_tests {
    use super::*;
    use crate::domain::workflow::ActionName;

    /// A person who says yes to a plan must see that a part of it is missing.
    /// What a card says of the values per host is AEGIS's word, never the
    /// step's.
    #[test]
    fn a_cards_values_stand_over_any_the_step_gave() {
        let card = |host_vars: Option<&str>| ApplyCard {
            hosts: "1 host".into(),
            secrets: "none".into(),
            host_vars: host_vars.map(str::to_string),
            approved: Vec::new(),
        };
        let mut args = json!({ "name": "core", "host_vars": "what the step says" });
        show_card(&mut args, card(Some("one: member_name=\"one\"")));
        assert_eq!(args["host_vars"], "one: member_name=\"one\"");
        show_card(&mut args, card(None));
        assert!(args.get("host_vars").is_none(), "{args}");
        assert!(crate::domain::mcp::APPROVAL_DECLARATIONS
            .iter()
            .find(|d| d.tool == "aegis.host_state.apply")
            .and_then(|d| d.approval_summary)
            .is_some_and(|shown| shown.contains(&"host_vars")));
    }

    #[test]
    fn a_long_diff_says_how_much_of_it_is_not_shown() {
        let whole = "é".repeat(super::MAX_DIFF_CHARS);
        assert_eq!(super::cut_diff(whole.clone()), whole);

        let long = "é".repeat(5000);
        let answer = serde_json::json!({ "status": "changed", "diff": long });
        let cut = super::cut_diff(super::provider_report(&answer).1);
        assert!(cut.chars().count() <= super::MAX_DIFF_CHARS);
        let shown = cut.chars().filter(|c| *c == 'é').count();
        assert!(
            cut.ends_with(&format!(
                "… cut here: {} more characters are not shown",
                5000 - shown
            )),
            "{cut}"
        );
    }

    /// ADR-157 D11: a provider's answer is read as the value itself or as
    /// MCP text content holding it; anything else is a failure.
    #[test]
    fn a_providers_answer_is_read_either_way() {
        let direct = serde_json::json!({ "status": "changed", "diff": "created 1.2.3.4" });
        assert_eq!(
            super::provider_report(&direct),
            ("changed".into(), "created 1.2.3.4".into())
        );
        let text = serde_json::json!({ "content": [{ "type": "text", "text": "{\"status\":\"ok\",\"diff\":\"in place\"}" }] });
        assert_eq!(
            super::provider_report(&text),
            ("ok".into(), "in place".into())
        );
        assert_eq!(
            super::provider_report(&serde_json::json!({ "x": 1 })).0,
            "failed"
        );
    }

    /// ADR-157 D11: tool_call reaches remote servers only; AEGIS's own tools
    /// keep their own actions and rules.
    #[test]
    fn a_tool_call_names_a_remote_servers_tool() {
        assert_eq!(
            super::tool_call_target("cloudflare.execute"),
            Ok(("cloudflare", "execute"))
        );
        assert_eq!(
            super::tool_call_target("github.create_issue"),
            Ok(("github", "create_issue"))
        );
        for refused in [
            "aegis.host_state.apply",
            "host.apply",
            "cmd.run",
            "fs.write",
            "execute",
            ".x",
            "x.",
        ] {
            assert!(super::tool_call_target(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn the_host_actions_parse_and_only_the_changing_ones_are_gated() {
        for (name, gated) in [
            ("host_state_plan", false),
            ("host_state_apply", true),
            ("edge_fleet_invoke", true),
            ("edge_daemon_release", true),
            ("http_check", false),
            ("tool_call", true),
            ("provider_state_plan", false),
            ("provider_state_apply", true),
            ("agent_create", true),
            ("workflow_create", false),
        ] {
            let action = ActionName::from_literal(name).expect(name);
            assert_eq!(action.as_str(), name);
            assert_eq!(action.touches_the_world(), gated, "{name}");
        }
    }

    /// AEGIS ADR-157 Update `host-state-from-the-cut-2026-12-22`, H1: a
    /// `host_state_apply` may name its HostState file in the run's tree, and
    /// a state that does needs the tree's files; one that does not, or a
    /// plan, needs none.
    #[test]
    fn a_host_state_apply_naming_a_file_of_the_runs_tree_needs_its_files() {
        let args = |keys: &[&str]| -> std::collections::HashMap<String, String> {
            keys.iter()
                .map(|k| (k.to_string(), "x".to_string()))
                .collect()
        };
        let apply = ActionName::HostStateApply;
        assert_eq!(apply.check_args(&args(&["name", "path", "vars"])), Ok(()));
        assert!(apply.needs_tree_files(&args(&["name", "path"])));
        assert!(!apply.needs_tree_files(&args(&["name", "vars"])));
        assert!(!ActionName::HostStatePlan.needs_tree_files(&args(&["name"])));
        assert!(ActionName::HostStatePlan
            .check_args(&args(&["name", "path"]))
            .is_err());
        assert!(ActionName::TreeDiff.needs_tree_files(&args(&[])));
    }

    /// The same Update, H5: the step records the cut, the tree, the file
    /// and the version it applied.
    #[test]
    fn a_deploy_records_the_cut_the_file_and_the_version_it_applied() {
        let tree = crate::domain::run_tree::RunTree {
            workspace: "w".to_string(),
            path: "repos/deploy".to_string(),
            revision: Some(7),
            lane: None,
            release: None,
            manifest_sha256: None,
            composition_hash: None,
            recorded: None,
            volume_id: Some("v".to_string()),
            blobs: Vec::new(),
        };
        let pin = crate::domain::host_state::HostStatePin {
            version: 3,
            manifest_sha256: "m".repeat(64),
        };
        let source = tree_source(
            &tree,
            Some("cut-1".to_string()),
            "host-states/web-pod.yaml",
            "f",
            &pin,
            true,
        );
        assert_eq!(source["cut"], "cut-1");
        assert_eq!(source["tree"]["workspace"], "w");
        assert_eq!(source["tree"]["path"], "repos/deploy");
        assert_eq!(source["tree"]["revision"], 7);
        assert_eq!(source["path"], "host-states/web-pod.yaml");
        assert_eq!(source["sha256"], "f");
        assert_eq!(source["version"], 3);
        assert_eq!(source["manifest_sha256"], "m".repeat(64));
        assert_eq!(source["registered"], true);
        assert_eq!(source["cut_known"], true);
        // A run whose token signed no cut says so.
        let unsigned = tree_source(&tree, None, "host-states/web-pod.yaml", "f", &pin, true);
        assert_eq!(unsigned["cut"], Value::Null);
        assert_eq!(unsigned["cut_known"], false);
    }

    /// zaru ITEM-729 v14 (AEGIS ADR-157 D4): an edge_fleet_invoke of
    /// host.checkout needs the run's tree's files; any other tool does not.
    #[test]
    fn a_checkout_of_the_runs_tree_needs_its_files() {
        let tool = |tool: &str| -> std::collections::HashMap<String, String> {
            [("target", "All"), ("tool", tool)]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        assert!(ActionName::EdgeFleetInvoke.needs_tree_files(&tool("host.checkout")));
        assert!(!ActionName::EdgeFleetInvoke.needs_tree_files(&tool("cmd.run")));
    }

    /// zaru ITEM-818: a checkout's parts are sent in order, each after the
    /// one before it succeeded; the last one's answer is the step's, and a
    /// part that fails ends it, saying which.
    #[tokio::test]
    async fn a_checkouts_parts_are_sent_in_order_until_one_fails() {
        for (fails, sent_in_all) in [(None, 3), (Some(2), 2)] {
            let sent = std::sync::Mutex::new(Vec::new());
            let parts = vec![json!(1), json!(2), json!(3)];
            let answer = in_order(parts, |part| {
                sent.lock().unwrap().push(part.clone());
                let ok = part.as_u64() != fails;
                async move {
                    HostActionAnswer {
                        result: part,
                        ok,
                        sentence: None,
                    }
                }
            })
            .await;
            assert_eq!(sent.lock().unwrap().len(), sent_in_all);
            assert_eq!(answer.ok, fails.is_none());
            assert_eq!(answer.result, json!(sent_in_all));
            assert_eq!(
                answer.sentence.as_deref(),
                fails.map(|_| "part 2 of 3 of the checkout failed")
            );
        }
    }

    #[test]
    fn a_rendered_argument_is_read_back_as_json() {
        let args: serde_json::Map<String, Value> = serde_json::from_value(json!({
            "target": "{\"Selector\":{\"tags\":[\"member\"]}}",
            "tool": "host.facts",
            "attempts": "3",
        }))
        .unwrap();
        assert_eq!(
            arg_json(&args, "target").unwrap()["Selector"]["tags"][0],
            "member"
        );
        assert_eq!(arg_json(&args, "tool").unwrap(), json!("host.facts"));
        assert_eq!(arg_u64(&args, "attempts", 10), 3);
        assert_eq!(arg_u64(&args, "interval_secs", 6), 6);
    }

    #[tokio::test]
    async fn an_http_check_takes_only_https() {
        let args: serde_json::Map<String, Value> =
            serde_json::from_value(json!({ "url": "http://example.com" })).unwrap();
        let answer = http_check(&args).await;
        assert!(!answer.ok);
        assert!(answer.sentence.unwrap().contains("https"));
    }

    /// zaru ITEM-1690: an http_check never reaches an internal address:
    /// loopback, private, link-local (the cloud metadata address) and their
    /// IPv4-mapped forms are refused before any request is made.
    #[tokio::test]
    async fn an_http_check_refuses_an_internal_address() {
        for url in [
            "https://127.0.0.1:1/",
            "https://[::ffff:127.0.0.1]:1/",
            "https://10.0.0.1:1/",
            "https://169.254.169.254/latest/meta-data/",
        ] {
            let args: serde_json::Map<String, Value> =
                serde_json::from_value(json!({ "url": url, "attempts": 1 })).unwrap();
            let answer = http_check(&args).await;
            assert!(!answer.ok, "{url}");
            let sentence = answer.sentence.unwrap_or_default();
            assert!(
                sentence.contains("an internal address"),
                "{url}: {sentence}"
            );
        }
    }

    /// zaru ITEM-757, within AEGIS ADR-054's Update of 2026-12-17, C3: a
    /// create whose judges could not produce a verdict ends `not_created`,
    /// and its reason says so, with the judges' error: not a score.
    #[test]
    fn judges_that_could_not_produce_a_verdict_are_answered_as_such() {
        let answer = workflow_create_answer(serde_json::json!({
            "tool": "aegis.workflow.create",
            "deterministic_validation": {"passed": true},
            "semantic_validation": {
                "passed": false,
                "judged": false,
                "error": "Insufficient judges succeeded: 0 of 1 required (total: 1): judge \
                          code-quality-judge failed: upstream timeout after 30s",
            },
            "deployed": false
        }));
        assert!(!answer.ok);
        assert_eq!(
            answer.sentence.as_deref(),
            Some(
                "not created: its judges could not produce a verdict: Insufficient judges \
                 succeeded: 0 of 1 required (total: 1): judge code-quality-judge failed: \
                 upstream timeout after 30s"
            )
        );
    }

    /// The same create whose judges gave a verdict below the thresholds is
    /// answered with the verdict: the score, the confidence and the bounds.
    #[test]
    fn judges_that_scored_it_below_the_thresholds_are_answered_with_their_verdict() {
        let answer = workflow_create_answer(serde_json::json!({
            "tool": "aegis.workflow.create",
            "deterministic_validation": {"passed": true},
            "semantic_validation": {
                "passed": false,
                "judged": true,
                "score": 0.5,
                "confidence": 0.75,
                "thresholds": {"min_score": 0.8, "min_confidence": 0.7},
                "strategy": "weighted_average",
            },
            "deployed": false
        }));
        assert!(!answer.ok);
        assert_eq!(
            answer.sentence.as_deref(),
            Some(
                "not created: its judges scored it 0.5 with confidence 0.75, below min_score \
                 0.8 or min_confidence 0.7"
            )
        );
    }

    /// The same answer also gives each judge's own reason and the execution
    /// that gave it, and passes over a judge that gave none: a score alone
    /// tells nobody what to change (zaru ITEM-2065).
    #[test]
    fn judges_that_scored_it_below_the_thresholds_are_answered_with_their_reasons() {
        let answer = workflow_create_answer(serde_json::json!({
            "tool": "aegis.workflow.create",
            "deterministic_validation": {"passed": true},
            "semantic_validation": {
                "passed": false,
                "judged": true,
                "score": 0.5,
                "confidence": 0.75,
                "thresholds": {"min_score": 0.8, "min_confidence": 0.7},
                "strategy": "weighted_average",
                "judges": [
                    {
                        "score": 0.2,
                        "reasoning": " COPY is unreachable. ",
                        "execution_id": "3f3594b1-c370-4af3-a9de-b713441d3107",
                    },
                    {"score": 0.8, "reasoning": "It is sound.", "execution_id": null},
                    {"score": 0.5, "reasoning": ""},
                ],
            },
            "deployed": false
        }));
        assert!(!answer.ok);
        assert_eq!(
            answer.sentence.as_deref(),
            Some(
                "not created: its judges scored it 0.5 with confidence 0.75, below min_score \
                 0.8 or min_confidence 0.7; judge execution \
                 3f3594b1-c370-4af3-a9de-b713441d3107 scored it 0.2: COPY is unreachable.; a \
                 judge scored it 0.8: It is sound."
            )
        );
    }

    /// A judge's reasoning is cut to the bound of a dispatch's sentence, and
    /// the sentence says how much was cut: no text of no upper length goes
    /// onto a card (zaru ITEM-2065).
    #[test]
    fn a_judges_long_reasoning_is_cut_and_the_sentence_says_how_much() {
        let bound = crate::application::goal_service::DISPATCH_SENTENCE_CHARS;
        let answer = workflow_create_answer(serde_json::json!({
            "semantic_validation": {
                "passed": false,
                "judged": true,
                "score": 0.5,
                "confidence": 0.75,
                "thresholds": {"min_score": 0.8, "min_confidence": 0.7},
                "judges": [
                    {"score": 0.2, "reasoning": "é".repeat(bound + 40)},
                    {"score": 0.3, "reasoning": "e".repeat(bound)},
                ],
            },
            "deployed": false
        }));
        let sentence = answer.sentence.unwrap();
        let cut = format!(
            "a judge scored it 0.2: {}… (40 more characters cut; \
             semantic_validation.judges has it whole); a judge scored it 0.3: {}",
            "é".repeat(bound),
            "e".repeat(bound)
        );
        assert!(sentence.ends_with(&cut), "{sentence}");
    }
}

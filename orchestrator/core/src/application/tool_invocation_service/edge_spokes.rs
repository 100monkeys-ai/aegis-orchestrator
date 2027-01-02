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
use crate::application::refusal_cause::{invalid, refused_by, refused_with, RefusalCause};
use crate::domain::edge_enrollment::MachineChoice;
use crate::domain::edge_enrollment::OWN_SIGN_IN_DOOR;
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

/// The sentence a registration's card says first: what a yes does. The
/// server writes it before the gate; it is no field of a spoke.
const WHAT_HAPPENS_ARGUMENT: &str = "what_happens";

/// When the hub of a registration was enrolled, as the server read it before
/// the gate: a yes is to that hub and to no later one of its id.
const HUB_ENROLLED_AT_ARGUMENT: &str = "hub_enrolled_at";

/// The registration a call's arguments hold.
fn registration_arg(args: &Value) -> Result<SpokeRegistration, String> {
    let mut fields = args.as_object().cloned().unwrap_or_default();
    for name in [
        "tenant_id",
        "tenant",
        WHAT_HAPPENS_ARGUMENT,
        HUB_ENROLLED_AT_ARGUMENT,
    ] {
        fields.remove(name);
    }
    serde_json::from_value(Value::Object(fields))
        .map_err(|e| invalid(format!("the spoke is not valid: {e}")))
}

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
pub(super) const EDGE_RING_TOOLS: [&str; 4] = [
    "aegis.edge.ring.declare",
    "aegis.edge.ring.list",
    "aegis.edge.ring.get",
    "aegis.edge.ring.delete",
];

/// The edge actions the `/v1/edge/enrollment-tokens`, `/v1/edge/hosts` and
/// `/v1/edge/groups` routes take, as tools, so each runs through SEAL
/// whichever interface carries it (seal-on-rest).
pub(super) const EDGE_HOST_TOOLS: [&str; 6] = [
    "aegis.edge.enrollment.issue",
    "aegis.edge.host.update",
    "aegis.edge.host.revoke",
    "aegis.edge.group.create",
    "aegis.edge.group.update",
    "aegis.edge.group.delete",
];

/// The most groups, and the most units, one facts read may name.
const FACTS_NAMES_MAX: usize = 20;

/// `key`'s list of names, each made only of characters a name may have.
fn names_arg(args: &Value, key: &str, others: &str) -> Result<Vec<String>, String> {
    let names: Vec<String> = match args.get(key) {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|_| format!("`{key}` must be a list of names."))?,
    };
    if names.len() > FACTS_NAMES_MAX {
        return Err(format!("`{key}` takes at most {FACTS_NAMES_MAX} names."));
    }
    let named = |n: &String| {
        !n.is_empty()
            && n.len() <= 200
            && !n.starts_with('-')
            && n.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || others.contains(c))
    };
    match names.iter().find(|n| !named(n)) {
        Some(bad) => Err(format!("{bad:?} in `{key}` is not a name.")),
        None => Ok(names),
    }
}

const NO_EDGE_HOSTS: &str = "Edge hosts and groups are not available on this node.";

const ENROLLMENT_ISSUE_TOOL: &str = "aegis.edge.enrollment.issue";

/// What a call that is not a person's at the page is answered: where a
/// person adds an edge host.
const ADD_A_HOST_ON_THE_PAGE: &str =
    "A person adds an edge host in Zaru, so no enrollment token was made for this call. Open Vault, then Edge Hosts, in Zaru Web (ask.myzaru.com/vault/edge-hosts), choose \"Enroll host\", and run the command it shows on the new host.";

/// An enrollment token is made only for a person, on their own sign-in at
/// the action's own route. Every other call of the tool is refused, whatever
/// it says of itself; every other tool passes.
pub(super) fn adds_a_host_as_a_person(
    tool_name: &str,
    scope: &TenantScope,
) -> Result<(), &'static str> {
    if tool_name == ENROLLMENT_ISSUE_TOOL && !scope.own_sign_in_at_route {
        return Err(refused_with(
            RefusalCause::Forbidden,
            ADD_A_HOST_ON_THE_PAGE,
        ));
    }
    Ok(())
}

/// Why an edge daemon is not enrolled in a team's workspace for this caller
/// (ADR-111 clause 8).
const TEAM_ENROLMENT_REFUSED: &str =
    "In a team's workspace only the team's owner or an admin can enrol an edge host.";

/// Why a change to a team's edge estate is refused for this caller
/// (ADR-111 clause 8; aegis-architecture ITEM-303).
const TEAM_EDGE_CHANGE_REFUSED: &str =
    "In a team's workspace only the team's owner or an admin can change its edge hosts, groups, spokes, rings or daemons.";

/// The edge tools that change a workspace's edge estate: every one but the
/// lists and reads. In a team's workspace each is the team's owner's or an
/// admin's (aegis-architecture ITEM-303, as ITEM-16, ITEM-183 and ITEM-213
/// decided for enrolment, host-state secrets and provider registrations).
/// Enrolment and bootstrap are checked by `may_enrol_in` as before.
pub(super) fn changes_the_edge_estate(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "aegis.edge.host.update"
            | "aegis.edge.host.revoke"
            | "aegis.edge.group.create"
            | "aegis.edge.group.update"
            | "aegis.edge.group.delete"
            | "aegis.edge.spoke.register"
            | "aegis.edge.spoke.delete"
            | "aegis.edge.ring.declare"
            | "aegis.edge.ring.delete"
            | DAEMON_RELEASE_TOOL
    )
}

/// What an enrollment chooses for its machine: that it runs builds, and the
/// labels a pipeline picks it by.
fn machine_choice_arg(args: &Value) -> Result<MachineChoice, String> {
    let runs_builds = match args.get("runs_builds") {
        None | Some(Value::Null) => false,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| "`runs_builds` must be true or false.".to_string())?,
    };
    let labels = match args.get("labels") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|_| "`labels` must be a list of labels.".to_string())?,
    };
    MachineChoice::new(runs_builds, labels)
}

fn node_id_arg(args: &Value) -> Result<NodeId, String> {
    let raw = args.get("node_id").and_then(Value::as_str).unwrap_or("");
    NodeId::from_string(raw.trim())
        .map_err(|_| invalid(format!("`node_id` {raw:?} is not a node id.")))
}

fn group_id_arg(args: &Value) -> Result<crate::domain::edge::EdgeGroupId, String> {
    let raw = args.get("group_id").and_then(Value::as_str).unwrap_or("");
    uuid::Uuid::parse_str(raw.trim())
        .map(crate::domain::edge::EdgeGroupId)
        .map_err(|_| invalid(format!("`group_id` {raw:?} is not a group id.")))
}

fn node_ids_arg(args: &Value, field: &str) -> Result<Option<Vec<NodeId>>, String> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let raw: Vec<String> = serde_json::from_value(value.clone())
                .map_err(|_| format!("`{field}` must be a list of node ids."))?;
            raw.iter()
                .map(|id| NodeId::from_string(id).map_err(|_| format!("{id:?} is not a node id.")))
                .collect::<Result<_, _>>()
                .map(Some)
        }
    }
}

fn selector_arg(args: &Value) -> Result<Option<crate::domain::edge::EdgeSelector>, String> {
    match args.get("selector") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|e| invalid(format!("`selector` is not an edge selector: {e}"))),
    }
}

/// An enrolled edge as the tools answer it.
fn host_view(edge: &crate::domain::edge::EdgeDaemon) -> Value {
    json!({
        "node_id": edge.node_id.to_string(),
        "name": edge.display_name,
        "tags": edge.capabilities.tags,
        "status": format!("{:?}", edge.status),
    })
}

/// An edge group as the tools answer it.
fn group_view(group: &crate::domain::edge::EdgeGroup) -> Value {
    json!({
        "id": group.id.0.to_string(),
        "name": group.name,
        "selector": group.selector,
        "pinned_members": group.pinned_members.iter().map(|n| n.to_string()).collect::<Vec<_>>(),
        "created_by": group.created_by,
        "created_at": group.created_at.to_rfc3339(),
    })
}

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
        .ok_or_else(|| invalid("`spoke_id` is required.".to_string()))?;
    NodeId::from_string(raw.trim())
        .map_err(|_| invalid(format!("`spoke_id` {raw:?} is not a spoke id.")))
}

fn release_arg(args: &Value) -> Result<DaemonRelease, String> {
    let release = args
        .get("release")
        .ok_or_else(|| invalid("`release` is required: { url, sha256 }.".to_string()))?;
    serde_json::from_value(release.clone())
        .map_err(|e| invalid(format!("`release` must be {{ url, sha256 }}: {e}")))
}

fn spoke_sentence(e: SpokeError) -> String {
    refused_by(e)
}

impl ToolInvocationService {
    /// The spokes the `aegis.edge.spoke.*` tools manage, the service the
    /// `/v1/edge/spokes` routes use (ADR-157 D10).
    pub fn with_spoke_service(mut self, service: Arc<ManageSpokesService>) -> Self {
        self.spoke_service = Some(service);
        self
    }

    /// Write what a registration does with its spoke's key into `args`, over
    /// any the caller gave, before the gate stores the call. One that cannot
    /// be stored is refused, so no person is asked about it.
    pub(super) async fn show_what_registration_does(
        &self,
        tenant: &TenantId,
        args: &mut Value,
    ) -> Result<(), String> {
        let service = self
            .spoke_service
            .as_ref()
            .ok_or_else(|| NO_SPOKES.to_string())?;
        let (spoke, hub) = service
            .check(tenant, registration_arg(args)?, "")
            .await
            .map_err(spoke_sentence)?;
        // The hub and the server come first: a summary's line is cut at its
        // end, and only the key's reference has no length of its own.
        let name: String = hub.display_name.chars().take(100).collect();
        if let Some(map) = args.as_object_mut() {
            map.insert(
                WHAT_HAPPENS_ARGUMENT.to_string(),
                json!(format!(
                    "Sends to the hub {name:?} ({}), each time it reaches the server {}, port \
                     {}, as {}, the private key {}.",
                    hub.node_id, spoke.address, spoke.port, spoke.user, spoke.ssh_key
                )),
            );
            map.insert(
                HUB_ENROLLED_AT_ARGUMENT.to_string(),
                json!(hub.enrolled_at.to_rfc3339()),
            );
        }
        Ok(())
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

    /// The group, tag and revoke services the `/v1/edge/groups` and
    /// `/v1/edge/hosts` routes use, for the `aegis.edge.group.*` and
    /// `aegis.edge.host.*` tools.
    pub fn with_edge_host_services(
        mut self,
        groups: Arc<crate::application::edge::manage_groups::ManageGroupsService>,
        tags: Arc<crate::application::edge::manage_tags::ManageTagsService>,
        revoke: Arc<crate::application::edge::revoke_edge::RevokeEdgeService>,
    ) -> Self {
        self.edge_groups = Some(groups);
        self.edge_tags = Some(tags);
        self.edge_revoke = Some(revoke);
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
            .edge_spoke_answer(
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

    /// `aegis.edge.facts` (ADR-157 D3): read named groups of facts on the
    /// caller's own hosts. What reaches a host is rebuilt here from the names
    /// alone, so nothing else a call carries is ever sent.
    pub(super) async fn invoke_aegis_edge_facts_tool(
        &self,
        args: &Value,
        execution_id: crate::domain::execution::ExecutionId,
        caller_identity: Option<&UserIdentity>,
        security_context: &crate::domain::security_context::SecurityContext,
        scope: &TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let principal = HostStatePrincipal::Attested {
            principal: caller_identity
                .map(|i| i.sub.clone())
                .unwrap_or_else(|| format!("execution:{execution_id}")),
            via: "seal_session",
            reference: execution_id.to_string(),
        };
        let answer = self
            .edge_facts_answer(
                args,
                &security_context.name,
                &principal,
                &scope.authenticated_tenant,
            )
            .await;
        Ok(ToolInvocationResult::Direct(match answer {
            Ok(body) => body,
            Err(sentence) => json!({ "tool": "aegis.edge.facts", "error": sentence }),
        }))
    }

    async fn edge_facts_answer(
        &self,
        args: &Value,
        context: &str,
        principal: &HostStatePrincipal,
        tenant: &TenantId,
    ) -> Result<Value, String> {
        let known = ["target", "groups", "units"];
        let other = args
            .as_object()
            .into_iter()
            .flat_map(|a| a.keys())
            .find(|k| !known.contains(&k.as_str()) && !k.starts_with('_'));
        if let Some(other) = other {
            return Err(format!(
                "`{other}` is not an argument: a facts read takes only target, groups and units."
            ));
        }
        let target: crate::domain::edge::EdgeTarget =
            serde_json::from_value(args.get("target").cloned().unwrap_or(Value::Null))
                .map_err(|e| format!("`target` does not name hosts: {e}"))?;
        let groups = names_arg(args, "groups", "")?;
        if groups.is_empty() {
            return Err("`groups` names nothing to read.".to_string());
        }
        let units = names_arg(args, "units", "@.:-\\")?;
        let service = self
            .host_state_service
            .clone()
            .ok_or_else(|| "Edge facts are not available on this node.".to_string())?;
        let asked = json!({ "groups": groups, "units": units });
        let (tenant, context) = (tenant.clone(), context.to_string());
        let principal = principal.clone();
        // The hosts go on reading when the caller goes away, so the read does
        // too, and keeps the workspace's turn until they have ended.
        let read = async move {
            service
                .host_facts(&tenant, &target, &asked, &context, &principal)
                .await
        };
        let (hosts, names) = crate::application::stimulus_router::to_its_end(read)
            .await
            .map_err(|e| e.to_string())?;
        let failed = hosts.iter().filter(|h| !h.ok).count();
        let hosts: Vec<Value> = hosts
            .into_iter()
            .map(|h| {
                let mut host = json!({ "node_id": h.node_id, "ok": h.ok });
                if let Some(name) = names.get(&h.node_id) {
                    host["name"] = json!(name);
                }
                if let Some(facts) = h.report {
                    host["facts"] = facts;
                }
                if let Some(error) = h.error {
                    host["error"] = json!(error);
                }
                host
            })
            .collect();
        Ok(json!({ "hosts": hosts, "failed_hosts": failed }))
    }

    /// ADR-111 clause 8 (aegis-architecture ITEM-16): in a team's workspace
    /// only an active owner or admin of the team enrols an edge daemon,
    /// whatever the tenant switch admitted. A person's call is checked; a
    /// call with no person (a run) is refused when `person_required`, and
    /// otherwise left to the authority its run was registered under.
    async fn may_enrol_in(
        &self,
        tenant: &TenantId,
        caller: Option<&UserIdentity>,
        person_required: bool,
    ) -> Result<(), String> {
        if caller.is_none() && !person_required {
            return Ok(());
        }
        self.held_to_managers(
            tenant,
            caller.map(|person| person.sub.as_str()),
            TEAM_ENROLMENT_REFUSED,
        )
        .await
        .map_err(str::to_string)
    }

    /// Whether this call is one of a machine's that a manager of the team
    /// said yes to (ADR-164 W9). A machine's call of a tool that waits at
    /// the approval gate takes no standing allow: it is past the gate only
    /// once a person who is then a manager of the team answers its card,
    /// and the run of the call on their answer says so. A call the gate let
    /// through unattended raised no card, so it is not one.
    fn a_manager_answered_edge_change(&self, tool_name: &str, scope: &TenantScope) -> bool {
        scope.workload.is_some()
            && scope.card_answered
            && self.tool_router.requires_approval(tool_name)
    }

    /// ADR-111 clause 8 (aegis-architecture ITEM-303): in a team's
    /// workspace only an active owner or admin changes its edge estate, or
    /// a machine of the team's on the yes of one of its managers. A call
    /// that names no one is refused.
    async fn may_change_edges_in(
        &self,
        tool_name: &str,
        caller: Option<&UserIdentity>,
        tenant: &TenantId,
        scope: &TenantScope,
    ) -> Result<(), String> {
        if self.a_manager_answered_edge_change(tool_name, scope) {
            return Ok(());
        }
        self.held_to_managers(
            tenant,
            caller.map(|person| person.sub.as_str()),
            TEAM_EDGE_CHANGE_REFUSED,
        )
        .await
        .map_err(str::to_string)
    }

    async fn edge_spoke_answer(
        &self,
        tool_name: &str,
        args: &Value,
        execution_id: crate::domain::execution::ExecutionId,
        caller_identity: Option<&UserIdentity>,
        tenant: &TenantId,
        scope: &TenantScope,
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
        if changes_the_edge_estate(tool_name) {
            self.may_change_edges_in(tool_name, caller_identity, tenant, scope)
                .await?;
        }
        match tool_name {
            "aegis.edge.spoke.register" => {
                let (service, registration) = (spokes()?, registration_arg(args)?);
                let spoke = match args.get(HUB_ENROLLED_AT_ARGUMENT).and_then(Value::as_str) {
                    Some(seen) => {
                        service
                            .register_approved(tenant, registration, &actor, seen)
                            .await
                    }
                    None => service.register(tenant, registration, &actor).await,
                }
                .map_err(spoke_sentence)?;
                Ok(json!({ "spoke": spoke_view(&spoke) }))
            }
            "aegis.edge.ring.declare" => {
                let mut fields = args.as_object().cloned().unwrap_or_default();
                fields.remove("tenant_id");
                fields.remove("tenant");
                let declaration: HubRingDeclaration = serde_json::from_value(Value::Object(fields))
                    .map_err(|e| invalid(format!("the ring is not valid: {e}")))?;
                let state = rings()?
                    .declare(tenant, declaration, &actor)
                    .await
                    .map_err(refused_by)?;
                Ok(json!({ "ring": RingView::of(&state) }))
            }
            "aegis.edge.ring.list" => {
                let list = rings()?.list(tenant).await.map_err(|e| e.to_string())?;
                Ok(json!({ "rings": list.iter().map(RingView::of).collect::<Vec<_>>() }))
            }
            "aegis.edge.ring.get" => {
                let raw = args.get("ring_id").and_then(Value::as_str).unwrap_or("");
                let id = uuid::Uuid::parse_str(raw)
                    .map_err(|_| invalid(format!("{raw:?} is not a ring id")))?;
                let state = rings()?.get(tenant, &id).await.map_err(|e| e.to_string())?;
                Ok(json!({ "ring": RingView::of(&state) }))
            }
            "aegis.edge.ring.delete" => {
                let raw = args.get("ring_id").and_then(Value::as_str).unwrap_or("");
                let id = uuid::Uuid::parse_str(raw)
                    .map_err(|_| invalid(format!("{raw:?} is not a ring id")))?;
                rings()?.delete(tenant, &id).await.map_err(refused_by)?;
                Ok(json!({ "deleted": id.to_string() }))
            }
            "aegis.edge.enrollment.issue" => {
                adds_a_host_as_a_person(tool_name, scope)?;
                self.may_enrol_in(tenant, caller_identity, true).await?;
                let issued_to = args
                    .get("issued_to")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| invalid("`issued_to` is required.".to_string()))?;
                let issuer = self
                    .enrollment_token_issuer
                    .as_ref()
                    .ok_or_else(|| "Enrollment is not available on this node.".to_string())?;
                // As for a bootstrap: the call holds no person's token, so
                // the orchestrator attests it to the relay (ADR-157 D12).
                let reference = execution_id.to_string();
                let attestation = CallAttestation::new(
                    &actor,
                    OWN_SIGN_IN_DOOR,
                    &reference,
                    tenant,
                    ISSUE_ENROLLMENT_TOKEN_METHOD,
                    issued_to,
                );
                let machine = machine_choice_arg(args).map_err(invalid)?;
                let attestation = attestation.for_machine(machine);
                let issued = issuer
                    .issue(tenant, issued_to, EnrollmentCaller::Attested(&attestation))
                    .await
                    .map_err(|e| {
                        format!("no enrollment token could be issued for this call: {e}")
                    })?;
                Ok(json!({
                    "token": issued.token.expose(),
                    "expires_at": issued.expires_at.to_rfc3339(),
                    "controller_endpoint": issued.controller_endpoint,
                    "qr_payload": issued.qr_payload.expose(),
                    "command_hint": issued.command_hint.expose(),
                }))
            }
            "aegis.edge.host.update" => {
                let amendment: crate::application::edge::manage_tags::HostAmendment =
                    serde_json::from_value(args.clone())
                        .map_err(|e| invalid(format!("the change is not valid: {e}")))?;
                let edge = self
                    .edge_tags
                    .as_ref()
                    .ok_or_else(|| NO_EDGE_HOSTS.to_string())?
                    .amend_host(tenant, node_id_arg(args)?, amendment)
                    .await
                    .map_err(refused_by)?;
                Ok(json!({ "host": host_view(&edge) }))
            }
            "aegis.edge.host.revoke" => {
                let node = node_id_arg(args)?;
                self.edge_revoke
                    .as_ref()
                    .ok_or_else(|| NO_EDGE_HOSTS.to_string())?
                    .revoke(tenant, node)
                    .await
                    .map_err(refused_by)?;
                Ok(json!({ "revoked": node.to_string() }))
            }
            "aegis.edge.group.create" => {
                let name = args
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| invalid("`name` is required.".to_string()))?;
                let selector = selector_arg(args)?
                    .ok_or_else(|| invalid("`selector` is required.".to_string()))?;
                let pinned = node_ids_arg(args, "pinned_members")
                    .map_err(invalid)?
                    .unwrap_or_default();
                let group = self
                    .edge_groups
                    .as_ref()
                    .ok_or_else(|| NO_EDGE_HOSTS.to_string())?
                    .create(
                        tenant.clone(),
                        name.to_string(),
                        selector,
                        pinned,
                        actor.clone(),
                    )
                    .await
                    .map_err(refused_by)?;
                Ok(json!({ "group": group_view(&group) }))
            }
            "aegis.edge.group.update" => {
                let name = args.get("name").and_then(Value::as_str).map(str::to_string);
                let group = self
                    .edge_groups
                    .as_ref()
                    .ok_or_else(|| NO_EDGE_HOSTS.to_string())?
                    .amend(
                        tenant,
                        group_id_arg(args)?,
                        name,
                        selector_arg(args)?,
                        node_ids_arg(args, "pinned_members").map_err(invalid)?,
                    )
                    .await
                    .map_err(refused_by)?;
                Ok(json!({ "group": group_view(&group) }))
            }
            "aegis.edge.group.delete" => {
                let id = group_id_arg(args)?;
                self.edge_groups
                    .as_ref()
                    .ok_or_else(|| NO_EDGE_HOSTS.to_string())?
                    .delete(tenant, id)
                    .await
                    .map_err(refused_by)?;
                Ok(json!({ "deleted": id.0.to_string() }))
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
                self.may_enrol_in(tenant, caller_identity, false).await?;
                let id = spoke_id(args)?;
                let release = release_arg(args)?;
                let ssh_hub = args
                    .get("ssh_hub")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let service = host_states()?;
                // A token is issued only for a spoke of the caller's own
                // tenant that runs no enrolled daemon yet: a spoke it cannot
                // read, or one already enrolled, gets none.
                spokes()?.get(tenant, &id).await.map_err(spoke_sentence)?;
                service
                    .bootstrap_target(tenant, &id)
                    .await
                    .map_err(refused_by)?;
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
                    &actor,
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
                    .map_err(refused_by)?;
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
                        .ok_or_else(|| invalid("`target` is required.".to_string()))?,
                )
                .map_err(|_| {
                    invalid(
                        "`target` must be an edge target: a node, a group, a selector or All"
                            .to_string(),
                    )
                })?;
                let release = release_arg(args)?;
                let stored = args.get(super::host_states::APPROVED_HOSTS);
                let card = super::fleet_contexts::card_of(scope.card_answered, stored)?;
                let run = host_states()?
                    .release_daemons_on(tenant, &target, &release, &principal, card.as_deref())
                    .await
                    .map_err(refused_by)?;
                serde_json::to_value(run).map_err(|e| e.to_string())
            }
            other => Err(format!("unknown tool {other}")),
        }
    }
}

#[cfg(test)]
mod machine_choice_tests {
    use super::*;

    #[test]
    fn an_enrollment_chooses_builds_and_labels_only_when_it_says_so() {
        let none = machine_choice_arg(&json!({ "issued_to": "laptop" })).unwrap();
        assert!(none.is_none());
        let chosen = json!({ "runs_builds": true, "labels": ["linux", "gpu"] });
        let chosen = machine_choice_arg(&chosen).unwrap();
        assert!(chosen.runs_builds);
        assert_eq!(chosen.labels, ["linux", "gpu"]);
        for bad in [
            json!({ "runs_builds": "yes" }),
            json!({ "labels": "linux" }),
            json!({ "labels": ["two words"] }),
        ] {
            assert!(machine_choice_arg(&bad).is_err(), "{bad}");
        }
    }
}

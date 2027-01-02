// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Tool approvals (AEGIS ADR-126)
//!
//! An outbound tool call waits for its user's answer: approve once, always
//! allow, or deny. The gate in the tool dispatch path writes a
//! [`ToolApprovalRequest`] for every call of a gated tool, and a
//! [`ToolApprovalPolicy`] holds a user's standing choice for one tool on one
//! binding (the argument the tool's [`ApprovalContract`] names, or none):
//! "always allow" or "always deny" ([`ToolApprovalPolicyEffect`]), at most
//! one unrevoked choice per key.
//!
//! Both are stored durably by a [`ToolApprovalRepository`]: a pending request
//! outlives the agent that made the call and the process that stored it.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::domain::agent::AgentId;
use crate::domain::execution::ExecutionId;
use crate::domain::repository::RepositoryError;
use crate::domain::tenant::TenantId;

/// How long a pending request waits for its user before the sweep expires it
/// (ADR-126 D3).
pub const PENDING_APPROVAL_TTL_HOURS: i64 = 72;

/// The tools whose standing allow lets infrastructure change with no one
/// asked: a host's packages, users and firewall, a cloud account's
/// resources, every node a fleet command reaches.
pub const INFRASTRUCTURE_WARNED_TOOLS: [&str; 3] = [
    "aegis.host_state.apply",
    "aegis.provider_state.apply",
    "aegis.edge.fleet.invoke",
];

/// The tools that apply a saved state: a host state to its hosts, a provider
/// state at its provider. The request of each keeps the apply's whole report.
pub const STATE_APPLY_TOOLS: [&str; 2] = ["aegis.host_state.apply", "aegis.provider_state.apply"];

/// Where a call sent to an enrolled host names it, as a path into its
/// arguments: the call runs its tool on that host (AEGIS ADR-117 §D).
pub const HOST_OF_A_CALL: &str = "/target/edge_node_id";

/// The tools whose standing allow lets workload identity change with no one
/// asked: which outside workloads may act in the workspace, under which
/// profile, reading which secrets (AEGIS ADR-164 W2, as its Update of
/// 2026-12-16 item 1 reads it).
pub const IDENTITY_WARNED_TOOLS: [&str; 4] = [
    "aegis.identity.issuer.put",
    "aegis.identity.issuer.delete",
    "aegis.identity.binding.put",
    "aegis.identity.binding.delete",
];

/// The tools whose standing allow lets a Carbon tree's publish binding
/// change with no one asked: which tree's pipeline runs push images, to
/// which registry, with which credential (AEGIS ADR-174 D6, Update of
/// 2026-12-22).
pub const PUBLISH_WARNED_TOOLS: [&str; 2] =
    ["aegis.publish.binding.put", "aegis.publish.binding.delete"];

/// The tools whose standing allow lets a deploy environment change with no
/// one asked: who reviews a deploy, what may deploy and which secrets are
/// its own (Carbon Forge ADR-0217 D3.9).
pub const ENVIRONMENT_WARNED_TOOLS: [&str; 2] =
    ["aegis.environment.put", "aegis.environment.delete"];

/// How long the node that runs an approved call holds it without saying so
/// again. A call held no longer, with no outcome, is lost.
pub const RUN_LEASE_SECONDS: i64 = 90;

/// An allowed call that no node holds and that has no outcome.
#[derive(Debug, Clone)]
pub struct LostRun {
    pub request: ToolApprovalRequest,
    /// Whether a node had begun it: then it may have done its work. A queued
    /// call no node began is simply run.
    pub started: bool,
}

/// The card a run raises to the reviewers of the deploy environment one of
/// its states names (Carbon Forge ADR-0217 D3.9). It is the platform's own
/// question, never a tool a caller names.
pub const ENVIRONMENT_ENTER_TOOL: &str = "aegis.environment.enter";

/// The card an agent's registration of a manifest declaring `approval:
/// unattended` raises to its person: approving it is the consent to that one
/// manifest, and registers it (AEGIS ADR-164, Update of 2026-12-16, item 3).
pub const REGISTRATION_CONSENT_TOOL: &str = "aegis.workflow.register_unattended";

/// The card that asks a person to let their plans call the `read` tools of a
/// provider registration on an own MCP server, with their credential
/// (aegis-architecture ITEM-522). It is the platform's own question, never a
/// tool a caller names.
pub const PROVIDER_READS_TOOL: &str = "aegis.provider_state.confirm_reads";

/// The refusal of a yes to that card by anything but the person signed in on
/// the web.
pub const READS_ARE_CONFIRMED_ON_THE_WEB: &str =
    "Only you, signed in to Zaru on the web, can say yes to this: it lets your plans use your own credential.";

/// The refusal of "always allow" or "always deny" on that card.
pub const READS_ARE_CONFIRMED_ONCE: &str =
    "this card lists the tools it lets your plans call: approve it or decline it; no standing choice answers it";

/// The security context the card of a team's `host-admin` step is stored
/// under (ADR-111 clause 8; aegis-architecture ITEM-303): the team's owner or
/// an admin answers it, whoever started the run. It names no context there
/// is, so nothing runs the card's call but its own run's step.
pub const TEAM_HOST_ADMIN_STEP_CONTEXT: &str = "aegis-system-team-host-admin-step";

/// The security context the card of a workflow's `tool_call` is stored under
/// (AEGIS ADR-157 D11). Only the platform writes it, and it names no context
/// there is, so nothing runs the card's call but its own run's step.
pub const WORKFLOW_TOOL_CALL_CONTEXT: &str = "aegis-system-workflow-tool-call";

/// The refusal of an answer to a team's `host-admin` step by anyone but the
/// team's owner or an admin.
pub const HOST_ADMIN_STEP_IS_A_MANAGERS: &str =
    "Only the team's owner or an admin answers a step that runs on the team's hosts as host-admin.";

/// The refusal of "always allow" or "always deny" on a team's `host-admin`
/// step.
pub const HOST_ADMIN_STEP_IS_EACH_RUN: &str =
    "this card is one step of one run: approve it or decline it; no standing choice answers it";

/// Registers a spoke: its hub is given the spoke's SSH private key each time
/// it reaches the host. Its card says which key goes to which hub, and a
/// person answers each call: neither a standing choice nor a manifest's
/// `unattended` does.
pub const SPOKE_REGISTER_TOOL: &str = "aegis.edge.spoke.register";

/// The refusal of "always allow" or "always deny" on a spoke's registration.
pub const SPOKE_KEY_IS_EACH_CALL: &str =
    "this card gives one key to one hub: approve it or decline it; no standing choice answers it";

/// Whether a person's standing choice may decide calls of `tool_name`. A
/// registration's consent card is consent to one manifest, an environment's
/// review is of one run, a card of a provider's reads covers the tools it
/// lists, and a spoke's registration gives one key to one hub, so no standing
/// choice answers any and "always" is no answer to it.
pub fn takes_standing_choice(tool_name: &str) -> bool {
    ![
        REGISTRATION_CONSENT_TOOL,
        ENVIRONMENT_ENTER_TOOL,
        PROVIDER_READS_TOOL,
        SPOKE_REGISTER_TOOL,
    ]
    .contains(&tool_name)
}

/// The refusal of "always allow" or "always deny" on a registration's
/// consent card.
pub const CONSENT_IS_EACH_CALL: &str =
    "this card is consent to one manifest: approve it or decline it; no standing choice answers it";

/// The refusal of "always allow" or "always deny" on an environment's
/// review.
pub const REVIEW_IS_EACH_RUN: &str =
    "this card reviews one run: approve it or decline it; no standing choice answers it";

/// The tools whose standing allow lets secrets change with no one asked:
/// what every later run reads.
pub const SECRET_WARNED_TOOLS: [&str; 2] = ["aegis.secret.write", "aegis.secret.delete"];

/// The refusal of "always allow" or "always deny" by a team's manager on
/// another person's card for a team secret: a standing choice is stored for
/// the call's own person, and is theirs to make.
pub const TEAM_SECRET_IS_EACH_CALL: &str =
    "this card is another member's call: approve it once or decline it; a standing choice is made by the member whose call it is";

/// The warning shown before a standing allow is granted for `tool_name`, for
/// a call that carried a profile when `in_profile`; `None` for a tool whose
/// standing allow warns of nothing.
///
/// Every tool takes a standing allow: the platform does not refuse a
/// person's choice for their own calls (Jeshua, Council 449: "We should not
/// arbitrarily restrict users from doing this if they want to ... We can
/// sternly warn them against it", and "It's their risk!"). For these tools
/// the decision refuses "always" until the person acknowledged the warning,
/// so every surface shows it before the allow is granted.
pub fn standing_allow_warning(tool_name: &str, in_profile: bool) -> Option<String> {
    let scope = if in_profile { " in this profile" } else { "" };
    if INFRASTRUCTURE_WARNED_TOOLS.contains(&tool_name) {
        Some(format!(
            "This lets every future {tool_name} call{scope} run without asking you, from your conversations, connected clients and agent sessions. Workflow runs follow their manifest, not this choice. It changes real infrastructure. We strongly advise approving each call."
        ))
    } else if SECRET_WARNED_TOOLS.contains(&tool_name) {
        // A secret's write or delete is a session's call only: no workflow
        // or task run makes one.
        let verb = if tool_name == "aegis.secret.delete" {
            "delete"
        } else {
            "write"
        };
        Some(format!(
            "This lets every future {tool_name} call{scope} {verb} secrets without asking you, from any conversation or connected client of yours. We strongly advise approving each call."
        ))
    } else if IDENTITY_WARNED_TOOLS.contains(&tool_name) {
        Some(format!(
            "This lets every future {tool_name} call{scope} change which outside workloads may act in your workspace, and what they may read, without asking you. We strongly advise approving each call."
        ))
    } else if PUBLISH_WARNED_TOOLS.contains(&tool_name) {
        Some(format!(
            "This lets every future {tool_name} call{scope} change which of your Carbon trees' pipelines push images, to which registry and with which credential, without asking you. We strongly advise approving each call."
        ))
    } else if ENVIRONMENT_WARNED_TOOLS.contains(&tool_name) {
        Some(format!(
            "This lets every future {tool_name} call{scope} change who reviews your deploys, what may deploy to an environment and which secrets are its own, without asking you. We strongly advise approving each call."
        ))
    } else {
        None
    }
}

/// The number of characters of each argument a summary carries (ADR-126
/// D3, as its Update of 2026-10-04 clause 1 reads it).
pub const SUMMARY_ARGUMENT_CHARS: usize = 2_000;

/// Identifier of one approval request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ToolApprovalId(pub Uuid);

impl ToolApprovalId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    pub fn from_string(s: &str) -> Result<Self, uuid::Error> {
        Ok(Self(Uuid::parse_str(s)?))
    }
}

impl Default for ToolApprovalId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for ToolApprovalId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Identifier of one standing choice ("always allow" or "always deny").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ToolApprovalPolicyId(pub Uuid);

impl ToolApprovalPolicyId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    pub fn from_string(s: &str) -> Result<Self, uuid::Error> {
        Ok(Self(Uuid::parse_str(s)?))
    }
}

impl Default for ToolApprovalPolicyId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for ToolApprovalPolicyId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Where a request stands (ADR-126 D3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolApprovalStatus {
    /// Waiting for its user's answer.
    Pending,
    /// Approved for this one call, which the orchestrator then ran.
    ApprovedOnce,
    /// Approved, with an "always allow" policy written; the call was run.
    ApprovedAlways,
    /// Refused by its user; nothing ran.
    Denied,
    /// No answer within [`PENDING_APPROVAL_TTL_HOURS`]; nothing ran.
    Expired,
    /// Matched an "always allow" policy; the call proceeded at once.
    AutoAllowed,
    /// Matched an "always deny" policy; refused at once, nothing ran.
    AutoDenied,
}

impl ToolApprovalStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::ApprovedOnce => "approved_once",
            Self::ApprovedAlways => "approved_always",
            Self::Denied => "denied",
            Self::Expired => "expired",
            Self::AutoAllowed => "auto_allowed",
            Self::AutoDenied => "auto_denied",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(Self::Pending),
            "approved_once" => Some(Self::ApprovedOnce),
            "approved_always" => Some(Self::ApprovedAlways),
            "denied" => Some(Self::Denied),
            "expired" => Some(Self::Expired),
            "auto_allowed" => Some(Self::AutoAllowed),
            "auto_denied" => Some(Self::AutoDenied),
            _ => None,
        }
    }
}

impl std::fmt::Display for ToolApprovalStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A user's answer to a pending request (ADR-126 D4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolApprovalDecision {
    /// Run this one call.
    Once,
    /// Run this call, and allow every later call on the same key.
    Always,
    /// Refuse this one call.
    Deny,
    /// Refuse this call, and every later call on the same key.
    AlwaysDeny,
}

impl ToolApprovalDecision {
    /// The status a pending request takes on this answer.
    pub fn status(&self) -> ToolApprovalStatus {
        match self {
            Self::Once => ToolApprovalStatus::ApprovedOnce,
            Self::Always => ToolApprovalStatus::ApprovedAlways,
            Self::Deny | Self::AlwaysDeny => ToolApprovalStatus::Denied,
        }
    }

    /// The standing choice this answer writes, if any.
    pub fn policy_effect(&self) -> Option<ToolApprovalPolicyEffect> {
        match self {
            Self::Always => Some(ToolApprovalPolicyEffect::Allow),
            Self::AlwaysDeny => Some(ToolApprovalPolicyEffect::Deny),
            Self::Once | Self::Deny => None,
        }
    }

    /// Whether this answer runs the stored call.
    pub fn runs_the_call(&self) -> bool {
        matches!(self, Self::Once | Self::Always)
    }
}

/// What a standing choice does to a matching call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolApprovalPolicyEffect {
    /// The call proceeds at once (`auto_allowed`).
    Allow,
    /// The call is refused at once (`auto_denied`).
    Deny,
}

impl ToolApprovalPolicyEffect {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "allow" => Some(Self::Allow),
            "deny" => Some(Self::Deny),
            _ => None,
        }
    }
}

/// One gated tool call and what became of it (`tool_approval_requests`).
/// The workflow version that admitted a run's call: its manifest, as
/// registered, declared the call `unattended`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmittedBy {
    pub workflow_id: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolApprovalRequest {
    pub id: ToolApprovalId,
    pub tenant_id: TenantId,
    /// The execution's initiating user, the only one who may answer.
    pub user_sub: String,
    pub execution_id: ExecutionId,
    pub agent_id: AgentId,
    pub tool_name: String,
    /// The exact arguments the agent passed; a run on approval uses these.
    pub arguments: Value,
    pub summary: String,
    pub binding_id: Option<String>,
    /// The security context the call was evaluated under; a run on approval
    /// dispatches under the context of this name.
    pub security_context_name: String,
    /// The Zaru conversation the gated call was made in; absent for a call
    /// no conversation started (ADR-126, Update of 2026-10-07 (2), clause 1).
    #[serde(default)]
    pub conversation_id: Option<String>,
    /// The schedule whose run made the gated call, read from the run's
    /// record when the call is gated (the agent run's own, else its
    /// workflow run's); absent for a run no schedule started (AEGIS ADR-139
    /// N9).
    #[serde(default)]
    pub schedule_id: Option<Uuid>,
    /// The name of [`Self::schedule_id`]'s schedule, as the store reads it
    /// with the request (a deleted schedule keeps its row and its name);
    /// never written by the gate.
    #[serde(default)]
    pub schedule_name: Option<String>,
    /// The profile the gated call carried; absent for a call on raw
    /// bindings (AEGIS ADR-140 D9). An "always" answer stores its policy
    /// with it.
    #[serde(default)]
    pub profile_id: Option<Uuid>,
    /// The other profiles the gated call was bounded by beside
    /// `profile_id` (AEGIS ADR-140 Updates, 2026-12-13, D-b revised item 4
    /// (d)); the approved re-run acts under them too.
    #[serde(default)]
    pub profile_bounds: Vec<Uuid>,
    /// The conversation's choice of bindings the gated call carried, its
    /// `_meta.contexts` as the invoke route admitted it (AEGIS ADR-132
    /// S11a), for a call of a session with no execution record and no
    /// profile; absent for a call of an execution with a record (its record
    /// governs), for a call on a profile ([`Self::profile_id`] stands for
    /// it) and for a call that carried none. The approved re-run acts under
    /// it (AEGIS ADR-126, Update of 2026-10-14). Sealed with `arguments`,
    /// and never answered by the request view.
    #[serde(default)]
    pub contexts: Option<Value>,
    /// The workload whose call waits (AEGIS ADR-164 W9; migration 095): its
    /// binding at the revision it acted under, its issuer, and the source
    /// claims its card shows (the commit and the run's URL). Such a request
    /// passed on no standing choice, is answered "once" or "deny" only, and
    /// by any person [`crate::application::tool_approval_service::WorkloadApprovers`]
    /// admits for its tenant, never by its `user_sub`, the workload's own
    /// subject. `None` for a person's call, answered by its `user_sub`.
    #[serde(default)]
    pub workload_initiator: Option<crate::domain::workload_identity_exchange::WorkloadInitiator>,
    /// The scopes of the API key behind the call that waits (aa ITEM-417):
    /// the approved re-run, and what it starts, carry them. `None` for a call
    /// no key is behind, or one stored before the column was added.
    #[serde(default)]
    pub key_scopes: Option<Vec<String>>,
    /// The policy an `auto_allowed` call matched.
    pub policy_id: Option<ToolApprovalPolicyId>,
    /// The registered workflow version whose manifest declared an
    /// `auto_allowed` run's call `unattended` (AEGIS ADR-164, Update of
    /// 2026-12-16, item 3); absent for a call a person's choice decided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admitted_by: Option<AdmittedBy>,
    /// The version the held call acts on (AEGIS ADR-151 P2; migration 195):
    /// `{"argument": <name>, "value": <value>}`, the tool's declared
    /// version argument and the value the stored call carries for it
    /// ([`ApprovalContract::precondition_of`]). Sealed with `arguments` and
    /// answered where they are. `None` for a tool that declares no version
    /// argument, and for every request stored before the migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precondition: Option<Value>,
    pub status: ToolApprovalStatus,
    pub created_at: DateTime<Utc>,
    pub decided_at: Option<DateTime<Utc>>,
    pub decided_by: Option<String>,
    pub result: Option<Value>,
    pub error: Option<String>,
}

impl ToolApprovalRequest {
    /// Whether this request is still pending at `now` but past its wait.
    pub fn is_stale(&self, now: DateTime<Utc>) -> bool {
        self.status == ToolApprovalStatus::Pending
            && now - self.created_at >= chrono::Duration::hours(PENDING_APPROVAL_TTL_HOURS)
    }

    /// Whether a workload's call waits on this request (AEGIS ADR-164 W9).
    pub fn is_workloads(&self) -> bool {
        self.workload_initiator.is_some()
    }

    /// Whether a team's `host-admin` step waits on this request
    /// ([`TEAM_HOST_ADMIN_STEP_CONTEXT`]).
    pub fn is_team_host_admin_step(&self) -> bool {
        self.security_context_name == TEAM_HOST_ADMIN_STEP_CONTEXT
    }

    /// Whether a workflow's own `tool_call` waits on this request
    /// ([`WORKFLOW_TOOL_CALL_CONTEXT`]). An agent's call has its agent.
    pub fn is_workflow_tool_call(&self) -> bool {
        self.security_context_name == WORKFLOW_TOOL_CALL_CONTEXT && self.agent_id.0.is_nil()
    }

    /// Whether this is a person's call to write or delete a secret of a
    /// team's workspace (AEGIS ADR-166 R4). The team's managers read it and
    /// answer it beside its own person, each time: only a manager's answer
    /// changes a team's secret.
    pub fn is_team_secret_change(&self) -> bool {
        !self.is_workloads()
            && self.tenant_id.is_team()
            && SECRET_WARNED_TOOLS.contains(&self.tool_name.as_str())
    }

    /// Whether the tenant's approvers read this request and answer it: a
    /// workload's call, a team's `host-admin` step, the review of a run
    /// entering a deploy environment, whoever started it (Carbon Forge
    /// ADR-0217 D3.9), which one of them who is the environment's reviewer
    /// answers, or a person's change to a team's secret
    /// ([`Self::is_team_secret_change`]).
    pub fn is_answered_by_approvers(&self) -> bool {
        self.is_workloads()
            || self.is_team_host_admin_step()
            || self.tool_name == ENVIRONMENT_ENTER_TOOL
            || self.is_team_secret_change()
    }

    /// The warning shown before a standing allow is granted on this request:
    /// its tool's ([`standing_allow_warning`]), else that of a call sent to
    /// an enrolled host, whose allow is for that host.
    pub fn standing_allow_warning(&self) -> Option<String> {
        let in_profile = self.profile_id.is_some();
        standing_allow_warning(&self.tool_name, in_profile).or_else(|| {
            self.arguments.pointer(HOST_OF_A_CALL)?.as_str()?;
            let scope = if in_profile { " in this profile" } else { "" };
            Some(format!(
                "This lets every future {} call{scope} to this host run there without asking you, from your conversations, connected clients and agent sessions. Workflow runs follow their manifest, not this choice. It runs on a real machine. We strongly advise approving each call.",
                self.tool_name
            ))
        })
    }

    /// Whether `user_sub` in `tenant_id` is this request's user.
    pub fn belongs_to(&self, tenant_id: &TenantId, user_sub: &str) -> bool {
        &self.tenant_id == tenant_id && self.user_sub == user_sub
    }
}

/// A user's standing choice for one tool on one binding, within one profile
/// or on raw bindings (`tool_approval_policies`): "always allow" or "always
/// deny".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolApprovalPolicy {
    pub id: ToolApprovalPolicyId,
    pub tenant_id: TenantId,
    pub user_sub: String,
    pub tool_name: String,
    pub binding_id: Option<String>,
    /// The profile the choice was made in: it matches only calls carrying
    /// that profile; none matches only raw-binding calls (AEGIS ADR-140
    /// D9). Every choice stored before profiles has none.
    #[serde(default)]
    pub profile_id: Option<Uuid>,
    pub effect: ToolApprovalPolicyEffect,
    pub created_at: DateTime<Utc>,
    pub created_by: String,
    pub revoked_at: Option<DateTime<Utc>>,
}

/// What a tool declares to the approval gate (AEGIS ADR-126, Update of
/// 2026-10-04, clause 1), from its input contract
/// ([`ToolInputContract`](crate::domain::mcp::ToolInputContract)) or from its
/// capability entry in the node configuration. The gate knows no tool name
/// and no argument name of its own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalContract {
    /// The argument naming the credential binding the call acts through, or,
    /// starting with `/`, the path of one inside another; a policy is keyed
    /// on its value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding_argument: Option<String>,
    /// The arguments a user reads before answering, in this order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_summary: Option<Vec<String>>,
    /// The argument holding the version of what the call changes (an
    /// `etag`, a revision id); the gate stores its value with the held call
    /// as the call's precondition (AEGIS ADR-151 P1). Absent: the tool
    /// declares none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_argument: Option<String>,
}

impl ApprovalContract {
    /// Whether the tool declares no key.
    pub fn is_empty(&self) -> bool {
        self.binding_argument.is_none()
            && self.approval_summary.is_none()
            && self.version_argument.is_none()
    }

    /// The binding a call acts through: the value of the declared binding
    /// argument, when a string; none when the tool declares no binding.
    pub fn binding_of(&self, arguments: &Value) -> Option<String> {
        let name = self.binding_argument.as_deref()?;
        let value = if name.starts_with('/') {
            arguments.pointer(name)
        } else {
            arguments.get(name)
        };
        value.and_then(Value::as_str).map(str::to_string)
    }

    /// The version a held call acts on (AEGIS ADR-151 P2): the declared
    /// version argument's name and the value the call carries for it, as
    /// `{"argument": <name>, "value": <value>}`. None when the tool declares
    /// no version argument, and none when the call leaves it out or null,
    /// so a call is never said to be tied to a version it does not carry.
    pub fn precondition_of(&self, arguments: &Value) -> Option<Value> {
        let name = self.version_argument.as_deref()?;
        let value = arguments.get(name).filter(|value| !value.is_null())?;
        Some(serde_json::json!({ "argument": name, "value": value }))
    }

    /// The text a user reads before answering.
    ///
    /// With `approval_summary` declared: the tool's name, then one line
    /// `<argument>: <value>` for each listed argument, in its order, each
    /// value cut at [`SUMMARY_ARGUMENT_CHARS`] characters. Otherwise the
    /// fallback: the tool's name and its arguments, cut at the same length.
    pub fn summarize(&self, tool_name: &str, arguments: &Value) -> String {
        match &self.approval_summary {
            Some(names) => {
                let mut summary = tool_name.to_string();
                for name in names {
                    let value: String = argument_text(arguments.get(name))
                        .chars()
                        .take(SUMMARY_ARGUMENT_CHARS)
                        .collect();
                    summary.push('\n');
                    summary.push_str(name);
                    summary.push_str(": ");
                    summary.push_str(&value);
                }
                summary
            }
            None => {
                let args: String = arguments
                    .to_string()
                    .chars()
                    .take(SUMMARY_ARGUMENT_CHARS)
                    .collect();
                format!("{tool_name} with arguments {args}")
            }
        }
    }
}

/// An argument's value as a user reads it: a string as itself, a list of
/// strings joined by `, `, anything else as JSON, absent as nothing.
fn argument_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| v.to_string())
            })
            .collect::<Vec<_>>()
            .join(", "),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// Where one page of a request listing ends: the last request it carried,
/// by its creation time in whole microseconds (what PostgreSQL keeps) and
/// its id. The next page starts strictly after it, in the listing's order
/// (newest first, ties broken by id, descending).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestCursor {
    pub created_at_micros: i64,
    pub id: ToolApprovalId,
}

impl RequestCursor {
    pub fn after(request: &ToolApprovalRequest) -> Self {
        Self {
            created_at_micros: request.created_at.timestamp_micros(),
            id: request.id,
        }
    }

    /// The key a listing orders by, newest first.
    pub fn key_of(request: &ToolApprovalRequest) -> (i64, Uuid) {
        (request.created_at.timestamp_micros(), request.id.0)
    }

    /// `"<micros>,<id>"`, as `GET /v1/tool-approvals` gives it in `next`
    /// and takes it in `before`.
    pub fn parse(text: &str) -> Option<Self> {
        let (micros, id) = text.split_once(',')?;
        Some(Self {
            created_at_micros: micros.parse().ok()?,
            id: ToolApprovalId::from_string(id).ok()?,
        })
    }

    /// Whether `request` comes after this cursor in a listing's order.
    pub fn precedes(&self, request: &ToolApprovalRequest) -> bool {
        Self::key_of(request) < (self.created_at_micros, self.id.0)
    }
}

impl std::fmt::Display for RequestCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{},{}", self.created_at_micros, self.id)
    }
}

/// Which part of a request listing to read: at most `limit` requests (all
/// of them when `None`), after `before` (from the newest when `None`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RequestPage {
    pub limit: Option<usize>,
    pub before: Option<RequestCursor>,
    /// Only the requests of [`STATE_APPLY_TOOLS`]: the page is made of these
    /// alone, so other calls take no place in it.
    pub state_applies: bool,
}

impl RequestPage {
    /// The whole listing.
    pub const ALL: Self = Self {
        limit: None,
        before: None,
        state_applies: false,
    };

    /// Order `requests` newest first (ties by id, descending) and keep this
    /// page of them: what a store that cannot ask SQL for the page does.
    pub fn of(&self, mut requests: Vec<ToolApprovalRequest>) -> Vec<ToolApprovalRequest> {
        requests.sort_by_key(|r| std::cmp::Reverse(RequestCursor::key_of(r)));
        requests
            .into_iter()
            .filter(|r| !self.state_applies || STATE_APPLY_TOOLS.contains(&r.tool_name.as_str()))
            .filter(|r| self.before.is_none_or(|c| c.precedes(r)))
            .take(self.limit.unwrap_or(usize::MAX))
            .collect()
    }
}

/// Which of a request's sealed fields a read opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestFields {
    /// Every field: what the request's user reads by its id, and what runs
    /// its stored call.
    Whole,
    /// What the request list shows (AEGIS ADR-126, Status tracking of
    /// 2026-12-13): the summary and error of every request and the
    /// arguments of a pending one, whose card is open. A settled request's
    /// arguments are left out as `null`, and every request's contexts and
    /// result as `None`; none of them is decrypted.
    Listed,
}

impl RequestFields {
    /// Whether this read answers `request`'s arguments.
    pub fn answers_arguments(self, request: &ToolApprovalRequest) -> bool {
        match self {
            Self::Whole => true,
            Self::Listed => request.status == ToolApprovalStatus::Pending,
        }
    }

    /// Whether this read answers a request's contexts and result.
    pub fn answers_contexts_and_result(self) -> bool {
        self == Self::Whole
    }

    /// `request` as this read answers it: the fields it leaves out cleared.
    pub fn narrow(self, mut request: ToolApprovalRequest) -> ToolApprovalRequest {
        if !self.answers_arguments(&request) {
            request.arguments = Value::Null;
            request.precondition = None;
        }
        if !self.answers_contexts_and_result() {
            request.contexts = None;
            request.result = None;
        }
        request
    }
}

/// Durable store of approval requests and policies (ADR-126 D3).
#[async_trait]
pub trait ToolApprovalRepository: Send + Sync {
    async fn insert_request(&self, request: &ToolApprovalRequest) -> Result<(), RepositoryError>;

    async fn find_request(
        &self,
        id: ToolApprovalId,
    ) -> Result<Option<ToolApprovalRequest>, RepositoryError>;

    /// The request `id`, whole, if it is `user_sub`'s in `tenant_id`
    /// ([`ToolApprovalRequest::belongs_to`], the predicate
    /// [`Self::list_requests_for_user`] lists by); `None` otherwise, as for
    /// one that does not exist. Nothing is opened for anyone else.
    async fn find_request_for_user(
        &self,
        id: ToolApprovalId,
        tenant_id: &TenantId,
        user_sub: &str,
    ) -> Result<Option<ToolApprovalRequest>, RepositoryError>;

    /// One page of one user's requests ([`ToolApprovalRequest::belongs_to`]),
    /// newest first (ties by id, descending), optionally of one status, with
    /// `fields` opened. With `workloads`, every request of the tenant its
    /// approvers answer too ([`ToolApprovalRequest::is_answered_by_approvers`]:
    /// AEGIS ADR-164 W9, ADR-166 R4). Only that page is read and opened.
    async fn list_requests_for_user(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
        workloads: bool,
        status: Option<ToolApprovalStatus>,
        page: RequestPage,
        fields: RequestFields,
    ) -> Result<Vec<ToolApprovalRequest>, RepositoryError>;

    /// One page of every user's requests, in the same order (an operator's
    /// read).
    async fn list_requests(
        &self,
        status: Option<ToolApprovalStatus>,
        page: RequestPage,
    ) -> Result<Vec<ToolApprovalRequest>, RepositoryError>;

    /// Move a request from `pending` to `status`, atomically: `None` when it
    /// was not pending (already decided or expired), so two answers never
    /// both win. A request moved to an approved status is held for the node
    /// that decided it, for [`RUN_LEASE_SECONDS`] from `decided_at`.
    async fn decide_pending(
        &self,
        id: ToolApprovalId,
        status: ToolApprovalStatus,
        decided_by: Option<&str>,
        decided_at: DateTime<Utc>,
    ) -> Result<Option<ToolApprovalRequest>, RepositoryError>;

    /// Hold the approved call `id` until `until`: said again and again by the
    /// node that runs it. Nothing for a call with an outcome, or one no node
    /// was ever recorded as running.
    async fn hold_run(
        &self,
        id: ToolApprovalId,
        until: DateTime<Utc>,
    ) -> Result<(), RepositoryError>;

    /// Leave the allowed call `id`, which no node has begun, for the first
    /// member that looks for one after `from`.
    async fn queue_run(
        &self,
        id: ToolApprovalId,
        from: DateTime<Utc>,
    ) -> Result<(), RepositoryError>;

    /// Leave the allowed call `id`, which the member holding it may not run
    /// and of which it has run nothing, for a member that looks for one
    /// after `from`: it counts as not begun. Nothing for a call with an
    /// outcome, or one no node holds.
    async fn pass_run(
        &self,
        id: ToolApprovalId,
        from: DateTime<Utc>,
    ) -> Result<(), RepositoryError>;

    /// Take up a call whose hold passed before `now` with no outcome
    /// recorded, holding it until `until`: atomically, so one member takes
    /// it. Never one of `not`, the calls the member that looks left for
    /// another. None when there is none.
    async fn take_lost_run(
        &self,
        now: DateTime<Utc>,
        until: DateTime<Utc>,
        not: &[ToolApprovalId],
    ) -> Result<Option<LostRun>, RepositoryError>;

    /// Record what the call returned, or why it failed.
    async fn record_outcome(
        &self,
        id: ToolApprovalId,
        result: Option<&Value>,
        error: Option<&str>,
    ) -> Result<(), RepositoryError>;

    /// Expire every request still pending that was created before `cutoff`;
    /// returns the requests expired.
    async fn expire_pending_before(
        &self,
        cutoff: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Vec<ToolApprovalRequest>, RepositoryError>;

    /// Every tenant with a request created at or after `since`.
    async fn tenants_with_requests_since(
        &self,
        since: DateTime<Utc>,
    ) -> Result<Vec<TenantId>, RepositoryError>;

    /// Store a standing choice, revoking (at its `created_at`) every
    /// unrevoked policy of the same user, tool, binding and profile in the same
    /// atomic step, so a user holds at most one unrevoked choice per key and
    /// an allow and a deny never coexist.
    async fn insert_policy(&self, policy: &ToolApprovalPolicy) -> Result<(), RepositoryError>;

    /// The user's unrevoked policy for this tool on this binding, made in
    /// `profile_id` (none: made on raw bindings), AEGIS ADR-140 D9.
    async fn find_active_policy(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
        tool_name: &str,
        binding_id: Option<&str>,
        profile_id: Option<Uuid>,
    ) -> Result<Option<ToolApprovalPolicy>, RepositoryError>;

    /// Revoke every unrevoked policy of the user made in `profile_id`, as
    /// deleting the profile does (AEGIS ADR-140 D9); the number revoked.
    async fn revoke_profile_policies(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
        profile_id: Uuid,
        revoked_at: DateTime<Utc>,
    ) -> Result<u64, RepositoryError>;

    /// The schedule whose run `execution_id` is: the schedule the
    /// execution's record names, else the one its workflow execution's
    /// record names; `None` for a run no schedule started (AEGIS ADR-139 N7,
    /// N9).
    async fn schedule_of_run(
        &self,
        execution_id: ExecutionId,
    ) -> Result<Option<Uuid>, RepositoryError>;

    /// The user's unrevoked policies, newest first.
    async fn list_active_policies(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
    ) -> Result<Vec<ToolApprovalPolicy>, RepositoryError>;

    /// Every unrevoked policy on `binding_id` whose tool is `<from>.<tool>`
    /// now names `<to>.<tool>`, whoever made it and in whichever tenant: an
    /// own server renamed from `from` to `to` keeps the standing choices
    /// made on it (AEGIS ADR-137 R10; own-servers-antifragile (e)). The
    /// number renamed.
    async fn rename_binding_policies(
        &self,
        binding_id: &str,
        from: &str,
        to: &str,
    ) -> Result<u64, RepositoryError>;

    /// Revoke every unrevoked policy on `binding_id`, whoever made it: what it
    /// was made for is not what the binding is any more. The number revoked.
    async fn revoke_binding_policies(
        &self,
        binding_id: &str,
        revoked_at: DateTime<Utc>,
    ) -> Result<u64, RepositoryError>;

    /// Revoke the user's policy; `false` when the user has no such unrevoked
    /// policy.
    async fn revoke_policy(
        &self,
        id: ToolApprovalPolicyId,
        tenant_id: &TenantId,
        user_sub: &str,
        revoked_at: DateTime<Utc>,
    ) -> Result<bool, RepositoryError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn status_round_trips_through_its_text() {
        for status in [
            ToolApprovalStatus::Pending,
            ToolApprovalStatus::ApprovedOnce,
            ToolApprovalStatus::ApprovedAlways,
            ToolApprovalStatus::Denied,
            ToolApprovalStatus::Expired,
            ToolApprovalStatus::AutoAllowed,
            ToolApprovalStatus::AutoDenied,
        ] {
            assert_eq!(ToolApprovalStatus::parse(status.as_str()), Some(status));
        }
        assert_eq!(
            ToolApprovalStatus::parse("auto_denied"),
            Some(ToolApprovalStatus::AutoDenied),
            "auto_denied does not round-trip"
        );
        assert_eq!(ToolApprovalStatus::parse("approved"), None);
    }

    /// The decision body's four answers, `always_deny` among them (ADR-126,
    /// Update of 2026-10-08 (2), clause 2), and the policy each writes.
    #[test]
    fn always_deny_deserialises_and_writes_a_deny_policy() {
        let decision: ToolApprovalDecision =
            serde_json::from_value(json!("always_deny")).expect("always_deny deserialises");
        assert_eq!(decision, ToolApprovalDecision::AlwaysDeny);
        assert_eq!(decision.status(), ToolApprovalStatus::Denied);
        assert_eq!(
            decision.policy_effect(),
            Some(ToolApprovalPolicyEffect::Deny)
        );
        assert!(!decision.runs_the_call(), "always_deny runs the call");
        assert_eq!(
            ToolApprovalDecision::Always.policy_effect(),
            Some(ToolApprovalPolicyEffect::Allow)
        );
        for effect in [
            ToolApprovalPolicyEffect::Allow,
            ToolApprovalPolicyEffect::Deny,
        ] {
            assert_eq!(
                ToolApprovalPolicyEffect::parse(effect.as_str()),
                Some(effect)
            );
        }
    }

    /// Test (a)'s domain half: the binding is the argument the contract
    /// declares, whatever its name, and no argument without a declaration.
    #[test]
    fn the_binding_is_the_argument_the_contract_declares() {
        let contract = ApprovalContract {
            binding_argument: Some("account".into()),
            approval_summary: None,
            version_argument: None,
        };
        assert_eq!(
            contract.binding_of(&json!({"account": "b-1", "mailbox": "m-1"})),
            Some("b-1".into())
        );
        assert_eq!(contract.binding_of(&json!({"mailbox": "m-1"})), None);
        assert_eq!(
            ApprovalContract::default().binding_of(&json!({"mailbox": "m-1"})),
            None,
            "no tool name and no argument name is known to the gate"
        );
    }

    /// AEGIS ADR-151 P1 and P2: the precondition is the argument the
    /// contract declares as its version, with the value the call carries;
    /// none without a declaration, and none for a call that leaves it out.
    #[test]
    fn the_precondition_is_the_declared_version_argument_and_its_value() {
        let contract = ApprovalContract {
            binding_argument: None,
            approval_summary: None,
            version_argument: Some("expected_revision_id".into()),
        };
        assert_eq!(
            contract.precondition_of(&json!({"path": "a", "expected_revision_id": 41})),
            Some(json!({"argument": "expected_revision_id", "value": 41}))
        );
        assert_eq!(contract.precondition_of(&json!({"path": "a"})), None);
        assert_eq!(
            contract.precondition_of(&json!({"path": "a", "expected_revision_id": null})),
            None
        );
        assert_eq!(
            ApprovalContract::default().precondition_of(&json!({"expected_revision_id": 41})),
            None,
            "a tool that declares no version argument has no precondition"
        );
        assert!(!contract.is_empty());
    }

    /// Test (b): a summary lists exactly the declared arguments, in order,
    /// each cut at 2,000 characters.
    #[test]
    fn a_declared_summary_lists_exactly_those_arguments_each_cut() {
        let contract = ApprovalContract {
            binding_argument: Some("account".into()),
            approval_summary: Some(vec!["recipients".into(), "text".into(), "title".into()]),
            version_argument: None,
        };
        let long = "z".repeat(SUMMARY_ARGUMENT_CHARS + 500);
        let summary = contract.summarize(
            "chat.post",
            &json!({
                "account": "b-1",
                "recipients": ["a@example.com", "b@example.com"],
                "text": long,
                "title": "y".repeat(SUMMARY_ARGUMENT_CHARS + 1),
                "secret_extra": "not listed"
            }),
        );
        let lines: Vec<&str> = summary.lines().collect();
        assert_eq!(lines[0], "chat.post");
        assert_eq!(lines[1], "recipients: a@example.com, b@example.com");
        assert_eq!(
            lines[2],
            format!("text: {}", "z".repeat(SUMMARY_ARGUMENT_CHARS))
        );
        assert_eq!(
            lines[3],
            format!("title: {}", "y".repeat(SUMMARY_ARGUMENT_CHARS))
        );
        assert_eq!(lines.len(), 4, "{summary}");
        assert!(!summary.contains("not listed"), "{summary}");
        assert!(!summary.contains("b-1"), "{summary}");
    }

    /// Test (c): a tool declaring neither key keeps today's fallback text,
    /// whatever its name (a former mail tool included).
    #[test]
    fn a_tool_declaring_neither_key_keeps_the_fallback() {
        let args = json!({"mailbox": "b-1", "to": "x@example.com", "body": "w".repeat(3_000)});
        for tool in ["mail.send", "anything.else"] {
            let summary = ApprovalContract::default().summarize(tool, &args);
            let expected: String = args
                .to_string()
                .chars()
                .take(SUMMARY_ARGUMENT_CHARS)
                .collect();
            assert_eq!(summary, format!("{tool} with arguments {expected}"));
        }
    }
}

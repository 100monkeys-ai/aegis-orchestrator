// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Tool approval service (AEGIS ADR-126)
//!
//! The application half of the approval gate:
//!
//! - [`ToolApprovalService::gate`] is called by the tool dispatch path for a
//!   gated call, after the security context allowed it and before the
//!   inner-loop judge (D2). It refuses a call with no initiating user, lets a
//!   call matching the user's "always allow" proceed (an `auto_allowed` row),
//!   refuses at once a call matching the user's "always deny" (an
//!   `auto_denied` row; nothing runs), and otherwise stores a `pending` row
//!   and tells the caller to return `approval_pending`.
//! - [`ToolApprovalService::decide`] takes the user's answer (D4). "once" and
//!   "always" run the stored call through an [`ApprovedCallRunner`] (the
//!   dispatch stages after the gate, as the request's user, with the stored
//!   arguments) and record its result; "always" also writes an allow policy;
//!   "deny" runs nothing; "always_deny" runs nothing and writes a deny
//!   policy. A policy written replaces any standing choice on the same key.
//! - [`ToolApprovalService::expire_stale`] expires requests pending for
//!   72 hours; the daemon runs it every ten minutes
//!   ([`ToolApprovalService::sweep_expired`], run by the `tool-approval-expiry` cluster duty).
//! - The node that runs an approved call holds it. When that node is replaced
//!   its hold passes, and one other member settles the call
//!   ([`ToolApprovalService::take_up_lost_runs`], a duty of every node) from
//!   what it left behind; it is never run again.
//! - A call that the member holding it may not run (AEGIS ADR-157 D6,
//!   Placement) is left, with nothing of it run, for a member that may
//!   ([`ApprovedCallRunner::is_for_another_member`]).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::domain::agent::AgentId;
use crate::domain::events::MCPToolEvent;
use crate::domain::execution::{ExecutionContexts, ExecutionId, ServerChoice};
use crate::domain::repository::RepositoryError;
use crate::domain::tenant::TenantId;
use crate::domain::tool_approval::{
    AdmittedBy, ApprovalContract, LostRun, RequestFields, RequestPage, ToolApprovalDecision,
    ToolApprovalId, ToolApprovalPolicy, ToolApprovalPolicyEffect, ToolApprovalPolicyId,
    ToolApprovalRepository, ToolApprovalRequest, ToolApprovalStatus, ENVIRONMENT_ENTER_TOOL,
    PENDING_APPROVAL_TTL_HOURS, RUN_LEASE_SECONDS,
};
use crate::infrastructure::event_bus::EventBus;

/// How often the daemon expires stale pending requests (ADR-126 D3).
pub const EXPIRY_SWEEP_INTERVAL: Duration = Duration::from_secs(600);

/// The error code a gated call with no initiating user is refused with
/// (ADR-126 D1).
pub const APPROVAL_REQUIRES_USER: &str = "approval_requires_user";

/// Why an "always" answer to a workload's call is refused (AEGIS ADR-164,
/// Update of 2026-12-16, items 3 and 4): such a choice would be stored and
/// never consulted, since no person's standing choice admits a workload's
/// call.
pub const WORKLOAD_ANSWERS: &str =
    "A workload's call is approved each time; standing consent for a workflow is given by registering its manifest.";

/// What a person reads whose "always allow" was not kept.
pub const ALWAYS_NOT_KEPT: &str =
    "Your \"always\" was not kept: what the card showed has changed since, so your answer was for this one call.";

/// `outcome` of the one call, saying that the "always" was not kept: after its
/// error, or in its summary where it has none.
fn told_not_kept(outcome: Result<Value, String>) -> Result<Value, String> {
    let after = |said: &str| format!("{said} {ALWAYS_NOT_KEPT}");
    match outcome {
        Err(why) => Err(after(&why)),
        Ok(Value::Object(mut answer)) => {
            let field = if answer.get("error").is_some_and(Value::is_string) {
                "error"
            } else {
                "summary"
            };
            let said = match answer.get(field).and_then(Value::as_str) {
                Some(said) => after(said),
                None => ALWAYS_NOT_KEPT.to_string(),
            };
            answer.insert(field.to_string(), Value::String(said));
            Ok(Value::Object(answer))
        }
        Ok(other) => Ok(other),
    }
}

/// Who may answer a workload's call in a tenant (AEGIS ADR-164, Update of
/// 2026-12-16, items 3 and 4): the people who may change the tenant's
/// workload identities, a personal workspace's person or a team's managers.
/// A workload never answers.
#[async_trait]
pub trait WorkloadApprovers: Send + Sync {
    async fn may_answer(&self, tenant: &TenantId, user_sub: &str) -> bool;
}

/// The refusal of a gated call on a node with no approval store: there is
/// no one to ask, so the call is refused and never run (ADR-126 D1;
/// security-audits/017).
pub fn no_approval_store(tool_name: &str) -> String {
    format!(
        "{tool_name} waits for its person's approval, and this node has no approval store to ask in; nothing was run"
    )
}

#[derive(Debug, thiserror::Error)]
pub enum ToolApprovalError {
    /// The call's execution has no initiating user to ask.
    #[error("{APPROVAL_REQUIRES_USER}: tool '{0}' requires its user's approval, and this call has no initiating user")]
    RequiresUser(String),
    /// No such request or policy for this caller (another user's is answered
    /// the same way).
    #[error("not found")]
    NotFound,
    /// The request was already answered.
    #[error("approval request already decided: {0}")]
    AlreadyDecided(ToolApprovalStatus),
    /// The request waited 72 hours with no answer; it is never run.
    #[error("approval request expired")]
    Expired,
    /// A workload's call is answered each time, never with a standing
    /// choice (AEGIS ADR-164, Update of 2026-12-16, items 3 and 4).
    #[error("{WORKLOAD_ANSWERS}")]
    WorkloadStandingChoice,
    /// "Always allow" on a tool whose standing allow warns, asked without
    /// the person's acknowledgement of the warning, which this carries;
    /// nothing was decided.
    #[error("{0}")]
    StandingAllowWarning(String),
    /// "Always allow" or "always deny" on a card no standing choice
    /// answers; nothing was decided.
    #[error("{0}")]
    EachCall(String),
    /// An answer to an environment's review by someone who is not its
    /// reviewer, or may not review their own run (Carbon Forge ADR-0217
    /// D3.9), or to a team's `host-admin` step by someone who is not the
    /// team's owner or an admin; nothing was decided.
    #[error("{0}")]
    NotReviewer(String),
    /// A yes to a card that only its person, signed in on the web, answers;
    /// nothing was decided.
    #[error("{0}")]
    WebOnly(String),
    #[error("approval store: {0}")]
    Repository(#[from] RepositoryError),
}

/// A call the gate is asked about.
#[derive(Debug, Clone)]
pub struct GatedCall<'a> {
    pub tenant_id: &'a TenantId,
    /// The execution's initiating user, if any.
    pub user_sub: Option<&'a str>,
    pub execution_id: ExecutionId,
    pub agent_id: AgentId,
    pub tool_name: &'a str,
    pub arguments: &'a Value,
    pub security_context_name: &'a str,
    /// The Zaru conversation the call was made in, from the call's
    /// `_meta.conversation_id` when its session has no execution record;
    /// none for a call no conversation started (ADR-126, Update of
    /// 2026-10-07 (2), clauses 1 and 2).
    pub conversation_id: Option<&'a str>,
    /// The profile the call carries: the run's, or a conversation call's
    /// `_meta.profile`; none for a call on raw bindings (AEGIS ADR-140 D9).
    /// A standing choice matches only calls carrying the profile it was made
    /// in, and one made on raw bindings only raw-binding calls.
    pub profile_id: Option<uuid::Uuid>,
    /// The other profiles the call is bounded by beside `profile_id` (AEGIS
    /// ADR-140 Updates, 2026-12-13, D-b revised item 4 (d)), recorded on
    /// the request so it says what governed the call; the approved re-run
    /// acts under them too.
    pub profile_bounds: &'a [uuid::Uuid],
    /// The conversation's choice of bindings, its `_meta.contexts` as the
    /// invoke route admitted it (AEGIS ADR-132 S11a), for a call of a
    /// session with no execution record and no profile; none for a call of
    /// an execution with a record, for a call on a profile, and for a call
    /// that carried none (AEGIS ADR-126, Update of 2026-10-14, clause 1).
    /// The approved re-run acts under it.
    pub contexts: Option<Value>,
    /// What the tool declares to the gate: its binding argument and its
    /// summary's arguments (ADR-126, Update of 2026-10-04, clause 1).
    pub contract: ApprovalContract,
    /// For a workflow run's call, how its registered manifest version
    /// decides it (AEGIS ADR-164, Update of 2026-12-16, item 3); none for a
    /// call no workflow run made. A run's call is decided by it alone: a
    /// person's standing choice is never consulted for it.
    pub run_approval: Option<RunApproval>,
    /// The workload the call acts for, its session's or its run's (AEGIS
    /// ADR-164 P4): recorded on the request, whose card the tenant's
    /// approvers answer. No person's standing choice is consulted for it; a
    /// run's call still follows its manifest version. `None` for a person's
    /// call.
    pub workload: Option<&'a crate::domain::workload_identity_exchange::WorkloadInitiator>,
    /// The scopes of the API key behind the call, its session's or its run's
    /// (aa ITEM-417): recorded on the request, whose approved re-run carries
    /// them. `None` when no key is behind it.
    pub key_scopes: Option<&'a [String]>,
}

/// How a workflow run's registered manifest version decides its call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunApproval {
    pub approval: crate::domain::workflow::StepApproval,
    pub workflow_id: String,
    pub version: String,
}

/// A call's choice of bindings as a stored call keeps it (AEGIS ADR-126,
/// Update of 2026-10-14, clause 1): the `contexts` object ADR-132 S11a
/// admits, each server naming `null` or the list of its chosen binding ids
/// in the person's order (a one-element list means the bare id). Read back
/// by [`ExecutionContexts::from_value`] it is the same choice.
pub fn stored_contexts(contexts: &ExecutionContexts) -> Value {
    Value::Object(
        contexts
            .servers()
            .filter_map(|(server, choice)| {
                let value = match choice {
                    ServerChoice::Bindings(ids) => Value::Array(
                        ids.iter()
                            .map(|id| Value::String(id.0.to_string()))
                            .collect(),
                    ),
                    ServerChoice::None => Value::Null,
                    // A server the call named nothing for is left out, so
                    // the re-run takes the grant path for it as the call did.
                    ServerChoice::NotGiven => return None,
                };
                Some((server.to_string(), value))
            })
            .collect(),
    )
}

/// What the dispatch path does with a gated call.
#[derive(Debug, Clone, PartialEq)]
pub enum GateOutcome {
    /// An "always allow" policy matched: run the call; its `auto_allowed`
    /// row is `approval_id`, whose outcome the caller records.
    Proceed { approval_id: ToolApprovalId },
    /// Stored as pending: return `result` (`approval_pending`) at once.
    Pending { result: Value },
    /// An "always deny" policy matched: return `result` (`auto_denied`) at
    /// once; the call never runs.
    Denied { result: Value },
}

/// Runs a stored call through the dispatch stages after the gate, with the
/// stored arguments, as the request's user. Implemented by the tool
/// invocation service.
/// What a gated call holds outside its stored request while it waits, such
/// as the value of a secret's write, which is never stored with the request:
/// discarded when the request is settled without running (denied, refused
/// by a standing deny, or expired), on whichever node settles it, and swept
/// when it outlives its request.
#[async_trait]
pub trait HeldValues: Send + Sync {
    async fn discard(&self, request: &ToolApprovalRequest);
    /// Drop what `tenant`'s calls still hold past their time, as of `now`.
    async fn sweep(&self, tenant: &TenantId, now: DateTime<Utc>);
}

/// How far back the sweep looks for tenants whose calls may have held
/// something: past a request's time to wait, with room for retries.
const HELD_SWEEP_LOOKBACK_HOURS: i64 = PENDING_APPROVAL_TTL_HOURS + 96;

#[async_trait]
pub trait ApprovedCallRunner: Send + Sync {
    async fn run_approved_call(&self, request: &ToolApprovalRequest) -> Result<Value, String>;

    /// The outcome of an approved call whose node was replaced before it
    /// recorded one, told from what the call left behind. It is never simply
    /// run again. None when that cannot be told yet: it is asked again.
    async fn take_up_lost_call(
        &self,
        _request: &ToolApprovalRequest,
    ) -> Option<Result<Value, String>> {
        Some(Err(OUTCOME_NOT_KNOWN.to_string()))
    }

    /// Whether this member may not run the approved call `request`, though
    /// another member may (AEGIS ADR-157 D6, Placement: a step that rolls a
    /// host is never run from that host). Such a call is left for another
    /// member, and nothing of it is run here.
    async fn is_for_another_member(&self, _request: &ToolApprovalRequest) -> bool {
        false
    }

    /// The person's connections the run of a waiting call may act through,
    /// for its card to name: those its choice holds for the remote server its
    /// tool belongs to, empty where that names none. `None` for a tool of no
    /// remote server, and where the choice cannot be read.
    async fn connections_of(
        &self,
        _request: &ToolApprovalRequest,
    ) -> Option<Vec<crate::domain::credential::CredentialBindingId>> {
        None
    }

    /// Whether the connection `request`'s card named is still for what the
    /// card showed of it. An "always" is kept only while it is.
    async fn still_as_on_its_card(&self, _request: &ToolApprovalRequest) -> bool {
        true
    }
}

/// What a lost call that left no record of itself is answered with, on the
/// person's card and to its run.
pub const OUTCOME_NOT_KNOWN: &str = "The AEGIS node that ran this was replaced before it wrote \
     down the outcome. Whether it finished is not known, and it was not run again. Look at what \
     it changes before you ask for it again.";

/// How often each node looks for allowed calls no node holds.
pub const TAKE_UP_INTERVAL: Duration = Duration::from_secs(3);

/// How often the node that runs an approved call says so again, well within
/// [`RUN_LEASE_SECONDS`].
const HOLD_INTERVAL: Duration = Duration::from_secs(20);

/// How long a member does not take back a call it left for another: several
/// looks of every other member ([`TAKE_UP_INTERVAL`]). After it the member
/// looks at the call again, and answers it when no member is left that may
/// run it.
const LEFT_FOR_OTHERS: Duration = Duration::from_secs(30);

fn held_until() -> DateTime<Utc> {
    Utc::now() + chrono::Duration::seconds(RUN_LEASE_SECONDS)
}

pub struct ToolApprovalService {
    repo: Arc<dyn ToolApprovalRepository>,
    event_bus: Arc<EventBus>,
    /// The remote servers' former names (Carbon Forge ADR-0198, Update of
    /// 2026-10-21, R3 step 1): a policy stored for a tool by a former name
    /// of its server answers the call of the server's own tool.
    former_names: crate::domain::node_config::FormerNames,
    /// What gated calls hold outside their stored requests.
    held: Option<Arc<dyn HeldValues>>,
    /// Who answers a workload's call (AEGIS ADR-164, Update of 2026-12-16, item 4); unset, no one does.
    workload_approvers: Option<Arc<dyn WorkloadApprovers>>,
    /// The calls this member left for another, and when
    /// ([`ApprovedCallRunner::is_for_another_member`]).
    left: parking_lot::Mutex<std::collections::HashMap<ToolApprovalId, tokio::time::Instant>>,
}

impl ToolApprovalService {
    pub fn new(repo: Arc<dyn ToolApprovalRepository>, event_bus: Arc<EventBus>) -> Self {
        Self {
            repo,
            event_bus,
            former_names: Default::default(),
            held: None,
            workload_approvers: None,
            left: Default::default(),
        }
    }

    /// Who answers a workload's call (AEGIS ADR-164, Update of 2026-12-16, item 4).
    pub fn with_workload_approvers(mut self, approvers: Arc<dyn WorkloadApprovers>) -> Self {
        self.workload_approvers = Some(approvers);
        self
    }

    /// Whether `user_sub` is one of the people who answer `tenant`'s cards: a
    /// team's owner or an admin now, a personal workspace's person. A role
    /// that cannot be read is none.
    pub async fn is_approver(&self, tenant: &TenantId, user_sub: &str) -> bool {
        self.answers_workloads(tenant, user_sub).await
    }

    /// Whether `caller` answers the Human gates of the runs `tenant`'s
    /// workloads started: the same people as their gated calls (AEGIS
    /// ADR-141, Update of 2026-12-31 on the gate of a workload's run), and
    /// only as a person. An operator answers a gate by
    /// [`crate::domain::gate_answer::may_answer_gate`].
    pub async fn answers_workload_gates(
        &self,
        tenant: &TenantId,
        caller: &crate::domain::iam::UserIdentity,
    ) -> bool {
        use crate::domain::iam::IdentityKind;
        matches!(
            caller.identity_kind,
            IdentityKind::ConsumerUser { .. } | IdentityKind::TenantUser { .. }
        ) && self.is_approver(tenant, &caller.sub).await
    }

    /// Whether `user_sub` answers `tenant`'s workloads' calls.
    async fn answers_workloads(&self, tenant: &TenantId, user_sub: &str) -> bool {
        match &self.workload_approvers {
            Some(approvers) => approvers.may_answer(tenant, user_sub).await,
            None => false,
        }
    }

    /// What gated calls hold outside their stored requests, discarded when
    /// a request is settled without running.
    pub fn with_held_values(mut self, held: Arc<dyn HeldValues>) -> Self {
        self.held = Some(held);
        self
    }

    async fn discard_held(&self, request: &ToolApprovalRequest) {
        if let Some(held) = &self.held {
            held.discard(request).await;
        }
    }

    /// Wire in the remote servers' former names (Carbon Forge ADR-0198,
    /// Update of 2026-10-21, R3 step 1).
    pub fn with_former_names(
        mut self,
        former_names: crate::domain::node_config::FormerNames,
    ) -> Self {
        self.former_names = former_names;
        self
    }

    /// The gate (ADR-126 D2), for a call of a gated tool.
    pub async fn gate(&self, call: GatedCall<'_>) -> Result<GateOutcome, ToolApprovalError> {
        self.gate_with_refusals_of(call, &[]).await
    }

    /// [`Self::gate`] for a call that does what other gated calls do too: a
    /// standing refusal of any of `others`, each a tool and its binding, ends
    /// it as one of its own does, whatever its own standing choice says. A
    /// standing allow of theirs is not its allow.
    pub async fn gate_with_refusals_of(
        &self,
        call: GatedCall<'_>,
        others: &[(String, Option<String>)],
    ) -> Result<GateOutcome, ToolApprovalError> {
        let user_sub = call
            .user_sub
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolApprovalError::RequiresUser(call.tool_name.to_string()))?;
        let binding_id = call.contract.binding_of(call.arguments);
        let now = Utc::now();
        // Carbon Forge ADR-0198, Update of 2026-10-21, R3 step 1: the tool by
        // its server's own name first, then by each former name of it. A
        // workflow run's call is decided by its manifest, never by a
        // person's standing choice (AEGIS ADR-164, Update of 2026-12-16).
        let mut policy = None;
        // A workload's own call has no manifest and no person, so no
        // person's standing choice admits it either (AEGIS ADR-164 P4).
        let spellings = if call.run_approval.is_some()
            || !crate::domain::tool_approval::takes_standing_choice(call.tool_name)
            || call.workload.is_some()
        {
            Vec::new()
        } else {
            self.former_names.spellings(call.tool_name)
        };
        for tool_name in spellings {
            policy = self
                .repo
                .find_active_policy(
                    call.tenant_id,
                    user_sub,
                    &tool_name,
                    binding_id.as_deref(),
                    call.profile_id,
                )
                .await?;
            if policy.is_some() {
                break;
            }
        }
        if call.run_approval.is_none() && call.workload.is_none() {
            for (tool_name, binding_id) in others {
                for tool_name in self.former_names.spellings(tool_name) {
                    let refusal = self
                        .repo
                        .find_active_policy(
                            call.tenant_id,
                            user_sub,
                            &tool_name,
                            binding_id.as_deref(),
                            call.profile_id,
                        )
                        .await?
                        .filter(|p| p.effect == ToolApprovalPolicyEffect::Deny);
                    policy = refusal.or(policy);
                }
            }
        }
        // AEGIS ADR-139 N9: the schedule whose run made the call, from the
        // run's record, as the conversation is.
        let schedule_id = self.repo.schedule_of_run(call.execution_id).await?;
        let mut request = ToolApprovalRequest {
            key_scopes: call.key_scopes.map(<[String]>::to_vec),
            id: ToolApprovalId::new(),
            tenant_id: call.tenant_id.clone(),
            user_sub: user_sub.to_string(),
            execution_id: call.execution_id,
            agent_id: call.agent_id,
            tool_name: call.tool_name.to_string(),
            arguments: call.arguments.clone(),
            summary: call.contract.summarize(call.tool_name, call.arguments),
            binding_id,
            security_context_name: call.security_context_name.to_string(),
            conversation_id: call.conversation_id.map(str::to_string),
            schedule_id,
            schedule_name: None,
            profile_id: call.profile_id,
            contexts: call.contexts,
            workload_initiator: call.workload.cloned(),
            policy_id: None,
            status: ToolApprovalStatus::Pending,
            created_at: now,
            decided_at: None,
            decided_by: None,
            result: None,
            error: None,
            profile_bounds: call.profile_bounds.to_vec(),
            admitted_by: None,
            // AEGIS ADR-151 P2: the version the call carries, where its
            // tool declares the argument holding one.
            precondition: call.contract.precondition_of(call.arguments),
        };
        // A workflow's `tool_call` is stored as its step, `tool` and `args`;
        // its person reads the arguments the tool is called with.
        if request.is_workflow_tool_call() {
            let args = &call.arguments["args"];
            request.summary = call.contract.summarize(call.tool_name, args);
            request.precondition = call.contract.precondition_of(args);
        }
        if let Some(run) = call
            .run_approval
            .as_ref()
            .filter(|run| run.approval == crate::domain::workflow::StepApproval::Unattended)
            .filter(|_| call.tool_name != crate::domain::tool_approval::SPOKE_REGISTER_TOOL)
        {
            request.status = ToolApprovalStatus::AutoAllowed;
            request.decided_at = Some(now);
            request.admitted_by = Some(AdmittedBy {
                workflow_id: run.workflow_id.clone(),
                version: run.version.clone(),
            });
            self.repo.insert_request(&request).await?;
            tracing::info!(
                approval_id = %request.id,
                tool_name = %request.tool_name,
                workflow_id = %run.workflow_id,
                version = %run.version,
                "Gated tool call of a workflow run allowed: its manifest declares it unattended"
            );
            return Ok(GateOutcome::Proceed {
                approval_id: request.id,
            });
        }
        if let Some(policy) = policy
            .as_ref()
            .filter(|p| p.effect == ToolApprovalPolicyEffect::Deny)
        {
            request.status = ToolApprovalStatus::AutoDenied;
            request.policy_id = Some(policy.id);
            request.decided_at = Some(now);
            self.repo.insert_request(&request).await?;
            self.discard_held(&request).await;
            tracing::info!(
                approval_id = %request.id,
                policy_id = %policy.id,
                tool_name = %request.tool_name,
                "Gated tool call refused by the user's always-deny policy"
            );
            return Ok(GateOutcome::Denied {
                result: serde_json::json!({
                    "status": ToolApprovalStatus::AutoDenied.as_str(),
                    "approval_id": request.id.to_string(),
                    "summary": request.summary,
                    "tenant": request.tenant_id.as_str(),
                }),
            });
        }
        if let Some(policy) = policy {
            request.status = ToolApprovalStatus::AutoAllowed;
            request.policy_id = Some(policy.id);
            request.decided_at = Some(now);
            self.repo.insert_request(&request).await?;
            tracing::info!(
                approval_id = %request.id,
                policy_id = %policy.id,
                tool_name = %request.tool_name,
                "Gated tool call allowed by the user's always-allow policy"
            );
            return Ok(GateOutcome::Proceed {
                approval_id: request.id,
            });
        }
        self.ask(&request).await?;
        Ok(GateOutcome::Pending {
            // The tenant the call will act in, so the caller sees which
            // workspace its session is in before anyone answers (ITEM-1306).
            result: serde_json::json!({
                "status": "approval_pending",
                "approval_id": request.id.to_string(),
                "summary": request.summary,
                "tenant": request.tenant_id.as_str(),
            }),
        })
    }

    /// Store the pending `request` and say that it waits.
    async fn ask(&self, request: &ToolApprovalRequest) -> Result<(), ToolApprovalError> {
        self.repo.insert_request(request).await?;
        tracing::info!(
            approval_id = %request.id,
            tool_name = %request.tool_name,
            execution_id = %request.execution_id,
            "Gated tool call stored pending its user's approval"
        );
        self.event_bus
            .publish_mcp_event(MCPToolEvent::ApprovalRequested {
                approval_id: request.id,
                execution_id: request.execution_id,
                agent_id: request.agent_id,
                tenant_id: request.tenant_id.clone(),
                user_sub: request.user_sub.clone(),
                tool_name: request.tool_name.clone(),
                summary: request.summary.clone(),
                requested_at: request.created_at,
            });
        Ok(())
    }

    /// Ask about the call of `answered` once more, with `arguments` as they
    /// stand now: what its yes was for has changed, so that call was not made.
    /// The new request waits for an answer of its own. No standing choice is
    /// looked at, because the person is being told of a change.
    pub async fn ask_again(
        &self,
        answered: &ToolApprovalRequest,
        arguments: Value,
        contract: &ApprovalContract,
    ) -> Result<ToolApprovalId, ToolApprovalError> {
        let request = ToolApprovalRequest {
            id: ToolApprovalId::new(),
            summary: contract.summarize(&answered.tool_name, &arguments),
            binding_id: contract.binding_of(&arguments),
            precondition: contract.precondition_of(&arguments),
            arguments,
            policy_id: None,
            admitted_by: None,
            status: ToolApprovalStatus::Pending,
            created_at: Utc::now(),
            decided_at: None,
            decided_by: None,
            result: None,
            error: None,
            ..answered.clone()
        };
        self.ask(&request).await?;
        Ok(request.id)
    }

    /// Record what an allowed call returned.
    pub async fn record_outcome(
        &self,
        id: ToolApprovalId,
        outcome: &Result<Value, String>,
    ) -> Result<(), ToolApprovalError> {
        match outcome {
            Ok(value) => self.repo.record_outcome(id, Some(value), None).await?,
            Err(error) => self.repo.record_outcome(id, None, Some(error)).await?,
        }
        Ok(())
    }

    /// One request, whole, if it is `user_sub`'s in `tenant_id`: by the
    /// predicate the user's list selects by, checked before anything is
    /// opened. Anyone else is answered [`ToolApprovalError::NotFound`], as
    /// for a request that does not exist.
    pub async fn get_for_user(
        &self,
        id: ToolApprovalId,
        tenant_id: &TenantId,
        user_sub: &str,
    ) -> Result<ToolApprovalRequest, ToolApprovalError> {
        if let Some(request) = self
            .repo
            .find_request_for_user(id, tenant_id, user_sub)
            .await?
        {
            return Ok(request);
        }
        // AEGIS ADR-164, Update of 2026-12-16, item 4: a workload's call is read by the tenant's
        // approvers, and so is a person's change to a team's secret (AEGIS ADR-166 R4). The
        // owner's read above opens nothing for them.
        if self.answers_workloads(tenant_id, user_sub).await {
            if let Some(request) = self.repo.find_request(id).await? {
                if request.is_answered_by_approvers() && &request.tenant_id == tenant_id {
                    return Ok(request);
                }
            }
        }
        Err(ToolApprovalError::NotFound)
    }

    /// All of one user's requests, newest first.
    pub async fn list_for_user(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
        status: Option<ToolApprovalStatus>,
    ) -> Result<Vec<ToolApprovalRequest>, ToolApprovalError> {
        self.page_for_user(tenant_id, user_sub, status, RequestPage::ALL)
            .await
    }

    /// One page of one user's requests, newest first: only that page is
    /// read and opened.
    pub async fn page_for_user(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
        status: Option<ToolApprovalStatus>,
        page: RequestPage,
    ) -> Result<Vec<ToolApprovalRequest>, ToolApprovalError> {
        // AEGIS ADR-164, Update of 2026-12-16, item 4: an approver of the tenant also sees its
        // workloads' calls, and in a team its people's secret changes (AEGIS ADR-166 R4).
        let workloads = self.answers_workloads(tenant_id, user_sub).await;
        Ok(self
            .repo
            .list_requests_for_user(
                tenant_id,
                user_sub,
                workloads,
                status,
                page,
                RequestFields::Whole,
            )
            .await?)
    }

    /// One page of one user's requests as the request list shows them
    /// ([`RequestFields::Listed`]): a settled request's arguments, contexts
    /// and result are left out and not decrypted, and are read by the
    /// request's id ([`Self::get_for_user`]).
    pub async fn listing_for_user(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
        status: Option<ToolApprovalStatus>,
        page: RequestPage,
    ) -> Result<Vec<ToolApprovalRequest>, ToolApprovalError> {
        let workloads = self.answers_workloads(tenant_id, user_sub).await;
        Ok(self
            .repo
            .list_requests_for_user(
                tenant_id,
                user_sub,
                workloads,
                status,
                page,
                RequestFields::Listed,
            )
            .await?)
    }

    /// One page of every user's requests: an operator's read (ADR-126 D4).
    pub async fn list_all(
        &self,
        status: Option<ToolApprovalStatus>,
        page: RequestPage,
    ) -> Result<Vec<ToolApprovalRequest>, ToolApprovalError> {
        Ok(self.repo.list_requests(status, page).await?)
    }

    /// The user's answer (ADR-126 D4). Only the request's own user reaches
    /// it; anyone else is answered [`ToolApprovalError::NotFound`]. "Always
    /// allow" on a tool whose standing allow warns is refused here: it needs
    /// [`Self::decide_acknowledging`].
    pub async fn decide(
        &self,
        id: ToolApprovalId,
        tenant_id: &TenantId,
        user_sub: &str,
        decision: ToolApprovalDecision,
        runner: &dyn ApprovedCallRunner,
    ) -> Result<ToolApprovalRequest, ToolApprovalError> {
        self.decide_acknowledging(id, tenant_id, user_sub, decision, false, runner)
            .await
    }

    /// The user's answer, `acknowledged_warning` saying whether they were
    /// shown the warning of a standing allow for the request's tool
    /// ([`standing_allow_warning`]). "Always allow" on a tool that has one
    /// is refused with it, deciding nothing, unless it was acknowledged.
    ///
    /// [`standing_allow_warning`]: crate::domain::tool_approval::standing_allow_warning
    pub async fn decide_acknowledging(
        &self,
        id: ToolApprovalId,
        tenant_id: &TenantId,
        user_sub: &str,
        decision: ToolApprovalDecision,
        acknowledged_warning: bool,
        runner: &dyn ApprovedCallRunner,
    ) -> Result<ToolApprovalRequest, ToolApprovalError> {
        self.decide_signed_in(
            id,
            tenant_id,
            user_sub,
            decision,
            acknowledged_warning,
            false,
            runner,
        )
        .await
    }

    /// [`Self::decide_acknowledging`], `on_the_web` saying whether the person
    /// answers signed in on the web. A yes to a provider's reads is refused
    /// without it.
    #[allow(clippy::too_many_arguments)]
    pub async fn decide_signed_in(
        &self,
        id: ToolApprovalId,
        tenant_id: &TenantId,
        user_sub: &str,
        decision: ToolApprovalDecision,
        acknowledged_warning: bool,
        on_the_web: bool,
        runner: &dyn ApprovedCallRunner,
    ) -> Result<ToolApprovalRequest, ToolApprovalError> {
        let request = self.get_for_user(id, tenant_id, user_sub).await?;
        let of_reads = request.tool_name == crate::domain::tool_approval::PROVIDER_READS_TOOL;
        // It lets the asked person's own credential be used, so nobody else
        // answers it, an approver of the workspace included.
        if of_reads && request.user_sub != user_sub {
            return Err(ToolApprovalError::NotFound);
        }
        if decision.policy_effect().is_some()
            && !crate::domain::tool_approval::takes_standing_choice(&request.tool_name)
        {
            let sentence = if request.tool_name == ENVIRONMENT_ENTER_TOOL {
                crate::domain::tool_approval::REVIEW_IS_EACH_RUN
            } else if of_reads {
                crate::domain::tool_approval::READS_ARE_CONFIRMED_ONCE
            } else if request.tool_name == crate::domain::tool_approval::SPOKE_REGISTER_TOOL {
                crate::domain::tool_approval::SPOKE_KEY_IS_EACH_CALL
            } else {
                crate::domain::tool_approval::CONSENT_IS_EACH_CALL
            };
            return Err(ToolApprovalError::EachCall(sentence.to_string()));
        }
        if of_reads && decision.runs_the_call() && !on_the_web {
            return Err(ToolApprovalError::WebOnly(
                crate::domain::tool_approval::READS_ARE_CONFIRMED_ON_THE_WEB.to_string(),
            ));
        }
        // Carbon Forge ADR-0217 D3.9: a run enters an environment on the
        // answer of one of its reviewers, who is still an approver of the
        // workspace, and not on its own person's where that is prevented.
        if request.tool_name == ENVIRONMENT_ENTER_TOOL {
            if !self.answers_workloads(tenant_id, user_sub).await {
                return Err(ToolApprovalError::NotReviewer(
                    "Only a reviewer of this environment who may answer this workspace's workloads answers this.".to_string(),
                ));
            }
            let starter = (!request.is_workloads()).then_some(request.user_sub.as_str());
            if let Some(refusal) = crate::domain::deploy_environment::review_refusal(
                &request.arguments,
                starter,
                user_sub,
            ) {
                return Err(ToolApprovalError::NotReviewer(refusal));
            }
        }
        // ADR-111 clause 8: a team's `host-admin` step runs on the yes of a
        // person who is the team's owner or an admin now, each time. A role
        // that cannot be read is none.
        if request.is_team_host_admin_step() {
            if !self.answers_workloads(tenant_id, user_sub).await {
                return Err(ToolApprovalError::NotReviewer(
                    crate::domain::tool_approval::HOST_ADMIN_STEP_IS_A_MANAGERS.to_string(),
                ));
            }
            if decision.policy_effect().is_some() {
                return Err(ToolApprovalError::EachCall(
                    crate::domain::tool_approval::HOST_ADMIN_STEP_IS_EACH_RUN.to_string(),
                ));
            }
        }
        // AEGIS ADR-164, Update of 2026-12-16, items 3 and 4: a workload's
        // call is answered by the tenant's approvers alone, never by the
        // workload, and each time: no person's standing choice admits it, so
        // an "always" would be stored and never read.
        if request.is_workloads() {
            if !self.answers_workloads(tenant_id, user_sub).await {
                return Err(ToolApprovalError::NotFound);
            }
            if decision.policy_effect().is_some() {
                return Err(ToolApprovalError::WorkloadStandingChoice);
            }
        }
        // AEGIS ADR-166 R4: a team's manager answers another person's change
        // to a team's secret each time. A standing choice is stored for the
        // call's own person, so it is theirs alone to make.
        if request.is_team_secret_change()
            && request.user_sub != user_sub
            && decision.policy_effect().is_some()
        {
            return Err(ToolApprovalError::EachCall(
                crate::domain::tool_approval::TEAM_SECRET_IS_EACH_CALL.to_string(),
            ));
        }
        if decision.policy_effect() == Some(ToolApprovalPolicyEffect::Allow)
            && !acknowledged_warning
        {
            if let Some(warning) = request.standing_allow_warning() {
                return Err(ToolApprovalError::StandingAllowWarning(warning));
            }
        }
        let now = Utc::now();
        match request.status {
            ToolApprovalStatus::Pending if request.is_stale(now) => {
                if let Some(expired) = self
                    .repo
                    .decide_pending(id, ToolApprovalStatus::Expired, None, now)
                    .await?
                {
                    self.publish_decided(&expired);
                }
                self.discard_held(&request).await;
                return Err(ToolApprovalError::Expired);
            }
            ToolApprovalStatus::Pending => {}
            ToolApprovalStatus::Expired => return Err(ToolApprovalError::Expired),
            decided => return Err(ToolApprovalError::AlreadyDecided(decided)),
        }

        // The pending row is claimed before anything runs, so two answers
        // never both run the call.
        let Some(mut decided) = self
            .repo
            .decide_pending(id, decision.status(), Some(user_sub), now)
            .await?
        else {
            let current = self.get_for_user(id, tenant_id, user_sub).await?;
            return Err(match current.status {
                ToolApprovalStatus::Expired => ToolApprovalError::Expired,
                status => ToolApprovalError::AlreadyDecided(status),
            });
        };
        self.publish_decided(&decided);
        if !decision.runs_the_call() {
            self.discard_held(&decided).await;
        }

        // An "always" is for what its card showed; where that is another by
        // now, the answer is for this one call.
        let allows = decision.policy_effect() == Some(ToolApprovalPolicyEffect::Allow);
        let mut kept = !allows || runner.still_as_on_its_card(&decided).await;
        if let Some(effect) = decision.policy_effect().filter(|_| kept) {
            let policy = ToolApprovalPolicy {
                id: ToolApprovalPolicyId::new(),
                tenant_id: decided.tenant_id.clone(),
                user_sub: decided.user_sub.clone(),
                tool_name: decided.tool_name.clone(),
                binding_id: decided.binding_id.clone(),
                // AEGIS ADR-140 D9: the choice is the profile's the call
                // carried, or the raw bindings' when it carried none.
                profile_id: decided.profile_id,
                effect,
                created_at: now,
                created_by: user_sub.to_string(),
                revoked_at: None,
            };
            self.repo.insert_policy(&policy).await?;
            // Asked again: a change that ended the standing choices of the
            // connection just before this one was stored did not end it.
            if allows && !runner.still_as_on_its_card(&decided).await {
                self.repo
                    .revoke_policy(policy.id, &policy.tenant_id, &policy.user_sub, Utc::now())
                    .await?;
                kept = false;
            }
        }

        if decision.runs_the_call() {
            // AEGIS ADR-157 D6, Placement: the answer reaches whichever
            // member the person's request did. A call that member may not
            // run is left for one that may, and its run reads the outcome
            // from there.
            if runner.is_for_another_member(&decided).await {
                self.leave_for_another(decided.id).await?;
                return Ok(decided);
            }
            let mut outcome = self
                .holding(decided.id, runner.run_approved_call(&decided))
                .await;
            if !kept {
                outcome = told_not_kept(outcome);
            }
            self.record_outcome(decided.id, &outcome).await?;
            match outcome {
                Ok(value) => decided.result = Some(value),
                Err(error) => decided.error = Some(error),
            }
        }
        Ok(decided)
    }

    pub async fn list_policies(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
    ) -> Result<Vec<ToolApprovalPolicy>, ToolApprovalError> {
        Ok(self.repo.list_active_policies(tenant_id, user_sub).await?)
    }

    pub async fn revoke_policy(
        &self,
        id: ToolApprovalPolicyId,
        tenant_id: &TenantId,
        user_sub: &str,
    ) -> Result<(), ToolApprovalError> {
        if self
            .repo
            .revoke_policy(id, tenant_id, user_sub, Utc::now())
            .await?
        {
            Ok(())
        } else {
            Err(ToolApprovalError::NotFound)
        }
    }

    /// Revoke every standing choice the user made in `profile_id`, as
    /// deleting that profile does (AEGIS ADR-140 D9); how many were revoked.
    pub async fn revoke_profile_policies(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
        profile_id: uuid::Uuid,
    ) -> Result<u64, ToolApprovalError> {
        Ok(self
            .repo
            .revoke_profile_policies(tenant_id, user_sub, profile_id, Utc::now())
            .await?)
    }

    /// `call`, the run of the approved call `id`, held for this node until
    /// it ends.
    async fn holding<T>(
        &self,
        id: ToolApprovalId,
        call: impl std::future::Future<Output = T> + Send,
    ) -> T {
        tokio::pin!(call);
        loop {
            tokio::select! {
                outcome = &mut call => return outcome,
                () = tokio::time::sleep(HOLD_INTERVAL) => {
                    if let Err(e) = self.repo.hold_run(id, held_until()).await {
                        tracing::warn!(approval_id = %id, error = %e, "An approved call could not be held for this node");
                    }
                }
            }
        }
    }

    /// Leave the approved call `id`, of which this member has run nothing,
    /// for a member that may run it. This member does not take it back for
    /// [`LEFT_FOR_OTHERS`].
    async fn leave_for_another(&self, id: ToolApprovalId) -> Result<(), ToolApprovalError> {
        // Noted before the row is let go: this member's own look may come
        // first.
        self.left.lock().insert(id, tokio::time::Instant::now());
        Ok(self.repo.pass_run(id, Utc::now()).await?)
    }

    /// The calls this member left for another within [`LEFT_FOR_OTHERS`].
    fn left_lately(&self) -> Vec<ToolApprovalId> {
        let mut left = self.left.lock();
        left.retain(|_, at| at.elapsed() < LEFT_FOR_OTHERS);
        left.keys().copied().collect()
    }

    /// Leave the allowed call `id` for the first member that looks
    /// ([`Self::take_up_lost_runs`]), so that no caller's own request has to
    /// last as long as the call.
    pub async fn queue_run(&self, id: ToolApprovalId) -> Result<(), ToolApprovalError> {
        Ok(self.repo.queue_run(id, Utc::now()).await?)
    }

    /// Take the allowed calls no node holds, each by one member, and settle
    /// each on a task of its own: one no node began is run, and `runner` tells
    /// the outcome of any other. Each task answers whether it recorded one.
    pub async fn take_up_lost_runs(
        self: &Arc<Self>,
        runner: &Arc<dyn ApprovedCallRunner>,
    ) -> Result<Vec<tokio::task::JoinHandle<bool>>, ToolApprovalError> {
        let mut settling = Vec::new();
        loop {
            // Never a call this member left for another a moment ago.
            let left = self.left_lately();
            let taken = self.repo.take_lost_run(Utc::now(), held_until(), &left);
            let Some(lost) = taken.await? else {
                break;
            };
            let (service, runner) = (self.clone(), runner.clone());
            settling.push(tokio::spawn(async move {
                service.settle(lost, runner.as_ref()).await
            }));
        }
        Ok(settling)
    }

    async fn settle(&self, lost: LostRun, runner: &dyn ApprovedCallRunner) -> bool {
        let LostRun { request, started } = lost;
        let outcome = if started {
            tracing::warn!(
                approval_id = %request.id,
                tool_name = %request.tool_name,
                "An approved call's node is gone; its outcome is told from its records"
            );
            self.holding(request.id, runner.take_up_lost_call(&request))
                .await
        } else {
            if runner.is_for_another_member(&request).await {
                if let Err(e) = self.leave_for_another(request.id).await {
                    tracing::warn!(approval_id = %request.id, error = %e, "A call this member may not run could not be left for another");
                }
                return false;
            }
            let run = runner.run_approved_call(&request);
            Some(self.holding(request.id, run).await)
        };
        let Some(outcome) = outcome else {
            return false;
        };
        match self.record_outcome(request.id, &outcome).await {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(approval_id = %request.id, error = %e, "The outcome of a call taken up could not be recorded");
                false
            }
        }
    }

    /// Expire every request pending since before `now` minus 72 hours;
    /// returns how many were expired.
    pub async fn expire_stale(&self, now: DateTime<Utc>) -> Result<usize, ToolApprovalError> {
        let cutoff = now - chrono::Duration::hours(PENDING_APPROVAL_TTL_HOURS);
        let expired = self.repo.expire_pending_before(cutoff, now).await?;
        for request in &expired {
            self.publish_decided(request);
            self.discard_held(request).await;
        }
        Ok(expired.len())
    }

    /// One expiry sweep: [`Self::expire_stale`] now, as the
    /// `tool-approval-expiry` cluster duty runs it every
    /// [`EXPIRY_SWEEP_INTERVAL`] (ADR-152 D2).
    pub async fn sweep_expired(&self) {
        self.sweep_at(Utc::now()).await;
    }

    /// One expiry sweep as of `now`: expire stale requests, dropping what
    /// they held, then drop what any tenant's calls still hold past their
    /// time (an orphan: its request settled without its discard, or never
    /// stored).
    pub async fn sweep_at(&self, now: DateTime<Utc>) {
        match self.expire_stale(now).await {
            Ok(0) => {}
            Ok(n) => tracing::info!(expired = n, "Expired stale tool approval requests"),
            Err(e) => tracing::warn!(error = %e, "Tool approval expiry sweep failed"),
        }
        let Some(held) = &self.held else {
            return;
        };
        let since = now - chrono::Duration::hours(HELD_SWEEP_LOOKBACK_HOURS);
        match self.repo.tenants_with_requests_since(since).await {
            Ok(tenants) => {
                for tenant in tenants {
                    held.sweep(&tenant, now).await;
                }
            }
            Err(e) => tracing::warn!(error = %e, "Held values sweep could not list tenants"),
        }
    }

    fn publish_decided(&self, request: &ToolApprovalRequest) {
        self.event_bus
            .publish_mcp_event(MCPToolEvent::ApprovalDecided {
                approval_id: request.id,
                execution_id: request.execution_id,
                agent_id: request.agent_id,
                tool_name: request.tool_name.clone(),
                status: request.status,
                decided_by: request.decided_by.clone(),
                decided_at: request.decided_at.unwrap_or_else(Utc::now),
            });
    }
}

#[cfg(test)]
mod lost_run_tests;

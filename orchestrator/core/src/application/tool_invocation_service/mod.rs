// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0

mod agents;
mod app_connections;
#[cfg(test)]
mod approval_gate_tests;
mod approvals;
mod attachment_args;
mod attachments;
mod audit;
#[cfg(test)]
mod chat_turn_and_archive_tests;
mod context_args;
mod discovery;
mod documents;
mod edge_spokes;
mod edge_step_secrets;
#[cfg(test)]
mod enrollment_door_tests;
mod execute;
mod facade;
mod fleet_contexts;
mod gateway;
#[cfg(test)]
mod goal_tests;
mod goals;
mod host_calls;
mod host_state_compare;
mod host_states;
mod identity;
#[cfg(test)]
mod issued_session_tests;
#[cfg(test)]
mod mail_tools_tests;
mod narrowed_runs;
#[cfg(test)]
mod operator_escalation_tests;
mod own_listings;
mod person_listings;
#[cfg(test)]
mod profile_aegis_tests;
mod provider_api_objects;
mod provider_apis;
mod provider_applies;
mod provider_reads;
mod provider_states;
mod provider_turns;
mod pull_requests;
mod repository_args;
mod run_archive;
#[cfg(test)]
mod run_input_tests;
#[cfg(test)]
mod run_record_tests;
mod run_steps;
mod runtime;
mod schedules;
mod secrets;
mod start_refusals;
mod storage;
mod summary;
mod system;
mod tasks;
#[cfg(test)]
mod team_session_tests;
#[cfg(test)]
mod tenant_session_tests;
#[cfg(test)]
mod tests;
mod tree_links;
mod trees;
mod unlanded_runs;
mod workflows;
#[cfg(test)]
mod workload_gate_tests;

pub use facade::{GeneratedImageFile, ImageGenerateAnswer, ImageGenerateError, ImageGenerateStep};
pub use gateway::{ContextToolListing, StaleListing, UnlistedServer};
pub use schedules::{schedule_run_view, schedule_view};
pub use tree_links::{HttpLinkedBlobReader, LinkFailure, LinkedBlobReader, TreeLinks};

use anyhow::Result;
use chrono::Utc;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use crate::application::agent::AgentLifecycleService;
use crate::application::execution::ExecutionService;
use crate::application::nfs_gateway::NfsVolumeRegistry;
use crate::application::ports::{
    AgentActivityPort, ExternalWebToolPort, WorkflowExecutionControlPort,
};
use crate::application::register_workflow::RegisterWorkflowUseCase;
use crate::application::schema_registry::SchemaRegistry;
use crate::application::start_workflow_execution::StartWorkflowExecutionUseCase;
use crate::application::tool_catalog::StandardToolCatalog;
use crate::application::validation_service::ValidationService;
use crate::domain::agent::AgentId;
use crate::domain::dispatch::DispatchAction;
use crate::domain::events::{MCPToolEvent, ViolationType};
use crate::domain::execution::{ExecutionInput, TrajectoryStep};
use crate::domain::fsal::AegisFSAL;
use crate::domain::mcp::{MCPError, PolicyViolation, ToolInputContract, ToolInvocationId};
use crate::domain::repository;
use crate::domain::runtime_registry::StandardRuntimeRegistry;
use crate::domain::seal_session::{EnvelopeVerifier, SealSessionError};
use crate::domain::seal_session_repository::SealSessionRepository;
use crate::domain::security_context::repository::SecurityContextRepository;
use crate::domain::tenant::TenantId;
use crate::domain::validation::extract_json_from_text;
use crate::domain::workflow::{
    ConfidenceWeighting, ConsensusConfig, ConsensusStrategy, TransitionCondition, Workflow,
    WorkflowValidator,
};
use crate::infrastructure::agent_manifest_parser::AgentManifestParser;
use crate::infrastructure::event_bus::EventBus;
use crate::infrastructure::seal::middleware::SealMiddleware;
use crate::infrastructure::seal_gateway_proto::gateway_invocation_service_client::GatewayInvocationServiceClient;
use crate::infrastructure::seal_gateway_proto::{
    FsalMount, InvokeCliRequest, InvokeWorkflowRequest, ListToolsRequest,
};
use crate::infrastructure::tool_router::ToolRouter;
use crate::infrastructure::workflow_parser::WorkflowParser;

const JUDGE_POLL_INTERVAL_MS: u64 = 500;
const COMPACT_JSON_INLINE_LIMIT: usize = 256;
const COMPACT_STRING_PREVIEW_LIMIT: usize = 96;
const COMPACT_ERROR_PREVIEW_LIMIT: usize = 3;
/// The `validation_context` the inner-loop tool judge receives (ADR-049).
const INNER_LOOP_VALIDATION_CONTEXT: &str = "semantic_judge_pre_execution_inner_loop";
/// A string argument of a file tool reaches the tool judge verbatim up to
/// this many characters, and above it as its size, head and tail.
const JUDGE_FILE_ARGUMENT_INLINE_CHARS: usize = 800;
const JUDGE_FILE_ARGUMENT_HEAD_CHARS: usize = 600;
const JUDGE_FILE_ARGUMENT_TAIL_CHARS: usize = 200;
/// A `cmd.run` command reaches the tool judge verbatim up to this many bytes,
/// and above it as its size, head and tail, so no command hides its verb.
const JUDGE_COMMAND_INLINE_BYTES: usize = 4096;
const JUDGE_COMMAND_HEAD_CHARS: usize = 2048;
const JUDGE_COMMAND_TAIL_CHARS: usize = 1024;

#[derive(Debug)]
pub enum ToolInvocationResult {
    Direct(Value),
    DispatchRequired(DispatchAction),
}

/// An inline spec's registration and the receipts that hold one run per
/// idempotency key, for `aegis.workflow.run` (AEGIS ADR-173 U1 to U4), and
/// Zaru's web origin for a run's page.
#[derive(Clone)]
pub struct InlineSpecs {
    pub ephemeral: Arc<dyn crate::application::stimulus_router::EphemeralWorkflowVersions>,
    pub receipts: Arc<dyn crate::application::stimulus_router::StimulusReceipts>,
    pub web_origin: Option<String>,
}

pub struct ToolInvocationService {
    seal_session_repo: Arc<dyn SealSessionRepository>,
    security_context_repo: Arc<dyn SecurityContextRepository>,
    seal_middleware: Arc<SealMiddleware>,
    tool_router: Arc<ToolRouter>,
    /// AegisFSAL security boundary for all storage operations (ADR-033 Path 1, ADR-047)
    /// Delegates to the appropriate StorageProvider (SeaweedFS, OpenDAL, SEAL, LocalHost)
    fsal: Arc<AegisFSAL>,
    /// Volume registry for resolving execution_id -> volume context
    volume_registry: NfsVolumeRegistry,
    /// Agent lifecycle service for semantic validation
    agent_lifecycle: Arc<dyn AgentLifecycleService>,
    /// Execution service for spawning inner-loop judges
    execution_service: Arc<dyn ExecutionService>,
    /// Adapter for external web tools (Path 2).
    web_tool_port: Arc<dyn ExternalWebToolPort>,
    /// Event bus for MCP invocation and policy audit events.
    event_bus: Arc<EventBus>,
    /// Optional workflow registration use case for built-in aegis workflow authoring tools.
    register_workflow_use_case: Option<Arc<dyn RegisterWorkflowUseCase>>,
    /// Optional validation service for semantic stage in workflow authoring tools.
    validation_service: Option<Arc<ValidationService>>,
    /// Optional workflow repository for managing workflows.
    workflow_repository: Option<Arc<dyn repository::WorkflowRepository>>,
    /// What `aegis.workflow.run` needs for an inline spec and an
    /// idempotency key (AEGIS ADR-173, Update of 2026-12-20); `None` refuses
    /// both.
    inline_specs: Option<InlineSpecs>,
    /// The agents `aegis.agent.promote` and `demote` change the scope of;
    /// `None` answers both that no agent repository is configured.
    agent_repository: Option<Arc<dyn repository::AgentRepository>>,
    /// Where `aegis.workflow.promote` and `demote` record a change to or
    /// from global (AEGIS security-audits/020); `None` records nothing.
    global_scope_audit: Option<Arc<dyn crate::domain::global_scope::GlobalScopeAuditSink>>,
    /// The team and membership stores that say who holds a team
    /// workspace's authority to consent to its runs' unattended calls.
    team_repo: Option<Arc<dyn crate::domain::team::TeamRepository>>,
    membership_repo: Option<Arc<dyn crate::domain::team::MembershipRepository>>,
    /// Optional workflow execution repository for `aegis.workflow.logs` and `aegis.task.logs`.
    workflow_execution_repo: Option<Arc<dyn repository::WorkflowExecutionRepository>>,
    /// The node's harness children, whose calls are held to their root run's
    /// limits; `None` on a node that runs none.
    harness_children: Option<Arc<dyn crate::domain::harness::HarnessRepository>>,
    /// The archive of runs; `None` on a node without a database.
    run_archive: Option<Arc<crate::application::run_archive_service::RunArchiveService>>,
    /// Reads a run's steps and their output for `aegis.workflow.status` and
    /// `aegis.workflow.logs` (zaru ITEM-2054).
    run_steps: Option<Arc<crate::application::run_steps::RunStepsReader>>,
    /// Optional workflow execution use case.
    start_workflow_execution_use_case: Option<Arc<dyn StartWorkflowExecutionUseCase>>,
    /// Optional root directory for persisting generated manifests on disk.
    generated_manifests_root: Option<PathBuf>,
    /// Optional path to node-config.yaml for system.config tool.
    node_config_path: Option<PathBuf>,
    /// Optional ADR-053 SEAL gateway URL from node config.
    seal_gateway_url: Option<String>,
    /// Operator credentials for the SEAL gateway's gRPC services (ADR-088
    /// §6.6). `None` only when none are configured.
    seal_gateway_operator_token:
        Option<Arc<crate::infrastructure::seal::operator_token::OperatorTokenSource>>,
    /// The CA an `https` SEAL gateway's certificate is verified against
    /// (`seal_gateway.ca_cert_path`, AEGIS ADR-132 H8); `None`: the system's
    /// root certificates.
    seal_gateway_ca: Option<tonic::transport::Certificate>,
    /// Resolves and grant-checks the acting user's credential for a remote
    /// tool server's call (AEGIS ADR-132 H1). `None`: no remote tool can be
    /// called.
    tool_credentials: Option<Arc<dyn crate::application::credential_service::ToolCredentialSource>>,
    /// The remote MCP servers registered with the SEAL gateway, by name: a
    /// tool named `<server>.<tool>` of one of them is called with
    /// `InvokeTool` and the acting user's credential (AEGIS ADR-132 H4).
    remote_tool_servers: Vec<String>,
    /// The remote servers' former names, each with the name of the server
    /// it now names (Carbon Forge ADR-0198, Update of 2026-10-21, R3 step
    /// 1): a tool, a contexts key, a manifest or a pattern naming one is
    /// read as naming that server. Empty: every name reads as written.
    remote_tool_former_names: crate::domain::node_config::FormerNames,
    /// The name a person reads each remote server by, keyed by the
    /// server's own name: its configured `display_name`. A server with
    /// none is read by its name.
    remote_tool_display_names: std::collections::HashMap<String, String>,
    /// The remote server a run's tree lives on (AEGIS ADR-147), as
    /// `spec.trees.server` and `seal_gateway.remote_servers` resolve it.
    run_tree_server: crate::domain::run_tree::RunTreeServer,
    /// The origin of the Carbon Forge deployment the run tree server is,
    /// as `spec.trees.origin` names it (AEGIS ADR-147 Update
    /// `issuer-mint-2026-12-22`). `None`: `https://carbonforge.dev`.
    tree_origin: Option<String>,
    /// The signed links of a tree's listing this node may read (AEGIS
    /// ADR-147 Update `tree-by-signed-links-2026-12-23`). Unset: none, and
    /// every file is read with `blobs.get`.
    tree_links: std::sync::OnceLock<tree_links::TreeLinks>,
    /// Whether a session's person may still act in the team the session
    /// switched to (ADR-111; ADR-081, Update of 2026-12-13), read at each
    /// call of such a session. Unset: such a session's calls are refused.
    team_session_access:
        std::sync::OnceLock<Arc<dyn crate::application::request_context_cache::TeamSessionAccess>>,
    /// Whether a session's tenant may act now (ADR-073 §6), read at each of
    /// its calls. Unset, as on a node with no database: no tenant is
    /// suspended.
    tenant_standings: std::sync::OnceLock<crate::application::tenant_standing::TenantStandings>,
    /// How far the copy of each run's tree is, while it is copied: the files
    /// copied, and all (zaru ITEM-2054).
    tree_copies: std::sync::Mutex<std::collections::HashMap<uuid::Uuid, (u64, u64)>>,
    /// The mail tools (AEGIS ADR-125 D4): the acting person's mailbox and
    /// the connector their sessions open over. `None`: every mail tool is
    /// answered as not configured.
    mail_tools: Option<Arc<crate::application::tools::builtin_mail::MailTools>>,
    /// The calendar tools (AEGIS ADR-138 K6's read half): the acting
    /// person's calendar account and the transport their requests go over.
    /// `None`: every calendar tool is answered as not configured.
    calendar_tools: Option<Arc<crate::application::tools::builtin_calendar::CalendarTools>>,
    /// Schema registry for builtin schema.get / schema.validate tools.
    schema_registry: Arc<SchemaRegistry>,
    /// Optional port for workflow execution control (cancel, signal, remove).
    workflow_execution_control: Option<Arc<dyn WorkflowExecutionControlPort>>,
    /// Optional port for agent-level activity logs.
    agent_activity: Option<Arc<dyn AgentActivityPort>>,
    /// Optional tool catalog for aegis.tools.list / aegis.tools.search discovery.
    tool_catalog: Option<Arc<StandardToolCatalog>>,
    /// Optional discovery service for semantic search over agents and workflows (ADR-075).
    discovery_service: Option<Arc<dyn crate::application::discovery_service::DiscoveryService>>,
    /// Optional StandardRuntime registry for aegis.runtime.list tool.
    runtime_registry: Option<Arc<StandardRuntimeRegistry>>,
    /// Runs an agent's program on its sample input before it is created or
    /// updated (AEGIS ADR-005 O7c). `None`: a manifest carrying a program is
    /// refused, never deployed unchecked.
    program_runner: Option<Arc<dyn crate::domain::runtime::ContainerStepRunner>>,
    /// File operations service for post-mortem execution file reads (aegis.execution.file)
    /// and user-volume file operations (aegis.file.*).
    file_operations_service:
        Option<Arc<crate::application::file_operations_service::FileOperationsService>>,
    /// User volume lifecycle service for aegis.volume.* tools.
    user_volume_service: Option<Arc<crate::application::user_volume_service::UserVolumeService>>,
    /// Git repository binding service for aegis.git.* tools.
    git_repo_service: Option<Arc<crate::application::git_repo_service::GitRepoService>>,
    /// Script service for aegis.script.* tools.
    script_service: Option<Arc<crate::application::script_service::ScriptService>>,
    /// ADR-117: edge dispatcher consumed by the four-step pre-routing hook.
    /// `None` on deployments without edge enrollment.
    edge_dispatcher: Option<Arc<crate::application::edge::dispatch_to_edge::DispatchToEdgeService>>,
    /// ADR-117: edge fleet resolver. Used by the pre-routing hook to map
    /// `target.edge_selector` to a concrete node set.
    edge_resolver: Option<Arc<crate::application::edge::fleet::EdgeFleetResolver>>,
    /// ADR-117: edge fleet dispatcher and registry — consumed by the
    /// `aegis.edge.fleet.*` system tools.
    edge_fleet_dispatcher:
        Option<Arc<crate::application::edge::fleet::dispatcher::FleetDispatcher>>,
    /// ADR-117: cancel handle for fleet operations.
    edge_fleet_cancel: Option<Arc<crate::application::edge::fleet::CancelFleetService>>,
    /// ADR-126: the approval gate; `None` leaves every tool ungated.
    tool_approval_service:
        Option<Arc<crate::application::tool_approval_service::ToolApprovalService>>,
    /// AEGIS ADR-164 W5, W6: whether a workload's binding still stands,
    /// re-read at every call of a session a machine token attested. Such a
    /// session's calls are refused when this is `None`.
    workload_sessions: Option<Arc<dyn crate::application::workload_session::WorkloadSessions>>,
    /// A run's or a conversation call's profile, read at each call of a
    /// governed tool (AEGIS ADR-140 D6, D7); unset, a call carrying a profile
    /// is refused.
    run_profiles: Option<Arc<dyn crate::application::profile_service::RunProfiles>>,
    /// AEGIS ADR-129: the operator escalation, re-checked at every call on a
    /// session attested under one (D19) and audited (D18). A session bound
    /// to an escalation is refused when this is `None`.
    operator_escalations:
        Option<Arc<crate::application::operator_escalation_service::OperatorEscalationService>>,
    /// AEGIS ADR-129 D17: the execution store, for the all-tenant list an
    /// escalated `aegis.task.list` reads.
    execution_repository: Option<Arc<dyn repository::ExecutionRepository>>,
    /// The one source of a person's tier (AEGIS ADR-081, Update of
    /// 2026-12-12): every tier-gated tool reads the calling person's tier
    /// from it. Unset on a node with no database, where a session's tier is
    /// its security context's.
    person_tiers: Option<Arc<dyn crate::application::person_tier::PersonTiers>>,
    /// AEGIS ADR-131: goals, their evaluation by `goal-judge`, and the
    /// `goal_id` of the four starting tools. `None` refuses every goal.
    goal_service: Option<Arc<crate::application::goal_service::GoalService>>,
    /// AEGIS ADR-139 N11: the person's schedules, for the `aegis.schedule.*`
    /// tools. `None` answers every schedule tool as unavailable.
    schedule_service: Option<Arc<crate::application::schedule_service::ScheduleService>>,
    /// AEGIS ADR-157 D2: host state, for the `aegis.host_state.*` tools.
    /// `None` answers every host state tool as unavailable.
    host_state_service: Option<Arc<crate::application::host_state_service::HostStateService>>,
    /// AEGIS ADR-162 D10: where a secret a workflow's step on an edge names
    /// in its env is read. `None` refuses every such step.
    run_secrets: Option<Arc<dyn crate::domain::workspace_secrets::RunSecrets>>,
    /// The `aegis.secret.*` tools' store, and the values of writes waiting
    /// for their person. `None` answers every secret tool as unavailable.
    secret_writes: Option<Arc<crate::application::secret_write_service::SecretWriteService>>,
    /// AEGIS ADR-164 W1, W2: the tenant's workload identity registry, for
    /// the `aegis.identity.*` tools. `None` answers each as unavailable.
    workload_identity:
        Option<Arc<crate::application::workload_identity_service::WorkloadIdentityService>>,
    /// AEGIS ADR-174 D6, Update of 2026-12-22: each run's archive commit,
    /// kept when its `archive_render` step renders its cut. `None` keeps
    /// none, and the run's images are pushed by digest alone.
    run_archive_renders: Option<Arc<dyn crate::domain::publish_binding::RunArchiveRenders>>,
    /// Carbon Forge ADR-0217 D3.9: where a run's state enters the deploy
    /// environment it names. `None` refuses the entry of every one.
    environment_gate: Option<Arc<crate::application::deploy_environment_service::EnvironmentGate>>,
    /// AEGIS ADR-152, Update `steps-by-size-2026-12-23`: where a run's state
    /// takes room on a server. `None` places no state.
    step_rooms: Option<Arc<crate::application::step_room::StepRooms>>,
    /// The runs that wait for a runner (DEC-117 clause 16). Set once at the
    /// composition root; unset, no run waits for one.
    waiting_runs: std::sync::OnceLock<Arc<crate::application::edge::run_placement::WaitingRuns>>,
    /// ADR-157 D11: the provider states a workflow plans and applies.
    provider_state_service:
        Option<Arc<crate::application::provider_state_service::ProviderStateService>>,
    /// ADR-157 D10: a tenant's spokes, for the `aegis.edge.spoke.*` tools.
    spoke_service: Option<Arc<crate::application::edge::manage_spokes::ManageSpokesService>>,
    /// ADR-157 D10: a tenant's hub rings, for the `aegis.edge.ring.*` tools.
    ring_service: Option<Arc<crate::application::edge::manage_rings::ManageRingsService>>,
    /// ADR-157 D10: the enrollment tokens `aegis.edge.spoke.bootstrap`
    /// enrolls a new host with.
    enrollment_token_issuer:
        Option<Arc<dyn crate::application::edge::issue_enrollment_token::EnrollmentTokenIssuer>>,
    /// The services the edge host and group routes use, for the
    /// `aegis.edge.host.*` and `aegis.edge.group.*` tools (seal-on-rest).
    edge_groups: Option<Arc<crate::application::edge::manage_groups::ManageGroupsService>>,
    edge_tags: Option<Arc<crate::application::edge::manage_tags::ManageTagsService>>,
    edge_revoke: Option<Arc<crate::application::edge::revoke_edge::RevokeEdgeService>>,
    /// AEGIS ADR-143 I2: the node's image generation models, for
    /// `aegis.image.generate`. `None` answers it as a node with none.
    image_generation: Option<Arc<dyn crate::domain::vision::ImageGenerationModels>>,
    /// Security-context names whose `own_servers` flag is set (AEGIS ADR-137 R9).
    own_server_contexts: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Tool families the gateway lists with no bound server. They are the
    /// node's tools, not a person's own server.
    node_wide_families: std::sync::Mutex<std::collections::HashSet<String>>,
    /// The last good listing of each own-server binding, in this process's
    /// memory only (own-servers-antifragile (b); [`own_listings`]).
    own_listings: own_listings::OwnListingMemory,
    /// Each person's listing of their remote servers' tools for
    /// `GET /v1/seal/tools`, kept a minute in this process's memory only
    /// ([`person_listings`]).
    person_listings: person_listings::PersonListingMemory,
    /// Carbon Forge ADR-0222 D5: the SEAL key that signs a run's mint
    /// attestation. `None`: runs are minted for without one.
    mint_attestation_issuer: Option<Arc<dyn crate::application::ports::SecurityTokenIssuerPort>>,
    /// Whether this process has logged that the tree server's grounding
    /// names no `origin`, so runs on it are minted for without an
    /// attestation: once, not per run.
    unattested_server_logged: std::sync::atomic::AtomicBool,
}

impl ToolInvocationService {
    /// The runner that checks an agent's program on its sample input before
    /// `aegis.agent.create` or `aegis.agent.update` deploys it (AEGIS ADR-005
    /// O7c).
    pub fn with_program_runner(
        mut self,
        runner: Arc<dyn crate::domain::runtime::ContainerStepRunner>,
    ) -> Self {
        self.program_runner = Some(runner);
        self
    }

    /// The SEAL key that signs each run's mint attestation, the key that
    /// signs SEAL security tokens (Carbon Forge ADR-0222 D5).
    pub fn with_mint_attestation_issuer(
        mut self,
        issuer: Arc<dyn crate::application::ports::SecurityTokenIssuerPort>,
    ) -> Self {
        self.mint_attestation_issuer = Some(issuer);
        self
    }

    /// The origin of the Carbon Forge deployment the run tree server is,
    /// where a run a workload starts is granted its token (AEGIS ADR-147
    /// Update `issuer-mint-2026-12-22`). `None` keeps the origin already
    /// set, by default `https://carbonforge.dev`.
    pub fn with_tree_origin(mut self, origin: Option<String>) -> Self {
        if let Some(origin) = origin {
            self.tree_origin = Some(origin);
        }
        self
    }

    /// The schedule service the `aegis.schedule.*` tools use (AEGIS ADR-139
    /// N11), the one the `/v1/schedules` routes use.
    pub fn with_schedule_service(
        mut self,
        service: Arc<crate::application::schedule_service::ScheduleService>,
    ) -> Self {
        self.schedule_service = Some(service);
        self
    }
}

/// The future `make` makes, kept on the heap.
///
/// A future holds every future it awaits, and without optimisation each poll
/// also gives every one of them room of its own on the thread's stack, whether
/// that one is awaited or not. The dispatch of a tool call awaits one future
/// for each tool, one inside the other from the agent's message on: together
/// more than the 2 MiB a thread has. `make` is a closure, so the caller never
/// holds the future itself: it is made here and only its address goes back.
#[inline(never)]
pub(crate) fn apart<'a, T, F, Fut>(make: F) -> futures::future::BoxFuture<'a, T>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = T> + Send + 'a,
{
    Box::pin(make())
}

/// How a wait tool's loop runs.
pub(super) struct WaitBounds {
    /// The time between two reads: at least a second.
    pub(super) poll: std::time::Duration,
    /// How long the call waits, in seconds: at most the tool's ceiling.
    pub(super) timeout_secs: u64,
    /// When the call stops waiting.
    pub(super) deadline: std::time::Instant,
}

impl WaitBounds {
    /// The pause before the next read: `poll`, and no longer than the time
    /// left until the deadline.
    pub(super) fn pause(&self) -> std::time::Duration {
        let left = self.deadline.saturating_duration_since(Instant::now());
        self.poll.min(left)
    }
}

/// The shortest time between two reads of a wait tool.
pub(super) const MIN_WAIT_POLL_SECONDS: u64 = 1;

/// A wait tool's bounds for `args`: `poll_interval_seconds`, else
/// `default_poll_secs`, held between [`MIN_WAIT_POLL_SECONDS`] and the
/// ceiling; `timeout_seconds`, else the ceiling, held at most to
/// `max_timeout_secs`, the tool's own default (600 s for `aegis.task.wait`,
/// 300 s for `aegis.workflow.wait` and `aegis.execute.wait`).
pub(super) fn wait_bounds(
    args: &Value,
    default_poll_secs: u64,
    max_timeout_secs: u64,
) -> WaitBounds {
    let max_timeout_secs = max_timeout_secs.max(MIN_WAIT_POLL_SECONDS);
    let poll_secs = args
        .get("poll_interval_seconds")
        .and_then(Value::as_u64)
        .unwrap_or(default_poll_secs)
        .clamp(MIN_WAIT_POLL_SECONDS, max_timeout_secs);
    let timeout_secs = args
        .get("timeout_seconds")
        .and_then(Value::as_u64)
        .unwrap_or(max_timeout_secs)
        .min(max_timeout_secs);
    let now = std::time::Instant::now();
    WaitBounds {
        poll: std::time::Duration::from_secs(poll_secs),
        timeout_secs,
        deadline: now
            .checked_add(std::time::Duration::from_secs(timeout_secs))
            .unwrap_or(now),
    }
}

/// The tier a call is held to: the calling person's, which the facade
/// resolved into the caller identity (AEGIS ADR-081, Update of 2026-12-12);
/// for a session with no person, its SecurityContext's, `None` for a
/// non-Zaru context.
pub(super) fn caller_tier(
    caller_identity: Option<&crate::domain::iam::UserIdentity>,
    security_context: &crate::domain::security_context::SecurityContext,
) -> Option<crate::domain::iam::ZaruTier> {
    match caller_identity.map(|identity| &identity.identity_kind) {
        Some(crate::domain::iam::IdentityKind::ConsumerUser { zaru_tier, .. }) => {
            Some(zaru_tier.clone())
        }
        _ => crate::domain::iam::ZaruTier::from_security_context_name(&security_context.name),
    }
}

/// Bind the run's tenant on the input a handler starts an execution with:
/// `tenant`, which the handler verified (`enforce_tenant_arg`, or a goal's
/// own tenant), written over any `tenant_id` or legacy `tenant` the caller put
/// inside the input. `do_start_execution` takes the run's tenant from
/// `input.tenant_id`, so a value kept from the caller's text would start the
/// run, and every tool its agent calls, in a tenant the caller never proved
/// (ITEM-116; ADR-097: the tenant comes only from authentication or an
/// ADR-100 delegation). Never `entry().or_insert_with`. The schedule run
/// starter binds a schedule's own tenant with it too (ITEM-150).
pub(crate) fn bind_input_tenant(input: &mut Value, tenant: &TenantId) {
    if let Some(map) = input.as_object_mut() {
        map.remove("tenant");
        map.insert(
            "tenant_id".to_string(),
            Value::String(tenant.as_str().to_string()),
        );
    }
}

#[cfg(test)]
mod wait_bounds_tests {
    use super::wait_bounds;
    use std::time::{Duration, Instant};

    /// A wait tool reads at most once a second and waits at most its own
    /// ceiling: 600 s for `aegis.task.wait`, 300 s for `aegis.workflow.wait`
    /// and `aegis.execute.wait`. A value the call does not name is the
    /// tool's default.
    #[test]
    fn a_wait_polls_at_most_once_a_second_and_never_past_its_ceiling() {
        let before = Instant::now();
        let widest = wait_bounds(
            &serde_json::json!({ "poll_interval_seconds": 0, "timeout_seconds": u64::MAX }),
            10,
            600,
        );
        assert_eq!(widest.poll, Duration::from_secs(1));
        assert_eq!(widest.timeout_secs, 600);
        assert!(widest.deadline <= Instant::now() + Duration::from_secs(600));
        assert!(widest.deadline >= before);

        let unnamed = wait_bounds(&serde_json::json!({}), 5, 300);
        assert_eq!(unnamed.poll, Duration::from_secs(5));
        assert_eq!(unnamed.timeout_secs, 300);

        let named = wait_bounds(
            &serde_json::json!({ "poll_interval_seconds": 2, "timeout_seconds": 45 }),
            5,
            300,
        );
        assert_eq!(named.poll, Duration::from_secs(2));
        assert_eq!(named.timeout_secs, 45);
    }

    /// The pause before the last read ends with the timeout, also when the
    /// call names a longer pause.
    #[test]
    fn a_pause_never_outlasts_the_timeout() {
        let short = wait_bounds(
            &serde_json::json!({ "poll_interval_seconds": 60, "timeout_seconds": 2 }),
            5,
            300,
        );
        assert_eq!(short.poll, Duration::from_secs(60));
        assert!(short.pause() <= Duration::from_secs(2));

        let long = wait_bounds(
            &serde_json::json!({ "poll_interval_seconds": 2, "timeout_seconds": 300 }),
            5,
            300,
        );
        assert_eq!(long.pause(), Duration::from_secs(2));
    }

    /// Each wait loop takes its pause and its end from [`wait_bounds`].
    #[test]
    fn every_wait_tool_takes_its_bounds_from_wait_bounds() {
        for (file, source) in [
            ("tasks.rs", include_str!("tasks.rs")),
            ("workflows.rs", include_str!("workflows.rs")),
        ] {
            assert!(source.contains("super::wait_bounds("), "{file}");
            assert!(source.contains("sleep(bounds.pause())"), "{file}");
            assert!(
                !source.contains(".get(\"poll_interval_seconds\")"),
                "{file} reads poll_interval_seconds itself"
            );
        }
    }
}

#[cfg(test)]
mod caller_tier_tests {
    use crate::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
    use crate::domain::security_context::SecurityContext;
    use crate::domain::tenant::TenantId;

    /// A Business person's session attested before they joined their team
    /// still carries `zaru-free`: the tools offered and the gates read the
    /// person's tier the facade resolved, not the context's name (AEGIS
    /// ADR-081, Update of 2026-12-12).
    #[test]
    fn a_call_is_held_to_its_persons_tier_not_its_contexts_name() {
        let context = SecurityContext {
            name: "zaru-free".to_string(),
            description: String::new(),
            capabilities: vec![],
            deny_list: vec![],
            metadata: crate::domain::security_context::SecurityContextMetadata {
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
                version: 1,
            },
        };
        let person = UserIdentity {
            sub: "d1e2f3a4-b5c6-4d7e-8f90-a1b2c3d4e5f6".to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Business,
                tenant_id: TenantId::consumer(),
            },
        };
        assert_eq!(
            super::caller_tier(Some(&person), &context),
            Some(ZaruTier::Business)
        );
        assert_eq!(super::caller_tier(None, &context), Some(ZaruTier::Free));
    }
}

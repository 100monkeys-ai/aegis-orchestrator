// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0

//! Application-layer ports for external integrations.
//!
//! These traits define anti-corruption boundaries consumed by use-cases.
//! Infrastructure adapters implement these ports.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

use crate::application::temporal_mapper::TemporalWorkflowDefinition;
use crate::application::tool_invocation_service::ToolInvocationResult;
use crate::domain::execution::ExecutionId;
use crate::domain::seal_session::SealSessionError;
use crate::domain::secrets::SensitiveString;

/// Parameters for starting a workflow execution.
///
/// Bundles all arguments to [`WorkflowEnginePort::start_workflow`] into a single
/// struct, keeping the trait method within clippy's `too_many_arguments` limit.
pub struct StartWorkflowParams<'a> {
    pub workflow_id: &'a str,
    pub execution_id: ExecutionId,
    pub tenant_id: &'a str,
    pub input: HashMap<String, Value>,
    pub blackboard: Option<HashMap<String, Value>>,
    pub security_context_name: Option<String>,
    pub intent: Option<String>,
    pub repositories: Option<serde_json::Value>,
}

/// The workflow engine's worker read a definition and refused it (zaru
/// ITEM-1342): the same definition is refused again, unlike one the worker
/// could not be given. Any other error of `register_workflow` is no verdict
/// on the definition.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Failed to register workflow with Temporal worker: {status} - {body}")]
pub struct WorkflowDefinitionRefused {
    pub status: String,
    pub body: String,
}

/// The workflow engine's worker took no definition from the orchestrator, for
/// a reason that is the platform's own and says nothing about the definition
/// (zaru ITEM-1463). The person who registers a workflow reads the sentence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum WorkflowWorkerUnavailable {
    /// The worker did not admit the orchestrator's signed call.
    #[error("AEGIS could not register the workflow because two of its own parts could not agree. This is not a fault in your workflow. Please try again in a few minutes.")]
    NotAdmitted,
    /// The worker cannot check or take a call yet.
    #[error("AEGIS could not register the workflow because its workflow engine is not ready yet. This is not a fault in your workflow. Please try again in a few minutes.")]
    NotReady,
}

/// The workflow engine could not be reached, or did not answer in time, for
/// a start (AEGIS ADR-173, Update `retryable-2026-12-23`, X2). It says
/// nothing about the run or its workflow, so the same start can succeed
/// later.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{reason}")]
pub struct WorkflowEngineUnavailable {
    pub reason: String,
    /// Whether the start was sent, so that the engine may have the run
    /// although its answer was lost.
    pub may_have_started: bool,
}

#[async_trait]
pub trait WorkflowEnginePort: Send + Sync {
    async fn register_workflow(
        &self,
        definition: &TemporalWorkflowDefinition,
    ) -> anyhow::Result<()>;

    async fn start_workflow(&self, params: StartWorkflowParams<'_>) -> anyhow::Result<String>;

    /// The engine's run of `execution_id`, or `None` when the engine never
    /// started one (AEGIS ADR-173, Update of 2026-12-23, V3). An engine that
    /// cannot say answers an error, never `None`.
    async fn run_of(
        &self,
        _execution_id: crate::domain::execution::ExecutionId,
    ) -> anyhow::Result<Option<String>> {
        anyhow::bail!("this workflow engine cannot say whether a run started")
    }
}

/// What the orchestrator asks Temporal to hold for one schedule (AEGIS
/// ADR-139 N5): the Temporal Schedule `aegis-schedule-<schedule id>`, its
/// timing, whether it is paused, and the only input its fire carries,
/// `{schedule_id, tenant_id}`.
#[derive(Debug, Clone, PartialEq)]
pub struct TemporalScheduleSpec {
    /// The Temporal Schedule's id.
    pub temporal_schedule_id: String,
    /// The AEGIS schedule's id, the fire's `schedule_id`.
    pub schedule_id: String,
    /// The schedule's tenant, the fire's `tenant_id`.
    pub tenant_id: String,
    pub timing: crate::domain::schedule::Timing,
    pub paused: bool,
}

/// What Temporal answers about a Temporal Schedule.
#[derive(Debug, Clone, PartialEq)]
pub struct TemporalScheduleDescription {
    pub paused: bool,
    /// The next times it will act, soonest first.
    pub next_action_times: Vec<chrono::DateTime<chrono::Utc>>,
}

/// Temporal's schedule service, as the schedule service uses it.
#[async_trait]
pub trait ScheduleEnginePort: Send + Sync {
    /// `CreateSchedule`.
    async fn create_schedule(&self, spec: &TemporalScheduleSpec) -> anyhow::Result<()>;
    /// `UpdateSchedule`: the whole schedule replaced by `spec`.
    async fn update_schedule(&self, spec: &TemporalScheduleSpec) -> anyhow::Result<()>;
    /// `PatchSchedule`: pause or unpause.
    async fn set_schedule_paused(
        &self,
        temporal_schedule_id: &str,
        paused: bool,
    ) -> anyhow::Result<()>;
    /// `DeleteSchedule`; a schedule Temporal does not hold is not an error.
    async fn delete_schedule(&self, temporal_schedule_id: &str) -> anyhow::Result<()>;
    /// `DescribeSchedule`; `None` when Temporal holds no such schedule.
    async fn describe_schedule(
        &self,
        temporal_schedule_id: &str,
    ) -> anyhow::Result<Option<TemporalScheduleDescription>>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrajectoryStepCommand {
    pub tool_name: String,
    pub arguments_json: String,
    pub order_index: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoreTrajectoryPatternCommand {
    /// The kind of task, as [`crate::domain::task_signature`] gives it.
    pub task_signature: String,
    pub steps: Vec<TrajectoryStepCommand>,
    pub success_score: f64,
    /// The tenant of the execution that took the trajectory, which Cortex
    /// stores and searches it under.
    pub tenant_id: String,
}

#[async_trait]
pub trait CortexPatternPort: Send + Sync {
    async fn store_trajectory_pattern(
        &self,
        request: StoreTrajectoryPatternCommand,
    ) -> anyhow::Result<()>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebSearchRequest {
    pub query: String,
    pub max_results: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebFetchRequest {
    pub url: String,
    pub to_markdown: bool,
    pub follow_redirects: bool,
    pub timeout_secs: u64,
}

#[async_trait]
pub trait ExternalWebToolPort: Send + Sync {
    async fn search(
        &self,
        request: WebSearchRequest,
    ) -> Result<ToolInvocationResult, SealSessionError>;

    async fn fetch(
        &self,
        request: WebFetchRequest,
    ) -> Result<ToolInvocationResult, SealSessionError>;

    /// `fetch` for a call admitted under `hop_policy`, the security context
    /// the dispatch checked the first URL against: a port that follows
    /// redirects admits every hop by it again (`domain_allowlist`; zaru
    /// ITEM-1520). The default is for a port that follows no redirect of its
    /// own; the reqwest adapter overrides it.
    async fn fetch_under(
        &self,
        request: WebFetchRequest,
        hop_policy: Option<&crate::domain::security_context::SecurityContext>,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let _ = hop_policy;
        self.fetch(request).await
    }
}

#[derive(Debug, Clone)]
pub enum TokenAudience {
    Single(String),
    Multiple(Vec<String>),
}

#[derive(Debug, Clone)]
pub struct AttestationTokenClaims {
    pub agent_id: String,
    pub execution_id: String,
    pub security_context: String,
    pub iss: Option<String>,
    pub aud: Option<TokenAudience>,
    pub exp: Option<i64>,
    pub iat: Option<i64>,
    pub nbf: Option<i64>,
    pub jti: Option<String>,
    pub sub: String,
    pub scp: String,
    pub wid: String,
    pub tenant_id: Option<String>,
    pub task_summary: Option<String>,
}

/// The JWS `typ` of a SEAL mint attestation (Carbon Forge ADR-0222 D3): it
/// keeps the attestation and a SEAL security token from being presented as
/// each other.
pub const MINT_ATTESTATION_TYP: &str = "seal-mint+jwt";

/// How long a SEAL mint attestation lives, `iat` to `exp`, in seconds. Carbon
/// Forge refuses one that lives longer than 900 (ADR-0222 D3); the mint it
/// is signed for follows at once.
pub const MINT_ATTESTATION_LIFETIME_SECONDS: i64 = 300;

/// The claims of a SEAL mint attestation (Carbon Forge ADR-0222 D3): what
/// this deployment signs for one `tokens.mint_execution` of one run: a run
/// on a lane, by its lane and composition, or a `cut.prepared` run, by the
/// candidate it checks (ADR-167 D12, Update of 2026-12-21). The issuer sets
/// `iss`, `iat` and `exp`; the caller names the rest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MintAttestationClaims {
    /// The deployment's SEAL issuer, as its security tokens name it.
    pub iss: Option<String>,
    /// The tree server's own origin, as its `cortex.ground` answers it.
    pub aud: String,
    pub iat: Option<i64>,
    pub exp: Option<i64>,
    pub jti: String,
    pub tenant_id: String,
    /// The run: the mint's `execution_id`.
    pub exec_id: String,
    pub workflow_id: String,
    pub workflow_version: Option<String>,
    /// The run's tree path; absent for a run that names a workspace and no
    /// tree (AEGIS ADR-147 Update `run-without-a-tree-2026-12-31`, W4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
    /// The lane label the mint names; absent for a candidate's mint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    /// The lane's composition when the run was pinned to it; absent for a
    /// candidate's mint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composition_hash: Option<String>,
    /// The prepared candidate a `cut.prepared` run checks, which the mint
    /// names in place of a tree path and lane; absent for any other run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<String>,
    /// The Carbon pipeline run Carbon Forge dispatched the run as, its
    /// `carbon_pipeline.run_id`: named only when the attestation is the
    /// assertion of a workload-started run's grant (Carbon Forge ADR-0222
    /// Update `issuer-mint-2026-12-22`; AEGIS ADR-147 Update of the same
    /// name), which Carbon Forge finds the run by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline_run: Option<String>,
}

#[async_trait]
pub trait SecurityTokenIssuerPort: Send + Sync {
    async fn issue(&self, claims: &mut AttestationTokenClaims) -> anyhow::Result<String>;

    /// Sign `claims` as a SEAL mint attestation with the key that signs SEAL
    /// security tokens: header `typ` [`MINT_ATTESTATION_TYP`] and the key's
    /// `kid`. Sets `iss` to the SEAL issuer, `iat` to now and `exp` to
    /// [`MINT_ATTESTATION_LIFETIME_SECONDS`] later; the caller reads them
    /// back.
    async fn sign_mint_attestation(
        &self,
        claims: &mut MintAttestationClaims,
    ) -> anyhow::Result<String>;
}

/// Port for verifying that a container is currently running.
///
/// Used during SEAL attestation (ADR-035 §4.1) to bind the issued
/// `SecurityToken` to an actively-running workload, preventing replay
/// attacks where a token is requested for a container that has already
/// exited or never started.
#[async_trait]
pub trait ContainerVerificationPort: Send + Sync {
    /// Returns `Ok(())` if the container with the given ID is currently running.
    ///
    /// The ID is the container's own, in full or its first 12 characters or
    /// more, in lower-case hexadecimal. Any other text, a container's name
    /// included, is answered as a container that cannot be found.
    ///
    /// # Errors
    ///
    /// Returns an error if the container is not running, cannot be found,
    /// or the container runtime is unreachable.
    async fn verify_container_running(&self, container_id: &str) -> anyhow::Result<()>;

    /// Returns `Ok(())` if the container with the given ID is currently
    /// running and carries the label `aegis.execution_id` equal to
    /// `execution_id`: the container is the claimed execution's own (AEGIS
    /// ADR-035 Updates, volume 2, the Update of 2026-10-21, E2 and E4).
    ///
    /// # Errors
    ///
    /// [`ContainerNotOfExecution`] if the running container's label names
    /// another execution or it carries none; otherwise the errors of
    /// [`Self::verify_container_running`].
    async fn verify_container_of_execution(
        &self,
        container_id: &str,
        execution_id: &crate::domain::execution::ExecutionId,
    ) -> anyhow::Result<()>;
}

/// A running container that is not the claimed execution's own: its
/// execution label names another execution, or it carries none. The route
/// answers it 403 with a fixed sentence; the fields go only to the
/// operator's log.
#[derive(Debug, thiserror::Error)]
#[error("container '{container_id}' is not execution {claimed}'s: its label is {found:?}")]
pub struct ContainerNotOfExecution {
    pub container_id: String,
    pub claimed: String,
    pub found: Option<String>,
}

/// Port for workflow execution control operations (cancel, signal, remove).
///
/// Infrastructure adapters implement this to interact with the workflow engine
/// (e.g. Temporal) for lifecycle management of running workflow executions.
///
/// All methods are tenant-scoped (ADR-097): adapters MUST refuse to operate on
/// an execution that does not belong to the supplied tenant. Handlers in the
/// application layer are also expected to pre-validate via the
/// `WorkflowExecutionRepository::find_by_id_for_tenant` gate, but the port
/// signature carries the tenant through as defense in depth so a misconfigured
/// caller cannot bypass the check by reaching the adapter directly.
#[async_trait]
pub trait WorkflowExecutionControlPort: Send + Sync {
    async fn cancel_workflow_execution(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;

    async fn signal_workflow_execution(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        execution_id: crate::domain::execution::ExecutionId,
        response: &str,
        feedback: Option<&str>,
        answered_by: Option<&str>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;

    async fn remove_workflow_execution(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;
}

/// Port for retrieving agent-level activity log snapshots.
///
/// Infrastructure adapters implement this to fetch agent event history
/// from whatever storage backend is in use. The `tenant_id` argument is
/// authoritative — adapters MUST scope the underlying query to it (ADR-097)
/// so that callers cannot read another tenant's agent activity by guessing
/// an agent UUID. The snapshot holds the runs `shown` names and no others;
/// `limit` and `offset` count those.
#[async_trait]
pub trait AgentActivityPort: Send + Sync {
    async fn agent_logs_snapshot(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        agent_id: uuid::Uuid,
        shown: &crate::application::run_access::RunsShown,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<serde_json::Value>, Box<dyn std::error::Error + Send + Sync>>;
}

/// Port for cascade-cancelling a swarm when a parent execution is cancelled.
/// Implemented by the swarm crate; injected into StandardExecutionService.
#[async_trait]
pub trait SwarmCancellationPort: Send + Sync {
    /// Look up the swarm associated with this execution and cancel it.
    ///
    /// `tenant_id` MUST be the tenant of the cancelling caller. The swarm
    /// is only cancelled if it belongs to the same tenant — cross-tenant
    /// cascade is silently ignored (audit 002, finding 4.34).
    ///
    /// Returns Ok(()) if no swarm is associated or the cancellation succeeds.
    async fn cascade_cancel_for_execution(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        execution_id: ExecutionId,
    ) -> anyhow::Result<()>;
}

/// Client for communicating with the SEAL gateway's control plane (ADR-088 §A8).
///
/// Pre-creates SEAL sessions on the gateway before container start so that
/// agents have valid credentials immediately, eliminating the shared-default
/// security context fallback.
#[async_trait]
pub trait SealGatewayClient: Send + Sync {
    /// End the gateway's session of `execution_id` (ADR-088 S5). A session
    /// the gateway does not hold has ended: that is `Ok`.
    async fn end_session(
        &self,
        execution_id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;

    /// Pre-create a SEAL session on the gateway before container start.
    async fn create_session(
        &self,
        request: SealSessionCreateRequest,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;
}

/// Request to pre-create a SEAL session on the gateway (ADR-088 §A8).
#[derive(Debug, Clone, Serialize)]
pub struct SealSessionCreateRequest {
    pub execution_id: String,
    pub agent_id: String,
    pub security_context: String,
    pub public_key_b64: String,
    /// The session's bearer token. Prints redacted; serialises as the bare
    /// string, so the gateway receives the same JSON.
    pub security_token: SensitiveString,
    pub session_status: String,
    pub expires_at: String,
    pub allowed_tool_patterns: Vec<String>,
    /// The volumes the execution holds: the gateway mounts no other for its
    /// calls over SEAL (zaru ITEM-1795). `None`, left out of the request,
    /// leaves the gateway's session with the ones it has.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volumes: Option<Vec<SealSessionVolume>>,
}

/// A volume an execution holds, as the SEAL gateway may mount it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SealSessionVolume {
    pub volume_id: String,
    pub mount_path: String,
    pub read_only: bool,
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! gRPC Server Implementation for AEGIS Runtime
//! Exposes ExecuteAgent, ExecuteSystemCommand, ValidateWithJudges
//!
//! # Architecture
//!
//! - **Layer:** Presentation Layer
//! - **Purpose:** Implements internal responsibilities for server

use chrono::Utc;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};

use crate::application::agent::AgentLifecycleService;
use crate::application::discovery_service::{DiscoveryService, SearchUnavailable};
use crate::application::execution::ExecutionService;
use crate::application::run_container_step::{RunContainerStepError, RunContainerStepUseCase};
use crate::application::stimulus::StimulusService;
use crate::application::validation_service::ValidationService;
use crate::application::volume_manager::VolumeService;
use crate::domain::agent::AgentId;
use crate::domain::discovery::DiscoveryQuery;
use crate::domain::execution::{Execution, ExecutionInput, ExecutionStatus};
use crate::domain::iam::{resolve_effective_tenant, IdentityKind, UserIdentity, ZaruTier};
use crate::domain::tenant::TenantId;
use crate::domain::volume::{StorageClass, VolumeBackend, VolumeOwnership};

const DEFAULT_JUDGE_WEIGHT: f64 = 1.0;
const DEFAULT_VALIDATION_TIMEOUT_SECS: u64 = 600;
const DEFAULT_VALIDATION_POLL_INTERVAL_MS: u64 = 1000;
const EXECUTION_TERMINAL_POLL_INTERVAL_MS: u64 = 250;
use crate::domain::stimulus::{Stimulus, StimulusSource};
use crate::presentation::grpc::auth_interceptor::{validate_grpc_request, GrpcIamAuthInterceptor};
use crate::presentation::grpc::health::{service_name, GrpcHealth, ReadinessCheck};
use crate::presentation::keycloak_auth::ScopeGuard;
use crate::presentation::metrics_middleware::GrpcMetricsLayer;

// Generated protobuf code lives in infrastructure::aegis_runtime_proto (ADR-042)
// so that both the server and the CortexGrpcClient client share the same Rust types.
use crate::infrastructure::aegis_runtime_proto::aegis_runtime_server::{
    AegisRuntime, AegisRuntimeServer, SERVICE_NAME as AEGIS_RUNTIME_SERVICE,
};
use crate::infrastructure::aegis_runtime_proto::*;

/// The path gRPC serves an AegisRuntime RPC at, `/<package>.<Service>/<Method>`,
/// built from the service name tonic generates from the proto, so it is the
/// path a caller dials and the one `spec.grpc_auth.exempt_methods` matches.
fn method_path(method: &str) -> String {
    format!("/{AEGIS_RUNTIME_SERVICE}/{method}")
}

/// The files a new workspace volume starts with, by their path in it
/// (ADR-087 D6). A path that leaves the volume or names no file in it, and
/// two names of one file, are refused.
fn initial_files_of(
    files: impl IntoIterator<Item = (String, Vec<u8>)>,
) -> Result<std::collections::BTreeMap<String, Vec<u8>>, Status> {
    let sanitizer = crate::domain::path_sanitizer::PathSanitizer::new();
    let mut checked = std::collections::BTreeMap::new();
    for (name, contents) in files {
        let path = sanitizer
            .canonicalize(&name, Some("/"))
            .map_err(|e| Status::invalid_argument(format!("Invalid initial_files path: {e}")))?
            .to_string_lossy()
            .into_owned();
        if path == "/" {
            return Err(Status::invalid_argument(
                "Invalid initial_files path: it names no file",
            ));
        }
        if checked.insert(path, contents).is_some() {
            return Err(Status::invalid_argument(
                "Invalid initial_files: two paths name one file",
            ));
        }
    }
    Ok(checked)
}

/// Write `files` into the workspace volume of `workflow_execution_id`, as a
/// step of that run writes them: held to the volume's owner and its quota.
async fn write_initial_files(
    fsal: &crate::domain::fsal::AegisFSAL,
    volume_id: crate::domain::volume::VolumeId,
    workflow_execution_id: uuid::Uuid,
    files: &std::collections::BTreeMap<String, Vec<u8>>,
) -> Result<(), Status> {
    use crate::domain::fsal::{
        AegisFileHandle, CreateFsalFileRequest, FsalAccessPolicy, FsalError,
    };

    let policy = FsalAccessPolicy::for_step_volume(false);
    let failed = |e: FsalError| match e {
        FsalError::QuotaExceeded { .. } => {
            Status::resource_exhausted(format!("The workspace cannot hold its first files: {e}"))
        }
        e => Status::internal(format!("Failed to write the workspace's first files: {e}")),
    };
    for (path, contents) in files {
        fsal.create_file(CreateFsalFileRequest {
            execution_id: crate::domain::execution::ExecutionId(workflow_execution_id),
            volume_id,
            path,
            mode: 0o644,
            policy: &policy,
            emit_event: contents.is_empty(),
            caller_node_id: None,
            host_node_id: None,
            workflow_execution_id: Some(workflow_execution_id),
        })
        .await
        .map_err(failed)?;
        if contents.is_empty() {
            continue;
        }
        let handle = AegisFileHandle::new_for_workflow(workflow_execution_id, volume_id, path);
        let written = fsal
            .write(&handle, path, &policy, 0, contents)
            .await
            .map_err(failed)?;
        if written != contents.len() {
            return Err(Status::internal(
                "Failed to write the workspace's first files: a file was cut short",
            ));
        }
    }
    Ok(())
}

/// The run and the state a services request names.
fn state_of(
    execution_id: &str,
    state_name: &str,
) -> Result<(uuid::Uuid, crate::domain::workflow::StateName), Status> {
    let run = uuid::Uuid::parse_str(execution_id)
        .map_err(|e| Status::invalid_argument(format!("Invalid execution_id: {e}")))?;
    let state = crate::domain::workflow::StateName::new(state_name.to_string())
        .map_err(|e| Status::invalid_argument(format!("Invalid state_name: {e}")))?;
    Ok((run, state))
}

/// A service as the worker sent it, validated as a manifest's is.
fn service_from_wire(
    service: ContainerService,
) -> Result<crate::domain::workflow::ContainerService, Status> {
    let ports = service
        .ports
        .iter()
        .map(|p| {
            u16::try_from(*p).ok().filter(|p| *p != 0).ok_or_else(|| {
                Status::invalid_argument(format!(
                    "service '{}' port {p} is not a TCP port",
                    service.name
                ))
            })
        })
        .collect::<Result<Vec<u16>, Status>>()?;
    let network = match service.network {
        None => None,
        Some(policy) => Some(
            crate::infrastructure::network_layer::wire::policy_from_wire(Some(policy)).map_err(
                |refusal| {
                    Status::invalid_argument(format!(
                        "service '{}' network: {refusal}",
                        service.name
                    ))
                },
            )?,
        ),
    };
    if service.name.is_empty() || service.image.is_empty() || ports.is_empty() {
        return Err(Status::invalid_argument(
            "a service needs a name, an image and at least one port",
        ));
    }
    Ok(crate::domain::workflow::ContainerService {
        name: service.name,
        image: service.image,
        env: service.env.into_iter().collect(),
        command: service.command,
        ports,
        registry_credentials: (!service.registry_credentials.is_empty())
            .then_some(service.registry_credentials),
        network,
        // Read from the run's manifest when the service starts.
        resources: None,
    })
}

/// When the step's own time ends, by the worker's word of how many
/// milliseconds are left of it: counted from now, so that the two machines'
/// clocks need not agree. `None` where the worker says nothing of it.
fn step_time_ends_at(
    metadata: &tonic::metadata::MetadataMap,
) -> Result<Option<tokio::time::Instant>, Status> {
    let Some(left) = metadata.get("x-aegis-step-ends-in-ms") else {
        return Ok(None);
    };
    let left: u64 = left
        .to_str()
        .ok()
        .and_then(|left| left.parse().ok())
        .ok_or_else(|| {
            Status::invalid_argument("x-aegis-step-ends-in-ms is no number of milliseconds")
        })?;
    Ok(tokio::time::Instant::now().checked_add(std::time::Duration::from_millis(left)))
}

/// The status a container step's failure is answered with. The worker sends
/// the step again for every one but `FAILED_PRECONDITION` and
/// `INVALID_ARGUMENT`.
fn container_step_status(error: RunContainerStepError) -> Status {
    use crate::domain::runtime::ContainerStepError;
    match error {
        // A step refused before any container (AEGIS ADR-141 F6, F7) answers
        // its sentence alone.
        RunContainerStepError::Refused(sentence) => Status::failed_precondition(sentence),
        // Its program ran. Whether it runs again is its state's `retry` to
        // say (Q-47), and core has done so already.
        RunContainerStepError::NotStored(sentence)
        | RunContainerStepError::FilesMayBeMissing(sentence) => {
            Status::failed_precondition(sentence)
        }
        RunContainerStepError::Step(e) => match e {
            ContainerStepError::ImagePullFailed { image, error } => {
                Status::unavailable(format!("Image pull failed for '{image}': {error}"))
            }
            ContainerStepError::TimeoutExpired { timeout_secs } => {
                Status::deadline_exceeded(format!("Container step timed out after {timeout_secs}s"))
            }
            ContainerStepError::VolumeMountFailed { volume, error } => {
                Status::internal(format!("Volume mount failed for '{volume}': {error}"))
            }
            ContainerStepError::ResourceExhausted { detail } => {
                Status::resource_exhausted(format!("Resource exhausted: {detail}"))
            }
            ContainerStepError::DockerError(msg) => {
                Status::internal(format!("Docker error: {msg}"))
            }
        },
    }
}

/// Normalizes the maximum number of attempts for running a container step.
/// Treats `0` (the proto3 default for unset fields) as `1`, since at least
/// one attempt must always be made to run the container step.
fn normalize_max_attempts(value: u32) -> u32 {
    if value == 0 {
        1
    } else {
        value
    }
}

/// A ContainerRun step's security fields as its state declares them
/// (ADR-087 D5; aegis-architecture ITEM-7): whether its root filesystem is
/// read-only (the runner then mounts a writable tmpfs at /tmp), and the
/// user it runs as. An empty or blank user is the image's own.
fn container_run_security(req: &ExecuteContainerRunRequest) -> (bool, Option<String>) {
    let user = req.run_as_user.trim();
    (
        req.read_only_root_filesystem,
        (!user.is_empty()).then(|| user.to_string()),
    )
}

/// Implementation of the AegisRuntime gRPC service
pub struct AegisRuntimeService {
    execution_service: Arc<dyn ExecutionService>,
    validation_service: Arc<ValidationService>,
    grpc_auth: Option<GrpcIamAuthInterceptor>,
    attestation_service:
        Option<Arc<dyn crate::infrastructure::seal::attestation::AttestationService>>,
    tool_invocation_service:
        Option<Arc<crate::application::tool_invocation_service::ToolInvocationService>>,
    cortex_client: Option<Arc<crate::infrastructure::CortexGrpcClient>>,
    /// BC-8: Stimulus routing service (ADR-021). Optional until wired.
    stimulus_service: Option<Arc<dyn StimulusService>>,
    /// BC-3: Container step runner use case (ADR-050). Optional until wired.
    run_container_step_use_case: Option<Arc<RunContainerStepUseCase>>,
    /// Container states' services (AEGIS ADR-169, Update of 2026-12-19).
    /// Unset: every service is refused.
    state_services_use_case:
        Option<Arc<crate::application::state_services::StateServicesUseCase>>,
    /// The image.build use case (AEGIS ADR-174), on a build host only.
    /// Unset: every image build is refused, this node being no build host.
    run_image_build_use_case:
        Option<Arc<crate::application::run_image_build::RunImageBuildUseCase>>,
    /// BC-1: Agent lifecycle service for resolving agent name → UUID at execution time (Phase 1b).
    agent_service: Option<Arc<dyn AgentLifecycleService>>,
    /// ADR-075: Discovery service for semantic search over agents and workflows.
    discovery_service: Option<Arc<dyn DiscoveryService>>,
    /// BC-7: Volume lifecycle service for workspace volume provisioning (ADR-032/087).
    volume_service: Option<Arc<dyn VolumeService>>,
    /// The bounds a workspace volume the worker asks for must keep
    /// (aegis-architecture ITEM-73).
    workspace_volume_limits: WorkspaceVolumeLimits,
    /// ADR-103: Output handler service for post-execution egress dispatch.
    output_handler_service:
        Option<Arc<dyn crate::application::output_handler_service::OutputHandlerService>>,
    /// gRPC client to the host-side FUSE daemon's FuseMountService (ADR-107).
    /// Used by `destroy_workspace_volume` to unmount FUSE mounts before volume destruction.
    fuse_mount_client: Option<
        crate::infrastructure::aegis_runtime_proto::fuse_mount_service_client::FuseMountServiceClient<
            tonic::transport::Channel,
        >,
    >,
    /// BC-7: the FSAL a new workspace volume's first files are written
    /// through (ADR-087 D6). Unset: a request that brings files is refused.
    fsal: Option<Arc<crate::domain::fsal::AegisFSAL>>,
    /// Answers the definition a workflow run starts on (zaru ITEM-2063).
    /// Unset: `GetWorkflowDefinition` is unavailable on this node.
    workflow_definitions:
        Option<Arc<dyn crate::application::register_workflow::RunnableWorkflowDefinitions>>,
}

impl AegisRuntimeService {
    /// Resolve the effective tenant for a gRPC request, honoring the
    /// `x-tenant-id` metadata key when the caller is a service account.
    ///
    /// Delegates to the canonical domain-layer gate [`resolve_effective_tenant`]
    /// (ADR-100).
    fn tenant_id_from_request<T>(
        identity: Option<&UserIdentity>,
        request: &Request<T>,
    ) -> TenantId {
        let delegation = request
            .metadata()
            .get("x-tenant-id")
            .and_then(|v| v.to_str().ok());
        resolve_effective_tenant(identity, delegation)
    }

    /// The tenant a workflow interpreter's call acts in: for a service
    /// account, the tenant it delegates to by `x-tenant-id`, else by the
    /// request's own `body_tenant`; for any other caller, its own tenant.
    fn step_tenant<T>(
        auth: Option<(UserIdentity, TenantId, ScopeGuard)>,
        request: &Request<T>,
        body_tenant: &str,
    ) -> TenantId {
        let delegation = request
            .metadata()
            .get("x-tenant-id")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
            .or(Some(body_tenant).filter(|s| !s.is_empty()));
        match auth {
            Some((identity, _, _))
                if matches!(identity.identity_kind, IdentityKind::ServiceAccount { .. }) =>
            {
                resolve_effective_tenant(Some(&identity), delegation)
            }
            Some((_, tenant_id, _)) => tenant_id,
            None => resolve_effective_tenant(None, delegation),
        }
    }

    /// The tenant whose patterns a call reads or stores: for a service
    /// account the one it names, by the request's own `body_tenant` or else by
    /// `x-tenant-id`; for any other caller its own, the only one it may name.
    /// A service account that names none is refused: no tenant is meant then.
    fn pattern_tenant<T>(
        auth: Option<(UserIdentity, TenantId, ScopeGuard)>,
        request: &Request<T>,
        body_tenant: &str,
    ) -> Result<String, Status> {
        let Some((identity, tenant_id, _)) = auth else {
            return Ok(body_tenant.to_string());
        };
        if !matches!(identity.identity_kind, IdentityKind::ServiceAccount { .. }) {
            let own = tenant_id.to_string();
            if body_tenant.is_empty() || body_tenant == own {
                return Ok(own);
            }
            return Err(Status::permission_denied("tenant mismatch"));
        }
        let header = request
            .metadata()
            .get("x-tenant-id")
            .and_then(|v| v.to_str().ok());
        let named = [Some(body_tenant), header]
            .into_iter()
            .flatten()
            .find(|named| !named.is_empty())
            .ok_or_else(|| {
                Status::invalid_argument(
                    "a service account names the tenant, in tenant_id or x-tenant-id",
                )
            })?;
        TenantId::from_realm_slug(named)
            .map(|tenant| tenant.to_string())
            .map_err(|_| Status::invalid_argument("the tenant named is not a tenant's name"))
    }

    /// Refuse an authenticated caller other than a service account: `method`
    /// acts on a tenant or resource its request names, which only the
    /// workflow worker's service account may do (ITEM-73), as
    /// `InvokeOutputHandler` refuses. With gRPC authentication off there is
    /// no identity to refuse.
    fn service_account_only(
        auth: &Option<(UserIdentity, TenantId, ScopeGuard)>,
        method: &str,
    ) -> Result<(), Status> {
        match auth {
            Some((identity, _, _))
                if !matches!(identity.identity_kind, IdentityKind::ServiceAccount { .. }) =>
            {
                Err(Status::permission_denied(format!(
                    "{method} is callable only by a service account"
                )))
            }
            _ => Ok(()),
        }
    }

    fn zaru_tier_from_identity(identity: Option<&UserIdentity>) -> ZaruTier {
        match identity.map(|id| &id.identity_kind) {
            Some(IdentityKind::ConsumerUser { zaru_tier, .. }) => zaru_tier.clone(),
            // Operators and service accounts get Enterprise-level discovery access.
            Some(IdentityKind::Operator { .. } | IdentityKind::ServiceAccount { .. }) => {
                ZaruTier::Enterprise
            }
            Some(IdentityKind::TenantUser { .. } | IdentityKind::Workload { .. }) | None => {
                ZaruTier::Free
            }
        }
    }

    pub fn new(
        execution_service: Arc<dyn ExecutionService>,
        validation_service: Arc<ValidationService>,
    ) -> Self {
        Self {
            execution_service,
            validation_service,
            grpc_auth: None,
            attestation_service: None,
            tool_invocation_service: None,
            cortex_client: None,
            stimulus_service: None,
            run_container_step_use_case: None,
            state_services_use_case: None,
            run_image_build_use_case: None,
            agent_service: None,
            discovery_service: None,
            volume_service: None,
            workspace_volume_limits: WorkspaceVolumeLimits::default(),
            output_handler_service: None,
            fuse_mount_client: None,
            workflow_definitions: None,
            fsal: None,
        }
    }

    /// Set the SEAL services (optional)
    pub fn with_seal(
        mut self,
        attestation_service: Arc<dyn crate::infrastructure::seal::attestation::AttestationService>,
        tool_invocation_service: Arc<
            crate::application::tool_invocation_service::ToolInvocationService,
        >,
    ) -> Self {
        self.attestation_service = Some(attestation_service);
        self.tool_invocation_service = Some(tool_invocation_service);
        self
    }

    /// Enable IAM/OIDC auth checks on protected gRPC methods.
    pub fn with_grpc_auth(mut self, interceptor: GrpcIamAuthInterceptor) -> Self {
        self.grpc_auth = Some(interceptor);
        self
    }

    /// Set the Cortex gRPC client (optional — omit for memoryless mode, per ADR-042)
    pub fn with_cortex(
        mut self,
        cortex_client: Arc<crate::infrastructure::CortexGrpcClient>,
    ) -> Self {
        self.cortex_client = Some(cortex_client);
        self
    }

    /// Set the Stimulus routing service (optional — omit if BC-8 is not deployed)
    pub fn with_stimulus(mut self, stimulus_service: Arc<dyn StimulusService>) -> Self {
        self.stimulus_service = Some(stimulus_service);
        self
    }

    /// Set the container step runner use case (optional — omit if BC-3 ADR-050 is not needed)
    pub fn with_container_step_runner(mut self, use_case: Arc<RunContainerStepUseCase>) -> Self {
        self.run_container_step_use_case = Some(use_case);
        self
    }

    /// Run container states' services on this node (AEGIS ADR-169, Update
    /// of 2026-12-19, where a service is declared).
    pub fn with_state_services(
        mut self,
        use_case: Arc<crate::application::state_services::StateServicesUseCase>,
    ) -> Self {
        self.state_services_use_case = Some(use_case);
        self
    }

    /// Make this node a build host (AEGIS ADR-174 D1).
    pub fn with_image_builds(
        mut self,
        use_case: Arc<crate::application::run_image_build::RunImageBuildUseCase>,
    ) -> Self {
        self.run_image_build_use_case = Some(use_case);
        self
    }

    /// Set the agent lifecycle service for name-to-UUID resolution at execution time (Phase 1b).
    pub fn with_agent_service(mut self, svc: Arc<dyn AgentLifecycleService>) -> Self {
        self.agent_service = Some(svc);
        self
    }

    /// Set the discovery service for semantic search over agents and workflows (ADR-075).
    pub fn with_discovery_service(mut self, svc: Arc<dyn DiscoveryService>) -> Self {
        self.discovery_service = Some(svc);
        self
    }

    /// Set the volume lifecycle service for workspace volume provisioning (ADR-032/087).
    pub fn with_volume_service(mut self, svc: Arc<dyn VolumeService>) -> Self {
        self.volume_service = Some(svc);
        self
    }

    /// Bound the workspace volumes `CreateWorkspaceVolume` creates by the
    /// node's limits (aegis-architecture ITEM-73).
    pub fn with_workspace_volume_limits(mut self, limits: WorkspaceVolumeLimits) -> Self {
        self.workspace_volume_limits = limits;
        self
    }

    /// Attach an output handler service for post-execution egress dispatch (ADR-103).
    pub fn with_output_handler_service(
        mut self,
        svc: Arc<dyn crate::application::output_handler_service::OutputHandlerService>,
    ) -> Self {
        self.output_handler_service = Some(svc);
        self
    }

    /// Set what answers the definition a workflow run starts on (zaru ITEM-2063).
    pub fn with_workflow_definitions(
        mut self,
        definitions: Arc<dyn crate::application::register_workflow::RunnableWorkflowDefinitions>,
    ) -> Self {
        self.workflow_definitions = Some(definitions);
        self
    }

    /// Set the gRPC FUSE mount client for unmounting volumes on workspace destruction (ADR-107).
    pub fn with_fuse_mount_client(
        mut self,
        client: crate::infrastructure::aegis_runtime_proto::fuse_mount_service_client::FuseMountServiceClient<
            tonic::transport::Channel,
        >,
    ) -> Self {
        self.fuse_mount_client = Some(client);
        self
    }

    /// Set the FSAL a new workspace volume's first files are written through
    /// (ADR-087 D6).
    pub fn with_fsal(mut self, fsal: Arc<crate::domain::fsal::AegisFSAL>) -> Self {
        self.fsal = Some(fsal);
        self
    }

    /// Create a gRPC server instance
    pub fn into_server(self) -> AegisRuntimeServer<Self> {
        AegisRuntimeServer::new(self)
    }

    /// Authenticate the request and derive the effective `TenantId`.
    ///
    /// Returns `Ok(None)` for exempt methods. For authenticated calls, returns
    /// `Ok(Some((identity, tenant_id, scope_guard)))` where `tenant_id` incorporates
    /// the `x-aegis-tenant` admin override when applicable (gap 056-10), and
    /// `scope_guard` carries the resource:action scopes from the JWT.
    ///
    /// For service-account callers, the `x-tenant-id` delegation is applied
    /// on top of the interceptor-derived value via `tenant_id_from_request`.
    ///
    /// `method` is the RPC's name as the proto declares it (`ExecuteAgent`);
    /// the path checked against `exempt_methods` is [`method_path`] of it.
    async fn authorize<T>(
        &self,
        request: &Request<T>,
        method: &str,
    ) -> Result<Option<(UserIdentity, TenantId, ScopeGuard)>, Status> {
        if let Some(interceptor) = &self.grpc_auth {
            return validate_grpc_request(interceptor, request, &method_path(method)).await;
        }

        Ok(None)
    }
}

/// A repository step's answer as the worker reads it (AEGIS ADR-141 F5).
fn repository_action_response(
    answered: Result<
        crate::application::git_repo_service::RepositoryActionAnswer,
        crate::application::git_repo_service::RepositoryActionError,
    >,
) -> Result<Response<RunRepositoryActionResponse>, Status> {
    use crate::application::git_repo_service::RepositoryActionError;
    match answered {
        Ok(answer) => Ok(Response::new(RunRepositoryActionResponse {
            commit_sha: answer.commit_sha,
            branch: answer.branch,
            r#ref: answer.git_ref,
            diff: answer.diff,
            sentence: answer.sentence,
        })),
        Err(e @ (RepositoryActionError::UnknownAction(_) | RepositoryActionError::NoMessage)) => {
            Err(Status::invalid_argument(e.to_string()))
        }
        Err(e @ RepositoryActionError::RunNotFound(_)) => Err(Status::not_found(e.to_string())),
        Err(e @ RepositoryActionError::NotConfigured(_)) => Err(Status::unavailable(e.to_string())),
        Err(e @ RepositoryActionError::Failed(_)) => Err(Status::internal(e.to_string())),
    }
}

/// An image build that did no work: refused, in its own sentence.
fn image_build_refused(sentence: String) -> RunImageBuildResponse {
    RunImageBuildResponse {
        outcome: ImageBuildOutcome::Refused as i32,
        sentence: Some(sentence),
        ..Default::default()
    }
}

/// An image build's answer as the worker reads it (AEGIS ADR-174): on a
/// build, the output reference, the image id, and the registry and digest
/// only when pushed; otherwise the outcome and its sentence.
fn image_build_response(
    output: crate::application::run_image_build::RunImageBuildOutput,
) -> RunImageBuildResponse {
    use crate::application::run_image_build::ImageBuildOutcome as Outcome;
    use crate::domain::image_build::BuildOutput;
    let prefixed = |id: String| {
        if id.starts_with("sha256:") {
            id
        } else {
            format!("sha256:{id}")
        }
    };
    let mut response = RunImageBuildResponse {
        node_id: output.node_id,
        duration_ms: output.duration_ms,
        log: output.log,
        ..Default::default()
    };
    let (outcome, sentence) = match output.outcome {
        Outcome::Built { output, image_id } => {
            response.image = Some(output.reference());
            response.image_id = Some(prefixed(image_id));
            if let BuildOutput::Pushed {
                registry, digest, ..
            } = output
            {
                response.registry = Some(registry.trim_end_matches('/').to_string());
                response.digest = Some(prefixed(digest));
            }
            (ImageBuildOutcome::Built, None)
        }
        Outcome::Refused(sentence) => (ImageBuildOutcome::Refused, Some(sentence)),
        Outcome::Failed(sentence) => (ImageBuildOutcome::Failed, Some(sentence)),
        Outcome::TimedOut(sentence) => (ImageBuildOutcome::TimedOut, Some(sentence)),
    };
    response.outcome = outcome as i32;
    response.sentence = sentence;
    response
}

/// An image generation step's answer as the worker reads it (AEGIS ADR-143
/// I5a): the files written, or a refusal as its sentence with no file.
fn image_generate_response(
    answered: Result<
        crate::application::tool_invocation_service::ImageGenerateAnswer,
        crate::application::tool_invocation_service::ImageGenerateError,
    >,
) -> Result<Response<RunImageGenerateResponse>, Status> {
    use crate::application::tool_invocation_service::ImageGenerateError;
    match answered {
        Ok(answer) => Ok(Response::new(RunImageGenerateResponse {
            files: answer
                .files
                .into_iter()
                .map(|file| GeneratedFile {
                    volume_id: file.volume_id.to_string(),
                    path: file.path,
                    content_type: file.content_type,
                    size_bytes: file.size_bytes,
                })
                .collect(),
            sentence: answer.sentence,
        })),
        Err(e @ ImageGenerateError::RunNotFound(_)) => Err(Status::not_found(e.to_string())),
        Err(e @ ImageGenerateError::NotConfigured(_)) => Err(Status::unavailable(e.to_string())),
        Err(e @ ImageGenerateError::Failed(_)) => Err(Status::internal(e.to_string())),
    }
}

fn normalize_judge_weight(weight: f32) -> f64 {
    if weight > 0.0 {
        weight as f64
    } else {
        DEFAULT_JUDGE_WEIGHT
    }
}

#[tonic::async_trait]
impl AegisRuntime for AegisRuntimeService {
    type ExecuteAgentStream = ReceiverStream<Result<ExecutionEvent, Status>>;

    /// Execute an agent with 100monkeys iterative refinement
    /// Streams execution events in real-time
    async fn execute_agent(
        &self,
        request: Request<ExecuteAgentRequest>,
    ) -> Result<Response<Self::ExecuteAgentStream>, Status> {
        let auth = self.authorize(&request, "ExecuteAgent").await?;
        let (identity, tenant_id, scope_guard) = match auth {
            Some((id, tid, sg)) => {
                // For service accounts, apply x-tenant-id delegation on top of the
                // interceptor-derived tenant (ADR-100).
                let effective_tid = Self::tenant_id_from_request(Some(&id), &request);
                // Use effective_tid (service-account delegation) if it differs from the
                // interceptor's derived tenant, otherwise use the interceptor's value
                // (which includes x-aegis-tenant admin override).
                let final_tid = if matches!(
                    id.identity_kind,
                    crate::domain::iam::IdentityKind::ServiceAccount { .. }
                ) {
                    effective_tid
                } else {
                    tid
                };
                (Some(id), final_tid, sg)
            }
            None => (
                None,
                Self::tenant_id_from_request(None, &request),
                ScopeGuard::default(),
            ),
        };
        // ADR-087: only a service account names a workflow run or a workspace
        // volume (ITEM-443).
        let names = |id: &Option<String>| id.as_deref().is_some_and(|id| !id.is_empty());
        if (names(&request.get_ref().workflow_execution_id)
            || names(&request.get_ref().workspace_volume_id))
            && identity.as_ref().is_some_and(|caller| {
                !matches!(caller.identity_kind, IdentityKind::ServiceAccount { .. })
            })
        {
            return Err(Status::permission_denied(
                "only a service account may name a workflow execution or a workspace volume",
            ));
        }
        if identity.is_some() {
            scope_guard.require("agent:execute").map_err(|(_, body)| {
                tonic::Status::permission_denied(
                    body.0
                        .get("required")
                        .and_then(|v| v.as_str())
                        .unwrap_or("insufficient_scope"),
                )
            })?;
        }
        let req = request.into_inner();

        // ADR-016: only a service account names a parent run. Refused before
        // anything is looked up (ITEM-424).
        if req.parent_execution_id.is_some()
            && identity.as_ref().is_some_and(|caller| {
                !matches!(caller.identity_kind, IdentityKind::ServiceAccount { .. })
            })
        {
            return Err(Status::permission_denied(
                "only a service account may name a parent execution",
            ));
        }

        // An id the request names is read, or the call is refused: text that
        // is no id is never taken as none, so the run, the workspace and each
        // attachment the caller named are the ones the agent starts with
        // (aegis-architecture ITEM-632). Read before anything is looked up.
        let workflow_execution_id =
            parse_optional_wf_id(req.workflow_execution_id.as_deref().unwrap_or_default())?;
        let workspace_volume_id = req
            .workspace_volume_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(|id| parse_uuid_field(id, "workspace_volume_id"))
            .transpose()?
            .map(crate::domain::shared_kernel::VolumeId);
        let mut attachments = Vec::with_capacity(req.attachments.len());
        for a in &req.attachments {
            let volume_uuid = parse_uuid_field(&a.volume_id, "AttachmentRef.volume_id")?;
            // Reject negative size loudly: silent coercion to 0 hides client
            // bugs.
            let size = u64::try_from(a.size)
                .map_err(|_| Status::invalid_argument("AttachmentRef.size must be non-negative"))?;
            attachments.push(crate::domain::execution::AttachmentRef {
                volume_id: crate::domain::shared_kernel::VolumeId(volume_uuid),
                path: a.path.clone(),
                name: a.name.clone(),
                mime_type: a.mime_type.clone(),
                size,
                sha256: a.sha256.clone(),
            });
        }

        // Parse agent_id — accept UUID or human-readable name (resolved via agent_service)
        let agent_id = if let Ok(id) = AgentId::from_string(&req.agent_id) {
            id
        } else if let Some(ref svc) = self.agent_service {
            match svc
                .lookup_agent_visible_for_tenant(&tenant_id, &req.agent_id)
                .await
            {
                Ok(Some(id)) => id,
                Ok(None) => {
                    return Err(Status::not_found(format!(
                        "Agent '{}' not found; deploy it with `aegis agent deploy` first",
                        req.agent_id
                    )))
                }
                Err(e) => {
                    return Err(Status::internal(format!(
                        "Failed to resolve agent '{}': {e}",
                        req.agent_id
                    )))
                }
            }
        } else {
            return Err(Status::invalid_argument(format!(
                "Invalid agent_id '{}': not a UUID and agent name resolution is unavailable",
                req.agent_id
            )));
        };

        // Create execution input
        let payload = if req.context_json.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_str(&req.context_json)
                .map_err(|e| Status::invalid_argument(format!("Invalid context_json: {e}")))?
        };

        let resolved_intent = req.intent.filter(|s| !s.is_empty());

        let mut input_payload = serde_json::Map::new();
        input_payload.insert("context_overrides".to_string(), payload);
        input_payload.insert(
            "tenant_id".to_string(),
            serde_json::Value::String(tenant_id.to_string()),
        );
        if !req.input.is_empty() {
            input_payload.insert(
                "workflow_input".to_string(),
                serde_json::Value::String(req.input.clone()),
            );
        }

        let input = ExecutionInput {
            intent: resolved_intent,
            input: serde_json::Value::Object(input_payload),
            workspace_volume_id,
            workspace_volume_mount_path: req
                .workspace_volume_mount_path
                .filter(|s| !s.is_empty())
                .map(std::path::PathBuf::from)
                .or_else(|| Some(std::path::PathBuf::from("/workspace"))),
            // The workspace's storage path is its volume record's own, which
            // the start resolves; the request's is never taken (AEGIS
            // ITEM-176).
            workspace_remote_path: None,
            workflow_execution_id,
            attachments,
        };

        // Channel for streaming events
        let (tx, rx) = mpsc::channel(100);

        // ADR-083: a service account may name the context (the Temporal worker
        // calls back with the one its workflow input carries); any other
        // caller runs in their own, as over HTTP (ITEM-424).
        let named_context = req.security_context_name.clone().filter(|s| !s.is_empty());
        let security_context_name = match identity.as_ref() {
            Some(caller)
                if !matches!(caller.identity_kind, IdentityKind::ServiceAccount { .. }) =>
            {
                caller.to_security_context_name()
            }
            Some(caller) => named_context.unwrap_or_else(|| caller.to_security_context_name()),
            None => named_context.unwrap_or_else(|| "aegis-system-operator".to_string()),
        };

        // Clone for async task
        let execution_service = self.execution_service.clone();
        let tx_clone = tx.clone();

        // Spawn execution task
        tokio::spawn(async move {
            // Send ExecutionStarted event
            let _ = tx_clone
                .send(Ok(ExecutionEvent {
                    event: Some(execution_event::Event::ExecutionStarted(ExecutionStarted {
                        execution_id: uuid::Uuid::new_v4().to_string(),
                        agent_id: agent_id.0.to_string(),
                        started_at: Utc::now().to_rfc3339(),
                    })),
                }))
                .await;

            // Check for ADR-016 nested execution
            let start_result = if let Some(parent_execution_id_str) = req.parent_execution_id {
                let parent_id = match crate::domain::execution::ExecutionId::from_string(
                    &parent_execution_id_str,
                ) {
                    Ok(id) => id,
                    Err(e) => {
                        let _ = tx_clone
                            .send(Ok(ExecutionEvent {
                                event: Some(execution_event::Event::ExecutionFailed(
                                    ExecutionFailed {
                                        execution_id: uuid::Uuid::new_v4().to_string(),
                                        reason: format!("Invalid parent_execution_id: {e}"),
                                        total_iterations: 0,
                                        failed_at: Utc::now().to_rfc3339(),
                                    },
                                )),
                            }))
                            .await;
                        return;
                    }
                };
                execution_service
                    .start_child_execution(agent_id, input, parent_id)
                    .await
            } else {
                execution_service
                    .start_execution(agent_id, input, security_context_name, identity.as_ref())
                    .await
            };

            // Start execution
            match start_result {
                Ok(execution_id) => {
                    // Stream execution events
                    match execution_service.stream_execution(execution_id).await {
                        Ok(stream) => {
                            forward_execution_events(
                                stream,
                                &*execution_service,
                                &tenant_id,
                                execution_id,
                                &tx_clone,
                            )
                            .await;
                        }
                        Err(e) => {
                            let _ = tx_clone
                                .send(Ok(ExecutionEvent {
                                    event: Some(execution_event::Event::ExecutionFailed(
                                        ExecutionFailed {
                                            execution_id: execution_id.to_string(),
                                            reason: format!("Failed to stream execution: {e}"),
                                            total_iterations: 0,
                                            failed_at: Utc::now().to_rfc3339(),
                                        },
                                    )),
                                }))
                                .await;
                        }
                    }
                }
                Err(e) => {
                    if let Some(status) = start_to_try_again(&e) {
                        let _ = tx_clone.send(Err(status)).await;
                        return;
                    }
                    let _ = tx_clone
                        .send(Ok(ExecutionEvent {
                            event: Some(execution_event::Event::ExecutionFailed(ExecutionFailed {
                                execution_id: uuid::Uuid::new_v4().to_string(),
                                reason: format!("Failed to start execution: {e}"),
                                total_iterations: 0,
                                failed_at: Utc::now().to_rfc3339(),
                            })),
                        }))
                        .await;
                }
            }
        });

        // Drop the outer sender so the gRPC stream closes once the spawned task
        // finishes and releases its cloned sender.
        drop(tx);

        Ok(Response::new(ReceiverStream::new(rx)))
    }

    /// A workflow runs no shell command in the orchestrator: every call is
    /// refused, naming ContainerRun, and no process starts
    /// (security-audits/019).
    async fn execute_system_command(
        &self,
        request: Request<ExecuteSystemCommandRequest>,
    ) -> Result<Response<ExecuteSystemCommandResponse>, Status> {
        self.authorize(&request, "ExecuteSystemCommand").await?;
        Err(Status::unimplemented(
            crate::domain::workflow::SYSTEM_STATE_REFUSAL,
        ))
    }

    /// Validate output using gradient scoring (judge agents)
    async fn validate_with_judges(
        &self,
        request: Request<ValidateRequest>,
    ) -> Result<Response<ValidateResponse>, Status> {
        let auth = self.authorize(&request, "ValidateWithJudges").await?;
        // Only the workflow worker asks for a verdict (ITEM-443).
        Self::service_account_only(&auth, "ValidateWithJudges")?;
        // The run's tenant, which the workflow interpreter's service account
        // names by `x-tenant-id`.
        let tenant_id = Self::step_tenant(auth, &request, "");
        let req = request.into_inner();

        // Each judge by its agent id or its name, the name looked for among
        // the agents the run's tenant sees, as ExecuteAgent takes an agent;
        // per-judge weights are preserved (ADR-017).
        let mut judge_configs: Vec<(AgentId, f64)> = Vec::with_capacity(req.judges.len());
        for j in &req.judges {
            let judge_id = if let Ok(id) = AgentId::from_string(&j.agent_id) {
                id
            } else if let Some(ref svc) = self.agent_service {
                match svc
                    .lookup_agent_visible_for_tenant(&tenant_id, &j.agent_id)
                    .await
                {
                    Ok(Some(id)) => id,
                    Ok(None) => {
                        return Err(Status::not_found(format!(
                            "Judge agent '{}' not found",
                            j.agent_id
                        )))
                    }
                    Err(e) => {
                        return Err(Status::internal(format!(
                            "Failed to resolve judge agent '{}': {e}",
                            j.agent_id
                        )))
                    }
                }
            } else {
                return Err(Status::invalid_argument(format!(
                    "Invalid judge agent_id '{}': not a UUID and agent name resolution is unavailable",
                    j.agent_id
                )));
            };
            judge_configs.push((judge_id, normalize_judge_weight(j.weight)));
        }

        // Parse context_json once; extract execution_id/agent_id for proper child-execution linking
        let context_value: Option<serde_json::Value> = if req.context_json.is_empty() {
            None
        } else {
            Some(
                serde_json::from_str(&req.context_json)
                    .map_err(|e| Status::invalid_argument(format!("Invalid context_json: {e}")))?,
            )
        };

        let exec_id = context_value
            .as_ref()
            .and_then(|v| v["execution_id"].as_str())
            .and_then(|s| crate::domain::execution::ExecutionId::from_string(s).ok())
            .unwrap_or_default();

        let agent_id = context_value
            .as_ref()
            .and_then(|v| v["agent_id"].as_str())
            .and_then(|s| AgentId::from_string(s).ok())
            .unwrap_or_default();

        // Map proto ConsensusConfig → domain ConsensusConfig (ADR-017)
        use crate::domain::workflow::{ConsensusConfig, ConsensusStrategy};
        let consensus_config: Option<ConsensusConfig> = req.consensus.map(|c| {
            let strategy = match c.strategy {
                1 => ConsensusStrategy::Majority,
                2 => ConsensusStrategy::Unanimous,
                _ => ConsensusStrategy::WeightedAverage,
            };
            ConsensusConfig {
                strategy,
                threshold: c.threshold.map(|t| t as f64),
                min_agreement_confidence: c.agreement.map(|a| a as f64),
                n: c.n.map(|n| n as usize),
                min_judges_required: 1,
                confidence_weighting: None,
            }
        });

        // Determine binary pass/fail threshold — ADR-017 §3 specifies default 0.8
        let binary_threshold = consensus_config
            .as_ref()
            .and_then(|c| c.threshold)
            .unwrap_or(0.8);

        // Build domain ValidationRequest
        use crate::domain::validation::ValidationRequest;
        let validation_req = ValidationRequest {
            content: req.output,
            criteria: req.task,
            context: context_value,
        };

        match self
            .validation_service
            .validate_with_judges(
                exec_id,
                agent_id,
                0, // iteration_number tracked by Temporal workflow, not this endpoint
                validation_req,
                judge_configs,
                consensus_config,
                DEFAULT_VALIDATION_TIMEOUT_SECS, // 300 second timeout
                DEFAULT_VALIDATION_POLL_INTERVAL_MS, // 1000ms poll interval
                &tenant_id,
                // The worker names the workflow execution as the judged
                // execution; a judge started top-level acts for its starter
                // (AEGIS security-audits/015, C).
                &crate::application::validation_service::JudgeAttribution::workflow_step(Some(
                    exec_id.0,
                )),
            )
            .await
        {
            Ok(consensus) => {
                let individual_results = consensus
                    .individual_results
                    .into_iter()
                    .map(|(agent_id, r)| JudgeResult {
                        judge_id: agent_id.0.to_string(),
                        score: r.score as f32,
                        confidence: r.confidence as f32,
                        reasoning: r.reasoning,
                    })
                    .collect();

                Ok(Response::new(ValidateResponse {
                    score: consensus.final_score as f32,
                    confidence: consensus.consensus_confidence as f32,
                    reasoning: format!("Consensus reached with strategy: {}", consensus.strategy),
                    binary_valid: consensus.final_score >= binary_threshold,
                    individual_results,
                }))
            }
            Err(e) => Err(Status::internal(format!("Validation failed: {e}"))),
        }
    }

    /// Attest an agent to receive an SEAL Security Token
    async fn attest_agent(
        &self,
        request: Request<AttestAgentRequest>,
    ) -> Result<Response<AttestAgentResponse>, Status> {
        let _identity = self.authorize(&request, "AttestAgent").await?;
        let req = request.into_inner();

        let attestation_service = self.attestation_service.as_ref().ok_or_else(|| {
            Status::failed_precondition("SEAL attestation service is not configured")
        })?;

        let attestation_req = crate::infrastructure::seal::attestation::AttestationRequest {
            workload: None,
            agent_id: Some(req.agent_id),
            execution_id: Some(req.execution_id),
            container_id: Some(req.container_id),
            public_key_pem: req.public_key_pem,
            security_context: None,
            principal_subject: None,
            user_id: None,
            caller_identity_kind: None,
            workload_id: None,
            zaru_tier: None,
            // gRPC attestation is used by agent containers which run under the
            // system tenant (orchestrator-managed workloads).
            tenant_id: crate::domain::tenant::TenantId::system(),
            realm: crate::domain::iam::RealmKind::System,
            task_summary: None,
            // Zaru ADR-0071 D1 (c): no person's own session token attests
            // here; an agent's session is a run's own, and it reaches no
            // connection. Its calls are held to its run's scopes, and to
            // none when the run cannot be read (aa ITEM-417).
            attested_by: crate::domain::seal_session::AttestingCredential::Issued,
            sign_in_client: None,
            // An agent's container presents no API key.
            key_scopes: None,
        };

        match attestation_service.attest(attestation_req).await {
            Ok(res) => Ok(Response::new(AttestAgentResponse {
                // Sent to the agent that attested; the generated type holds a String.
                security_token: res.security_token.expose_owned(),
            })),
            Err(e) => Err(Status::internal(format!("Attestation failed: {e}"))),
        }
    }

    /// Invoke a tool via orchestrator mediation (SEAL)
    async fn invoke_tool(
        &self,
        request: Request<InvokeToolRequest>,
    ) -> Result<Response<InvokeToolResponse>, Status> {
        let _identity = self.authorize(&request, "InvokeTool").await?;

        // The SEAL protocol requires 'protocol' and 'timestamp' fields for replay
        // protection and canonical signing (ADR-035 §3). The current protobuf schema
        // for InvokeToolRequest does not carry these fields. Agents must use the HTTP
        // POST /v1/seal/tool/invoke endpoint until the proto is updated.
        Err(Status::unimplemented(
            "SEAL InvokeTool via gRPC requires protocol and timestamp fields \
             not present in this protobuf version; use the HTTP SEAL endpoint",
        ))
    }

    /// Ingest an external stimulus and route it to a workflow (BC-8 — ADR-021).
    async fn ingest_stimulus(
        &self,
        request: Request<IngestStimulusRequest>,
    ) -> Result<Response<IngestStimulusResponse>, Status> {
        let auth = self.authorize(&request, "IngestStimulus").await?;
        let (identity, tenant_id, scope_guard) = match auth {
            Some((id, tid, sg)) => {
                let effective_tid = Self::tenant_id_from_request(Some(&id), &request);
                let final_tid = if matches!(
                    id.identity_kind,
                    crate::domain::iam::IdentityKind::ServiceAccount { .. }
                ) {
                    effective_tid
                } else {
                    tid
                };
                (Some(id), final_tid, sg)
            }
            None => (
                None,
                Self::tenant_id_from_request(None, &request),
                ScopeGuard::default(),
            ),
        };
        if identity.is_some() {
            scope_guard.require("workflow:run").map_err(|(_, body)| {
                tonic::Status::permission_denied(
                    body.0
                        .get("required")
                        .and_then(|v| v.as_str())
                        .unwrap_or("insufficient_scope"),
                )
            })?;
        }
        let req = request.into_inner();
        let (stimulus_id, workflow_execution_id) = self
            .ingest_stimulus_rpc(
                req.source_name,
                req.content,
                req.idempotency_key,
                req.headers,
                tenant_id,
            )
            .await?;
        Ok(Response::new(IngestStimulusResponse {
            stimulus_id,
            workflow_execution_id,
        }))
    }

    /// Start a container state's services (AEGIS ADR-169, Update of
    /// 2026-12-19, where a service is declared).
    async fn start_state_services(
        &self,
        request: Request<StartStateServicesRequest>,
    ) -> Result<Response<StartStateServicesResponse>, Status> {
        let auth = self.authorize(&request, "StartStateServices").await?;
        Self::service_account_only(&auth, "StartStateServices")?;
        let tenant_id = Self::step_tenant(auth, &request, &request.get_ref().tenant_id);
        let req = request.into_inner();
        let use_case = self
            .state_services_use_case
            .as_ref()
            .ok_or_else(|| Status::unavailable("services are not configured on this node"))?;
        let (run, state) = state_of(&req.execution_id, &req.state_name)?;
        let services = req
            .services
            .into_iter()
            .map(service_from_wire)
            .collect::<Result<Vec<_>, Status>>()?;
        let started = use_case
            .start(run, &tenant_id, &state, &services)
            .await
            .map_err(Status::failed_precondition)?;
        Ok(Response::new(StartStateServicesResponse {
            services: started
                .into_iter()
                .map(|s| StartedService {
                    name: s.name,
                    address: s.address.to_string(),
                })
                .collect(),
        }))
    }

    /// Remove a container state's services when it ends.
    async fn stop_state_services(
        &self,
        request: Request<StopStateServicesRequest>,
    ) -> Result<Response<StopStateServicesResponse>, Status> {
        let auth = self.authorize(&request, "StopStateServices").await?;
        Self::service_account_only(&auth, "StopStateServices")?;
        // The tenant the services are removed in, resolved as
        // `StartStateServices` resolved the one they were started in: a
        // state started in another tenant keeps its services (ITEM-73).
        let tenant_id = Self::step_tenant(auth, &request, &request.get_ref().tenant_id);
        let req = request.into_inner();
        let use_case = self
            .state_services_use_case
            .as_ref()
            .ok_or_else(|| Status::unavailable("services are not configured on this node"))?;
        let (run, state) = state_of(&req.execution_id, &req.state_name)?;
        let removed = use_case.stop(run, &tenant_id, &state).await;
        Ok(Response::new(StopStateServicesResponse {
            removed: removed as u32,
        }))
    }

    /// Execute a deterministic CI/CD container step (ADR-050).
    async fn execute_container_run(
        &self,
        request: Request<ExecuteContainerRunRequest>,
    ) -> Result<Response<ExecuteContainerRunResponse>, Status> {
        let ends_at = step_time_ends_at(request.metadata());
        let auth = self.authorize(&request, "ExecuteContainerRun").await?;
        Self::service_account_only(&auth, "ExecuteContainerRun")?;
        let ends_at = ends_at?;
        // The tenant the step's run is read in (AEGIS ADR-141 F6): the
        // service account's delegation, by `x-tenant-id` or else the
        // request's own `tenant_id`.
        let tenant_id = Self::step_tenant(auth, &request, &request.get_ref().tenant_id);
        // The worker's call the step is for, the same when it is sent again
        // (zaru ITEM-1946).
        let call = request
            .metadata()
            .get("x-aegis-step-call")
            .and_then(|value| value.to_str().ok())
            .filter(|call| !call.is_empty() && call.len() <= 512)
            .map(str::to_string);
        let req = request.into_inner();
        let (read_only_root_filesystem, run_as_user) = container_run_security(&req);
        // The run the step names is read before anything else of the step:
        // text that is no id is refused, never taken as none
        // (aegis-architecture ITEM-632).
        let workflow_execution_id = parse_optional_wf_id(&req.workflow_execution_id)?;

        let use_case = self
            .run_container_step_use_case
            .as_ref()
            .ok_or_else(|| Status::unavailable("ContainerRun is not configured on this node"))?;

        use crate::application::run_container_step::RunContainerStepInput;
        use crate::domain::agent::ImagePullPolicy;
        use crate::domain::execution::ExecutionId;
        use crate::domain::runtime::{ContainerResources, ContainerVolumeMount};
        use crate::domain::workflow::StateName;
        use std::collections::HashMap;

        let execution_id = ExecutionId::from_string(&req.execution_id)
            .map_err(|e| Status::invalid_argument(format!("Invalid execution_id: {e}")))?;

        let state_name = StateName::new(req.state_name.clone())
            .map_err(|e| Status::invalid_argument(format!("Invalid state_name: {e}")))?;

        let image_pull_policy = match req.image_pull_policy.to_lowercase().as_str() {
            "always" => ImagePullPolicy::Always,
            "never" => ImagePullPolicy::Never,
            _ => ImagePullPolicy::IfNotPresent,
        };

        let volumes: Vec<ContainerVolumeMount> = req
            .volumes
            .into_iter()
            .map(|v| ContainerVolumeMount {
                name: v.name,
                mount_path: v.mount_path,
                read_only: v.read_only,
            })
            .collect();

        let resources = if let Some(res) = req.resources {
            let timeout = if res.timeout.is_empty() {
                None
            } else {
                match humantime_serde::re::humantime::parse_duration(&res.timeout) {
                    Ok(dur) => Some(crate::domain::time_span::held(dur)),
                    Err(e) => {
                        return Err(Status::invalid_argument(format!(
                            "Invalid timeout duration '{}': {e}",
                            res.timeout
                        )));
                    }
                }
            };
            Some(ContainerResources {
                cpu: if res.cpu_millicores == 0 {
                    None
                } else {
                    Some(res.cpu_millicores)
                },
                memory: if res.memory.is_empty() {
                    None
                } else {
                    Some(res.memory)
                },
                timeout,
            })
        } else {
            None
        };

        let env: HashMap<String, String> = req.env;

        let max_attempts = normalize_max_attempts(req.max_attempts);

        let input = RunContainerStepInput {
            execution_id,
            state_name,
            name: req.name,
            image: req.image,
            image_pull_policy,
            command: req.command,
            env,
            workdir: if req.workdir.is_empty() {
                None
            } else {
                Some(req.workdir)
            },
            volumes,
            resources,
            registry_credentials: if req.registry_credentials.is_empty() {
                None
            } else {
                Some(req.registry_credentials)
            },
            max_attempts,
            shell: req.shell,
            // ADR-087 D5: the state's declared user and read-only root, as
            // the worker sends them (aegis-architecture ITEM-7).
            read_only_root_filesystem,
            run_as_user,
            // The state's policy, validated again as a manifest's is (AEGIS
            // ADR-169, Update of 2026-12-19, item 2); the run's context
            // bounds it when the step is placed.
            network: crate::infrastructure::network_layer::wire::policy_from_wire(req.network)
                .map_err(|refusal| {
                    Status::invalid_argument(format!("the step's network: {refusal}"))
                })?,
            workflow_execution_id,
            tenant_id,
            cache: req.cache.map(|c| crate::domain::workflow::StepCache {
                key: c.key,
                restore_keys: c.restore_keys,
                paths: c.paths,
            }),
            artifacts: req
                .artifacts
                .map(|a| crate::domain::workflow::StepArtifacts {
                    name: a.name,
                    paths: a.paths,
                    expire_in: (!a.expire_in.is_empty()).then_some(a.expire_in),
                }),
        };

        match use_case.run_called_until(input, call, ends_at).await {
            Ok(output) => Ok(Response::new(ExecuteContainerRunResponse {
                exit_code: output.exit_code,
                stdout: output.stdout,
                stderr: output.stderr,
                duration_ms: output.duration_ms,
                attempts: output.attempts,
                cache_restored_key: output.files.restored_key.unwrap_or_default(),
                cache_saved: output.files.cache_saved,
                artifacts_kept: output.files.artifacts_kept,
                network: Some(crate::infrastructure::network_layer::wire::summary_to_wire(
                    output.network,
                )),
            })),
            Err(error) => Err(container_step_status(error)),
        }
    }

    /// One of the workflow interpreter's own repository steps on the
    /// repository its run holds (AEGIS ADR-141 F5): `diff`, `commit` or
    /// `land`, through the tool invocation service, which acts only on that
    /// repository and gates a landing on its person's approval (F8). A
    /// refusal is answered in the response's `sentence`.
    async fn run_repository_action(
        &self,
        request: Request<RunRepositoryActionRequest>,
    ) -> Result<Response<RunRepositoryActionResponse>, Status> {
        let auth = self.authorize(&request, "RunRepositoryAction").await?;
        Self::service_account_only(&auth, "RunRepositoryAction")?;
        let tenant_id = Self::step_tenant(auth, &request, "");
        let req = request.into_inner();
        let run = uuid::Uuid::parse_str(&req.workflow_execution_id).map_err(|e| {
            Status::invalid_argument(format!(
                "invalid workflow_execution_id '{}': {e}",
                req.workflow_execution_id
            ))
        })?;
        let service = self.tool_invocation_service.as_ref().ok_or_else(|| {
            Status::unavailable("repository steps are not configured on this node")
        })?;
        repository_action_response(
            service
                .run_repository_action(
                    &tenant_id,
                    run,
                    req.state_name.as_deref(),
                    &req.action,
                    req.message.as_deref(),
                )
                .await,
        )
    }

    /// A workflow's host and fleet actions (AEGIS ADR-157 D4):
    /// host_state_plan, host_state_apply, edge_fleet_invoke,
    /// edge_daemon_release and http_check,
    /// run through the tool invocation service in the run's tenant and
    /// attested as the run. A refusal is answered in `sentence`.
    async fn run_host_action(
        &self,
        request: Request<crate::infrastructure::aegis_runtime_proto::RunHostActionRequest>,
    ) -> Result<Response<crate::infrastructure::aegis_runtime_proto::RunHostActionResponse>, Status>
    {
        let auth = self.authorize(&request, "RunHostAction").await?;
        Self::service_account_only(&auth, "RunHostAction")?;
        let tenant_id = Self::step_tenant(auth, &request, "");
        let req = request.into_inner();
        let run = uuid::Uuid::parse_str(&req.workflow_execution_id).map_err(|e| {
            Status::invalid_argument(format!(
                "invalid workflow_execution_id '{}': {e}",
                req.workflow_execution_id
            ))
        })?;
        let service = self
            .tool_invocation_service
            .as_ref()
            .ok_or_else(|| Status::unavailable("host actions are not configured on this node"))?;
        let answer = service
            .run_host_action(
                &tenant_id,
                run,
                req.state_name.as_deref(),
                &req.action,
                &req.args_json,
            )
            .await;
        Ok(Response::new(
            crate::infrastructure::aegis_runtime_proto::RunHostActionResponse {
                result_json: answer.result.to_string(),
                ok: answer.ok,
                sentence: answer.sentence,
            },
        ))
    }

    /// The workflow interpreter's own image generation step (AEGIS ADR-143
    /// I5a): images from a prompt with the node's image generation model,
    /// written into the workflow execution's volume through the tool
    /// invocation service, `aegis.image.generate`'s path. A refusal is
    /// answered in the response's `sentence`.
    async fn run_image_generate(
        &self,
        request: Request<RunImageGenerateRequest>,
    ) -> Result<Response<RunImageGenerateResponse>, Status> {
        let auth = self.authorize(&request, "RunImageGenerate").await?;
        Self::service_account_only(&auth, "RunImageGenerate")?;
        let tenant_id = Self::step_tenant(auth, &request, "");
        let req = request.into_inner();
        let run = uuid::Uuid::parse_str(&req.workflow_execution_id).map_err(|e| {
            Status::invalid_argument(format!(
                "invalid workflow_execution_id '{}': {e}",
                req.workflow_execution_id
            ))
        })?;
        let service = self.tool_invocation_service.as_ref().ok_or_else(|| {
            Status::unavailable("image generation steps are not configured on this node")
        })?;
        let step = crate::application::tool_invocation_service::ImageGenerateStep {
            prompt: req.prompt,
            alias: req.alias,
            size: req.size,
            count: req.count,
            path: req.path,
        };
        image_generate_response(service.run_image_generate(&tenant_id, run, &step).await)
    }

    /// Run a workflow's image.build state on this node's rootless engine
    /// (AEGIS ADR-174). The tenant is the caller's, never the request's;
    /// every rule is checked again by the use case before any work.
    async fn run_image_build(
        &self,
        request: Request<RunImageBuildRequest>,
    ) -> Result<Response<RunImageBuildResponse>, Status> {
        use crate::application::run_image_build::{RunImageBuildInput, NO_IMAGE_BUILDS};
        let auth = self.authorize(&request, "RunImageBuild").await?;
        Self::service_account_only(&auth, "RunImageBuild")?;
        let tenant_id = Self::step_tenant(auth, &request, "");
        let req = request.into_inner();
        let run = uuid::Uuid::parse_str(&req.workflow_execution_id).map_err(|e| {
            Status::invalid_argument(format!(
                "invalid workflow_execution_id '{}': {e}",
                req.workflow_execution_id
            ))
        })?;
        let refused = |sentence: String| Ok(Response::new(image_build_refused(sentence)));
        let Some(use_case) = self.run_image_build_use_case.as_ref() else {
            return refused(NO_IMAGE_BUILDS.to_string());
        };
        let state_name = match crate::domain::workflow::StateName::new(req.state_name.clone()) {
            Ok(state_name) => state_name,
            Err(e) => return refused(format!("state_name '{}': {e}", req.state_name)),
        };
        let network =
            match crate::infrastructure::network_layer::wire::policy_from_wire(req.network) {
                Ok(network) => network,
                Err(refusal) => return refused(format!("the build's network: {refusal}")),
            };
        let timeout = if req.timeout.trim().is_empty() {
            None
        } else {
            match humantime_serde::re::humantime::parse_duration(req.timeout.trim()) {
                Ok(timeout) => Some(crate::domain::time_span::held(timeout)),
                Err(e) => return refused(format!("timeout '{}': {e}", req.timeout)),
            }
        };
        let source = req.source.unwrap_or_default();
        let input = RunImageBuildInput {
            workflow_execution_id: run,
            tenant_id,
            state_name,
            name: req.name,
            source: crate::domain::workflow::ImageBuildSource {
                tree: source.tree,
                revision: source.revision,
            },
            context: req.context,
            file: req.file,
            target: req.target,
            platforms: req.platforms,
            build_args: req.build_args.into_iter().collect(),
            destination: req.destination,
            network,
            timeout,
        };
        Ok(Response::new(image_build_response(
            use_case.run(input).await,
        )))
    }

    /// Search for agents matching a natural-language query (ADR-075).
    async fn search_agents(
        &self,
        request: Request<SearchAgentsRequest>,
    ) -> Result<Response<SearchAgentsResponse>, Status> {
        let auth = self.authorize(&request, "SearchAgents").await?;
        let (identity, tenant_id, scope_guard) = match auth {
            Some((id, _tid, sg)) => {
                let effective_tid = Self::tenant_id_from_request(Some(&id), &request);
                (Some(id), effective_tid, sg)
            }
            None => (
                None,
                Self::tenant_id_from_request(None, &request),
                ScopeGuard::default(),
            ),
        };
        if identity.is_some() {
            scope_guard.require("agent:list").map_err(|(_, body)| {
                tonic::Status::permission_denied(
                    body.0
                        .get("required")
                        .and_then(|v| v.as_str())
                        .unwrap_or("insufficient_scope"),
                )
            })?;
        }

        let Some(ref discovery) = self.discovery_service else {
            return Err(Status::unavailable(
                "Discovery service not configured — enterprise feature",
            ));
        };

        let req = request.into_inner();

        let query = DiscoveryQuery {
            query: req.query,
            limit: req.limit,
            min_score: req.min_score,
            label_filters: req.label_filters,
            status_filter: if req.status_filter.is_empty() {
                None
            } else {
                Some(req.status_filter)
            },
            include_platform_templates: req.include_platform_templates,
        };

        let tier = Self::zaru_tier_from_identity(identity.as_ref());

        match discovery.search_agents(&tenant_id, &tier, query).await {
            Ok(response) => {
                let results = response
                    .results
                    .into_iter()
                    .map(|r| DiscoveryResultProto {
                        resource_id: r.resource_id,
                        kind: format!("{:?}", r.kind),
                        name: r.name,
                        version: r.version,
                        description: r.description,
                        labels: r.labels,
                        similarity_score: r.similarity_score,
                        relevance_score: r.relevance_score,
                        tenant_id: r.tenant_id,
                        updated_at: r.updated_at.to_rfc3339(),
                        is_platform_template: r.is_platform_template,
                    })
                    .collect();

                Ok(Response::new(SearchAgentsResponse {
                    results,
                    total_indexed: response.total_indexed,
                    query_time_ms: response.query_time_ms,
                    search_mode: format!("{:?}", response.search_mode),
                }))
            }
            Err(e) if SearchUnavailable::is(&e) => Err(Status::unavailable(format!(
                "Search is unavailable right now. {e}"
            ))),
            Err(e) => Err(Status::internal(format!("Agent search failed: {e}"))),
        }
    }

    /// The definition a workflow run starts on, made from the stored record
    /// when the worker asks (zaru ITEM-2063). Nothing keeps a copy of it.
    async fn get_workflow_definition(
        &self,
        request: Request<GetWorkflowDefinitionRequest>,
    ) -> Result<Response<GetWorkflowDefinitionResponse>, Status> {
        let auth = self.authorize(&request, "GetWorkflowDefinition").await?;
        Self::service_account_only(&auth, "GetWorkflowDefinition")?;
        let Some(ref definitions) = self.workflow_definitions else {
            return Err(Status::unavailable(
                "This node does not answer workflow definitions",
            ));
        };
        let tenant_id = Self::step_tenant(auth, &request, &request.get_ref().tenant_id);
        let req = request.into_inner();
        let workflow_id = crate::domain::workflow::WorkflowId::from_string(&req.workflow_id)
            .map_err(|_| Status::invalid_argument("workflow_id is not a workflow id"))?;
        let definition = definitions
            .runnable_definition(&tenant_id, workflow_id)
            .await
            .map_err(|e| {
                use crate::application::register_workflow::RegistryReadFailed;
                let sentence = format!("The workflow definition could not be made: {e:#}");
                if e.downcast_ref::<RegistryReadFailed>().is_some() {
                    Status::unavailable(sentence)
                } else {
                    Status::failed_precondition(sentence)
                }
            })?
            .ok_or_else(|| Status::not_found(format!("Workflow {} not found", req.workflow_id)))?;
        let definition_json = serde_json::to_string(&definition)
            .map_err(|e| Status::internal(format!("The workflow definition is not JSON: {e}")))?;
        Ok(Response::new(GetWorkflowDefinitionResponse {
            definition_json,
        }))
    }

    /// Search for workflows matching a natural-language query (ADR-075).
    async fn search_workflows(
        &self,
        request: Request<SearchWorkflowsRequest>,
    ) -> Result<Response<SearchWorkflowsResponse>, Status> {
        let auth = self.authorize(&request, "SearchWorkflows").await?;
        let (identity, tenant_id, scope_guard) = match auth {
            Some((id, _tid, sg)) => {
                let effective_tid = Self::tenant_id_from_request(Some(&id), &request);
                (Some(id), effective_tid, sg)
            }
            None => (
                None,
                Self::tenant_id_from_request(None, &request),
                ScopeGuard::default(),
            ),
        };
        if identity.is_some() {
            scope_guard.require("workflow:list").map_err(|(_, body)| {
                tonic::Status::permission_denied(
                    body.0
                        .get("required")
                        .and_then(|v| v.as_str())
                        .unwrap_or("insufficient_scope"),
                )
            })?;
        }

        let Some(ref discovery) = self.discovery_service else {
            return Err(Status::unavailable(
                "Discovery service not configured — enterprise feature",
            ));
        };

        let req = request.into_inner();

        let query = DiscoveryQuery {
            query: req.query,
            limit: req.limit,
            min_score: req.min_score,
            label_filters: req.label_filters,
            status_filter: None,
            include_platform_templates: req.include_platform_templates,
        };

        let tier = Self::zaru_tier_from_identity(identity.as_ref());

        match discovery.search_workflows(&tenant_id, &tier, query).await {
            Ok(response) => {
                let results = response
                    .results
                    .into_iter()
                    .map(|r| DiscoveryResultProto {
                        resource_id: r.resource_id,
                        kind: format!("{:?}", r.kind),
                        name: r.name,
                        version: r.version,
                        description: r.description,
                        labels: r.labels,
                        similarity_score: r.similarity_score,
                        relevance_score: r.relevance_score,
                        tenant_id: r.tenant_id,
                        updated_at: r.updated_at.to_rfc3339(),
                        is_platform_template: r.is_platform_template,
                    })
                    .collect();

                Ok(Response::new(SearchWorkflowsResponse {
                    results,
                    total_indexed: response.total_indexed,
                    query_time_ms: response.query_time_ms,
                    search_mode: format!("{:?}", response.search_mode),
                }))
            }
            Err(e) if SearchUnavailable::is(&e) => Err(Status::unavailable(format!(
                "Search is unavailable right now. {e}"
            ))),
            Err(e) => Err(Status::internal(format!("Workflow search failed: {e}"))),
        }
    }

    /// Create an ephemeral workspace volume for the intent-to-execution pipeline (ADR-087).
    async fn create_workspace_volume(
        &self,
        request: Request<CreateWorkspaceVolumeRequest>,
    ) -> Result<Response<CreateWorkspaceVolumeResponse>, Status> {
        let auth = self.authorize(&request, "CreateWorkspaceVolume").await?;
        // Only the workflow worker's service account creates a workspace
        // volume in the tenant its request names (ITEM-73).
        Self::service_account_only(&auth, "CreateWorkspaceVolume")?;
        let req = request.into_inner();

        let execution_id =
            crate::domain::execution::ExecutionId::from_string(&req.workflow_execution_id)
                .map_err(|e| {
                    Status::invalid_argument(format!("Invalid workflow_execution_id: {e}"))
                })?;

        let tenant_id = if req.tenant_id.is_empty() {
            TenantId::default()
        } else {
            TenantId::new(&req.tenant_id)
                .map_err(|e| Status::invalid_argument(format!("Invalid tenant_id: {e}")))?
        };

        let ttl_hours = if req.ttl_hours == 0 {
            24
        } else {
            req.ttl_hours
        };
        let size_limit_mb = if req.size_limit_mb == 0 {
            512
        } else {
            req.size_limit_mb
        };
        // aegis-architecture ITEM-73: the size and TTL a workflow manifest
        // asks for are bounded by the node, refused above it before anything
        // is created.
        self.workspace_volume_limits
            .check(ttl_hours, size_limit_mb)
            .map_err(Status::invalid_argument)?;

        let Some(ref volume_service) = self.volume_service else {
            return Err(Status::unimplemented(
                "Volume service is not configured on this node",
            ));
        };

        // ADR-087 D6: checked before anything is created.
        let initial_files = initial_files_of(req.initial_files)?;
        let first_files = match &self.fsal {
            _ if initial_files.is_empty() => None,
            Some(fsal) => Some(fsal),
            None => {
                return Err(Status::unimplemented(
                    "This node cannot write initial_files: no workspace volume was created",
                ));
            }
        };

        let workflow_execution_uuid =
            uuid::Uuid::parse_str(&req.workflow_execution_id).map_err(|e| {
                Status::invalid_argument(format!("Invalid workflow_execution_id UUID: {e}"))
            })?;

        let volume_name = format!("workspace-{}", execution_id);
        let storage_class = StorageClass::ephemeral_hours(ttl_hours as i64);
        let ownership = VolumeOwnership::WorkflowExecution {
            workflow_execution_id: workflow_execution_uuid,
        };

        let volume_id = volume_service
            .create_volume(
                volume_name,
                tenant_id.clone(),
                storage_class,
                size_limit_mb,
                ownership,
            )
            .await
            .map_err(|e| Status::internal(format!("Failed to create workspace volume: {e}")))?;

        if let Some(fsal) = first_files {
            if let Err(refused) =
                write_initial_files(fsal, volume_id, workflow_execution_uuid, &initial_files).await
            {
                // The caller is never told of this volume, so nobody else
                // removes it before it expires.
                if let Err(e) = volume_service.delete_volume(volume_id).await {
                    tracing::warn!(
                        volume_id = %volume_id,
                        error = %e,
                        "Failed to delete a workspace volume that did not take its first files"
                    );
                }
                return Err(refused);
            }
        }

        let volume = volume_service
            .get_volume(volume_id)
            .await
            .map_err(|e| Status::internal(format!("Failed to retrieve created volume: {e}")))?;

        let remote_path = match &volume.backend {
            VolumeBackend::SeaweedFS { remote_path, .. } => remote_path.clone(),
            VolumeBackend::HostPath { path } => path.to_string_lossy().into_owned(),
            VolumeBackend::OpenDal { .. } | VolumeBackend::Seal { .. } => {
                format!("/aegis/volumes/{tenant_id}/{volume_id}")
            }
        };

        tracing::info!(
            volume_id = %volume_id,
            %remote_path,
            ttl_hours,
            size_limit_mb,
            "Created workspace volume"
        );

        Ok(Response::new(CreateWorkspaceVolumeResponse {
            volume_id: volume_id.to_string(),
            remote_path,
        }))
    }

    /// Destroy a workspace volume after pipeline completion or failure (ADR-087).
    async fn destroy_workspace_volume(
        &self,
        request: Request<DestroyWorkspaceVolumeRequest>,
    ) -> Result<Response<DestroyWorkspaceVolumeResponse>, Status> {
        let auth = self.authorize(&request, "DestroyWorkspaceVolume").await?;
        Self::service_account_only(&auth, "DestroyWorkspaceVolume")?;
        let req = request.into_inner();

        if req.volume_id.is_empty() {
            return Err(Status::invalid_argument("volume_id is required"));
        }
        if req.workflow_execution_id.is_empty() {
            return Err(Status::invalid_argument(
                "workflow_execution_id is required for ownership verification",
            ));
        }

        // ITEM-73: the volume is torn down only for the workflow execution
        // that owns it. Its mounts are unmounted by volume id across every
        // execution, so a volume that cannot be read, or that another
        // execution owns, is refused before anything is unmounted.
        let Some(ref volume_service) = self.volume_service else {
            return Err(Status::unimplemented(
                "Volume service is not configured on this node",
            ));
        };
        let volume_id = crate::domain::volume::VolumeId::from_string(&req.volume_id)
            .map_err(|e| Status::invalid_argument(format!("Invalid volume_id: {e}")))?;
        let workflow_execution_id =
            uuid::Uuid::parse_str(&req.workflow_execution_id).map_err(|e| {
                Status::invalid_argument(format!("Invalid workflow_execution_id UUID: {e}"))
            })?;
        let volume = volume_service
            .get_volume(volume_id)
            .await
            .map_err(|e| Status::not_found(format!("Workspace volume not found: {e}")))?;
        if volume.ownership
            != (VolumeOwnership::WorkflowExecution {
                workflow_execution_id,
            })
        {
            return Err(Status::permission_denied(
                "the volume is not owned by this workflow execution",
            ));
        }

        tracing::info!(
            volume_id = %req.volume_id,
            workflow_execution_id = %req.workflow_execution_id,
            "Destroying workspace volume"
        );

        // Unmount any FUSE mounts for this volume before destroying it (ADR-107).
        // Uses wildcard unmount (empty execution_id) to tear down all mounts for
        // this volume_id, preventing stale FUSE mountpoints that generate endless
        // DirectoryListed storage events. Best-effort: failures are logged but
        // do not block volume destruction.
        if let Some(ref fuse_mount_client) = self.fuse_mount_client {
            let mut client = fuse_mount_client.clone();
            let unmount_req = crate::infrastructure::aegis_runtime_proto::FuseUnmountRequest {
                volume_id: req.volume_id.clone(),
                execution_id: String::new(), // Wildcard: unmount all executions
            };
            match tokio::time::timeout(
                crate::infrastructure::container_step_runner::FUSE_GRPC_TIMEOUT,
                client.unmount(unmount_req),
            )
            .await
            {
                Err(_elapsed) => {
                    tracing::warn!(
                        volume_id = %req.volume_id,
                        timeout_secs = crate::infrastructure::container_step_runner::FUSE_GRPC_TIMEOUT.as_secs(),
                        "gRPC FUSE unmount timed out during workspace volume destruction"
                    );
                }
                Ok(Err(e)) => {
                    tracing::warn!(
                        error = %e,
                        volume_id = %req.volume_id,
                        "gRPC FUSE unmount failed during workspace volume destruction"
                    );
                }
                Ok(Ok(resp)) => {
                    if resp.into_inner().unmounted {
                        tracing::info!(
                            volume_id = %req.volume_id,
                            "FUSE mount(s) unmounted before workspace volume destruction"
                        );
                    }
                }
            }
        }

        Ok(Response::new(DestroyWorkspaceVolumeResponse {
            destroyed: true,
        }))
    }

    /// Proxy a `QueryCortexPatterns` request to the Cortex service (Gap 042-1).
    ///
    /// The Orchestrator is the trust boundary: it holds the Cortex API key and
    /// proxies pattern queries so Zaru Client / SDK never connect to Cortex directly.
    /// Returns an empty pattern list in memoryless mode (no `cortex_client` configured).
    async fn query_cortex_patterns(
        &self,
        request: Request<QueryCortexPatternsRequest>,
    ) -> Result<Response<QueryCortexPatternsResponse>, Status> {
        // ADR-097: derive the authenticated tenant from the request and bind
        // any caller-supplied `req.tenant_id` to it. Without this gate any
        // caller could send `req.tenant_id = "<other tenant>"` (or the empty
        // string, which the Cortex service treats as "global") and read
        // patterns belonging to other tenants. Mirrors the SEAL-side fix
        // landed in 9a13cf4 — gRPC Cortex proxy was missed.
        let auth = self.authorize(&request, "QueryCortexPatterns").await?;
        let resolved_tenant_id =
            Self::pattern_tenant(auth, &request, &request.get_ref().tenant_id)?;
        let req = request.into_inner();

        let Some(cortex_client) = self.cortex_client.as_ref().filter(|c| c.has_answered()) else {
            tracing::debug!("QueryCortexPatterns called in memoryless mode — returning empty");
            return Ok(Response::new(QueryCortexPatternsResponse {
                patterns: vec![],
            }));
        };

        let cortex_req = crate::infrastructure::aegis_cortex_proto::QueryPatternsRequest {
            error_signature: req.error_signature,
            error_type: req.error_type,
            limit: req.limit,
            min_success_score: req.min_success_score,
            tenant_id: resolved_tenant_id,
        };

        match cortex_client.query_patterns(cortex_req).await {
            Ok(resp) => {
                let patterns = resp
                    .patterns
                    .into_iter()
                    .map(|p| CortexPatternProto {
                        pattern_id: p.id,
                        error_signature: p.error_signature_hash,
                        error_type: p.error_type,
                        solution_approach: p.solution_approach,
                        solution_code: p.solution_code,
                        success_score: p.success_score,
                        frequency: p.frequency,
                    })
                    .collect();
                Ok(Response::new(QueryCortexPatternsResponse { patterns }))
            }
            Err(e) => Err(Status::unavailable(format!(
                "Cortex pattern query failed: {e}"
            ))),
        }
    }

    /// Proxy a `StoreCortexPattern` request to the Cortex service (Gap 042-3).
    ///
    /// Returns a no-op response in memoryless mode (no `cortex_client` configured).
    async fn store_cortex_pattern(
        &self,
        request: Request<StoreCortexPatternRequest>,
    ) -> Result<Response<StoreCortexPatternResponse>, Status> {
        // ADR-097: same shape as `query_cortex_patterns` — bind any
        // caller-supplied `req.tenant_id` to the authenticated tenant before
        // forwarding to Cortex.
        let auth = self.authorize(&request, "StoreCortexPattern").await?;
        let resolved_tenant_id =
            Self::pattern_tenant(auth, &request, &request.get_ref().tenant_id)?;
        let req = request.into_inner();

        let Some(cortex_client) = self.cortex_client.as_ref().filter(|c| c.has_answered()) else {
            tracing::debug!("StoreCortexPattern called in memoryless mode — returning noop");
            return Ok(Response::new(StoreCortexPatternResponse {
                pattern_id: String::new(),
                deduplicated: false,
                new_frequency: 0,
            }));
        };

        let cortex_req = crate::infrastructure::aegis_cortex_proto::StorePatternRequest {
            error_signature: req.error_signature,
            error_type: req.error_type,
            error_message: req.error_message,
            solution_approach: req.solution_approach,
            solution_code: req.solution_code,
            agent_id: req.agent_id,
            tags: req.tags,
            tenant_id: resolved_tenant_id,
        };

        match cortex_client.store_pattern(cortex_req).await {
            Ok(resp) => Ok(Response::new(StoreCortexPatternResponse {
                pattern_id: resp.pattern_id,
                deduplicated: resp.deduplicated,
                new_frequency: resp.new_frequency,
            })),
            Err(e) => Err(Status::unavailable(format!(
                "Cortex pattern store failed: {e}"
            ))),
        }
    }

    async fn invoke_output_handler(
        &self,
        request: Request<InvokeOutputHandlerRequest>,
    ) -> Result<Response<InvokeOutputHandlerResponse>, Status> {
        // Only the workflow worker's service account dispatches output
        // handlers, and it acts in the tenant it delegates to by
        // `x-tenant-id`. The body's `tenant_id` is never trusted on its own:
        // one that names any other tenant is refused.
        let auth = self.authorize(&request, "InvokeOutputHandler").await?;
        let derived_tenant = match &auth {
            Some((identity, _, _)) => {
                if !matches!(identity.identity_kind, IdentityKind::ServiceAccount { .. }) {
                    return Err(Status::permission_denied(
                        "InvokeOutputHandler is callable only by a service account",
                    ));
                }
                Some(Self::tenant_id_from_request(Some(identity), &request))
            }
            None => None,
        };
        let req = request.into_inner();

        let tenant_id = match derived_tenant {
            Some(derived) => {
                if !req.tenant_id.is_empty() && req.tenant_id != derived.as_str() {
                    return Err(Status::permission_denied("tenant mismatch"));
                }
                derived
            }
            None => TenantId::new(&req.tenant_id)
                .map_err(|e| Status::invalid_argument(format!("Invalid tenant_id: {e}")))?,
        };

        let handler_config: crate::domain::output_handler::OutputHandlerConfig =
            serde_json::from_str(&req.handler_config_json).map_err(|e| {
                Status::invalid_argument(format!("Failed to deserialize handler_config_json: {e}"))
            })?;

        let svc = self
            .output_handler_service
            .as_ref()
            .ok_or_else(|| Status::unavailable("Output handler service is not configured"))?;

        // An empty execution_id means no parent agent execution is available
        // (e.g. output handler on a ContainerRun or ParallelAgents state).
        let parent_execution_id = if req.execution_id.is_empty() {
            None
        } else {
            Some(
                crate::domain::execution::ExecutionId::from_string(&req.execution_id)
                    .map_err(|e| Status::invalid_argument(format!("Invalid execution_id: {e}")))?,
            )
        };

        // The workflow execution the handler belongs to (aegis-proto #41), so
        // a handler with no parent acts for its starter (AEGIS
        // security-audits/015, D).
        let workflow_execution_id = req
            .workflow_execution_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(uuid::Uuid::parse_str)
            .transpose()
            .map_err(|e| Status::invalid_argument(format!("Invalid workflow_execution_id: {e}")))?;

        match svc
            .invoke(
                &handler_config,
                &req.final_output,
                parent_execution_id.as_ref(),
                &tenant_id,
                req.intent.as_deref(),
                workflow_execution_id,
            )
            .await
        {
            Ok(result) => Ok(Response::new(InvokeOutputHandlerResponse {
                success: true,
                result: result.unwrap_or_default(),
                error: String::new(),
            })),
            // ADR-103: deferred handler variants (Container, McpTool) map to
            // gRPC UNIMPLEMENTED (HTTP 501 equivalent) at the daemon boundary.
            // Surfacing this as a Status rather than embedding it in the
            // response body lets clients distinguish "the feature doesn't
            // exist" from "the feature ran but failed".
            Err(
                crate::application::output_handler_service::OutputHandlerError::NotYetImplemented(
                    msg,
                ),
            ) => Err(Status::unimplemented(msg)),
            Err(e) => Ok(Response::new(InvokeOutputHandlerResponse {
                success: false,
                result: String::new(),
                error: e.to_string(),
            })),
        }
    }
}

// ── BC-8: IngestStimulus gRPC helper ──────────────────────────────────────────
// Shared implementation logic used by the `ingest_stimulus` trait method above.
// The HTTP equivalent is live at `POST /v1/webhooks/{source}` and `POST /v1/stimuli`.
impl AegisRuntimeService {
    /// Handle `IngestStimulus` RPC (BC-8 — ADR-021).
    pub async fn ingest_stimulus_rpc(
        &self,
        source_name: String,
        content: String,
        idempotency_key: String,
        mut headers: std::collections::HashMap<String, String>,
        tenant_id: TenantId,
    ) -> Result<(String, String), Status> {
        let stimulus_service = self
            .stimulus_service
            .as_ref()
            .ok_or_else(|| Status::unavailable("Stimulus service is not configured"))?;

        headers
            .entry("x-aegis-tenant".to_string())
            .or_insert_with(|| tenant_id.to_string());

        let stimulus = Stimulus::new(StimulusSource::Webhook { source_name }, content)
            .with_headers(headers)
            .with_idempotency_key(idempotency_key);

        match stimulus_service.ingest(stimulus, None).await {
            Ok(resp) => Ok((resp.stimulus_id.to_string(), resp.workflow_execution_id)),
            Err(e) => {
                use crate::application::stimulus::StimulusError;
                match e {
                    StimulusError::IdempotentDuplicate { original_id } => {
                        Err(Status::already_exists(format!(
                            "Idempotent duplicate: original stimulus {original_id}"
                        )))
                    }
                    StimulusError::LowConfidence {
                        confidence,
                        threshold,
                    } => Err(Status::failed_precondition(format!(
                        "Classification confidence {confidence:.2} below threshold {threshold:.2}"
                    ))),
                    StimulusError::NoRouterConfigured { source_name } => Err(Status::not_found(
                        format!("No route or router agent configured for source '{source_name}'"),
                    )),
                    other => Err(Status::internal(other.to_string())),
                }
            }
        }
    }
}

/// Convert domain ExecutionEvent to protobuf ExecutionEvent
fn convert_domain_event_to_proto(
    domain_event: crate::domain::events::ExecutionEvent,
    execution_id: crate::domain::execution::ExecutionId,
) -> Option<ExecutionEvent> {
    use crate::domain::events::ExecutionEvent as DomainEvent;

    match domain_event {
        DomainEvent::IterationStarted {
            iteration_number,
            action,
            started_at,
            ..
        } => Some(ExecutionEvent {
            event: Some(execution_event::Event::IterationStarted(IterationStarted {
                execution_id: execution_id.to_string(),
                iteration_number: iteration_number as u32,
                action,
                started_at: started_at.to_rfc3339(),
            })),
        }),
        DomainEvent::ConsoleOutput {
            iteration_number,
            content,
            ..
        } => Some(ExecutionEvent {
            event: Some(execution_event::Event::IterationOutput(IterationOutput {
                execution_id: execution_id.to_string(),
                iteration_number: iteration_number as u32,
                output: content,
            })),
        }),
        DomainEvent::IterationCompleted {
            iteration_number,
            output,
            completed_at,
            ..
        } => Some(ExecutionEvent {
            event: Some(execution_event::Event::IterationCompleted(
                IterationCompleted {
                    execution_id: execution_id.to_string(),
                    iteration_number: iteration_number as u32,
                    output,
                    completed_at: completed_at.to_rfc3339(),
                },
            )),
        }),
        DomainEvent::IterationFailed {
            iteration_number,
            error,
            failed_at,
            ..
        } => Some(ExecutionEvent {
            event: Some(execution_event::Event::IterationFailed(IterationFailed {
                execution_id: execution_id.to_string(),
                iteration_number: iteration_number as u32,
                error: Some(IterationError {
                    error_type: "runtime_error".to_string(),
                    message: error.message.clone(),
                    stacktrace: error.details.clone(),
                }),
                failed_at: failed_at.to_rfc3339(),
            })),
        }),
        DomainEvent::RefinementApplied {
            iteration_number,
            code_diff,
            applied_at,
            ..
        } => Some(ExecutionEvent {
            event: Some(execution_event::Event::RefinementApplied(
                RefinementApplied {
                    execution_id: execution_id.to_string(),
                    iteration_number: iteration_number as u32,
                    code_diff: format!("{}:\n{}", code_diff.file_path, code_diff.diff),
                    applied_at: applied_at.to_rfc3339(),
                },
            )),
        }),
        DomainEvent::ExecutionCompleted {
            final_output,
            total_iterations,
            completed_at,
            ..
        } => Some(ExecutionEvent {
            event: Some(execution_event::Event::ExecutionCompleted(
                ExecutionCompleted {
                    execution_id: execution_id.to_string(),
                    final_output,
                    total_iterations: total_iterations as u32,
                    completed_at: completed_at.to_rfc3339(),
                },
            )),
        }),
        DomainEvent::ExecutionFailed {
            reason,
            total_iterations,
            failed_at,
            ..
        } => Some(ExecutionEvent {
            event: Some(execution_event::Event::ExecutionFailed(ExecutionFailed {
                execution_id: execution_id.to_string(),
                reason,
                total_iterations: total_iterations as u32,
                failed_at: failed_at.to_rfc3339(),
            })),
        }),
        // Surface LLM upstream failures on the streaming channel so parent
        // agents see a clear, structured signal instead of a silent timeout.
        DomainEvent::LlmCallFailed {
            iteration_number,
            error_class,
            message,
            timestamp,
            ..
        } => Some(ExecutionEvent {
            event: Some(execution_event::Event::IterationFailed(IterationFailed {
                execution_id: execution_id.to_string(),
                iteration_number: iteration_number as u32,
                error: Some(IterationError {
                    error_type: format!("llm_{error_class:?}").to_lowercase(),
                    message: message.clone(),
                    stacktrace: None,
                }),
                failed_at: timestamp.to_rfc3339(),
            })),
        }),
        _ => None, // Other events not relevant for streaming
    }
}

fn persisted_execution_to_proto(execution: &Execution) -> Option<ExecutionEvent> {
    match execution.status {
        ExecutionStatus::Completed => Some(ExecutionEvent {
            event: Some(execution_event::Event::ExecutionCompleted(
                ExecutionCompleted {
                    execution_id: execution.id.to_string(),
                    final_output: execution
                        .iterations()
                        .last()
                        .and_then(|iteration| iteration.output.clone())
                        .unwrap_or_default(),
                    total_iterations: execution.total_attempts() as u32,
                    completed_at: execution
                        .ended_at
                        .unwrap_or(execution.started_at)
                        .to_rfc3339(),
                },
            )),
        }),
        ExecutionStatus::Failed => Some(ExecutionEvent {
            event: Some(execution_event::Event::ExecutionFailed(ExecutionFailed {
                execution_id: execution.id.to_string(),
                reason: execution
                    .error
                    .clone()
                    .unwrap_or_else(|| "Execution failed".to_string()),
                total_iterations: execution.total_attempts() as u32,
                failed_at: execution
                    .ended_at
                    .unwrap_or(execution.started_at)
                    .to_rfc3339(),
            })),
        }),
        _ => None,
    }
}

/// A start refused because its rate limit could not be checked, or because
/// this node is stopping, as ABORTED: no run was made, and the worker tries
/// again (aegis-architecture ITEM-297, ITEM-501; Jeshua, Q-23). No transport
/// failure carries that code, so the worker does not take one for it. `None`
/// for any other error, which ends the step.
fn start_to_try_again(e: &anyhow::Error) -> Option<Status> {
    use crate::application::execution::NodeDraining;
    use crate::domain::rate_limit::RateLimitUnchecked;
    e.chain()
        .find(|cause| cause.is::<RateLimitUnchecked>() || cause.is::<NodeDraining>())
        .map(|refused| Status::aborted(refused.to_string()))
}

fn is_terminal_proto_event(event: &ExecutionEvent) -> bool {
    matches!(
        event.event,
        Some(execution_event::Event::ExecutionCompleted(_))
            | Some(execution_event::Event::ExecutionFailed(_))
    )
}

/// Whether an error of a run's event stream says that events were missed,
/// and nothing about the run.
fn events_were_missed(e: &anyhow::Error) -> bool {
    use crate::infrastructure::event_bus::EventBusError;
    matches!(
        e.downcast_ref::<EventBusError>(),
        Some(EventBusError::Lagged(_))
    )
}

/// Send a run's events to the caller until its end, which is read from the
/// run's record when the events do not bring it.
async fn forward_execution_events(
    mut stream: impl futures::Stream<Item = anyhow::Result<crate::domain::events::ExecutionEvent>>
        + Unpin,
    execution_service: &dyn ExecutionService,
    tenant_id: &TenantId,
    execution_id: crate::domain::execution::ExecutionId,
    tx: &mpsc::Sender<Result<ExecutionEvent, Status>>,
) {
    use futures::StreamExt;
    let mut terminal_poll = tokio::time::interval(std::time::Duration::from_millis(
        EXECUTION_TERMINAL_POLL_INTERVAL_MS,
    ));

    // Until the caller has left.
    while !tx.is_closed() {
        tokio::select! {
            event_result = stream.next() => {
                match event_result {
                    Some(Ok(domain_event)) => {
                        // Convert domain event to protobuf event
                        if let Some(pb_event) =
                            convert_domain_event_to_proto(domain_event, execution_id)
                        {
                            let terminal = is_terminal_proto_event(&pb_event);
                            if tx.send(Ok(pb_event)).await.is_err() || terminal {
                                break;
                            }
                        }
                    }
                    // The run goes on, or its end is in its record, which the
                    // poll reads.
                    Some(Err(e)) if events_were_missed(&e) => {}
                    Some(Err(e)) => {
                        let _ = tx
                            .send(Ok(ExecutionEvent {
                                event: Some(execution_event::Event::ExecutionFailed(
                                    ExecutionFailed {
                                        execution_id: execution_id.to_string(),
                                        reason: e.to_string(),
                                        total_iterations: 0,
                                        failed_at: Utc::now().to_rfc3339(),
                                    },
                                )),
                            }))
                            .await;
                        break;
                    }
                    None => {
                        let _ = send_persisted_terminal_event(
                            execution_service,
                            tenant_id,
                            execution_id,
                            tx,
                        )
                        .await;
                        break;
                    }
                }
            }
            _ = terminal_poll.tick() => {
                if send_persisted_terminal_event(execution_service, tenant_id, execution_id, tx)
                    .await
                {
                    break;
                }
            }
        }
    }
}

async fn send_persisted_terminal_event(
    execution_service: &dyn ExecutionService,
    tenant_id: &TenantId,
    execution_id: crate::domain::execution::ExecutionId,
    tx: &mpsc::Sender<Result<ExecutionEvent, Status>>,
) -> bool {
    match execution_service
        .get_execution_for_tenant(tenant_id, execution_id)
        .await
    {
        Ok(execution) if execution.is_completed() => {
            if let Some(pb_event) = persisted_execution_to_proto(&execution) {
                return tx.send(Ok(pb_event)).await.is_ok();
            }
            false
        }
        Ok(_) => false,
        Err(_) => false,
    }
}

/// The bounds a workspace volume the worker asks for must keep
/// (aegis-architecture ITEM-73): its size at most
/// `spec.storage.seaweedfs.max_size_limit_mb` and its TTL at most
/// `spec.storage.seaweedfs.max_ttl_hours`. A node with no SeaweedFS block
/// keeps those keys' defaults, 10000 MB and 24 hours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceVolumeLimits {
    pub max_size_limit_mb: u64,
    pub max_ttl_hours: u32,
}

impl Default for WorkspaceVolumeLimits {
    fn default() -> Self {
        Self::from_storage(None)
    }
}

impl WorkspaceVolumeLimits {
    /// The limits `spec.storage` sets: its SeaweedFS block's, or that
    /// block's defaults without one.
    pub fn from_storage(storage: Option<&crate::domain::node_config::StorageConfig>) -> Self {
        let seaweedfs = storage
            .and_then(|storage| storage.seaweedfs.clone())
            .unwrap_or_default();
        Self {
            max_size_limit_mb: seaweedfs.max_size_limit_mb,
            max_ttl_hours: seaweedfs.max_ttl_hours,
        }
    }

    /// Why a workspace volume of `ttl_hours` and `size_limit_mb` is refused,
    /// if it is.
    pub fn check(&self, ttl_hours: u32, size_limit_mb: u64) -> Result<(), String> {
        if size_limit_mb > self.max_size_limit_mb {
            return Err(format!(
                "size_limit_mb {size_limit_mb} is above this node's maximum of {} MB \
                 (spec.storage.seaweedfs.max_size_limit_mb)",
                self.max_size_limit_mb
            ));
        }
        if ttl_hours > self.max_ttl_hours {
            return Err(format!(
                "ttl_hours {ttl_hours} is above this node's maximum of {} hours \
                 (spec.storage.seaweedfs.max_ttl_hours)",
                self.max_ttl_hours
            ));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct GrpcServerConfig {
    pub addr: std::net::SocketAddr,
    pub execution_service: Arc<dyn ExecutionService>,
    pub validation_service: Arc<ValidationService>,
    pub grpc_auth: Option<GrpcIamAuthInterceptor>,
    pub attestation_service:
        Option<Arc<dyn crate::infrastructure::seal::attestation::AttestationService>>,
    pub tool_invocation_service:
        Option<Arc<crate::application::tool_invocation_service::ToolInvocationService>>,
    pub cortex_client: Option<Arc<crate::infrastructure::CortexGrpcClient>>,
    pub run_container_step_use_case: Option<Arc<RunContainerStepUseCase>>,
    pub state_services_use_case:
        Option<Arc<crate::application::state_services::StateServicesUseCase>>,
    /// The image.build use case (AEGIS ADR-174), on a build host only.
    /// Unset: every image build is refused, this node being no build host.
    pub run_image_build_use_case:
        Option<Arc<crate::application::run_image_build::RunImageBuildUseCase>>,
    pub agent_service: Option<Arc<dyn AgentLifecycleService>>,
    pub stimulus_service: Option<Arc<dyn StimulusService>>,
    pub discovery_service: Option<Arc<dyn DiscoveryService>>,
    pub volume_service: Option<Arc<dyn VolumeService>>,
    /// The bounds `CreateWorkspaceVolume` keeps (aegis-architecture ITEM-73).
    pub workspace_volume_limits: WorkspaceVolumeLimits,
    /// Optional output handler service for post-execution egress dispatch (ADR-103).
    pub output_handler_service:
        Option<Arc<dyn crate::application::output_handler_service::OutputHandlerService>>,
    /// FSAL instance for the FsalService gRPC endpoint used by the external FUSE daemon (ADR-107).
    pub fsal: Option<Arc<crate::domain::fsal::AegisFSAL>>,
    /// gRPC client to the host-side FUSE daemon's FuseMountService (ADR-107).
    /// Passed to `AegisRuntimeService` for FUSE unmount on workspace volume destruction.
    pub fuse_mount_client: Option<
        crate::infrastructure::aegis_runtime_proto::fuse_mount_service_client::FuseMountServiceClient<
            tonic::transport::Channel,
        >,
    >,
    /// Answers the definition a workflow run starts on (zaru ITEM-2063).
    pub workflow_definitions:
        Option<Arc<dyn crate::application::register_workflow::RunnableWorkflowDefinitions>>,
    /// What this server needs in order to serve, reported over
    /// `grpc.health.v1.Health`. Empty: `SERVING` once listening.
    pub readiness: Vec<ReadinessCheck>,
}

/// How often the main gRPC server re-evaluates its readiness.
const GRPC_READINESS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

pub async fn start_grpc_server(config: GrpcServerConfig) -> Result<(), Box<dyn std::error::Error>> {
    let listener = tokio::net::TcpListener::bind(config.addr).await?;
    serve_grpc_server(
        config,
        listener,
        GRPC_READINESS_INTERVAL,
        std::future::pending(),
    )
    .await?;
    Ok(())
}

/// Serve the main gRPC server on `listener` until `shutdown`, re-evaluating
/// its readiness every `readiness_interval`.
pub async fn serve_grpc_server(
    config: GrpcServerConfig,
    listener: tokio::net::TcpListener,
    readiness_interval: std::time::Duration,
    shutdown: impl std::future::Future<Output = ()> + Send,
) -> Result<(), tonic::transport::Error> {
    let mut service = AegisRuntimeService::new(config.execution_service, config.validation_service);

    if let Some(auth) = config.grpc_auth {
        service = service.with_grpc_auth(auth);
    }

    if let (Some(a), Some(t)) = (config.attestation_service, config.tool_invocation_service) {
        service = service.with_seal(a, t);
    }

    if let Some(c) = config.cortex_client {
        service = service.with_cortex(c);
    }

    if let Some(uc) = config.run_container_step_use_case {
        service = service.with_container_step_runner(uc);
    }

    if let Some(uc) = config.state_services_use_case {
        service = service.with_state_services(uc);
    }

    if let Some(uc) = config.run_image_build_use_case {
        service = service.with_image_builds(uc);
    }

    if let Some(stimulus) = config.stimulus_service {
        service = service.with_stimulus(stimulus);
    }

    if let Some(agent_service) = config.agent_service {
        service = service.with_agent_service(agent_service);
    }

    if let Some(discovery) = config.discovery_service {
        service = service.with_discovery_service(discovery);
    }

    if let Some(volume_service) = config.volume_service {
        service = service.with_volume_service(volume_service);
    }
    service = service.with_workspace_volume_limits(config.workspace_volume_limits);

    if let Some(output_handler) = config.output_handler_service {
        service = service.with_output_handler_service(output_handler);
    }

    if let Some(fuse_client) = config.fuse_mount_client {
        service = service.with_fuse_mount_client(fuse_client);
    }

    if let Some(definitions) = config.workflow_definitions {
        service = service.with_workflow_definitions(definitions);
    }

    if let Some(fsal) = &config.fsal {
        service = service.with_fsal(fsal.clone());
    }

    let server = service.into_server();
    let fsal_server = config.fsal.map(|fsal| {
        // Shown as 0 from the start: no call is told from no count.
        metrics::counter!(FILE_SERVICE_PORT_CALLS_METRIC).increment(0);
        FsalServiceServer::with_interceptor(FsalGrpcService::new(fsal), count_port_call)
    });

    let mut hosted = vec![service_name(&server)];
    if let Some(fsal_server) = &fsal_server {
        hosted.push(service_name(fsal_server));
    }
    let (health, health_server) = GrpcHealth::new(&hosted).await;
    let monitor = health.spawn_monitor(config.readiness, readiness_interval);

    tracing::info!("Starting AEGIS gRPC server on {}", config.addr);

    let mut builder = tonic::transport::Server::builder()
        .layer(GrpcMetricsLayer)
        .add_service(health_server)
        .add_service(server);

    if let Some(fsal_server) = fsal_server {
        builder = builder.add_service(fsal_server);
    }

    let result = builder
        .serve_with_incoming_shutdown(
            tonic::transport::server::TcpIncoming::from(listener).with_nodelay(Some(true)),
            shutdown,
        )
        .await;
    monitor.abort();
    result
}

/// Calls of `FsalService` that came by the gRPC port and not by the socket.
const FILE_SERVICE_PORT_CALLS_METRIC: &str = "aegis_file_service_port_calls_total";

fn count_port_call(request: Request<()>) -> Result<Request<()>, Status> {
    metrics::counter!(FILE_SERVICE_PORT_CALLS_METRIC).increment(1);
    Ok(request)
}

/// Serve `FsalService` alone on `socket` until `shutdown`: the way of the
/// host's FUSE daemon (`spec.runtime.file_service_socket`).
pub async fn serve_file_service(
    fsal: Arc<crate::domain::fsal::AegisFSAL>,
    socket: tokio_stream::wrappers::UnixListenerStream,
    shutdown: impl std::future::Future<Output = ()> + Send,
) -> Result<(), tonic::transport::Error> {
    tonic::transport::Server::builder()
        .layer(GrpcMetricsLayer)
        .add_service(FsalServiceServer::new(FsalGrpcService::new(fsal)))
        .serve_with_incoming_shutdown(socket, shutdown)
        .await
}

// =============================================================================
// FsalService gRPC implementation (ADR-107)
// Proxies FSAL operations from the host-side FUSE daemon to the shared
// AegisFSAL instance, preserving identical authorization and audit semantics.
// =============================================================================

use crate::infrastructure::aegis_runtime_proto::fsal_service_server::{
    FsalService as FsalServiceTrait, FsalServiceServer,
};
use crate::infrastructure::aegis_runtime_proto::{
    FsalCreateFileRequest as ProtoCreateFileReq, FsalCreateFileResponse, FsalDirEntry,
    FsalGetattrRequest as ProtoGetattrReq, FsalGetattrResponse,
    FsalLookupRequest as ProtoLookupReq, FsalLookupResponse, FsalMutateRequest as ProtoMutateReq,
    FsalMutateResponse, FsalReadRequest as ProtoReadReq, FsalReadResponse,
    FsalReaddirRequest as ProtoReaddirReq, FsalReaddirResponse,
    FsalRenameRequest as ProtoRenameReq, FsalSetModeRequest as ProtoSetModeReq,
    FsalSyncRequest as ProtoSyncReq, FsalTruncateRequest as ProtoTruncateReq,
    FsalWriteRequest as ProtoWriteReq, FsalWriteResponse,
};

/// gRPC implementation of `FsalService` that delegates to the shared `AegisFSAL`,
/// as the FUSE transport: the host's FUSE daemon is its one caller.
pub struct FsalGrpcService {
    fsal: Arc<crate::domain::fsal::AegisFSAL>,
}

impl FsalGrpcService {
    pub fn new(fsal: Arc<crate::domain::fsal::AegisFSAL>) -> Self {
        Self {
            fsal: Arc::new(fsal.for_transport(crate::domain::events::TransportType::Fuse)),
        }
    }

    /// The path rules a call is held to: its execution's registration of the
    /// volume, where it holds one, and the request's own otherwise
    /// ([`crate::domain::fsal::AegisFSAL::policy_for`]).
    fn policy(
        &self,
        volume_id: crate::domain::volume::VolumeId,
        execution_id: crate::domain::execution::ExecutionId,
        asked: Option<crate::infrastructure::aegis_runtime_proto::FsalAccessPolicy>,
    ) -> crate::domain::fsal::FsalAccessPolicy {
        self.fsal
            .policy_for(volume_id, execution_id, proto_to_fsal_policy(asked))
    }
}

/// FsalService.Sync (fsync): the execution, volume and workflow execution
/// a Sync names, each refused `InvalidArgument` when malformed, as every
/// other FSAL call is. The volume's write-back queue is then drained before
/// the answer (AEGIS ADR-036 Updates, storage step 4).
fn sync_target(
    req: &ProtoSyncReq,
) -> Result<
    (
        crate::domain::execution::ExecutionId,
        crate::domain::volume::VolumeId,
        Option<uuid::Uuid>,
    ),
    Status,
> {
    let execution_id = resolve_fsal_execution_id(&req.execution_id, &req.workflow_execution_id)?;
    let volume_id = crate::domain::volume::VolumeId(parse_uuid_field(&req.volume_id, "volume_id")?);
    let wf_id = parse_optional_wf_id(&req.workflow_execution_id)?;
    Ok((execution_id, volume_id, wf_id))
}

/// Parse a UUID string from a proto field, returning a gRPC `InvalidArgument` on failure.
fn parse_uuid_field(field: &str, name: &str) -> Result<uuid::Uuid, Status> {
    uuid::Uuid::parse_str(field)
        .map_err(|e| Status::invalid_argument(format!("Invalid {name}: {e}")))
}

/// Parse an optional execution_id from a proto string field.
/// Empty string (proto3 default) is treated as `None`.
fn parse_optional_execution_id(field: &str) -> Result<Option<uuid::Uuid>, Status> {
    if field.is_empty() {
        Ok(None)
    } else {
        uuid::Uuid::parse_str(field)
            .map(Some)
            .map_err(|e| Status::invalid_argument(format!("Invalid execution_id: {e}")))
    }
}

/// Resolve an execution_id for FSAL handlers.
///
/// Workflow-owned volumes send an empty `execution_id` with a populated
/// `workflow_execution_id`.  In that case we use `Uuid::nil()` as a sentinel —
/// `authorize_inner` checks the workflow ownership path and never inspects the
/// execution_id when the workflow_execution_id matches.
///
/// Returns `InvalidArgument` when *both* fields are empty.
fn resolve_fsal_execution_id(
    execution_id_field: &str,
    workflow_execution_id_field: &str,
) -> Result<crate::domain::execution::ExecutionId, Status> {
    match parse_optional_execution_id(execution_id_field)? {
        Some(uuid) => Ok(crate::domain::execution::ExecutionId(uuid)),
        None => {
            // execution_id is empty — require workflow_execution_id to be present
            if workflow_execution_id_field.is_empty() {
                Err(Status::invalid_argument(
                    "At least one of execution_id or workflow_execution_id must be provided",
                ))
            } else {
                Ok(crate::domain::execution::ExecutionId(uuid::Uuid::nil()))
            }
        }
    }
}

/// Parse an optional workflow_execution_id from a proto string field.
/// Empty string (proto3 default) is treated as `None`.
fn parse_optional_wf_id(field: &str) -> Result<Option<uuid::Uuid>, Status> {
    if field.is_empty() {
        Ok(None)
    } else {
        uuid::Uuid::parse_str(field)
            .map(Some)
            .map_err(|e| Status::invalid_argument(format!("Invalid workflow_execution_id: {e}")))
    }
}

/// Convert an `FsalError` to a gRPC `Status`.
fn fsal_error_to_status(e: crate::domain::fsal::FsalError) -> Status {
    use crate::domain::fsal::FsalError;
    match &e {
        FsalError::UnauthorizedAccess { .. } => Status::permission_denied(e.to_string()),
        FsalError::VolumeNotFound(_) | FsalError::VolumeNotAttached(_) => {
            Status::not_found(e.to_string())
        }
        FsalError::PolicyViolation(_) => Status::permission_denied(e.to_string()),
        FsalError::PathSanitization(_) => Status::invalid_argument(e.to_string()),
        // A path the volume does not hold (git probes for many): NOT_FOUND,
        // which the mount hears as ENOENT. Any other storage failure stays
        // INTERNAL, and the mount hears it as EIO.
        FsalError::Storage(
            crate::domain::storage::StorageError::FileNotFound(_)
            | crate::domain::storage::StorageError::NotFound(_),
        ) => Status::not_found(e.to_string()),
        // A mode a volume file does not keep (`chmod`): PERMISSION_DENIED,
        // which the mount hears as EPERM (ADR-036 Update
        // `file-modes-2026-12-22`, M5).
        FsalError::Storage(crate::domain::storage::StorageError::PermissionDenied(_)) => {
            Status::permission_denied(e.to_string())
        }
        // An `rmdir` of a directory that holds something: the mount hears it
        // as ENOTEMPTY.
        FsalError::Storage(crate::domain::storage::StorageError::NotEmpty(_)) => {
            Status::failed_precondition(e.to_string())
        }
        // A storage that cannot answer at that moment (a volume's lease that
        // could not be confirmed, a queue not yet in storage): UNAVAILABLE,
        // which the mount asks again for a call that changes nothing
        // (ITEM-566), and hears as EIO only when it goes on.
        FsalError::Storage(crate::domain::storage::StorageError::Unavailable(_)) => {
            Status::unavailable(e.to_string())
        }
        _ => Status::internal(e.to_string()),
    }
}

/// Convert a proto `FsalAccessPolicy` to the domain type.
fn proto_to_fsal_policy(
    proto: Option<crate::infrastructure::aegis_runtime_proto::FsalAccessPolicy>,
) -> crate::domain::fsal::FsalAccessPolicy {
    match proto {
        Some(p) => crate::domain::fsal::FsalAccessPolicy {
            read: p.read_paths,
            write: p.write_paths,
        },
        None => crate::domain::fsal::FsalAccessPolicy::default(),
    }
}

/// Convert a domain `FileType` to the string representation used in proto.
fn file_type_to_string(ft: crate::domain::storage::FileType) -> String {
    match ft {
        crate::domain::storage::FileType::File => "file".to_string(),
        crate::domain::storage::FileType::Directory => "directory".to_string(),
        crate::domain::storage::FileType::Symlink => "symlink".to_string(),
    }
}

#[tonic::async_trait]
impl FsalServiceTrait for FsalGrpcService {
    async fn getattr(
        &self,
        request: Request<ProtoGetattrReq>,
    ) -> Result<Response<FsalGetattrResponse>, Status> {
        let req = request.into_inner();
        let execution_id =
            resolve_fsal_execution_id(&req.execution_id, &req.workflow_execution_id)?;
        let volume_id =
            crate::domain::volume::VolumeId(parse_uuid_field(&req.volume_id, "volume_id")?);

        let wf_id = parse_optional_wf_id(&req.workflow_execution_id)?;

        let attrs = self
            .fsal
            .getattr(
                execution_id,
                volume_id,
                &req.path,
                req.container_uid,
                req.container_gid,
                wf_id,
            )
            .await
            .map_err(fsal_error_to_status)?;

        Ok(Response::new(FsalGetattrResponse {
            size: attrs.size,
            mode: attrs.mode,
            nlink: attrs.nlink,
            atime: attrs.atime,
            mtime: attrs.mtime,
            ctime: attrs.ctime,
            file_type: file_type_to_string(attrs.file_type),
        }))
    }

    async fn lookup(
        &self,
        request: Request<ProtoLookupReq>,
    ) -> Result<Response<FsalLookupResponse>, Status> {
        let req = request.into_inner();
        let execution_id =
            resolve_fsal_execution_id(&req.execution_id, &req.workflow_execution_id)?;
        let volume_id =
            crate::domain::volume::VolumeId(parse_uuid_field(&req.volume_id, "volume_id")?);

        let wf_id = parse_optional_wf_id(&req.workflow_execution_id)?;
        let parent_handle = if let Some(wf_uuid) = wf_id {
            crate::domain::fsal::AegisFileHandle::new_for_workflow(
                wf_uuid,
                volume_id,
                &req.parent_path,
            )
        } else {
            crate::domain::fsal::AegisFileHandle::new(execution_id, volume_id, &req.parent_path)
        };

        let child_handle = self
            .fsal
            .lookup(&parent_handle, &req.parent_path, &req.name)
            .await
            .map_err(fsal_error_to_status)?;

        let handle_bytes = child_handle.to_bytes().map_err(fsal_error_to_status)?;

        Ok(Response::new(FsalLookupResponse {
            file_handle: handle_bytes,
        }))
    }

    async fn readdir(
        &self,
        request: Request<ProtoReaddirReq>,
    ) -> Result<Response<FsalReaddirResponse>, Status> {
        let req = request.into_inner();
        let execution_id =
            resolve_fsal_execution_id(&req.execution_id, &req.workflow_execution_id)?;
        let volume_id =
            crate::domain::volume::VolumeId(parse_uuid_field(&req.volume_id, "volume_id")?);
        let policy = self.policy(volume_id, execution_id, req.policy);

        let wf_id = parse_optional_wf_id(&req.workflow_execution_id)?;

        let entries = self
            .fsal
            .readdir(
                execution_id,
                volume_id,
                &req.path,
                &policy,
                None,
                None,
                wf_id,
            )
            .await
            .map_err(fsal_error_to_status)?;

        Ok(Response::new(FsalReaddirResponse {
            entries: entries
                .into_iter()
                .map(|e| FsalDirEntry {
                    name: e.name,
                    file_type: file_type_to_string(e.file_type),
                })
                .collect(),
        }))
    }

    async fn read(
        &self,
        request: Request<ProtoReadReq>,
    ) -> Result<Response<FsalReadResponse>, Status> {
        let req = request.into_inner();
        let execution_id =
            resolve_fsal_execution_id(&req.execution_id, &req.workflow_execution_id)?;
        let volume_id =
            crate::domain::volume::VolumeId(parse_uuid_field(&req.volume_id, "volume_id")?);
        let policy = self.policy(volume_id, execution_id, req.policy);

        let wf_id = parse_optional_wf_id(&req.workflow_execution_id)?;
        let handle = if let Some(wf_uuid) = wf_id {
            crate::domain::fsal::AegisFileHandle::new_for_workflow(wf_uuid, volume_id, &req.path)
        } else {
            crate::domain::fsal::AegisFileHandle::new(execution_id, volume_id, &req.path)
        };

        let data = self
            .fsal
            .read(&handle, &req.path, &policy, req.offset, req.size as usize)
            .await
            .map_err(fsal_error_to_status)?;

        Ok(Response::new(FsalReadResponse { data }))
    }

    async fn write(
        &self,
        request: Request<ProtoWriteReq>,
    ) -> Result<Response<FsalWriteResponse>, Status> {
        let req = request.into_inner();
        let execution_id =
            resolve_fsal_execution_id(&req.execution_id, &req.workflow_execution_id)?;
        let volume_id =
            crate::domain::volume::VolumeId(parse_uuid_field(&req.volume_id, "volume_id")?);
        let policy = self.policy(volume_id, execution_id, req.policy);

        let wf_id = parse_optional_wf_id(&req.workflow_execution_id)?;
        let handle = if let Some(wf_uuid) = wf_id {
            crate::domain::fsal::AegisFileHandle::new_for_workflow(wf_uuid, volume_id, &req.path)
        } else {
            crate::domain::fsal::AegisFileHandle::new(execution_id, volume_id, &req.path)
        };

        let bytes_written = self
            .fsal
            .write(&handle, &req.path, &policy, req.offset, &req.data)
            .await
            .map_err(fsal_error_to_status)?;

        Ok(Response::new(FsalWriteResponse {
            bytes_written: bytes_written as u32,
        }))
    }

    async fn truncate(
        &self,
        request: Request<ProtoTruncateReq>,
    ) -> Result<Response<FsalMutateResponse>, Status> {
        let req = request.into_inner();
        let execution_id =
            resolve_fsal_execution_id(&req.execution_id, &req.workflow_execution_id)?;
        let volume_id =
            crate::domain::volume::VolumeId(parse_uuid_field(&req.volume_id, "volume_id")?);
        let policy = self.policy(volume_id, execution_id, req.policy);

        let wf_id = parse_optional_wf_id(&req.workflow_execution_id)?;
        let handle = if let Some(wf_uuid) = wf_id {
            crate::domain::fsal::AegisFileHandle::new_for_workflow(wf_uuid, volume_id, &req.path)
        } else {
            crate::domain::fsal::AegisFileHandle::new(execution_id, volume_id, &req.path)
        };

        self.fsal
            .truncate(&handle, &req.path, &policy, req.size)
            .await
            .map_err(fsal_error_to_status)?;

        Ok(Response::new(FsalMutateResponse {}))
    }

    async fn set_mode(
        &self,
        request: Request<ProtoSetModeReq>,
    ) -> Result<Response<FsalMutateResponse>, Status> {
        let req = request.into_inner();
        let execution_id =
            resolve_fsal_execution_id(&req.execution_id, &req.workflow_execution_id)?;
        let volume_id =
            crate::domain::volume::VolumeId(parse_uuid_field(&req.volume_id, "volume_id")?);
        let policy = self.policy(volume_id, execution_id, req.policy);

        let wf_id = parse_optional_wf_id(&req.workflow_execution_id)?;
        let handle = if let Some(wf_uuid) = wf_id {
            crate::domain::fsal::AegisFileHandle::new_for_workflow(wf_uuid, volume_id, &req.path)
        } else {
            crate::domain::fsal::AegisFileHandle::new(execution_id, volume_id, &req.path)
        };

        self.fsal
            .set_mode(&handle, &req.path, &policy, req.mode)
            .await
            .map_err(fsal_error_to_status)?;

        Ok(Response::new(FsalMutateResponse {}))
    }

    async fn create_file(
        &self,
        request: Request<ProtoCreateFileReq>,
    ) -> Result<Response<FsalCreateFileResponse>, Status> {
        let req = request.into_inner();
        let execution_id =
            resolve_fsal_execution_id(&req.execution_id, &req.workflow_execution_id)?;
        let volume_id =
            crate::domain::volume::VolumeId(parse_uuid_field(&req.volume_id, "volume_id")?);
        let policy = self.policy(volume_id, execution_id, req.policy);

        let wf_id = parse_optional_wf_id(&req.workflow_execution_id)?;

        let handle = self
            .fsal
            .create_file(crate::domain::fsal::CreateFsalFileRequest {
                execution_id,
                volume_id,
                path: &req.path,
                mode: req.mode,
                policy: &policy,
                emit_event: true,
                caller_node_id: None,
                host_node_id: None,
                workflow_execution_id: wf_id,
            })
            .await
            .map_err(fsal_error_to_status)?;

        let handle_bytes = handle.to_bytes().map_err(fsal_error_to_status)?;

        Ok(Response::new(FsalCreateFileResponse {
            file_handle: handle_bytes,
        }))
    }

    async fn create_directory(
        &self,
        request: Request<ProtoMutateReq>,
    ) -> Result<Response<FsalMutateResponse>, Status> {
        let req = request.into_inner();
        let execution_id =
            resolve_fsal_execution_id(&req.execution_id, &req.workflow_execution_id)?;
        let volume_id =
            crate::domain::volume::VolumeId(parse_uuid_field(&req.volume_id, "volume_id")?);
        let policy = self.policy(volume_id, execution_id, req.policy);

        let wf_id = parse_optional_wf_id(&req.workflow_execution_id)?;

        self.fsal
            .create_directory(
                execution_id,
                volume_id,
                &req.path,
                &policy,
                None,
                None,
                wf_id,
            )
            .await
            .map_err(fsal_error_to_status)?;

        Ok(Response::new(FsalMutateResponse {}))
    }

    async fn delete_file(
        &self,
        request: Request<ProtoMutateReq>,
    ) -> Result<Response<FsalMutateResponse>, Status> {
        let req = request.into_inner();
        let execution_id =
            resolve_fsal_execution_id(&req.execution_id, &req.workflow_execution_id)?;
        let volume_id =
            crate::domain::volume::VolumeId(parse_uuid_field(&req.volume_id, "volume_id")?);
        let policy = self.policy(volume_id, execution_id, req.policy);

        let wf_id = parse_optional_wf_id(&req.workflow_execution_id)?;

        self.fsal
            .delete_file(
                execution_id,
                volume_id,
                &req.path,
                &policy,
                None,
                None,
                wf_id,
            )
            .await
            .map_err(fsal_error_to_status)?;

        Ok(Response::new(FsalMutateResponse {}))
    }

    /// A mount's `rmdir`: only an empty directory goes.
    async fn delete_directory(
        &self,
        request: Request<ProtoMutateReq>,
    ) -> Result<Response<FsalMutateResponse>, Status> {
        let req = request.into_inner();
        let execution_id =
            resolve_fsal_execution_id(&req.execution_id, &req.workflow_execution_id)?;
        let volume_id =
            crate::domain::volume::VolumeId(parse_uuid_field(&req.volume_id, "volume_id")?);
        let policy = self.policy(volume_id, execution_id, req.policy);

        let wf_id = parse_optional_wf_id(&req.workflow_execution_id)?;

        self.fsal
            .delete_empty_directory(
                execution_id,
                volume_id,
                &req.path,
                &policy,
                None,
                None,
                wf_id,
            )
            .await
            .map_err(fsal_error_to_status)?;

        Ok(Response::new(FsalMutateResponse {}))
    }

    async fn rename(
        &self,
        request: Request<ProtoRenameReq>,
    ) -> Result<Response<FsalMutateResponse>, Status> {
        let req = request.into_inner();
        let execution_id =
            resolve_fsal_execution_id(&req.execution_id, &req.workflow_execution_id)?;
        let volume_id =
            crate::domain::volume::VolumeId(parse_uuid_field(&req.volume_id, "volume_id")?);
        let policy = self.policy(volume_id, execution_id, req.policy);

        let wf_id = parse_optional_wf_id(&req.workflow_execution_id)?;

        self.fsal
            .rename(crate::domain::fsal::RenameFsalRequest {
                execution_id,
                volume_id,
                from_path: &req.from_path,
                to_path: &req.to_path,
                policy: &policy,
                caller_node_id: None,
                host_node_id: None,
                workflow_execution_id: wf_id,
            })
            .await
            .map_err(fsal_error_to_status)?;

        Ok(Response::new(FsalMutateResponse {}))
    }

    async fn sync(
        &self,
        request: Request<ProtoSyncReq>,
    ) -> Result<Response<FsalMutateResponse>, Status> {
        let (execution_id, volume_id, wf_id) = sync_target(&request.into_inner())?;

        self.fsal
            .sync(execution_id, volume_id, wf_id)
            .await
            .map_err(fsal_error_to_status)?;

        Ok(Response::new(FsalMutateResponse {}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::events::ExecutionEvent as DomainExecutionEvent;
    use crate::domain::execution::{Execution, ExecutionId, ExecutionInput, ExecutionStatus};
    use crate::infrastructure::event_bus::{DomainEvent, EventBus};
    use anyhow::{anyhow, Result};
    use async_trait::async_trait;
    use chrono::Utc;
    use futures::Stream;
    use std::pin::Pin;
    use std::sync::Mutex;
    use tokio::time::{timeout, Duration};
    use tokio_stream::StreamExt;

    /// The worker takes a failed-execution event as the step's result and
    /// ABORTED as a start to try again (Jeshua, Q-23).
    #[test]
    fn a_start_whose_limit_was_not_checked_is_aborted_and_any_other_is_not() {
        use crate::domain::rate_limit::{
            RateLimitResourceType, RateLimitScope, RateLimitUnchecked,
        };
        let unchecked: anyhow::Error = RateLimitUnchecked::new(
            RateLimitResourceType::AgentExecution,
            RateLimitScope::Tenant {
                tenant_id: TenantId::system(),
            },
        )
        .into();
        let status = start_to_try_again(&unchecked.context("starting")).expect("a status");
        assert_eq!(status.code(), tonic::Code::Aborted);
        assert_eq!(
            status.message(),
            "This could not be started just now. Try again in a moment."
        );
        assert!(start_to_try_again(&anyhow!("the agent is paused")).is_none());
    }

    /// A step that a stopping node refuses is started again, on another node
    /// (aegis-architecture ITEM-501).
    #[test]
    fn a_start_that_a_stopping_node_refuses_is_aborted() {
        let refused = anyhow!(crate::application::execution::NodeDraining);
        let status = start_to_try_again(&refused.context("starting")).expect("a status");
        assert_eq!(status.code(), tonic::Code::Aborted);
        assert!(status.message().contains("try again"), "{status}");
    }

    /// The agent and security context of every `start_execution` of
    /// [`TestExecutionService`], or `child of <run>` for a child; a test finds
    /// its own by its agent's id.
    static STARTED_IN: Mutex<Vec<(AgentId, String)>> = Mutex::new(Vec::new());

    struct TestExecutionService {
        execution_id: ExecutionId,
        stream_events: Vec<DomainExecutionEvent>,
        persisted_execution: Option<Execution>,
        tenant_lookups: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl ExecutionService for TestExecutionService {
        async fn start_execution(
            &self,
            agent_id: AgentId,
            _input: ExecutionInput,
            security_context_name: String,
            _identity: Option<&crate::domain::iam::UserIdentity>,
        ) -> Result<ExecutionId> {
            STARTED_IN
                .lock()
                .expect("STARTED_IN mutex poisoned")
                .push((agent_id, security_context_name));
            Ok(self.execution_id)
        }

        async fn start_execution_with_id(
            &self,
            execution_id: ExecutionId,
            _agent_id: AgentId,
            _input: ExecutionInput,
            _security_context_name: String,
            _identity: Option<&crate::domain::iam::UserIdentity>,
        ) -> Result<ExecutionId> {
            Ok(execution_id)
        }

        async fn start_child_execution(
            &self,
            agent_id: AgentId,
            _input: ExecutionInput,
            parent_execution_id: ExecutionId,
        ) -> Result<ExecutionId> {
            STARTED_IN
                .lock()
                .expect("STARTED_IN mutex poisoned")
                .push((agent_id, format!("child of {}", parent_execution_id.0)));
            Ok(self.execution_id)
        }

        async fn get_execution_unscoped(&self, _id: ExecutionId) -> Result<Execution> {
            Err(anyhow!(
                "get_execution_unscoped not used in grpc server tests"
            ))
        }

        async fn get_execution_for_tenant(
            &self,
            tenant_id: &TenantId,
            id: ExecutionId,
        ) -> Result<Execution> {
            self.tenant_lookups
                .lock()
                .expect("tenant_lookups mutex poisoned")
                .push(tenant_id.to_string());

            match &self.persisted_execution {
                Some(execution) if execution.id == id => Ok(execution.clone()),
                Some(_) => Err(anyhow!("unexpected execution id")),
                None => Err(anyhow!("persisted execution not configured")),
            }
        }

        async fn get_iterations_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _exec_id: ExecutionId,
        ) -> Result<Vec<crate::domain::execution::Iteration>> {
            Err(anyhow!(
                "get_iterations_for_tenant not used in grpc server tests"
            ))
        }

        async fn cancel_execution_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _id: ExecutionId,
        ) -> Result<()> {
            Err(anyhow!(
                "cancel_execution_for_tenant not used in grpc server tests"
            ))
        }

        async fn stream_execution(
            &self,
            _id: ExecutionId,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<DomainExecutionEvent>> + Send>>> {
            Ok(Box::pin(tokio_stream::iter(
                self.stream_events.clone().into_iter().map(Ok),
            )))
        }

        async fn stream_agent_events(
            &self,
            _id: AgentId,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<DomainEvent>> + Send>>> {
            Err(anyhow!("stream_agent_events not used in grpc server tests"))
        }

        async fn list_executions_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _agent_id: Option<AgentId>,
            _workflow_id: Option<crate::domain::workflow::WorkflowId>,
            _limit: usize,
            _offset: usize,
        ) -> Result<Vec<Execution>> {
            Err(anyhow!(
                "list_executions_for_tenant not used in grpc server tests"
            ))
        }

        async fn record_llm_interaction(
            &self,
            _execution_id: ExecutionId,
            _iteration: u8,
            _interaction: crate::domain::execution::LlmInteraction,
        ) -> Result<()> {
            Err(anyhow!(
                "record_llm_interaction not used in grpc server tests"
            ))
        }

        async fn store_iteration_trajectory(
            &self,
            _execution_id: ExecutionId,
            _iteration: u8,
            _trajectory: Vec<crate::domain::execution::TrajectoryStep>,
        ) -> Result<()> {
            Err(anyhow!(
                "store_iteration_trajectory not used in grpc server tests"
            ))
        }
    }

    /// Holds no agent unless `judges` names some: each is a tenant, a name
    /// and an id. `reads` records, as (tenant, name or id), every lookup made
    /// of it, so a test can tell in which tenant a judge was looked for.
    #[derive(Default)]
    struct NoopAgentLifecycleService {
        judges: Vec<(TenantId, String, AgentId)>,
        reads: Mutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl crate::application::agent::AgentLifecycleService for NoopAgentLifecycleService {
        async fn list_agent_versions_by_name(
            &self,
            _: &crate::domain::tenant::TenantId,
            _: &str,
        ) -> anyhow::Result<Vec<crate::domain::agent::Agent>> {
            Ok(Vec::new())
        }

        async fn change_agent_status(
            &self,
            _: &crate::domain::tenant::TenantId,
            _: &str,
            _: Option<&str>,
            _: crate::domain::agent::AgentStatus,
        ) -> anyhow::Result<crate::domain::repository::StatusChange<crate::domain::agent::Agent>>
        {
            Ok(crate::domain::repository::StatusChange::NotFound)
        }

        async fn deploy_agent_for_tenant(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            _manifest: crate::domain::agent::AgentManifest,
            _force: bool,
            _scope: crate::domain::agent::AgentScope,
            _caller_identity: Option<&crate::domain::iam::UserIdentity>,
        ) -> Result<AgentId> {
            Err(anyhow!(
                "NoopAgentLifecycleService: deploy_agent_for_tenant not implemented"
            ))
        }

        async fn get_agent_for_tenant(
            &self,
            tenant_id: &crate::domain::tenant::TenantId,
            id: AgentId,
        ) -> Result<crate::domain::agent::Agent> {
            self.reads
                .lock()
                .expect("reads mutex poisoned")
                .push((tenant_id.to_string(), id.0.to_string()));
            Err(anyhow!(
                "NoopAgentLifecycleService: get_agent_for_tenant not implemented"
            ))
        }

        async fn update_agent_for_tenant(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            _id: AgentId,
            _manifest: crate::domain::agent::AgentManifest,
        ) -> Result<()> {
            Err(anyhow!(
                "NoopAgentLifecycleService: update_agent_for_tenant not implemented"
            ))
        }

        async fn list_agents_for_tenant(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
        ) -> Result<Vec<crate::domain::agent::Agent>> {
            Ok(vec![])
        }

        async fn list_agents_visible_for_tenant(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
        ) -> Result<Vec<crate::domain::agent::Agent>> {
            Ok(vec![])
        }

        async fn lookup_agent_for_tenant(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            _name: &str,
        ) -> Result<Option<AgentId>> {
            Ok(None)
        }

        async fn lookup_agent_visible_for_tenant(
            &self,
            tenant_id: &crate::domain::tenant::TenantId,
            name: &str,
        ) -> Result<Option<AgentId>> {
            self.reads
                .lock()
                .expect("reads mutex poisoned")
                .push((tenant_id.to_string(), name.to_string()));
            Ok(self
                .judges
                .iter()
                .find(|(tenant, judge, _)| {
                    judge == name && (tenant == tenant_id || *tenant == TenantId::system())
                })
                .map(|(_, _, id)| *id))
        }

        async fn list_versions_for_tenant(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            _agent_id: AgentId,
        ) -> Result<Vec<crate::domain::repository::AgentVersion>> {
            Ok(vec![])
        }

        async fn lookup_agent_for_tenant_with_version(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            _name: &str,
            _version: &str,
        ) -> Result<Option<AgentId>> {
            Ok(None)
        }
    }

    fn test_validation_service(
        execution_service: Arc<dyn ExecutionService>,
    ) -> Arc<ValidationService> {
        Arc::new(ValidationService::new(
            Arc::new(EventBus::new(8)),
            execution_service,
            Arc::new(NoopAgentLifecycleService::default()),
        ))
    }

    /// ITEM-424: whose security context `ExecuteAgent` starts a run in.
    mod execute_agent_context {
        use super::cortex_proxy_tenant_isolation::StaticIdentityProvider;
        use super::*;
        use crate::domain::iam::{
            AegisRole, IamError, IdentityKind, IdentityProvider, IdentityRealm, UserIdentity,
            ValidatedIdentityToken, ZaruTier,
        };

        /// [`StaticIdentityProvider`] whose token may execute agents.
        struct MayExecute(StaticIdentityProvider);

        #[async_trait]
        impl IdentityProvider for MayExecute {
            async fn validate_token(
                &self,
                raw_jwt: &str,
            ) -> std::result::Result<ValidatedIdentityToken, IamError> {
                let mut token = self.0.validate_token(raw_jwt).await?;
                token.raw_claims = serde_json::json!({ "scope": "agent:execute" });
                Ok(token)
            }
            fn resolve_tier(
                &self,
                token: &ValidatedIdentityToken,
            ) -> std::result::Result<ZaruTier, IamError> {
                self.0.resolve_tier(token)
            }
            fn resolve_role(
                &self,
                token: &ValidatedIdentityToken,
            ) -> std::result::Result<AegisRole, IamError> {
                self.0.resolve_role(token)
            }
            fn known_realms(&self) -> Vec<IdentityRealm> {
                self.0.known_realms()
            }
        }

        fn identity(sub: &str, realm_slug: &str, identity_kind: IdentityKind) -> UserIdentity {
            UserIdentity {
                sub: sub.to_string(),
                realm_slug: realm_slug.to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind,
            }
        }

        fn person() -> UserIdentity {
            identity(
                "user-a-sub",
                "zaru-consumer",
                IdentityKind::ConsumerUser {
                    zaru_tier: ZaruTier::Free,
                    tenant_id: TenantId::for_consumer_user("user-a-sub").expect("consumer tenant"),
                },
            )
        }

        fn worker() -> UserIdentity {
            identity(
                "service-account-aegis-temporal-worker",
                "aegis-system",
                IdentityKind::ServiceAccount {
                    client_id: "aegis-temporal-worker".to_string(),
                },
            )
        }

        /// `caller` asks for a run of a new agent, naming a context and a
        /// parent run: the agent, or the refusal.
        async fn execute(
            caller: UserIdentity,
            named: Option<&str>,
            parent: Option<&str>,
        ) -> std::result::Result<AgentId, Status> {
            let agent_id = AgentId::new();
            let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
                execution_id: ExecutionId::new(),
                stream_events: Vec::new(),
                persisted_execution: None,
                tenant_lookups: Mutex::new(Vec::new()),
            });
            let validation_service = test_validation_service(execution_service.clone());
            let auth = GrpcIamAuthInterceptor::new(
                Arc::new(MayExecute(StaticIdentityProvider { identity: caller })),
                &crate::domain::node_config::GrpcAuthConfig {
                    enabled: true,
                    exempt_methods: vec![],
                },
            );
            let service = AegisRuntimeService::new(execution_service, validation_service)
                .with_grpc_auth(auth);
            let mut request = Request::new(ExecuteAgentRequest {
                agent_id: agent_id.0.to_string(),
                input: "hello".to_string(),
                security_context_name: named.map(str::to_string),
                parent_execution_id: parent.map(str::to_string),
                ..Default::default()
            });
            request
                .metadata_mut()
                .insert("authorization", "Bearer test-token".parse().unwrap());
            service.execute_agent(request).await.map(|_stream| agent_id)
        }

        /// What the run of `agent_id` started in.
        async fn start_of(agent_id: AgentId) -> String {
            timeout(Duration::from_secs(5), async {
                loop {
                    let context = STARTED_IN
                        .lock()
                        .expect("STARTED_IN mutex poisoned")
                        .iter()
                        .find(|(started, _)| started.0 == agent_id.0)
                        .map(|(_, context)| context.clone());
                    if let Some(context) = context {
                        break context;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the run starts")
        }

        /// The context the run starts in when `caller` names `named`.
        async fn started_in(caller: UserIdentity, named: Option<&str>) -> String {
            let agent_id = execute(caller, named, None)
                .await
                .expect("the call is served");
            start_of(agent_id).await
        }

        /// A caller of every kind but a service account.
        fn all_but_a_service_account() -> Vec<UserIdentity> {
            vec![
                person(),
                identity(
                    "user-b-sub",
                    "tenant-acme",
                    IdentityKind::TenantUser {
                        tenant_slug: "acme".to_string(),
                    },
                ),
                identity(
                    "operator-sub",
                    "aegis-system",
                    IdentityKind::Operator {
                        aegis_role: AegisRole::Operator,
                    },
                ),
                identity(
                    "workload-sub",
                    "aegis-system",
                    IdentityKind::Workload {
                        tenant_id: TenantId::for_consumer_user("a").unwrap(),
                        binding: uuid::Uuid::nil(),
                        issuer: uuid::Uuid::nil(),
                    },
                ),
            ]
        }

        /// Only a service account names a parent run. An id that is none is
        /// refused alike: the answer says nothing about the run.
        #[tokio::test]
        async fn a_person_who_names_a_parent_run_is_refused() {
            let parent = ExecutionId::new().0.to_string();
            for caller in all_but_a_service_account() {
                for named in [parent.as_str(), "not-an-id"] {
                    let kind = &caller.identity_kind;
                    let Err(refused) = execute(caller.clone(), None, Some(named)).await else {
                        panic!("{kind:?} may not name a parent run");
                    };
                    assert_eq!(
                        refused.code(),
                        tonic::Code::PermissionDenied,
                        "{kind:?}: {refused:?}"
                    );
                    assert!(
                        !refused.message().contains(named),
                        "the answer names the run: {}",
                        refused.message()
                    );
                }
            }
        }

        #[tokio::test]
        async fn the_worker_starts_a_child_of_the_run_it_names() {
            let parent = ExecutionId::new().0.to_string();
            let agent_id = execute(worker(), None, Some(&parent))
                .await
                .expect("the call is served");
            assert_eq!(start_of(agent_id).await, format!("child of {parent}"));
        }

        #[tokio::test]
        async fn a_person_who_names_a_context_runs_in_their_own() {
            assert_eq!(
                started_in(person(), Some("aegis-system-operator")).await,
                "zaru-free"
            );
            assert_eq!(started_in(person(), None).await, "zaru-free");
        }

        #[tokio::test]
        async fn the_worker_runs_an_agent_in_the_context_it_names() {
            assert_eq!(started_in(worker(), Some("zaru-pro")).await, "zaru-pro");
            assert_eq!(
                started_in(worker(), None).await,
                "aegis-system-agent-runtime"
            );
        }
    }

    #[tokio::test]
    async fn execute_agent_stream_closes_after_execution_stream_ends() {
        let execution_id = ExecutionId::new();
        let agent_id = AgentId::new();
        let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
            execution_id,
            stream_events: vec![DomainExecutionEvent::ExecutionCompleted {
                execution_id,
                agent_id,
                final_output: "done".to_string(),
                total_iterations: 1,
                completed_at: Utc::now(),
            }],
            persisted_execution: None,
            tenant_lookups: Mutex::new(Vec::new()),
        });
        let validation_service = test_validation_service(execution_service.clone());
        let service = AegisRuntimeService::new(execution_service, validation_service);

        let response = service
            .execute_agent(Request::new(ExecuteAgentRequest {
                agent_id: agent_id.0.to_string(),
                input: "generate workflow".to_string(),
                context_json: String::new(),
                parent_execution_id: None,
                workflow_execution_id: None,
                security_policy: None,
                tenant_id: String::new(),
                security_context_name: Some("aegis-system-operator".to_string()),
                intent: None,
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                attachments: Vec::new(),
            }))
            .await
            .expect("execute_agent should succeed");

        let mut stream = response.into_inner();

        let started = timeout(Duration::from_secs(1), stream.next())
            .await
            .expect("started event should arrive before timeout")
            .expect("stream should emit execution started event")
            .expect("started event should be Ok");
        assert!(matches!(
            started.event,
            Some(execution_event::Event::ExecutionStarted(_))
        ));

        let completed = timeout(Duration::from_secs(1), stream.next())
            .await
            .expect("completed event should arrive before timeout")
            .expect("stream should emit terminal event")
            .expect("completed event should be Ok");
        assert!(matches!(
            completed.event,
            Some(execution_event::Event::ExecutionCompleted(_))
        ));

        let end = timeout(Duration::from_secs(1), stream.next())
            .await
            .expect("stream should close instead of hanging");
        assert!(
            end.is_none(),
            "stream should terminate after task completion"
        );
    }

    /// A reader that missed events has not seen its run fail: the stream goes
    /// on and ends with the run's own end.
    #[tokio::test]
    async fn missed_events_are_not_told_as_a_failed_run() {
        use crate::infrastructure::event_bus::EventBusError;

        let execution_id = ExecutionId::new();
        let service = TestExecutionService {
            execution_id,
            stream_events: Vec::new(),
            persisted_execution: None,
            tenant_lookups: Mutex::new(Vec::new()),
        };
        let events = futures::stream::iter(vec![
            Err(anyhow::Error::new(EventBusError::Lagged(3))),
            Ok(DomainExecutionEvent::ExecutionCompleted {
                execution_id,
                agent_id: AgentId::new(),
                final_output: "done".to_string(),
                total_iterations: 1,
                completed_at: Utc::now(),
            }),
        ]);
        let (tx, mut rx) = mpsc::channel(8);

        forward_execution_events(events, &service, &TenantId::system(), execution_id, &tx).await;
        drop(tx);

        let mut told = Vec::new();
        while let Some(event) = rx.recv().await {
            told.push(event.expect("an event").event.expect("a kind"));
        }
        assert!(
            matches!(
                told.as_slice(),
                [execution_event::Event::ExecutionCompleted(completed)]
                    if completed.final_output == "done"
            ),
            "expected the run's end alone, got {told:?}"
        );
    }

    #[tokio::test]
    async fn execute_agent_emits_persisted_terminal_event_when_stream_misses_completion() {
        let execution_id = ExecutionId::new();
        let agent_id = AgentId::new();
        let persisted_execution = Execution {
            key_scopes: None,
            workload_initiator: None,
            id: execution_id,
            agent_id,
            tenant_id: crate::domain::tenant::TenantId::default(),
            status: ExecutionStatus::Completed,
            iterations: Vec::new(),
            max_iterations: 10,
            input: ExecutionInput {
                intent: Some("generate workflow".to_string()),
                input: serde_json::Value::Null,
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: None,
                attachments: Vec::new(),
            },
            started_at: Utc::now(),
            ended_at: Some(Utc::now()),
            error: None,
            hierarchy: crate::domain::execution::ExecutionHierarchy::root(execution_id),
            container_uid: 1000,
            container_gid: 1000,
            security_context_name: "aegis-system-operator".to_string(),
            initiating_user_sub: None,
            initiating_user_kind: None,
            timeout_seconds: None,
        };
        let execution_service = Arc::new(TestExecutionService {
            execution_id,
            stream_events: Vec::new(),
            persisted_execution: Some(persisted_execution),
            tenant_lookups: Mutex::new(Vec::new()),
        });
        let validation_service = test_validation_service(execution_service.clone());
        let service = AegisRuntimeService::new(execution_service.clone(), validation_service);

        let response = service
            .execute_agent(Request::new(ExecuteAgentRequest {
                agent_id: agent_id.0.to_string(),
                input: "generate workflow".to_string(),
                context_json: String::new(),
                parent_execution_id: None,
                workflow_execution_id: None,
                security_policy: None,
                tenant_id: String::new(),
                security_context_name: Some("aegis-system-operator".to_string()),
                intent: None,
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                attachments: Vec::new(),
            }))
            .await
            .expect("execute_agent should succeed");

        let mut stream = response.into_inner();

        let started = timeout(Duration::from_secs(1), stream.next())
            .await
            .expect("started event should arrive before timeout")
            .expect("stream should emit execution started event")
            .expect("started event should be Ok");
        assert!(matches!(
            started.event,
            Some(execution_event::Event::ExecutionStarted(_))
        ));

        let completed = timeout(Duration::from_secs(1), stream.next())
            .await
            .expect("persisted terminal event should arrive before timeout")
            .expect("stream should emit synthesized terminal event")
            .expect("terminal event should be Ok");
        assert!(matches!(
            completed.event,
            Some(execution_event::Event::ExecutionCompleted(_))
        ));

        let tenant_lookups = execution_service
            .tenant_lookups
            .lock()
            .expect("tenant_lookups mutex poisoned")
            .clone();
        assert!(
            !tenant_lookups.is_empty(),
            "persisted fallback should query execution state"
        );

        let end = timeout(Duration::from_secs(1), stream.next())
            .await
            .expect("stream should close after synthesized terminal event");
        assert!(
            end.is_none(),
            "stream should terminate after fallback terminal"
        );
    }

    #[tokio::test]
    async fn execute_agent_rejects_negative_attachment_size() {
        // Regression: previously the proto-to-domain mapping silently coerced
        // negative AttachmentRef.size values to 0 via `u64::try_from(...).unwrap_or(0)`.
        // Negative sizes from buggy or malicious clients must now fail loudly
        // with InvalidArgument.
        let execution_id = ExecutionId::new();
        let agent_id = AgentId::new();
        let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
            execution_id,
            stream_events: Vec::new(),
            persisted_execution: None,
            tenant_lookups: Mutex::new(Vec::new()),
        });
        let validation_service = test_validation_service(execution_service.clone());
        let service = AegisRuntimeService::new(execution_service, validation_service);

        let result = service
            .execute_agent(Request::new(ExecuteAgentRequest {
                agent_id: agent_id.0.to_string(),
                input: "do something".to_string(),
                context_json: String::new(),
                parent_execution_id: None,
                workflow_execution_id: None,
                security_policy: None,
                tenant_id: String::new(),
                security_context_name: Some("aegis-system-operator".to_string()),
                intent: None,
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                attachments: vec![AttachmentRef {
                    volume_id: uuid::Uuid::new_v4().to_string(),
                    path: "foo.txt".to_string(),
                    name: "foo.txt".to_string(),
                    mime_type: "text/plain".to_string(),
                    size: -1,
                    sha256: None,
                }],
            }))
            .await;

        let status = result.expect_err("negative attachment size must error");
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert!(
            status.message().contains("non-negative"),
            "error message should mention non-negative: {}",
            status.message()
        );
    }

    /// security-audits/019: the orchestrator runs no shell command for a
    /// workflow. `ExecuteSystemCommand` answers unimplemented, naming
    /// ContainerRun, and starts no process.
    #[tokio::test]
    async fn execute_system_command_runs_nothing() {
        let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
            execution_id: ExecutionId::new(),
            stream_events: Vec::new(),
            persisted_execution: None,
            tenant_lookups: Mutex::new(Vec::new()),
        });
        let validation_service = test_validation_service(execution_service.clone());
        let service = AegisRuntimeService::new(execution_service, validation_service);
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");

        let refused = service
            .execute_system_command(Request::new(ExecuteSystemCommandRequest {
                command: format!("touch '{}'", marker.display()),
                env: std::collections::HashMap::new(),
                workdir: None,
                timeout_seconds: Some(5),
            }))
            .await
            .expect_err("the orchestrator ran a workflow's shell command");
        assert_eq!(refused.code(), tonic::Code::Unimplemented);
        assert!(
            refused.message().contains("kind: ContainerRun"),
            "the refusal names ContainerRun: {}",
            refused.message()
        );
        assert!(!marker.exists(), "a process ran");
    }

    /// AEGIS ADR-141 F5: a node with no tool invocation service answers a
    /// repository step unavailable, and a workflow execution id that is not
    /// one is refused before anything is read.
    #[tokio::test]
    async fn run_repository_action_needs_the_service_and_a_workflow_execution_id() {
        let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
            execution_id: ExecutionId::new(),
            stream_events: Vec::new(),
            persisted_execution: None,
            tenant_lookups: Mutex::new(Vec::new()),
        });
        let validation_service = test_validation_service(execution_service.clone());
        let service = AegisRuntimeService::new(execution_service, validation_service);

        let unconfigured = service
            .run_repository_action(Request::new(RunRepositoryActionRequest {
                workflow_execution_id: uuid::Uuid::new_v4().to_string(),
                action: "diff".to_string(),
                ..Default::default()
            }))
            .await
            .expect_err("a node with no tool invocation service answered a step");
        assert_eq!(unconfigured.code(), tonic::Code::Unavailable);

        let malformed = service
            .run_repository_action(Request::new(RunRepositoryActionRequest {
                workflow_execution_id: "not-a-run".to_string(),
                action: "diff".to_string(),
                ..Default::default()
            }))
            .await
            .expect_err("a malformed workflow execution id was accepted");
        assert_eq!(malformed.code(), tonic::Code::InvalidArgument);
    }

    /// zaru ITEM-2063: a record that cannot be run as stored (its agent or
    /// judge is gone) is a failed precondition; a store that cannot be read
    /// is unavailable, so asking again is worth it.
    #[tokio::test]
    async fn get_workflow_definition_tells_a_record_that_cannot_run_from_a_failed_read() {
        use crate::application::register_workflow::{
            RegistryReadFailed, RunnableWorkflowDefinitions,
        };
        use crate::application::temporal_mapper::TemporalWorkflowDefinition;
        use crate::domain::workflow::WorkflowId;

        /// Refuses every workflow: as a failed read when `store_down`, else
        /// as a record whose agent is gone.
        struct NoDefinition {
            store_down: bool,
        }

        #[async_trait::async_trait]
        impl RunnableWorkflowDefinitions for NoDefinition {
            async fn runnable_definition(
                &self,
                _tenant_id: &TenantId,
                _workflow_id: WorkflowId,
            ) -> anyhow::Result<Option<TemporalWorkflowDefinition>> {
                if self.store_down {
                    let read = RegistryReadFailed("Failed to read the workflow record".to_string());
                    return Err(anyhow::anyhow!("the store cannot be reached").context(read));
                }
                anyhow::bail!("Agent 'coder-v1' referenced in state 'START' not found")
            }
        }

        for (store_down, code) in [
            (false, tonic::Code::FailedPrecondition),
            (true, tonic::Code::Unavailable),
        ] {
            let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
                execution_id: ExecutionId::new(),
                stream_events: Vec::new(),
                persisted_execution: None,
                tenant_lookups: Mutex::new(Vec::new()),
            });
            let validation_service = test_validation_service(execution_service.clone());
            let service = AegisRuntimeService::new(execution_service, validation_service)
                .with_workflow_definitions(Arc::new(NoDefinition { store_down }));

            let refused = service
                .get_workflow_definition(Request::new(GetWorkflowDefinitionRequest {
                    workflow_id: "0b6f4c1e-8d2a-4f5b-9c3d-7e1a2b3c4d5e".to_string(),
                    tenant_id: "zaru-consumer".to_string(),
                }))
                .await
                .expect_err("a definition that cannot be made was answered");
            assert_eq!(refused.code(), code, "{}", refused.message());
        }
    }

    /// zaru ITEM-2063: the worker asks for the definition a run starts on. A
    /// node that cannot make one answers unavailable, a workflow id that is
    /// not one is refused, a workflow the tenant does not see is not found,
    /// and one it sees is answered as the JSON the worker runs.
    #[tokio::test]
    async fn get_workflow_definition_answers_what_the_record_says() {
        use crate::application::register_workflow::RunnableWorkflowDefinitions;
        use crate::application::temporal_mapper::{
            TemporalWorkflowDefinition, TemporalWorkflowMapper,
        };
        use crate::domain::workflow::WorkflowId;
        use crate::infrastructure::workflow_parser::WorkflowParser;

        const KNOWN: &str = "0b6f4c1e-8d2a-4f5b-9c3d-7e1a2b3c4d5e";
        const YAML: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: asked-of-core
  version: "2.0.0"
spec:
  initial_state: START
  states:
    START:
      kind: Agent
      agent: coder-v1
      input: "{{input}}"
      transitions:
        - condition: always
          target: END
    END:
      kind: Action
      action: update_blackboard
      args:
        note: echo "done"
      transitions: []
"#;

        /// Knows one workflow, `KNOWN`, and only for the consumer tenant.
        struct OneDefinition;

        #[async_trait::async_trait]
        impl RunnableWorkflowDefinitions for OneDefinition {
            async fn runnable_definition(
                &self,
                tenant_id: &TenantId,
                workflow_id: WorkflowId,
            ) -> anyhow::Result<Option<TemporalWorkflowDefinition>> {
                if *tenant_id != TenantId::consumer() || workflow_id.to_string() != KNOWN {
                    return Ok(None);
                }
                let mut workflow =
                    WorkflowParser::parse_yaml(YAML).map_err(|e| anyhow::anyhow!("{e}"))?;
                workflow.id = workflow_id;
                Ok(Some(TemporalWorkflowMapper::to_temporal_definition(
                    &workflow, tenant_id,
                )?))
            }
        }

        let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
            execution_id: ExecutionId::new(),
            stream_events: Vec::new(),
            persisted_execution: None,
            tenant_lookups: Mutex::new(Vec::new()),
        });
        let validation_service = test_validation_service(execution_service.clone());
        let ask = |workflow_id: &str| {
            Request::new(GetWorkflowDefinitionRequest {
                workflow_id: workflow_id.to_string(),
                tenant_id: "zaru-consumer".to_string(),
            })
        };

        let bare = AegisRuntimeService::new(execution_service.clone(), validation_service.clone());
        let unconfigured = bare
            .get_workflow_definition(ask(KNOWN))
            .await
            .expect_err("a node that cannot make a definition answered one");
        assert_eq!(unconfigured.code(), tonic::Code::Unavailable);

        let service = AegisRuntimeService::new(execution_service, validation_service)
            .with_workflow_definitions(Arc::new(OneDefinition));

        let malformed = service
            .get_workflow_definition(ask("not-a-workflow"))
            .await
            .expect_err("a malformed workflow id was accepted");
        assert_eq!(malformed.code(), tonic::Code::InvalidArgument);

        let unknown = service
            .get_workflow_definition(ask("00000000-0000-0000-0000-0000000000ff"))
            .await
            .expect_err("a workflow nobody stored was answered");
        assert_eq!(unknown.code(), tonic::Code::NotFound);

        let answered = service
            .get_workflow_definition(ask(KNOWN))
            .await
            .expect("answers")
            .into_inner();
        let definition: serde_json::Value =
            serde_json::from_str(&answered.definition_json).expect("the definition is JSON");
        assert_eq!(definition["workflow_id"], KNOWN);
        assert_eq!(definition["version"], "2.0.0");
        assert_eq!(definition["initial_state"], "START");
    }

    /// AEGIS ADR-143 I5a: a node with no tool invocation service answers an
    /// image generation step unavailable, and a workflow execution id that
    /// is not one is refused before anything is read.
    #[tokio::test]
    async fn run_image_generate_needs_the_service_and_a_workflow_execution_id() {
        let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
            execution_id: ExecutionId::new(),
            stream_events: Vec::new(),
            persisted_execution: None,
            tenant_lookups: Mutex::new(Vec::new()),
        });
        let validation_service = test_validation_service(execution_service.clone());
        let service = AegisRuntimeService::new(execution_service, validation_service);
        let step = |workflow_execution_id: String| RunImageGenerateRequest {
            workflow_execution_id,
            prompt: "a lighthouse at dusk".to_string(),
            alias: None,
            size: None,
            count: None,
            path: None,
        };

        let unconfigured = service
            .run_image_generate(Request::new(step(uuid::Uuid::new_v4().to_string())))
            .await
            .expect_err("a node with no tool invocation service answered a step");
        assert_eq!(
            unconfigured.code(),
            tonic::Code::Unavailable,
            "{unconfigured:?}"
        );

        let malformed = service
            .run_image_generate(Request::new(step("not-a-run".to_string())))
            .await
            .expect_err("a malformed workflow execution id was accepted");
        assert_eq!(
            malformed.code(),
            tonic::Code::InvalidArgument,
            "{malformed:?}"
        );
    }

    /// AEGIS ADR-174: a node with no build host refuses an image build with
    /// its sentence, and a workflow execution id that is not one is refused
    /// before anything is read.
    #[tokio::test]
    async fn run_image_build_on_a_node_with_no_build_host_is_refused() {
        let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
            execution_id: ExecutionId::new(),
            stream_events: Vec::new(),
            persisted_execution: None,
            tenant_lookups: Mutex::new(Vec::new()),
        });
        let validation_service = test_validation_service(execution_service.clone());
        let service = AegisRuntimeService::new(execution_service, validation_service);
        let build = |workflow_execution_id: String| RunImageBuildRequest {
            workflow_execution_id,
            state_name: "APP_IMAGE".to_string(),
            name: "app".to_string(),
            ..Default::default()
        };

        let malformed = service
            .run_image_build(Request::new(build("not-a-run".to_string())))
            .await
            .expect_err("a malformed workflow execution id was accepted");
        assert_eq!(
            malformed.code(),
            tonic::Code::InvalidArgument,
            "{malformed:?}"
        );

        let refused = service
            .run_image_build(Request::new(build(uuid::Uuid::new_v4().to_string())))
            .await
            .expect("a refusal is an answer")
            .into_inner();
        assert_eq!(refused.outcome, ImageBuildOutcome::Refused as i32);
        assert!(
            refused
                .sentence
                .as_deref()
                .unwrap_or_default()
                .contains("spec.image_builds"),
            "{refused:?}"
        );
        assert_eq!(refused.image, None);
    }

    /// AEGIS ADR-174 D1: the main gRPC server a build host's daemon starts
    /// answers image.build states with the use case it is given; given none,
    /// it answers as a node that is no build host.
    #[tokio::test]
    async fn the_main_grpc_server_answers_image_builds_with_the_use_case_it_is_given() {
        use crate::application::run_image_build::{
            BuildSources, EngineBuild, EngineBuildResult, ImageEngine, PublishBinding,
            RunImageBuildUseCase, RunStates, SourceCheckout,
        };
        use crate::infrastructure::image_build::{
            LoggedBuildMinutes, NoPublishBindings, NoStepNetworks,
        };

        /// Every port the use case holds: none is reached, the build being
        /// refused by its registration rules first.
        struct Untouched;

        #[async_trait]
        impl ImageEngine for Untouched {
            async fn mode(&self) -> Result<crate::domain::image_build::EngineMode, String> {
                unreachable!("the build is refused before the engine is asked")
            }
            async fn clear(&self) -> Result<(), String> {
                unreachable!("the build is refused before the engine is cleared")
            }
            async fn holds(
                &self,
                _limits: crate::domain::image_build::BuildLimits,
            ) -> Result<(), String> {
                unreachable!("the build is refused before the engine shows its limit")
            }
            async fn build(&self, _build: EngineBuild) -> EngineBuildResult {
                unreachable!("the build is refused before the engine builds")
            }
            async fn push(
                &self,
                _image_id: &str,
                _reference: &str,
                _binding: &PublishBinding,
            ) -> Result<String, String> {
                unreachable!("the build is refused before anything is pushed")
            }
        }

        #[async_trait]
        impl BuildSources for Untouched {
            async fn checkout(
                &self,
                _tenant_id: &TenantId,
                _run: uuid::Uuid,
                _source: &crate::domain::workflow::ImageBuildSource,
            ) -> Result<SourceCheckout, String> {
                unreachable!("the build is refused before its source is read")
            }
        }

        #[async_trait]
        impl RunStates for Untouched {
            async fn image_build_state(
                &self,
                _tenant_id: &TenantId,
                _run: uuid::Uuid,
                _state: &crate::domain::workflow::StateName,
            ) -> Result<(), String> {
                unreachable!("the build is refused before its run is read")
            }
        }

        let use_case = Arc::new(RunImageBuildUseCase::new(
            "node-7",
            None,
            Arc::new(Untouched),
            Arc::new(Untouched),
            Arc::new(Untouched),
            Arc::new(NoPublishBindings),
            Arc::new(NoStepNetworks),
            Arc::new(LoggedBuildMinutes),
        ));
        let request = RunImageBuildRequest {
            workflow_execution_id: uuid::Uuid::new_v4().to_string(),
            state_name: "APP_IMAGE".to_string(),
            name: "app".to_string(),
            source: Some(ImageBuildSource {
                tree: "repos/app".to_string(),
                revision: "main".to_string(),
            }),
            context: ".".to_string(),
            file: "Dockerfile".to_string(),
            destination: "acme/app".to_string(),
            ..Default::default()
        };

        let mut sentences = Vec::new();
        for given in [Some(use_case), None] {
            let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
                execution_id: ExecutionId::new(),
                stream_events: vec![],
                persisted_execution: None,
                tenant_lookups: Mutex::new(Vec::new()),
            });
            let validation_service = test_validation_service(execution_service.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind an ephemeral loopback port");
            let addr = listener.local_addr().expect("local_addr");
            let config = GrpcServerConfig {
                workspace_volume_limits: WorkspaceVolumeLimits::default(),
                addr,
                execution_service,
                validation_service,
                grpc_auth: None,
                attestation_service: None,
                tool_invocation_service: None,
                cortex_client: None,
                run_container_step_use_case: None,
                state_services_use_case: None,
                run_image_build_use_case: given,
                agent_service: None,
                stimulus_service: None,
                discovery_service: None,
                volume_service: None,
                output_handler_service: None,
                fsal: None,
                fuse_mount_client: None,
                workflow_definitions: None,
                readiness: vec![],
            };
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            tokio::spawn(async move {
                let _ = serve_grpc_server(config, listener, Duration::from_millis(25), async {
                    let _ = rx.await;
                })
                .await;
            });
            let channel = tonic::transport::Channel::from_shared(format!("http://{addr}"))
                .expect("valid URI")
                .connect()
                .await
                .expect("connect to the main gRPC server");
            let answer = aegis_runtime_client::AegisRuntimeClient::new(channel)
                .run_image_build(request.clone())
                .await
                .expect("a refusal is an answer")
                .into_inner();
            let _ = tx.send(());
            assert_eq!(
                answer.outcome,
                ImageBuildOutcome::Refused as i32,
                "{answer:?}"
            );
            sentences.push(answer.sentence.unwrap_or_default());
        }
        assert!(
            sentences[0].contains("not a full revision"),
            "{sentences:?}"
        );
        assert!(sentences[1].contains("spec.image_builds"), "{sentences:?}");
    }

    /// AEGIS ADR-174 D6: a build reaches the worker field by field: the
    /// output reference, the image id, and the registry and digest only
    /// when pushed.
    #[test]
    fn an_image_build_answer_reaches_the_response_field_by_field() {
        use crate::application::run_image_build::{
            ImageBuildOutcome as Outcome, RunImageBuildOutput,
        };
        use crate::domain::image_build::BuildOutput;
        let id = format!("sha256:{}", "2".repeat(64));
        let digest = "3".repeat(64);
        let pushed = image_build_response(RunImageBuildOutput {
            outcome: Outcome::Built {
                output: BuildOutput::Pushed {
                    registry: "registry.example.com".to_string(),
                    destination: "acme/app".to_string(),
                    digest: digest.clone(),
                },
                image_id: id.clone(),
            },
            node_id: "node-7".to_string(),
            duration_ms: 1200,
            log: "done".to_string(),
        });
        assert_eq!(pushed.outcome, ImageBuildOutcome::Built as i32);
        assert_eq!(
            pushed.image.as_deref(),
            Some(format!("registry.example.com/acme/app@sha256:{digest}").as_str())
        );
        assert_eq!(pushed.image_id.as_deref(), Some(id.as_str()));
        assert_eq!(pushed.registry.as_deref(), Some("registry.example.com"));
        assert_eq!(
            pushed.digest.as_deref(),
            Some(format!("sha256:{digest}").as_str())
        );
        assert_eq!(
            (pushed.node_id.as_str(), pushed.duration_ms),
            ("node-7", 1200)
        );
        assert_eq!(pushed.sentence, None);

        let local = image_build_response(RunImageBuildOutput {
            outcome: Outcome::Built {
                output: BuildOutput::Local {
                    image_id: id.clone(),
                },
                image_id: id.clone(),
            },
            node_id: "node-7".to_string(),
            duration_ms: 1,
            log: String::new(),
        });
        assert_eq!(local.image.as_deref(), Some(id.as_str()));
        assert_eq!((local.registry, local.digest), (None, None));

        let timed_out = image_build_response(RunImageBuildOutput {
            outcome: Outcome::TimedOut("stopped".to_string()),
            node_id: "node-7".to_string(),
            duration_ms: 1,
            log: "STEP 2/2".to_string(),
        });
        assert_eq!(timed_out.outcome, ImageBuildOutcome::TimedOut as i32);
        assert_eq!(timed_out.sentence.as_deref(), Some("stopped"));
        assert_eq!(timed_out.image, None);
        assert_eq!(timed_out.log, "STEP 2/2");
    }

    /// AEGIS ADR-141 F5: what a step answers reaches the worker field by
    /// field, a refusal as its sentence, and each failure by its code.
    #[test]
    fn a_repository_step_answer_reaches_the_response_field_by_field() {
        use crate::application::git_repo_service::{RepositoryActionAnswer, RepositoryActionError};
        let landed = repository_action_response(Ok(RepositoryActionAnswer {
            commit_sha: Some("eaa80dc2".to_string()),
            branch: "aegis/0b6f4c1e".to_string(),
            git_ref: "main".to_string(),
            diff: None,
            sentence: None,
        }))
        .expect("an answer is a response")
        .into_inner();
        assert_eq!(
            landed,
            RunRepositoryActionResponse {
                commit_sha: Some("eaa80dc2".to_string()),
                branch: "aegis/0b6f4c1e".to_string(),
                r#ref: "main".to_string(),
                diff: None,
                sentence: None,
            }
        );
        let refused = repository_action_response(Ok(RepositoryActionAnswer::refused(
            "this run holds no repository",
        )))
        .expect("a refusal is a response")
        .into_inner();
        assert_eq!(
            refused.sentence.as_deref(),
            Some("this run holds no repository")
        );
        assert_eq!(refused.commit_sha, None);
        for (error, code) in [
            (
                RepositoryActionError::UnknownAction("push".to_string()),
                tonic::Code::InvalidArgument,
            ),
            (
                RepositoryActionError::NoMessage,
                tonic::Code::InvalidArgument,
            ),
            (
                RepositoryActionError::RunNotFound(uuid::Uuid::nil()),
                tonic::Code::NotFound,
            ),
            (
                RepositoryActionError::NotConfigured("the approval gate"),
                tonic::Code::Unavailable,
            ),
            (
                RepositoryActionError::Failed("git".to_string()),
                tonic::Code::Internal,
            ),
        ] {
            let status = repository_action_response(Err(error)).expect_err("a failure");
            assert_eq!(status.code(), code, "{status:?}");
        }
    }

    #[tokio::test]
    async fn invoke_tool_returns_unimplemented_pending_proto_update() {
        let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
            execution_id: ExecutionId::new(),
            stream_events: Vec::new(),
            persisted_execution: None,
            tenant_lookups: Mutex::new(Vec::new()),
        });
        let validation_service = test_validation_service(execution_service.clone());
        let service = AegisRuntimeService::new(execution_service, validation_service);

        let err = service
            .invoke_tool(Request::new(InvokeToolRequest {
                security_token: String::new(),
                signature: String::new(),
                payload: Vec::new(),
            }))
            .await
            .expect_err("invoke_tool should be unimplemented via gRPC pending proto update");

        assert_eq!(err.code(), tonic::Code::Unimplemented);
    }

    /// The main gRPC server answers grpc.health.v1 for the process (the
    /// overall name) and for AegisRuntime: the overall name is SERVING while
    /// the server is up, whatever its dependencies; AegisRuntime follows its
    /// readiness; an unknown service name is NOT_FOUND.
    #[tokio::test]
    async fn main_grpc_server_health_separates_the_process_from_its_dependencies() {
        use crate::infrastructure::aegis_runtime_proto::aegis_runtime_server::SERVICE_NAME as AEGIS_RUNTIME;
        use crate::presentation::grpc::health::readiness_check;
        use crate::presentation::grpc::health::tonic_health::pb::{
            health_check_response::ServingStatus, health_client::HealthClient, HealthCheckRequest,
        };
        use std::sync::atomic::{AtomicBool, Ordering};

        let execution_id = ExecutionId::new();
        let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
            execution_id,
            stream_events: vec![],
            persisted_execution: None,
            tenant_lookups: Mutex::new(Vec::new()),
        });
        let validation_service = test_validation_service(execution_service.clone());
        let up = Arc::new(AtomicBool::new(false));
        let check_up = up.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind an ephemeral loopback port");
        let addr = listener.local_addr().expect("local_addr");
        let config = GrpcServerConfig {
            workspace_volume_limits: WorkspaceVolumeLimits::default(),
            addr,
            execution_service,
            validation_service,
            grpc_auth: None,
            attestation_service: None,
            tool_invocation_service: None,
            cortex_client: None,
            run_container_step_use_case: None,
            agent_service: None,
            stimulus_service: None,
            discovery_service: None,
            volume_service: None,
            output_handler_service: None,
            fsal: None,
            fuse_mount_client: None,
            workflow_definitions: None,
            readiness: vec![readiness_check(move || {
                let up = check_up.load(Ordering::SeqCst);
                async move { up }
            })],
            state_services_use_case: None,
            run_image_build_use_case: None,
        };
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = serve_grpc_server(config, listener, Duration::from_millis(25), async {
                let _ = rx.await;
            })
            .await;
        });
        let channel = tonic::transport::Channel::from_shared(format!("http://{addr}"))
            .expect("valid URI")
            .connect()
            .await
            .expect("connect to the main gRPC server");
        let mut client = HealthClient::new(channel);

        let mut failures = Vec::new();
        for (phase, dependency_up, expected_service) in [
            ("dependency down", false, ServingStatus::NotServing),
            ("dependency up", true, ServingStatus::Serving),
            ("dependency down again", false, ServingStatus::NotServing),
        ] {
            up.store(dependency_up, Ordering::SeqCst);
            for (service, expected) in [
                (AEGIS_RUNTIME, expected_service),
                ("", ServingStatus::Serving),
            ] {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                loop {
                    let status = client
                        .check(HealthCheckRequest {
                            service: service.to_string(),
                        })
                        .await
                        .map(|r| r.into_inner().status);
                    match status {
                        Ok(s) if s == expected as i32 => break,
                        _ if tokio::time::Instant::now() >= deadline => {
                            failures.push(format!(
                                "{phase}: service {service:?} answered {status:?}, expected {expected:?}"
                            ));
                            break;
                        }
                        _ => tokio::time::sleep(Duration::from_millis(25)).await,
                    }
                }
            }
        }
        match client
            .check(HealthCheckRequest {
                service: "aegis.no.such.Service".to_string(),
            })
            .await
        {
            Err(status) if status.code() == tonic::Code::NotFound => {}
            other => failures.push(format!(
                "an unknown service name answered {other:?}, expected NOT_FOUND"
            )),
        }
        let _ = tx.send(());
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// Regression: GrpcServerConfig must include output_handler_service so the
    /// InvokeOutputHandler RPC has a service implementation to delegate to.
    /// Before this fix, the field was missing from GrpcServerConfig and
    /// start_grpc_server never called with_output_handler_service, causing
    /// all InvokeOutputHandler calls to fail with UNAVAILABLE.
    #[test]
    fn test_grpc_server_config_includes_output_handler_service() {
        let has_field = |config: &GrpcServerConfig| config.output_handler_service.is_some();

        let execution_id = ExecutionId::new();
        let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
            execution_id,
            stream_events: vec![],
            persisted_execution: None,
            tenant_lookups: Mutex::new(Vec::new()),
        });
        let validation_service = test_validation_service(execution_service.clone());

        let config = GrpcServerConfig {
            workspace_volume_limits: WorkspaceVolumeLimits::default(),
            addr: "127.0.0.1:0".parse().unwrap(),
            execution_service,
            validation_service,
            grpc_auth: None,
            attestation_service: None,
            tool_invocation_service: None,
            cortex_client: None,
            run_container_step_use_case: None,
            agent_service: None,
            stimulus_service: None,
            discovery_service: None,
            volume_service: None,
            output_handler_service: None,
            fsal: None,
            fuse_mount_client: None,
            workflow_definitions: None,
            readiness: vec![],
            state_services_use_case: None,
            run_image_build_use_case: None,
        };

        assert!(
            !has_field(&config),
            "output_handler_service should be None when not provided"
        );
    }

    /// aa ITEM-417: an agent's container that attests here gets a run's own
    /// session, so its calls hold no scope when its run cannot be read.
    #[tokio::test]
    async fn attest_agent_stores_a_runs_own_session() {
        use crate::domain::seal_session::{AttestingCredential, SealOperatorEscalation};
        use crate::infrastructure::seal::attestation::{
            AttestationRequest, AttestationResponse, AttestationService,
        };

        struct Attests(Mutex<Vec<AttestingCredential>>);
        #[async_trait]
        impl AttestationService for Attests {
            async fn attest_with_escalation(
                &self,
                request: AttestationRequest,
                _: Option<SealOperatorEscalation>,
            ) -> Result<AttestationResponse> {
                self.0.lock().unwrap().push(request.attested_by);
                Ok(AttestationResponse {
                    status: "success".to_string(),
                    security_token: "a-token".into(),
                    expires_at: "2026-12-25T00:00:00Z".to_string(),
                    session_id: None,
                })
            }
        }

        let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
            execution_id: ExecutionId::new(),
            stream_events: Vec::new(),
            persisted_execution: None,
            tenant_lookups: Mutex::new(Vec::new()),
        });
        let validation_service = test_validation_service(execution_service.clone());
        let attests = Arc::new(Attests(Mutex::new(Vec::new())));
        let mut service = AegisRuntimeService::new(execution_service, validation_service);
        service.attestation_service = Some(attests.clone());

        service
            .attest_agent(Request::new(AttestAgentRequest {
                agent_id: AgentId::new().0.to_string(),
                execution_id: ExecutionId::new().0.to_string(),
                container_id: "container-1".to_string(),
                public_key_pem: "a-key".to_string(),
                ..Default::default()
            }))
            .await
            .expect("the agent attests");

        assert_eq!(
            *attests.0.lock().unwrap(),
            vec![AttestingCredential::Issued]
        );
    }

    /// Regression: invoke_output_handler returned UNAVAILABLE because
    /// OutputHandlerService was never wired into the gRPC server. Verify that
    /// when the service IS attached, the handler does not return UNAVAILABLE.
    #[tokio::test]
    async fn invoke_output_handler_not_unavailable_when_service_wired() {
        use crate::application::output_handler_service::{
            OutputHandlerError, OutputHandlerService,
        };
        use crate::domain::output_handler::OutputHandlerConfig;

        struct StubOutputHandler;
        #[async_trait]
        impl OutputHandlerService for StubOutputHandler {
            async fn invoke(
                &self,
                _config: &OutputHandlerConfig,
                _final_output: &str,
                _parent_execution_id: Option<&ExecutionId>,
                _tenant_id: &TenantId,
                _intent: Option<&str>,
                _workflow_execution_id: Option<uuid::Uuid>,
            ) -> std::result::Result<Option<String>, OutputHandlerError> {
                Ok(Some("stub-result".to_string()))
            }
        }

        let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
            execution_id: ExecutionId::new(),
            stream_events: Vec::new(),
            persisted_execution: None,
            tenant_lookups: Mutex::new(Vec::new()),
        });
        let validation_service = test_validation_service(execution_service.clone());

        let service = AegisRuntimeService::new(execution_service, validation_service)
            .with_output_handler_service(Arc::new(StubOutputHandler));

        let exec_id = ExecutionId::new();
        let webhook_config = serde_json::json!({
            "type": "webhook",
            "url": "http://localhost:9999/hook",
            "method": "POST",
            "headers": {},
            "required": false
        });

        let result = service
            .invoke_output_handler(Request::new(InvokeOutputHandlerRequest {
                execution_id: exec_id.0.to_string(),
                tenant_id: TenantId::system().to_string(),
                final_output: "hello".to_string(),
                handler_config_json: webhook_config.to_string(),
                intent: None,
                workflow_execution_id: None,
            }))
            .await;

        match &result {
            Err(status) => {
                assert_ne!(
                    status.code(),
                    tonic::Code::Unavailable,
                    "invoke_output_handler must not return UNAVAILABLE when service is wired"
                );
            }
            Ok(resp) => {
                assert!(
                    resp.get_ref().success,
                    "invoke_output_handler should succeed with stub service"
                );
            }
        }
    }

    /// Regression: verify that WITHOUT the service wired, the handler returns
    /// UNAVAILABLE (the pre-fix behavior, guarding the error path).
    #[tokio::test]
    async fn invoke_output_handler_unavailable_without_service() {
        let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
            execution_id: ExecutionId::new(),
            stream_events: Vec::new(),
            persisted_execution: None,
            tenant_lookups: Mutex::new(Vec::new()),
        });
        let validation_service = test_validation_service(execution_service.clone());
        let service = AegisRuntimeService::new(execution_service, validation_service);

        let exec_id = ExecutionId::new();
        let webhook_config = serde_json::json!({
            "type": "webhook",
            "url": "http://localhost:9999/hook",
            "method": "POST",
            "headers": {},
            "required": false
        });

        let err = service
            .invoke_output_handler(Request::new(InvokeOutputHandlerRequest {
                execution_id: exec_id.0.to_string(),
                tenant_id: TenantId::system().to_string(),
                final_output: "hello".to_string(),
                handler_config_json: webhook_config.to_string(),
                intent: None,
                workflow_execution_id: None,
            }))
            .await
            .expect_err("invoke_output_handler should fail when service is not wired");

        assert_eq!(
            err.code(),
            tonic::Code::Unavailable,
            "should return UNAVAILABLE when output_handler_service is None"
        );
    }

    /// Regression: passing a workflow execution ID (instead of an agent execution
    /// ID) to InvokeOutputHandler caused `start_child_execution` to fail with
    /// "Parent execution not found". Empty execution_id must be accepted and
    /// treated as `None` (no parent), causing the output handler to spawn a
    /// standalone execution.
    #[tokio::test]
    async fn invoke_output_handler_accepts_empty_execution_id() {
        use crate::application::output_handler_service::{
            OutputHandlerError, OutputHandlerService,
        };
        use crate::domain::output_handler::OutputHandlerConfig;

        struct AssertNoParentHandler;
        #[async_trait]
        impl OutputHandlerService for AssertNoParentHandler {
            async fn invoke(
                &self,
                _config: &OutputHandlerConfig,
                _final_output: &str,
                parent_execution_id: Option<&ExecutionId>,
                _tenant_id: &TenantId,
                _intent: Option<&str>,
                _workflow_execution_id: Option<uuid::Uuid>,
            ) -> std::result::Result<Option<String>, OutputHandlerError> {
                assert!(
                    parent_execution_id.is_none(),
                    "empty execution_id in gRPC request must be passed as None to invoke()"
                );
                Ok(Some("ok".to_string()))
            }
        }

        let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
            execution_id: ExecutionId::new(),
            stream_events: Vec::new(),
            persisted_execution: None,
            tenant_lookups: Mutex::new(Vec::new()),
        });
        let validation_service = test_validation_service(execution_service.clone());
        let service = AegisRuntimeService::new(execution_service, validation_service)
            .with_output_handler_service(Arc::new(AssertNoParentHandler));

        let webhook_config = serde_json::json!({
            "type": "webhook",
            "url": "http://localhost:9999/hook",
            "method": "POST",
            "headers": {},
            "required": false
        });

        let result = service
            .invoke_output_handler(Request::new(InvokeOutputHandlerRequest {
                execution_id: String::new(), // empty — ContainerRun/ParallelAgents case
                tenant_id: TenantId::system().to_string(),
                final_output: "hello".to_string(),
                handler_config_json: webhook_config.to_string(),
                intent: None,
                workflow_execution_id: None,
            }))
            .await;

        match result {
            Ok(resp) => {
                assert!(
                    resp.get_ref().success,
                    "invoke_output_handler with empty execution_id should succeed"
                );
            }
            Err(status) => {
                panic!(
                    "invoke_output_handler with empty execution_id should not error: {:?}",
                    status
                );
            }
        }
    }

    /// AEGIS security-audits/015, D: the workflow execution id the worker
    /// sends (aegis-proto #41) reaches the output handler service, so a
    /// handler with no parent acts for that workflow's starter.
    #[tokio::test]
    async fn invoke_output_handler_passes_the_workflow_execution_id_it_is_sent() {
        use crate::application::output_handler_service::{
            OutputHandlerError, OutputHandlerService,
        };
        use crate::domain::output_handler::OutputHandlerConfig;

        struct RecordsWorkflow(Mutex<Vec<Option<uuid::Uuid>>>);
        #[async_trait]
        impl OutputHandlerService for RecordsWorkflow {
            async fn invoke(
                &self,
                _config: &OutputHandlerConfig,
                _final_output: &str,
                _parent_execution_id: Option<&ExecutionId>,
                _tenant_id: &TenantId,
                _intent: Option<&str>,
                workflow_execution_id: Option<uuid::Uuid>,
            ) -> std::result::Result<Option<String>, OutputHandlerError> {
                self.0.lock().unwrap().push(workflow_execution_id);
                Ok(Some("ok".to_string()))
            }
        }

        let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
            execution_id: ExecutionId::new(),
            stream_events: Vec::new(),
            persisted_execution: None,
            tenant_lookups: Mutex::new(Vec::new()),
        });
        let validation_service = test_validation_service(execution_service.clone());
        let handler = Arc::new(RecordsWorkflow(Mutex::new(Vec::new())));
        let service = AegisRuntimeService::new(execution_service, validation_service)
            .with_output_handler_service(handler.clone());
        let workflow_execution_id = uuid::Uuid::new_v4();

        for (sent, expected) in [
            (
                Some(workflow_execution_id.to_string()),
                Some(workflow_execution_id),
            ),
            (Some(String::new()), None),
            (None, None),
        ] {
            service
                .invoke_output_handler(Request::new(InvokeOutputHandlerRequest {
                    execution_id: String::new(),
                    tenant_id: TenantId::system().to_string(),
                    final_output: "hello".to_string(),
                    handler_config_json: serde_json::json!({
                        "type": "webhook",
                        "url": "http://localhost:9999/hook",
                        "method": "POST",
                        "headers": {},
                        "required": false
                    })
                    .to_string(),
                    intent: None,
                    workflow_execution_id: sent,
                }))
                .await
                .expect("the handler runs");
            assert_eq!(handler.0.lock().unwrap().pop(), Some(expected));
        }
    }

    /// Regression: when a valid agent execution ID is provided, it must be
    /// passed as `Some(&ExecutionId)` to the output handler service.
    #[tokio::test]
    async fn invoke_output_handler_passes_execution_id_when_present() {
        use crate::application::output_handler_service::{
            OutputHandlerError, OutputHandlerService,
        };
        use crate::domain::output_handler::OutputHandlerConfig;

        let expected_id = ExecutionId::new();
        let expected_id_clone = expected_id;

        struct AssertHasParentHandler {
            expected: ExecutionId,
        }
        #[async_trait]
        impl OutputHandlerService for AssertHasParentHandler {
            async fn invoke(
                &self,
                _config: &OutputHandlerConfig,
                _final_output: &str,
                parent_execution_id: Option<&ExecutionId>,
                _tenant_id: &TenantId,
                _intent: Option<&str>,
                _workflow_execution_id: Option<uuid::Uuid>,
            ) -> std::result::Result<Option<String>, OutputHandlerError> {
                let parent = parent_execution_id.expect(
                    "non-empty execution_id in gRPC request must be passed as Some to invoke()",
                );
                assert_eq!(
                    *parent, self.expected,
                    "execution_id must match the value from the gRPC request"
                );
                Ok(Some("ok".to_string()))
            }
        }

        let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
            execution_id: ExecutionId::new(),
            stream_events: Vec::new(),
            persisted_execution: None,
            tenant_lookups: Mutex::new(Vec::new()),
        });
        let validation_service = test_validation_service(execution_service.clone());
        let service = AegisRuntimeService::new(execution_service, validation_service)
            .with_output_handler_service(Arc::new(AssertHasParentHandler {
                expected: expected_id_clone,
            }));

        let webhook_config = serde_json::json!({
            "type": "webhook",
            "url": "http://localhost:9999/hook",
            "method": "POST",
            "headers": {},
            "required": false
        });

        let result = service
            .invoke_output_handler(Request::new(InvokeOutputHandlerRequest {
                execution_id: expected_id.0.to_string(),
                tenant_id: TenantId::system().to_string(),
                final_output: "hello".to_string(),
                handler_config_json: webhook_config.to_string(),
                intent: None,
                workflow_execution_id: None,
            }))
            .await;

        match result {
            Ok(resp) => {
                assert!(
                    resp.get_ref().success,
                    "invoke_output_handler with valid execution_id should succeed"
                );
            }
            Err(status) => {
                panic!(
                    "invoke_output_handler with valid execution_id should not error: {:?}",
                    status
                );
            }
        }
    }

    /// Regression: FsalGrpcService was defined but never registered with the tonic
    /// server. The FUSE daemon connected to the orchestrator's FsalService endpoint
    /// and received connection refused, preventing volume mounts for ContainerStep
    /// executions. GrpcServerConfig must expose a `fsal` field so that
    /// start_grpc_server can register FsalServiceServer when it is Some.
    #[test]
    fn test_grpc_server_config_includes_fsal_field() {
        let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
            execution_id: ExecutionId::new(),
            stream_events: Vec::new(),
            persisted_execution: None,
            tenant_lookups: Mutex::new(Vec::new()),
        });
        let validation_service = test_validation_service(execution_service.clone());

        // Constructing GrpcServerConfig with fsal: None must compile and the field
        // must be accessible. This proves the field exists on the struct.
        let config = GrpcServerConfig {
            workspace_volume_limits: WorkspaceVolumeLimits::default(),
            addr: "127.0.0.1:0".parse().unwrap(),
            execution_service,
            validation_service,
            grpc_auth: None,
            attestation_service: None,
            tool_invocation_service: None,
            cortex_client: None,
            run_container_step_use_case: None,
            agent_service: None,
            stimulus_service: None,
            discovery_service: None,
            volume_service: None,
            output_handler_service: None,
            fsal: None,
            fuse_mount_client: None,
            workflow_definitions: None,
            readiness: vec![],
            state_services_use_case: None,
            run_image_build_use_case: None,
        };
        assert!(
            config.fsal.is_none(),
            "GrpcServerConfig.fsal must be accessible and must be None when not provided"
        );
    }

    fn sync_request(
        execution_id: &str,
        volume_id: &str,
        workflow_execution_id: &str,
    ) -> ProtoSyncReq {
        ProtoSyncReq {
            execution_id: execution_id.to_string(),
            volume_id: volume_id.to_string(),
            workflow_execution_id: workflow_execution_id.to_string(),
            request_id: uuid::Uuid::new_v4().to_string(),
        }
    }

    /// The worker sends a step again unless the answer is
    /// `FAILED_PRECONDITION`: a step whose files are not stored, or may be
    /// missing, is not.
    #[test]
    fn a_step_whose_files_may_be_missing_is_not_sent_again() {
        for error in [
            RunContainerStepError::FilesMayBeMissing("its files".to_string()),
            RunContainerStepError::NotStored("its files".to_string()),
        ] {
            let status = container_step_status(error);
            assert_eq!(status.code(), tonic::Code::FailedPrecondition);
            assert_eq!(status.message(), "its files");
        }
    }

    /// **A Sync that names no volume, or no execution, is refused**
    /// `InvalidArgument`, as every other FSAL call is.
    #[test]
    fn a_sync_that_names_no_volume_or_execution_is_refused() {
        let id = uuid::Uuid::new_v4().to_string();
        for req in [
            sync_request(&id, "", ""),
            sync_request(&id, "not-a-uuid", ""),
            sync_request("", &id, ""),
        ] {
            assert_eq!(
                sync_target(&req)
                    .expect_err("a malformed sync was answered")
                    .code(),
                tonic::Code::InvalidArgument,
                "{req:?}"
            );
        }
    }

    /// Regression: `resolve_fsal_execution_id` must accept an empty
    /// `execution_id` when `workflow_execution_id` is populated (workflow-owned
    /// volumes send `HandleExecutionContext::Workflow` which has no execution_id).
    /// Before this fix every FSAL handler called `parse_uuid_field` on
    /// `execution_id`, which returned `InvalidArgument` on the empty string.
    #[test]
    fn test_resolve_fsal_execution_id_empty_with_workflow() {
        let wf_id = uuid::Uuid::new_v4().to_string();

        // Empty execution_id + populated workflow_execution_id => nil sentinel
        let result = resolve_fsal_execution_id("", &wf_id);
        assert!(
            result.is_ok(),
            "should accept empty execution_id when workflow_execution_id is set"
        );
        assert_eq!(
            result.unwrap().0,
            uuid::Uuid::nil(),
            "sentinel must be the nil UUID"
        );
    }

    /// Regression: both fields empty must still be rejected.
    #[test]
    fn test_resolve_fsal_execution_id_both_empty_rejected() {
        let result = resolve_fsal_execution_id("", "");
        assert!(
            result.is_err(),
            "must reject when both execution_id and workflow_execution_id are empty"
        );
        let status = result.unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
    }

    /// Regression — residual tenant-isolation leak (ADR-097): the gRPC
    /// `query_cortex_patterns` and `store_cortex_pattern` handlers used to
    /// forward `req.tenant_id` to the Cortex client without validating it
    /// against the authenticated identity. Any caller could read or write
    /// patterns belonging to a different tenant by setting `req.tenant_id`
    /// to any string. The fix derives the authenticated tenant via
    /// `tenant_id_from_request` and rejects mismatches with
    /// `permission_denied` unless the caller is a delegating service account.
    mod cortex_proxy_tenant_isolation {
        use super::*;
        use crate::domain::iam::{
            IamError, IdentityKind, IdentityProvider, IdentityRealm, RealmKind, UserIdentity,
            ValidatedIdentityToken, ZaruTier,
        };

        pub(super) struct StaticIdentityProvider {
            pub(super) identity: UserIdentity,
        }

        #[async_trait]
        impl IdentityProvider for StaticIdentityProvider {
            async fn validate_token(
                &self,
                _raw_jwt: &str,
            ) -> std::result::Result<ValidatedIdentityToken, IamError> {
                Ok(ValidatedIdentityToken {
                    identity: self.identity.clone(),
                    issued_at: Utc::now(),
                    expires_at: Utc::now() + chrono::Duration::minutes(10),
                    raw_claims: serde_json::json!({}),
                })
            }
            fn resolve_tier(
                &self,
                _token: &ValidatedIdentityToken,
            ) -> std::result::Result<ZaruTier, IamError> {
                Ok(ZaruTier::Free)
            }
            fn resolve_role(
                &self,
                _token: &ValidatedIdentityToken,
            ) -> std::result::Result<crate::domain::iam::AegisRole, IamError> {
                Err(IamError::MissingClaim {
                    claim: "aegis_role".to_string(),
                })
            }
            fn known_realms(&self) -> Vec<IdentityRealm> {
                vec![IdentityRealm {
                    realm_slug: "zaru-consumer".to_string(),
                    issuer_url: "https://auth.test/realms/zaru-consumer".to_string(),
                    jwks_uri: "https://auth.test/realms/zaru-consumer/jwks".to_string(),
                    audience: "zaru-client".to_string(),
                    realm_kind: RealmKind::Consumer,
                }]
            }
        }

        pub(super) fn tenant_a_identity() -> UserIdentity {
            let tenant_a =
                TenantId::for_consumer_user("user-a-sub").expect("tenant A construction");
            UserIdentity {
                sub: "user-a-sub".to_string(),
                realm_slug: "zaru-consumer".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::ConsumerUser {
                    zaru_tier: ZaruTier::Free,
                    tenant_id: tenant_a,
                },
            }
        }

        fn build_service_with_auth() -> AegisRuntimeService {
            build_service_as(tenant_a_identity())
        }

        fn build_service_as(identity: UserIdentity) -> AegisRuntimeService {
            let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
                execution_id: ExecutionId::new(),
                stream_events: Vec::new(),
                persisted_execution: None,
                tenant_lookups: Mutex::new(Vec::new()),
            });
            let validation_service = test_validation_service(execution_service.clone());
            let auth = GrpcIamAuthInterceptor::new(
                Arc::new(StaticIdentityProvider { identity }),
                &crate::domain::node_config::GrpcAuthConfig {
                    enabled: true,
                    exempt_methods: vec![],
                },
            );
            AegisRuntimeService::new(execution_service, validation_service).with_grpc_auth(auth)
        }

        fn make_request<T>(payload: T) -> Request<T> {
            let mut req = Request::new(payload);
            req.metadata_mut()
                .insert("authorization", "Bearer test-token".parse().unwrap());
            req
        }

        fn worker_identity() -> UserIdentity {
            UserIdentity {
                sub: "worker".to_string(),
                realm_slug: "aegis-system".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::ServiceAccount {
                    client_id: "aegis-temporal-worker".to_string(),
                },
            }
        }

        fn a_query(tenant_id: &str) -> QueryCortexPatternsRequest {
            QueryCortexPatternsRequest {
                error_signature: "sig".to_string(),
                error_type: None,
                limit: None,
                min_success_score: None,
                tenant_id: tenant_id.to_string(),
            }
        }

        fn a_pattern(tenant_id: &str) -> StoreCortexPatternRequest {
            StoreCortexPatternRequest {
                error_signature: "sig".to_string(),
                error_type: "type".to_string(),
                error_message: "msg".to_string(),
                solution_approach: "approach".to_string(),
                solution_code: None,
                agent_id: None,
                tags: vec![],
                tenant_id: tenant_id.to_string(),
            }
        }

        fn naming<T>(tenant: &str, payload: T) -> Request<T> {
            let mut request = make_request(payload);
            if !tenant.is_empty() {
                request
                    .metadata_mut()
                    .insert("x-tenant-id", tenant.parse().unwrap());
            }
            request
        }

        /// A service account reads and stores patterns for a tenant it names,
        /// in the request or in the header, and for no other.
        #[tokio::test]
        async fn a_service_account_names_the_tenant_of_a_pattern() {
            let service = build_service_as(worker_identity());
            for (body, header, refused) in [
                ("", "", true),
                ("Not A Tenant", "", true),
                ("", "Not A Tenant", true),
                ("acme", "", false),
                ("", "acme", false),
            ] {
                let query = service
                    .query_cortex_patterns(naming(header, a_query(body)))
                    .await
                    .err();
                let store = service
                    .store_cortex_pattern(naming(header, a_pattern(body)))
                    .await
                    .err();
                let expected = refused.then_some(tonic::Code::InvalidArgument);
                for (call, answer) in [("query", query), ("store", store)] {
                    assert_eq!(
                        answer.map(|e| e.code()),
                        expected,
                        "{call}, body {body:?}, header {header:?}"
                    );
                }
            }
        }

        /// The tenant that goes on to Cortex.
        #[tokio::test]
        async fn a_pattern_goes_to_the_tenant_named_or_the_callers_own() {
            let own = TenantId::for_consumer_user("user-a-sub")
                .unwrap()
                .to_string();
            for (identity, body, header, tenant) in [
                (worker_identity(), "acme", "", "acme"),
                (worker_identity(), "", "acme", "acme"),
                (worker_identity(), "acme", "other", "acme"),
                (tenant_a_identity(), "", "", own.as_str()),
                (tenant_a_identity(), "", "acme", own.as_str()),
            ] {
                let service = build_service_as(identity);
                let request = naming(header, a_query(body));
                let auth = service
                    .authorize(&request, "QueryCortexPatterns")
                    .await
                    .unwrap();
                let named = AegisRuntimeService::pattern_tenant(auth, &request, body).unwrap();
                assert_eq!(named, tenant, "body {body:?}, header {header:?}");
            }
        }

        #[tokio::test]
        async fn query_cortex_patterns_rejects_cross_tenant_request() {
            let service = build_service_with_auth();
            let foreign_tenant = TenantId::for_consumer_user("user-b-sub")
                .expect("tenant B construction")
                .to_string();

            let request = make_request(QueryCortexPatternsRequest {
                error_signature: "sig".to_string(),
                error_type: Some("type".to_string()),
                limit: Some(10),
                min_success_score: Some(0.0),
                tenant_id: foreign_tenant,
            });

            let err = service
                .query_cortex_patterns(request)
                .await
                .expect_err("cross-tenant tenant_id must be rejected");
            assert_eq!(
                err.code(),
                tonic::Code::PermissionDenied,
                "expected PermissionDenied (tenant mismatch), got {:?}",
                err.code()
            );
        }

        #[tokio::test]
        async fn store_cortex_pattern_rejects_cross_tenant_request() {
            let service = build_service_with_auth();
            let foreign_tenant = TenantId::for_consumer_user("user-b-sub")
                .expect("tenant B construction")
                .to_string();

            let request = make_request(StoreCortexPatternRequest {
                error_signature: "sig".to_string(),
                error_type: "type".to_string(),
                error_message: "msg".to_string(),
                solution_approach: "approach".to_string(),
                solution_code: Some("code".to_string()),
                agent_id: Some(uuid::Uuid::new_v4().to_string()),
                tags: vec![],
                tenant_id: foreign_tenant,
            });

            let err = service
                .store_cortex_pattern(request)
                .await
                .expect_err("cross-tenant tenant_id must be rejected");
            assert_eq!(
                err.code(),
                tonic::Code::PermissionDenied,
                "expected PermissionDenied (tenant mismatch), got {:?}",
                err.code()
            );
        }

        /// AEGIS DEC-42 clause 3: with a Cortex service running, both calls
        /// reach it, as the caller's own tenant, and its answer comes back.
        /// Clause 4: with none, a query finds nothing and a store does
        /// nothing, and neither is an error.
        #[tokio::test]
        async fn both_pattern_calls_reach_a_running_cortex_and_do_nothing_without_one() {
            use crate::infrastructure::aegis_cortex_proto::cortex_service_server::CortexServiceServer;
            use crate::infrastructure::cortex_client::cortex_bearer_tests::RecordingCortex;

            let query = || {
                make_request(QueryCortexPatternsRequest {
                    error_signature: "sig".to_string(),
                    error_type: Some("type".to_string()),
                    limit: Some(10),
                    min_success_score: Some(0.5),
                    tenant_id: String::new(),
                })
            };
            let store = || {
                make_request(StoreCortexPatternRequest {
                    error_signature: "sig".to_string(),
                    error_type: "type".to_string(),
                    error_message: "msg".to_string(),
                    solution_approach: "approach".to_string(),
                    solution_code: Some("code".to_string()),
                    agent_id: None,
                    tags: vec!["rust".to_string()],
                    tenant_id: String::new(),
                })
            };

            let memoryless = build_service_with_auth();
            let found = memoryless.query_cortex_patterns(query()).await;
            assert!(found.expect("answered").into_inner().patterns.is_empty());
            let stored = memoryless.store_cortex_pattern(store()).await;
            assert_eq!(stored.expect("answered").into_inner().pattern_id, "");

            let cortex = RecordingCortex::default();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let served = CortexServiceServer::new(cortex.clone());
            tokio::spawn(async move {
                let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
                let _ = tonic::transport::Server::builder()
                    .add_service(served)
                    .serve_with_incoming(incoming)
                    .await;
            });
            let client =
                crate::infrastructure::CortexGrpcClient::new(format!("http://{addr}"), None)
                    .expect("a well-formed address");
            assert!(client.ask().await, "the stand-in Cortex does not answer");
            let service = build_service_with_auth().with_cortex(Arc::new(client));

            let found = service.query_cortex_patterns(query()).await;
            found.expect("the query is answered");
            let stored = service.store_cortex_pattern(store()).await;
            assert_eq!(
                stored
                    .expect("the store is answered")
                    .into_inner()
                    .pattern_id,
                "pattern-1"
            );

            let own = TenantId::for_consumer_user("user-a-sub")
                .expect("tenant A construction")
                .to_string();
            let queried = cortex.queried.lock().unwrap();
            assert_eq!(queried.len(), 1, "{queried:?}");
            assert_eq!(queried[0].error_signature, "sig");
            assert_eq!(queried[0].tenant_id, own);
            let stored = cortex.stored.lock().unwrap();
            assert_eq!(stored.len(), 1, "{stored:?}");
            assert_eq!(stored[0].solution_approach, "approach");
            assert_eq!(stored[0].tenant_id, own);
        }
    }

    /// security-audits/016: `invoke_output_handler` was the one AegisRuntime
    /// method that never authorized its caller, and it took the tenant to run
    /// an output handler in from the request body. It is now callable only by
    /// a service account, in the tenant that account delegates to.
    mod invoke_output_handler_auth {
        use super::cortex_proxy_tenant_isolation::StaticIdentityProvider;
        use super::*;
        use crate::application::output_handler_service::{
            OutputHandlerError, OutputHandlerService,
        };
        use crate::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
        use crate::domain::output_handler::OutputHandlerConfig;

        /// Records the tenant each dispatch was made in.
        #[derive(Default)]
        struct RecordingOutputHandler {
            tenants: Mutex<Vec<String>>,
        }

        #[async_trait]
        impl OutputHandlerService for RecordingOutputHandler {
            async fn invoke(
                &self,
                _config: &OutputHandlerConfig,
                _final_output: &str,
                _parent_execution_id: Option<&ExecutionId>,
                tenant_id: &TenantId,
                _intent: Option<&str>,
                _workflow_execution_id: Option<uuid::Uuid>,
            ) -> std::result::Result<Option<String>, OutputHandlerError> {
                self.tenants.lock().unwrap().push(tenant_id.to_string());
                Ok(Some("dispatched".to_string()))
            }
        }

        fn worker_service_account() -> UserIdentity {
            UserIdentity {
                sub: "service-account-aegis-temporal-worker".to_string(),
                realm_slug: "aegis-system".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::ServiceAccount {
                    client_id: "aegis-temporal-worker".to_string(),
                },
            }
        }

        fn consumer_user() -> UserIdentity {
            UserIdentity {
                sub: "user-a-sub".to_string(),
                realm_slug: "zaru-consumer".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::ConsumerUser {
                    zaru_tier: ZaruTier::Free,
                    tenant_id: TenantId::for_consumer_user("user-a-sub").expect("consumer tenant"),
                },
            }
        }

        fn service_with_auth(
            caller: UserIdentity,
        ) -> (AegisRuntimeService, Arc<RecordingOutputHandler>) {
            let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
                execution_id: ExecutionId::new(),
                stream_events: Vec::new(),
                persisted_execution: None,
                tenant_lookups: Mutex::new(Vec::new()),
            });
            let validation_service = test_validation_service(execution_service.clone());
            let auth = GrpcIamAuthInterceptor::new(
                Arc::new(StaticIdentityProvider { identity: caller }),
                &crate::domain::node_config::GrpcAuthConfig {
                    enabled: true,
                    exempt_methods: vec![],
                },
            );
            let handler = Arc::new(RecordingOutputHandler::default());
            let service = AegisRuntimeService::new(execution_service, validation_service)
                .with_grpc_auth(auth)
                .with_output_handler_service(handler.clone());
            (service, handler)
        }

        fn body(tenant_id: &str) -> InvokeOutputHandlerRequest {
            InvokeOutputHandlerRequest {
                execution_id: String::new(),
                tenant_id: tenant_id.to_string(),
                final_output: "hello".to_string(),
                handler_config_json: serde_json::json!({
                    "type": "webhook",
                    "url": "http://localhost:9999/hook",
                    "method": "POST",
                    "headers": {},
                    "required": false
                })
                .to_string(),
                intent: None,
                workflow_execution_id: None,
            }
        }

        fn with_token(
            mut request: Request<InvokeOutputHandlerRequest>,
            delegated_tenant: Option<&str>,
        ) -> Request<InvokeOutputHandlerRequest> {
            request
                .metadata_mut()
                .insert("authorization", "Bearer test-token".parse().unwrap());
            if let Some(tenant) = delegated_tenant {
                request
                    .metadata_mut()
                    .insert("x-tenant-id", tenant.parse().unwrap());
            }
            request
        }

        #[tokio::test]
        async fn invoke_output_handler_without_a_token_is_unauthenticated() {
            let (service, handler) = service_with_auth(worker_service_account());

            let result = service
                .invoke_output_handler(Request::new(body("tenant-a")))
                .await;

            let code = result.as_ref().err().map(|status| status.code());
            assert_eq!(
                code,
                Some(tonic::Code::Unauthenticated),
                "a call with no token must be refused as unauthenticated"
            );
            assert!(handler.tenants.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn a_non_service_account_is_refused() {
            let (service, handler) = service_with_auth(consumer_user());
            let own_tenant = TenantId::for_consumer_user("user-a-sub")
                .expect("consumer tenant")
                .to_string();

            let result = service
                .invoke_output_handler(with_token(Request::new(body(&own_tenant)), None))
                .await;

            let code = result.as_ref().err().map(|status| status.code());
            assert_eq!(
                code,
                Some(tonic::Code::PermissionDenied),
                "a caller other than a service account must be refused, even in its own tenant"
            );
            assert!(handler.tenants.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn a_body_tenant_differing_from_the_delegated_tenant_is_refused() {
            let (service, handler) = service_with_auth(worker_service_account());

            let result = service
                .invoke_output_handler(with_token(Request::new(body("tenant-b")), Some("tenant-a")))
                .await;

            let code = result.as_ref().err().map(|status| status.code());
            assert_eq!(
                code,
                Some(tonic::Code::PermissionDenied),
                "a body tenant other than the delegated tenant must be refused"
            );
            assert!(handler.tenants.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn the_worker_service_account_still_invokes_for_its_delegated_tenant() {
            let (service, handler) = service_with_auth(worker_service_account());

            let response = service
                .invoke_output_handler(with_token(Request::new(body("tenant-a")), Some("tenant-a")))
                .await
                .expect("the worker's call, as it sends it today, must still be served");

            assert!(response.get_ref().success);
            assert_eq!(
                *handler.tenants.lock().unwrap(),
                vec!["tenant-a".to_string()],
                "the handler must run in the delegated tenant"
            );
        }
    }

    /// aegis-architecture ITEM-104 (ADR-087 D6): the files a request brings
    /// are in the new workspace before `CreateWorkspaceVolume` answers, they
    /// stay inside it, and a workspace that cannot take them is not kept.
    mod workspace_initial_files {
        use super::*;
        use crate::application::volume_manager::StandardVolumeService;
        use crate::domain::events::StorageEvent;
        use crate::domain::fsal::{AegisFSAL, EventPublisher};
        use crate::infrastructure::repositories::InMemoryVolumeRepository;
        use crate::infrastructure::storage::LocalHostStorageProvider;
        use std::collections::HashMap;
        use std::path::PathBuf;

        struct NoEvents;

        #[async_trait]
        impl EventPublisher for NoEvents {
            async fn publish_storage_event(&self, _: StorageEvent) {}
        }

        /// A node whose volumes are directories of this machine.
        struct Node {
            dir: tempfile::TempDir,
            service: AegisRuntimeService,
        }

        impl Node {
            fn new() -> Self {
                let dir = tempfile::tempdir().unwrap();
                let storage = Arc::new(LocalHostStorageProvider::new(dir.path()).unwrap());
                let volumes = Arc::new(InMemoryVolumeRepository::new());
                let volume_service = StandardVolumeService::new(
                    volumes.clone(),
                    storage.clone(),
                    Arc::new(EventBus::new(8)),
                    "http://localhost:8888".to_string(),
                    "local_host",
                )
                .unwrap();
                let fsal = AegisFSAL::new(
                    storage,
                    volumes,
                    Arc::new(parking_lot::RwLock::new(HashMap::new())),
                    Arc::new(NoEvents),
                );
                let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
                    execution_id: ExecutionId::new(),
                    stream_events: Vec::new(),
                    persisted_execution: None,
                    tenant_lookups: Mutex::new(Vec::new()),
                });
                let validation_service = test_validation_service(execution_service.clone());
                let service = AegisRuntimeService::new(execution_service, validation_service)
                    .with_volume_service(Arc::new(volume_service))
                    .with_fsal(Arc::new(fsal));
                Self { dir, service }
            }

            async fn create(
                &self,
                files: &[(&str, &[u8])],
            ) -> std::result::Result<CreateWorkspaceVolumeResponse, Status> {
                self.service
                    .create_workspace_volume(Request::new(CreateWorkspaceVolumeRequest {
                        workflow_execution_id: uuid::Uuid::new_v4().to_string(),
                        tenant_id: "tenant-a".to_string(),
                        ttl_hours: 1,
                        size_limit_mb: 1,
                        initial_files: files
                            .iter()
                            .map(|(path, contents)| (path.to_string(), contents.to_vec()))
                            .collect(),
                    }))
                    .await
                    .map(Response::into_inner)
            }

            fn volumes(&self) -> PathBuf {
                self.dir.path().join("aegis/volumes/tenant-a")
            }

            /// How many volumes the node's storage holds.
            fn kept(&self) -> usize {
                std::fs::read_dir(self.volumes()).map_or(0, |entries| entries.count())
            }
        }

        #[tokio::test]
        async fn a_new_workspace_holds_the_files_its_request_brought() {
            let node = Node::new();
            let inputs = br#"{"city":"K\u00f6ln","n":3}"#;

            let created = node
                .create(&[("params.json", inputs), ("data/empty.txt", b"")])
                .await
                .unwrap();

            let volume = node.volumes().join(&created.volume_id);
            assert_eq!(std::fs::read(volume.join("params.json")).unwrap(), inputs);
            assert_eq!(std::fs::read(volume.join("data/empty.txt")).unwrap(), b"");
        }

        #[tokio::test]
        async fn a_path_that_leaves_the_workspace_is_refused_before_a_volume_is_made() {
            for path in [
                "../params.json",
                "a/../../b",
                "%2e%2e/b",
                "..\\b",
                "",
                "/",
                ".",
            ] {
                let node = Node::new();

                let refused = node.create(&[(path, b"{}")]).await.unwrap_err();

                assert_eq!(refused.code(), tonic::Code::InvalidArgument, "{path:?}");
                assert_eq!(node.kept(), 0, "{path:?}");
            }
        }

        #[tokio::test]
        async fn two_names_of_one_file_are_refused() {
            let node = Node::new();

            let refused = node
                .create(&[("params.json", b"1"), ("./params.json", b"2")])
                .await
                .unwrap_err();

            assert_eq!(refused.code(), tonic::Code::InvalidArgument);
            assert_eq!(node.kept(), 0);
        }

        #[tokio::test]
        async fn a_workspace_too_small_for_its_files_is_refused_and_not_kept() {
            let node = Node::new();
            let too_large = vec![b'x'; 1024 * 1024 + 1];

            let refused = node
                .create(&[("params.json", too_large.as_slice())])
                .await
                .unwrap_err();

            assert_eq!(refused.code(), tonic::Code::ResourceExhausted);
            assert_eq!(node.kept(), 0);
        }
    }

    /// ITEM-73: `CreateWorkspaceVolume`, `DestroyWorkspaceVolume` and
    /// `StopStateServices` acted on the tenant or volume a request named for
    /// any authenticated caller. Only the workflow worker's service account
    /// calls them; any other identity is refused before anything is created,
    /// unmounted or removed, and a workspace volume is torn down only for the
    /// workflow execution that owns it.
    mod workspace_volume_and_state_services_auth {
        use super::cortex_proxy_tenant_isolation::StaticIdentityProvider;
        use super::*;
        use crate::application::volume_manager::VolumeService;
        use crate::domain::agent::VolumeSpec;
        use crate::domain::execution::ExecutionId;
        use crate::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
        use crate::domain::runtime::InstanceId;
        use crate::domain::volume::{
            AccessMode, FilerEndpoint, StorageClass, Volume, VolumeBackend, VolumeId, VolumeMount,
            VolumeOwnership,
        };
        use std::path::PathBuf;

        fn worker_service_account() -> UserIdentity {
            UserIdentity {
                sub: "service-account-aegis-temporal-worker".to_string(),
                realm_slug: "aegis-system".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::ServiceAccount {
                    client_id: "aegis-temporal-worker".to_string(),
                },
            }
        }

        fn consumer_user() -> UserIdentity {
            UserIdentity {
                sub: "user-a-sub".to_string(),
                realm_slug: "zaru-consumer".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::ConsumerUser {
                    zaru_tier: ZaruTier::Free,
                    tenant_id: TenantId::for_consumer_user("user-a-sub").expect("consumer tenant"),
                },
            }
        }

        /// One workspace volume, owned by `owner`; nothing else is served.
        struct OneVolume {
            volume: Volume,
        }

        #[async_trait]
        impl VolumeService for OneVolume {
            async fn create_volume(
                &self,
                _: String,
                _: TenantId,
                _: StorageClass,
                _: u64,
                _: VolumeOwnership,
            ) -> anyhow::Result<VolumeId> {
                anyhow::bail!("not in this test")
            }
            async fn get_volume(&self, id: VolumeId) -> anyhow::Result<Volume> {
                if self.volume.id == id {
                    Ok(self.volume.clone())
                } else {
                    anyhow::bail!("volume {id} not found")
                }
            }
            async fn list_volumes_by_tenant(&self, _: TenantId) -> anyhow::Result<Vec<Volume>> {
                Ok(vec![])
            }
            async fn list_volumes_by_ownership(
                &self,
                _: &VolumeOwnership,
            ) -> anyhow::Result<Vec<Volume>> {
                Ok(vec![])
            }
            async fn attach_volume(
                &self,
                _: VolumeId,
                _: InstanceId,
                _: PathBuf,
                _: AccessMode,
            ) -> anyhow::Result<VolumeMount> {
                anyhow::bail!("not in this test")
            }
            async fn detach_volume(&self, _: VolumeId, _: InstanceId) -> anyhow::Result<()> {
                anyhow::bail!("not in this test")
            }
            async fn delete_volume(&self, _: VolumeId) -> anyhow::Result<()> {
                anyhow::bail!("not in this test")
            }
            async fn get_volume_usage(&self, _: VolumeId) -> anyhow::Result<u64> {
                anyhow::bail!("not in this test")
            }
            async fn cleanup_expired_volumes(&self) -> anyhow::Result<usize> {
                Ok(0)
            }
            async fn create_volumes_for_execution(
                &self,
                _: ExecutionId,
                _: TenantId,
                _: &[VolumeSpec],
                _: &str,
            ) -> anyhow::Result<Vec<Volume>> {
                anyhow::bail!("not in this test")
            }
            async fn persist_external_volume(
                &self,
                _: VolumeId,
                _: String,
                _: TenantId,
                _: String,
                _: u64,
                _: VolumeOwnership,
            ) -> anyhow::Result<()> {
                Ok(())
            }
        }

        fn workspace_volume(owner: uuid::Uuid) -> Volume {
            Volume::new(
                format!("workspace-{owner}"),
                TenantId::from_realm_slug("tenant-b").expect("tenant slug"),
                StorageClass::ephemeral_hours(1),
                VolumeBackend::SeaweedFS {
                    filer_endpoint: FilerEndpoint::new("http://filer:8888").unwrap(),
                    remote_path: "/aegis/volumes/tenant-b/v".to_string(),
                },
                256 * 1024 * 1024,
                VolumeOwnership::WorkflowExecution {
                    workflow_execution_id: owner,
                },
            )
            .unwrap()
        }

        fn service(caller: UserIdentity, volume: Option<Volume>) -> AegisRuntimeService {
            let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
                execution_id: ExecutionId::new(),
                stream_events: Vec::new(),
                persisted_execution: None,
                tenant_lookups: Mutex::new(Vec::new()),
            });
            let validation_service = test_validation_service(execution_service.clone());
            let auth = GrpcIamAuthInterceptor::new(
                Arc::new(StaticIdentityProvider { identity: caller }),
                &crate::domain::node_config::GrpcAuthConfig {
                    enabled: true,
                    exempt_methods: vec![],
                },
            );
            let service = AegisRuntimeService::new(execution_service, validation_service)
                .with_grpc_auth(auth);
            match volume {
                Some(volume) => service.with_volume_service(Arc::new(OneVolume { volume })),
                None => service,
            }
        }

        fn with_token<T>(body: T) -> Request<T> {
            let mut request = Request::new(body);
            request
                .metadata_mut()
                .insert("authorization", "Bearer test-token".parse().unwrap());
            request
        }

        fn code<T>(result: &std::result::Result<Response<T>, Status>) -> Option<tonic::Code> {
            result.as_ref().err().map(|status| status.code())
        }

        #[tokio::test]
        async fn a_user_creating_a_workspace_volume_in_another_tenant_is_refused() {
            let service = service(consumer_user(), None);
            let result = service
                .create_workspace_volume(with_token(CreateWorkspaceVolumeRequest {
                    workflow_execution_id: uuid::Uuid::new_v4().to_string(),
                    tenant_id: "tenant-b".to_string(),
                    ..Default::default()
                }))
                .await;
            assert_eq!(code(&result), Some(tonic::Code::PermissionDenied));
        }

        /// The five calls that carry out a step of a run, each for a run the
        /// request names, and what `caller` is answered.
        async fn step_calls(
            caller: fn() -> UserIdentity,
        ) -> Vec<(&'static str, Option<tonic::Code>)> {
            let run = uuid::Uuid::new_v4().to_string();
            let service = service(caller(), None);
            vec![
                (
                    "ExecuteContainerRun",
                    code(
                        &service
                            .execute_container_run(with_token(ExecuteContainerRunRequest {
                                execution_id: run.clone(),
                                state_name: "BUILD".to_string(),
                                ..Default::default()
                            }))
                            .await,
                    ),
                ),
                (
                    "RunRepositoryAction",
                    code(
                        &service
                            .run_repository_action(with_token(RunRepositoryActionRequest {
                                workflow_execution_id: run.clone(),
                                action: "land".to_string(),
                                ..Default::default()
                            }))
                            .await,
                    ),
                ),
                (
                    "RunHostAction",
                    code(
                        &service
                            .run_host_action(with_token(
                                crate::infrastructure::aegis_runtime_proto::RunHostActionRequest {
                                    workflow_execution_id: run.clone(),
                                    action: "host_state_plan".to_string(),
                                    args_json: "{}".to_string(),
                                    ..Default::default()
                                },
                            ))
                            .await,
                    ),
                ),
                (
                    "RunImageGenerate",
                    code(
                        &service
                            .run_image_generate(with_token(RunImageGenerateRequest {
                                workflow_execution_id: run.clone(),
                                ..Default::default()
                            }))
                            .await,
                    ),
                ),
                (
                    "RunImageBuild",
                    code(
                        &service
                            .run_image_build(with_token(RunImageBuildRequest {
                                workflow_execution_id: run.clone(),
                                state_name: "BUILD".to_string(),
                                ..Default::default()
                            }))
                            .await,
                    ),
                ),
            ]
        }

        /// A step is carried out by the worker, for the run it belongs to; a
        /// person starts, answers and cancels runs, and carries out no step.
        #[tokio::test]
        async fn a_person_carrying_out_a_step_of_a_run_is_refused() {
            for (call, answer) in step_calls(consumer_user).await {
                assert_eq!(answer, Some(tonic::Code::PermissionDenied), "{call}");
            }
        }

        #[tokio::test]
        async fn the_worker_may_carry_out_a_step_of_a_run() {
            for (call, answer) in step_calls(worker_service_account).await {
                assert_ne!(answer, Some(tonic::Code::PermissionDenied), "{call}");
            }
        }

        /// A container step that names its run by text that is no id is
        /// refused, naming the field; one that names none, or a run that can
        /// be read, is read whole and reaches the node's step runner, which
        /// this service has none of (aegis-architecture ITEM-632).
        #[tokio::test]
        async fn a_container_step_naming_a_run_that_cannot_be_read_is_refused() {
            let service = service(worker_service_account(), None);
            let step = |workflow_execution_id: &str| {
                with_token(ExecuteContainerRunRequest {
                    execution_id: uuid::Uuid::new_v4().to_string(),
                    state_name: "BUILD".to_string(),
                    workflow_execution_id: workflow_execution_id.to_string(),
                    ..Default::default()
                })
            };

            let refused = service
                .execute_container_run(step("deploy-6c1f0b52-not-an-id"))
                .await
                .expect_err("a run id that cannot be read is refused");
            assert_eq!(refused.code(), tonic::Code::InvalidArgument, "{refused:?}");
            assert!(
                refused.message().contains("workflow_execution_id"),
                "{}",
                refused.message()
            );

            let run = uuid::Uuid::new_v4().to_string();
            for readable in ["", run.as_str()] {
                let answer = service.execute_container_run(step(readable)).await;
                assert_eq!(
                    code(&answer),
                    Some(tonic::Code::Unavailable),
                    "{readable:?}"
                );
            }
        }

        /// The definition a run starts on is the worker's to ask for: it
        /// names the agents and judges of any tenant the request names.
        #[tokio::test]
        async fn only_the_worker_asks_for_a_definition() {
            for (caller, answer) in [
                (consumer_user(), tonic::Code::PermissionDenied),
                (worker_service_account(), tonic::Code::Unavailable),
            ] {
                let result = service(caller, None)
                    .get_workflow_definition(with_token(GetWorkflowDefinitionRequest {
                        workflow_id: uuid::Uuid::new_v4().to_string(),
                        tenant_id: "tenant-b".to_string(),
                    }))
                    .await;
                assert_eq!(code(&result), Some(answer));
            }
        }

        #[tokio::test]
        async fn a_user_starting_state_services_is_refused() {
            let service = service(consumer_user(), None);
            let result = service
                .start_state_services(with_token(StartStateServicesRequest {
                    execution_id: uuid::Uuid::new_v4().to_string(),
                    state_name: "TEST".to_string(),
                    ..Default::default()
                }))
                .await;
            assert_eq!(code(&result), Some(tonic::Code::PermissionDenied));
        }

        #[tokio::test]
        async fn a_user_destroying_a_workspace_volume_is_refused() {
            let owner = uuid::Uuid::new_v4();
            let volume = workspace_volume(owner);
            let volume_id = volume.id.0.to_string();
            let service = service(consumer_user(), Some(volume));
            let result = service
                .destroy_workspace_volume(with_token(DestroyWorkspaceVolumeRequest {
                    volume_id,
                    workflow_execution_id: owner.to_string(),
                }))
                .await;
            assert_eq!(code(&result), Some(tonic::Code::PermissionDenied));
        }

        #[tokio::test]
        async fn a_workspace_volume_is_not_destroyed_for_an_execution_that_does_not_own_it() {
            let volume = workspace_volume(uuid::Uuid::new_v4());
            let volume_id = volume.id.0.to_string();
            let service = service(worker_service_account(), Some(volume));
            let result = service
                .destroy_workspace_volume(with_token(DestroyWorkspaceVolumeRequest {
                    volume_id,
                    workflow_execution_id: uuid::Uuid::new_v4().to_string(),
                }))
                .await;
            assert_eq!(code(&result), Some(tonic::Code::PermissionDenied));
        }

        #[tokio::test]
        async fn the_worker_destroys_the_workspace_volume_of_the_execution_that_owns_it() {
            let owner = uuid::Uuid::new_v4();
            let volume = workspace_volume(owner);
            let volume_id = volume.id.0.to_string();
            let service = service(worker_service_account(), Some(volume));
            let response = service
                .destroy_workspace_volume(with_token(DestroyWorkspaceVolumeRequest {
                    volume_id,
                    workflow_execution_id: owner.to_string(),
                }))
                .await
                .expect("the owner's destroy is served");
            assert!(response.get_ref().destroyed);
        }

        /// A workspace volume request from the worker for `tenant-b`, with the
        /// given TTL and size, against a service whose volume service refuses
        /// every creation (so a request the bounds admit answers Internal).
        async fn create_code(
            service: &AegisRuntimeService,
            ttl_hours: u32,
            size_limit_mb: u64,
        ) -> Option<tonic::Code> {
            let result = service
                .create_workspace_volume(with_token(CreateWorkspaceVolumeRequest {
                    workflow_execution_id: uuid::Uuid::new_v4().to_string(),
                    tenant_id: "tenant-b".to_string(),
                    ttl_hours,
                    size_limit_mb,
                    initial_files: Default::default(),
                }))
                .await;
            code(&result)
        }

        /// zaru ITEM-907: a workspace without the files its request brought is
        /// not made in silence. This service has no FSAL to write them
        /// through, and the stub volume service answers Internal to a
        /// creation, so this refusal comes before one.
        #[tokio::test]
        async fn a_node_that_cannot_write_the_files_of_a_request_refuses_it() {
            let service = service(
                worker_service_account(),
                Some(workspace_volume(uuid::Uuid::new_v4())),
            );
            let result = service
                .create_workspace_volume(with_token(CreateWorkspaceVolumeRequest {
                    workflow_execution_id: uuid::Uuid::new_v4().to_string(),
                    tenant_id: "tenant-b".to_string(),
                    initial_files: [("params.json".to_string(), b"{}".to_vec())].into(),
                    ..Default::default()
                }))
                .await;
            assert_eq!(code(&result), Some(tonic::Code::Unimplemented));
        }

        /// aegis-architecture ITEM-73: the worker's workspace volume is bounded
        /// by the node. A size above `spec.storage.seaweedfs.max_size_limit_mb`
        /// (10000 MB by default) is refused InvalidArgument before anything is
        /// created; it used to be passed to the volume service at any size.
        #[tokio::test]
        async fn a_workspace_volume_above_the_nodes_size_limit_is_refused() {
            let service = service(
                worker_service_account(),
                Some(workspace_volume(uuid::Uuid::new_v4())),
            );
            assert_eq!(
                create_code(&service, 1, 10_001).await,
                Some(tonic::Code::InvalidArgument),
                "a 10001 MB workspace volume on a node whose maximum is 10000 MB"
            );
        }

        /// aegis-architecture ITEM-73: a TTL above the node's
        /// `spec.storage.seaweedfs.max_ttl_hours` (24 hours by default, the
        /// longest built-in TTL) is refused InvalidArgument before anything is
        /// created; any TTL used to be accepted.
        #[tokio::test]
        async fn a_workspace_volume_above_the_nodes_ttl_limit_is_refused() {
            let service = service(
                worker_service_account(),
                Some(workspace_volume(uuid::Uuid::new_v4())),
            );
            assert_eq!(
                create_code(&service, 25, 0).await,
                Some(tonic::Code::InvalidArgument),
                "a 25-hour workspace volume on a node whose maximum is 24 hours"
            );
        }

        /// aegis-architecture ITEM-73: the maxima themselves are admitted and
        /// reach the volume service.
        #[tokio::test]
        async fn a_workspace_volume_at_the_nodes_limits_reaches_the_volume_service() {
            let service = service(
                worker_service_account(),
                Some(workspace_volume(uuid::Uuid::new_v4())),
            );
            assert_eq!(
                create_code(&service, 24, 10_000).await,
                Some(tonic::Code::Internal),
                "the stub volume service refuses the creation the bounds admit"
            );
        }

        /// aegis-architecture ITEM-73: the bounds are the ones the node
        /// configures, and a node without a SeaweedFS block keeps that block's
        /// defaults.
        #[tokio::test]
        async fn a_workspace_volume_is_bounded_by_the_limits_the_node_configures() {
            let service = service(
                worker_service_account(),
                Some(workspace_volume(uuid::Uuid::new_v4())),
            )
            .with_workspace_volume_limits(WorkspaceVolumeLimits {
                max_size_limit_mb: 100,
                max_ttl_hours: 2,
            });
            assert_eq!(
                create_code(&service, 2, 100).await,
                Some(tonic::Code::Internal)
            );
            assert_eq!(
                create_code(&service, 3, 100).await,
                Some(tonic::Code::InvalidArgument)
            );
            assert_eq!(
                create_code(&service, 2, 101).await,
                Some(tonic::Code::InvalidArgument)
            );
            assert_eq!(
                WorkspaceVolumeLimits::from_storage(None),
                WorkspaceVolumeLimits {
                    max_size_limit_mb: 10_000,
                    max_ttl_hours: 24,
                }
            );
        }

        #[tokio::test]
        async fn a_user_stopping_state_services_is_refused() {
            let service = service(consumer_user(), None);
            let result = service
                .stop_state_services(with_token(StopStateServicesRequest {
                    execution_id: uuid::Uuid::new_v4().to_string(),
                    state_name: "TEST".to_string(),
                    tenant_id: "tenant-b".to_string(),
                }))
                .await;
            assert_eq!(code(&result), Some(tonic::Code::PermissionDenied));
        }
    }

    /// ITEM-443: who may name a workflow run or a workspace volume to
    /// `ExecuteAgent`.
    mod execute_agent_named_ids {
        use super::cortex_proxy_tenant_isolation::StaticIdentityProvider;
        use super::*;
        use crate::domain::iam::{
            AegisRole, IamError, IdentityKind, IdentityProvider, IdentityRealm, UserIdentity,
            ValidatedIdentityToken, ZaruTier,
        };

        /// [`StaticIdentityProvider`] whose token may execute agents.
        struct MayExecute(StaticIdentityProvider);

        #[async_trait]
        impl IdentityProvider for MayExecute {
            async fn validate_token(
                &self,
                raw_jwt: &str,
            ) -> std::result::Result<ValidatedIdentityToken, IamError> {
                let mut token = self.0.validate_token(raw_jwt).await?;
                token.raw_claims = serde_json::json!({ "scope": "agent:execute" });
                Ok(token)
            }
            fn resolve_tier(
                &self,
                token: &ValidatedIdentityToken,
            ) -> std::result::Result<ZaruTier, IamError> {
                self.0.resolve_tier(token)
            }
            fn resolve_role(
                &self,
                token: &ValidatedIdentityToken,
            ) -> std::result::Result<AegisRole, IamError> {
                self.0.resolve_role(token)
            }
            fn known_realms(&self) -> Vec<IdentityRealm> {
                self.0.known_realms()
            }
        }

        fn identity(sub: &str, realm_slug: &str, identity_kind: IdentityKind) -> UserIdentity {
            UserIdentity {
                sub: sub.to_string(),
                realm_slug: realm_slug.to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind,
            }
        }

        fn person() -> UserIdentity {
            identity(
                "user-a-sub",
                "zaru-consumer",
                IdentityKind::ConsumerUser {
                    zaru_tier: ZaruTier::Free,
                    tenant_id: TenantId::for_consumer_user("user-a-sub").expect("consumer tenant"),
                },
            )
        }

        fn worker() -> UserIdentity {
            identity(
                "service-account-aegis-temporal-worker",
                "aegis-system",
                IdentityKind::ServiceAccount {
                    client_id: "aegis-temporal-worker".to_string(),
                },
            )
        }

        /// The refusal, if any, of `caller`'s run of an agent naming a
        /// workflow run and a workspace volume.
        async fn refusal(
            caller: UserIdentity,
            workflow_run: Option<&str>,
            volume: Option<&str>,
        ) -> Option<Status> {
            let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
                execution_id: ExecutionId::new(),
                stream_events: Vec::new(),
                persisted_execution: None,
                tenant_lookups: Mutex::new(Vec::new()),
            });
            let validation_service = test_validation_service(execution_service.clone());
            let auth = GrpcIamAuthInterceptor::new(
                Arc::new(MayExecute(StaticIdentityProvider { identity: caller })),
                &crate::domain::node_config::GrpcAuthConfig {
                    enabled: true,
                    exempt_methods: vec![],
                },
            );
            let service = AegisRuntimeService::new(execution_service, validation_service)
                .with_grpc_auth(auth);
            let mut request = Request::new(ExecuteAgentRequest {
                agent_id: AgentId::new().0.to_string(),
                input: "hello".to_string(),
                workflow_execution_id: workflow_run.map(str::to_string),
                workspace_volume_id: volume.map(str::to_string),
                ..Default::default()
            });
            request
                .metadata_mut()
                .insert("authorization", "Bearer test-token".parse().unwrap());
            service.execute_agent(request).await.err()
        }

        /// A caller of every kind but a service account.
        pub(super) fn every_kind_but_a_service_account() -> Vec<UserIdentity> {
            vec![
                person(),
                identity(
                    "user-b-sub",
                    "tenant-acme",
                    IdentityKind::TenantUser {
                        tenant_slug: "acme".to_string(),
                    },
                ),
                identity(
                    "operator-sub",
                    "aegis-system",
                    IdentityKind::Operator {
                        aegis_role: AegisRole::Operator,
                    },
                ),
                identity(
                    "workload-sub",
                    "aegis-system",
                    IdentityKind::Workload {
                        tenant_id: TenantId::for_consumer_user("a").unwrap(),
                        binding: uuid::Uuid::nil(),
                        issuer: uuid::Uuid::nil(),
                    },
                ),
            ]
        }

        /// Only a service account names a workflow run or a workspace volume.
        /// The refusal does not repeat the id.
        #[tokio::test]
        async fn a_person_who_names_a_workflow_run_or_a_volume_is_refused() {
            let id = uuid::Uuid::new_v4().to_string();
            for caller in every_kind_but_a_service_account() {
                for (workflow_run, volume) in [
                    (Some(id.as_str()), Some(id.as_str())),
                    (Some(id.as_str()), None),
                    (None, Some(id.as_str())),
                ] {
                    let kind = &caller.identity_kind;
                    let Some(refused) = refusal(caller.clone(), workflow_run, volume).await else {
                        panic!("{kind:?} may not name either");
                    };
                    assert_eq!(
                        refused.code(),
                        tonic::Code::PermissionDenied,
                        "{kind:?}: {refused:?}"
                    );
                    assert!(!refused.message().contains(&id), "{}", refused.message());
                }
            }
        }

        /// An empty field names nothing, and the worker may name both.
        #[tokio::test]
        async fn a_person_who_names_neither_and_the_worker_are_served() {
            let id = uuid::Uuid::new_v4().to_string();
            for (caller, named) in [
                (person(), None),
                (person(), Some("")),
                (worker(), Some(id.as_str())),
            ] {
                let refused = refusal(caller, named, named).await;
                assert!(refused.is_none(), "{refused:?}");
            }
        }

        /// `caller`'s run of a new agent, with what `request` names: the
        /// agent, and the refusal if there is one.
        async fn start(
            caller: UserIdentity,
            request: ExecuteAgentRequest,
        ) -> (AgentId, Option<Status>) {
            let agent_id = AgentId::new();
            let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
                execution_id: ExecutionId::new(),
                stream_events: Vec::new(),
                persisted_execution: None,
                tenant_lookups: Mutex::new(Vec::new()),
            });
            let validation_service = test_validation_service(execution_service.clone());
            let auth = GrpcIamAuthInterceptor::new(
                Arc::new(MayExecute(StaticIdentityProvider { identity: caller })),
                &crate::domain::node_config::GrpcAuthConfig {
                    enabled: true,
                    exempt_methods: vec![],
                },
            );
            let service = AegisRuntimeService::new(execution_service, validation_service)
                .with_grpc_auth(auth);
            let mut request = Request::new(ExecuteAgentRequest {
                agent_id: agent_id.0.to_string(),
                input: "hello".to_string(),
                ..request
            });
            request
                .metadata_mut()
                .insert("authorization", "Bearer test-token".parse().unwrap());
            let refused = service.execute_agent(request).await.err();
            (agent_id, refused)
        }

        /// Whether a run of `agent_id` started within `wait`.
        async fn started(agent_id: &AgentId, wait: Duration) -> bool {
            timeout(wait, async {
                loop {
                    let found = STARTED_IN
                        .lock()
                        .expect("STARTED_IN mutex poisoned")
                        .iter()
                        .any(|(started, _)| started.0 == agent_id.0);
                    if found {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .is_ok()
        }

        fn attachment(volume_id: &str) -> AttachmentRef {
            AttachmentRef {
                volume_id: volume_id.to_string(),
                path: "notes.txt".to_string(),
                name: "notes.txt".to_string(),
                mime_type: "text/plain".to_string(),
                size: 1,
                sha256: None,
            }
        }

        /// An id that is named and cannot be read is never taken as none:
        /// the call is refused, naming the field, and no run starts
        /// (aegis-architecture ITEM-632).
        #[tokio::test]
        async fn the_worker_naming_an_id_that_cannot_be_read_is_refused() {
            let unreadable = "deploy-6c1f0b52-not-an-id";
            let mut wrong = Vec::new();
            for (field, request) in [
                (
                    "workflow_execution_id",
                    ExecuteAgentRequest {
                        workflow_execution_id: Some(unreadable.to_string()),
                        ..Default::default()
                    },
                ),
                (
                    "workspace_volume_id",
                    ExecuteAgentRequest {
                        workspace_volume_id: Some(unreadable.to_string()),
                        ..Default::default()
                    },
                ),
                (
                    "AttachmentRef.volume_id",
                    ExecuteAgentRequest {
                        attachments: vec![attachment(unreadable)],
                        ..Default::default()
                    },
                ),
                (
                    "AttachmentRef.volume_id",
                    ExecuteAgentRequest {
                        attachments: vec![
                            attachment(&uuid::Uuid::new_v4().to_string()),
                            attachment(""),
                        ],
                        ..Default::default()
                    },
                ),
            ] {
                let (agent_id, refused) = start(worker(), request).await;
                match refused {
                    None => wrong.push(format!("{field}: the call was served")),
                    Some(refused) => {
                        if refused.code() != tonic::Code::InvalidArgument
                            || !refused.message().contains(field)
                        {
                            wrong.push(format!("{field}: answered {refused:?}"));
                        }
                    }
                }
                if started(&agent_id, Duration::from_millis(100)).await {
                    wrong.push(format!("{field}: a run started"));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        }

        /// A field left out or empty names nothing, and an id that can be
        /// read is taken: the run starts.
        #[tokio::test]
        async fn the_worker_naming_no_id_or_one_that_can_be_read_starts_the_run() {
            let id = uuid::Uuid::new_v4().to_string();
            for request in [
                ExecuteAgentRequest::default(),
                ExecuteAgentRequest {
                    workflow_execution_id: Some(String::new()),
                    workspace_volume_id: Some(String::new()),
                    ..Default::default()
                },
                ExecuteAgentRequest {
                    workflow_execution_id: Some(id.clone()),
                    workspace_volume_id: Some(id.clone()),
                    attachments: vec![attachment(&id)],
                    ..Default::default()
                },
            ] {
                let named = format!("{request:?}");
                let (agent_id, refused) = start(worker(), request).await;
                assert!(refused.is_none(), "{named}: {refused:?}");
                assert!(
                    started(&agent_id, Duration::from_secs(5)).await,
                    "{named}: no run started"
                );
            }
        }
    }

    /// The tenant a judge is looked for in when the workflow interpreter asks
    /// for a verdict: the run's tenant, which only the worker's service
    /// account may name by `x-tenant-id`; and a judge is taken by its agent id
    /// or by its name, as `ExecuteAgent` takes an agent.
    mod validate_with_judges_tenant {
        use super::cortex_proxy_tenant_isolation::StaticIdentityProvider;
        use super::*;
        use crate::domain::iam::{IdentityKind, UserIdentity};

        fn worker_service_account() -> UserIdentity {
            UserIdentity {
                sub: "service-account-aegis-temporal-worker".to_string(),
                realm_slug: "aegis-system".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::ServiceAccount {
                    client_id: "aegis-temporal-worker".to_string(),
                },
            }
        }

        fn tenant(slug: &str) -> TenantId {
            TenantId::from_realm_slug(slug).expect("tenant slug")
        }

        /// A service whose only agents are `judges`, called by `caller`.
        fn service_with_judges(
            caller: UserIdentity,
            judges: Vec<(TenantId, String, AgentId)>,
        ) -> (AegisRuntimeService, Arc<NoopAgentLifecycleService>) {
            let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
                execution_id: ExecutionId::new(),
                stream_events: Vec::new(),
                persisted_execution: None,
                tenant_lookups: Mutex::new(Vec::new()),
            });
            let agents = Arc::new(NoopAgentLifecycleService {
                judges,
                reads: Mutex::new(Vec::new()),
            });
            let validation_service = Arc::new(ValidationService::new(
                Arc::new(EventBus::new(8)),
                execution_service.clone(),
                agents.clone(),
            ));
            let auth = GrpcIamAuthInterceptor::new(
                Arc::new(StaticIdentityProvider { identity: caller }),
                &crate::domain::node_config::GrpcAuthConfig {
                    enabled: true,
                    exempt_methods: vec![],
                },
            );
            let service = AegisRuntimeService::new(execution_service, validation_service)
                .with_grpc_auth(auth)
                .with_agent_service(agents.clone());
            (service, agents)
        }

        /// The interpreter's request for a verdict of `judge`, with the
        /// caller's token and, when given, the tenant it asks to act in.
        fn verdict_of(judge: &str, delegated_tenant: Option<&str>) -> Request<ValidateRequest> {
            let mut request = Request::new(ValidateRequest {
                output: "the work".to_string(),
                task: "judge the work".to_string(),
                judges: vec![JudgeConfig {
                    agent_id: judge.to_string(),
                    input_template: String::new(),
                    weight: 1.0,
                }],
                ..Default::default()
            });
            request
                .metadata_mut()
                .insert("authorization", "Bearer test-token".parse().unwrap());
            if let Some(tenant) = delegated_tenant {
                request
                    .metadata_mut()
                    .insert("x-tenant-id", tenant.parse().unwrap());
            }
            request
        }

        fn reads(agents: &NoopAgentLifecycleService) -> Vec<(String, String)> {
            agents.reads.lock().unwrap().clone()
        }

        #[tokio::test]
        async fn a_judge_named_by_the_worker_is_found_in_the_runs_tenant() {
            let judge = AgentId::new();
            let (service, agents) = service_with_judges(
                worker_service_account(),
                vec![(tenant("tenant-a"), "my-judge".to_string(), judge)],
            );

            let result = service
                .validate_with_judges(verdict_of("my-judge", Some("tenant-a")))
                .await;

            let code = result.as_ref().err().map(|status| status.code());
            assert_ne!(
                code,
                Some(tonic::Code::InvalidArgument),
                "a judge named by its name must be taken, as ExecuteAgent takes an agent: {result:?}"
            );
            assert!(
                reads(&agents).contains(&("tenant-a".to_string(), judge.0.to_string())),
                "the named judge must be read by its id in the run's tenant, read: {:?}",
                reads(&agents)
            );
        }

        #[tokio::test]
        async fn a_judge_id_from_the_worker_is_read_in_the_runs_tenant() {
            let judge = AgentId::new();
            let (service, agents) = service_with_judges(worker_service_account(), Vec::new());

            let _ = service
                .validate_with_judges(verdict_of(&judge.0.to_string(), Some("tenant-a")))
                .await;

            assert_eq!(
                reads(&agents),
                vec![("tenant-a".to_string(), judge.0.to_string())],
                "the judge must be read in the tenant the worker's service account names"
            );
        }

        #[tokio::test]
        async fn a_judge_of_another_tenant_is_not_found_by_its_name() {
            let judge = AgentId::new();
            let (service, agents) = service_with_judges(
                worker_service_account(),
                vec![(tenant("tenant-a"), "my-judge".to_string(), judge)],
            );

            let result = service
                .validate_with_judges(verdict_of("my-judge", Some("tenant-b")))
                .await;

            let status = result.expect_err("tenant B has no judge of that name");
            assert_eq!(status.code(), tonic::Code::NotFound, "{status:?}");
            assert!(
                status.message().contains("my-judge"),
                "the refusal must name the judge: {}",
                status.message()
            );
            assert!(
                reads(&agents)
                    .iter()
                    .all(|(tenant, _)| tenant == "tenant-b"),
                "tenant A's judge must not be looked for outside the run's tenant: {:?}",
                reads(&agents)
            );
        }

        /// Only the workflow worker asks for a verdict (ITEM-443).
        #[tokio::test]
        async fn a_person_is_refused_a_verdict_before_any_judge_is_looked_for() {
            let callers = super::execute_agent_named_ids::every_kind_but_a_service_account();
            for caller in callers {
                let kind = caller.identity_kind.clone();
                let judge = AgentId::new();
                let (service, agents) = service_with_judges(
                    caller,
                    vec![(tenant("tenant-a"), "my-judge".to_string(), judge)],
                );

                for (named, delegated) in [
                    ("my-judge".to_string(), Some("tenant-a")),
                    (judge.0.to_string(), None),
                ] {
                    let refused = service
                        .validate_with_judges(verdict_of(&named, delegated))
                        .await
                        .expect_err("only the worker asks for a verdict");
                    assert_eq!(
                        refused.code(),
                        tonic::Code::PermissionDenied,
                        "{kind:?}: {refused:?}"
                    );
                }
                assert_eq!(reads(&agents), Vec::<(String, String)>::new());
            }
        }
    }

    /// AEGIS ADR-100 D4: `ExecuteAgent` acts in the tenant `x-tenant-id` names
    /// for a service account, and for no one else.
    mod execute_agent_tenant {
        use super::cortex_proxy_tenant_isolation::{tenant_a_identity, StaticIdentityProvider};
        use super::*;
        use crate::domain::iam::{
            AegisRole, IamError, IdentityKind, IdentityProvider, IdentityRealm, UserIdentity,
            ValidatedIdentityToken, ZaruTier,
        };

        /// [`StaticIdentityProvider`] whose token carries `agent:execute`.
        struct MayExecute(StaticIdentityProvider);

        #[async_trait]
        impl IdentityProvider for MayExecute {
            async fn validate_token(
                &self,
                raw_jwt: &str,
            ) -> std::result::Result<ValidatedIdentityToken, IamError> {
                let mut token = self.0.validate_token(raw_jwt).await?;
                token.raw_claims = serde_json::json!({ "scope": "agent:execute" });
                Ok(token)
            }

            fn resolve_tier(
                &self,
                token: &ValidatedIdentityToken,
            ) -> std::result::Result<ZaruTier, IamError> {
                self.0.resolve_tier(token)
            }

            fn resolve_role(
                &self,
                token: &ValidatedIdentityToken,
            ) -> std::result::Result<AegisRole, IamError> {
                self.0.resolve_role(token)
            }

            fn known_realms(&self) -> Vec<IdentityRealm> {
                self.0.known_realms()
            }
        }

        /// `caller` executes `my-agent`, which only tenant A has, naming
        /// tenant A in `x-tenant-id`: the refusal's code, if refused, and
        /// each agent read with the tenant it was read in.
        async fn execute_naming_tenant_a(
            caller: UserIdentity,
        ) -> (Option<tonic::Code>, Vec<(String, String)>) {
            let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
                execution_id: ExecutionId::new(),
                stream_events: Vec::new(),
                persisted_execution: None,
                tenant_lookups: Mutex::new(Vec::new()),
            });
            let agents = Arc::new(NoopAgentLifecycleService {
                judges: vec![(
                    TenantId::from_realm_slug("tenant-a").expect("tenant slug"),
                    "my-agent".to_string(),
                    AgentId::new(),
                )],
                reads: Mutex::new(Vec::new()),
            });
            let validation_service = test_validation_service(execution_service.clone());
            let auth = GrpcIamAuthInterceptor::new(
                Arc::new(MayExecute(StaticIdentityProvider { identity: caller })),
                &crate::domain::node_config::GrpcAuthConfig {
                    enabled: true,
                    exempt_methods: vec![],
                },
            );
            let service = AegisRuntimeService::new(execution_service, validation_service)
                .with_grpc_auth(auth)
                .with_agent_service(agents.clone());

            let mut request = Request::new(ExecuteAgentRequest {
                agent_id: "my-agent".to_string(),
                input: "go".to_string(),
                ..Default::default()
            });
            let metadata = request.metadata_mut();
            metadata.insert("authorization", "Bearer test-token".parse().unwrap());
            metadata.insert("x-tenant-id", "tenant-a".parse().unwrap());

            let refused = service
                .execute_agent(request)
                .await
                .err()
                .map(|status| status.code());
            let reads = agents.reads.lock().unwrap().clone();
            (refused, reads)
        }

        #[tokio::test]
        async fn the_worker_executes_an_agent_of_the_tenant_it_names() {
            let worker = UserIdentity {
                sub: "service-account-aegis-temporal-worker".to_string(),
                realm_slug: "aegis-system".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::ServiceAccount {
                    client_id: "aegis-temporal-worker".to_string(),
                },
            };
            let (refused, reads) = execute_naming_tenant_a(worker).await;
            assert_eq!(refused, None);
            assert_eq!(
                reads,
                vec![("tenant-a".to_string(), "my-agent".to_string())]
            );
        }

        #[tokio::test]
        async fn a_person_naming_another_tenant_stays_in_their_own() {
            let own = TenantId::for_consumer_user("user-a-sub").expect("consumer tenant");
            let (refused, reads) = execute_naming_tenant_a(tenant_a_identity()).await;
            assert_eq!(refused, Some(tonic::Code::NotFound));
            assert_eq!(reads, vec![(own.to_string(), "my-agent".to_string())]);
        }
    }

    /// security-audits/016 structural guard: auth on the AegisRuntime service
    /// is per method, not a layer, so a handler that forgets to call
    /// `self.authorize` runs with no token check at all. This reads the
    /// `impl AegisRuntime for AegisRuntimeService` block out of this file,
    /// lists every method in it (the compiler guarantees that is every RPC of
    /// the service), and fails, naming each offender, unless every method
    /// calls `self.authorize(&request, "<Method>")` with its own RPC name
    /// before it consumes the request. `aegis_runtime_served_paths` proves
    /// each such name is a method the generated server really serves.
    mod aegis_runtime_auth_guard {
        /// This file reduced to code: comments dropped, whitespace collapsed
        /// (one space kept only between two identifier characters), string
        /// and char literals kept verbatim. Each char carries whether it is
        /// code (`true`) or inside a literal (`false`).
        fn normalized(source: &str) -> Vec<(char, bool)> {
            fn is_ident(c: char) -> bool {
                c.is_alphanumeric() || c == '_'
            }
            let chars: Vec<char> = source.chars().collect();
            let mut out: Vec<(char, bool)> = Vec::new();
            let mut gap = false;
            let mut i = 0;
            let push_code = |out: &mut Vec<(char, bool)>, gap: &mut bool, c: char| {
                if *gap {
                    if let Some(&(prev, true)) = out.last() {
                        if is_ident(prev) && is_ident(c) {
                            out.push((' ', true));
                        }
                    }
                    *gap = false;
                }
                out.push((c, true));
            };
            while i < chars.len() {
                let c = chars[i];
                let next = chars.get(i + 1).copied();
                let prev = if i > 0 { Some(chars[i - 1]) } else { None };
                if c == '/' && next == Some('/') {
                    while i < chars.len() && chars[i] != '\n' {
                        i += 1;
                    }
                    gap = true;
                    continue;
                }
                if c == '/' && next == Some('*') {
                    let mut depth = 0usize;
                    while i < chars.len() {
                        if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                            depth += 1;
                            i += 2;
                        } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                            depth -= 1;
                            i += 2;
                            if depth == 0 {
                                break;
                            }
                        } else {
                            i += 1;
                        }
                    }
                    gap = true;
                    continue;
                }
                if c.is_whitespace() {
                    gap = true;
                    i += 1;
                    continue;
                }
                // Raw string: r"..", r#".."#, br#".."#.
                let raw_prefix_ok = match prev {
                    Some(p) if is_ident(p) => p == 'b' && (i < 2 || !is_ident(chars[i - 2])),
                    _ => true,
                };
                if c == 'r' && raw_prefix_ok {
                    let mut j = i + 1;
                    while chars.get(j) == Some(&'#') {
                        j += 1;
                    }
                    if chars.get(j) == Some(&'"') {
                        let hashes = j - (i + 1);
                        push_code(&mut out, &mut gap, 'r');
                        for &h in &chars[i + 1..=j] {
                            out.push((h, false));
                        }
                        let mut k = j + 1;
                        loop {
                            assert!(k < chars.len(), "unterminated raw string");
                            out.push((chars[k], false));
                            if chars[k] == '"'
                                && (0..hashes).all(|h| chars.get(k + 1 + h) == Some(&'#'))
                            {
                                for &h in &chars[k + 1..k + 1 + hashes] {
                                    out.push((h, false));
                                }
                                k += 1 + hashes;
                                break;
                            }
                            k += 1;
                        }
                        i = k;
                        continue;
                    }
                }
                if c == '"' {
                    gap = false;
                    out.push(('"', false));
                    let mut k = i + 1;
                    while k < chars.len() && chars[k] != '"' {
                        if chars[k] == '\\' {
                            out.push((chars[k], false));
                            k += 1;
                        }
                        out.push((chars[k], false));
                        k += 1;
                    }
                    out.push(('"', false));
                    i = k + 1;
                    continue;
                }
                if c == '\'' {
                    // A char literal ('x' or '\n'), not a lifetime ('a).
                    let end = if next == Some('\\') {
                        (i + 2..chars.len()).find(|&k| chars[k] == '\'')
                    } else if chars.get(i + 2) == Some(&'\'') {
                        Some(i + 2)
                    } else {
                        None
                    };
                    if let Some(end) = end {
                        gap = false;
                        for &ch in &chars[i..=end] {
                            out.push((ch, false));
                        }
                        i = end + 1;
                        continue;
                    }
                }
                push_code(&mut out, &mut gap, c);
                i += 1;
            }
            out
        }

        /// Whether `needle` starts at `start` on a code character.
        fn starts_at(code: &[(char, bool)], needle: &str, start: usize) -> bool {
            code[start].1
                && needle
                    .chars()
                    .enumerate()
                    .all(|(offset, ch)| code.get(start + offset).map(|&(c, _)| c) == Some(ch))
        }

        /// The first position at or after `from` where `needle` starts on a
        /// code character.
        fn find_code(code: &[(char, bool)], needle: &str, from: usize) -> Option<usize> {
            (from..code.len()).find(|&start| starts_at(code, needle, start))
        }

        /// The index of the `}` closing the `{` at `open`.
        fn matching_brace(code: &[(char, bool)], open: usize) -> usize {
            let mut depth = 0usize;
            for (index, &(ch, is_code)) in code.iter().enumerate().skip(open) {
                if !is_code {
                    continue;
                }
                match ch {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            return index;
                        }
                    }
                    _ => {}
                }
            }
            panic!("unbalanced braces from {open}");
        }

        pub(super) fn pascal_case(snake: &str) -> String {
            snake
                .split('_')
                .map(|part| {
                    let mut chars = part.chars();
                    match chars.next() {
                        Some(first) => first.to_uppercase().chain(chars).collect(),
                        None => String::new(),
                    }
                })
                .collect()
        }

        /// Every method of the AegisRuntime impl, with its body.
        pub(super) fn aegis_runtime_methods(source: &str) -> Vec<(String, Vec<(char, bool)>)> {
            let code = normalized(source);
            let header = "impl AegisRuntime for AegisRuntimeService{";
            let start = find_code(&code, header, 0).expect("the AegisRuntime impl block");
            assert!(
                find_code(&code, header, start + 1).is_none(),
                "expected exactly one AegisRuntime impl block"
            );
            let open = start + header.chars().count() - 1;
            let close = matching_brace(&code, open);

            let mut methods = Vec::new();
            let mut cursor = open + 1;
            while cursor < close {
                let (ch, is_code) = code[cursor];
                if is_code && ch == '{' {
                    // A brace at the impl's own depth that is not a method body.
                    cursor = matching_brace(&code, cursor) + 1;
                    continue;
                }
                let at_fn = is_code
                    && starts_at(&code, "async fn ", cursor)
                    && !code[cursor - 1].0.is_alphanumeric();
                if !at_fn {
                    cursor += 1;
                    continue;
                }
                let name_start = cursor + "async fn ".len();
                let name: String = code[name_start..]
                    .iter()
                    .map(|&(ch, _)| ch)
                    .take_while(|&ch| ch.is_alphanumeric() || ch == '_')
                    .collect();
                let body_open = (name_start..close)
                    .find(|&k| code[k] == ('{', true))
                    .expect("method body");
                let body_close = matching_brace(&code, body_open);
                methods.push((name, code[body_open..=body_close].to_vec()));
                cursor = body_close + 1;
            }
            methods
        }

        #[test]
        fn every_aegis_runtime_method_authorizes() {
            let methods = aegis_runtime_methods(include_str!("server.rs"));
            assert!(
                methods.len() >= 17,
                "found only {} AegisRuntime methods; the scan has lost track of the impl block: {:?}",
                methods.len(),
                methods.iter().map(|(name, _)| name).collect::<Vec<_>>()
            );
            assert!(
                methods
                    .iter()
                    .any(|(name, _)| name == "invoke_output_handler"),
                "the scan must see invoke_output_handler"
            );

            let mut offenders = Vec::new();
            for (name, body) in &methods {
                let call = format!("self.authorize(&request,\"{}\")", pascal_case(name));
                match find_code(body, &call, 0) {
                    None => offenders.push(format!("{name}: never calls {call})")),
                    Some(at) => {
                        if let Some(consumed) = find_code(body, "request.into_inner()", 0) {
                            if consumed < at {
                                offenders.push(format!(
                                    "{name}: consumes the request before it authorizes"
                                ));
                            }
                        }
                    }
                }
            }
            assert!(
                offenders.is_empty(),
                "every AegisRuntime method must authorize its caller (security-audits/016); offenders:\n  {}",
                offenders.join("\n  ")
            );
        }
    }

    /// security-audits/016 §7: the method string `authorize` matches against
    /// `spec.grpc_auth.exempt_methods` must be the path the server really
    /// serves. These tests run the real server in process and dial each RPC
    /// of the `impl AegisRuntime` block (the compiler holds that block to
    /// exactly the generated service's RPCs) at
    /// `/<generated SERVICE_NAME>/<Method>`, so a method the generated server
    /// does not serve answers Unimplemented and fails them.
    mod aegis_runtime_served_paths {
        use super::aegis_runtime_auth_guard::{aegis_runtime_methods, pascal_case};
        use super::cortex_proxy_tenant_isolation::{tenant_a_identity, StaticIdentityProvider};
        use super::*;
        use crate::domain::node_config::GrpcAuthConfig;
        use tonic::codegen::http::uri::PathAndQuery;

        /// Every AegisRuntime RPC, by the name its `impl` method is
        /// PascalCased to.
        fn served_methods() -> Vec<String> {
            let methods: Vec<String> = aegis_runtime_methods(include_str!("server.rs"))
                .into_iter()
                .map(|(name, _)| pascal_case(&name))
                .collect();
            assert!(methods.len() >= 17, "lost the impl block: {methods:?}");
            methods
        }

        /// The served path, built here from the generated name, independent
        /// of `method_path`.
        fn served_path(method: &str) -> String {
            format!(
                "/{}/{method}",
                crate::infrastructure::aegis_runtime_proto::aegis_runtime_server::SERVICE_NAME
            )
        }

        /// Start the main gRPC server with grpc_auth on and `exempt` exempt.
        async fn serve(
            exempt: Vec<String>,
        ) -> (tonic::transport::Channel, tokio::sync::oneshot::Sender<()>) {
            let execution_service: Arc<dyn ExecutionService> = Arc::new(TestExecutionService {
                execution_id: ExecutionId::new(),
                stream_events: vec![],
                persisted_execution: None,
                tenant_lookups: Mutex::new(Vec::new()),
            });
            let validation_service = test_validation_service(execution_service.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind an ephemeral loopback port");
            let addr = listener.local_addr().expect("local_addr");
            let config = GrpcServerConfig {
                workspace_volume_limits: WorkspaceVolumeLimits::default(),
                addr,
                execution_service,
                validation_service,
                grpc_auth: Some(GrpcIamAuthInterceptor::new(
                    Arc::new(StaticIdentityProvider {
                        identity: tenant_a_identity(),
                    }),
                    &GrpcAuthConfig {
                        enabled: true,
                        exempt_methods: exempt,
                    },
                )),
                attestation_service: None,
                tool_invocation_service: None,
                cortex_client: None,
                run_container_step_use_case: None,
                agent_service: None,
                stimulus_service: None,
                discovery_service: None,
                volume_service: None,
                output_handler_service: None,
                fsal: None,
                fuse_mount_client: None,
                workflow_definitions: None,
                readiness: vec![],
                state_services_use_case: None,
                run_image_build_use_case: None,
            };
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            tokio::spawn(async move {
                let _ = serve_grpc_server(config, listener, Duration::from_millis(25), async {
                    let _ = rx.await;
                })
                .await;
            });
            let channel = tonic::transport::Channel::from_shared(format!("http://{addr}"))
                .expect("valid URI")
                .connect()
                .await
                .expect("connect to the main gRPC server");
            (channel, tx)
        }

        /// Dial `path` with an empty message and no credential. `None` when
        /// the call is still running after a few seconds: it got past the
        /// auth gate, which answers at once.
        async fn dial(channel: tonic::transport::Channel, path: &str) -> Option<tonic::Code> {
            let mut grpc = tonic::client::Grpc::new(channel);
            grpc.ready().await.expect("channel ready");
            let path = PathAndQuery::try_from(path.to_string()).expect("a path");
            let codec = tonic_prost::ProstCodec::<(), ()>::default();
            let call = grpc.unary(Request::new(()), path, codec);
            match timeout(Duration::from_secs(5), call).await {
                Ok(Ok(_)) => Some(tonic::Code::Ok),
                Ok(Err(status)) => Some(status.code()),
                Err(_) => None,
            }
        }

        #[test]
        fn method_path_is_the_served_path() {
            assert_eq!(
                crate::infrastructure::aegis_runtime_proto::aegis_runtime_server::SERVICE_NAME,
                "aegis.runtime.v1.AegisRuntime",
                "the Temporal worker dials aegis.runtime.v1.AegisRuntime"
            );
            for method in served_methods() {
                assert_eq!(method_path(&method), served_path(&method));
            }
        }

        /// Every RPC is served at `/<SERVICE_NAME>/<Method>` and refuses a
        /// caller with no token there; a method the service does not have
        /// answers Unimplemented, so the probe tells the two apart.
        #[tokio::test]
        async fn every_aegis_runtime_method_is_served_and_gated_at_its_path() {
            let (channel, _stop) = serve(vec![]).await;
            assert_eq!(
                dial(channel.clone(), &served_path("NoSuchMethod")).await,
                Some(tonic::Code::Unimplemented),
                "an unserved path must answer Unimplemented"
            );
            let mut offenders = Vec::new();
            for method in served_methods() {
                let got = dial(channel.clone(), &served_path(&method)).await;
                if got != Some(tonic::Code::Unauthenticated) {
                    offenders.push(format!("{method}: {got:?}"));
                }
            }
            assert!(
                offenders.is_empty(),
                "every served AegisRuntime method must refuse a caller with no token; offenders:\n  {}",
                offenders.join("\n  ")
            );
        }

        /// An `exempt_methods` entry written as the served path exempts that
        /// method: the call gets past the auth gate for every RPC.
        #[tokio::test]
        async fn exempting_the_served_path_exempts_the_method() {
            let methods = served_methods();
            let (channel, _stop) = serve(methods.iter().map(|m| served_path(m)).collect()).await;
            let mut offenders = Vec::new();
            for method in &methods {
                let got = dial(channel.clone(), &served_path(method)).await;
                if matches!(
                    got,
                    Some(tonic::Code::Unauthenticated | tonic::Code::Unimplemented)
                ) && !(matches!(method.as_str(), "InvokeTool" | "ExecuteSystemCommand")
                    && got == Some(tonic::Code::Unimplemented))
                {
                    offenders.push(format!("{method}: {got:?}"));
                }
            }
            assert!(
                offenders.is_empty(),
                "an exempt_methods entry naming the served path must exempt the method; offenders:\n  {}",
                offenders.join("\n  ")
            );
        }
    }

    /// Regression: a valid execution_id must still parse normally regardless of
    /// workflow_execution_id.
    #[test]
    fn test_resolve_fsal_execution_id_valid_uuid() {
        let exec_id = uuid::Uuid::new_v4();

        // With empty workflow_execution_id
        let result = resolve_fsal_execution_id(&exec_id.to_string(), "");
        assert!(result.is_ok());
        assert_eq!(result.unwrap().0, exec_id);

        // With populated workflow_execution_id
        let wf_id = uuid::Uuid::new_v4().to_string();
        let result = resolve_fsal_execution_id(&exec_id.to_string(), &wf_id);
        assert!(result.is_ok());
        assert_eq!(result.unwrap().0, exec_id);
    }

    /// How the Temporal worker renders a state's templates, for the tests
    /// that read what a built-in workflow hands its agents and programs.
    mod worker_render {
        /// Handlebars 4.7.9's `escapeExpression` (`lib/handlebars/utils.js`
        /// 1-9), which the worker's `renderTemplate` applies to every `{{…}}`
        /// because it compiles with the default options
        /// (`aegis-workflow.ts` 1330-1339); `{{{…}}}` is not escaped.
        pub(super) fn worker_escape(data: &str) -> String {
            let mut out = String::with_capacity(data.len());
            for c in data.chars() {
                match c {
                    '&' => out.push_str("&amp;"),
                    '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"),
                    '"' => out.push_str("&quot;"),
                    '\'' => out.push_str("&#x27;"),
                    '`' => out.push_str("&#x60;"),
                    '=' => out.push_str("&#x3D;"),
                    other => out.push(other),
                }
            }
            out
        }

        /// The worker's `renderTemplate`: the blackboard is also exposed
        /// under `blackboard`, and a missing path renders as "".
        pub(super) fn render_like_worker(template: &str, blackboard: &serde_json::Value) -> String {
            let mut handlebars = handlebars::Handlebars::new();
            handlebars.register_escape_fn(worker_escape);
            crate::worker_templates::register_worker_helpers(&mut handlebars);
            let mut context = blackboard.clone();
            context["blackboard"] = blackboard.clone();
            handlebars
                .render_template(template, &context)
                .expect("template renders")
        }
    }

    /// ADR-092 D7 for every Agent state of every built-in workflow: the state's
    /// input, rendered as the Temporal worker renders it, must be accepted by
    /// the `input_schema` of the built-in agent the state names. Production
    /// run 2eca5fc5 (`sha-a56a451`) failed at `builtin-workflow-generator`'s
    /// GENERATE_MISSING_AGENTS because its input was prose and
    /// `agent-creator-agent` declares an object schema.
    mod builtin_agent_state_inputs {
        use super::worker_render::render_like_worker;
        use serde_json::Value as JsonValue;
        use std::collections::HashMap;

        const WORKFLOWS: &[(&str, &str)] = &[
            (
                "builtin-workflow-generator",
                include_str!(
                    "../../../../../cli/templates/workflows/builtin-workflow-generator.yaml"
                ),
            ),
            (
                "builtin-intent-to-execution",
                include_str!(
                    "../../../../../cli/templates/workflows/builtin-intent-to-execution.yaml"
                ),
            ),
            (
                "skill-import",
                include_str!("../../../../../cli/templates/workflows/skill-import.yaml"),
            ),
        ];

        const AGENTS: &[&str] = &[
            include_str!("../../../../../cli/templates/agents/aegis-bash-executor-agent.yaml"),
            include_str!("../../../../../cli/templates/agents/aegis-code-validator-agent.yaml"),
            include_str!(
                "../../../../../cli/templates/agents/aegis-javascript-executor-agent.yaml"
            ),
            include_str!("../../../../../cli/templates/agents/aegis-output-formatter-agent.yaml"),
            include_str!("../../../../../cli/templates/agents/aegis-python-executor-agent.yaml"),
            include_str!("../../../../../cli/templates/agents/agent-creator-agent.yaml"),
            include_str!("../../../../../cli/templates/agents/agent-generator-judge.yaml"),
            include_str!("../../../../../cli/templates/agents/code-quality-judge.yaml"),
            include_str!("../../../../../cli/templates/agents/hello-world-agent.yaml"),
            include_str!("../../../../../cli/templates/agents/skill-validator.yaml"),
            include_str!("../../../../../cli/templates/agents/tool-call-policy-judge.yaml"),
            include_str!(
                "../../../../../cli/templates/agents/workflow-creator-validator-agent.yaml"
            ),
            include_str!("../../../../../cli/templates/agents/workflow-generator-judge.yaml"),
            include_str!(
                "../../../../../cli/templates/agents/workflow-generator-planner-agent.yaml"
            ),
        ];

        /// Each built-in agent's name and its `spec.input_schema`, if any.
        fn agent_input_schemas() -> HashMap<String, Option<JsonValue>> {
            AGENTS
                .iter()
                .map(|yaml| {
                    let raw: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
                    let name = raw["metadata"]["name"].as_str().unwrap().to_string();
                    let schema = raw["spec"]
                        .get("input_schema")
                        .map(|s| serde_json::to_value(s).unwrap());
                    (name, schema)
                })
                .collect()
        }

        /// The orchestrator's rule, mirrored from `application/execution.rs`
        /// (`input_schema_instance`, `schema_wants_object` and the check in
        /// `start_execution`): a state's rendered text that parses as a JSON
        /// object is checked as that object; any other text is a string, which
        /// is refused when the schema wants an object; then the schema's own
        /// errors. Returns the refusal, if any.
        fn refusal(schema: &JsonValue, state_input: &str) -> Option<String> {
            let instance = match serde_json::from_str::<JsonValue>(state_input) {
                Ok(object @ JsonValue::Object(_)) => object,
                _ => JsonValue::String(state_input.to_string()),
            };
            let wants_object = match schema.get("type") {
                Some(JsonValue::String(kind)) => kind == "object",
                Some(JsonValue::Array(kinds)) => {
                    kinds.iter().any(|k| k == "object") && !kinds.iter().any(|k| k == "string")
                }
                _ => false,
            };
            if instance.is_string() && wants_object {
                return Some(
                    "the workflow state's input is a string, and the agent's input_schema \
                     wants an object"
                        .to_string(),
                );
            }
            let validator = jsonschema::validator_for(schema).expect("the schema compiles");
            let errors: Vec<String> = validator
                .iter_errors(&instance)
                .map(|e| e.to_string())
                .collect();
            (!errors.is_empty()).then(|| errors.join("; "))
        }

        /// A stand-in output for an Agent state: the worker stores an agent's
        /// JSON answer parsed (`aegis-temporal-worker` `ad1ba6c`
        /// `src/activities/index.ts` 95-121), here one shaped like the
        /// planner's, with quotes, a newline and markup in its text.
        fn stand_in_output() -> JsonValue {
            serde_json::json!({
                "summary": "a \"quoted\" plan\nline two <b> & more",
                "missing_agents": ["report-writer-agent"],
                "missing_judge_agents": [],
                "generation_prompts": {
                    "report-writer-agent": "Create an agent that writes a \"report\"."
                },
                "judge_generation_prompts": {},
                "created": []
            })
        }

        /// A blackboard with every workflow input (its default, or text with
        /// quotes and markup) and every state completed with a stand-in output.
        fn stand_in_blackboard(raw: &serde_yaml::Value) -> JsonValue {
            let mut input = serde_json::Map::new();
            if let Some(properties) = raw["metadata"]["input_schema"]["properties"].as_mapping() {
                for (key, property) in properties {
                    let value = match property.get("default") {
                        Some(default) => serde_json::to_value(default).unwrap(),
                        None => JsonValue::String(
                            "Build a \"daily report\" workflow\nfor <team> & friends".to_string(),
                        ),
                    };
                    input.insert(key.as_str().unwrap().to_string(), value);
                }
            }
            let mut blackboard = serde_json::json!({
                "input": input,
                "intent": "an \"intent\" with <markup>",
            });
            for (state, _) in raw["spec"]["states"].as_mapping().unwrap() {
                blackboard[state.as_str().unwrap()] = serde_json::json!({
                    "status": "completed",
                    "output": stand_in_output(),
                    "iterations": 1,
                    "score": 0.9
                });
            }
            blackboard
        }

        /// Every (workflow, state, agent, rendered input) an Agent or
        /// ParallelAgents state of a built-in workflow hands an agent.
        fn rendered_agent_inputs() -> Vec<(String, String, String, String)> {
            let mut rendered = Vec::new();
            for (workflow, yaml) in WORKFLOWS {
                let raw: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
                let blackboard = stand_in_blackboard(&raw);
                for (state, body) in raw["spec"]["states"].as_mapping().unwrap() {
                    let state = state.as_str().unwrap().to_string();
                    let calls: Vec<&serde_yaml::Value> = match body["kind"].as_str() {
                        Some("Agent") => vec![body],
                        Some("ParallelAgents") => body["agents"]
                            .as_sequence()
                            .map(|agents| agents.iter().collect())
                            .unwrap_or_default(),
                        _ => continue,
                    };
                    for call in calls {
                        let agent =
                            render_like_worker(call["agent"].as_str().unwrap(), &blackboard);
                        let input =
                            render_like_worker(call["input"].as_str().unwrap(), &blackboard);
                        rendered.push((workflow.to_string(), state.clone(), agent, input));
                    }
                }
            }
            rendered
        }

        #[test]
        fn every_builtin_agent_state_input_is_accepted_by_its_agents_input_schema() {
            let schemas = agent_input_schemas();
            let mut refused = Vec::new();
            for (workflow, state, agent, input) in rendered_agent_inputs() {
                let schema = schemas.get(&agent).unwrap_or_else(|| {
                    panic!("{workflow} {state} names no built-in agent: {agent}")
                });
                if let Some(schema) = schema {
                    if let Some(reason) = refusal(schema, &input) {
                        refused.push(format!(
                            "{workflow} {state} -> {agent}: {reason}\nrendered input:\n{input}"
                        ));
                    }
                }
            }
            assert!(
                refused.is_empty(),
                "these Agent states hand their agent an input its input_schema refuses:\n{}",
                refused.join("\n\n")
            );
        }

        /// GENERATE_MISSING_AGENTS hands `agent-creator-agent` one JSON object:
        /// the request in `input`, the field its schema requires, and the
        /// planner's answer as JSON under `planner_output`.
        #[test]
        fn workflow_generator_hands_the_agent_creator_its_request_and_the_plan_as_one_object() {
            let (_, _, agent, input) = rendered_agent_inputs()
                .into_iter()
                .find(|(workflow, state, _, _)| {
                    workflow == "builtin-workflow-generator" && state == "GENERATE_MISSING_AGENTS"
                })
                .expect("the generator has GENERATE_MISSING_AGENTS");
            assert_eq!(agent, "agent-creator-agent");
            let object: JsonValue = serde_json::from_str(&input)
                .unwrap_or_else(|e| panic!("the rendered input is not JSON ({e}):\n{input}"));
            let request = object["input"]
                .as_str()
                .expect("`input` is the request text");
            for field in [
                "planner_output",
                "missing_agents",
                "missing_judge_agents",
                "generation_prompts",
                "judge_generation_prompts",
                "created",
            ] {
                assert!(
                    request.contains(field),
                    "the request names `{field}`: {request}"
                );
            }
            assert_eq!(object["planner_output"], stand_in_output());
        }
    }

    /// A path the volume does not hold is NOT_FOUND, not INTERNAL: on the
    /// 2026-12-13 Refresh, 1,675 GETATTRs of paths git probed for answered
    /// INTERNAL. A storage failure stays INTERNAL.
    #[test]
    fn a_missing_path_is_not_found_and_a_storage_failure_is_internal() {
        use crate::domain::fsal::FsalError;
        use crate::domain::storage::StorageError;
        for missing in [
            StorageError::FileNotFound("/repo/absent".into()),
            StorageError::NotFound("/repo/absent".into()),
        ] {
            assert_eq!(
                fsal_error_to_status(FsalError::Storage(missing)).code(),
                tonic::Code::NotFound
            );
        }
        assert_eq!(
            fsal_error_to_status(FsalError::Storage(StorageError::IoError(
                "the filer did not answer".into()
            )))
            .code(),
            tonic::Code::Internal
        );
    }

    /// ITEM-566: a storage that cannot answer at that moment (a volume's
    /// lease that could not be confirmed, a queue not yet in storage) is
    /// UNAVAILABLE, which the mount asks again for a call that changes
    /// nothing. A failure the storage answered stays INTERNAL.
    #[test]
    fn a_storage_unavailable_for_a_moment_is_unavailable() {
        use crate::domain::fsal::FsalError;
        use crate::domain::storage::StorageError;
        assert_eq!(
            fsal_error_to_status(FsalError::Storage(StorageError::Unavailable(
                "the volume's lease could not be confirmed".into()
            )))
            .code(),
            tonic::Code::Unavailable
        );
        for answered in [
            StorageError::IoError("the filer did not answer".into()),
            StorageError::Unknown("Failed to stat /src/a.rs: HTTP 500".into()),
        ] {
            assert_eq!(
                fsal_error_to_status(FsalError::Storage(answered)).code(),
                tonic::Code::Internal
            );
        }
    }

    /// ITEM-1418: a mode the FSAL refuses (a `chmod` to a mode a volume file
    /// does not keep) is PERMISSION_DENIED, which the FUSE mount answers
    /// EPERM (ADR-036 Update `file-modes-2026-12-22`, M5).
    #[test]
    fn a_refused_mode_is_permission_denied() {
        use crate::domain::fsal::FsalError;
        use crate::domain::storage::StorageError;
        assert_eq!(
            fsal_error_to_status(FsalError::Storage(StorageError::PermissionDenied(
                "mode 700 of /run.sh refused".into()
            )))
            .code(),
            tonic::Code::PermissionDenied
        );
    }
}

#[cfg(test)]
mod container_run_security_tests {
    use super::*;

    /// ADR-087 D5 (aegis-architecture ITEM-7): a ContainerRun step runs as
    /// the user its state declares, on a read-only root when its state says
    /// so (EXECUTE_CODE: 65534:65534, read-only).
    #[test]
    fn a_container_run_carries_its_declared_user_and_read_only_root() {
        let declared = ExecuteContainerRunRequest {
            run_as_user: "65534:65534".to_string(),
            read_only_root_filesystem: true,
            ..Default::default()
        };
        assert_eq!(
            container_run_security(&declared),
            (true, Some("65534:65534".to_string()))
        );
    }

    /// A step that declares neither keeps the image's user and a writable
    /// root; a blank user is no user.
    #[test]
    fn a_container_run_that_declares_neither_keeps_the_image_user() {
        assert_eq!(
            container_run_security(&ExecuteContainerRunRequest::default()),
            (false, None)
        );
        let blank = ExecuteContainerRunRequest {
            run_as_user: "  ".to_string(),
            ..Default::default()
        };
        assert_eq!(container_run_security(&blank), (false, None));
    }

    /// What the worker says is left of a step's own time is counted from when
    /// the call came. Text that is no number is refused, never taken as no
    /// end.
    #[tokio::test(start_paused = true)]
    async fn a_steps_own_time_ends_when_its_worker_says() {
        let now = tokio::time::Instant::now();
        let said = |left: &str| {
            let mut metadata = tonic::metadata::MetadataMap::new();
            metadata.insert("x-aegis-step-ends-in-ms", left.parse().unwrap());
            step_time_ends_at(&metadata)
        };
        let in_90_s = now + std::time::Duration::from_secs(90);
        assert_eq!(said("90000").unwrap(), Some(in_90_s));
        assert_eq!(said("0").unwrap(), Some(now));
        for no_number in ["", "-1", "soon"] {
            let refused = said(no_number).expect_err(no_number);
            assert_eq!(refused.code(), tonic::Code::InvalidArgument);
        }
        let unsaid = step_time_ends_at(&tonic::metadata::MetadataMap::new());
        assert_eq!(unsaid.unwrap(), None);
    }

    /// The handler takes both from the request, not from a constant.
    #[test]
    fn execute_container_run_reads_the_security_fields_from_the_request() {
        let src = include_str!("server.rs");
        let start = src.find("async fn execute_container_run(").unwrap();
        // In two parts, so that this line is not what is found.
        let call = concat!("use_case.", "run_called_until(");
        let end = start + src[start..].find(call).unwrap();
        let body = &src[start..end];
        assert!(
            !body.contains("read_only_root_filesystem: false"),
            "the step's read-only root is hard-coded off"
        );
        assert!(
            body.contains("container_run_security(&req)"),
            "the step's security fields are read from the request"
        );
    }
}

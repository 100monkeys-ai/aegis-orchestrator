// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Run Container Step Use Cases — BC-3 CI/CD (ADR-050)
//!
//! Application-layer orchestration for `ContainerRun` and `ParallelContainerRun`
//! workflow states. Delegates execution to the [`ContainerStepRunner`] domain trait
//! and applies retry logic and parallel completion strategies.

use crate::application::container_step_metrics::StepTry;
use crate::application::git_repo_service::{RunMount, RunRepositories, RunRepositoryError};
use crate::application::nfs_gateway::{NfsVolumeRegistry, VolumeRegistration};
use crate::application::state_services::ServiceSecrets;
use crate::application::step_log::StepLog;
use crate::domain::agent::ImagePullPolicy;
use crate::domain::events::ContainerRunEvent;
use crate::domain::execution::ExecutionId;
use crate::domain::fsal::FsalAccessPolicy;
use crate::domain::repository::WorkflowExecutionRepository;
use crate::domain::runtime::{
    ContainerStepConfig, ContainerStepError, ContainerStepRunner, LeftStep, RunEndpoint, StepCall,
};
use crate::domain::shared_kernel::VolumeId;
use crate::domain::step_log::{NewTry, Server, StepLogs};
use crate::domain::step_output::KeptOutput;
pub use crate::domain::workflow::RUN_ATTACHMENTS_VOLUME;
use crate::domain::workflow::{run_repository_volume, RUN_REPOSITORY_VOLUME};
use crate::domain::workflow::{
    ContainerRunConfig, ContainerService, ParallelCompletionStrategy, StateName,
};
use crate::domain::workspace_secrets::{RunSecrets, SecretRef, SecretValues};
use crate::infrastructure::event_bus::EventBus;
use chrono::Utc;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info, warn};

// ─── RunContainerStepUseCase ──────────────────────────────────────────────────

/// Input for a single container step execution.
#[derive(Clone)]
pub struct RunContainerStepInput {
    pub execution_id: ExecutionId,
    pub state_name: StateName,
    /// Logical name for the step (used in events and logs).
    pub name: String,
    pub image: String,
    pub image_pull_policy: ImagePullPolicy,
    pub command: Vec<String>,
    pub env: std::collections::HashMap<String, String>,
    pub workdir: Option<String>,
    pub volumes: Vec<crate::domain::runtime::ContainerVolumeMount>,
    pub resources: Option<crate::domain::runtime::ContainerResources>,
    pub registry_credentials: Option<String>,
    /// Maximum number of attempts (1 = no retry).
    pub max_attempts: u32,
    pub shell: bool,
    /// If true, the container's root filesystem is mounted read-only (ADR-087 D5).
    pub read_only_root_filesystem: bool,
    /// User the container process runs as, e.g. "65534:65534" (ADR-087 D5).
    pub run_as_user: Option<String>,
    /// What the step may reach through the network layer: its state's
    /// policy as the request carried it, read back and validated (AEGIS
    /// ADR-169 D1). The run's context bounds it at the step's start (D2).
    pub network: crate::domain::network_policy::NetworkPolicy,
    /// Workflow execution UUID that owns the workspace volume.
    pub workflow_execution_id: Option<uuid::Uuid>,
    /// The tenant of the workflow execution the step runs in, in which its
    /// repositories are read (AEGIS ADR-141 F6).
    pub tenant_id: crate::domain::tenant::TenantId,
    /// The step's dependency cache, its keys rendered (AEGIS ADR-050 E7).
    pub cache: Option<crate::domain::workflow::StepCache>,
    /// The step's run artifacts (AEGIS ADR-050 E8).
    pub artifacts: Option<crate::domain::workflow::StepArtifacts>,
}

/// Output from a single container step execution.
pub struct RunContainerStepOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    /// Number of attempts consumed (useful for telemetry).
    pub attempts: u32,
    /// What became of the step's cache and artifacts (AEGIS ADR-050 E7 item
    /// 8, E8).
    pub files: crate::application::step_files::StepFileOutcome,
    /// The paths the engine read out of the container, for the plan's
    /// collect requests in order.
    pub collected: Vec<Vec<crate::domain::runtime::CollectedArchive>>,
    /// What the network layer carried and refused for the step's container
    /// (AEGIS ADR-169 D11), with no refused name that holds one of the
    /// step's secret values. Empty for a step of no run, and where the
    /// node's networks say nothing of it.
    pub network: crate::domain::network_event::NetworkSummary,
}

/// Use case: run a single `ContainerRun` workflow state, applying retry logic.
///
/// Event publishing is handled by [`crate::infrastructure::container_step_runner::ContainerStepRunnerImpl`]
/// at the infrastructure layer. [`RunParallelContainerStepsUseCase`] holds its own `event_bus`
/// for the aggregated parallel completion event.
pub struct RunContainerStepUseCase {
    runner: Arc<dyn ContainerStepRunner>,
    /// Held while a step looks at the containers a dead process left for its
    /// run and takes or removes them, so two steps never read the same ones.
    left: tokio::sync::Mutex<()>,
    /// The runs' repositories a step may mount, and the gateway's registry
    /// it mounts them through (AEGIS ADR-141 F6). Unset: no step may.
    repositories: std::sync::OnceLock<(Arc<dyn StepRepositories>, NfsVolumeRegistry)>,
    /// The runs' attachments a step may mount, and the gateway's registry it
    /// mounts their copy through (AEGIS ADR-143 S4). Unset: no step may.
    attachments: std::sync::OnceLock<(Arc<dyn StepAttachments>, NfsVolumeRegistry)>,
    /// The runs' Carbon Forge trees a step may mount (AEGIS ADR-147 C4).
    /// Unset: no step may.
    trees: std::sync::OnceLock<Arc<dyn crate::domain::run_tree::RunTrees>>,
    /// The shared volumes their runs own that a step may mount (AEGIS
    /// ADR-050), and the gateway's registry it mounts them through. Unset:
    /// a step's volume entries are left as named.
    volumes: std::sync::OnceLock<(Arc<dyn StepVolumes>, NfsVolumeRegistry)>,
    /// Where the run's steps are placed on its step network and bound to
    /// their policy (AEGIS ADR-169 D8). Unset: no step runs.
    networks: std::sync::OnceLock<Arc<dyn StepNetworks>>,
    /// Where a step's `((secret.PATH#FIELD))` env references are read: the
    /// run's own workspace store (AEGIS ADR-157 D4). Unset: no step may name
    /// one.
    secrets: std::sync::OnceLock<(
        Arc<crate::infrastructure::secrets_manager::SecretsManager>,
        Arc<dyn crate::domain::proposed_run::ProposedRuns>,
    )>,
    /// Who may read a team's secret values (aegis-architecture ITEM-40).
    /// Unset: no step of a team's run reads one.
    readers: std::sync::OnceLock<Arc<dyn crate::domain::workspace_secrets::SecretReaders>>,
    /// What the runs' manifests declare for their steps. Unset: no step reads
    /// a secret.
    manifests: std::sync::OnceLock<Arc<dyn StepManifests>>,
    /// The deploy environments the runs' states name (Carbon Forge ADR-0217
    /// D3.9). The daemon always sets it. Unset: no step is held to one.
    environments: SharedEnvironments,
    /// Where a step's cache and artifacts are kept (AEGIS ADR-050 E7, E8).
    /// Unset: a step runs without them, and that is logged.
    files: std::sync::OnceLock<Arc<crate::application::step_files::StepFilesUseCase>>,
    /// The room the runs' states took on this server (AEGIS ADR-152, Update
    /// `steps-by-size-2026-12-23`). Unset: no step is held to it.
    rooms: std::sync::OnceLock<Arc<crate::application::step_room::StepRooms>>,
    /// Where what a step prints is kept while it runs, and the node it runs
    /// on (AEGIS ADR-050 E5). Unset: nobody can follow a step.
    logs: std::sync::OnceLock<(Arc<dyn StepLogs>, Server)>,
    /// This node's image store, which says which run built an unpushed
    /// image (aegis-architecture ITEM-287). Unset: a step naming an image
    /// only the store holds is refused.
    local_images: std::sync::OnceLock<Arc<dyn crate::domain::image_build::LocalImages>>,
    /// The steps in progress here, which their run's end ends, and the runs
    /// that ended last, which start no more steps.
    steps: parking_lot::Mutex<StepsOfRuns>,
}

/// The id a step's volumes are registered and mounted under, its own. The
/// worker names every step of a run by the run's id, which its events keep; a
/// registration or a mount under it would be shared by the run's concurrent
/// steps, and the first to end would take it from the others (zaru
/// ITEM-1776). A step already named by an id of its own keeps it.
fn mount_id_of(input: &RunContainerStepInput) -> ExecutionId {
    if input.workflow_execution_id == Some(input.execution_id.0) {
        ExecutionId::new()
    } else {
        input.execution_id
    }
}

/// The refusal of a step on a node with no network layer (AEGIS ADR-169
/// D8): no tenant container runs off its run's network.
pub const NO_NETWORK_LAYER: &str =
    "this node has no network layer (spec.network_layer), so it runs no container steps";

/// What stands in the log of a step on an edge host that names a cache
/// (DEC-117 clause 16): a cache is kept on our servers alone.
const NO_CACHE_ON_EDGE: &str =
    "[aegis] This step ran on an edge host, which has no cache, so it ran without its cache.\n";

/// A run's step network, as a step is placed on it (AEGIS ADR-169 D2, D8).
#[async_trait::async_trait]
pub trait StepNetworks: Send + Sync {
    /// Place a step of `state` in the workflow run `run` on the run's step
    /// network, bound to `declared` as the run's context bounds it; the
    /// refusal is a sentence naming the rule and the context.
    async fn place_step(
        &self,
        run: uuid::Uuid,
        tenant_id: &crate::domain::tenant::TenantId,
        state: &StateName,
        declared: &crate::domain::network_policy::NetworkPolicy,
    ) -> Result<crate::domain::runtime::RunEndpoint, String>;
    /// The edge host that has the networks of `run`, while this node holds
    /// it; `None` for a run on this node. By default, none.
    fn edge_host(&self, _run: uuid::Uuid) -> Option<uuid::Uuid> {
        None
    }
    /// The secrets a step may be given that `declared`, as the run's context
    /// bounds it, opens to any public host: those its version's registration
    /// acknowledged, as `<STATE>/<VARIABLE>` (AEGIS ADR-169, Update of
    /// 2026-12-24, item 7). `None` for a step it does not open. By default
    /// an open step may be given none.
    async fn open_step_secrets(
        &self,
        _run: uuid::Uuid,
        _tenant_id: &crate::domain::tenant::TenantId,
        declared: &crate::domain::network_policy::NetworkPolicy,
    ) -> Result<Option<Vec<String>>, String> {
        Ok(declared.admits_any_public_host().then(Vec::new))
    }
    /// Unbind a step at its end.
    async fn release_step(&self, run: uuid::Uuid, endpoint: &crate::domain::runtime::RunEndpoint);
    /// The run's CA certificate, in PEM, for the container at `endpoint`,
    /// where one of its rules has the network layer end TLS (D3). By
    /// default, none.
    async fn run_ca(
        &self,
        _run: uuid::Uuid,
        _endpoint: &crate::domain::runtime::RunEndpoint,
    ) -> Option<String> {
        None
    }
    /// What the network layer carried and refused for the container at
    /// `endpoint` since it was placed (D11). By default, nothing.
    async fn step_summary(
        &self,
        _run: uuid::Uuid,
        _endpoint: &crate::domain::runtime::RunEndpoint,
    ) -> crate::domain::network_event::NetworkSummary {
        crate::domain::network_event::NetworkSummary::default()
    }
    /// Place an image build of `state` on the run's step network, bound to
    /// `declared` as a step is (AEGIS ADR-174 D5). The build's `RUN`
    /// containers share the one address it is given. By default, as a step.
    async fn place_build(
        &self,
        run: uuid::Uuid,
        tenant_id: &crate::domain::tenant::TenantId,
        state: &StateName,
        declared: &crate::domain::network_policy::NetworkPolicy,
    ) -> Result<crate::domain::runtime::RunEndpoint, String> {
        self.place_step(run, tenant_id, state, declared).await
    }
    /// Unbind an image build at its end. By default, as a step.
    async fn release_build(&self, run: uuid::Uuid, endpoint: &crate::domain::runtime::RunEndpoint) {
        self.release_step(run, endpoint).await
    }
    /// Bind a step still running at `endpoint` after this process restarted,
    /// as [`Self::place_step`] bound it (AEGIS ADR-172 D1). By default,
    /// refused.
    async fn adopt_step(
        &self,
        _run: uuid::Uuid,
        _tenant_id: &crate::domain::tenant::TenantId,
        _state: &StateName,
        _declared: &crate::domain::network_policy::NetworkPolicy,
        _endpoint: &crate::domain::runtime::RunEndpoint,
    ) -> Result<(), String> {
        Err("this node's run networks do not outlive its process".to_string())
    }
    /// Remove the run's networks at its end. A workflow run's are removed on
    /// its own end event; a harness child's by what ran it (AEGIS ADR-172
    /// D1). By default, nothing.
    async fn end_run(&self, _run: uuid::Uuid) {}
    /// The runs whose networks a process that has since died left, and that
    /// have not come back (zaru ITEM-1946). By default, none.
    async fn left_runs(&self) -> Vec<uuid::Uuid> {
        Vec::new()
    }
    /// Give `addresses`, which containers that process started for `run`
    /// still have, to no other step of it. By default, nothing.
    async fn hold_left(
        &self,
        _run: uuid::Uuid,
        _addresses: &[std::net::Ipv4Addr],
    ) -> Result<(), String> {
        Ok(())
    }
    /// Remove the networks that process left for `run`, unless the run has
    /// come back. By default, nothing.
    async fn end_left(&self, _run: uuid::Uuid) {}
}

/// How a step starts: the id its volumes are mounted under, the worker's call
/// it is for, when its own time ends, which attempt it is, from 1, the container it takes over, if its
/// last try left one, whether all that container wrote before is known to be
/// stored, the secrets its environment holds, and its log. Until the step's
/// secrets are read, `secrets` are those the container it takes over holds.
struct StepStart {
    mounts: ExecutionId,
    call: Option<String>,
    ends_at: Option<tokio::time::Instant>,
    attempt: u32,
    taken: Option<LeftStep>,
    files_stored: bool,
    secrets: std::collections::HashMap<crate::domain::workspace_secrets::SecretRef, String>,
    log: Arc<StepLog>,
}

/// What a dead core left for a step that is sent again.
enum Left {
    /// No container the step may take over.
    Nothing,
    /// Its container, bound to its place again, with whether all it wrote
    /// before is known to be stored, and the secrets it was started with.
    Taken(Box<(RunEndpoint, LeftStep, bool, SecretValues)>),
    /// Its container could not be bound again and is removed, and files it
    /// wrote may be missing. The attempt it was, where that is known.
    Lost(Option<u32>),
}

/// The CA a step with a `tls: terminate` rule verifies that host by (AEGIS
/// ADR-169 D3); none for a step without one. A step that cannot be given it
/// could reach the host only by not verifying it, so it is refused.
async fn step_run_ca(
    networks: &dyn StepNetworks,
    run: uuid::Uuid,
    input: &RunContainerStepInput,
    endpoint: &crate::domain::runtime::RunEndpoint,
) -> Result<Option<String>, String> {
    let Some(rule) = input.network.terminate_rule() else {
        return Ok(None);
    };
    if input.read_only_root_filesystem {
        return Err(format!(
            "egress rule {rule} cannot be served: a step with a read-only root filesystem cannot be given the run's CA"
        ));
    }
    match networks.run_ca(run, endpoint).await {
        Some(ca) => Ok(Some(ca)),
        None => Err(format!(
            "egress rule {rule} cannot be served: the run has no CA to end TLS with"
        )),
    }
}

/// Refuse `run` of `tenant` when it reads no vault, whatever names the
/// secret; the refusal is a sentence. Carbon Forge ADR-0217 D2.4 and its
/// Update of 2026-12-23, and ADR-0229 D1.3: a proposed run, a run that
/// carries a lane's code and a shadow run read none, and a run whose record
/// cannot be read is not taken for one that may.
pub(crate) async fn may_read_the_vault(
    runs: &dyn crate::domain::proposed_run::ProposedRuns,
    tenant: &crate::domain::tenant::TenantId,
    run: uuid::Uuid,
) -> Result<(), String> {
    match runs.vault_refusal(tenant, run).await {
        Ok(None) => Ok(()),
        Ok(Some(refusal)) => Err(refusal.to_string()),
        Err(e) => {
            warn!(error = %e, "whether a step's run reads the vault could not be read");
            Err("the step's run could not be read, so its secret is not read".into())
        }
    }
}

/// Whether `run` of `tenant` may read a `((secret.…))` of its workspace; the
/// refusal is a sentence.
async fn may_read_secrets(
    proposed: &dyn crate::domain::proposed_run::ProposedRuns,
    readers: Option<&Arc<dyn crate::domain::workspace_secrets::SecretReaders>>,
    tenant: &crate::domain::tenant::TenantId,
    run: uuid::Uuid,
) -> Result<(), String> {
    may_read_the_vault(proposed, tenant, run).await?;
    if tenant.is_system() || !(tenant.is_team() || tenant.as_str().starts_with("u-")) {
        return Err("only a workspace's own run may name ((secret.…)) in a step's env".into());
    }
    // aegis-architecture ITEM-40 (Jeshua, Q-52): a team's secret values
    // reach only a run its owner or an admin started, or a workload a
    // team manager bound; when that cannot be read, none.
    if tenant.is_team() {
        let Some(readers) = readers else {
            return Err(
                "this node cannot read who started the run, so a team's ((secret.…)) is not read"
                    .into(),
            );
        };
        match readers.read_refusal(tenant, run).await {
            Ok(None) => {}
            Ok(Some(refusal)) => return Err(refusal.to_string()),
            Err(e) => {
                warn!(error = %e, "who started a step's run could not be read");
                return Err(
                    "who started the step's run could not be read, so its ((secret.…)) is not read"
                        .into(),
                );
            }
        }
    }
    Ok(())
}

/// The runs' deploy environments, shared with the network layer's reads,
/// which are wired before them.
type SharedEnvironments = Arc<
    std::sync::OnceLock<Arc<dyn crate::application::deploy_environment_service::StateEnvironments>>,
>;

/// The secret paths `policy` has the network layer inject (AEGIS ADR-172
/// D3).
fn injected_paths(
    policy: &crate::domain::network_policy::NetworkPolicy,
) -> Result<Vec<String>, String> {
    let mut paths = Vec::new();
    for inject in policy.egress.iter().filter_map(|rule| rule.inject.as_ref()) {
        paths.extend(
            crate::domain::workspace_secrets::references(&inject.secret)?
                .into_iter()
                .map(|(_, r)| r.path),
        );
    }
    Ok(paths)
}

/// [`RunSecrets`] over the workspace store a step's own secrets are read
/// from.
struct InjectedSecrets {
    /// Who the store's audit names as the reader.
    reader: &'static str,
    environments: SharedEnvironments,
    secrets: Arc<crate::infrastructure::secrets_manager::SecretsManager>,
    proposed: Arc<dyn crate::domain::proposed_run::ProposedRuns>,
    readers: Option<Arc<dyn crate::domain::workspace_secrets::SecretReaders>>,
}

#[async_trait::async_trait]
impl RunSecrets for InjectedSecrets {
    async fn read(
        &self,
        tenant: &crate::domain::tenant::TenantId,
        run: uuid::Uuid,
        reference: &SecretRef,
    ) -> Result<crate::domain::secrets::SensitiveString, String> {
        may_read_secrets(self.proposed.as_ref(), self.readers.as_ref(), tenant, run).await?;
        // Carbon Forge ADR-0217 D3.9: an environment's scoped secret is
        // injected only for a run that entered it.
        if let Some(environments) = self.environments.get() {
            environments
                .check_run_scope(tenant, run, &reference.path)
                .await?;
        }
        let at = reference.location(tenant);
        // Never the read cache: a revoked key stops at the next connection.
        self.secrets
            .read_secret_live(
                &at.effective_mount(),
                at.path(),
                &crate::domain::secrets::AccessContext::system(self.reader),
            )
            .await
            .ok()
            .and_then(|mut fields| fields.remove(&reference.field))
            .ok_or_else(|| {
                format!(
                    "the secret {}#{} could not be read from the workspace's secrets/",
                    reference.path, reference.field
                )
            })
    }
}

/// Whose env of a state it is: a step's or a service's, by its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvOf<'a> {
    Step(&'a str),
    Service(&'a str),
}

impl EnvOf<'_> {
    /// What it is called in a sentence.
    fn kind(self) -> &'static str {
        match self {
            EnvOf::Step(_) => "step",
            EnvOf::Service(_) => "service",
        }
    }

    /// How a registration names it in `state`: `<STATE>`, or
    /// `<STATE>.<service>`
    /// ([`crate::domain::workflow::Workflow::open_secret_variables`]).
    fn named_in(self, state: &StateName) -> String {
        match self {
            EnvOf::Step(_) => state.as_str().to_string(),
            EnvOf::Service(service) => format!("{}.{service}", state.as_str()),
        }
    }
}

/// A container about to start, as the secrets its env names are read for it.
struct EnvHolder<'a> {
    tenant: &'a crate::domain::tenant::TenantId,
    run: Option<uuid::Uuid>,
    state: &'a StateName,
    of: EnvOf<'a>,
    env: &'a std::collections::HashMap<String, String>,
    /// What it declares that it may reach.
    network: &'a crate::domain::network_policy::NetworkPolicy,
}

/// A service's secrets, read by every rule its state's step is held to (AEGIS
/// ADR-169, Update of 2026-12-24, item 7).
#[async_trait::async_trait]
impl ServiceSecrets for RunContainerStepUseCase {
    async fn of_service(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        run: uuid::Uuid,
        state: &StateName,
        service: &ContainerService,
    ) -> Result<SecretValues, String> {
        let environment = match self.environments.get() {
            Some(gate) => gate.admitted(tenant_id, run, state.as_str()).await?,
            None => None,
        };
        // A service reaches nothing it does not declare.
        let network = service
            .network
            .clone()
            .unwrap_or_else(crate::domain::network_policy::NetworkPolicy::deny_all);
        let holder = EnvHolder {
            tenant: tenant_id,
            run: Some(run),
            state,
            of: EnvOf::Service(&service.name),
            env: &service.env,
            network: &network,
        };
        self.read_env_secrets(holder, environment.as_deref()).await
    }
}

/// Why a step was not run: a refusal before any container, in its own
/// sentence (AEGIS ADR-141 F6, F7), or the step's own failure.
#[derive(Debug, thiserror::Error)]
pub enum RunContainerStepError {
    #[error("{0}")]
    Refused(String),
    #[error(transparent)]
    Step(#[from] ContainerStepError),
    /// The step's program ended well, but not all it wrote is in storage
    /// (AEGIS ADR-036: a failed drain fails the step).
    #[error("{0}")]
    NotStored(String),
    /// The step outlived a restart, and files it wrote before may be missing
    /// from storage.
    #[error("{0}")]
    FilesMayBeMissing(String),
}

/// The failure of the step `name`, taken over after a restart, when files it
/// wrote before may be missing from storage. It is not done (AEGIS ADR-036: a
/// step is complete only once its volumes are drained).
fn files_may_be_missing(name: &str, ended: &str) -> RunContainerStepError {
    RunContainerStepError::FilesMayBeMissing(format!(
        "The step '{name}' outlived a restart of AEGIS, and files it wrote before may be missing: it is not known that all were stored. {ended}"
    ))
}

/// Whether a step runs again by itself after its attempt `tried` of `allowed`
/// ended as `failed`, its files not all stored or perhaps missing. Its program
/// ran, and running it again may repeat what it did elsewhere, a deploy or a
/// publish: so only where the workflow's author has set a `retry` for it, and
/// no more often than that says (Q-47, answered by Jeshua). Answers what to
/// say of the attempt, or the failure to end with. Any other failure is
/// answered as it is.
fn run_again_after(
    failed: RunContainerStepError,
    tried: u32,
    allowed: u32,
) -> Result<String, RunContainerStepError> {
    let (missing, said) = match failed {
        RunContainerStepError::NotStored(said) => (false, said),
        RunContainerStepError::FilesMayBeMissing(said) => (true, said),
        other => return Err(other),
    };
    if tried < allowed {
        return Ok(format!(
            "Attempt {tried} of {allowed}: {said} The step was run again, as its state's `retry` allows."
        ));
    }
    let why = if allowed > 1 {
        format!("its state's `retry` allows {allowed} attempts, and none is known to be left")
    } else {
        "its state sets no `retry`, and running it again could repeat what it did elsewhere"
            .to_string()
    };
    let said = format!("{said} The step was not repeated: {why}.");
    Err(if missing {
        RunContainerStepError::FilesMayBeMissing(said)
    } else {
        RunContainerStepError::NotStored(said)
    })
}

/// How long a step that runs again waits until the volumes of its last attempt
/// are let go of: a lease's length and a little more.
const LET_GO_WITHIN: Duration = Duration::from_secs(30);

/// How long a step waits after its attempt `attempt` before the next: a second
/// for each made, 30 at most.
fn backoff_after(attempt: u32) -> Duration {
    Duration::from_secs(u64::from(attempt).min(30))
}

/// Add `line` to `text`, on a line of its own.
fn add_line(text: &mut String, line: &str) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(line);
    text.push('\n');
}

/// How long a step's end waits for what the step wrote to be in storage.
const STORED_WITHIN: Duration = Duration::from_secs(60);

/// The repositories a workflow run holds, as a ContainerRun step of it
/// mounts them (AEGIS ADR-141 F6).
#[async_trait::async_trait]
pub trait StepRepositories: Send + Sync {
    /// The working-tree mounts of the repositories the workflow execution
    /// `run` of `tenant_id` holds, in the order its start named them.
    async fn mounts_of_run(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        run: uuid::Uuid,
    ) -> Result<Vec<RunMount>, RunRepositoryError>;
}

/// The volumes a workflow run owns (AEGIS ADR-050,
/// `spec.storage.shared_volumes`), as a ContainerRun step of it mounts them
/// by the id the run's worker created them with.
#[async_trait::async_trait]
pub trait StepVolumes: Send + Sync {
    /// Where the volume `volume` lives, when the workflow execution `run`
    /// of `tenant_id` owns it; `None` when it is not the run's.
    async fn remote_path_of_run_volume(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        run: uuid::Uuid,
        volume: VolumeId,
    ) -> anyhow::Result<Option<String>>;

    /// Whether new files of `volume` may wait in memory before they are in
    /// storage (AEGIS ADR-036 Updates, storage step 4). By default, yes.
    async fn queues_writes(&self, _volume: VolumeId) -> anyhow::Result<bool> {
        Ok(true)
    }
}

/// Whether `volume` is one of the run `run`'s own: owned by that workflow
/// execution, in the run's tenant (AEGIS ADR-050).
pub fn run_owns_volume(
    volume: &crate::domain::volume::Volume,
    tenant_id: &crate::domain::tenant::TenantId,
    run: uuid::Uuid,
) -> bool {
    let owner = crate::domain::volume::VolumeOwnership::WorkflowExecution {
        workflow_execution_id: run,
    };
    volume.tenant_id == *tenant_id && volume.ownership == owner
}

/// [`StepVolumes`] read from the volume service: a volume is the run's when
/// [`run_owns_volume`] holds.
pub struct WorkflowRunVolumes {
    volumes: Arc<dyn crate::application::volume_manager::VolumeService>,
}

impl WorkflowRunVolumes {
    pub fn new(volumes: Arc<dyn crate::application::volume_manager::VolumeService>) -> Self {
        Self { volumes }
    }
}

#[async_trait::async_trait]
impl StepVolumes for WorkflowRunVolumes {
    async fn remote_path_of_run_volume(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        run: uuid::Uuid,
        volume: VolumeId,
    ) -> anyhow::Result<Option<String>> {
        let volume = self.volumes.get_volume(volume).await?;
        if !run_owns_volume(&volume, tenant_id, run) {
            return Ok(None);
        }
        let mount = volume.to_mount(
            std::path::PathBuf::new(),
            crate::domain::volume::AccessMode::ReadOnly,
        );
        Ok(Some(mount.remote_path))
    }

    /// Only a SeaweedFS volume's.
    async fn queues_writes(&self, volume: VolumeId) -> anyhow::Result<bool> {
        let volume = self.volumes.get_volume(volume).await?;
        Ok(matches!(
            volume.backend,
            crate::domain::volume::VolumeBackend::SeaweedFS { .. }
        ))
    }
}

/// What a run's manifest declares for its steps and services.
#[async_trait::async_trait]
pub trait StepManifests: Send + Sync {
    /// The env the manifest of the workflow run `run` declares for the step or
    /// service `of` of `state`, its templates not filled in; empty for one it
    /// does not have. A manifest that cannot be read is a refusal, and so is
    /// an env that names a secret in a way
    /// [`crate::domain::workflow::Workflow::reference_refusal`] refuses.
    async fn declared_env(
        &self,
        tenant: &crate::domain::tenant::TenantId,
        run: uuid::Uuid,
        state: &StateName,
        of: EnvOf<'_>,
    ) -> Result<std::collections::HashMap<String, String>, String>;
}

/// [`StepManifests`] read from the run's record and its workflow's stored
/// version.
pub struct RecordedStepManifests {
    executions: Arc<dyn WorkflowExecutionRepository>,
    workflows: Arc<dyn crate::domain::repository::WorkflowRepository>,
}

impl RecordedStepManifests {
    pub fn new(
        executions: Arc<dyn WorkflowExecutionRepository>,
        workflows: Arc<dyn crate::domain::repository::WorkflowRepository>,
    ) -> Self {
        Self {
            executions,
            workflows,
        }
    }
}

#[async_trait::async_trait]
impl StepManifests for RecordedStepManifests {
    async fn declared_env(
        &self,
        tenant: &crate::domain::tenant::TenantId,
        run: uuid::Uuid,
        state: &StateName,
        of: EnvOf<'_>,
    ) -> Result<std::collections::HashMap<String, String>, String> {
        let unread = |e: String| {
            warn!(execution_id = %run, error = %e, "a run's manifest could not be read for its step's secrets");
            "the manifest of the step's run could not be read, so its ((secret.…)) is not read"
                .to_string()
        };
        let execution = self
            .executions
            .find_by_id_for_tenant(tenant, ExecutionId(run))
            .await
            .map_err(|e| unread(e.to_string()))?
            .ok_or_else(|| unread("the run has no record".to_string()))?;
        let workflow = self
            .workflows
            .find_by_id_for_tenant(tenant, execution.workflow_id)
            .await
            .map_err(|e| unread(e.to_string()))?
            .ok_or_else(|| unread("the run's workflow has no record".to_string()))?;
        let declared = match of {
            EnvOf::Step(step) => workflow.container_step_env(state, step),
            EnvOf::Service(service) => workflow.service_env(state, service),
        };
        let env = declared.cloned().unwrap_or_default();
        match env
            .values()
            .find_map(|text| workflow.reference_refusal(text))
        {
            Some(reason) => Err(format!(
                "the env of {} {} {reason}, and register the workflow again",
                of.kind(),
                of.named_in(state)
            )),
            None => Ok(env),
        }
    }
}

/// [`SecretReaders`](crate::domain::workspace_secrets::SecretReaders) read
/// from the workflow execution's record (aegis-architecture ITEM-40; Jeshua,
/// Q-52). A run a workload started reads the team's secrets, because only a
/// team manager binds a workload (ADR-164: "For a team tenant, only a team
/// manager may call them"). A run a person started reads them when that
/// person is an active owner or admin of the team. Any other run reads none.
pub struct RecordedSecretReaders {
    workflow_executions: Arc<dyn WorkflowExecutionRepository>,
    roles: Arc<dyn crate::domain::workspace_secrets::TeamRoles>,
}

impl RecordedSecretReaders {
    pub fn new(
        workflow_executions: Arc<dyn WorkflowExecutionRepository>,
        roles: Arc<dyn crate::domain::workspace_secrets::TeamRoles>,
    ) -> Self {
        Self {
            workflow_executions,
            roles,
        }
    }
}

#[async_trait::async_trait]
impl crate::domain::workspace_secrets::SecretReaders for RecordedSecretReaders {
    async fn read_refusal(
        &self,
        team: &crate::domain::tenant::TenantId,
        run: uuid::Uuid,
    ) -> anyhow::Result<Option<&'static str>> {
        use crate::domain::workspace_secrets::{
            MEMBER_RUN_READS_NO_TEAM_SECRET, UNOWNED_RUN_READS_NO_TEAM_SECRET,
        };
        let execution = self
            .workflow_executions
            .find_by_id_for_tenant(team, ExecutionId(run))
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .ok_or_else(|| anyhow::anyhow!("workflow execution {run} has no record"))?;
        if execution.workload_initiator.is_some() {
            return Ok(None);
        }
        let Some(sub) = execution
            .initiating_user_sub
            .as_deref()
            .filter(|sub| !sub.is_empty())
        else {
            return Ok(Some(UNOWNED_RUN_READS_NO_TEAM_SECRET));
        };
        if self.roles.is_owner_or_admin(team, sub).await? {
            Ok(None)
        } else {
            Ok(Some(MEMBER_RUN_READS_NO_TEAM_SECRET))
        }
    }
}

/// [`TeamRoles`](crate::domain::workspace_secrets::TeamRoles) read from the
/// teams and their memberships.
pub struct RepositoryTeamRoles {
    teams: Arc<dyn crate::domain::team::TeamRepository>,
    memberships: Arc<dyn crate::domain::team::MembershipRepository>,
}

impl RepositoryTeamRoles {
    pub fn new(
        teams: Arc<dyn crate::domain::team::TeamRepository>,
        memberships: Arc<dyn crate::domain::team::MembershipRepository>,
    ) -> Self {
        Self { teams, memberships }
    }
}

#[async_trait::async_trait]
impl crate::domain::workspace_secrets::TeamRoles for RepositoryTeamRoles {
    async fn is_owner_or_admin(
        &self,
        team: &crate::domain::tenant::TenantId,
        sub: &str,
    ) -> anyhow::Result<bool> {
        use crate::domain::team::{MembershipRole, MembershipStatus};
        let Some(found) = self
            .teams
            .find_by_tenant_id(team)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
        else {
            return Ok(false);
        };
        Ok(self
            .memberships
            .find_by_team(&found.id)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .into_iter()
            .any(|m| {
                m.user_id == sub
                    && m.status == MembershipStatus::Active
                    && matches!(m.role, MembershipRole::Owner | MembershipRole::Admin)
            }))
    }
}

/// [`ProposedRuns`](crate::domain::proposed_run::ProposedRuns) read from the
/// workflow execution's record: its input's `carbon_pipeline.proposed`
/// (Carbon Forge ADR-0217 D2.4), then whether it carries a lane's code (its
/// Update of 2026-12-23), then its workload's token, which says whether it
/// is a shadow run (ADR-0229 D1.3). A run with no record is an error.
pub struct RecordedProposedRuns {
    workflow_executions: Arc<dyn WorkflowExecutionRepository>,
}

impl RecordedProposedRuns {
    pub fn new(workflow_executions: Arc<dyn WorkflowExecutionRepository>) -> Self {
        Self {
            workflow_executions,
        }
    }
}

#[async_trait::async_trait]
impl crate::domain::proposed_run::ProposedRuns for RecordedProposedRuns {
    async fn vault_refusal(
        &self,
        tenant: &crate::domain::tenant::TenantId,
        run: uuid::Uuid,
    ) -> anyhow::Result<Option<&'static str>> {
        use crate::domain::proposed_run::{
            carries_lane_code, is_proposed, LANE_RUN_READS_NO_VAULT, PROPOSED_RUN_READS_NO_VAULT,
            SHADOW_RUN_READS_NO_VAULT,
        };
        let execution = self
            .workflow_executions
            .find_by_id_for_tenant(tenant, ExecutionId(run))
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .ok_or_else(|| anyhow::anyhow!("workflow execution {run} has no record"))?;
        if workload_is_unrecorded(&execution) {
            return Ok(Some(
                crate::domain::proposed_run::UNRECORDED_WORKLOAD_READS_NO_VAULT,
            ));
        }
        if is_proposed(&execution.input) {
            return Ok(Some(PROPOSED_RUN_READS_NO_VAULT));
        }
        if carries_lane_code(&execution.input, execution.workload_initiator.as_ref()) {
            return Ok(Some(LANE_RUN_READS_NO_VAULT));
        }
        let shadow = execution
            .workload_initiator
            .as_ref()
            .is_some_and(|workload| workload.shadows());
        Ok(shadow.then_some(SHADOW_RUN_READS_NO_VAULT))
    }
}

/// Whether the run's record says a workload started it, and not which. What
/// such a run's token allows is not known, so it is given nothing by it.
fn workload_is_unrecorded(execution: &crate::domain::workflow::WorkflowExecution) -> bool {
    execution.workload_initiator.is_none()
        && matches!(
            execution.initiating_identity_kind,
            Some(crate::domain::iam::IdentityKind::Workload { .. })
        )
}

/// The cache pool of the runs [`workload_is_unrecorded`] names.
const UNRECORDED_WORKLOAD_POOL: &str = "apart|unrecorded";

/// [`CachePools`](crate::domain::cache_pool::CachePools) read from the
/// workflow execution's record: its input and the workload that started it
/// (AEGIS ADR-050 E10). A run with no record is an error.
pub struct RecordedCachePools {
    workflow_executions: Arc<dyn WorkflowExecutionRepository>,
}

impl RecordedCachePools {
    pub fn new(workflow_executions: Arc<dyn WorkflowExecutionRepository>) -> Self {
        Self {
            workflow_executions,
        }
    }
}

#[async_trait::async_trait]
impl crate::domain::cache_pool::CachePools for RecordedCachePools {
    async fn pool_of(
        &self,
        tenant: &crate::domain::tenant::TenantId,
        run: uuid::Uuid,
    ) -> anyhow::Result<crate::domain::cache_pool::RunPools> {
        use crate::domain::cache_pool::{CachePool, RunPools};
        let execution = self
            .workflow_executions
            .find_by_id_for_tenant(tenant, ExecutionId(run))
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .ok_or_else(|| anyhow::anyhow!("workflow execution {run} has no record"))?;
        if workload_is_unrecorded(&execution) {
            // Which tree its token signed is not known: it reads no
            // trusted pool.
            let own = CachePool::named(UNRECORDED_WORKLOAD_POOL);
            return Ok(RunPools::new(own, None));
        }
        Ok(RunPools::of_run(
            &execution.input,
            execution.workload_initiator.as_ref(),
        ))
    }
}

/// [`StepRepositories`] read from the workflow execution's record: its
/// `repositories`, as its person, through the git repository service's
/// [`RunRepositories`], which checks and holds them as for an agent state.
pub struct WorkflowRunRepositories {
    workflow_executions: Arc<dyn WorkflowExecutionRepository>,
    repositories: Arc<dyn RunRepositories>,
}

impl WorkflowRunRepositories {
    pub fn new(
        workflow_executions: Arc<dyn WorkflowExecutionRepository>,
        repositories: Arc<dyn RunRepositories>,
    ) -> Self {
        Self {
            workflow_executions,
            repositories,
        }
    }
}

#[async_trait::async_trait]
impl StepRepositories for WorkflowRunRepositories {
    async fn mounts_of_run(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        run: uuid::Uuid,
    ) -> Result<Vec<RunMount>, RunRepositoryError> {
        use crate::domain::git_repo::{parse_run_repositories, REPOSITORIES_INPUT_KEY};
        let Some(execution) = self
            .workflow_executions
            .find_by_id_for_tenant(tenant_id, ExecutionId(run))
            .await
            .map_err(|e| RunRepositoryError::Failed(e.into()))?
        else {
            return Ok(Vec::new());
        };
        let entries = match execution.input.get(REPOSITORIES_INPUT_KEY) {
            None => Vec::new(),
            Some(value) => parse_run_repositories(value)
                .map_err(|sentence| RunRepositoryError::Refused(sentence.to_string()))?,
        };
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        // A run whose record has ended released its repositories when it
        // ended; a mount would take the hold back with no later end to
        // release it (AEGIS ADR-136 G4).
        if matches!(
            execution.status,
            crate::domain::execution::ExecutionStatus::Completed
                | crate::domain::execution::ExecutionStatus::Failed
                | crate::domain::execution::ExecutionStatus::Cancelled
        ) {
            return Err(RunRepositoryError::Refused(
                "this run has ended, so its repositories are released".to_string(),
            ));
        }
        self.repositories
            .mounts_for_run(
                tenant_id,
                execution.initiating_user_sub.as_deref(),
                run,
                &entries,
            )
            .await
    }
}

/// The refusal of a step naming the run's repository when its run holds
/// none (AEGIS ADR-141 F6).
pub const STEP_RUN_HOLDS_NONE: &str = "this step names the run's repository and the run holds none";

/// The refusal of a step naming a repository by a label its run does not
/// hold (AEGIS ADR-141 F6).
pub fn step_run_holds_no_label(label: &str) -> String {
    format!("this step names the run's repository and the run holds no repository '{label}'")
}

/// The refusal of a step naming the run's repository on a node with no git
/// repository service: the sentence a run's start answers there.
const NO_GIT_REPOSITORY_SERVICE: &str =
    "this node has no git repository service, so a run cannot be given repositories";

/// The refusal of an attachment whose volume is not its run's person's
/// (AEGIS ADR-143 S4).
pub const ATTACHMENT_NOT_YOURS: &str = "this attachment is not yours";

/// The refusal of a step naming `attachments` in a run that carries none
/// (AEGIS ADR-143 S4).
pub const STEP_RUN_HAS_NO_ATTACHMENTS: &str =
    "this step reads the run's attachments and the run has none";

/// The refusal of a step naming `attachments` on a node whose steps are not
/// given their runs' attachments.
const NO_STEP_ATTACHMENTS: &str = "this node does not give steps their run's attachments";

/// Why a run's attachments were not given to a step: a refusal in its own
/// sentence, or a failure to copy them.
#[derive(Debug, thiserror::Error)]
pub enum RunAttachmentsError {
    #[error("{0}")]
    Refused(String),
    #[error(transparent)]
    Failed(#[from] anyhow::Error),
}

/// The copy of a run's attachments made for one step (AEGIS ADR-143 S4):
/// a volume owned by the workflow execution, each file at its `name`.
#[derive(Debug, Clone)]
pub struct StagedAttachments {
    pub volume_id: VolumeId,
    /// The volume's storage path, as the gateway registers it.
    pub remote_path: String,
}

/// The attachments a workflow run carries, as a ContainerRun step of it
/// mounts them (AEGIS ADR-143 S4).
#[async_trait::async_trait]
pub trait StepAttachments: Send + Sync {
    /// Before any container: each attachment the workflow execution `run` of
    /// `tenant_id` carries, its volume checked as the run's person's, copied
    /// at its `name` into a volume owned by `run` and created for the step
    /// `step`. `None`: the run carries none. Attachments of one name are
    /// named apart (S4a).
    async fn stage_for_step(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        run: uuid::Uuid,
        step: ExecutionId,
    ) -> Result<Option<StagedAttachments>, RunAttachmentsError>;

    /// Remove a step's copy when the step ends.
    async fn remove_staged(&self, staged: &StagedAttachments);
}

/// [`StepAttachments`] read from the workflow execution's record: its
/// `input.attachments`, each read as its person through the file service,
/// copied through the FSAL as the workflow execution into a volume the
/// volume service creates for the step.
pub struct WorkflowRunAttachments {
    workflow_executions: Arc<dyn WorkflowExecutionRepository>,
    volumes: Arc<dyn crate::application::volume_manager::VolumeService>,
    files: Arc<crate::application::file_operations_service::FileOperationsService>,
    fsal: Arc<crate::domain::fsal::AegisFSAL>,
}

impl WorkflowRunAttachments {
    pub fn new(
        workflow_executions: Arc<dyn WorkflowExecutionRepository>,
        volumes: Arc<dyn crate::application::volume_manager::VolumeService>,
        files: Arc<crate::application::file_operations_service::FileOperationsService>,
        fsal: Arc<crate::domain::fsal::AegisFSAL>,
    ) -> Self {
        Self {
            workflow_executions,
            volumes,
            files,
            fsal,
        }
    }

    /// Write each `(name, bytes)` at `/<name>` of the step's new `volume`,
    /// through the store the FSAL reads it from, as the file service
    /// writes. Only the backends the volume service creates hold a copy.
    async fn write_copies(
        &self,
        volume: &crate::domain::volume::Volume,
        contents: &[(String, Vec<u8>)],
    ) -> anyhow::Result<()> {
        use crate::domain::volume::VolumeBackend;
        let storage = self.fsal.storage_provider();
        for (name, data) in contents {
            if name.is_empty() || name.contains('/') || name == ".." || name == "." {
                anyhow::bail!("attachment '{name}' has no name a file can carry");
            }
            let path = match &volume.backend {
                VolumeBackend::HostPath { path } => path.join(name).to_string_lossy().to_string(),
                VolumeBackend::SeaweedFS { remote_path, .. } => format!("{remote_path}/{name}"),
                VolumeBackend::OpenDal { .. } => format!(
                    "/aegis/opendal/volumes/{}/{}/{name}",
                    volume.tenant_id, volume.id
                ),
                VolumeBackend::Seal { .. } => {
                    anyhow::bail!("a step's copy of its run's attachments needs local storage")
                }
            };
            let handle = storage
                .create_file(&path, 0o644)
                .await
                .map_err(|e| anyhow::anyhow!("attachment '{name}' could not be copied: {e}"))?;
            let written = storage.write_at(&handle, 0, data).await;
            let _ = storage.close_file(&handle).await;
            written.map_err(|e| anyhow::anyhow!("attachment '{name}' could not be copied: {e}"))?;
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl StepAttachments for WorkflowRunAttachments {
    async fn stage_for_step(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        run: uuid::Uuid,
        step: ExecutionId,
    ) -> Result<Option<StagedAttachments>, RunAttachmentsError> {
        use crate::domain::execution::{attachments_named_apart, AttachmentRef};
        use crate::domain::volume::{AccessMode, StorageClass, VolumeOwnership};
        let Some(execution) = self
            .workflow_executions
            .find_by_id_for_tenant(tenant_id, ExecutionId(run))
            .await
            .map_err(|e| RunAttachmentsError::Failed(e.into()))?
        else {
            return Ok(None);
        };
        let attachments: Vec<AttachmentRef> = match execution.input.get("attachments") {
            None | Some(serde_json::Value::Null) => Vec::new(),
            Some(value) => serde_json::from_value(value.clone()).map_err(|e| {
                RunAttachmentsError::Failed(anyhow::anyhow!(
                    "the run's attachments do not parse: {e}"
                ))
            })?,
        };
        if attachments.is_empty() {
            return Ok(None);
        }
        let Some(person) = execution.initiating_user_sub.as_deref() else {
            return Err(RunAttachmentsError::Refused(
                ATTACHMENT_NOT_YOURS.to_string(),
            ));
        };
        // Every attachment is checked before any is read or anything made.
        for attachment in &attachments {
            let volume = self
                .fsal
                .volume_repository()
                .find_by_id(attachment.volume_id)
                .await
                .map_err(|e| RunAttachmentsError::Failed(e.into()))?;
            let yours = volume.is_some_and(|v| {
                &v.tenant_id == tenant_id
                    && matches!(&v.ownership, VolumeOwnership::Persistent { owner } if owner == person)
            });
            if !yours {
                return Err(RunAttachmentsError::Refused(
                    ATTACHMENT_NOT_YOURS.to_string(),
                ));
            }
        }
        // The copy holds each file at its name, so two of one name are named
        // apart; a run `aegis.workflow.run` started has them so already.
        let attachments = attachments_named_apart(attachments);
        let mut contents = Vec::with_capacity(attachments.len());
        for attachment in &attachments {
            let content = self
                .files
                .read_file(&attachment.volume_id, tenant_id, person, &attachment.path)
                .await
                .map_err(|e| {
                    RunAttachmentsError::Failed(anyhow::anyhow!(
                        "attachment '{}' could not be read: {e}",
                        attachment.name
                    ))
                })?;
            contents.push((attachment.name.clone(), content.data));
        }
        let total: u64 = contents.iter().map(|(_, data)| data.len() as u64).sum();
        let volume_id = self
            .volumes
            .create_volume(
                format!(
                    "step-attachments-{}-{}",
                    step.0,
                    uuid::Uuid::new_v4().simple()
                ),
                tenant_id.clone(),
                StorageClass::ephemeral_hours(24),
                total.div_ceil(1024 * 1024).max(1),
                VolumeOwnership::workflow(run),
            )
            .await?;
        let staged = async {
            let volume = self.volumes.get_volume(volume_id).await?;
            self.write_copies(&volume, &contents).await?;
            anyhow::Ok(StagedAttachments {
                volume_id,
                remote_path: volume
                    .to_mount(std::path::PathBuf::from("/"), AccessMode::ReadOnly)
                    .remote_path,
            })
        }
        .await;
        match staged {
            Ok(staged) => Ok(Some(staged)),
            Err(e) => {
                if let Err(removal) = self.volumes.delete_volume(volume_id).await {
                    warn!(volume_id = %volume_id, error = %removal, "A step's copy of its run's attachments was not removed");
                }
                Err(RunAttachmentsError::Failed(e))
            }
        }
    }

    async fn remove_staged(&self, staged: &StagedAttachments) {
        if let Err(e) = self.volumes.delete_volume(staged.volume_id).await {
            warn!(
                volume_id = %staged.volume_id,
                error = %e,
                "A step's copy of its run's attachments was not removed"
            );
        }
    }
}

/// The refusal of a step whose run has ended: completed, failed or cancelled.
pub const RUN_HAS_ENDED: &str = "the run has ended, so it runs no more steps";

/// How many ended runs are remembered, so that a step asked for late is
/// refused. Far more than end while a request is on its way.
const ENDED_RUNS_KEPT: usize = 1024;

/// The runs with a step in progress here, and the runs that ended last.
#[derive(Default)]
struct StepsOfRuns {
    /// Each run with a step in progress: how many, and where they hear of the
    /// run's end.
    in_progress: std::collections::HashMap<uuid::Uuid, (usize, tokio::sync::watch::Sender<bool>)>,
    /// The runs that ended last, the oldest first.
    ended: std::collections::VecDeque<uuid::Uuid>,
}

/// One step in progress, until it is dropped.
struct StepInProgress<'a> {
    steps: &'a parking_lot::Mutex<StepsOfRuns>,
    run: uuid::Uuid,
    run_ended: tokio::sync::watch::Receiver<bool>,
}

impl<'a> StepInProgress<'a> {
    /// `None` when `run` has ended.
    fn begin(steps: &'a parking_lot::Mutex<StepsOfRuns>, run: uuid::Uuid) -> Option<Self> {
        let mut kept = steps.lock();
        if kept.ended.contains(&run) {
            return None;
        }
        let (count, told) = kept
            .in_progress
            .entry(run)
            .or_insert_with(|| (0, tokio::sync::watch::channel(false).0));
        *count += 1;
        let run_ended = told.subscribe();
        drop(kept);
        Some(Self {
            steps,
            run,
            run_ended,
        })
    }

    /// Answers once the step's run has ended.
    async fn run_ended(&mut self) {
        // Its sender is kept for as long as this step is counted.
        if self.run_ended.wait_for(|ended| *ended).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

impl Drop for StepInProgress<'_> {
    fn drop(&mut self) {
        let mut kept = self.steps.lock();
        let none_left = match kept.in_progress.get_mut(&self.run) {
            Some((count, _)) => {
                *count = count.saturating_sub(1);
                *count == 0
            }
            None => false,
        };
        if none_left {
            kept.in_progress.remove(&self.run);
        }
    }
}

/// A step's registrations with the gateway, for as long as the call that
/// runs it: taken away at the call's end, and when the call is dropped before
/// its end, as its run's end and a caller that goes away drop it (ITEM-566).
/// A step dropped while its container ran kept them otherwise, and with them
/// its volumes entered on this node, their leases renewed, until the process
/// ended.
struct StepRegistrations<'a> {
    of: &'a RunContainerStepUseCase,
    step: ExecutionId,
}

impl Drop for StepRegistrations<'_> {
    fn drop(&mut self) {
        self.of.put_back(self.step);
    }
}

impl RunContainerStepUseCase {
    /// The run `run` has ended: completed, failed or cancelled. Each of its
    /// steps in progress here ends as one whose caller went away does, so its
    /// container is removed and what it held is let go of; a step asked for
    /// afterwards is refused; and what a dead core left for the run is
    /// removed. Called before the run's networks are removed. Answers how
    /// many of its steps were in progress here.
    pub async fn end_run(&self, run: uuid::Uuid) -> usize {
        let in_progress = {
            let mut kept = self.steps.lock();
            if !kept.ended.contains(&run) {
                kept.ended.push_back(run);
                if kept.ended.len() > ENDED_RUNS_KEPT {
                    kept.ended.pop_front();
                }
            }
            match kept.in_progress.get(&run) {
                Some((count, told)) => {
                    told.send_replace(true);
                    *count
                }
                None => 0,
            }
        };
        self.remove_left_of(run).await;
        in_progress
    }

    pub fn new(runner: Arc<dyn ContainerStepRunner>) -> Self {
        Self {
            runner,
            left: tokio::sync::Mutex::new(()),
            repositories: std::sync::OnceLock::new(),
            attachments: std::sync::OnceLock::new(),
            trees: std::sync::OnceLock::new(),
            volumes: std::sync::OnceLock::new(),
            secrets: std::sync::OnceLock::new(),
            readers: std::sync::OnceLock::new(),
            manifests: std::sync::OnceLock::new(),
            environments: Arc::new(std::sync::OnceLock::new()),
            files: std::sync::OnceLock::new(),
            rooms: std::sync::OnceLock::new(),
            networks: std::sync::OnceLock::new(),
            logs: std::sync::OnceLock::new(),
            local_images: std::sync::OnceLock::new(),
            steps: parking_lot::Mutex::default(),
        }
    }

    /// Keep what each step prints in `logs` while it runs, as run on this
    /// node, `server` (AEGIS ADR-050 E5). Wired once at startup; a second
    /// call is ignored.
    pub fn set_step_logs(&self, logs: Arc<dyn StepLogs>, server: Server) {
        let _ = self.logs.set((logs, server));
    }

    /// Begin the log of the step `input` of `run`.
    async fn begin_log(
        &self,
        run: uuid::Uuid,
        input: &RunContainerStepInput,
        call: Option<&str>,
        taken_over: bool,
    ) -> StepLog {
        let (logs, server) = self.logs.get().cloned().unzip();
        let resources = input.resources.as_ref();
        let new = NewTry {
            execution_id: run,
            tenant_id: input.tenant_id.clone(),
            state_name: input.state_name.to_string(),
            step_name: input.name.clone(),
            call: call.map(str::to_string),
            taken_over,
            server: server.unwrap_or_else(|| Server {
                id: String::new(),
                name: String::new(),
            }),
            image: input.image.clone(),
            cpu_millis: resources.and_then(|r| r.cpu),
            memory: resources.and_then(|r| r.memory.clone()),
        };
        StepLog::begin(logs, new).await
    }

    /// Read which run built each unpushed image from `images`, this node's
    /// store (aegis-architecture ITEM-287). Wired once at startup; a second
    /// call is ignored.
    pub fn set_local_images(&self, images: Arc<dyn crate::domain::image_build::LocalImages>) {
        let _ = self.local_images.set(images);
    }

    /// Let a step mount its run's repository (AEGIS ADR-141 F6), registered
    /// with `registry`, the gateway agent states mount through. Wired once
    /// at startup, after the git repository service exists; a second call
    /// is ignored.
    pub fn set_run_repositories(
        &self,
        repositories: Arc<dyn StepRepositories>,
        registry: NfsVolumeRegistry,
    ) {
        let _ = self.repositories.set((repositories, registry));
    }

    /// Let a step mount its run's attachments (AEGIS ADR-143 S4), their
    /// copy registered with `registry`, the gateway agent states mount
    /// through. Wired once at startup; a second call is ignored.
    pub fn set_run_attachments(
        &self,
        attachments: Arc<dyn StepAttachments>,
        registry: NfsVolumeRegistry,
    ) {
        let _ = self.attachments.set((attachments, registry));
    }

    /// Let a step mount its run's tree (AEGIS ADR-147 C4), registered by
    /// `trees` with the gateway agent states mount through. Wired once at
    /// startup; a second call is ignored.
    pub fn set_run_trees(&self, trees: Arc<dyn crate::domain::run_tree::RunTrees>) {
        let _ = self.trees.set(trees);
    }

    /// Let a step mount the shared volumes its run owns (AEGIS ADR-050),
    /// registered with `registry`, the gateway agent states mount through.
    /// Wired once at startup; a second call is ignored.
    pub fn set_run_volumes(&self, volumes: Arc<dyn StepVolumes>, registry: NfsVolumeRegistry) {
        let _ = self.volumes.set((volumes, registry));
    }

    /// The store a step's secret references are read from (AEGIS ADR-157
    /// D4), and where a run is read as proposed or as a shadow run, whose
    /// steps read none (Carbon Forge ADR-0217 D2.4, ADR-0229 D1.3).
    pub fn with_secrets(
        self,
        secrets: Arc<crate::infrastructure::secrets_manager::SecretsManager>,
        proposed: Arc<dyn crate::domain::proposed_run::ProposedRuns>,
    ) -> Self {
        let _ = self.secrets.set((secrets, proposed));
        self
    }

    /// Who may read a team's secret values in a run (aegis-architecture
    /// ITEM-40). Wired once at startup; a second call is ignored. Unset, no
    /// step of a team's run reads one.
    pub fn set_secret_readers(
        &self,
        readers: Arc<dyn crate::domain::workspace_secrets::SecretReaders>,
    ) {
        let _ = self.readers.set(readers);
    }

    /// Where a run's manifest is read for the secrets its steps are given.
    /// Wired once at startup; a second call is ignored. Unset, no step reads
    /// one.
    pub fn set_step_manifests(&self, manifests: Arc<dyn StepManifests>) {
        let _ = self.manifests.set(manifests);
    }

    /// Whether `run` of `tenant` may have an image pulled with registry
    /// credentials of its workspace (aegis-architecture ITEM-590); the
    /// refusal is a sentence. In a team and for a person, the rule is the one
    /// a step's `((secret.…))` is read by. An organisation's run may, and the
    /// shared tenant, which is nobody's workspace, has none to use. That a
    /// run which reads no vault uses none is asked before, for every tenant
    /// ([`may_read_the_vault`]).
    ///
    /// Any workspace's credentials `named` under its `secrets/` are used
    /// only by a state in an environment that path is scoped to, if it is
    /// scoped (Carbon Forge ADR-0217 D3.9); `entered` is the state's.
    async fn may_use_registry_credentials(
        &self,
        tenant: &crate::domain::tenant::TenantId,
        run: uuid::Uuid,
        entered: Option<&str>,
        named: &str,
    ) -> Result<(), String> {
        let not_used = |refusal: String| format!("registry_credentials are not used: {refusal}");
        if tenant.is_consumer() {
            return Err(not_used(
                "only a workspace's own run may name them".to_string(),
            ));
        }
        if tenant.is_team() || tenant.as_str().starts_with("u-") {
            let Some((_, proposed)) = self.secrets.get() else {
                return Err("this node has no secret store for registry_credentials".into());
            };
            may_read_secrets(proposed.as_ref(), self.readers.get(), tenant, run)
                .await
                .map_err(not_used)?;
        }
        // The platform's own runs read the global mount, which no
        // environment scopes.
        let Some(environments) = self.environments.get().filter(|_| !tenant.is_system()) else {
            return Ok(());
        };
        match crate::domain::workspace_secrets::registry_secret_path(tenant, named)? {
            Some(path) => environments
                .check_scopes(tenant, entered, &[path])
                .await
                .map_err(not_used),
            None => Ok(()),
        }
    }

    /// Hold every step to its state's deploy environment (Carbon Forge
    /// ADR-0217 D3.9). Wired once at startup; a second call is ignored.
    pub fn set_state_environments(
        &self,
        environments: Arc<dyn crate::application::deploy_environment_service::StateEnvironments>,
    ) {
        let _ = self.environments.set(environments);
    }

    /// Read each `((secret.PATH#FIELD))` in the step's env
    /// ([`Self::read_env_secrets`]) and fill it in. Answers the values read, so
    /// the output can be scrubbed.
    async fn resolve_step_secrets(
        &self,
        input: &mut RunContainerStepInput,
        environment: Option<&str>,
    ) -> Result<SecretValues, RunContainerStepError> {
        let holder = EnvHolder {
            tenant: &input.tenant_id,
            run: input.workflow_execution_id,
            state: &input.state_name,
            of: EnvOf::Step(&input.name),
            env: &input.env,
            network: &input.network,
        };
        let values = self
            .read_env_secrets(holder, environment)
            .await
            .map_err(RunContainerStepError::Refused)?;
        for value in input.env.values_mut() {
            *value = crate::domain::workspace_secrets::render(value, &values)
                .map_err(RunContainerStepError::Refused)?;
        }
        Ok(values)
    }

    /// The value of each `((secret.PATH#FIELD))` in the env of `holder`, read
    /// from the run's own workspace. A system or shared tenant names none; a
    /// reference that cannot be read refuses the container, naming it, never a
    /// value. `environment` is the deploy environment its state has entered.
    async fn read_env_secrets(
        &self,
        holder: EnvHolder<'_>,
        environment: Option<&str>,
    ) -> Result<SecretValues, String> {
        use crate::domain::workspace_secrets::{names_only_declared, openings, references};
        let (kind, named) = (holder.of.kind(), holder.of.named_in(holder.state));
        let holding: std::collections::BTreeMap<String, usize> = holder
            .env
            .iter()
            .map(|(variable, value)| (variable.clone(), openings(value)))
            .filter(|(_, opened)| *opened > 0)
            .collect();
        // AEGIS ADR-169, Update of 2026-12-24, item 7: counted as filled in,
        // so a reference that came with the run's input is seen too, and one
        // half written.
        let asked = (holding.is_empty(), self.networks.get(), holder.run);
        if let (false, Some(networks), Some(run)) = asked {
            let acknowledged = networks
                .open_step_secrets(run, holder.tenant, holder.network)
                .await?;
            if let Some((variable, _)) = acknowledged.and_then(|acknowledged| {
                holding.iter().find(|(variable, opened)| {
                    let entry = format!("{named}/{variable}");
                    acknowledged.iter().filter(|a| **a == entry).count() != **opened
                })
            }) {
                return Err(format!(
                    "variable {variable} of {kind} {named} holds a ((secret.…)) that this workflow's registration did not acknowledge, and the {kind} may reach any host: write each reference in the workflow's manifest and register the workflow again, acknowledging the warning, or give the {kind} a network that names its hosts"
                ));
            }
        }
        let mut wanted = Vec::new();
        for value in holder.env.values() {
            wanted.extend(references(value)?.into_iter().map(|(_, r)| r));
        }
        let mut values = SecretValues::new();
        if wanted.is_empty() {
            return Ok(values);
        }
        let Some((store, proposed)) = self.secrets.get() else {
            return Err("this node has no secret store for a step's ((secret.…))".into());
        };
        let Some(run) = holder.run else {
            return Err("a step that names no workflow run reads no ((secret.…))".into());
        };
        let tenant = holder.tenant;
        may_read_secrets(proposed.as_ref(), self.readers.get(), tenant, run).await?;
        // Every step and service is given the secrets its manifest names,
        // whatever it may reach.
        let Some(manifests) = self.manifests.get() else {
            return Err(
                "this node cannot read the manifest of the step's run, so its ((secret.…)) is not read"
                    .into(),
            );
        };
        let declared = manifests
            .declared_env(tenant, run, holder.state, holder.of)
            .await?;
        let text_of = |variable: &str| declared.get(variable).map_or("", String::as_str);
        if let Some(variable) = holding.keys().find(|variable| {
            !names_only_declared(text_of(variable.as_str()), &holder.env[variable.as_str()])
        }) {
            return Err(format!(
                "variable {variable} of {kind} {named} holds a ((secret.…)) that the workflow's manifest does not name there, and a run's input never names a secret: take the reference out of the input, write it in the manifest in the env of the {kind} that uses it, with any other template in a variable of its own, and register the workflow again"
            ));
        }
        // Carbon Forge ADR-0217 D3.9: an environment's scoped secrets are
        // read only by a state that entered it. Asked after the manifest, so
        // it answers only for a secret the manifest names.
        if let Some(environments) = self.environments.get() {
            let paths: Vec<String> = wanted.iter().map(|r| r.path.clone()).collect();
            environments
                .check_scopes(tenant, environment, &paths)
                .await?;
        }
        for r in wanted {
            if values.contains_key(&r) {
                continue;
            }
            let at = r.location(tenant);
            let read = store
                .read_secret_field(
                    &at.effective_mount(),
                    at.path(),
                    &r.field,
                    &crate::domain::secrets::AccessContext::system("aegis-step-secrets"),
                )
                .await
                .map_err(|_| {
                    format!(
                        "the step's secret {}#{} could not be read from the workspace's secrets/",
                        r.path, r.field
                    )
                })?;
            values.insert(r, read.expose().to_string());
        }
        Ok(values)
    }

    /// Which runs read no vault, as this node reads them. None where the
    /// node has no secret store.
    pub fn proposed_runs(&self) -> Option<Arc<dyn crate::domain::proposed_run::ProposedRuns>> {
        self.secrets.get().map(|(_, runs)| runs.clone())
    }

    /// Where the network layer reads a secret it injects for a run (AEGIS
    /// ADR-172 D3): the store a step's own `((secret.…))` is read from, under
    /// the same refusals. None where the node has no secret store.
    pub fn run_secrets(&self) -> Option<Arc<dyn RunSecrets>> {
        self.secrets_read_as("aegis-network-layer")
    }

    /// Where a secret a step on an edge names in its env is read (AEGIS
    /// ADR-162 D10, zaru ITEM-818): as [`Self::run_secrets`] reads, under the
    /// same refusals. None where the node has no secret store.
    pub fn edge_step_secrets(&self) -> Option<Arc<dyn RunSecrets>> {
        self.secrets_read_as("aegis-edge-step-secrets")
    }

    fn secrets_read_as(&self, reader: &'static str) -> Option<Arc<dyn RunSecrets>> {
        let (secrets, proposed) = self.secrets.get()?;
        Some(Arc::new(InjectedSecrets {
            reader,
            environments: self.environments.clone(),
            secrets: secrets.clone(),
            proposed: proposed.clone(),
            readers: self.readers.get().cloned(),
        }))
    }

    /// Place every step on its run's step network (AEGIS ADR-169 D8).
    /// Wired once at startup; a second call is ignored.
    pub fn set_step_networks(&self, networks: Arc<dyn StepNetworks>) {
        let _ = self.networks.set(networks);
    }

    /// Hold every step to the room its state took. Wired once at startup; a
    /// second call is ignored.
    pub fn set_step_rooms(&self, rooms: Arc<crate::application::step_room::StepRooms>) {
        let _ = self.rooms.set(rooms);
    }

    /// Keep a step's cache and artifacts with `files` (AEGIS ADR-050 E7, E8).
    pub fn with_step_files(
        self,
        files: Arc<crate::application::step_files::StepFilesUseCase>,
    ) -> Self {
        let _ = self.files.set(files);
        self
    }

    /// Run one ContainerRun state's step: placed on its run's step network
    /// under its policy as the run's context bounds it (ADR-169 D2, D8),
    /// its run's repository resolved to a mount through the gateway (F6),
    /// each refused before any container when it cannot be, then
    /// `execute`.
    pub async fn run(
        &self,
        input: RunContainerStepInput,
    ) -> Result<RunContainerStepOutput, RunContainerStepError> {
        self.run_called(input, None).await
    }

    /// [`Self::run`] for the worker's `call`, which it names again when it
    /// sends the step again. After this node's core restarted, a step sent
    /// again takes over the container its first try started; any other
    /// container a dead core left for the same step is removed first (zaru
    /// ITEM-1946).
    pub async fn run_called(
        &self,
        input: RunContainerStepInput,
        call: Option<String>,
    ) -> Result<RunContainerStepOutput, RunContainerStepError> {
        self.run_called_until(input, call, None).await
    }

    /// [`Self::run_called`] for a step whose own time ends at `ends_at`,
    /// where its `call` is named. What comes before its container starts is
    /// part of that time: an earlier step of its state that still ends, its
    /// image's pull, its cache. Its state's wait for room on a server is not:
    /// the worker asks for the step only after it.
    pub async fn run_called_until(
        &self,
        input: RunContainerStepInput,
        call: Option<String>,
        ends_at: Option<tokio::time::Instant>,
    ) -> Result<RunContainerStepOutput, RunContainerStepError> {
        let Some(networks) = self.networks.get().cloned() else {
            drop(StepTry::begin());
            return Err(RunContainerStepError::Refused(NO_NETWORK_LAYER.to_string()));
        };
        let mut step_try = StepTry::begin();
        let Some(run) = input.workflow_execution_id else {
            return Err(RunContainerStepError::Refused(
                "a container step names no workflow run, so it has no run network".to_string(),
            ));
        };
        // The image is named in full from here on, so what is checked is what
        // runs. One only this node's store holds runs only for the run whose
        // image.build tagged it there (aegis-architecture ITEM-287).
        let image = crate::domain::step_image::of_this_node()
            .admit_in_run(
                self.local_images.get().map(|images| images.as_ref()),
                &input.image,
                &input.tenant_id,
                run,
            )
            .await
            .map_err(RunContainerStepError::Refused)?;
        let input = RunContainerStepInput { image, ..input };
        // A step whose run reads no vault is refused here for a secret the
        // network layer would inject and for its image's credentials, which
        // are read later and outside this use case (Carbon Forge ADR-0217,
        // Update of 2026-12-23, C1). A secret of its env is refused where it
        // is resolved.
        let injected = injected_paths(&input.network).map_err(RunContainerStepError::Refused)?;
        if !injected.is_empty() || input.registry_credentials.is_some() {
            if let Some((_, runs)) = self.secrets.get() {
                may_read_the_vault(runs.as_ref(), &input.tenant_id, run)
                    .await
                    .map_err(RunContainerStepError::Refused)?;
            }
        }
        // Carbon Forge ADR-0217 D3.9: a state in an environment its run has
        // not entered is refused here, before its place, its mounts and its
        // secrets.
        let environment = match self.environments.get() {
            Some(environments) => {
                let entered = environments
                    .admitted(&input.tenant_id, run, input.state_name.as_str())
                    .await
                    .map_err(RunContainerStepError::Refused)?;
                if !injected.is_empty() {
                    environments
                        .check_scopes(&input.tenant_id, entered.as_deref(), &injected)
                        .await
                        .map_err(RunContainerStepError::Refused)?;
                }
                entered
            }
            None => None,
        };
        if let Some(named) = input.registry_credentials.as_deref() {
            self.may_use_registry_credentials(&input.tenant_id, run, environment.as_deref(), named)
                .await
                .map_err(RunContainerStepError::Refused)?;
        }
        // Held until the step has ended.
        let _in_room = match self.rooms.get() {
            Some(rooms) => rooms
                .admit(
                    &input.tenant_id,
                    run,
                    input.state_name.as_str(),
                    input.resources.as_ref(),
                )
                .await
                .map_err(RunContainerStepError::Refused)?,
            None => None,
        };
        // After its room: a step that waited for it past its run's end is
        // refused here.
        let Some(mut in_progress) = StepInProgress::begin(&self.steps, run) else {
            return Err(RunContainerStepError::Refused(RUN_HAS_ENDED.to_string()));
        };
        // An error leaves the container as it is: it goes on, and so does its
        // log.
        let left = self
            .take_or_remove_left(networks.as_ref(), run, &input, call.as_deref())
            .await?;
        let goes_on = !matches!(left, Left::Nothing);
        let log = self.begin_log(run, &input, call.as_deref(), goes_on).await;
        let log = Arc::new(log);
        // An attempt a dead core did not number may have been the last.
        let allowed = input.max_attempts.max(1);
        let numbered = |attempt: Option<u32>| attempt.unwrap_or(allowed).clamp(1, allowed);
        let mut earlier = Vec::new();
        let mut attempt = 1;
        let mut taken = None;
        match left {
            Left::Nothing => {}
            Left::Taken(left) => {
                attempt = numbered(left.1.attempt);
                taken = Some(*left);
            }
            Left::Lost(tried) => {
                let ended = "Its container could not be taken over and was removed.";
                let failed = files_may_be_missing(&input.name, ended);
                match run_again_after(failed, numbered(tried), allowed) {
                    Ok(said) => {
                        log.will_retry(&said).await;
                        log.next_try().await;
                        earlier.push(said);
                    }
                    Err(failed) => {
                        log.end(None, Some(&failed.to_string())).await;
                        return Err(failed);
                    }
                }
                attempt = numbered(tried) + 1;
            }
        }
        let (endpoint, taken, files_stored, secrets) = match taken {
            Some((endpoint, left, files_stored, secrets)) => {
                (endpoint, Some(left), files_stored, secrets)
            }
            None => match networks
                .place_step(run, &input.tenant_id, &input.state_name, &input.network)
                .await
            {
                Ok(endpoint) => (endpoint, None, true, SecretValues::new()),
                Err(refusal) => {
                    log.end(None, Some(&refusal)).await;
                    return Err(RunContainerStepError::Refused(refusal));
                }
            },
        };
        let start = StepStart {
            mounts: taken
                .as_ref()
                .map_or_else(|| mount_id_of(&input), |left| left.mounts),
            call,
            ends_at,
            attempt,
            taken,
            files_stored,
            secrets,
            log: log.clone(),
        };
        let attempts = async {
            match step_run_ca(networks.as_ref(), run, &input, &endpoint).await {
                Ok(run_ca) => {
                    let placed = (&endpoint, run_ca);
                    self.run_attempts(input, start, placed, environment.as_deref(), earlier)
                        .await
                }
                Err(refusal) => Err(RunContainerStepError::Refused(refusal)),
            }
        };
        // Its run's end ends the step as a caller that goes away does: what
        // was running it is dropped, so its container is removed and what it
        // held is let go of, and it is not tried again.
        let result = tokio::select! {
            result = attempts => result,
            () = in_progress.run_ended() => {
                Err(RunContainerStepError::Refused(RUN_HAS_ENDED.to_string()))
            }
        };
        networks.release_step(run, &endpoint).await;
        match &result {
            Ok(output) => log.end(Some(output.exit_code), None).await,
            Err(e) => log.end(None, Some(&e.to_string())).await,
        }
        step_try.ended(&result);
        result
    }

    /// Run the step on its place, and again after an attempt whose files are
    /// not all stored or may be missing, where [`run_again_after`] says so.
    /// Each attempt's container is gone and its volumes are let go of before
    /// the next one starts anew. `earlier` says what became of the attempts
    /// before; the step's error output, or its failure, says it too. Each
    /// attempt has a log of its own.
    async fn run_attempts(
        &self,
        input: RunContainerStepInput,
        mut start: StepStart,
        (endpoint, run_ca): (&RunEndpoint, Option<String>),
        environment: Option<&str>,
        mut earlier: Vec<String>,
    ) -> Result<RunContainerStepOutput, RunContainerStepError> {
        let allowed = input.max_attempts.max(1);
        loop {
            let (call, ends_at) = (start.call.clone(), start.ends_at);
            let log = start.log.clone();
            let mut tried = start.attempt;
            let place = (endpoint.clone(), run_ca.clone());
            let ended = self
                .run_placed(input.clone(), start, place, environment, &mut tried)
                .await;
            let with_earlier = |said: String| {
                let mut all = earlier.clone();
                all.push(said);
                all.join(" ")
            };
            let failed = match ended {
                Ok(mut output) => {
                    for said in &earlier {
                        add_line(&mut output.stderr, said);
                    }
                    return Ok(output);
                }
                // Its program ran before. The worker would send the step
                // again after this error, its attempts counted from 1.
                Err(RunContainerStepError::Step(e)) if !earlier.is_empty() => {
                    let said = with_earlier(format!("The step then failed: {e}."));
                    return Err(RunContainerStepError::NotStored(said));
                }
                Err(failed) => failed,
            };
            let said = run_again_after(failed, tried, allowed).map_err(|failed| match failed {
                RunContainerStepError::NotStored(said) => {
                    RunContainerStepError::NotStored(with_earlier(said))
                }
                RunContainerStepError::FilesMayBeMissing(said) => {
                    RunContainerStepError::FilesMayBeMissing(with_earlier(said))
                }
                other => other,
            })?;
            warn!(step_name = %input.name, attempt = tried, allowed, said = %said, "a step is run again");
            log.will_retry(&said).await;
            earlier.push(said);
            tokio::time::sleep(backoff_after(tried)).await;
            log.next_try().await;
            start = StepStart {
                mounts: mount_id_of(&input),
                call,
                ends_at,
                attempt: tried + 1,
                taken: None,
                files_stored: true,
                secrets: Default::default(),
                log,
            };
        }
    }

    /// Whether all that the step of `left` wrote before this core started is
    /// known to be in storage, volume by volume. One it only reads, or whose
    /// files never wait in memory, lost nothing. An error when that cannot be
    /// read now: the container is left as it is, for the step sent again.
    async fn files_stored_before(
        &self,
        input: &RunContainerStepInput,
        left: &LeftStep,
    ) -> Result<bool, RunContainerStepError> {
        let Some((volumes, registry)) = self.volumes.get() else {
            return Ok(true);
        };
        // `left` names the volumes in the order the step does.
        for (index, name) in left.volumes.iter().enumerate() {
            let reads_only = input.volumes.get(index).is_some_and(|v| v.read_only);
            let Ok(id) = uuid::Uuid::parse_str(name) else {
                continue;
            };
            if reads_only {
                continue;
            }
            let volume = VolumeId(id);
            let stored = async {
                Ok::<_, anyhow::Error>(
                    !volumes.queues_writes(volume).await?
                        || registry.stored_before_this_start(volume).await?,
                )
            };
            match stored.await {
                Ok(true) => {}
                Ok(false) => return Ok(false),
                Err(e) => {
                    warn!(step_name = %input.name, volume_id = %volume, error = %format!("{e:#}"), "whether a left step's files are stored could not be read; its container is left as it is");
                    return Err(RunContainerStepError::Step(
                        ContainerStepError::VolumeMountFailed {
                            volume: volume.to_string(),
                            error: "after a restart it could not be read whether all of its files are stored".to_string(),
                        },
                    ));
                }
            }
        }
        Ok(true)
    }

    /// The secrets the container of `left` was started with: one may have
    /// changed since, and the container prints the one it has. An error when
    /// the engine does not say: the container is left as it is, for the step
    /// sent again.
    async fn secrets_of_left(
        &self,
        input: &RunContainerStepInput,
        left: &LeftStep,
    ) -> Result<SecretValues, RunContainerStepError> {
        use crate::domain::workspace_secrets::{earlier_values, openings};
        if !input.env.values().any(|value| openings(value) > 0) {
            return Ok(SecretValues::new());
        }
        let held = self.runner.env_of_left(left).await.inspect_err(|e| {
            warn!(step_name = %input.name, container_id = %left.container, error = %e, "what a left container was started with could not be read; it is left as it is");
        })?;
        Ok(earlier_values(&input.env, &held))
    }

    /// The container a dead core left for this very step, bound to its place
    /// again, with whether all it wrote before is known to be stored and the
    /// secrets it was started with; any other it left for the same step is
    /// removed, and those of the run's other steps keep their addresses.
    async fn take_or_remove_left(
        &self,
        networks: &dyn StepNetworks,
        run: uuid::Uuid,
        input: &RunContainerStepInput,
        call: Option<&str>,
    ) -> Result<Left, RunContainerStepError> {
        let _one_at_a_time = self.left.lock().await;
        let (mine, others): (Vec<_>, Vec<_>) = self
            .runner
            .left_steps(run)
            .await
            .into_iter()
            .partition(|left| {
                left.state_name == input.state_name.as_str() && left.step_name == input.name
            });
        let held: Vec<std::net::Ipv4Addr> = others
            .iter()
            .filter_map(|left| left.endpoint.as_ref().map(|endpoint| endpoint.address))
            .collect();
        if !held.is_empty() {
            if let Err(e) = networks.hold_left(run, &held).await {
                warn!(run = %run, error = %e, "the addresses of a run's left containers are not held");
            }
        }
        let mut taken = None;
        let mut lost = None;
        for left in mine {
            // The run's CA went with the core that made it (ADR-169 D3), and
            // the copy of its attachments with the step that asked for it.
            let same = call.is_some()
                && left.call.as_deref() == call
                && left.started
                && left.ends_at > Utc::now()
                && input.network.terminate_rule().is_none()
                && !input
                    .volumes
                    .iter()
                    .any(|volume| volume.name == RUN_ATTACHMENTS_VOLUME);
            if let (true, Some(endpoint)) = (same && taken.is_none(), left.endpoint.clone()) {
                let files_stored = self.files_stored_before(input, &left).await?;
                let secrets = self.secrets_of_left(input, &left).await?;
                match networks
                    .adopt_step(
                        run,
                        &input.tenant_id,
                        &input.state_name,
                        &input.network,
                        &endpoint,
                    )
                    .await
                {
                    Ok(()) => {
                        info!(run = %run, state_name = %input.state_name, step_name = %input.name, container_id = %left.container, "a step sent again after a restart takes over its container");
                        taken = Some((endpoint, left, files_stored, secrets));
                        continue;
                    }
                    Err(e) => {
                        warn!(run = %run, step_name = %input.name, error = %e, "a step's left container could not be bound again");
                        if !files_stored {
                            lost = Some(left.attempt);
                        }
                    }
                }
            }
            info!(run = %run, state_name = %input.state_name, step_name = %input.name, container_id = %left.container, "a container left for this step is removed");
            self.runner.remove_left(&left).await;
        }
        Ok(match (taken, lost) {
            (Some(taken), _) => Left::Taken(Box::new(taken)),
            (None, Some(attempt)) => Left::Lost(attempt),
            (None, None) => Left::Nothing,
        })
    }

    /// Remove what a dead core left for the run `run`: its steps' containers.
    /// Part of the run's end, [`Self::end_run`].
    async fn remove_left_of(&self, run: uuid::Uuid) {
        let _one_at_a_time = self.left.lock().await;
        for left in self.runner.left_steps(run).await {
            self.runner.remove_left(&left).await;
        }
    }

    /// Remove what a dead core left and no step came back for: a container
    /// at its own time limit, which nothing else holds it to, and a run's
    /// networks once no container of it is left.
    pub async fn sweep_left(&self) {
        let Some(networks) = self.networks.get().cloned() else {
            return;
        };
        for run in networks.left_runs().await {
            let _one_at_a_time = self.left.lock().await;
            let mut waited_for = false;
            for left in self.runner.left_steps(run).await {
                if left.ends_at > Utc::now() {
                    waited_for = true;
                } else {
                    self.runner.remove_left(&left).await;
                }
            }
            if !waited_for {
                networks.end_left(run).await;
            }
        }
    }

    /// Run the step from the attempt `start` names. `tried` is the last one
    /// made when its program ended.
    async fn run_placed(
        &self,
        mut input: RunContainerStepInput,
        mut start: StepStart,
        (endpoint, run_ca): (RunEndpoint, Option<String>),
        environment: Option<&str>,
        tried: &mut u32,
    ) -> Result<RunContainerStepOutput, RunContainerStepError> {
        let step = start.mounts;
        // Whatever ends this call takes the step's registrations with it. At
        // its own end they are put back below, once what it wrote is stored.
        let _registrations = StepRegistrations { of: self, step };
        let allowed = input.max_attempts;
        let on_edge = match (input.workflow_execution_id, self.networks.get()) {
            (Some(run), Some(networks)) => networks.edge_host(run).is_some(),
            _ => false,
        };
        if on_edge && input.artifacts.is_some() {
            return Err(RunContainerStepError::Refused(
                "an artifact is not fetched from an edge host, so the step was not run".to_string(),
            ));
        }
        let without_its_cache = on_edge && input.cache.take().is_some();
        if on_edge {
            self.refuse_volumes_not_shared(&input).await?;
        } else {
            self.mount_run_volumes(&input, step).await?;
        }
        if let Err(refused) = self.mount_run_repositories(&mut input, step).await {
            self.put_back(step);
            return Err(refused);
        }
        // An edge host has the run's files itself and mounts them by name.
        if !on_edge {
            if let Err(refused) = self.mount_run_tree(&mut input, step).await {
                self.put_back(step);
                return Err(refused);
            }
        }
        let mut secrets = match self.resolve_step_secrets(&mut input, environment).await {
            Ok(values) => values,
            Err(refused) => {
                self.put_back(step);
                return Err(refused);
            }
        };
        // One that has not changed keeps the name of its reference.
        for (name, value) in std::mem::take(&mut start.secrets) {
            if !secrets.values().any(|now| *now == value) {
                secrets.insert(name, value);
            }
        }
        start.log.hide(&secrets);
        start.secrets = secrets.clone();
        let staged = match self.mount_run_attachments(&mut input, step).await {
            Ok(staged) => staged,
            Err(refused) => {
                self.put_back(step);
                return Err(refused);
            }
        };
        let plan = match self.plan_step_files(&input).await {
            Ok(plan) => plan,
            Err(refused) => {
                self.put_back(step);
                self.remove_attachments(staged).await;
                return Err(refused);
            }
        };
        let identity = (
            input.tenant_id.clone(),
            input.workflow_execution_id,
            input.state_name.to_string(),
            input.name.clone(),
        );
        let cache_notes = plan
            .as_ref()
            .map(|plan| plan.notes.clone())
            .unwrap_or_default();
        let place = endpoint.clone();
        let result = self
            .execute_with(input, start, endpoint, plan.as_ref(), run_ca)
            .await;
        let stored = self.stored(step).await;
        let mounted = self.registry().map(|registry| registry.volumes_of(step));
        self.put_back(step);
        self.remove_attachments(staged).await;
        // The run's record and the workflow never see a secret's value. The
        // runner takes each out before it cuts a long output, since half a
        // secret is found by nobody; what it answers is looked at again here,
        // whichever runner it is.
        let mut output = result?;
        *tried = output.attempts;
        if let Err(not_stored) = stored {
            if output.exit_code == 0 {
                // The next attempt is not told what this one lost.
                if let (true, Some(registry), Some(volumes)) =
                    (*tried < allowed, self.registry(), mounted)
                {
                    registry.let_go_of(&volumes, LET_GO_WITHIN).await;
                }
                return Err(not_stored);
            }
            // A program that failed is told as that, with what it printed and
            // that not all it wrote is stored.
            add_line(&mut output.stderr, &not_stored.to_string());
        }
        if let (Some(plan), Some(files), Some(run)) = (plan, self.files.get(), identity.1) {
            let collected = std::mem::take(&mut output.collected);
            output.files = files
                .keep(
                    &crate::application::step_files::StepIdentity {
                        tenant: &identity.0,
                        execution_id: run,
                        state_name: &identity.2,
                        step_name: &identity.3,
                    },
                    plan,
                    &collected,
                )
                .await;
        }
        // What of a cache entry was not put back is said where the step's
        // author reads it (AEGIS ADR-050 E7 item 3).
        for note in &cache_notes {
            add_line(&mut output.stderr, note);
        }
        if !secrets.is_empty() {
            use crate::domain::workspace_secrets::scrub;
            output.stdout = scrub(&output.stdout, &secrets);
            output.stderr = scrub(&output.stderr, &secrets);
        }
        // AEGIS ADR-169 D11: a step's result carries what the network layer
        // carried and refused its container, and a failing step says in its
        // own output what it was refused.
        if let (Some(run), Some(networks)) = (identity.1, self.networks.get()) {
            output.network = networks.step_summary(run, &place).await.shown(&secrets);
        }
        let refused = match output.exit_code {
            0 => None,
            _ => output.network.said(&secrets),
        };
        if let Some(refused) = refused {
            if !output.stderr.is_empty() && !output.stderr.ends_with('\n') {
                output.stderr.push('\n');
            }
            output.stderr.push_str(&refused);
        }
        if without_its_cache {
            if !output.stderr.is_empty() && !output.stderr.ends_with('\n') {
                output.stderr.push('\n');
            }
            output.stderr.push_str(NO_CACHE_ON_EDGE);
        }
        Ok(output)
    }

    /// The step's cache and artifacts, planned (AEGIS ADR-050 E7, E8). A key
    /// outside its alphabet is refused before any container (E7 item 1);
    /// a node that keeps none runs the step without them.
    async fn plan_step_files(
        &self,
        input: &RunContainerStepInput,
    ) -> Result<Option<crate::application::step_files::StepFilePlan>, RunContainerStepError> {
        if input.cache.is_none() && input.artifacts.is_none() {
            return Ok(None);
        }
        let (Some(files), Some(run)) = (self.files.get(), input.workflow_execution_id) else {
            warn!(
                step_name = %input.name,
                "this node keeps no step cache or artifacts; the step runs without them"
            );
            return Ok(None);
        };
        let identity = crate::application::step_files::StepIdentity {
            tenant: &input.tenant_id,
            execution_id: run,
            state_name: input.state_name.as_str(),
            step_name: &input.name,
        };
        // A key may name files of the run's tree (E11). One that cannot be
        // hashed gives the step no cache, never another step's.
        let cache = match &input.cache {
            None => None,
            Some(cache) => crate::application::step_cache_keys::keyed_by_files(
                self.trees.get().map(|trees| trees.as_ref()),
                &input.tenant_id,
                run,
                cache,
            )
            .await
            .map_err(|why| {
                warn!(step_name = %input.name, why = %why, "a step's cache key could not be made; the step runs without its cache");
            })
            .ok(),
        };
        files
            .plan(&identity, cache.as_ref(), input.artifacts.as_ref())
            .await
            .map(Some)
            .map_err(RunContainerStepError::Refused)
    }

    /// The gateway's one registry, which holds all of a step's
    /// registrations.
    fn registry(&self) -> Option<&NfsVolumeRegistry> {
        match (self.volumes.get(), self.repositories.get()) {
            (Some((_, registry)), _) | (None, Some((_, registry))) => Some(registry),
            (None, None) => None,
        }
    }

    /// Wait until what the step wrote to its volumes is in storage.
    async fn stored(&self, step: ExecutionId) -> Result<(), RunContainerStepError> {
        let Some(registry) = self.registry() else {
            return Ok(());
        };
        registry.stored(step, STORED_WITHIN).await.map_err(|e| {
            tracing::error!(step = %step, error = %e, "what a step wrote is not all in storage");
            RunContainerStepError::NotStored(format!(
                "The step ended, but not all it wrote is stored: {e}."
            ))
        })
    }

    /// The step's end: its own registrations of the run's repositories are
    /// removed, and only its own; an agent state of the run holding the
    /// same volume keeps its registration.
    fn put_back(&self, step: ExecutionId) {
        if let Some(trees) = self.trees.get() {
            trees.release_execution(step);
        }
        if let Some((_, registry)) = self.volumes.get() {
            registry.deregister_execution(step);
        }
        let Some((_, registry)) = self.repositories.get() else {
            return;
        };
        registry.deregister_execution(step);
    }

    /// Each volume entry naming, by its id, a volume its run owns (AEGIS
    /// ADR-050, `spec.storage.shared_volumes`, created by the run's worker)
    /// is registered as the run's with the gateway agent states mount
    /// through at the entry's `mount_path`, for the step's length. Every
    /// entry is read before any is registered. An entry naming a volume the
    /// run does not own is left as named and never registered here.
    async fn mount_run_volumes(
        &self,
        input: &RunContainerStepInput,
        step: ExecutionId,
    ) -> Result<(), RunContainerStepError> {
        let Some((volumes, registry)) = self.volumes.get() else {
            return Ok(());
        };
        let Some(run) = input.workflow_execution_id else {
            return Ok(());
        };
        let named: Vec<(usize, VolumeId)> = input
            .volumes
            .iter()
            .enumerate()
            .filter_map(|(index, volume)| {
                let id = uuid::Uuid::parse_str(&volume.name).ok()?;
                Some((index, VolumeId(id)))
            })
            .collect();
        let mut owned = Vec::new();
        for (index, volume_id) in named {
            let remote_path = volumes
                .remote_path_of_run_volume(&input.tenant_id, run, volume_id)
                .await
                .map_err(|e| {
                    RunContainerStepError::Step(ContainerStepError::VolumeMountFailed {
                        volume: volume_id.to_string(),
                        error: e.to_string(),
                    })
                })?;
            if let Some(remote_path) = remote_path {
                owned.push((index, volume_id, remote_path));
            }
        }
        for (index, volume_id, remote_path) in owned {
            let volume = &input.volumes[index];
            registry.register(VolumeRegistration {
                volume_id,
                execution_id: step,
                workflow_execution_id: Some(run),
                run_repository: None,
                container_uid: 1000,
                container_gid: 1000,
                policy: FsalAccessPolicy::for_step_volume(volume.read_only),
                mount_point: std::path::PathBuf::from(&volume.mount_path),
                remote_path,
            });
            info!(
                execution_id = %input.execution_id,
                step_name = %input.name,
                volume_id = %volume_id,
                mount_path = %volume.mount_path,
                "A step mounts its run's shared volume"
            );
        }
        Ok(())
    }

    /// An edge host makes the volumes that a run's steps share itself, and an
    /// empty one for any id. So a step there that names a volume its run does
    /// not own is refused, and never run beside an empty one.
    async fn refuse_volumes_not_shared(
        &self,
        input: &RunContainerStepInput,
    ) -> Result<(), RunContainerStepError> {
        use crate::domain::run_tree::RUN_TREE_VOLUME;
        for volume in input.volumes.iter().filter(|v| v.name != RUN_TREE_VOLUME) {
            let id = uuid::Uuid::parse_str(&volume.name).ok().map(VolumeId);
            let owned = match (self.volumes.get(), input.workflow_execution_id, id) {
                (Some((volumes, _)), Some(run), Some(id)) => volumes
                    .remote_path_of_run_volume(&input.tenant_id, run, id)
                    .await
                    .map_err(|e| {
                        RunContainerStepError::Step(ContainerStepError::VolumeMountFailed {
                            volume: volume.name.clone(),
                            error: e.to_string(),
                        })
                    })?
                    .is_some(),
                _ => false,
            };
            if !owned {
                return Err(RunContainerStepError::Refused(format!(
                    "the volume {} is not one that this run's steps share, so the step was not run on the edge host",
                    volume.name
                )));
            }
        }
        Ok(())
    }

    /// Each volume entry named `tree` (AEGIS ADR-147 C4) becomes its run's
    /// tree volume, registered as the run's with the gateway agent states
    /// mount through at the entry's `mount_path`, for the step's length.
    /// Refused before any container when the run holds no tree.
    async fn mount_run_tree(
        &self,
        input: &mut RunContainerStepInput,
        step: ExecutionId,
    ) -> Result<(), RunContainerStepError> {
        use crate::domain::run_tree::{
            RunTreeError, NO_TREE_SERVICE, RUN_HOLDS_NO_TREE, RUN_TREE_VOLUME,
        };
        let entries: Vec<usize> = input
            .volumes
            .iter()
            .enumerate()
            .filter(|(_, v)| v.name == RUN_TREE_VOLUME)
            .map(|(index, _)| index)
            .collect();
        if entries.is_empty() {
            return Ok(());
        }
        let Some(trees) = self.trees.get() else {
            return Err(RunContainerStepError::Refused(NO_TREE_SERVICE.to_string()));
        };
        let Some(run) = input.workflow_execution_id else {
            return Err(RunContainerStepError::Refused(
                RUN_HOLDS_NO_TREE.to_string(),
            ));
        };
        for index in entries {
            let (mount_path, read_only) = {
                let volume = &input.volumes[index];
                (volume.mount_path.clone(), volume.read_only)
            };
            let mount = trees
                .mount_for_execution(&input.tenant_id, run, step, &mount_path, read_only)
                .await
                .map_err(|e| match e {
                    RunTreeError::Refused(sentence) => RunContainerStepError::Refused(sentence),
                    RunTreeError::Unavailable(e) | RunTreeError::Failed(e) => {
                        RunContainerStepError::Step(ContainerStepError::VolumeMountFailed {
                            volume: RUN_TREE_VOLUME.to_string(),
                            error: e,
                        })
                    }
                })?
                .ok_or_else(|| RunContainerStepError::Refused(RUN_HOLDS_NO_TREE.to_string()))?;
            info!(
                execution_id = %input.execution_id,
                step_name = %input.name,
                volume_id = %mount.volume_id,
                mount_path = %mount_path,
                "A step mounts its run's tree"
            );
            input.volumes[index].name = mount.volume_id.0.to_string();
        }
        Ok(())
    }

    /// Each volume entry naming the run's attachments (AEGIS ADR-143 S4)
    /// becomes a copy of them, each at its `name`, in a volume owned by the
    /// workflow execution and created for the step, registered read-only
    /// with the gateway agent states mount through at the entry's
    /// `mount_path`, for the step's length. Refused before any container
    /// when an attachment is not the run's person's or the run has none.
    async fn mount_run_attachments(
        &self,
        input: &mut RunContainerStepInput,
        step: ExecutionId,
    ) -> Result<Vec<StagedAttachments>, RunContainerStepError> {
        let entries: Vec<usize> = input
            .volumes
            .iter()
            .enumerate()
            .filter(|(_, v)| v.name == RUN_ATTACHMENTS_VOLUME)
            .map(|(index, _)| index)
            .collect();
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let Some((attachments, registry)) = self.attachments.get() else {
            return Err(RunContainerStepError::Refused(
                NO_STEP_ATTACHMENTS.to_string(),
            ));
        };
        let Some(run) = input.workflow_execution_id else {
            return Err(RunContainerStepError::Refused(
                STEP_RUN_HAS_NO_ATTACHMENTS.to_string(),
            ));
        };
        let mut staged_all: Vec<StagedAttachments> = Vec::with_capacity(entries.len());
        for index in entries {
            let refused = match attachments
                .stage_for_step(&input.tenant_id, run, step)
                .await
            {
                Ok(Some(staged)) => {
                    // Only read-only is allowed.
                    let volume = &mut input.volumes[index];
                    volume.read_only = true;
                    registry.register(VolumeRegistration {
                        volume_id: staged.volume_id,
                        execution_id: step,
                        workflow_execution_id: Some(run),
                        run_repository: None,
                        container_uid: 1000,
                        container_gid: 1000,
                        policy: FsalAccessPolicy::for_step_volume(true),
                        mount_point: std::path::PathBuf::from(&volume.mount_path),
                        remote_path: staged.remote_path.clone(),
                    });
                    info!(
                        execution_id = %input.execution_id,
                        step_name = %input.name,
                        volume_id = %staged.volume_id,
                        mount_path = %volume.mount_path,
                        "A step mounts its run's attachments"
                    );
                    volume.name = staged.volume_id.0.to_string();
                    staged_all.push(staged);
                    continue;
                }
                Ok(None) => RunContainerStepError::Refused(STEP_RUN_HAS_NO_ATTACHMENTS.to_string()),
                Err(RunAttachmentsError::Refused(sentence)) => {
                    RunContainerStepError::Refused(sentence)
                }
                Err(RunAttachmentsError::Failed(e)) => {
                    RunContainerStepError::Step(ContainerStepError::VolumeMountFailed {
                        volume: RUN_ATTACHMENTS_VOLUME.to_string(),
                        error: e.to_string(),
                    })
                }
            };
            self.remove_attachments(staged_all).await;
            return Err(refused);
        }
        Ok(staged_all)
    }

    /// Deregister and remove a step's copies of its run's attachments.
    async fn remove_attachments(&self, staged: Vec<StagedAttachments>) {
        let Some((attachments, registry)) = self.attachments.get() else {
            return;
        };
        for copy in staged {
            registry.deregister(copy.volume_id);
            attachments.remove_staged(&copy).await;
        }
    }

    /// Each volume entry naming the run's repository (AEGIS ADR-141 F6)
    /// becomes its working tree's volume, registered with the gateway agent
    /// states mount through at the entry's `mount_path`, for the step's
    /// length.
    async fn mount_run_repositories(
        &self,
        input: &mut RunContainerStepInput,
        step: ExecutionId,
    ) -> Result<(), RunContainerStepError> {
        if !input
            .volumes
            .iter()
            .any(|v| run_repository_volume(&v.name).is_some())
        {
            return Ok(());
        }
        let Some((repositories, registry)) = self.repositories.get() else {
            return Err(RunContainerStepError::Refused(
                NO_GIT_REPOSITORY_SERVICE.to_string(),
            ));
        };
        let Some(run) = input.workflow_execution_id else {
            return Err(RunContainerStepError::Refused(
                STEP_RUN_HOLDS_NONE.to_string(),
            ));
        };
        let mounts = repositories
            .mounts_of_run(&input.tenant_id, run)
            .await
            .map_err(|e| match e {
                RunRepositoryError::Refused(sentence) => RunContainerStepError::Refused(sentence),
                RunRepositoryError::Failed(e) => {
                    RunContainerStepError::Step(ContainerStepError::VolumeMountFailed {
                        volume: RUN_REPOSITORY_VOLUME.to_string(),
                        error: e.to_string(),
                    })
                }
            })?;
        // Every entry is resolved before any is registered: a refusal
        // leaves the gateway as it was.
        let mut chosen = Vec::new();
        for (index, volume) in input.volumes.iter().enumerate() {
            let Some(label) = run_repository_volume(&volume.name) else {
                continue;
            };
            let mount = match label {
                None => mounts.first().ok_or_else(|| {
                    RunContainerStepError::Refused(STEP_RUN_HOLDS_NONE.to_string())
                })?,
                Some(label) => mounts.iter().find(|m| m.label == label).ok_or_else(|| {
                    RunContainerStepError::Refused(if mounts.is_empty() {
                        STEP_RUN_HOLDS_NONE.to_string()
                    } else {
                        step_run_holds_no_label(label)
                    })
                })?,
            };
            chosen.push((index, mount.mount.clone()));
        }
        for (index, mount) in chosen {
            let volume = &mut input.volumes[index];
            registry.register(VolumeRegistration {
                volume_id: mount.volume_id,
                execution_id: step,
                workflow_execution_id: Some(run),
                run_repository: None,
                container_uid: 1000,
                container_gid: 1000,
                policy: FsalAccessPolicy::for_step_volume(volume.read_only),
                mount_point: std::path::PathBuf::from(&volume.mount_path),
                remote_path: mount.remote_path.clone(),
            });
            info!(
                execution_id = %input.execution_id,
                step_name = %input.name,
                volume_id = %mount.volume_id,
                mount_path = %volume.mount_path,
                "A step mounts its run's repository"
            );
            volume.name = mount.volume_id.0.to_string();
        }
        Ok(())
    }

    /// Wait for the end of `left`, for the time it has left. Its error reads as
    /// its output does.
    async fn follow(
        &self,
        left: &LeftStep,
        config: &ContainerStepConfig,
    ) -> Result<crate::domain::runtime::ContainerStepResult, ContainerStepError> {
        let secrets = &config.output.secrets;
        let mut config = config.clone();
        let time_left = (left.ends_at - Utc::now())
            .to_std()
            .unwrap_or_default()
            .max(Duration::from_secs(1));
        let mut resources =
            config
                .resources
                .take()
                .unwrap_or(crate::domain::runtime::ContainerResources {
                    cpu: None,
                    memory: None,
                    timeout: None,
                });
        resources.timeout = Some(time_left);
        config.resources = Some(resources);
        let ended = self.runner.take_over_step(left, config).await;
        ended.map_err(|e| e.scrubbed(secrets))
    }

    /// How the step that takes over `left` ended, or None when it must be run
    /// anew. While no core served its network and its volumes the container
    /// had neither, so a failure may be the restart's and is not answered as
    /// the step's; a success, and its own time limit, are.
    async fn take_over(
        &self,
        left: &LeftStep,
        config: &ContainerStepConfig,
    ) -> Option<Result<crate::domain::runtime::ContainerStepResult, ContainerStepError>> {
        let step_name = &config.name;
        match self.follow(left, config).await {
            Ok(result) if result.exit_code == 0 => Some(Ok(result)),
            Err(e @ ContainerStepError::TimeoutExpired { .. }) => Some(Err(e)),
            Ok(result) => {
                warn!(step_name = %step_name, exit_code = result.exit_code, "a step taken over after a restart failed; it is run again, for the restart may have failed it");
                None
            }
            Err(e) => {
                warn!(step_name = %step_name, error = %e, "a step could not be taken over after a restart; it is run again");
                None
            }
        }
    }

    /// Run the step's container on its place on the run's step network:
    /// there is no other way to start one (AEGIS ADR-169 D8).
    #[cfg(test)]
    async fn execute(
        &self,
        input: RunContainerStepInput,
        endpoint: crate::domain::runtime::RunEndpoint,
    ) -> Result<RunContainerStepOutput, ContainerStepError> {
        let run = input.execution_id.0;
        let start = StepStart {
            mounts: input.execution_id,
            call: None,
            ends_at: None,
            attempt: 1,
            taken: None,
            files_stored: true,
            secrets: Default::default(),
            log: Arc::new(self.begin_log(run, &input, None, false).await),
        };
        self.execute_with(input, start, endpoint, None, None)
            .await
            .map_err(|e| match e {
                RunContainerStepError::Step(e) => e,
                other => panic!("not the step's own failure: {other}"),
            })
    }

    async fn execute_with(
        &self,
        input: RunContainerStepInput,
        mut start: StepStart,
        endpoint: crate::domain::runtime::RunEndpoint,
        plan: Option<&crate::application::step_files::StepFilePlan>,
        run_ca: Option<String>,
    ) -> Result<RunContainerStepOutput, RunContainerStepError> {
        let max_attempts = input.max_attempts.max(1);
        let collect = plan.map(|plan| plan.collect.clone()).unwrap_or_default();
        // Whether the cache as the plan fetched it waits for a container. One
        // that is taken over has its cache, and may run for hours yet.
        let mut fetched = start.taken.is_none();
        if let (Some(plan), false) = (plan, fetched) {
            plan.remove_restored().await;
        }
        // A reference reaches here only on a path that did not resolve it
        // (a parallel step): it is refused, never run with its text.
        if input.env.values().any(|v| v.contains("((secret.")) {
            let refusal = "a step's ((secret.…)) is read only in a single ContainerRun state";
            return Err(ContainerStepError::DockerError(refusal.into()).into());
        }

        for attempt in start.attempt..=max_attempts {
            debug!(
                execution_id = %input.execution_id,
                state_name = %input.state_name,
                step_name = %input.name,
                attempt = attempt,
                max_attempts = max_attempts,
                "Attempting container step"
            );

            // Apply sh -c wrapping when shell mode is requested (ADR-050).
            // ContainerStepConfig carries the resolved argv only — no shell flag.
            let command = if input.shell {
                vec!["sh".to_string(), "-c".to_string(), input.command.join(" ")]
            } else {
                input.command.clone()
            };

            // A client that reads the proxy environment sends the rest
            // through the network layer's proxy (AEGIS ADR-169 D9), which
            // reaches neither the step's own loopback nor its state's
            // services (D6). A state's own NO_PROXY is kept.
            let mut env = input.env.clone();
            for key in ["NO_PROXY", "no_proxy"] {
                env.entry(key.to_string())
                    .or_insert_with(|| input.network.no_proxy());
            }

            let config = ContainerStepConfig {
                name: input.name.clone(),
                image: input.image.clone(),
                image_pull_policy: input.image_pull_policy,
                entrypoint: None,
                command,
                stdin: None,
                env,
                workdir: input.workdir.clone(),
                volumes: input.volumes.clone(),
                // A step that names no size is held to the size it counts
                // as (ADR-152, Update `steps-by-size-2026-12-23`, P2).
                resources: Some(crate::domain::step_room::limits_of(
                    input.resources.as_ref(),
                )),
                registry_credentials: input.registry_credentials.clone(),
                tenant_id: Some(input.tenant_id.clone()),
                execution_id: input.execution_id,
                state_name: input.state_name.clone(),
                read_only_root_filesystem: input.read_only_root_filesystem,
                run_as_user: input.run_as_user.clone(),
                network_mode: None,
                run_endpoint: Some(endpoint.clone()),
                workflow_execution_id: input.workflow_execution_id,
                files: Vec::new(),
                restore: Vec::new(),
                collect: collect.clone(),
                output: KeptOutput {
                    live: start.log.live(),
                    ..KeptOutput::of_a_run_step(start.secrets.clone())
                },
            };
            let mut config = match &run_ca {
                Some(ca) => config.trusting_run_ca(ca.clone()),
                None => config,
            };

            let taken_over = match start.taken.take() {
                Some(left) if start.files_stored => {
                    let ended = self.take_over(&left, &config).await;
                    if ended.is_none() {
                        start
                            .log
                            .will_retry("The step's server was restarted while the step ran, and the step then failed. It is run again, for the restart may have failed it.")
                            .await;
                        start.log.next_try().await;
                        config.output.live = start.log.live();
                    }
                    ended
                }
                // Its program is not cut off in the middle of what it does.
                Some(left) => {
                    let ended = match self.follow(&left, &config).await {
                        Ok(result) => format!("Its program ended with {}.", result.exit_code),
                        Err(e) => format!("It ended with an error: {e}."),
                    };
                    warn!(step_name = %input.name, ended = %ended, "files of a step taken over after a restart may be missing");
                    return Err(files_may_be_missing(&input.name, &ended));
                }
                None => None,
            };
            let outcome = match taken_over {
                Some(outcome) => outcome,
                None => {
                    // The runner removes each archive it has put into a
                    // container, so the next container's is fetched again.
                    config.restore = match (plan, self.files.get()) {
                        (Some(plan), _) if fetched => plan.restore.clone(),
                        (Some(plan), Some(files)) => files.restore_again(plan).await,
                        _ => Vec::new(),
                    };
                    fetched = false;
                    let call = start.call.as_deref();
                    let call = call.map(|call| StepCall {
                        call,
                        attempt,
                        ends_at: start.ends_at,
                    });
                    self.runner
                        .run_step_called(config, start.mounts, call)
                        .await
                        .map_err(|e| e.scrubbed(&start.secrets))
                }
            };
            match outcome {
                Ok(result) => {
                    info!(
                        execution_id = %input.execution_id,
                        step_name = %input.name,
                        exit_code = result.exit_code,
                        attempts = attempt,
                        "Container step succeeded"
                    );
                    return Ok(RunContainerStepOutput {
                        exit_code: result.exit_code,
                        stdout: result.stdout,
                        stderr: result.stderr,
                        duration_ms: result.duration_ms,
                        attempts: attempt,
                        files: Default::default(),
                        collected: result.collected,
                        network: Default::default(),
                    });
                }
                Err(e) if attempt < max_attempts => {
                    warn!(
                        execution_id = %input.execution_id,
                        step_name = %input.name,
                        attempt = attempt,
                        max_attempts = max_attempts,
                        error = %e,
                        "Container step attempt failed; will retry"
                    );
                    start.log.will_retry(&e.to_string()).await;
                    tokio::time::sleep(backoff_after(attempt)).await;
                    start.log.next_try().await;
                }
                Err(e) => {
                    warn!(
                        execution_id = %input.execution_id,
                        step_name = %input.name,
                        attempts = attempt,
                        error = %e,
                        "Container step failed after all attempts"
                    );
                    return Err(e.into());
                }
            }
        }

        Err(ContainerStepError::DockerError(format!(
            "retry loop exhausted without returning (max_attempts={max_attempts})"
        ))
        .into())
    }
}

/// A state's services are held to the rule its steps are.
#[async_trait::async_trait]
impl crate::application::state_services::RegistryCredentialUse for RunContainerStepUseCase {
    async fn may_use(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        run: uuid::Uuid,
        state: &crate::domain::workflow::StateName,
        named: &str,
    ) -> Result<(), String> {
        let entered = match self.environments.get() {
            Some(environments) => {
                environments
                    .admitted(tenant_id, run, state.as_str())
                    .await?
            }
            None => None,
        };
        self.may_use_registry_credentials(tenant_id, run, entered.as_deref(), named)
            .await
    }
}

// ─── RunParallelContainerStepsUseCase ─────────────────────────────────────────

/// Output from a parallel container step execution.
pub struct RunParallelContainerStepsOutput {
    pub results: Vec<ParallelStepResult>,
    pub succeeded: u32,
    pub failed: u32,
    pub strategy: ParallelCompletionStrategy,
}

pub struct ParallelStepResult {
    pub name: String,
    pub outcome: Result<RunContainerStepOutput, ContainerStepError>,
}

/// The workflow run a ParallelContainerRun's steps are of: each is placed
/// on its step network (AEGIS ADR-169 D8).
#[derive(Debug, Clone)]
pub struct ParallelStepsRun {
    pub workflow_execution_id: Option<uuid::Uuid>,
    pub tenant_id: crate::domain::tenant::TenantId,
}

/// Use case: run multiple container steps in parallel with a completion strategy.
///
/// - `AllSucceed`: returns success only if every step exits with code 0.
/// - `AnySucceed`: returns success if at least one step exits with code 0.
/// - `BestEffort`: always returns success; caller inspects individual results.
pub struct RunParallelContainerStepsUseCase {
    single_use_case: Arc<RunContainerStepUseCase>,
    event_bus: Arc<EventBus>,
}

impl RunParallelContainerStepsUseCase {
    pub fn new(single_use_case: Arc<RunContainerStepUseCase>, event_bus: Arc<EventBus>) -> Self {
        Self {
            single_use_case,
            event_bus,
        }
    }

    pub async fn execute(
        &self,
        execution_id: ExecutionId,
        state_name: StateName,
        steps: Vec<ContainerRunConfig>,
        completion: ParallelCompletionStrategy,
        global_image_pull_policy: ImagePullPolicy,
        run: ParallelStepsRun,
    ) -> Result<RunParallelContainerStepsOutput, ContainerStepError> {
        let ParallelStepsRun {
            workflow_execution_id,
            tenant_id,
        } = run;
        use futures::future::join_all;

        let step_count = steps.len() as u32;

        info!(
            execution_id = %execution_id,
            state_name = %state_name,
            step_count = step_count,
            strategy = ?completion,
            "Executing parallel container steps"
        );

        // Spawn all steps concurrently.
        let futures: Vec<_> = steps
            .into_iter()
            .map(|step| {
                let uc = Arc::clone(&self.single_use_case);
                let eid = execution_id;
                let sn = state_name.clone();
                let pull_policy = global_image_pull_policy;
                let tenant_id = tenant_id.clone();

                async move {
                    let name = step.name.clone();
                    let input = RunContainerStepInput {
                        execution_id: eid,
                        state_name: sn,
                        name: step.name,
                        image: step.image,
                        // ContainerRunConfig has no per-step image_pull_policy;
                        // use the workflow-level policy passed by the caller.
                        image_pull_policy: pull_policy,
                        command: step.command,
                        // env and volumes are plain HashMap/Vec (not Option) on ContainerRunConfig.
                        env: step.env,
                        workdir: step.workdir,
                        volumes: step.volumes,
                        resources: step.resources,
                        registry_credentials: step.registry_credentials,
                        // ContainerRunConfig has no retry field; single attempt per step.
                        max_attempts: 1,
                        // shell is a plain bool (not Option) on ContainerRunConfig.
                        shell: step.shell,
                        // The step's own, as a ContainerRun state's (ADR-087 D5).
                        read_only_root_filesystem: step.read_only_root_filesystem,
                        run_as_user: step.run_as_user,
                        network: step
                            .network
                            .unwrap_or_else(crate::domain::network_policy::NetworkPolicy::deny_all),
                        workflow_execution_id,
                        tenant_id: tenant_id.clone(),
                        cache: step.cache,
                        artifacts: step.artifacts,
                    };
                    let outcome = uc.run(input).await.map_err(|e| match e {
                        RunContainerStepError::Refused(sentence)
                        | RunContainerStepError::NotStored(sentence)
                        | RunContainerStepError::FilesMayBeMissing(sentence) => {
                            ContainerStepError::DockerError(sentence)
                        }
                        RunContainerStepError::Step(e) => e,
                    });
                    ParallelStepResult { name, outcome }
                }
            })
            .collect();

        let results = join_all(futures).await;

        let succeeded = results
            .iter()
            .filter(|r| matches!(&r.outcome, Ok(o) if o.exit_code == 0))
            .count() as u32;
        let failed = step_count - succeeded;

        // Publish aggregated event.
        let strategy = match completion {
            ParallelCompletionStrategy::AllSucceed => "all_succeed",
            ParallelCompletionStrategy::AnySucceed => "any_succeed",
            ParallelCompletionStrategy::BestEffort => "best_effort",
        };
        self.event_bus.publish_container_run_event(
            ContainerRunEvent::ParallelContainerRunAggregated {
                execution_id,
                state_name: state_name.to_string(),
                total_steps: step_count,
                succeeded,
                failed,
                strategy: strategy.to_string(),
                aggregated_at: Utc::now(),
            },
        );

        info!(
            execution_id = %execution_id,
            state_name = %state_name,
            succeeded = succeeded,
            failed = failed,
            strategy = ?completion,
            "Parallel container steps aggregated"
        );

        // Apply completion strategy to determine success or failure.
        let strategy_met = match completion {
            ParallelCompletionStrategy::AllSucceed => failed == 0,
            ParallelCompletionStrategy::AnySucceed => succeeded > 0,
            ParallelCompletionStrategy::BestEffort => true,
        };

        if !strategy_met {
            // Return the first failure's error as the representative error.
            if let Some(failed_result) = results.iter().find(|r| r.outcome.is_err()) {
                if let Err(ref e) = failed_result.outcome {
                    return Err(match e {
                        ContainerStepError::ImagePullFailed { image, error } => {
                            ContainerStepError::ImagePullFailed {
                                image: image.clone(),
                                error: error.clone(),
                            }
                        }
                        ContainerStepError::TimeoutExpired { timeout_secs } => {
                            ContainerStepError::TimeoutExpired {
                                timeout_secs: *timeout_secs,
                            }
                        }
                        ContainerStepError::VolumeMountFailed { volume, error } => {
                            ContainerStepError::VolumeMountFailed {
                                volume: volume.clone(),
                                error: error.clone(),
                            }
                        }
                        ContainerStepError::ResourceExhausted { detail } => {
                            ContainerStepError::ResourceExhausted {
                                detail: detail.clone(),
                            }
                        }
                        ContainerStepError::DockerError(msg) => {
                            ContainerStepError::DockerError(msg.clone())
                        }
                    });
                }
            }
            // All failed with non-zero exit codes (Ok results with exit_code != 0).
            return Err(ContainerStepError::DockerError(format!(
                "ParallelContainerRun strategy {completion:?} not met: {succeeded}/{step_count} steps succeeded"
            )));
        }

        Ok(RunParallelContainerStepsOutput {
            results,
            succeeded,
            failed,
            strategy: completion,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::volume_leases::{tests::Unsteady, VolumeLeases};
    use crate::domain::agent::ImagePullPolicy;
    use crate::domain::events::ContainerRunEvent;
    use crate::domain::execution::ExecutionId;
    use crate::domain::runtime::{
        ContainerStepConfig, ContainerStepError, ContainerStepResult, ContainerStepRunner,
    };
    use crate::domain::volume_lease::LeaseHolder;
    use crate::domain::workflow::{ContainerRunConfig, ParallelCompletionStrategy, StateName};
    use crate::domain::write_back::{tests::FakeFiler, WriteBack};
    use crate::infrastructure::event_bus::{DomainEvent, EventBus, EventReceiver};
    use crate::infrastructure::repositories::postgres_volume_lease::InMemoryVolumeLeaseRepository;
    use async_trait::async_trait;
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    enum StubOutcome {
        Success(ContainerStepResult),
        Error(ContainerStepError),
    }

    #[derive(Default)]
    struct StubContainerStepRunner {
        outcomes: Mutex<HashMap<String, VecDeque<StubOutcome>>>,
        recorded_configs: Mutex<Vec<ContainerStepConfig>>,
    }

    impl StubContainerStepRunner {
        fn with_step_outcomes(
            step_outcomes: impl IntoIterator<Item = (String, Vec<StubOutcome>)>,
        ) -> Self {
            let outcomes = step_outcomes
                .into_iter()
                .map(|(name, outcomes)| (name, outcomes.into()))
                .collect();
            Self {
                outcomes: Mutex::new(outcomes),
                recorded_configs: Mutex::new(Vec::new()),
            }
        }

        fn recorded_configs(&self) -> Vec<ContainerStepConfig> {
            self.recorded_configs.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ContainerStepRunner for StubContainerStepRunner {
        async fn run_step(
            &self,
            config: ContainerStepConfig,
        ) -> Result<ContainerStepResult, ContainerStepError> {
            self.recorded_configs.lock().unwrap().push(config.clone());

            let mut outcomes = self.outcomes.lock().unwrap();
            let queue = outcomes
                .get_mut(&config.name)
                .unwrap_or_else(|| panic!("missing stub outcomes for step '{}'", config.name));

            match queue.pop_front() {
                Some(StubOutcome::Success(result)) => Ok(result),
                Some(StubOutcome::Error(error)) => Err(error),
                None => panic!("no remaining stub outcomes for step '{}'", config.name),
            }
        }
    }

    /// A run network that places every step at one address.
    struct OneNetwork;

    #[async_trait]
    impl StepNetworks for OneNetwork {
        async fn place_step(
            &self,
            _run: uuid::Uuid,
            _tenant_id: &crate::domain::tenant::TenantId,
            _state: &StateName,
            _declared: &crate::domain::network_policy::NetworkPolicy,
        ) -> Result<crate::domain::runtime::RunEndpoint, String> {
            Ok(endpoint())
        }

        async fn release_step(
            &self,
            _run: uuid::Uuid,
            _endpoint: &crate::domain::runtime::RunEndpoint,
        ) {
        }
    }

    fn endpoint() -> crate::domain::runtime::RunEndpoint {
        crate::domain::runtime::RunEndpoint {
            network: "aegis-run-test".to_string(),
            address: std::net::Ipv4Addr::new(10, 89, 0, 3),
            nal_address: std::net::Ipv4Addr::new(10, 89, 0, 2),
        }
    }

    /// The use case over `runner`, its steps placed on [`OneNetwork`].
    fn placed(runner: Arc<StubContainerStepRunner>) -> RunContainerStepUseCase {
        let use_case = RunContainerStepUseCase::new(runner);
        use_case.set_step_networks(Arc::new(OneNetwork));
        use_case
    }

    /// A run network on which a step may reach any public host, its run's
    /// version registered with these secrets of open steps acknowledged.
    struct OpenNetwork(&'static [&'static str]);

    #[async_trait]
    impl StepNetworks for OpenNetwork {
        async fn place_step(
            &self,
            _run: uuid::Uuid,
            _tenant_id: &crate::domain::tenant::TenantId,
            _state: &StateName,
            _declared: &crate::domain::network_policy::NetworkPolicy,
        ) -> Result<crate::domain::runtime::RunEndpoint, String> {
            Ok(endpoint())
        }

        async fn release_step(
            &self,
            _run: uuid::Uuid,
            _endpoint: &crate::domain::runtime::RunEndpoint,
        ) {
        }

        async fn open_step_secrets(
            &self,
            _run: uuid::Uuid,
            _tenant_id: &crate::domain::tenant::TenantId,
            _declared: &crate::domain::network_policy::NetworkPolicy,
        ) -> Result<Option<Vec<String>>, String> {
            Ok(Some(self.0.iter().map(|s| s.to_string()).collect()))
        }
    }

    /// AEGIS ADR-169, Update of 2026-12-24, item 7, at the step's start: a
    /// step open to any host is given a secret only in a variable its
    /// version's registration acknowledged.
    #[tokio::test]
    async fn an_open_step_is_given_only_the_secrets_its_registration_acknowledged() {
        use crate::domain::secrets::{AccessContext, SensitiveString};
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        let team =
            crate::domain::tenant::TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let store = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(8)),
        ));
        let at = crate::domain::workspace_secrets::SecretRef::parse("search/key#value")
            .unwrap()
            .location(&team);
        store
            .write_secret(
                &at.effective_mount(),
                at.path(),
                HashMap::from([("value".to_string(), SensitiveString::new("k3y"))]),
                &AccessContext::system("test"),
            )
            .await
            .unwrap();
        let run = |acknowledged: &'static [&'static str], variables: &'static [&'static str]| {
            let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
                "fetch".to_string(),
                vec![StubOutcome::Success(ok_result(0))],
            )]));
            let uc = RunContainerStepUseCase::new(runner.clone())
                .with_secrets(store.clone(), Arc::new(Proposed(false)));
            uc.set_step_networks(Arc::new(OpenNetwork(acknowledged)));
            uc.set_secret_readers(Arc::new(Readers(None)));
            uc.set_step_manifests(declares(&[("TOKEN", "((secret.search/key#value))")]));
            let mut input = make_input("fetch");
            input.tenant_id = team.clone();
            input.env.insert("QUERY".into(), "rust".into());
            for variable in variables {
                input
                    .env
                    .insert(variable.to_string(), "((secret.search/key#value))".into());
            }
            async move { (uc.run(input).await, runner.recorded_configs()) }
        };
        // A version stored before, or a reference the run's input brought;
        // then one beside a variable that was acknowledged.
        for (acknowledged, variables) in [
            (&[][..], &["TOKEN"][..]),
            (&["BUILD/TOKEN"][..], &["TOKEN", "X"][..]),
            (&["OTHER/TOKEN"][..], &["TOKEN"][..]),
        ] {
            let (refused, started) = run(acknowledged, variables).await;
            let sentence = match refused {
                Err(RunContainerStepError::Refused(sentence)) => sentence,
                _ => panic!("{variables:?} with {acknowledged:?} is not refused"),
            };
            let variable = variables.last().unwrap();
            assert!(
                sentence.contains(&format!("variable {variable} of step BUILD")),
                "{sentence}"
            );
            assert!(sentence.contains("register"), "{sentence}");
            assert!(started.is_empty(), "no container runs");
        }
        let (ran, started) = run(&["BUILD/TOKEN"], &["TOKEN"]).await;
        ran.expect("the acknowledged variable is filled in");
        assert_eq!(started[0].env["TOKEN"], "k3y");
        // An open step that names no secret needs nothing acknowledged.
        run(&[], &[]).await.0.expect("the step runs");
    }

    /// What a run's input adds to a variable, as
    /// `((secret.{{{input.name}}}))` is filled in before core has it: the
    /// step starts with as many references as its registration acknowledged.
    #[tokio::test]
    async fn an_open_steps_variable_holds_as_many_secrets_as_were_acknowledged() {
        use crate::domain::secrets::{AccessContext, SensitiveString};
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        let team =
            crate::domain::tenant::TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let store = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(8)),
        ));
        for (reference, value) in [("a#k", "first"), ("b#k", "second")] {
            let at = crate::domain::workspace_secrets::SecretRef::parse(reference)
                .unwrap()
                .location(&team);
            store
                .write_secret(
                    &at.effective_mount(),
                    at.path(),
                    HashMap::from([("k".to_string(), SensitiveString::new(value))]),
                    &AccessContext::system("test"),
                )
                .await
                .unwrap();
        }
        let run = |acknowledged: &'static [&'static str], value: &str| {
            let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
                "fetch".to_string(),
                vec![StubOutcome::Success(ok_result(0))],
            )]));
            let uc = RunContainerStepUseCase::new(runner.clone())
                .with_secrets(store.clone(), Arc::new(Proposed(false)));
            uc.set_step_networks(Arc::new(OpenNetwork(acknowledged)));
            uc.set_secret_readers(Arc::new(Readers(None)));
            uc.set_step_manifests(declares(&[(
                "TOKEN",
                match acknowledged.len() {
                    1 => "((secret.{{{input.name}}}))",
                    _ => "((secret.a#k)):((secret.b#k))",
                },
            )]));
            let mut input = make_input("fetch");
            input.tenant_id = team.clone();
            input.env.insert("TOKEN".into(), value.to_string());
            async move { (uc.run(input).await, runner.recorded_configs()) }
        };
        let one: &[&str] = &["BUILD/TOKEN"];
        let two: &[&str] = &["BUILD/TOKEN", "BUILD/TOKEN"];
        for (acknowledged, name) in [
            (one, "a#k)) ((secret.b#k"),
            (one, "((secret.b#k"),
            (one, "a#k)) ((secret."),
            (two, "a#k"),
        ] {
            let (refused, started) = run(acknowledged, &format!("((secret.{name}))")).await;
            let sentence = match refused {
                Err(RunContainerStepError::Refused(sentence)) => sentence,
                _ => panic!("{name} is not refused"),
            };
            assert!(
                sentence.contains("variable TOKEN of step BUILD"),
                "{name}: {sentence}"
            );
            assert!(started.is_empty(), "{name}: no container runs");
        }
        let (ran, started) = run(one, "((secret.a#k))").await;
        ran.expect("one reference, one entry");
        assert_eq!(started[0].env["TOKEN"], "first");
        let (ran, started) = run(two, "((secret.a#k)):((secret.b#k))").await;
        ran.expect("two references, two entries");
        assert_eq!(started[0].env["TOKEN"], "first:second");
    }

    /// The network of a run on an edge host.
    struct OnEdge;

    #[async_trait]
    impl StepNetworks for OnEdge {
        async fn place_step(
            &self,
            _run: uuid::Uuid,
            _tenant_id: &crate::domain::tenant::TenantId,
            _state: &StateName,
            _declared: &crate::domain::network_policy::NetworkPolicy,
        ) -> Result<crate::domain::runtime::RunEndpoint, String> {
            Ok(endpoint())
        }

        async fn release_step(
            &self,
            _run: uuid::Uuid,
            _endpoint: &crate::domain::runtime::RunEndpoint,
        ) {
        }

        fn edge_host(&self, _run: uuid::Uuid) -> Option<uuid::Uuid> {
            Some(uuid::Uuid::nil())
        }
    }

    /// zaru ITEM-907: a step on an edge host runs without its cache, and its
    /// log says so. Its run's files keep their name, for the host mounts them
    /// and not the gateway. Artifacts would be lost unsaid, so it is refused.
    #[tokio::test]
    async fn a_step_on_an_edge_host_runs_without_its_cache_and_says_so() {
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
            "test".to_string(),
            vec![StubOutcome::Success(ok_result(0))],
        )]));
        let use_case = RunContainerStepUseCase::new(runner.clone());
        use_case.set_step_networks(Arc::new(OnEdge));
        let mut input = make_input("test");
        let cache = serde_json::json!({"key": "cargo", "paths": ["target"]});
        input.cache = Some(serde_json::from_value(cache).unwrap());
        input.volumes = vec![crate::domain::runtime::ContainerVolumeMount {
            name: "tree".to_string(),
            mount_path: "/src".to_string(),
            read_only: true,
        }];
        let output = use_case.run(input).await.expect("it runs");
        assert!(
            output.stderr.contains("without its cache"),
            "{}",
            output.stderr
        );
        let ran = runner.recorded_configs();
        assert_eq!(ran[0].volumes[0].name, "tree");
        assert!(ran[0].restore.is_empty() && ran[0].collect.is_empty());

        let mut input = make_input("test");
        let artifacts = serde_json::json!({"name": "out", "paths": ["dist"]});
        input.artifacts = Some(serde_json::from_value(artifacts).unwrap());
        let refused = use_case.run(input).await;
        assert!(matches!(refused, Err(RunContainerStepError::Refused(_))));
        assert_eq!(runner.recorded_configs().len(), 1);
    }

    /// DEC-117 clause 16: a lane's run on a runner is given no secret, whether
    /// its token says that it is a lane's or the mark of the run it was
    /// started from. Its step that names one is refused, and nothing goes to
    /// the host. The same run of the trunk may read it.
    #[tokio::test]
    async fn a_lanes_step_on_an_edge_host_is_given_no_secret() {
        use crate::domain::secrets::{AccessContext, SensitiveString};
        use crate::domain::workflow::WorkflowExecution;
        use crate::domain::workload_identity_exchange::{MachineTokenBinding, WorkloadInitiator};
        use crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository;
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        use crate::infrastructure::workflow_parser::WorkflowParser;
        let team =
            crate::domain::tenant::TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let store = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(8)),
        ));
        let reference =
            crate::domain::workspace_secrets::SecretRef::parse("deploy/key#token").unwrap();
        let at = reference.location(&team);
        store
            .write_secret(
                &at.effective_mount(),
                at.path(),
                HashMap::from([("token".to_string(), SensitiveString::new("k3y"))]),
                &AccessContext::system("test"),
            )
            .await
            .unwrap();
        let workflow = WorkflowParser::parse_yaml(SHADOW_RUN_WORKFLOW).unwrap();
        let signed = |run_on: &str| WorkloadInitiator {
            binding: MachineTokenBinding {
                id: uuid::Uuid::new_v4(),
                revision: 1,
            },
            issuer: uuid::Uuid::new_v4(),
            src: serde_json::json!({
                "iss": "https://carbonforge.dev",
                "sub": "carbon-forge:instance:i:workspace:w:tree:t:pipeline:ci",
                "run_event": "manual",
                "run_on": run_on,
                "from_fork": false,
                "deploy_environment": true,
            }),
        };
        let unmarked = || serde_json::json!({});
        let marked = || serde_json::json!({ "aegis_started_from": { "as": "lane" } });
        for (given, workload, is_a_lanes) in [
            (unmarked(), Some(signed("lane")), true),
            (marked(), Some(signed("trunk")), true),
            (marked(), None, true),
            (unmarked(), Some(signed("trunk")), false),
            (unmarked(), None, false),
        ] {
            let said = format!("{given} {workload:?}");
            let run = uuid::Uuid::new_v4();
            let mut execution =
                WorkflowExecution::new(&workflow, ExecutionId(run), given, "zaru-pro".to_string());
            execution.tenant_id = team.clone();
            execution.edge_id = Some(uuid::Uuid::nil());
            execution.initiating_user_sub = Some("admin-1".to_string());
            execution.workload_initiator = workload;
            let executions = Arc::new(InMemoryWorkflowExecutionRepository::new());
            executions.save_for_tenant(&team, &execution).await.unwrap();
            let host = Arc::new(StubContainerStepRunner::with_step_outcomes([(
                "test".to_string(),
                vec![StubOutcome::Success(ok_result(0))],
            )]));
            let use_case = RunContainerStepUseCase::new(host.clone()).with_secrets(
                store.clone(),
                Arc::new(RecordedProposedRuns::new(executions.clone())),
            );
            use_case.set_step_networks(Arc::new(OnEdge));
            use_case.set_secret_readers(Arc::new(RecordedSecretReaders::new(
                executions,
                Arc::new(Admins(vec!["admin-1"])),
            )));
            let for_the_host = use_case.edge_step_secrets().unwrap();
            let read = for_the_host.read(&team, run, &reference).await;
            if !is_a_lanes {
                let read = read.unwrap_or_else(|why| panic!("{said}: {why}"));
                assert_eq!(read.expose(), "k3y", "{said}");
                continue;
            }
            assert!(read.is_err(), "{said}: a secret was read for the host");
            let mut input = make_input("test");
            input.tenant_id = team.clone();
            input.workflow_execution_id = Some(run);
            input
                .env
                .insert("TOKEN".into(), "((secret.deploy/key#token))".into());
            let refused = use_case.run(input).await;
            assert!(
                matches!(
                    &refused,
                    Err(RunContainerStepError::Refused(why)) if why.contains("lane")
                ),
                "{said}: its step that names a secret was not refused as a lane's"
            );
            assert!(host.recorded_configs().is_empty(), "{said}");
        }
    }

    /// aegis-architecture ITEM-584: a step whose network names its hosts is
    /// given the secrets its manifest names.
    #[tokio::test]
    async fn a_step_that_names_its_hosts_is_given_the_secrets_its_manifest_names() {
        use crate::domain::secrets::{AccessContext, SensitiveString};
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        let team =
            crate::domain::tenant::TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let store = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(8)),
        ));
        let at = crate::domain::workspace_secrets::SecretRef::parse("search/key#value")
            .unwrap()
            .location(&team);
        store
            .write_secret(
                &at.effective_mount(),
                at.path(),
                HashMap::from([("value".to_string(), SensitiveString::new("k3y"))]),
                &AccessContext::system("test"),
            )
            .await
            .unwrap();
        // What the manifest says of `QUERY`, `None` on a node that reads no
        // manifest; what it is filled in as; what the step is given.
        let named = "((secret.search/key#value))";
        for (declared, filled, given) in [
            (Some("{{input.query}}"), named, None),
            (None, named, None),
            (Some(named), named, Some("k3y")),
            (Some("((secret.{{{input.name}}}))"), named, Some("k3y")),
            (
                Some("((secret.{{{input.name}}}))"),
                "((secret.search/key#value)) ((secret.search/key#value))",
                None,
            ),
            (
                Some("{{input.host}}/((secret.search/key#value))"),
                "h/((secret.search/key#value))",
                Some("h/k3y"),
            ),
            (
                Some("{{input.host}}/((secret.other#value))"),
                "((secret.search/key#value))/((secret.other#value))",
                None,
            ),
        ] {
            let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
                "fetch".to_string(),
                vec![StubOutcome::Success(ok_result(0))],
            )]));
            let uc = placed(runner.clone()).with_secrets(store.clone(), Arc::new(Proposed(false)));
            uc.set_secret_readers(Arc::new(Readers(None)));
            if let Some(declared) = declared {
                uc.set_step_manifests(declares(&[("QUERY", declared)]));
            }
            let mut input = make_input("fetch");
            input.tenant_id = team.clone();
            input.env.insert("QUERY".into(), filled.into());
            let ran = uc.run(input).await;
            let started = runner.recorded_configs();
            match given {
                Some(value) => {
                    assert!(ran.is_ok(), "{declared:?} filled in as {filled} is refused");
                    assert_eq!(started[0].env["QUERY"], value);
                }
                None => {
                    assert!(
                        matches!(&ran, Err(RunContainerStepError::Refused(s)) if s.contains("manifest")),
                        "{declared:?} filled in as {filled} is not refused"
                    );
                    assert!(started.is_empty(), "no container runs");
                }
            }
        }
    }

    /// A manifest that declares this env for every step and service.
    struct Declares(HashMap<String, String>);

    #[async_trait]
    impl StepManifests for Declares {
        async fn declared_env(
            &self,
            _tenant: &crate::domain::tenant::TenantId,
            _run: uuid::Uuid,
            _state: &StateName,
            _of: EnvOf<'_>,
        ) -> Result<HashMap<String, String>, String> {
            Ok(self.0.clone())
        }
    }

    fn declares(env: &[(&str, &str)]) -> Arc<Declares> {
        Arc::new(Declares(
            env.iter()
                .map(|(variable, value)| (variable.to_string(), value.to_string()))
                .collect(),
        ))
    }

    /// The env is the one of the version the run was started with, for a
    /// state's one step, for each of a parallel state's and for a service; a
    /// run with no record has no manifest to read.
    #[tokio::test]
    async fn a_steps_declared_env_is_read_from_its_runs_version() {
        use crate::domain::repository::WorkflowRepository;
        use crate::domain::workflow::WorkflowExecution;
        use crate::infrastructure::repositories::{
            InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
        };
        use crate::infrastructure::workflow_parser::WorkflowParser;
        let team =
            crate::domain::tenant::TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let mut workflow = WorkflowParser::parse_yaml(
            r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: two-kinds
  version: "1.0.0"
spec:
  initial_state: ONE
  states:
    ONE:
      kind: ContainerRun
      name: one
      image: "docker.io/library/alpine:3.20"
      command: ["true"]
      env: {TOKEN: "((secret.one#k))"}
      services:
        - name: cache
          image: "docker.io/library/redis:7"
          ports: [6379]
          env: {TOKEN: "((secret.cache#k))"}
      transitions:
        - condition: always
          target: BOTH
    BOTH:
      kind: ParallelContainerRun
      completion: all_succeed
      steps:
        - name: left
          image: "docker.io/library/alpine:3.20"
          command: ["true"]
          env: {TOKEN: "((secret.left#k))"}
        - name: right
          image: "docker.io/library/alpine:3.20"
          command: ["true"]
      transitions: []
"#,
        )
        .unwrap();
        workflow.tenant_id = team.clone();
        let workflows = Arc::new(InMemoryWorkflowRepository::new());
        workflows.save_for_tenant(&team, &workflow).await.unwrap();
        let run = uuid::Uuid::new_v4();
        let mut execution = WorkflowExecution::new(
            &workflow,
            ExecutionId(run),
            serde_json::json!({}),
            "zaru-pro".to_string(),
        );
        execution.tenant_id = team.clone();
        let executions = Arc::new(InMemoryWorkflowExecutionRepository::new());
        executions.save_for_tenant(&team, &execution).await.unwrap();
        let manifests = RecordedStepManifests::new(executions, workflows);
        for (state, of, token) in [
            ("ONE", EnvOf::Step("one"), Some("((secret.one#k))")),
            ("ONE", EnvOf::Service("cache"), Some("((secret.cache#k))")),
            ("ONE", EnvOf::Service("one"), None),
            ("BOTH", EnvOf::Step("left"), Some("((secret.left#k))")),
            ("BOTH", EnvOf::Step("right"), None),
            ("BOTH", EnvOf::Step("other"), None),
            ("BOTH", EnvOf::Service("cache"), None),
            ("NONE", EnvOf::Step("one"), None),
        ] {
            let state = StateName::new(state).unwrap();
            let env = manifests
                .declared_env(&team, run, &state, of)
                .await
                .unwrap();
            assert_eq!(
                env.get("TOKEN").map(String::as_str),
                token,
                "{state} {of:?}"
            );
        }
        let state = StateName::new("ONE").unwrap();
        assert!(manifests
            .declared_env(&team, uuid::Uuid::new_v4(), &state, EnvOf::Step("one"))
            .await
            .is_err());
    }

    /// aegis-architecture ITEM-584: a version stored before its registration
    /// looked at this is held at the step, whatever the step may reach: a
    /// template inside a reference reads the run's input alone, and none
    /// stands there in a workflow that has an agent.
    #[tokio::test]
    async fn a_stored_versions_references_are_held_at_the_step() {
        use crate::domain::repository::WorkflowRepository;
        use crate::domain::secrets::{AccessContext, SensitiveString};
        use crate::domain::workflow::{StateKind, WorkflowExecution};
        use crate::infrastructure::repositories::{
            InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
        };
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        use crate::infrastructure::workflow_parser::WorkflowParser;
        let team =
            crate::domain::tenant::TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let store = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(8)),
        ));
        let at = crate::domain::workspace_secrets::SecretRef::parse("search/key#value")
            .unwrap()
            .location(&team);
        store
            .write_secret(
                &at.effective_mount(),
                at.path(),
                HashMap::from([("value".to_string(), SensitiveString::new("k3y"))]),
                &AccessContext::system("test"),
            )
            .await
            .unwrap();
        let named = "((secret.search/key#value))";
        let picked = "((secret.{{{input.name}}}))";
        let note = "{kind: Action, action: update_blackboard, args: {note: done}, transitions: []}";
        let agent = "{kind: Agent, agent: reviewer, input: \"review it\", transitions: []}";
        for (last, declared, given) in [
            (note, picked, true),
            (note, "((secret.{{{LAST.output}}}))", false),
            (agent, named, true),
            (agent, picked, false),
        ] {
            for open in [false, true] {
                let mut workflow = WorkflowParser::parse_yaml(
                    &r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: stored-before
  version: "1.0.0"
spec:
  initial_state: BUILD
  states:
    BUILD:
      kind: ContainerRun
      name: fetch
      image: "docker.io/library/alpine:3.20"
      command: ["true"]
      transitions:
        - condition: always
          target: LAST
    LAST: AFTER
"#
                    .replace("AFTER", last),
                )
                .unwrap();
                workflow.tenant_id = team.clone();
                let build = StateName::new("BUILD").unwrap();
                match &mut workflow.spec.states.get_mut(&build).unwrap().kind {
                    StateKind::ContainerRun { env, .. } => {
                        env.insert("TOKEN".into(), declared.into());
                    }
                    _ => unreachable!("BUILD is a ContainerRun"),
                }
                let workflows = Arc::new(InMemoryWorkflowRepository::new());
                workflows.save_for_tenant(&team, &workflow).await.unwrap();
                let run = uuid::Uuid::new_v4();
                let mut execution = WorkflowExecution::new(
                    &workflow,
                    ExecutionId(run),
                    serde_json::json!({ "name": "search/key#value" }),
                    "zaru-pro".to_string(),
                );
                execution.tenant_id = team.clone();
                let executions = Arc::new(InMemoryWorkflowExecutionRepository::new());
                executions.save_for_tenant(&team, &execution).await.unwrap();
                let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
                    "fetch".to_string(),
                    vec![StubOutcome::Success(ok_result(0))],
                )]));
                let uc = RunContainerStepUseCase::new(runner.clone())
                    .with_secrets(store.clone(), Arc::new(Proposed(false)));
                if open {
                    uc.set_step_networks(Arc::new(OpenNetwork(&["BUILD/TOKEN"])));
                } else {
                    uc.set_step_networks(Arc::new(OneNetwork));
                }
                uc.set_secret_readers(Arc::new(Readers(None)));
                uc.set_step_manifests(Arc::new(RecordedStepManifests::new(executions, workflows)));
                let mut input = make_input("fetch");
                input.tenant_id = team.clone();
                input.workflow_execution_id = Some(run);
                input.env.insert("TOKEN".into(), named.into());
                let ran = uc.run(input).await;
                let started = runner.recorded_configs();
                if given {
                    assert!(
                        ran.is_ok(),
                        "{declared} beside {last}, open {open}, is refused"
                    );
                    assert_eq!(started[0].env["TOKEN"], "k3y");
                } else {
                    assert!(
                        matches!(&ran, Err(RunContainerStepError::Refused(s)) if s.contains("template")),
                        "{declared} beside {last}, open {open}, is not refused"
                    );
                    assert!(started.is_empty(), "no container runs");
                }
            }
        }
    }

    /// aegis-architecture ITEM-584: a run's input names no secret of its
    /// steps, whoever started the run and wherever the input was written; the
    /// workflow's manifest does, in the step that uses it.
    #[tokio::test]
    async fn a_runs_input_names_no_secret_of_its_steps() {
        use crate::domain::repository::WorkflowRepository;
        use crate::domain::seal_session::SealStartAttestation;
        use crate::domain::secrets::{AccessContext, SensitiveString};
        use crate::domain::workflow::WorkflowExecution;
        use crate::domain::workload_identity_exchange::{MachineTokenBinding, WorkloadInitiator};
        use crate::infrastructure::repositories::{
            InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
        };
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        use crate::infrastructure::workflow_parser::WorkflowParser;
        use serde_json::json;
        let team =
            crate::domain::tenant::TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let store = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(8)),
        ));
        let at = crate::domain::workspace_secrets::SecretRef::parse("search/key#value")
            .unwrap()
            .location(&team);
        store
            .write_secret(
                &at.effective_mount(),
                at.path(),
                HashMap::from([("value".to_string(), SensitiveString::new("k3y"))]),
                &AccessContext::system("test"),
            )
            .await
            .unwrap();
        let named = "((secret.search/key#value))";
        let carbon = Some(("https://carbonforge.dev", true));
        let file = json!({ "token": named });
        let nested = json!({ "deploy": { "tokens": [named] } });
        let manual = json!({ "manual": { "token": named } });
        // What the manifest says of `TOKEN`; the run's input; the issuer of
        // the workload that started it, and whether by an envelope of its
        // own; the variable, and what it is filled in as.
        let whole = file.to_string();
        let whole_manual = manual.to_string();
        for (declared, given_input, by, variable, filled) in [
            // Written in a pipeline's file, and typed at its start.
            ("{{input.token}}", &file, carbon, "TOKEN", named),
            (
                "{{{input.deploy.tokens.0}}}",
                &nested,
                carbon,
                "TOKEN",
                named,
            ),
            ("{{input.manual.token}}", &manual, carbon, "TOKEN", named),
            // The whole input, which every ContainerRun step is given.
            ("plain", &file, carbon, "INTENT_INPUTS", whole.as_str()),
            (
                "plain",
                &manual,
                carbon,
                "INTENT_INPUTS",
                whole_manual.as_str(),
            ),
            // A run started from within a run, one of another issuer's
            // workload, and a person's.
            (
                "{{input.token}}",
                &file,
                Some(("https://carbonforge.dev", false)),
                "TOKEN",
                named,
            ),
            (
                "{{input.token}}",
                &file,
                Some(("https://ci.example.com", true)),
                "TOKEN",
                named,
            ),
            ("{{input.token}}", &file, None, "TOKEN", named),
        ] {
            let mut workflow = WorkflowParser::parse_yaml(
                &r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: from-a-file
  version: "1.0.0"
spec:
  initial_state: BUILD
  states:
    BUILD:
      kind: ContainerRun
      name: fetch
      image: "docker.io/library/alpine:3.20"
      command: ["true"]
      env: {TOKEN: "DECLARED"}
      transitions: []
"#
                .replace("DECLARED", declared),
            )
            .unwrap();
            workflow.tenant_id = team.clone();
            let workflows = Arc::new(InMemoryWorkflowRepository::new());
            workflows.save_for_tenant(&team, &workflow).await.unwrap();
            let run = uuid::Uuid::new_v4();
            let mut execution = WorkflowExecution::new(
                &workflow,
                ExecutionId(run),
                given_input.clone(),
                "zaru-pro".to_string(),
            );
            execution.tenant_id = team.clone();
            if let Some((issuer, sealed)) = by {
                execution.workload_initiator = Some(WorkloadInitiator {
                    binding: MachineTokenBinding {
                        id: uuid::Uuid::new_v4(),
                        revision: 1,
                    },
                    issuer: uuid::Uuid::new_v4(),
                    src: json!({
                        "iss": issuer,
                        "sub": "carbon-forge:instance:i:workspace:w:tree:t:pipeline:deploy",
                        "run_event": "manual",
                        "run_on": "trunk",
                    }),
                });
                execution.seal_attestation = sealed.then(|| SealStartAttestation {
                    session_id: "session-1".into(),
                    envelope_digest: "00".repeat(32),
                });
            }
            let executions = Arc::new(InMemoryWorkflowExecutionRepository::new());
            executions.save_for_tenant(&team, &execution).await.unwrap();
            let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
                "fetch".to_string(),
                vec![StubOutcome::Success(ok_result(0))],
            )]));
            let uc = placed(runner.clone()).with_secrets(store.clone(), Arc::new(Proposed(false)));
            uc.set_secret_readers(Arc::new(Readers(None)));
            uc.set_step_manifests(Arc::new(RecordedStepManifests::new(executions, workflows)));
            let mut input = make_input("fetch");
            input.tenant_id = team.clone();
            input.workflow_execution_id = Some(run);
            input.env.insert(variable.into(), filled.into());
            let ran = uc.run(input).await;
            let started = runner.recorded_configs();
            assert!(
                matches!(
                    &ran,
                    Err(RunContainerStepError::Refused(s))
                        if s.contains("a run's input never names a secret")
                            && s.contains("in the env of the step that uses it")
                ),
                "{declared} of {given_input} by {by:?} is not refused, or not with where to name it"
            );
            assert!(started.is_empty(), "no container runs");
        }
    }

    /// A node whose runtime refuses every run network.
    struct NoPlace;

    #[async_trait]
    impl StepNetworks for NoPlace {
        async fn place_step(
            &self,
            _run: uuid::Uuid,
            _tenant_id: &crate::domain::tenant::TenantId,
            _state: &StateName,
            _declared: &crate::domain::network_policy::NetworkPolicy,
        ) -> Result<crate::domain::runtime::RunEndpoint, String> {
            Err("the container runtime refused the run network".to_string())
        }

        async fn release_step(
            &self,
            _run: uuid::Uuid,
            _endpoint: &crate::domain::runtime::RunEndpoint,
        ) {
        }
    }

    /// A step's image is named in full: core writes a short name out itself,
    /// and what it checked is what runs.
    #[tokio::test]
    async fn a_steps_image_is_written_out_in_full_before_it_runs() {
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
            "test".to_string(),
            vec![StubOutcome::Success(ok_result(0))],
        )]));
        let use_case = placed(runner.clone());
        for image in [
            "",
            "a3f",
            "222222222222",
            "sha256:a3f",
            "oci:/srv/app",
            "docker://alpine",
        ] {
            let mut input = make_input("test");
            input.image = image.to_string();
            let refused = use_case.run(input).await;
            assert!(
                matches!(refused, Err(RunContainerStepError::Refused(_))),
                "{image:?} is not refused"
            );
        }
        use_case
            .run(make_input("test"))
            .await
            .expect("a short name runs");
        let ran: Vec<String> = runner
            .recorded_configs()
            .into_iter()
            .map(|config| config.image)
            .collect();
        assert_eq!(ran, ["docker.io/library/rust:1.88"]);
    }

    #[tokio::test]
    async fn a_step_names_an_image_under_a_kept_path_only_for_its_own_workspace() {
        use crate::domain::step_image::tests::{hold_this_process, OWN};
        hold_this_process();
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
            "test".to_string(),
            vec![StubOutcome::Success(ok_result(0))],
        )]));
        let use_case = placed(runner.clone());
        let input = |tenant_id| RunContainerStepInput {
            image: "registry.kept.test/base/app:1".to_string(),
            tenant_id,
            ..make_input("test")
        };
        let other = crate::domain::tenant::TenantId::consumer();
        assert!(matches!(
            use_case.run(input(other)).await,
            Err(RunContainerStepError::Refused(_))
        ));
        assert!(runner.recorded_configs().is_empty());
        let own = crate::domain::tenant::TenantId::new(OWN).unwrap();
        use_case
            .run(input(own))
            .await
            .expect("its own workspace's step");
    }

    /// zaru ITEM-1978: for two days no container step ran and no metric said
    /// so.
    #[tokio::test]
    async fn every_try_of_a_step_is_counted_by_whether_its_container_ran() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let scrape = recorder.handle();
        let _recorder = metrics::set_default_local_recorder(&recorder);
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
            "test".to_string(),
            vec![StubOutcome::Success(ok_result(1))],
        )]));

        placed(runner.clone())
            .run(make_input("test"))
            .await
            .unwrap();
        let refused = RunContainerStepUseCase::new(runner.clone());
        refused.set_step_networks(Arc::new(NoPlace));
        assert!(refused.run(make_input("test")).await.is_err());
        let unconfigured = RunContainerStepUseCase::new(runner);
        assert!(unconfigured.run(make_input("test")).await.is_err());

        let scrape = scrape.render();
        for line in [
            "aegis_container_step_tries_total{outcome=\"ran\"} 1",
            "aegis_container_step_tries_total{outcome=\"not_run\"} 2",
        ] {
            assert!(scrape.contains(line), "{line} is not in {scrape}");
        }
    }

    fn make_input(name: &str) -> RunContainerStepInput {
        RunContainerStepInput {
            execution_id: ExecutionId::new(),
            state_name: StateName::new("BUILD").unwrap(),
            name: name.to_string(),
            image: "rust:1.88".to_string(),
            image_pull_policy: ImagePullPolicy::IfNotPresent,
            command: vec!["cargo".to_string(), "test".to_string()],
            env: HashMap::new(),
            workdir: Some("/workspace".to_string()),
            volumes: Vec::new(),
            resources: None,
            registry_credentials: None,
            max_attempts: 1,
            shell: false,
            read_only_root_filesystem: false,
            run_as_user: None,
            network: crate::domain::network_policy::NetworkPolicy::deny_all(),
            workflow_execution_id: Some(uuid::Uuid::nil()),
            tenant_id: crate::domain::tenant::TenantId::default(),
            cache: None,
            artifacts: None,
        }
    }

    /// What was done to a run's left containers and network, in order.
    type Done = Arc<Mutex<Vec<String>>>;

    /// A runner on an engine where a dead core left `left`; one taken over
    /// ends with `exit_code`.
    struct LeftRunner {
        left: Mutex<Vec<LeftStep>>,
        exit_code: i32,
        done: Done,
    }

    fn ended(exit_code: i32, stdout: &str) -> ContainerStepResult {
        ContainerStepResult {
            exit_code,
            stdout: stdout.to_string(),
            stderr: String::new(),
            duration_ms: 1,
            collected: Vec::new(),
        }
    }

    #[async_trait]
    impl ContainerStepRunner for LeftRunner {
        async fn run_step(
            &self,
            config: ContainerStepConfig,
        ) -> Result<ContainerStepResult, ContainerStepError> {
            self.done
                .lock()
                .unwrap()
                .push(format!("run {}", config.name));
            Ok(ended(0, "anew"))
        }

        async fn left_steps(&self, _run: uuid::Uuid) -> Vec<LeftStep> {
            self.left.lock().unwrap().clone()
        }

        async fn take_over_step(
            &self,
            left: &LeftStep,
            config: ContainerStepConfig,
        ) -> Result<ContainerStepResult, ContainerStepError> {
            let limit = config.resources.and_then(|r| r.timeout).unwrap();
            assert!(
                limit <= Duration::from_secs(600),
                "only the time it has left"
            );
            self.done
                .lock()
                .unwrap()
                .push(format!("take {}", left.container));
            Ok(ended(self.exit_code, "taken over"))
        }

        async fn remove_left(&self, left: &LeftStep) {
            self.done
                .lock()
                .unwrap()
                .push(format!("remove {}", left.container));
            self.left.lock().unwrap().retain(|l| l != left);
        }
    }

    /// A run network that outlived the core that made it.
    struct LeftNetwork(Done);

    #[async_trait]
    impl StepNetworks for LeftNetwork {
        async fn place_step(
            &self,
            _run: uuid::Uuid,
            _tenant_id: &crate::domain::tenant::TenantId,
            _state: &StateName,
            _declared: &crate::domain::network_policy::NetworkPolicy,
        ) -> Result<crate::domain::runtime::RunEndpoint, String> {
            self.0.lock().unwrap().push("place".to_string());
            Ok(endpoint())
        }

        async fn release_step(
            &self,
            _run: uuid::Uuid,
            _endpoint: &crate::domain::runtime::RunEndpoint,
        ) {
        }

        async fn adopt_step(
            &self,
            _run: uuid::Uuid,
            _tenant_id: &crate::domain::tenant::TenantId,
            _state: &StateName,
            _declared: &crate::domain::network_policy::NetworkPolicy,
            endpoint: &crate::domain::runtime::RunEndpoint,
        ) -> Result<(), String> {
            self.0
                .lock()
                .unwrap()
                .push(format!("adopt {}", endpoint.address));
            Ok(())
        }

        async fn left_runs(&self) -> Vec<uuid::Uuid> {
            vec![uuid::Uuid::nil()]
        }

        async fn hold_left(
            &self,
            _run: uuid::Uuid,
            addresses: &[std::net::Ipv4Addr],
        ) -> Result<(), String> {
            self.0.lock().unwrap().push(format!("hold {addresses:?}"));
            Ok(())
        }

        async fn end_left(&self, _run: uuid::Uuid) {
            self.0.lock().unwrap().push("end networks".to_string());
        }
    }

    fn left_step(container: &str, step_name: &str, call: &str) -> LeftStep {
        LeftStep {
            container: container.to_string(),
            state_name: "BUILD".to_string(),
            step_name: step_name.to_string(),
            call: Some(call.to_string()),
            attempt: Some(1),
            mounts: ExecutionId::new(),
            volumes: Vec::new(),
            endpoint: Some(endpoint()),
            started: true,
            ends_at: Utc::now() + chrono::Duration::seconds(600),
        }
    }

    fn after_a_restart(left: Vec<LeftStep>, exit_code: i32) -> (RunContainerStepUseCase, Done) {
        let done = Done::default();
        let use_case = RunContainerStepUseCase::new(Arc::new(LeftRunner {
            left: Mutex::new(left),
            exit_code,
            done: done.clone(),
        }));
        use_case.set_step_networks(Arc::new(LeftNetwork(done.clone())));
        (use_case, done)
    }

    /// zaru ITEM-1946: a step sent again after its core restarted takes over
    /// the container its first try started, when it is the same call of the
    /// same run.
    #[tokio::test]
    async fn a_step_sent_again_takes_over_its_own_container() {
        let (uc, done) = after_a_restart(vec![left_step("mine", "lint", "call-7")], 0);
        let out = uc
            .run_called(make_input("lint"), Some("call-7".to_string()))
            .await
            .expect("the step ends");
        assert_eq!(out.stdout, "taken over");
        assert_eq!(*done.lock().unwrap(), ["adopt 10.89.0.3", "take mine"]);
    }

    /// Another call's container of the same step is not this step's: it is
    /// removed, and the step starts anew. So is one whose call is not known.
    #[tokio::test]
    async fn a_left_container_of_another_call_is_removed_and_the_step_starts_anew() {
        for call in [Some("call-8".to_string()), None] {
            let (uc, done) = after_a_restart(vec![left_step("mine", "lint", "call-7")], 0);
            let out = uc.run_called(make_input("lint"), call).await.unwrap();
            assert_eq!(out.stdout, "anew");
            assert_eq!(*done.lock().unwrap(), ["remove mine", "place", "run lint"]);
        }
    }

    /// A step taken over that ends red is run again: its network and its
    /// volumes were gone while no core served them, so its failure may be
    /// the restart's.
    #[tokio::test]
    async fn a_step_taken_over_that_fails_is_run_again() {
        let (uc, done) = after_a_restart(vec![left_step("mine", "lint", "call-7")], 1);
        let out = uc
            .run_called(make_input("lint"), Some("call-7".to_string()))
            .await
            .unwrap();
        assert_eq!(out.stdout, "anew");
        assert_eq!(
            *done.lock().unwrap(),
            ["adopt 10.89.0.3", "take mine", "run lint"]
        );
    }

    /// A store of one cache entry, which notes where each copy of it is put.
    #[derive(Default)]
    struct OneEntry(Mutex<Vec<std::path::PathBuf>>);

    #[async_trait]
    impl crate::application::step_files::StepFileStore for OneEntry {
        async fn put(
            &self,
            _tenant: &crate::domain::tenant::TenantId,
            _volume: &str,
            _rel: &str,
            _local: &std::path::Path,
            _until: Option<tokio::time::Instant>,
        ) -> Result<u64, String> {
            Err("it takes nothing".to_string())
        }
        async fn get(
            &self,
            _tenant: &crate::domain::tenant::TenantId,
            _volume: &str,
            _rel: &str,
            local: &std::path::Path,
        ) -> Result<(), String> {
            let mut archive = tar::Builder::new(std::fs::File::create(local).unwrap());
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_mode(0o755);
            header.set_size(0);
            archive
                .append_data(&mut header, "target/", std::io::empty())
                .unwrap();
            archive.finish().unwrap();
            self.0.lock().unwrap().push(local.to_path_buf());
            Ok(())
        }
        async fn remove(
            &self,
            _tenant: &crate::domain::tenant::TenantId,
            _volume: &str,
            _rel: &str,
        ) -> Result<(), String> {
            Ok(())
        }
        async fn unchanged_since(
            &self,
            _tenant: &crate::domain::tenant::TenantId,
            _volume: &str,
            _rel: &str,
            _before: chrono::DateTime<Utc>,
        ) -> Result<Vec<String>, String> {
            Ok(Vec::new())
        }
    }

    struct OnePool;

    #[async_trait]
    impl crate::domain::cache_pool::CachePools for OnePool {
        async fn pool_of(
            &self,
            _tenant: &crate::domain::tenant::TenantId,
            _run: uuid::Uuid,
        ) -> anyhow::Result<crate::domain::cache_pool::RunPools> {
            let own = crate::domain::cache_pool::CachePool::named("own");
            Ok(crate::domain::cache_pool::RunPools::new(own, None))
        }
    }

    /// A runner that notes whether the node holds a copy of the step's cache
    /// when it is called, and removes the copy it is given, as the real one
    /// does. A container taken over ends red, and the first new one is lost.
    struct SeesTheCache {
        left: LeftStep,
        copies: Arc<OneEntry>,
        seen: Mutex<Vec<(&'static str, bool)>>,
    }

    impl SeesTheCache {
        /// How often it was called, this time included.
        fn sees(&self, called: &'static str) -> usize {
            let held = self.copies.0.lock().unwrap().iter().any(|at| at.exists());
            let mut seen = self.seen.lock().unwrap();
            seen.push((called, held));
            seen.len()
        }
    }

    #[async_trait]
    impl ContainerStepRunner for SeesTheCache {
        async fn run_step(
            &self,
            config: ContainerStepConfig,
        ) -> Result<ContainerStepResult, ContainerStepError> {
            let calls = self.sees("run");
            assert_eq!(config.restore.len(), 1);
            for archive in &config.restore {
                let _ = std::fs::remove_file(&archive.tar);
            }
            if calls == 2 {
                return Err(ContainerStepError::DockerError("lost".to_string()));
            }
            Ok(ended(0, "anew"))
        }

        async fn left_steps(&self, _run: uuid::Uuid) -> Vec<LeftStep> {
            vec![self.left.clone()]
        }

        async fn take_over_step(
            &self,
            _left: &LeftStep,
            _config: ContainerStepConfig,
        ) -> Result<ContainerStepResult, ContainerStepError> {
            self.sees("take");
            Ok(ended(1, "taken over"))
        }
    }

    /// ITEM-748: the node holds a copy of a step's cache only until a
    /// container has it: none while a step goes on in the container it took
    /// over, and a new one for each container that is started.
    #[tokio::test(start_paused = true)]
    async fn each_container_a_step_starts_is_given_its_cache_and_no_copy_waits() {
        use crate::application::step_files::{
            CacheEntry, CacheLimits, InMemoryStepFileIndex, KeptPath, StepFileIndex,
            StepFilesUseCase,
        };
        let index = Arc::new(InMemoryStepFileIndex::default());
        index
            .add_cache_entry(&CacheEntry {
                tenant_id: crate::domain::tenant::TenantId::default(),
                pool: crate::domain::cache_pool::CachePool::named("own"),
                key: "cargo".to_string(),
                location: "entries/x".to_string(),
                paths: vec![KeptPath {
                    path: "/cache/target".to_string(),
                    file: "0.tar".to_string(),
                }],
                size_bytes: 1,
                saved_at: Utc::now(),
                last_used_at: Utc::now(),
            })
            .await
            .unwrap();
        let copies = Arc::new(OneEntry::default());
        let files = StepFilesUseCase::new(
            copies.clone(),
            index,
            Arc::new(OnePool),
            CacheLimits::default(),
        );
        let runner = Arc::new(SeesTheCache {
            left: left_step("mine", "lint", "call-7"),
            copies,
            seen: Mutex::new(Vec::new()),
        });
        let uc = RunContainerStepUseCase::new(runner.clone()).with_step_files(Arc::new(files));
        uc.set_step_networks(Arc::new(LeftNetwork(Done::default())));
        let mut input = make_input("lint");
        input.max_attempts = 3;
        let cache = serde_json::json!({"key": "cargo", "paths": ["/cache/target"]});
        input.cache = Some(serde_json::from_value(cache).unwrap());

        let out = uc
            .run_called(input, Some("call-7".to_string()))
            .await
            .expect("the step ends");

        assert_eq!(out.stdout, "anew");
        assert_eq!(
            *runner.seen.lock().unwrap(),
            [("take", false), ("run", true), ("run", true)]
        );
    }

    /// A runner whose engine loses a container that is taken over.
    struct LosesTheLeftStep;

    #[async_trait]
    impl ContainerStepRunner for LosesTheLeftStep {
        async fn run_step(
            &self,
            _config: ContainerStepConfig,
        ) -> Result<ContainerStepResult, ContainerStepError> {
            Ok(ended(0, "anew"))
        }

        async fn take_over_step(
            &self,
            _left: &LeftStep,
            _config: ContainerStepConfig,
        ) -> Result<ContainerStepResult, ContainerStepError> {
            Err(ContainerStepError::DockerError(
                "wait: PGPASSWORD=pa55-w0rd".to_string(),
            ))
        }
    }

    /// aegis-architecture ITEM-494: the error of a step taken over reads as
    /// its output does, in the log line where the step is run again, and in
    /// the step's own error where it is not.
    #[test]
    fn the_error_of_a_step_taken_over_reads_as_its_output() {
        use crate::presentation::test_log_capture::capture_logs;
        for files_stored in [true, false] {
            let (ended, logs) = capture_logs(async {
                let uc = RunContainerStepUseCase::new(Arc::new(LosesTheLeftStep));
                let input = make_input("lint");
                let log = uc.begin_log(input.execution_id.0, &input, None, true).await;
                let password = SecretRef::parse("db/zaru#password").unwrap();
                let start = StepStart {
                    mounts: input.execution_id,
                    call: Some("call-7".to_string()),
                    ends_at: None,
                    attempt: 1,
                    taken: Some(left_step("mine", "lint", "call-7")),
                    files_stored,
                    secrets: HashMap::from([(password, "pa55-w0rd".to_string())]),
                    log: Arc::new(log),
                };
                uc.execute_with(input, start, endpoint(), None, None).await
            });
            let error = ended.err().map(|e| e.to_string());
            assert_eq!(error.is_none(), files_stored, "{error:?}");
            for told in [Some(logs), error].into_iter().flatten() {
                assert!(
                    told.contains("wait: PGPASSWORD=[secret db/zaru#password]"),
                    "{told}"
                );
                assert!(!told.contains("pa55-w0rd"), "{told}");
            }
        }
    }

    /// Another step of the run still has its container: it is left alone,
    /// and its address is given to nobody.
    #[tokio::test]
    async fn another_steps_left_container_keeps_its_address() {
        let (uc, done) = after_a_restart(vec![left_step("theirs", "test", "call-9")], 0);
        uc.run_called(make_input("lint"), Some("call-7".to_string()))
            .await
            .unwrap();
        assert_eq!(
            *done.lock().unwrap(),
            ["hold [10.89.0.3]", "place", "run lint"]
        );
    }

    /// What nobody comes back for: a left container is removed at its own
    /// time limit, and the run's networks once it has none.
    #[tokio::test]
    async fn what_a_dead_core_left_is_removed_at_its_time_limit() {
        let (uc, done) = after_a_restart(vec![left_step("mine", "lint", "call-7")], 0);
        uc.sweep_left().await;
        assert!(
            done.lock().unwrap().is_empty(),
            "it may still be taken over"
        );

        let mut late = left_step("mine", "lint", "call-7");
        late.ends_at = Utc::now() - chrono::Duration::seconds(1);
        let (uc, done) = after_a_restart(vec![late], 0);
        uc.sweep_left().await;
        assert_eq!(*done.lock().unwrap(), ["remove mine", "end networks"]);
    }

    /// AEGIS ADR-157 D4: a team's step gets its secret in its env, the
    /// workflow gets the output without it, and a run of no workspace may
    /// name none.
    #[tokio::test]
    async fn a_steps_secret_reaches_its_env_and_is_scrubbed_from_its_output() {
        use crate::domain::secrets::{AccessContext, SensitiveString};
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        let team =
            crate::domain::tenant::TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let store = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(8)),
        ));
        let at = crate::domain::workspace_secrets::SecretRef::parse("cloudflare/zaru#api_token")
            .unwrap()
            .location(&team);
        store
            .write_secret(
                &at.effective_mount(),
                at.path(),
                HashMap::from([(
                    "api_token".to_string(),
                    SensitiveString::new("cf-T0K3N-value"),
                )]),
                &AccessContext::system("test"),
            )
            .await
            .unwrap();
        let echo = ContainerStepResult {
            exit_code: 0,
            stdout: "deployed with postgres://zaru:cf-T0K3N-value@db/zaru".into(),
            stderr: String::new(),
            duration_ms: 1,
            collected: Vec::new(),
        };
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
            "deploy".to_string(),
            vec![
                StubOutcome::Success(echo),
                StubOutcome::Error(ContainerStepError::DockerError(
                    "start_container: DATABASE_URL=postgres://zaru:cf-T0K3N-value@db/zaru".into(),
                )),
            ],
        )]));
        let uc = placed(runner.clone()).with_secrets(store, Arc::new(Proposed(false)));
        uc.set_secret_readers(Arc::new(Readers(None)));
        let mut input = make_input("deploy");
        input.tenant_id = team;
        uc.set_step_manifests(declares(&[
            (
                "CLOUDFLARE_API_TOKEN",
                "((secret.cloudflare/zaru#api_token))",
            ),
            (
                "DATABASE_URL",
                "postgres://zaru:((secret.cloudflare/zaru#api_token))@db/zaru",
            ),
        ]));
        input.env.insert(
            "CLOUDFLARE_API_TOKEN".into(),
            "((secret.cloudflare/zaru#api_token))".into(),
        );
        // Its value is what is taken out, whatever the variable is called.
        input.env.insert(
            "DATABASE_URL".into(),
            "postgres://zaru:((secret.cloudflare/zaru#api_token))@db/zaru".into(),
        );
        let out = uc.run(input.clone()).await.expect("the step runs");
        assert_eq!(
            runner.recorded_configs()[0].env["CLOUDFLARE_API_TOKEN"],
            "cf-T0K3N-value"
        );
        assert_eq!(
            runner.recorded_configs()[0].env["DATABASE_URL"],
            "postgres://zaru:cf-T0K3N-value@db/zaru"
        );
        assert_eq!(
            runner.recorded_configs()[0]
                .output
                .secrets
                .values()
                .collect::<Vec<_>>(),
            ["cf-T0K3N-value"],
            "the runner takes it out before it cuts the output"
        );
        assert_eq!(
            out.stdout,
            "deployed with postgres://zaru:[secret cloudflare/zaru#api_token]@db/zaru"
        );
        // A failed step's error is read where its output is
        // (aegis-architecture ITEM-494).
        let Err(failed) = uc.run(input).await else {
            panic!("the step ran");
        };
        assert_eq!(
            failed.to_string(),
            "docker error: start_container: \
             DATABASE_URL=postgres://zaru:[secret cloudflare/zaru#api_token]@db/zaru"
        );

        let mut shared = make_input("deploy");
        shared
            .env
            .insert("T".into(), "((secret.cloudflare/zaru#api_token))".into());
        assert!(matches!(
            placed(runner.clone()).run(shared).await,
            Err(RunContainerStepError::Refused(_))
        ));
    }

    /// AEGIS ADR-169, Update of 2026-12-24, item 7: a service is given the
    /// secret its env names under every rule its state's step is, and refused
    /// in the same words.
    #[tokio::test]
    async fn a_service_is_given_a_secret_under_a_steps_rules() {
        use crate::domain::proposed_run::PROPOSED_RUN_READS_NO_VAULT;
        use crate::domain::secrets::{AccessContext, SensitiveString};
        use crate::domain::tenant::TenantId;
        use crate::domain::workspace_secrets::MEMBER_RUN_READS_NO_TEAM_SECRET;
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        let team = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let store = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(8)),
        ));
        let named = "((secret.cloudflare/zaru#password))";
        let reference = SecretRef::parse("cloudflare/zaru#password").unwrap();
        let value = uuid::Uuid::new_v4().to_string();
        let stored = SensitiveString::new(value.as_str());
        let at = reference.location(&team);
        store
            .write_secret(
                &at.effective_mount(),
                at.path(),
                HashMap::from([("password".to_string(), stored)]),
                &AccessContext::system("test"),
            )
            .await
            .unwrap();
        let postgres: ContainerService = serde_json::from_value(serde_json::json!({
            "name": "postgres",
            "image": "postgres:17",
            "env": { "POSTGRES_PASSWORD": named },
            "ports": [5432],
        }))
        .unwrap();
        let state = StateName::new("BUILD").unwrap();

        struct Node {
            proposed: bool,
            readers: Option<&'static str>,
            declared: &'static str,
            environment: Option<InEnvironment>,
            networks: Arc<dyn StepNetworks>,
        }
        let node = || Node {
            proposed: false,
            readers: None,
            declared: named,
            environment: None,
            networks: Arc::new(OneNetwork),
        };
        let read = |tenant: &TenantId, node: Node| {
            let uc = RunContainerStepUseCase::new(Arc::new(StubContainerStepRunner::default()))
                .with_secrets(store.clone(), Arc::new(Proposed(node.proposed)));
            uc.set_step_networks(node.networks);
            uc.set_secret_readers(Arc::new(Readers(node.readers)));
            uc.set_step_manifests(declares(&[("POSTGRES_PASSWORD", node.declared)]));
            if let Some(environment) = node.environment {
                uc.set_state_environments(Arc::new(environment));
            }
            let (tenant, state, service) = (tenant.clone(), state.clone(), postgres.clone());
            async move {
                uc.of_service(&tenant, uuid::Uuid::new_v4(), &state, &service)
                    .await
            }
        };
        let acknowledged: &[&str] = &["BUILD.postgres/POSTGRES_PASSWORD"];
        let as_the_steps: &[&str] = &["BUILD/POSTGRES_PASSWORD"];

        for given in [
            node(),
            Node {
                environment: Some(InEnvironment(Ok(Some("production")))),
                ..node()
            },
            Node {
                networks: Arc::new(OpenNetwork(acknowledged)),
                ..node()
            },
        ] {
            let values = read(&team, given).await.expect("the service may read it");
            assert_eq!(values.len(), 1);
            assert!(values.get(&reference) == Some(&value));
        }

        for (refusing, sentence) in [
            (
                Node {
                    proposed: true,
                    ..node()
                },
                PROPOSED_RUN_READS_NO_VAULT,
            ),
            (
                Node {
                    readers: Some(MEMBER_RUN_READS_NO_TEAM_SECRET),
                    ..node()
                },
                MEMBER_RUN_READS_NO_TEAM_SECRET,
            ),
            (
                Node {
                    environment: Some(InEnvironment(Err("not entered"))),
                    ..node()
                },
                "not entered",
            ),
            (
                Node {
                    environment: Some(InEnvironment(Ok(None))),
                    ..node()
                },
                "read only in the environment production",
            ),
        ] {
            assert_eq!(read(&team, refusing).await.unwrap_err(), sentence);
        }
        for refusing in [
            Node {
                declared: "{{input.password}}",
                ..node()
            },
            Node {
                networks: Arc::new(OpenNetwork(&[])),
                ..node()
            },
            Node {
                networks: Arc::new(OpenNetwork(as_the_steps)),
                ..node()
            },
        ] {
            let refused = read(&team, refusing).await.unwrap_err();
            assert!(
                refused.contains("variable POSTGRES_PASSWORD of service BUILD.postgres"),
                "{refused}"
            );
        }
        let shared = read(&TenantId::consumer(), node()).await.unwrap_err();
        assert!(shared.contains("only a workspace's own run"), "{shared}");
    }

    /// A run network that refused its step one host.
    struct RefusingNetwork;

    #[async_trait]
    impl StepNetworks for RefusingNetwork {
        async fn place_step(
            &self,
            _run: uuid::Uuid,
            _tenant_id: &crate::domain::tenant::TenantId,
            _state: &StateName,
            _declared: &crate::domain::network_policy::NetworkPolicy,
        ) -> Result<crate::domain::runtime::RunEndpoint, String> {
            Ok(endpoint())
        }

        async fn release_step(
            &self,
            _run: uuid::Uuid,
            _endpoint: &crate::domain::runtime::RunEndpoint,
        ) {
        }

        async fn step_summary(
            &self,
            _run: uuid::Uuid,
            _endpoint: &crate::domain::runtime::RunEndpoint,
        ) -> crate::domain::network_event::NetworkSummary {
            let mut summary = crate::domain::network_event::NetworkSummary::default();
            summary.allow();
            summary.deny(Some("registry.example.org"), Some(443));
            summary
        }
    }

    /// AEGIS ADR-169 D11: a step's output carries what the network layer
    /// carried and refused its container, whether the step failed or not; a
    /// step that passed keeps what it printed.
    #[tokio::test]
    async fn a_steps_output_carries_what_the_network_layer_carried_and_refused() {
        let passing = Arc::new(StubContainerStepRunner::with_step_outcomes([(
            "build".to_string(),
            vec![StubOutcome::Success(ok_result(0))],
        )]));
        let refused = RunContainerStepUseCase::new(passing);
        refused.set_step_networks(Arc::new(RefusingNetwork));
        let output = refused.run(make_input("build")).await.unwrap();
        assert_eq!(output.exit_code, 0);
        assert!(!output.stderr.contains("[aegis]"), "{}", output.stderr);
        assert_eq!(output.network.allowed, 1);
        assert_eq!(output.network.denied, ["registry.example.org:443"]);
        assert_eq!(output.network.denied_further, 0);
    }

    /// AEGIS ADR-169 D11: a failing step shows in its own output what the
    /// network layer refused it; a step refused nothing keeps its output.
    #[tokio::test]
    async fn a_failing_steps_output_names_the_host_it_was_refused() {
        let failing = || {
            Arc::new(StubContainerStepRunner::with_step_outcomes([(
                "build".to_string(),
                vec![StubOutcome::Success(ContainerStepResult {
                    stderr: "install failed".to_string(),
                    ..ok_result(1)
                })],
            )]))
        };
        let refused = RunContainerStepUseCase::new(failing());
        refused.set_step_networks(Arc::new(RefusingNetwork));
        let output = refused.run(make_input("build")).await.unwrap();
        assert_eq!(output.exit_code, 1);
        assert_eq!(
            output.stderr,
            "install failed\n[aegis] The network layer refused this container: \
             registry.example.org:443.\n"
        );

        let output = placed(failing()).run(make_input("build")).await.unwrap();
        assert_eq!(output.stderr, "install failed");
    }

    /// A run network whose run has a CA.
    struct TerminatingNetwork;

    #[async_trait]
    impl StepNetworks for TerminatingNetwork {
        async fn place_step(
            &self,
            _run: uuid::Uuid,
            _tenant_id: &crate::domain::tenant::TenantId,
            _state: &StateName,
            _declared: &crate::domain::network_policy::NetworkPolicy,
        ) -> Result<crate::domain::runtime::RunEndpoint, String> {
            Ok(endpoint())
        }

        async fn release_step(
            &self,
            _run: uuid::Uuid,
            _endpoint: &crate::domain::runtime::RunEndpoint,
        ) {
        }

        async fn run_ca(
            &self,
            _run: uuid::Uuid,
            _endpoint: &crate::domain::runtime::RunEndpoint,
        ) -> Option<String> {
            Some("RUN-CA".to_string())
        }
    }

    /// AEGIS ADR-169 D3, ADR-172 D3: a step whose policy terminates TLS is
    /// given the run's CA in a file its trust variables name, and the secret
    /// the network layer injects is in neither its environment nor its files.
    #[tokio::test]
    async fn only_a_step_with_a_terminate_rule_trusts_the_runs_ca() {
        use crate::domain::runtime::{RUN_TRUST_ENV, RUN_TRUST_FILE};
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
            "harness".to_string(),
            vec![
                StubOutcome::Success(ok_result(0)),
                StubOutcome::Success(ok_result(0)),
            ],
        )]));
        let use_case = RunContainerStepUseCase::new(runner.clone());
        use_case.set_step_networks(Arc::new(TerminatingNetwork));
        let terminating = || -> crate::domain::network_policy::NetworkPolicy {
            serde_yaml::from_str(
                "egress:\n  - host: api.model.example\n    ports: [443]\n    protocol: http\n    tls: terminate\n    inject: {header: x-api-key, secret: \"((secret.model/api#key))\"}\n",
            )
            .unwrap()
        };
        let mut input = make_input("harness");
        input.network = terminating();
        input
            .env
            .insert("CURL_CA_BUNDLE".into(), "/own/bundle.pem".into());
        use_case.run(input).await.unwrap();
        use_case.run(make_input("harness")).await.unwrap();

        let recorded = runner.recorded_configs();
        assert_eq!(recorded[0].files.len(), 1);
        assert_eq!(recorded[0].files[0].path, RUN_TRUST_FILE);
        assert_eq!(recorded[0].files[0].content, b"RUN-CA");
        assert_eq!(recorded[0].files[0].mode, 0o444);
        for key in RUN_TRUST_ENV {
            let expected = if key == "CURL_CA_BUNDLE" {
                "/own/bundle.pem"
            } else {
                RUN_TRUST_FILE
            };
            assert_eq!(
                recorded[0].env.get(key).map(String::as_str),
                Some(expected),
                "{key}"
            );
            assert_eq!(recorded[1].env.get(key), None, "{key}");
        }
        assert!(!format!("{:?}", recorded[0].env).contains("secret"));
        assert!(recorded[1].files.is_empty());

        // The CA cannot be put in a read-only root, and a network with no CA
        // cannot serve the rule: both are refused before any container.
        let mut read_only = make_input("harness");
        read_only.network = terminating();
        read_only.read_only_root_filesystem = true;
        let refused = use_case.run(read_only).await.err().unwrap().to_string();
        assert!(refused.contains("read-only root filesystem"), "{refused}");
        let mut no_ca = make_input("harness");
        no_ca.network = terminating();
        let refused = placed(runner.clone())
            .run(no_ca)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(refused.contains("api.model.example"), "{refused}");
        assert_eq!(runner.recorded_configs().len(), 2);
    }

    /// AEGIS ADR-172 D3: what the network layer injects is read as the step's
    /// own `((secret.…))` is: from the run's workspace, never for a proposed
    /// run, and never from the read cache.
    #[tokio::test]
    async fn an_injected_secret_is_read_under_the_steps_own_rules() {
        use crate::domain::secrets::{AccessContext, SensitiveString};
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        let team =
            crate::domain::tenant::TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let store = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(8)),
        ));
        let reference = SecretRef::parse("model/api#key").unwrap();
        let at = reference.location(&team);
        store
            .write_secret(
                &at.effective_mount(),
                at.path(),
                HashMap::from([("key".to_string(), SensitiveString::new("sk-model"))]),
                &AccessContext::system("test"),
            )
            .await
            .unwrap();
        let runner = || Arc::new(StubContainerStepRunner::default());
        assert!(placed(runner()).run_secrets().is_none());
        assert!(placed(runner()).edge_step_secrets().is_none());

        let use_case = placed(runner()).with_secrets(store.clone(), Arc::new(Proposed(false)));
        use_case.set_secret_readers(Arc::new(Readers(None)));
        let secrets = use_case.run_secrets().unwrap();
        let read = secrets
            .read(&team, uuid::Uuid::nil(), &reference)
            .await
            .unwrap();
        assert_eq!(read.expose(), "sk-model");
        // zaru ITEM-818: an edge step's env is read by the same rules.
        let for_an_edge = use_case.edge_step_secrets().unwrap();
        let read = for_an_edge
            .read(&team, uuid::Uuid::nil(), &reference)
            .await
            .unwrap();
        assert_eq!(read.expose(), "sk-model");
        let absent = SecretRef::parse("model/api#other").unwrap();
        let refused = secrets
            .read(&team, uuid::Uuid::nil(), &absent)
            .await
            .err()
            .unwrap();
        assert!(refused.contains("model/api#other"), "{refused}");
        let system = crate::domain::tenant::TenantId::system();
        assert!(secrets
            .read(&system, uuid::Uuid::nil(), &reference)
            .await
            .is_err());

        let proposed = placed(runner()).with_secrets(store, Arc::new(Proposed(true)));
        proposed.set_secret_readers(Arc::new(Readers(None)));
        assert_eq!(
            proposed
                .edge_step_secrets()
                .unwrap()
                .read(&team, uuid::Uuid::nil(), &reference)
                .await
                .err()
                .unwrap(),
            crate::domain::proposed_run::PROPOSED_RUN_READS_NO_VAULT
        );
        assert_eq!(
            proposed
                .run_secrets()
                .unwrap()
                .read(&team, uuid::Uuid::nil(), &reference)
                .await
                .err()
                .unwrap(),
            crate::domain::proposed_run::PROPOSED_RUN_READS_NO_VAULT
        );
    }

    /// zaru ITEM-1682: a step reaches its own loopback and its state's
    /// services directly, so a client that reads the proxy environment
    /// sends neither to the network layer's proxy, which carries neither
    /// (AEGIS ADR-169 D6, D9). A state's own NO_PROXY is kept.
    #[tokio::test]
    async fn a_steps_no_proxy_names_its_loopback_and_its_states_services() {
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
            "test".to_string(),
            vec![
                StubOutcome::Success(ok_result(0)),
                StubOutcome::Success(ok_result(0)),
            ],
        )]));
        let use_case = RunContainerStepUseCase::new(runner.clone());
        let network = crate::domain::network_policy::NetworkPolicy {
            egress: Vec::new(),
            peers: [("postgres", 5432), ("keycloak", 8080)]
                .into_iter()
                .map(|(service, port)| crate::domain::network_policy::PeerRule {
                    service: service.to_string(),
                    ports: vec![port],
                })
                .collect(),
        };
        let mut input = make_input("test");
        input.network = network.clone();
        use_case.execute(input, endpoint()).await.unwrap();
        let mut own = make_input("test");
        own.network = network;
        own.env.insert("NO_PROXY".into(), "internal.example".into());
        use_case.execute(own, endpoint()).await.unwrap();

        let recorded = runner.recorded_configs();
        for key in ["NO_PROXY", "no_proxy"] {
            assert_eq!(
                recorded[0].env.get(key).map(String::as_str),
                Some("localhost,127.0.0.1,::1,postgres,keycloak"),
                "{key} of a step whose state runs postgres and keycloak"
            );
        }
        assert_eq!(
            recorded[1].env.get("NO_PROXY").map(String::as_str),
            Some("internal.example"),
            "a state's own NO_PROXY"
        );
    }

    /// Whether a run is proposed, as the test says.
    struct Proposed(bool);

    #[async_trait::async_trait]
    impl crate::domain::proposed_run::ProposedRuns for Proposed {
        async fn vault_refusal(
            &self,
            _tenant: &crate::domain::tenant::TenantId,
            _run: uuid::Uuid,
        ) -> anyhow::Result<Option<&'static str>> {
            if self.0 {
                return Ok(Some(
                    crate::domain::proposed_run::PROPOSED_RUN_READS_NO_VAULT,
                ));
            }
            Ok(None)
        }
    }

    /// Carbon Forge ADR-0217 D2.4: a proposed run reads no vault. Its step
    /// naming a `((secret.…))`, as a template may render one at run time,
    /// is refused before any value is read, and no container runs.
    #[tokio::test]
    async fn a_proposed_runs_step_reads_no_secret() {
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        let team =
            crate::domain::tenant::TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let store = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(8)),
        ));
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
            "deploy".to_string(),
            vec![StubOutcome::Success(ok_result(0))],
        )]));
        let uc = placed(runner.clone()).with_secrets(store, Arc::new(Proposed(true)));
        let mut input = make_input("deploy");
        input.tenant_id = team;
        input
            .env
            .insert("T".into(), "((secret.cloudflare/zaru#api_token))".into());
        let refused = uc.run(input).await;
        assert!(
            matches!(
                &refused,
                Err(RunContainerStepError::Refused(sentence))
                    if sentence.as_str() == crate::domain::proposed_run::PROPOSED_RUN_READS_NO_VAULT
            ),
            "a proposed run's step was not refused for naming a secret"
        );
        assert!(runner.recorded_configs().is_empty());
    }

    const SHADOW_RUN_WORKFLOW: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: carbon-scm-site-ci
  version: "1.0.0"
spec:
  initial_state: DRIFT
  states:
    DRIFT:
      kind: ContainerRun
      name: drift
      image: "alpine:3.20"
      command: ["true"]
      transitions: []
"#;

    /// A state's environment, as the test says: the one it entered, or why
    /// it is refused; and the one secret path that is scoped to it.
    struct InEnvironment(Result<Option<&'static str>, &'static str>);

    #[async_trait]
    impl crate::application::deploy_environment_service::StateEnvironments for InEnvironment {
        async fn admitted(
            &self,
            _tenant: &crate::domain::tenant::TenantId,
            _run: uuid::Uuid,
            _state: &str,
        ) -> Result<Option<String>, String> {
            self.0
                .map(|name| name.map(str::to_string))
                .map_err(str::to_string)
        }

        async fn check_scopes(
            &self,
            _tenant: &crate::domain::tenant::TenantId,
            entered: Option<&str>,
            paths: &[String],
        ) -> Result<(), String> {
            if entered.is_none() && paths.iter().any(|path| path == "cloudflare/zaru") {
                return Err("read only in the environment production".to_string());
            }
            Ok(())
        }

        async fn check_run_scope(
            &self,
            _tenant: &crate::domain::tenant::TenantId,
            _run: uuid::Uuid,
            _path: &str,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    /// Carbon Forge ADR-0217 D3.9: a step outside an environment does not
    /// have its scoped secret injected into its requests either (AEGIS
    /// ADR-172 D3); no container runs.
    #[tokio::test]
    async fn a_step_outside_an_environment_has_no_scoped_secret_injected() {
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
            "deploy".to_string(),
            vec![StubOutcome::Success(ok_result(0))],
        )]));
        let uc = placed(runner.clone());
        uc.set_state_environments(Arc::new(InEnvironment(Ok(None))));
        let mut input = make_input("deploy");
        input.network = serde_json::from_value(serde_json::json!({
            "egress": [{
                "host": "api.cloudflare.com",
                "ports": [443],
                "protocol": "http",
                "tls": "terminate",
                "inject": {
                    "header": "Authorization",
                    "secret": "Bearer ((secret.cloudflare/zaru#api_token))",
                },
            }],
        }))
        .expect("the policy reads");
        let refused = uc.run(input).await;
        assert!(
            matches!(
                &refused,
                Err(RunContainerStepError::Refused(sentence))
                    if sentence.as_str() == "read only in the environment production"
            ),
            "the step was not refused for its injected secret"
        );
        assert!(runner.recorded_configs().is_empty());
    }

    /// Carbon Forge ADR-0217 D3.9: a step whose run has not entered its
    /// state's environment is refused before its secrets, naming one or not,
    /// and so is a step outside it that reads its scoped secret; no
    /// container runs.
    #[tokio::test]
    async fn a_step_outside_its_environment_runs_nothing_and_reads_no_secret() {
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        let team =
            crate::domain::tenant::TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        for (environment, names_a_secret, expected) in [
            (Err("not entered"), false, "not entered"),
            (Err("not entered"), true, "not entered"),
            (Ok(None), true, "read only in the environment production"),
        ] {
            let store = Arc::new(SecretsManager::from_store(
                Arc::new(TestSecretStore::new()),
                Arc::new(crate::infrastructure::event_bus::EventBus::new(8)),
            ));
            let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
                "deploy".to_string(),
                vec![StubOutcome::Success(ok_result(0))],
            )]));
            let uc = placed(runner.clone()).with_secrets(store, Arc::new(Proposed(false)));
            uc.set_secret_readers(Arc::new(Readers(None)));
            uc.set_state_environments(Arc::new(InEnvironment(environment)));
            uc.set_step_manifests(declares(&[("T", "((secret.cloudflare/zaru#api_token))")]));
            let mut input = make_input("deploy");
            input.tenant_id = team.clone();
            if names_a_secret {
                input
                    .env
                    .insert("T".into(), "((secret.cloudflare/zaru#api_token))".into());
            }
            let refused = uc.run(input).await;
            assert!(
                matches!(
                    &refused,
                    Err(RunContainerStepError::Refused(sentence)) if sentence.as_str() == expected
                ),
                "the step was not refused with {expected:?}"
            );
            assert!(runner.recorded_configs().is_empty());
        }
    }

    /// aegis-architecture ITEM-584: what the manifest names is asked before
    /// what an environment holds, so a reference it does not name is refused
    /// in the same words whatever its path is scoped to.
    #[tokio::test]
    async fn a_reference_the_manifest_does_not_name_is_refused_before_its_scope() {
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        let team =
            crate::domain::tenant::TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let mut said = Vec::new();
        for path in ["cloudflare/zaru", "cloudflare/other"] {
            let store = Arc::new(SecretsManager::from_store(
                Arc::new(TestSecretStore::new()),
                Arc::new(crate::infrastructure::event_bus::EventBus::new(8)),
            ));
            let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
                "deploy".to_string(),
                vec![StubOutcome::Success(ok_result(0))],
            )]));
            let uc = placed(runner.clone()).with_secrets(store, Arc::new(Proposed(false)));
            uc.set_secret_readers(Arc::new(Readers(None)));
            uc.set_state_environments(Arc::new(InEnvironment(Ok(None))));
            uc.set_step_manifests(declares(&[("T", "{{input.t}}")]));
            let mut input = make_input("deploy");
            input.tenant_id = team.clone();
            input
                .env
                .insert("T".into(), format!("((secret.{path}#api_token))"));
            match uc.run(input).await {
                Err(RunContainerStepError::Refused(sentence)) => said.push(sentence),
                _ => panic!("{path} is not refused"),
            }
            assert!(runner.recorded_configs().is_empty(), "no container runs");
        }
        assert!(said[0].contains("manifest"), "{}", said[0]);
        assert_eq!(said[0], said[1]);
    }

    /// Carbon Forge ADR-0229 D1.3: a shadow run, an automatic run of a tree
    /// that has not cut over, is held to a proposed run's restrictions
    /// (ADR-0217 D2.4), so its step naming a `((secret.…))` is refused before
    /// any value is read and no container runs. A run whose token says it may
    /// have its deploy environment reads its secret.
    #[tokio::test]
    async fn a_shadow_runs_step_reads_no_secret() {
        use crate::domain::secrets::{AccessContext, SensitiveString};
        use crate::domain::workflow::WorkflowExecution;
        use crate::domain::workload_identity_exchange::{MachineTokenBinding, WorkloadInitiator};
        use crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository;
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        use crate::infrastructure::workflow_parser::WorkflowParser;
        let team =
            crate::domain::tenant::TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let store = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(8)),
        ));
        let at =
            crate::domain::workspace_secrets::SecretRef::parse("carbon-scm-site/carbon#read_token")
                .unwrap()
                .location(&team);
        store
            .write_secret(
                &at.effective_mount(),
                at.path(),
                HashMap::from([(
                    "read_token".to_string(),
                    SensitiveString::new("carbon-R34D-value"),
                )]),
                &AccessContext::system("test"),
            )
            .await
            .unwrap();
        let executions = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let workflow = WorkflowParser::parse_yaml(SHADOW_RUN_WORKFLOW).unwrap();
        for (migration_state, deploy_environment) in [("shadowing", false), ("cut_over", true)] {
            let run = uuid::Uuid::new_v4();
            let mut execution = WorkflowExecution::new(
                &workflow,
                ExecutionId(run),
                serde_json::json!({
                    "carbon_pipeline": { "run_id": "r-1", "event": "lane.landed", "lane": null }
                }),
                "zaru-pro".to_string(),
            );
            execution.tenant_id = team.clone();
            execution.workload_initiator = Some(WorkloadInitiator {
                binding: MachineTokenBinding {
                    id: uuid::Uuid::new_v4(),
                    revision: 1,
                },
                issuer: uuid::Uuid::new_v4(),
                src: serde_json::json!({
                    "iss": "https://carbonforge.dev",
                    "sub": "carbon-forge:instance:i:workspace:w:tree:t:pipeline:carbon-scm-site-ci",
                    "run_event": "lane.landed",
                    "run_on": "trunk",
                    "migration_state": migration_state,
                    "deploy_environment": deploy_environment,
                }),
            });
            executions.save_for_tenant(&team, &execution).await.unwrap();
            let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
                "drift".to_string(),
                vec![StubOutcome::Success(ok_result(0))],
            )]));
            let uc = placed(runner.clone()).with_secrets(
                store.clone(),
                Arc::new(RecordedProposedRuns::new(executions.clone())),
            );
            // A workload's run reads the team's secrets (ITEM-40): only a
            // team manager binds a workload.
            uc.set_secret_readers(Arc::new(RecordedSecretReaders::new(
                executions.clone(),
                Arc::new(Admins(Vec::new())),
            )));
            uc.set_step_manifests(declares(&[(
                "CARBON_TOKEN",
                "((secret.carbon-scm-site/carbon#read_token))",
            )]));
            let mut input = make_input("drift");
            input.tenant_id = team.clone();
            input.workflow_execution_id = Some(run);
            input.env.insert(
                "CARBON_TOKEN".into(),
                "((secret.carbon-scm-site/carbon#read_token))".into(),
            );
            let out = uc.run(input).await;
            if deploy_environment {
                assert!(out.is_ok(), "a cut-over run's step was not run");
                assert_eq!(
                    runner.recorded_configs()[0].env["CARBON_TOKEN"],
                    "carbon-R34D-value"
                );
            } else {
                assert!(
                    matches!(
                        &out,
                        Err(RunContainerStepError::Refused(sentence))
                            if sentence.contains("shadow run reads no vault")
                    ),
                    "a shadow run's step was not refused for naming a secret"
                );
                assert!(runner.recorded_configs().is_empty());
            }
        }
    }

    /// The team whose runs the lane code tests start, its store holding
    /// `ci/registry#token`, and a run of it for each set of its token's
    /// claims and its `carbon_pipeline`.
    struct TeamRuns {
        team: crate::domain::tenant::TenantId,
        store: Arc<crate::infrastructure::secrets_manager::SecretsManager>,
        executions: Arc<crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository>,
    }

    impl TeamRuns {
        async fn new() -> Self {
            use crate::domain::secrets::{AccessContext, SensitiveString};
            use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
            let team =
                crate::domain::tenant::TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d")
                    .unwrap();
            let store = Arc::new(SecretsManager::from_store(
                Arc::new(TestSecretStore::new()),
                Arc::new(crate::infrastructure::event_bus::EventBus::new(8)),
            ));
            let at = SecretRef::parse("ci/registry#token")
                .unwrap()
                .location(&team);
            store
                .write_secret(
                    &at.effective_mount(),
                    at.path(),
                    HashMap::from([("token".to_string(), SensitiveString::new("t0k3n-value"))]),
                    &AccessContext::system("test"),
                )
                .await
                .unwrap();
            Self {
                team,
                store,
                executions: Arc::new(
                    crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new(),
                ),
            }
        }

        async fn run(&self, claims: serde_json::Value, pipeline: serde_json::Value) -> uuid::Uuid {
            let input = serde_json::json!({ "carbon_pipeline": pipeline });
            self.run_with(claims, input).await
        }

        async fn run_with(
            &self,
            claims: serde_json::Value,
            input: serde_json::Value,
        ) -> uuid::Uuid {
            use crate::domain::workload_identity_exchange::{
                MachineTokenBinding, WorkloadInitiator,
            };
            use crate::infrastructure::workflow_parser::WorkflowParser;
            let mut src = serde_json::json!({
                "iss": "https://carbonforge.dev",
                "sub": "carbon-forge:instance:i:workspace:w:tree:t:pipeline:ci",
                "deploy_environment": true,
            });
            for (name, value) in claims.as_object().expect("claims") {
                src[name.as_str()] = value.clone();
            }
            let workflow = WorkflowParser::parse_yaml(SHADOW_RUN_WORKFLOW).unwrap();
            let run = uuid::Uuid::new_v4();
            let mut execution = crate::domain::workflow::WorkflowExecution::new(
                &workflow,
                ExecutionId(run),
                input,
                "zaru-pro".to_string(),
            );
            execution.tenant_id = self.team.clone();
            execution.workload_initiator = Some(WorkloadInitiator {
                binding: MachineTokenBinding {
                    id: uuid::Uuid::new_v4(),
                    revision: 1,
                },
                issuer: uuid::Uuid::new_v4(),
                src,
            });
            self.executions
                .save_for_tenant(&self.team, &execution)
                .await
                .unwrap();
            run
        }

        fn use_case(&self, runner: Arc<StubContainerStepRunner>) -> RunContainerStepUseCase {
            // Its run has a CA, so an injected secret is refused by the rule
            // alone.
            let uc = RunContainerStepUseCase::new(runner);
            uc.set_step_networks(Arc::new(TerminatingNetwork));
            let uc = uc.with_secrets(
                self.store.clone(),
                Arc::new(RecordedProposedRuns::new(self.executions.clone())),
            );
            uc.set_secret_readers(Arc::new(RecordedSecretReaders::new(
                self.executions.clone(),
                Arc::new(Admins(Vec::new())),
            )));
            uc.set_step_manifests(declares(&[("TOKEN", "((secret.ci/registry#token))")]));
            uc
        }

        fn input(&self, run: uuid::Uuid) -> RunContainerStepInput {
            let mut input = make_input("ci");
            input.tenant_id = self.team.clone();
            input.workflow_execution_id = Some(run);
            input
        }
    }

    fn one_step() -> Arc<StubContainerStepRunner> {
        Arc::new(StubContainerStepRunner::with_step_outcomes([(
            "ci".to_string(),
            vec![StubOutcome::Success(ok_result(0))],
        )]))
    }

    /// The three ways a step names a secret: in its env, in a header the
    /// network layer injects, and in its image's registry credentials.
    fn naming_a_secret(
        plain: impl Fn() -> RunContainerStepInput,
    ) -> [(&'static str, RunContainerStepInput); 3] {
        let mut env = plain();
        env.env
            .insert("TOKEN".into(), "((secret.ci/registry#token))".into());
        let mut injected = plain();
        injected.network = serde_json::from_value(serde_json::json!({
            "egress": [{
                "host": "registry.example.com",
                "ports": [443],
                "protocol": "http",
                "tls": "terminate",
                "inject": {
                    "header": "Authorization",
                    "secret": "Bearer ((secret.ci/registry#token))",
                },
            }],
        }))
        .expect("the policy reads");
        let mut pulled = plain();
        pulled.registry_credentials = Some("secret:ci/registry".to_string());
        [("env", env), ("injected", injected), ("pull", pulled)]
    }

    /// Carbon Forge ADR-0217, Update of 2026-12-23, part C: a
    /// run that carries a lane's code is given no secret, whoever and
    /// whatever started it and whichever file defines it. It carries lane
    /// code when its token says `run_on: lane`, when its input names a lane,
    /// and when its Carbon pipeline token does not say `run_on`. No value is
    /// read and no container runs; a step that names no secret runs.
    #[tokio::test]
    async fn a_run_that_carries_a_lanes_code_reads_no_secret() {
        use serde_json::json;
        let runs = TeamRuns::new().await;
        for (what, claims, pipeline) in [
            (
                "by hand on a lane",
                json!({ "run_on": "lane", "run_event": "manual" }),
                json!({ "run_id": "r-1", "event": "manual", "lane": "feat/x" }),
            ),
            (
                "an event of a lane",
                json!({ "run_on": "lane", "run_event": "lane.updated" }),
                json!({ "run_id": "r-2", "event": "lane.updated", "lane": "feat/x" }),
            ),
            (
                "only the token says lane",
                json!({ "run_on": "lane", "run_event": "manual" }),
                json!({ "run_id": "r-3", "event": "manual", "lane": null }),
            ),
            (
                "only the input names a lane",
                json!({ "run_on": "trunk", "run_event": "manual" }),
                json!({ "run_id": "r-4", "event": "manual", "lane": "feat/x" }),
            ),
            (
                "a token that does not say",
                json!({ "run_event": "manual" }),
                json!({ "run_id": "r-5", "event": "manual", "lane": null }),
            ),
        ] {
            let run = runs.run(claims, pipeline).await;
            for (how, input) in naming_a_secret(|| runs.input(run)) {
                let runner = one_step();
                let refused = runs.use_case(runner.clone()).run(input).await;
                assert!(
                    matches!(
                        &refused,
                        Err(RunContainerStepError::Refused(sentence))
                            if sentence.contains("carries a lane's code")
                    ),
                    "{what}: a step naming a secret ({how}) was not refused"
                );
                assert!(runner.recorded_configs().is_empty(), "{what}: {how}");
            }
            let read = runs
                .use_case(one_step())
                .run_secrets()
                .unwrap()
                .read(
                    &runs.team,
                    run,
                    &SecretRef::parse("ci/registry#token").unwrap(),
                )
                .await;
            assert!(read.is_err(), "{what}: the network layer read a secret");

            let runner = one_step();
            let plain = runs.use_case(runner.clone()).run(runs.input(run)).await;
            assert!(plain.is_ok(), "{what}: a step naming no secret did not run");
            assert_eq!(runner.recorded_configs().len(), 1, "{what}");
        }
    }

    /// C4 of the same Update: a run also carries lane code when its `trees`
    /// names a lane, and when a run of files that have not landed started it,
    /// whatever its token says. The same workflow on a trunk revision reads
    /// its secret.
    #[tokio::test]
    async fn a_run_on_a_lanes_files_or_started_from_one_reads_no_secret() {
        use serde_json::json;
        let runs = TeamRuns::new().await;
        let trunk = json!({ "run_on": "trunk", "run_event": "manual" });
        let key = crate::domain::execution::STARTED_FROM_INPUT_KEY;
        let on_a_lane = json!([{ "workspace": "w", "path": "app", "lane": "feat/x" }]);
        let landed = json!([{ "workspace": "w", "path": "app", "revision": 7, "lane": null }]);
        for input in [
            json!({ "trees": on_a_lane }),
            json!({ "trees": landed, key: { "as": "lane", "lane": "feat/x" } }),
        ] {
            let run = runs.run_with(trunk.clone(), input.clone()).await;
            for (how, step) in naming_a_secret(|| runs.input(run)) {
                let runner = one_step();
                let refused = runs.use_case(runner.clone()).run(step).await;
                assert!(
                    matches!(
                        &refused,
                        Err(RunContainerStepError::Refused(sentence))
                            if sentence.contains("Land the lane")
                    ),
                    "{input}: a step naming a secret ({how}) was not refused"
                );
                assert!(runner.recorded_configs().is_empty(), "{input}: {how}");
            }
        }
        let run = runs.run_with(trunk, json!({ "trees": landed })).await;
        for (how, step) in naming_a_secret(|| runs.input(run)) {
            let ran = runs.use_case(one_step()).run(step).await;
            assert!(ran.is_ok(), "on a revision, a step ({how}) did not run");
        }
    }

    /// The other side of the rule: a landing's, a cut's and a by-hand run of
    /// the trunk read their secrets as before.
    #[tokio::test]
    async fn a_run_of_the_trunk_or_of_a_cut_reads_its_secret() {
        use serde_json::json;
        let runs = TeamRuns::new().await;
        for event in ["lane.landed", "cut.taken", "manual"] {
            let run = runs
                .run(
                    json!({ "run_on": "trunk", "run_event": event }),
                    json!({ "run_id": "r-1", "event": event, "lane": null }),
                )
                .await;
            for (how, input) in naming_a_secret(|| runs.input(run)) {
                let runner = one_step();
                let ran = runs.use_case(runner.clone()).run(input).await;
                assert!(
                    ran.is_ok(),
                    "{event}: a step naming a secret ({how}) did not run"
                );
                let config = runner.recorded_configs().remove(0);
                match how {
                    "env" => assert_eq!(config.env["TOKEN"], "t0k3n-value"),
                    "pull" => assert_eq!(
                        config.registry_credentials.as_deref(),
                        Some("secret:ci/registry")
                    ),
                    _ => {}
                }
            }
        }
    }

    /// aegis-architecture ITEM-40, the read half (Jeshua, Q-52; the
    /// coordinator's brief W73c: secret values are read only by runs a
    /// team's owner or an admin started, as ADR-166 reserves reveal to
    /// them): a run a team Member started reads none of the team's secrets,
    /// such as the owner/admin-only db-query URL, and no container runs.
    /// Red first: on trunk the step reads the secret and runs.
    #[tokio::test]
    async fn a_members_run_reads_no_admin_secret() {
        use crate::domain::secrets::{AccessContext, SensitiveString};
        use crate::domain::workflow::WorkflowExecution;
        use crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository;
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        use crate::infrastructure::workflow_parser::WorkflowParser;
        let team =
            crate::domain::tenant::TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let store = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(8)),
        ));
        let at = crate::domain::workspace_secrets::SecretRef::parse("planetscale/pgq-reader#url")
            .unwrap()
            .location(&team);
        store
            .write_secret(
                &at.effective_mount(),
                at.path(),
                HashMap::from([(
                    "url".to_string(),
                    SensitiveString::new("postgres://reader:R34D3R@db.internal/platform"),
                )]),
                &AccessContext::system("test"),
            )
            .await
            .unwrap();
        let executions = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let workflow = WorkflowParser::parse_yaml(SHADOW_RUN_WORKFLOW).unwrap();
        let run = uuid::Uuid::new_v4();
        let mut execution = WorkflowExecution::new(
            &workflow,
            ExecutionId(run),
            serde_json::json!({}),
            "zaru-pro".to_string(),
        );
        execution.tenant_id = team.clone();
        execution.initiating_user_sub = Some("member-1".to_string());
        executions.save_for_tenant(&team, &execution).await.unwrap();
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
            "drift".to_string(),
            vec![StubOutcome::Success(ok_result(0))],
        )]));
        let uc = placed(runner.clone()).with_secrets(
            store,
            Arc::new(RecordedProposedRuns::new(executions.clone())),
        );
        let mut input = make_input("drift");
        input.tenant_id = team;
        input.workflow_execution_id = Some(run);
        input
            .env
            .insert("U".into(), "((secret.planetscale/pgq-reader#url))".into());
        let out = uc.run(input).await;
        assert!(
            matches!(&out, Err(RunContainerStepError::Refused(_))),
            "a team member's run read the team's admin-only secret"
        );
        assert!(
            runner.recorded_configs().is_empty(),
            "a team member's run's step ran with the team's secret"
        );
    }

    /// Whether a run may read a team's secrets, as the test says.
    struct Readers(Option<&'static str>);

    #[async_trait::async_trait]
    impl crate::domain::workspace_secrets::SecretReaders for Readers {
        async fn read_refusal(
            &self,
            _team: &crate::domain::tenant::TenantId,
            _run: uuid::Uuid,
        ) -> anyhow::Result<Option<&'static str>> {
            Ok(self.0)
        }
    }

    /// The team's owners and admins, by subject.
    struct Admins(Vec<&'static str>);

    #[async_trait::async_trait]
    impl crate::domain::workspace_secrets::TeamRoles for Admins {
        async fn is_owner_or_admin(
            &self,
            _team: &crate::domain::tenant::TenantId,
            sub: &str,
        ) -> anyhow::Result<bool> {
            Ok(self.0.contains(&sub))
        }
    }

    /// AEGIS ADR-050 E10: a run that another run starts keeps that run's
    /// workload and has an input of its own. Its pool follows the workload.
    #[tokio::test]
    async fn a_run_started_from_another_has_no_wider_pool() {
        use crate::domain::cache_pool::{CachePool, CachePools};
        use crate::domain::workflow::WorkflowExecution;
        use crate::domain::workload_identity_exchange::{MachineTokenBinding, WorkloadInitiator};
        use crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository;
        use crate::infrastructure::workflow_parser::WorkflowParser;
        let tenant = crate::domain::tenant::TenantId::consumer();
        let executions = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let pools = RecordedCachePools::new(executions.clone());
        let workflow = WorkflowParser::parse_yaml(SHADOW_RUN_WORKFLOW).unwrap();
        let signed = |run_on: &str, run_event: &str| WorkloadInitiator {
            binding: MachineTokenBinding {
                id: uuid::Uuid::new_v4(),
                revision: 1,
            },
            issuer: uuid::Uuid::new_v4(),
            src: serde_json::json!({
                "iss": "https://carbonforge.dev",
                "sub": "carbon-forge:instance:i:workspace:w:tree:t:pipeline:ci",
                "run_on": run_on,
                "run_event": run_event,
                "deploy_environment": true,
            }),
        };
        let input =
            |pipeline: serde_json::Value| serde_json::json!({ "carbon_pipeline": pipeline });
        let trunk = input(serde_json::json!({ "tree": "repos/app", "event": "lane.landed" }));
        let cut = input(serde_json::json!({ "tree": "repos/app", "cut": "v1" }));
        let prepared = input(serde_json::json!({ "tree": "repos/app", "event": "cut.prepared" }));
        let lane = input(serde_json::json!({ "tree": "repos/app", "lane": "feat/x" }));
        let candidate = signed("trunk", "cut.prepared");
        let candidates = CachePool::of_run(&prepared, Some(&candidate));

        for (first, first_input, started_inputs) in [
            (
                signed("lane", "lane.updated"),
                &lane,
                vec![&trunk, &cut, &prepared],
            ),
            (candidate, &prepared, vec![&trunk, &cut]),
        ] {
            let mut found = Vec::new();
            for input in std::iter::once(first_input).chain(started_inputs) {
                let run = uuid::Uuid::new_v4();
                let mut execution = WorkflowExecution::new(
                    &workflow,
                    ExecutionId(run),
                    input.clone(),
                    "zaru-pro".to_string(),
                );
                execution.tenant_id = tenant.clone();
                execution.workload_initiator = Some(first.clone());
                executions
                    .save_for_tenant(&tenant, &execution)
                    .await
                    .unwrap();
                let of_run = pools.pool_of(&tenant, run).await.unwrap();
                found.push(of_run.own().clone());
            }
            assert!(!found[0].is_trusted());
            for pool in &found[1..] {
                assert!(!pool.is_trusted(), "{pool:?}");
                assert_ne!(pool, &candidates);
            }
        }
    }

    /// A run whose record says a workload started it, and not which, reads
    /// no vault and has a cache pool apart from every other run's.
    #[tokio::test]
    async fn a_run_whose_workload_is_not_recorded_reads_no_vault_and_shares_no_pool() {
        use crate::domain::cache_pool::{CachePool, CachePools};
        use crate::domain::proposed_run::{ProposedRuns, UNRECORDED_WORKLOAD_READS_NO_VAULT};
        use crate::domain::workflow::WorkflowExecution;
        use crate::domain::workload_identity_exchange::{MachineTokenBinding, WorkloadInitiator};
        use crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository;
        use crate::infrastructure::workflow_parser::WorkflowParser;
        let tenant = crate::domain::tenant::TenantId::consumer();
        let executions = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let workflow = WorkflowParser::parse_yaml(SHADOW_RUN_WORKFLOW).unwrap();
        let workload = WorkloadInitiator {
            binding: MachineTokenBinding {
                id: uuid::Uuid::new_v4(),
                revision: 1,
            },
            issuer: uuid::Uuid::new_v4(),
            src: serde_json::json!({}),
        };
        let identity = workload.identity(&workload.subject(&tenant), &tenant);
        let run = uuid::Uuid::new_v4();
        let mut execution = WorkflowExecution::new(
            &workflow,
            ExecutionId(run),
            serde_json::json!({}),
            "zaru-pro".to_string(),
        );
        execution.tenant_id = tenant.clone();
        execution.initiating_user_sub = Some(identity.sub);
        execution.initiating_identity_kind = Some(identity.identity_kind);
        executions
            .save_for_tenant(&tenant, &execution)
            .await
            .unwrap();

        let refusal = RecordedProposedRuns::new(executions.clone())
            .vault_refusal(&tenant, run)
            .await
            .unwrap();
        assert_eq!(refusal, Some(UNRECORDED_WORKLOAD_READS_NO_VAULT));
        let pool = RecordedCachePools::new(executions)
            .pool_of(&tenant, run)
            .await
            .unwrap();
        assert!(!pool.own().is_trusted());
        assert_ne!(pool.own(), &CachePool::of_run(&execution.input, None));
        assert_eq!(pool.read_from(), vec![pool.own().clone()]);
    }

    /// aegis-architecture ITEM-40 (Q-52): which runs read a team's secret.
    /// An admin's run does; a Member's run, a run nobody started and a run
    /// whose record is missing do not, each with its sentence; a workload's
    /// run does (only a team manager binds one).
    #[tokio::test]
    async fn only_a_run_a_teams_owner_or_admin_started_reads_its_secrets() {
        use crate::domain::workflow::WorkflowExecution;
        use crate::domain::workspace_secrets::{
            SecretReaders, MEMBER_RUN_READS_NO_TEAM_SECRET, UNOWNED_RUN_READS_NO_TEAM_SECRET,
        };
        use crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository;
        use crate::infrastructure::workflow_parser::WorkflowParser;
        let team =
            crate::domain::tenant::TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let executions = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let workflow = WorkflowParser::parse_yaml(SHADOW_RUN_WORKFLOW).unwrap();
        let readers =
            RecordedSecretReaders::new(executions.clone(), Arc::new(Admins(vec!["admin-1"])));
        for (starter, expected) in [
            (Some("admin-1"), None),
            (Some("member-1"), Some(MEMBER_RUN_READS_NO_TEAM_SECRET)),
            (None, Some(UNOWNED_RUN_READS_NO_TEAM_SECRET)),
        ] {
            let run = uuid::Uuid::new_v4();
            let mut execution = WorkflowExecution::new(
                &workflow,
                ExecutionId(run),
                serde_json::json!({}),
                "zaru-pro".to_string(),
            );
            execution.tenant_id = team.clone();
            execution.initiating_user_sub = starter.map(str::to_string);
            executions.save_for_tenant(&team, &execution).await.unwrap();
            assert_eq!(
                readers.read_refusal(&team, run).await.unwrap(),
                expected,
                "a run started by {starter:?}"
            );
        }
        assert!(
            readers
                .read_refusal(&team, uuid::Uuid::new_v4())
                .await
                .is_err(),
            "a run with no record is not taken for one that may read"
        );
    }

    /// aegis-architecture ITEM-40: a Member's run is refused with its
    /// sentence before any value is read, and a node that cannot read who
    /// started a run reads no team secret at all.
    #[tokio::test]
    async fn a_team_secret_is_refused_with_its_sentence_and_fails_closed() {
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        let team =
            crate::domain::tenant::TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let store = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(8)),
        ));
        for readers in [
            Some(crate::domain::workspace_secrets::MEMBER_RUN_READS_NO_TEAM_SECRET),
            None,
        ] {
            let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
                "deploy".to_string(),
                vec![StubOutcome::Success(ok_result(0))],
            )]));
            let uc = placed(runner.clone()).with_secrets(store.clone(), Arc::new(Proposed(false)));
            if let Some(refusal) = readers {
                uc.set_secret_readers(Arc::new(Readers(Some(refusal))));
            }
            let mut input = make_input("deploy");
            input.tenant_id = team.clone();
            input
                .env
                .insert("T".into(), "((secret.planetscale/pgq-reader#url))".into());
            let refused = uc.run(input).await;
            match readers {
                Some(refusal) => assert!(
                    matches!(&refused, Err(RunContainerStepError::Refused(s)) if s.as_str() == refusal),
                    "a member's run was not refused with its sentence"
                ),
                None => assert!(
                    matches!(&refused, Err(RunContainerStepError::Refused(s)) if s.contains("cannot read who started")),
                    "a node with no readers read a team secret"
                ),
            }
            assert!(runner.recorded_configs().is_empty());
        }
    }

    /// aegis-architecture ITEM-590: a step's `registry_credentials` are used
    /// under the rule its `((secret.…))` is read by, in a team's run and in a
    /// person's. A step that names none is not asked.
    #[tokio::test]
    async fn a_steps_registry_credentials_are_used_as_its_secrets_are_read() {
        use crate::domain::workspace_secrets::MEMBER_RUN_READS_NO_TEAM_SECRET;
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        const TEAM: &str = "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d";
        const PERSON: &str = "u-d1e2f3a4b5c64d7e8f90a1b2c3d4e5f6";
        const LOGIN: &str = "secret:kv/cicd/ghcr";
        // The tenant, whether the run is proposed, what is read of who
        // started it (None: the node cannot read it), and the refusal.
        for (tenant, proposed, readers, refusal) in [
            (
                TEAM,
                false,
                Some(Some(MEMBER_RUN_READS_NO_TEAM_SECRET)),
                Some(MEMBER_RUN_READS_NO_TEAM_SECRET),
            ),
            (TEAM, false, None, Some("cannot read who started")),
            (TEAM, true, Some(None), Some("reads no vault")),
            (PERSON, true, None, Some("reads no vault")),
            (TEAM, false, Some(None), None),
            (PERSON, false, None, None),
        ] {
            for login in [Some(LOGIN), None] {
                let store = Arc::new(SecretsManager::from_store(
                    Arc::new(TestSecretStore::new()),
                    Arc::new(crate::infrastructure::event_bus::EventBus::new(8)),
                ));
                let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
                    "deploy".to_string(),
                    vec![StubOutcome::Success(ok_result(0))],
                )]));
                let uc = placed(runner.clone()).with_secrets(store, Arc::new(Proposed(proposed)));
                if let Some(read) = readers {
                    uc.set_secret_readers(Arc::new(Readers(read)));
                }
                let mut input = make_input("deploy");
                input.tenant_id = crate::domain::tenant::TenantId::new(tenant).unwrap();
                input.registry_credentials = login.map(str::to_string);
                let ran = uc.run(input).await;
                let what = format!("{tenant}, proposed {proposed}, {readers:?}, {login:?}");
                match refusal.filter(|_| login.is_some()) {
                    Some(refusal) => {
                        assert!(
                            matches!(&ran, Err(RunContainerStepError::Refused(s)) if s.contains(refusal)),
                            "{what}: not refused"
                        );
                        assert!(runner.recorded_configs().is_empty(), "{what}");
                    }
                    None => {
                        assert!(ran.is_ok(), "{what}: did not run");
                        assert_eq!(
                            runner.recorded_configs()[0].registry_credentials.as_deref(),
                            login,
                            "{what}"
                        );
                    }
                }
            }
        }
    }

    /// aegis-architecture ITEM-590: a step's `registry_credentials` under its
    /// workspace's `secrets/` are used in the deploy environments its
    /// `((secret.…))` of the same path is read in (Carbon Forge ADR-0217
    /// D3.9), however the path is written.
    #[tokio::test]
    async fn a_steps_registry_credentials_follow_their_deploy_environment() {
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        const TEAM: &str = "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d";
        const PERSON: &str = "u-d1e2f3a4b5c64d7e8f90a1b2c3d4e5f6";
        const SCOPED: &str = "read only in the environment production";
        let in_full = format!("secret:kv/teams/{TEAM}/secrets/cloudflare/zaru");
        let persons = format!("secret:kv/users/{PERSON}/secrets/cloudflare/zaru");
        let respelled = format!("secret:kv/users/{PERSON}//secrets/cloudflare/zaru");
        // The tenant, what it names, the environment entered, the refusal.
        for (tenant, login, entered, refusal) in [
            (
                TEAM,
                "secret:kv/secrets/cloudflare/zaru",
                None,
                Some(SCOPED),
            ),
            (TEAM, in_full.as_str(), None, Some(SCOPED)),
            (PERSON, persons.as_str(), None, Some(SCOPED)),
            (PERSON, respelled.as_str(), None, Some("none empty")),
            (
                TEAM,
                "secret:kv/secrets/cloudflare/zaru",
                Some("production"),
                None,
            ),
            (PERSON, persons.as_str(), Some("production"), None),
            (TEAM, "secret:kv/secrets/ci/registry", None, None),
            (TEAM, "secret:kv/cloudflare/zaru", None, None),
        ] {
            let store = Arc::new(SecretsManager::from_store(
                Arc::new(TestSecretStore::new()),
                Arc::new(crate::infrastructure::event_bus::EventBus::new(8)),
            ));
            let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
                "deploy".to_string(),
                vec![StubOutcome::Success(ok_result(0))],
            )]));
            let uc = placed(runner.clone()).with_secrets(store, Arc::new(Proposed(false)));
            uc.set_secret_readers(Arc::new(Readers(None)));
            uc.set_state_environments(Arc::new(InEnvironment(Ok(entered))));
            let mut input = make_input("deploy");
            input.tenant_id = crate::domain::tenant::TenantId::new(tenant).unwrap();
            input.registry_credentials = Some(login.to_string());
            let ran = uc.run(input).await;
            match refusal {
                Some(refusal) => {
                    assert!(
                        matches!(&ran, Err(RunContainerStepError::Refused(s)) if s.contains(refusal)),
                        "{login}, in {entered:?}: not refused"
                    );
                    assert!(runner.recorded_configs().is_empty(), "{login}");
                }
                None => assert!(ran.is_ok(), "{login}, in {entered:?}: did not run"),
            }
        }
    }

    /// aegis-architecture ITEM-590: an organisation's run uses its registry
    /// credentials unless it reads no vault. The shared tenant's run uses
    /// none, as it reads no `((secret.…))`; nor does a service of it.
    #[tokio::test]
    async fn the_shared_tenants_run_uses_no_registry_credentials() {
        use crate::application::state_services::RegistryCredentialUse;
        use crate::domain::tenant::TenantId;
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        const LOGIN: &str = "secret:kv/cicd/ghcr";
        const NOT_A_WORKSPACE: &str = "only a workspace's own run";
        let organisation = TenantId::from_realm_slug("acme").unwrap();
        for (tenant, proposed, refusal) in [
            (organisation.clone(), true, Some("reads no vault")),
            (organisation, false, None),
            (TenantId::consumer(), true, Some("reads no vault")),
            (TenantId::consumer(), false, Some(NOT_A_WORKSPACE)),
        ] {
            let store = Arc::new(SecretsManager::from_store(
                Arc::new(TestSecretStore::new()),
                Arc::new(EventBus::new(8)),
            ));
            let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
                "deploy".to_string(),
                vec![StubOutcome::Success(ok_result(0))],
            )]));
            let uc = placed(runner.clone()).with_secrets(store, Arc::new(Proposed(proposed)));
            let what = format!("{tenant}, proposed {proposed}");
            if !proposed {
                let state = StateName::new("BUILD").unwrap();
                let of_a_service = uc.may_use(&tenant, uuid::Uuid::nil(), &state, LOGIN).await;
                match (refusal, of_a_service) {
                    (Some(refusal), Err(said)) => assert!(said.contains(refusal), "{said}"),
                    (None, Ok(())) => {}
                    (_, answer) => panic!("{what}, a service: {answer:?}"),
                }
            }
            let mut input = make_input("deploy");
            input.tenant_id = tenant;
            input.registry_credentials = Some(LOGIN.to_string());
            let ran = uc.run(input).await;
            match refusal {
                Some(refusal) => {
                    assert!(
                        matches!(&ran, Err(RunContainerStepError::Refused(s)) if s.contains(refusal)),
                        "{what}: not refused"
                    );
                    assert!(runner.recorded_configs().is_empty(), "{what}");
                }
                None => assert!(ran.is_ok(), "{what}: did not run"),
            }
        }
    }

    /// aegis-architecture ITEM-590: a team's step from its workflow to the
    /// real runner, on an engine socket nobody answers. A login of the
    /// workspace itself is read where the team keeps it. One under `users/`
    /// is refused, however its path is written, and the secret store is asked
    /// for nothing.
    #[tokio::test]
    async fn a_teams_step_is_pulled_with_a_login_of_the_workspace_alone() {
        use crate::domain::events::SecretEvent;
        use crate::domain::secrets::{AccessContext, SensitiveString};
        use crate::domain::workflow::StateKind;
        use crate::infrastructure::container_step_runner::{
            ContainerStepRunnerConfig, ContainerStepRunnerImpl,
        };
        use crate::infrastructure::image_manager::{
            NodeConfigCredentialResolver, StandardDockerImageManager,
        };
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        use crate::infrastructure::workflow_parser::WorkflowParser;
        const TEAM: &str = "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d";
        let shared = format!("teams/{TEAM}/cicd/ghcr");
        let of_a_person = format!("teams/{TEAM}/users/{TEAM}/sub-1/credentials/c-1");
        let bus = Arc::new(EventBus::new(64));
        let store = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            bus.clone(),
        ));
        for path in [&shared, &of_a_person] {
            store
                .write_secret(
                    "tenant-zaru-consumer/kv",
                    path,
                    HashMap::from([
                        ("username".to_string(), SensitiveString::new("robot")),
                        ("password".to_string(), SensitiveString::new("p4ss-value")),
                    ]),
                    &AccessContext::system("test"),
                )
                .await
                .unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("engine.sock");
        // The listener is dropped at once: its socket file stays and refuses.
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        let docker = bollard::Docker::connect_with_unix(
            socket.to_str().unwrap(),
            5,
            bollard::API_DEFAULT_VERSION,
        )
        .unwrap();
        let runner = Arc::new(ContainerStepRunnerImpl::new(
            docker.clone(),
            Arc::new(StandardDockerImageManager::new(
                docker,
                Arc::new(NodeConfigCredentialResolver::new(vec![])),
            )),
            ContainerStepRunnerConfig {
                network_mode: None,
                fuse_daemon: None,
                fuse_mount_prefix: "/tmp/aegis-fuse-mounts".to_string(),
                fuse_mount_client: None,
            },
            bus.clone(),
            store.clone(),
            Arc::new(NfsVolumeRegistry::new()),
            None,
        ));
        for (login, read) in [
            ("secret:kv/cicd/ghcr".to_string(), Some(shared.clone())),
            (
                format!("secret:kv/users/{TEAM}/sub-1/credentials/c-1"),
                None,
            ),
            (format!("secret:kv/{of_a_person}"), None),
        ] {
            let manifest = SHADOW_RUN_WORKFLOW.replace(
                "      command:",
                &format!("      registry_credentials: \"{login}\"\n      command:"),
            );
            let workflow = WorkflowParser::parse_yaml(&manifest).unwrap();
            let state_name = StateName::new("DRIFT").unwrap();
            let StateKind::ContainerRun {
                name,
                image,
                command,
                registry_credentials,
                ..
            } = &workflow.spec.states[&state_name].kind
            else {
                panic!("DRIFT is not a ContainerRun");
            };
            assert_eq!(registry_credentials.as_ref(), Some(&login));
            let mut input = make_input(name);
            input.tenant_id = crate::domain::tenant::TenantId::new(TEAM).unwrap();
            input.image = image.clone();
            input.image_pull_policy = ImagePullPolicy::Never;
            input.command = command.clone();
            input.registry_credentials = registry_credentials.clone();
            input.state_name = state_name;
            let uc = RunContainerStepUseCase::new(runner.clone())
                .with_secrets(store.clone(), Arc::new(Proposed(false)));
            uc.set_step_networks(Arc::new(OneNetwork));
            uc.set_secret_readers(Arc::new(Readers(None)));

            let mut events = bus.subscribe();
            let Err(failed) = uc.run(input).await else {
                panic!("{login}: a step ran on an engine that does not answer");
            };
            let mut asked = Vec::new();
            while let Ok(event) = events.try_recv() {
                if let DomainEvent::Secrets(event) = event {
                    asked.push(event);
                }
            }
            match read {
                Some(path) => assert!(
                    matches!(
                        asked.as_slice(),
                        [SecretEvent::SecretRetrieved { path: at, .. }] if *at == path
                    ),
                    "{login}: {asked:?}"
                ),
                None => {
                    assert!(asked.is_empty(), "{login}: {asked:?}");
                    let said = failed.to_string();
                    assert!(said.contains("secret of the workspace itself"), "{said}");
                }
            }
        }
    }

    /// A node with no secret store uses no workspace's registry credentials.
    #[tokio::test]
    async fn a_node_with_no_secret_store_uses_no_registry_credentials() {
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
            "deploy".to_string(),
            vec![StubOutcome::Success(ok_result(0))],
        )]));
        let mut input = make_input("deploy");
        input.tenant_id =
            crate::domain::tenant::TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        input.registry_credentials = Some("secret:kv/cicd/ghcr".to_string());
        let ran = placed(runner.clone()).run(input).await;
        assert!(matches!(&ran, Err(RunContainerStepError::Refused(_))));
        assert!(runner.recorded_configs().is_empty());
    }

    fn make_step(name: &str, command: &[&str], shell: bool) -> ContainerRunConfig {
        ContainerRunConfig {
            name: name.to_string(),
            image: "rust:1.88".to_string(),
            command: command.iter().map(|part| part.to_string()).collect(),
            env: HashMap::new(),
            workdir: Some("/workspace".to_string()),
            volumes: Vec::new(),
            resources: None,
            registry_credentials: None,
            shell,
            read_only_root_filesystem: false,
            run_as_user: None,
            network: None,
            cache: None,
            artifacts: None,
        }
    }

    fn ok_result(exit_code: i32) -> ContainerStepResult {
        ContainerStepResult {
            exit_code,
            stdout: "ok".to_string(),
            stderr: String::new(),
            duration_ms: 25,
            collected: Vec::new(),
        }
    }

    /// The run's repositories, one fixed mount of `volume` at `/workspace/app`.
    struct OneRepository(VolumeId);

    #[async_trait]
    impl StepRepositories for OneRepository {
        async fn mounts_of_run(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            _run: uuid::Uuid,
        ) -> Result<Vec<RunMount>, RunRepositoryError> {
            Ok(vec![RunMount {
                label: "app".to_string(),
                mount: crate::domain::volume::VolumeMount::new(
                    self.0,
                    std::path::PathBuf::from("/workspace/app"),
                    crate::domain::volume::AccessMode::ReadWrite,
                    crate::domain::volume::FilerEndpoint::new("http://filer:8888").unwrap(),
                    "/aegis/seaweedfs/volumes/forge/repo".to_string(),
                ),
            }])
        }
    }

    /// A step mounting the run's repository while an agent state of the run
    /// holds it: after the step, the step's own registration is gone and the
    /// agent state's remains.
    #[tokio::test]
    async fn a_step_removes_its_own_registration_and_leaves_the_one_it_found() {
        let registry = NfsVolumeRegistry::new();
        let volume_id = VolumeId(uuid::Uuid::new_v4());
        let agent_state = ExecutionId::new();
        registry.register(VolumeRegistration {
            volume_id,
            execution_id: agent_state,
            workflow_execution_id: None,
            run_repository: None,
            container_uid: 1000,
            container_gid: 1000,
            policy: FsalAccessPolicy::default(),
            mount_point: std::path::PathBuf::from("/workspace/app"),
            remote_path: "/aegis/seaweedfs/volumes/forge/repo".to_string(),
        });
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
            "test".to_string(),
            vec![StubOutcome::Success(ok_result(0))],
        )]));
        let use_case = placed(runner);
        use_case.set_run_repositories(Arc::new(OneRepository(volume_id)), registry.clone());
        let mut input = make_input("test");
        input.workflow_execution_id = Some(uuid::Uuid::new_v4());
        input.volumes = vec![crate::domain::runtime::ContainerVolumeMount {
            name: "repository".to_string(),
            mount_path: "/workspace/app".to_string(),
            read_only: false,
        }];
        let step = input.execution_id;

        use_case
            .run(input)
            .await
            .unwrap_or_else(|e| panic!("the step was not run: {e}"));

        assert!(
            !registry.holds(volume_id, step),
            "the step's own registration of the repository outlived the step"
        );
        assert!(
            registry.holds(volume_id, agent_state),
            "the step's end took the agent state's registration of the repository"
        );
    }

    async fn recv_parallel_aggregated_event(receiver: &mut EventReceiver) -> ContainerRunEvent {
        match receiver.recv().await.unwrap() {
            DomainEvent::ContainerRun(event) => event,
            other => panic!("expected container run event, got {other:?}"),
        }
    }

    /// AEGIS ADR-152, Update `steps-by-size-2026-12-23`: a step larger than
    /// the room its state took starts no container.
    #[tokio::test]
    async fn a_step_starts_only_within_the_room_its_state_took() {
        use crate::application::step_room::tests::{check, rooms};
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
            "check".to_string(),
            vec![StubOutcome::Success(ok_result(0))],
        )]));
        let use_case = RunContainerStepUseCase::new(runner.clone());
        use_case.set_step_networks(Arc::new(OneNetwork));
        let (_, rooms) = rooms(12, 0, 0);
        check(&rooms).await;
        use_case.set_step_rooms(Arc::new(rooms));
        let step = |memory: &str| RunContainerStepInput {
            workflow_execution_id: Some(uuid::Uuid::from_u128(1)),
            state_name: StateName::new("CHECK").unwrap(),
            resources: Some(crate::domain::runtime::ContainerResources {
                cpu: Some(4_000),
                memory: Some(memory.to_string()),
                timeout: None,
            }),
            ..make_input("check")
        };

        let larger = use_case.run(step("9Gi")).await;
        assert!(matches!(larger, Err(RunContainerStepError::Refused(_))));
        assert!(runner.recorded_configs().is_empty());
        assert!(use_case.run(step("8Gi")).await.is_ok());
        assert_eq!(runner.recorded_configs().len(), 1);
    }

    /// AEGIS ADR-152, Update `steps-by-size-2026-12-23`, P2.
    #[tokio::test]
    async fn a_step_that_names_no_size_is_limited_to_one_cpu_and_two_gib() {
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
            "build".to_string(),
            vec![
                StubOutcome::Success(ok_result(0)),
                StubOutcome::Success(ok_result(0)),
            ],
        )]));
        let use_case = RunContainerStepUseCase::new(runner.clone());
        use_case
            .execute(make_input("build"), endpoint())
            .await
            .unwrap();
        let mut sized = make_input("build");
        sized.resources = Some(crate::domain::runtime::ContainerResources {
            cpu: None,
            memory: Some("512Mi".to_string()),
            timeout: Some(Duration::from_secs(60)),
        });
        use_case.execute(sized, endpoint()).await.unwrap();

        let limits: Vec<_> = runner
            .recorded_configs()
            .into_iter()
            .map(|config| config.resources.expect("every step has limits"))
            .collect();
        assert_eq!(limits[0].cpu, Some(1000));
        assert_eq!(limits[0].memory.as_deref(), Some("2Gi"));
        assert_eq!(limits[1].cpu, Some(1000));
        assert_eq!(limits[1].memory.as_deref(), Some("512Mi"));
        assert_eq!(limits[1].timeout, Some(Duration::from_secs(60)));
    }

    #[tokio::test]
    async fn execute_wraps_shell_commands_with_sh_c() {
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
            "build".to_string(),
            vec![StubOutcome::Success(ok_result(0))],
        )]));
        let use_case = RunContainerStepUseCase::new(runner.clone());
        let mut input = make_input("build");
        input.shell = true;
        input.command = vec!["echo".to_string(), "hello world".to_string()];

        let output = use_case.execute(input, endpoint()).await.unwrap();

        assert_eq!(output.exit_code, 0);
        let recorded = runner.recorded_configs();
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0].command,
            vec![
                "sh".to_string(),
                "-c".to_string(),
                "echo hello world".to_string()
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn execute_retries_until_successful_attempt() {
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
            "build".to_string(),
            vec![
                StubOutcome::Error(ContainerStepError::DockerError("first failure".to_string())),
                StubOutcome::Success(ok_result(0)),
            ],
        )]));
        let use_case = Arc::new(RunContainerStepUseCase::new(runner.clone()));
        let mut input = make_input("build");
        input.max_attempts = 2;

        let handle = tokio::spawn({
            let use_case = use_case.clone();
            async move { use_case.execute(input, endpoint()).await }
        });

        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;

        let output = handle.await.unwrap().unwrap();

        assert_eq!(output.attempts, 2);
        assert_eq!(runner.recorded_configs().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn execute_returns_last_error_after_max_attempts() {
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
            "build".to_string(),
            vec![
                StubOutcome::Error(ContainerStepError::DockerError("first".to_string())),
                StubOutcome::Error(ContainerStepError::DockerError("second".to_string())),
                StubOutcome::Error(ContainerStepError::TimeoutExpired { timeout_secs: 30 }),
            ],
        )]));
        let use_case = Arc::new(RunContainerStepUseCase::new(runner.clone()));
        let mut input = make_input("build");
        input.max_attempts = 3;

        let handle = tokio::spawn({
            let use_case = use_case.clone();
            async move { use_case.execute(input, endpoint()).await }
        });

        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;

        let error = match handle.await.unwrap() {
            Ok(output) => panic!(
                "expected retries to fail after max attempts, got exit_code={}",
                output.exit_code
            ),
            Err(error) => error,
        };

        assert!(matches!(
            error,
            ContainerStepError::TimeoutExpired { timeout_secs: 30 }
        ));
        assert_eq!(runner.recorded_configs().len(), 3);
    }

    #[tokio::test]
    async fn parallel_all_succeed_returns_success_and_publishes_aggregate_event() {
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([
            ("lint".to_string(), vec![StubOutcome::Success(ok_result(0))]),
            ("test".to_string(), vec![StubOutcome::Success(ok_result(0))]),
        ]));
        let single_use_case = Arc::new(placed(runner));
        let event_bus = Arc::new(EventBus::new(8));
        let parallel_use_case =
            RunParallelContainerStepsUseCase::new(single_use_case, event_bus.clone());
        let execution_id = ExecutionId::new();
        let state_name = StateName::new("CI").unwrap();
        let mut receiver = event_bus.subscribe();

        let output = parallel_use_case
            .execute(
                execution_id,
                state_name.clone(),
                vec![
                    make_step("lint", &["cargo", "fmt", "--check"], false),
                    make_step("test", &["cargo", "test"], false),
                ],
                ParallelCompletionStrategy::AllSucceed,
                ImagePullPolicy::IfNotPresent,
                ParallelStepsRun {
                    workflow_execution_id: Some(uuid::Uuid::nil()),
                    tenant_id: crate::domain::tenant::TenantId::default(),
                },
            )
            .await
            .unwrap();

        assert_eq!(output.succeeded, 2);
        assert_eq!(output.failed, 0);
        assert_eq!(output.strategy, ParallelCompletionStrategy::AllSucceed);

        let event = recv_parallel_aggregated_event(&mut receiver).await;
        assert!(matches!(
            event,
            ContainerRunEvent::ParallelContainerRunAggregated {
                execution_id: id,
                state_name: ref state,
                total_steps: 2,
                succeeded: 2,
                failed: 0,
                ref strategy,
                ..
            } if id == execution_id && state == state_name.as_str() && strategy == "all_succeed"
        ));
    }

    #[tokio::test]
    async fn parallel_any_succeed_accepts_non_zero_exit_when_one_step_succeeds() {
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([
            ("pass".to_string(), vec![StubOutcome::Success(ok_result(0))]),
            (
                "warn".to_string(),
                vec![StubOutcome::Success(ok_result(17))],
            ),
        ]));
        let single_use_case = Arc::new(placed(runner));
        let parallel_use_case =
            RunParallelContainerStepsUseCase::new(single_use_case, Arc::new(EventBus::new(8)));

        let output = parallel_use_case
            .execute(
                ExecutionId::new(),
                StateName::new("CI").unwrap(),
                vec![
                    make_step("pass", &["cargo", "check"], false),
                    make_step("warn", &["cargo", "clippy"], false),
                ],
                ParallelCompletionStrategy::AnySucceed,
                ImagePullPolicy::IfNotPresent,
                ParallelStepsRun {
                    workflow_execution_id: Some(uuid::Uuid::nil()),
                    tenant_id: crate::domain::tenant::TenantId::default(),
                },
            )
            .await
            .unwrap();

        assert_eq!(output.succeeded, 1);
        assert_eq!(output.failed, 1);
        assert_eq!(output.results.len(), 2);
    }

    #[tokio::test]
    async fn parallel_best_effort_returns_success_even_when_a_step_errors() {
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([
            ("pass".to_string(), vec![StubOutcome::Success(ok_result(0))]),
            (
                "fail".to_string(),
                vec![StubOutcome::Error(ContainerStepError::ResourceExhausted {
                    detail: "oom-killed".to_string(),
                })],
            ),
        ]));
        let single_use_case = Arc::new(placed(runner));
        let parallel_use_case =
            RunParallelContainerStepsUseCase::new(single_use_case, Arc::new(EventBus::new(8)));

        let output = parallel_use_case
            .execute(
                ExecutionId::new(),
                StateName::new("CI").unwrap(),
                vec![
                    make_step("pass", &["cargo", "check"], false),
                    make_step("fail", &["cargo", "test"], false),
                ],
                ParallelCompletionStrategy::BestEffort,
                ImagePullPolicy::IfNotPresent,
                ParallelStepsRun {
                    workflow_execution_id: Some(uuid::Uuid::nil()),
                    tenant_id: crate::domain::tenant::TenantId::default(),
                },
            )
            .await
            .unwrap();

        assert_eq!(output.succeeded, 1);
        assert_eq!(output.failed, 1);
        assert_eq!(output.strategy, ParallelCompletionStrategy::BestEffort);
        assert!(output.results.iter().any(|result| result.outcome.is_err()));
    }

    // AEGIS ADR-087 D5 (ITEM-7): a ParallelContainerRun step's run_as_user
    // and read-only root reach its container, as a ContainerRun state's do.
    #[tokio::test]
    async fn parallel_steps_carry_their_run_as_user_and_read_only_root() {
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([
            (
                "sealed".to_string(),
                vec![StubOutcome::Success(ok_result(0))],
            ),
            ("open".to_string(), vec![StubOutcome::Success(ok_result(0))]),
        ]));
        let single_use_case = Arc::new(placed(runner.clone()));
        let parallel_use_case =
            RunParallelContainerStepsUseCase::new(single_use_case, Arc::new(EventBus::new(8)));
        let sealed: ContainerRunConfig = serde_json::from_value(serde_json::json!({
            "name": "sealed",
            "image": "rust:1.88",
            "command": ["cargo", "run"],
            "workdir": "/workspace",
            "run_as_user": "65534:65534",
            "read_only_root_filesystem": true,
        }))
        .expect("a step carrying the ADR-087 D5 fields deserialises");

        let output = parallel_use_case
            .execute(
                ExecutionId::new(),
                StateName::new("CI").unwrap(),
                vec![sealed, make_step("open", &["cargo", "test"], false)],
                ParallelCompletionStrategy::AllSucceed,
                ImagePullPolicy::IfNotPresent,
                ParallelStepsRun {
                    workflow_execution_id: Some(uuid::Uuid::nil()),
                    tenant_id: crate::domain::tenant::TenantId::default(),
                },
            )
            .await
            .unwrap();
        assert_eq!(output.succeeded, 2);

        let recorded = runner.recorded_configs();
        let config = |name: &str| {
            recorded
                .iter()
                .find(|config| config.name == name)
                .unwrap_or_else(|| panic!("no container config recorded for step '{name}'"))
                .clone()
        };
        assert_eq!(config("sealed").run_as_user.as_deref(), Some("65534:65534"));
        assert!(config("sealed").read_only_root_filesystem);
        assert_eq!(config("open").run_as_user, None);
        assert!(!config("open").read_only_root_filesystem);
    }

    /// The run's volumes: `owned` is the run `run`'s, kept at
    /// `/aegis/volumes/run-out`; no other volume is.
    struct RunVolumes {
        run: uuid::Uuid,
        owned: VolumeId,
    }

    #[async_trait]
    impl StepVolumes for RunVolumes {
        async fn remote_path_of_run_volume(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            run: uuid::Uuid,
            volume: VolumeId,
        ) -> anyhow::Result<Option<String>> {
            let owned = run == self.run && volume == self.owned;
            Ok(owned.then(|| "/aegis/volumes/run-out".to_string()))
        }
    }

    /// A runner that sees, as its step starts, whether the step holds a
    /// registration of each of `volumes` and where that volume lives.
    struct SeesRegistrations {
        registry: NfsVolumeRegistry,
        volumes: Vec<VolumeId>,
        seen: Mutex<Vec<(VolumeId, bool, Option<String>)>>,
    }

    #[async_trait]
    impl ContainerStepRunner for SeesRegistrations {
        async fn run_step(
            &self,
            config: ContainerStepConfig,
        ) -> Result<ContainerStepResult, ContainerStepError> {
            let mut seen = self.seen.lock().unwrap();
            for volume in &self.volumes {
                seen.push((
                    *volume,
                    self.registry.holds(*volume, config.execution_id),
                    self.registry
                        .lookup(*volume)
                        .map(|context| context.remote_path),
                ));
            }
            Ok(ok_result(0))
        }
    }

    /// AEGIS ADR-050 (`spec.storage.shared_volumes`): a step naming a volume
    /// its run owns, by the id the run's worker created it with, holds a
    /// registration of it while it runs and none after; a volume the run
    /// does not own is never registered for the step.
    #[tokio::test]
    async fn a_step_mounts_the_shared_volumes_its_run_owns_and_no_other() {
        let registry = NfsVolumeRegistry::new();
        let run = uuid::Uuid::new_v4();
        let owned = VolumeId(uuid::Uuid::new_v4());
        let other = VolumeId(uuid::Uuid::new_v4());
        let runner = Arc::new(SeesRegistrations {
            registry: registry.clone(),
            volumes: vec![owned, other],
            seen: Mutex::new(Vec::new()),
        });
        let use_case = RunContainerStepUseCase::new(runner.clone());
        use_case.set_step_networks(Arc::new(OneNetwork));
        use_case.set_run_volumes(Arc::new(RunVolumes { run, owned }), registry.clone());
        let mut input = make_input("smoke");
        input.workflow_execution_id = Some(run);
        input.volumes = vec![
            crate::domain::runtime::ContainerVolumeMount {
                name: owned.0.to_string(),
                mount_path: "/out".to_string(),
                read_only: false,
            },
            crate::domain::runtime::ContainerVolumeMount {
                name: other.0.to_string(),
                mount_path: "/deps".to_string(),
                read_only: true,
            },
        ];
        let step = input.execution_id;

        use_case
            .run(input)
            .await
            .unwrap_or_else(|e| panic!("the step was not run: {e}"));

        assert_eq!(
            *runner.seen.lock().unwrap(),
            vec![
                (owned, true, Some("/aegis/volumes/run-out".to_string())),
                (other, false, None),
            ],
            "the step held its run's shared volume, and only it, while it ran"
        );
        assert!(
            !registry.holds(owned, step),
            "the step's registration of its run's shared volume outlived the step"
        );
    }

    /// An edge host makes an empty volume for any id it is given, so a step
    /// there is given its run's own volumes and is refused for any other. The
    /// gateway holds nothing for it.
    #[tokio::test]
    async fn a_step_on_an_edge_host_is_given_only_volumes_its_run_owns() {
        let registry = NfsVolumeRegistry::new();
        let run = uuid::Uuid::new_v4();
        let owned = VolumeId(uuid::Uuid::new_v4());
        let runner = Arc::new(SeesRegistrations {
            registry: registry.clone(),
            volumes: vec![owned],
            seen: Mutex::new(Vec::new()),
        });
        let use_case = RunContainerStepUseCase::new(runner.clone());
        use_case.set_step_networks(Arc::new(OnEdge));
        use_case.set_run_volumes(Arc::new(RunVolumes { run, owned }), registry);
        let step = |name: String| {
            let mut input = make_input("test");
            input.workflow_execution_id = Some(run);
            input.volumes = vec![crate::domain::runtime::ContainerVolumeMount {
                name,
                mount_path: "/out".to_string(),
                read_only: false,
            }];
            input
        };
        for name in [
            uuid::Uuid::new_v4().to_string(),
            "repository".to_string(),
            RUN_ATTACHMENTS_VOLUME.to_string(),
        ] {
            let refused = use_case.run(step(name.clone())).await;
            assert!(
                matches!(&refused, Err(RunContainerStepError::Refused(why)) if why.contains(&name)),
                "{name} was not refused"
            );
        }
        assert!(runner.seen.lock().unwrap().is_empty());
        let ran = use_case.run(step(owned.0.to_string())).await;
        ran.unwrap_or_else(|e| panic!("the step was not run: {e}"));
        assert_eq!(*runner.seen.lock().unwrap(), vec![(owned, false, None)]);
    }

    /// A runner whose step makes one new file on its volume and ends with
    /// `exit_code`, the file still on its way to storage.
    struct MakesAFile {
        leases: Arc<VolumeLeases>,
        write_back: Arc<WriteBack>,
        volume: VolumeId,
        exit_code: i32,
    }

    #[async_trait]
    impl ContainerStepRunner for MakesAFile {
        async fn run_step(
            &self,
            _config: ContainerStepConfig,
        ) -> Result<ContainerStepResult, ContainerStepError> {
            self.leases.reconcile().await;
            let mut gate = self.write_back.gate(self.volume).await.unwrap();
            gate.listed("/v", &[]);
            assert!(gate.try_create_file("/v/a", 0o644));
            Ok(ok_result(self.exit_code))
        }
    }

    /// How such a step ends when it writes to `filer`, and its volume.
    async fn end_of_a_step_that_makes_a_file(
        filer: &Arc<FakeFiler>,
        exit_code: i32,
    ) -> (
        Result<RunContainerStepOutput, RunContainerStepError>,
        VolumeId,
    ) {
        let leases = Arc::new(VolumeLeases::new(
            Arc::new(InMemoryVolumeLeaseRepository::new()),
            LeaseHolder {
                node_id: uuid::Uuid::new_v4(),
                incarnation: 1,
            },
        ));
        let write_back = Arc::new(WriteBack::new(leases.clone(), filer.clone()));
        leases.listen(write_back.clone());
        let registry = NfsVolumeRegistry::new();
        registry.hold_leases(leases.clone());
        let run = uuid::Uuid::new_v4();
        let owned = VolumeId(uuid::Uuid::new_v4());
        let use_case = RunContainerStepUseCase::new(Arc::new(MakesAFile {
            leases,
            write_back,
            volume: owned,
            exit_code,
        }));
        use_case.set_step_networks(Arc::new(OneNetwork));
        use_case.set_run_volumes(Arc::new(RunVolumes { run, owned }), registry);
        let mut input = make_input("build");
        input.workflow_execution_id = Some(run);
        input.volumes = vec![crate::domain::runtime::ContainerVolumeMount {
            name: owned.0.to_string(),
            mount_path: "/out".to_string(),
            read_only: false,
        }];
        (use_case.run(input).await, owned)
    }

    #[tokio::test(start_paused = true)]
    async fn a_step_ends_once_its_files_are_stored() {
        let filer = Arc::new(FakeFiler::default());
        *filer.fail_next.lock() = true;
        let (ended, _) = end_of_a_step_that_makes_a_file(&filer, 0).await;
        assert!(ended.is_ok());
        assert_eq!(filer.batches.lock().len(), 1, "taken at the second try");
    }

    #[tokio::test(start_paused = true)]
    async fn a_step_whose_files_are_not_stored_fails_and_names_the_volume() {
        let filer = Arc::new(FakeFiler::default());
        *filer.away.lock() = true;
        let (ended, volume) = end_of_a_step_that_makes_a_file(&filer, 0).await;
        let Err(error) = ended else {
            panic!("the step is reported as done");
        };
        assert!(error.to_string().contains(&volume.to_string()), "{error}");
    }

    /// A step whose program failed is told as that, and its output says that
    /// not all it wrote is stored.
    #[tokio::test(start_paused = true)]
    async fn a_failed_programs_output_names_the_volume_not_stored() {
        let filer = Arc::new(FakeFiler::default());
        *filer.away.lock() = true;
        let (ended, volume) = end_of_a_step_that_makes_a_file(&filer, 3).await;
        let output = ended.unwrap_or_else(|e| panic!("the program's end is not told: {e}"));
        assert_eq!(output.exit_code, 3);
        let said = output.stderr;
        assert!(said.contains(&volume.to_string()), "{said}");
    }

    /// The start `incarnation` of core on the server `server`.
    fn start_of(server: u128, incarnation: i64) -> LeaseHolder {
        LeaseHolder {
            node_id: uuid::Uuid::from_u128(server),
            incarnation,
        }
    }

    /// A core with `volume` mounted, its lease asked for, and a new file on
    /// it on its way to `filer`.
    async fn core_with_a_new_file(
        store: &Arc<Unsteady>,
        start: LeaseHolder,
        volume: VolumeId,
        filer: &Arc<FakeFiler>,
    ) -> (Arc<VolumeLeases>, Arc<WriteBack>) {
        let leases = Arc::new(VolumeLeases::new(store.clone(), start));
        let write_back = Arc::new(WriteBack::new(leases.clone(), filer.clone()));
        leases.listen(write_back.clone());
        leases.enter(volume);
        leases.reconcile().await;
        let mut gate = write_back.gate(volume).await.unwrap();
        gate.listed("/v", &[]);
        assert!(gate.try_create_file("/v/a", 0o644));
        drop(gate);
        (leases, write_back)
    }

    /// A volume of the run whose files never wait in memory.
    struct OnHostPath(RunVolumes);

    #[async_trait]
    impl StepVolumes for OnHostPath {
        async fn remote_path_of_run_volume(
            &self,
            tenant_id: &crate::domain::tenant::TenantId,
            run: uuid::Uuid,
            volume: VolumeId,
        ) -> anyhow::Result<Option<String>> {
            self.0
                .remote_path_of_run_volume(tenant_id, run, volume)
                .await
        }
        async fn queues_writes(&self, _volume: VolumeId) -> anyhow::Result<bool> {
            Ok(false)
        }
    }

    /// How a step ended, and what was done to its container.
    type Ended = (
        Result<RunContainerStepOutput, RunContainerStepError>,
        Vec<String>,
    );

    /// How the step `lint`, whose container the last core left with `volume`
    /// mounted, ends when it is sent again to a core with `leases`, and what
    /// was done to its container. Its state sets no `retry`.
    async fn sent_again(
        leases: &Arc<VolumeLeases>,
        volume: VolumeId,
        volume_is: (bool, bool),
        exit_code: i32,
    ) -> Ended {
        sent_again_of(leases, volume, volume_is, exit_code, (1, Some(1))).await
    }

    /// [`sent_again`], where the state allows `allowed` attempts and the
    /// container left is the attempt `left_is`.
    async fn sent_again_of(
        leases: &Arc<VolumeLeases>,
        volume: VolumeId,
        (on_host_path, read_only): (bool, bool),
        exit_code: i32,
        (allowed, left_is): (u32, Option<u32>),
    ) -> Ended {
        let mut left = left_step("mine", "lint", "call-7");
        left.attempt = left_is;
        left.volumes = vec![volume.0.to_string()];
        let (uc, done) = after_a_restart(vec![left], exit_code);
        let registry = NfsVolumeRegistry::new();
        registry.hold_leases(leases.clone());
        let volumes = RunVolumes {
            run: uuid::Uuid::nil(),
            owned: volume,
        };
        if on_host_path {
            uc.set_run_volumes(Arc::new(OnHostPath(volumes)), registry);
        } else {
            uc.set_run_volumes(Arc::new(volumes), registry);
        }
        let mut input = make_input("lint");
        input.max_attempts = allowed;
        input.volumes = vec![crate::domain::runtime::ContainerVolumeMount {
            name: volume.0.to_string(),
            mount_path: "/out".to_string(),
            read_only,
        }];
        let ended = uc.run_called(input, Some("call-7".to_string())).await;
        let done = done.lock().unwrap().clone();
        (ended, done)
    }

    const QUEUED: (bool, bool) = (false, false);

    /// The step failed because files may be missing, and ran once.
    fn failed_and_not_repeated((ended, done): Ended) {
        let Err(RunContainerStepError::FilesMayBeMissing(said)) = ended else {
            panic!("the step did not fail for its files: {done:?}");
        };
        assert!(said.contains("may be missing"), "{said}");
        assert!(said.contains("not repeated"), "{said}");
        assert!(said.contains("`retry`"), "{said}");
        assert_eq!(done, ["adopt 10.89.0.3", "take mine"]);
    }

    /// The step was taken over and is done.
    fn taken_over_and_done((ended, done): Ended) {
        let output = ended.unwrap_or_else(|e| panic!("the step failed: {e}"));
        assert_eq!(output.stdout, "taken over");
        assert_eq!(done, ["adopt 10.89.0.3", "take mine"]);
    }

    /// AEGIS ADR-036: a step is done only once all it wrote is stored. The
    /// core that died still stands as the volume's holder, so that is not
    /// known, and the step fails however its program ended.
    #[tokio::test]
    async fn a_step_whose_core_died_fails_and_is_not_repeated() {
        for exit_code in [0, 1] {
            let store = Arc::new(Unsteady::default());
            let volume = VolumeId(uuid::Uuid::new_v4());
            core_with_a_new_file(&store, start_of(1, 1), volume, &Default::default()).await;
            let leases = Arc::new(VolumeLeases::new(store.clone(), start_of(1, 2)));
            failed_and_not_repeated(sent_again(&leases, volume, QUEUED, exit_code).await);
        }
    }

    /// How the step ends when its core died, by what its state allows and
    /// which attempt the container left is.
    async fn after_a_death(exit_code: i32, retry: (u32, Option<u32>)) -> Ended {
        let store = Arc::new(Unsteady::default());
        let volume = VolumeId(uuid::Uuid::new_v4());
        core_with_a_new_file(&store, start_of(1, 1), volume, &Default::default()).await;
        let leases = Arc::new(VolumeLeases::new(store.clone(), start_of(1, 2)));
        sent_again_of(&leases, volume, QUEUED, exit_code, retry).await
    }

    /// Q-47 (Jeshua, 2026-12-29): such a step runs again by itself only where
    /// the workflow's author has set a `retry` for it. Its old container has
    /// ended first, and its output says that it was run again.
    #[tokio::test(start_paused = true)]
    async fn a_step_whose_core_died_runs_again_where_its_state_sets_a_retry() {
        for exit_code in [0, 1] {
            let (ended, done) = after_a_death(exit_code, (3, Some(2))).await;
            let output = ended.unwrap_or_else(|e| panic!("it did not run again: {e}"));
            assert_eq!(output.stdout, "anew");
            assert_eq!(output.attempts, 3);
            assert!(output.stderr.contains("run again"), "{}", output.stderr);
            assert_eq!(done, ["adopt 10.89.0.3", "take mine", "run lint"]);
        }
    }

    /// The attempts made before the restart count. Where the last core did
    /// not say how many there were, none is known to be left.
    #[tokio::test(start_paused = true)]
    async fn a_step_whose_core_died_runs_no_more_often_than_its_retry_says() {
        for left_is in [Some(3), None] {
            failed_and_not_repeated(after_a_death(0, (3, left_is)).await);
        }
    }

    /// A step that, at its `n`th attempt, makes a new file which storage does
    /// not take before the attempt `stored_at`: it refuses the file, or does
    /// not answer. The attempt `breaks_at` ends with an error of the engine.
    struct StoresAt {
        leases: Arc<VolumeLeases>,
        write_back: Arc<WriteBack>,
        filer: Arc<FakeFiler>,
        volume: VolumeId,
        refuses: bool,
        stored_at: u32,
        breaks_at: u32,
        attempts: Mutex<Vec<u32>>,
    }

    #[async_trait]
    impl ContainerStepRunner for StoresAt {
        async fn run_step(
            &self,
            _config: ContainerStepConfig,
        ) -> Result<ContainerStepResult, ContainerStepError> {
            unreachable!("a step of a run is run for its call")
        }

        async fn run_step_called(
            &self,
            _config: ContainerStepConfig,
            _mounts: ExecutionId,
            call: Option<StepCall<'_>>,
        ) -> Result<ContainerStepResult, ContainerStepError> {
            let attempt = call.expect("the worker's call").attempt;
            self.attempts.lock().unwrap().push(attempt);
            if attempt == self.breaks_at {
                return Err(ContainerStepError::DockerError("no engine".to_string()));
            }
            let taken = attempt >= self.stored_at;
            *self.filer.away.lock() = !taken && !self.refuses;
            let refusal = crate::domain::write_back::Applied::Failed("refused".to_string());
            *self.filer.answer.lock() = (!taken && self.refuses).then_some(refusal);
            self.leases.reconcile().await;
            let mut gate = self.write_back.gate(self.volume).await.unwrap();
            gate.listed("/v", &[]);
            assert!(gate.try_create_file("/v/a", 0o644));
            Ok(ok_result(0))
        }
    }

    /// A runner that keeps when the time of each step it is given ends.
    #[derive(Default)]
    struct KeepsTheEnd(Mutex<Vec<Option<tokio::time::Instant>>>);

    #[async_trait]
    impl ContainerStepRunner for KeepsTheEnd {
        async fn run_step(
            &self,
            _config: ContainerStepConfig,
        ) -> Result<ContainerStepResult, ContainerStepError> {
            unreachable!("a step of a run is run for its call")
        }

        async fn run_step_called(
            &self,
            _config: ContainerStepConfig,
            _mounts: ExecutionId,
            call: Option<StepCall<'_>>,
        ) -> Result<ContainerStepResult, ContainerStepError> {
            let call = call.expect("the worker's call");
            self.0.lock().unwrap().push(call.ends_at);
            Ok(ok_result(0))
        }
    }

    /// The runner is told when the step's own time ends, which is not
    /// counted anew from when the step comes to it.
    #[tokio::test]
    async fn a_runner_is_told_when_a_steps_own_time_ends() {
        let runner = Arc::new(KeepsTheEnd::default());
        let use_case = RunContainerStepUseCase::new(runner.clone());
        use_case.set_step_networks(Arc::new(OneNetwork));
        let ends_at = Some(tokio::time::Instant::now() + Duration::from_secs(600));
        for ends_at in [ends_at, None] {
            let call = Some("call-7".to_string());
            use_case
                .run_called_until(make_input("lint"), call, ends_at)
                .await
                .unwrap();
        }
        assert_eq!(*runner.0.lock().unwrap(), [ends_at, None]);
    }

    /// How such a step ends when its state allows `allowed` attempts, and the
    /// attempts made.
    async fn attempts_of(
        refuses: bool,
        (stored_at, breaks_at): (u32, u32),
        allowed: u32,
    ) -> (
        Result<RunContainerStepOutput, RunContainerStepError>,
        Vec<u32>,
    ) {
        let store = Arc::new(Unsteady::default());
        let filer = Arc::new(FakeFiler::default());
        let leases = Arc::new(VolumeLeases::new(store, start_of(1, 1)));
        let write_back = Arc::new(WriteBack::new(leases.clone(), filer.clone()));
        leases.listen(write_back.clone());
        let passes = leases.clone().spawn();
        let registry = NfsVolumeRegistry::new();
        registry.hold_leases(leases.clone());
        let run = uuid::Uuid::new_v4();
        let owned = VolumeId(uuid::Uuid::new_v4());
        let runner = Arc::new(StoresAt {
            leases,
            write_back,
            filer,
            volume: owned,
            refuses,
            stored_at,
            breaks_at,
            attempts: Mutex::new(Vec::new()),
        });
        let use_case = RunContainerStepUseCase::new(runner.clone());
        use_case.set_step_networks(Arc::new(OneNetwork));
        use_case.set_run_volumes(Arc::new(RunVolumes { run, owned }), registry);
        let mut input = make_input("build");
        input.max_attempts = allowed;
        input.workflow_execution_id = Some(run);
        input.volumes = vec![crate::domain::runtime::ContainerVolumeMount {
            name: owned.0.to_string(),
            mount_path: "/out".to_string(),
            read_only: false,
        }];
        let ended = use_case.run_called(input, Some("call-7".to_string())).await;
        passes.abort();
        let attempts = runner.attempts.lock().unwrap().clone();
        (ended, attempts)
    }

    const NEVER: u32 = u32::MAX;

    /// The rule of Q-47, for a step whose program ended well and whose files
    /// are not all stored: it runs again where its state sets a `retry`. What
    /// was lost before is not held against the new attempt.
    #[tokio::test(start_paused = true)]
    async fn a_step_whose_files_are_not_stored_runs_again_where_its_state_sets_a_retry() {
        for refuses in [true, false] {
            let (ended, attempts) = attempts_of(refuses, (2, NEVER), 3).await;
            let output = ended.unwrap_or_else(|e| panic!("{attempts:?}: {e}"));
            assert_eq!(attempts, [1, 2]);
            assert_eq!(output.attempts, 2);
            assert!(output.stderr.contains("run again"), "{}", output.stderr);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_step_whose_files_are_not_stored_runs_no_more_often_than_its_retry_says() {
        for (allowed, made) in [(1, vec![1]), (2, vec![1, 2])] {
            for refuses in [true, false] {
                let (ended, attempts) = attempts_of(refuses, (NEVER, NEVER), allowed).await;
                let Err(RunContainerStepError::NotStored(said)) = ended else {
                    panic!("the step did not fail for its files: {attempts:?}");
                };
                assert_eq!(attempts, made);
                assert!(said.contains("not repeated"), "{said}");
                assert!(said.contains("`retry`"), "{said}");
                assert_eq!(said.contains("run again"), allowed > 1, "{said}");
            }
        }
    }

    /// The worker sends a step again after an error of the engine, and its
    /// attempts would be counted from 1 once more: not after one that ran.
    #[tokio::test(start_paused = true)]
    async fn an_engine_error_after_a_repeat_is_final() {
        let (ended, attempts) = attempts_of(true, (NEVER, 2), 2).await;
        assert_eq!(attempts, [1, 2]);
        let Err(RunContainerStepError::NotStored(said)) = ended else {
            panic!("the step may be sent again");
        };
        assert!(said.contains("no engine"), "{said}");
    }

    /// A core stops cleanly after it learned that an earlier one's files may
    /// be missing, which the row did not say: the next core is not told that
    /// all is stored.
    #[tokio::test]
    async fn a_core_that_learned_of_missing_files_does_not_vouch_for_them() {
        let store = Arc::new(Unsteady::default());
        let volume = VolumeId(uuid::Uuid::new_v4());
        core_with_a_new_file(&store, start_of(1, 1), volume, &Default::default()).await;
        store.store.advance(Duration::from_secs(31));
        let other = VolumeLeases::new(store.clone(), start_of(2, 1));
        other.enter(volume);
        other.reconcile().await;
        other.leave(volume);
        other.reconcile().await;

        let (second, write_back) =
            core_with_a_new_file(&store, start_of(1, 2), volume, &Default::default()).await;
        failed_and_not_repeated(sent_again(&second, volume, QUEUED, 0).await);
        write_back.sync_all().await.unwrap();

        let third = Arc::new(VolumeLeases::new(store.clone(), start_of(1, 3)));
        failed_and_not_repeated(sent_again(&third, volume, QUEUED, 0).await);
    }

    /// A core that stored everything as it stopped gave the lease up, and
    /// does not take it again in its last moments.
    #[tokio::test]
    async fn a_step_whose_core_stopped_with_all_stored_is_taken_over() {
        let store = Arc::new(Unsteady::default());
        let volume = VolumeId(uuid::Uuid::new_v4());
        let (old, write_back) =
            core_with_a_new_file(&store, start_of(1, 1), volume, &Default::default()).await;
        write_back.sync_all().await.unwrap();
        old.reconcile().await;
        let leases = Arc::new(VolumeLeases::new(store.clone(), start_of(1, 2)));
        taken_over_and_done(sent_again(&leases, volume, QUEUED, 0).await);
    }

    #[tokio::test]
    async fn a_step_whose_core_could_not_store_all_as_it_stopped_fails() {
        let store = Arc::new(Unsteady::default());
        let volume = VolumeId(uuid::Uuid::new_v4());
        let filer = Arc::new(FakeFiler::default());
        *filer.away.lock() = true;
        let (_old, write_back) = core_with_a_new_file(&store, start_of(1, 1), volume, &filer).await;
        assert!(write_back.sync_all().await.is_err());
        let leases = Arc::new(VolumeLeases::new(store.clone(), start_of(1, 2)));
        failed_and_not_repeated(sent_again(&leases, volume, QUEUED, 0).await);
    }

    /// Another step of the run may mount the volume before this one is sent
    /// again: what the last core left is still known.
    #[tokio::test]
    async fn what_the_last_core_left_is_known_after_the_lease_is_taken_again() {
        for stopped in [true, false] {
            let store = Arc::new(Unsteady::default());
            let volume = VolumeId(uuid::Uuid::new_v4());
            let (_old, write_back) =
                core_with_a_new_file(&store, start_of(1, 1), volume, &Default::default()).await;
            if stopped {
                write_back.sync_all().await.unwrap();
            }
            let (leases, _) =
                core_with_a_new_file(&store, start_of(1, 2), volume, &Default::default()).await;
            let ended = sent_again(&leases, volume, QUEUED, 0).await;
            if stopped {
                taken_over_and_done(ended);
            } else {
                failed_and_not_repeated(ended);
            }
        }
    }

    /// The first core died, the second stored all of its own: that says
    /// nothing of the first one's files.
    #[tokio::test]
    async fn a_later_cores_clean_stop_does_not_speak_for_one_that_died() {
        let store = Arc::new(Unsteady::default());
        let volume = VolumeId(uuid::Uuid::new_v4());
        core_with_a_new_file(&store, start_of(1, 1), volume, &Default::default()).await;
        let (_second, write_back) =
            core_with_a_new_file(&store, start_of(1, 2), volume, &Default::default()).await;
        write_back.sync_all().await.unwrap();
        let leases = Arc::new(VolumeLeases::new(store.clone(), start_of(1, 3)));
        failed_and_not_repeated(sent_again(&leases, volume, QUEUED, 0).await);
    }

    /// Another server took the volume since, and may have let go of it: the
    /// row no longer says how the last core here ended.
    #[tokio::test]
    async fn a_step_whose_volume_another_server_took_fails() {
        for let_go in [false, true] {
            let store = Arc::new(Unsteady::default());
            let volume = VolumeId(uuid::Uuid::new_v4());
            core_with_a_new_file(&store, start_of(1, 1), volume, &Default::default()).await;
            store.store.advance(Duration::from_secs(31));
            let other = VolumeLeases::new(store.clone(), start_of(2, 1));
            other.enter(volume);
            other.reconcile().await;
            assert!(other.holds(volume));
            if let_go {
                other.leave(volume);
                other.reconcile().await;
            }
            let leases = Arc::new(VolumeLeases::new(store.clone(), start_of(1, 2)));
            failed_and_not_repeated(sent_again(&leases, volume, QUEUED, 0).await);
        }
    }

    /// Nobody ever held the volume's lease, so nothing was ever queued.
    #[tokio::test]
    async fn a_step_whose_volume_was_never_leased_is_taken_over() {
        let store = Arc::new(Unsteady::default());
        let volume = VolumeId(uuid::Uuid::new_v4());
        let leases = Arc::new(VolumeLeases::new(store.clone(), start_of(1, 2)));
        taken_over_and_done(sent_again(&leases, volume, QUEUED, 0).await);
    }

    /// A volume whose files never wait in memory, and one the step only
    /// reads, lose nothing with a core.
    #[tokio::test]
    async fn a_step_that_queued_no_files_is_taken_over() {
        for volume_is in [(true, false), (false, true)] {
            let store = Arc::new(Unsteady::default());
            let volume = VolumeId(uuid::Uuid::new_v4());
            core_with_a_new_file(&store, start_of(1, 1), volume, &Default::default()).await;
            let leases = Arc::new(VolumeLeases::new(store.clone(), start_of(1, 2)));
            taken_over_and_done(sent_again(&leases, volume, volume_is, 0).await);
        }
    }

    /// A database that does not answer settles nothing: the step's container
    /// is left as it is, and the step may be sent again.
    #[tokio::test]
    async fn a_step_is_left_alone_while_the_database_does_not_answer() {
        let store = Arc::new(Unsteady::default());
        let volume = VolumeId(uuid::Uuid::new_v4());
        let (_old, write_back) =
            core_with_a_new_file(&store, start_of(1, 1), volume, &Default::default()).await;
        write_back.sync_all().await.unwrap();
        let leases = Arc::new(VolumeLeases::new(store.clone(), start_of(1, 2)));
        *store.away.lock() = true;
        let (ended, done) = sent_again(&leases, volume, QUEUED, 0).await;
        assert!(matches!(ended, Err(RunContainerStepError::Step(_))));
        assert!(done.is_empty(), "{done:?}");
        *store.away.lock() = false;
        taken_over_and_done(sent_again(&leases, volume, QUEUED, 0).await);
    }

    /// What a mounting step saw of its registration: whether one was there
    /// and whether it admits writes.
    type SeenRegistration = Option<bool>;

    /// A runner whose step `writer` runs until the step `reader` has ended,
    /// then reads the registration it may mount the volume under.
    struct WriterOutlivesReader {
        registry: NfsVolumeRegistry,
        volume: VolumeId,
        writer_started: tokio::sync::Notify,
        reader_ended: tokio::sync::Notify,
        seen_by_writer: Mutex<Option<SeenRegistration>>,
        event_ids: Mutex<Vec<ExecutionId>>,
    }

    #[async_trait]
    impl ContainerStepRunner for WriterOutlivesReader {
        async fn run_step(
            &self,
            config: ContainerStepConfig,
        ) -> Result<ContainerStepResult, ContainerStepError> {
            self.event_ids.lock().unwrap().push(config.execution_id);
            if config.name == "reader" {
                self.writer_started.notified().await;
                return Ok(ok_result(0));
            }
            self.writer_started.notify_one();
            self.reader_ended.notified().await;
            let seen = self
                .registry
                .registration_for_step(
                    self.volume,
                    config.execution_id,
                    config.workflow_execution_id,
                )
                .map(|context| !context.policy.write.is_empty());
            *self.seen_by_writer.lock().unwrap() = Some(seen);
            Ok(ok_result(0))
        }
    }

    /// Zaru ITEM-1776: the worker names every step of a run by the run's id.
    /// A read-only step of a run that ends while another writes to the same
    /// volume takes only its own registration: the writer keeps its own,
    /// writable. Both steps' events still name the run.
    #[tokio::test]
    async fn a_step_that_ends_leaves_a_concurrent_step_of_its_run_its_registration() {
        let registry = NfsVolumeRegistry::new();
        let run = uuid::Uuid::new_v4();
        let owned = VolumeId(uuid::Uuid::new_v4());
        let runner = Arc::new(WriterOutlivesReader {
            registry: registry.clone(),
            volume: owned,
            writer_started: tokio::sync::Notify::new(),
            reader_ended: tokio::sync::Notify::new(),
            seen_by_writer: Mutex::new(None),
            event_ids: Mutex::new(Vec::new()),
        });
        let use_case = RunContainerStepUseCase::new(runner.clone());
        use_case.set_step_networks(Arc::new(OneNetwork));
        use_case.set_run_volumes(Arc::new(RunVolumes { run, owned }), registry.clone());
        let step = |name: &str, read_only: bool| {
            let mut input = make_input(name);
            input.execution_id = ExecutionId(run);
            input.workflow_execution_id = Some(run);
            input.volumes = vec![crate::domain::runtime::ContainerVolumeMount {
                name: owned.0.to_string(),
                mount_path: "/out".to_string(),
                read_only,
            }];
            input
        };

        let (writer, reader) = tokio::join!(use_case.run(step("writer", false)), async {
            let ended = use_case.run(step("reader", true)).await;
            runner.reader_ended.notify_one();
            ended
        });
        for ended in [writer, reader] {
            ended.unwrap_or_else(|e| panic!("a step was not run: {e}"));
        }

        assert_eq!(
            *runner.seen_by_writer.lock().unwrap(),
            Some(Some(true)),
            "the reader's end took the writer's registration, or its write access"
        );
        assert_eq!(
            *runner.event_ids.lock().unwrap(),
            vec![ExecutionId(run), ExecutionId(run)],
            "a step's events do not name its run"
        );
        assert_eq!(registry.count(), 0, "a registration outlived its step");
    }

    /// Runs each step until its caller goes away, as an engine does: the
    /// container is there for as long as the call is.
    #[derive(Default)]
    struct UntilLetGo {
        running: Arc<Mutex<Vec<ExecutionId>>>,
        starts: std::sync::atomic::AtomicUsize,
    }

    /// A container of [`UntilLetGo`], gone when it is dropped.
    struct Running(Arc<Mutex<Vec<ExecutionId>>>, ExecutionId);

    impl Drop for Running {
        fn drop(&mut self) {
            self.0.lock().unwrap().retain(|step| *step != self.1);
        }
    }

    impl UntilLetGo {
        fn starts(&self) -> usize {
            self.starts.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn runs(&self, step: ExecutionId) -> bool {
            self.running.lock().unwrap().contains(&step)
        }
    }

    #[async_trait]
    impl ContainerStepRunner for UntilLetGo {
        async fn run_step(
            &self,
            config: ContainerStepConfig,
        ) -> Result<ContainerStepResult, ContainerStepError> {
            self.running.lock().unwrap().push(config.execution_id);
            let _container = Running(self.running.clone(), config.execution_id);
            self.starts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::pending().await
        }
    }

    /// A run ends, cancelled say, while this node runs a step of it: the step
    /// ends with it, its container gone, and is not tried again. Another
    /// run's step goes on.
    #[tokio::test]
    async fn a_runs_end_ends_its_step_in_progress_and_no_other_runs() {
        let runner = Arc::new(UntilLetGo::default());
        let use_case = Arc::new(RunContainerStepUseCase::new(runner.clone()));
        use_case.set_step_networks(Arc::new(OneNetwork));
        let (ended, other) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let step_of = |run: uuid::Uuid| {
            let use_case = use_case.clone();
            let input = RunContainerStepInput {
                execution_id: ExecutionId(run),
                workflow_execution_id: Some(run),
                max_attempts: 3,
                ..make_input("build")
            };
            async move { use_case.run(input).await.map(|out| out.exit_code) }
        };
        let step = tokio::spawn(step_of(ended));
        let others = tokio::spawn(step_of(other));
        let limit = Duration::from_secs(10);
        let both_run = async {
            while runner.starts() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(limit, both_run)
            .await
            .expect("both steps start");

        assert_eq!(use_case.end_run(ended).await, 1, "its step in progress");
        let step = tokio::time::timeout(limit, step).await;
        let step = step.expect("the step ends with its run").expect("joined");
        assert!(
            matches!(&step, Err(RunContainerStepError::Refused(why)) if why == RUN_HAS_ENDED),
            "{step:?}"
        );
        assert!(
            !runner.runs(ExecutionId(ended)),
            "its container is still there"
        );
        assert!(
            runner.runs(ExecutionId(other)),
            "another run's step was ended"
        );
        assert_eq!(runner.starts(), 2, "the step was tried again");
        others.abort();
    }

    /// The volume each run owns, kept at `/aegis/volumes/<run>`.
    struct VolumeOfEachRun(Vec<(uuid::Uuid, VolumeId)>);

    #[async_trait]
    impl StepVolumes for VolumeOfEachRun {
        async fn remote_path_of_run_volume(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            run: uuid::Uuid,
            volume: VolumeId,
        ) -> anyhow::Result<Option<String>> {
            let owned = self
                .0
                .iter()
                .any(|(of, held)| *of == run && *held == volume);
            Ok(owned.then(|| format!("/aegis/volumes/{run}")))
        }
    }

    /// ITEM-566: a run ends, cancelled say, while this node runs a step of
    /// it that holds the run's volume, and a second run's step reads its own.
    /// The ended step's registration goes with it, so nothing of the ended
    /// run stays held on this node; the second run's step keeps its own, so
    /// every read of its volume is still answered. A caller that goes away
    /// leaves none either.
    #[tokio::test]
    async fn a_runs_end_takes_its_steps_registrations_and_no_other_runs() {
        let registry = NfsVolumeRegistry::new();
        let runner = Arc::new(UntilLetGo::default());
        let use_case = Arc::new(RunContainerStepUseCase::new(runner.clone()));
        use_case.set_step_networks(Arc::new(OneNetwork));
        let (ended, other) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let ended_volume = VolumeId(uuid::Uuid::new_v4());
        let other_volume = VolumeId(uuid::Uuid::new_v4());
        use_case.set_run_volumes(
            Arc::new(VolumeOfEachRun(vec![
                (ended, ended_volume),
                (other, other_volume),
            ])),
            registry.clone(),
        );
        let step_of = |run: uuid::Uuid, volume: VolumeId| {
            let use_case = use_case.clone();
            let input = RunContainerStepInput {
                execution_id: ExecutionId(run),
                workflow_execution_id: Some(run),
                max_attempts: 3,
                volumes: vec![crate::domain::runtime::ContainerVolumeMount {
                    name: volume.0.to_string(),
                    mount_path: "/workspace".to_string(),
                    read_only: true,
                }],
                ..make_input("copy")
            };
            async move { use_case.run(input).await.map(|out| out.exit_code) }
        };
        let step = tokio::spawn(step_of(ended, ended_volume));
        let others = tokio::spawn(step_of(other, other_volume));
        let limit = Duration::from_secs(10);
        let both_run = async {
            while runner.starts() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(limit, both_run)
            .await
            .expect("both steps start");
        assert!(
            registry.lookup(ended_volume).is_some(),
            "held while it runs"
        );
        assert!(
            registry.lookup(other_volume).is_some(),
            "held while it runs"
        );

        assert_eq!(use_case.end_run(ended).await, 1, "its step in progress");
        let step = tokio::time::timeout(limit, step).await;
        let step = step.expect("the step ends with its run").expect("joined");
        assert!(
            matches!(&step, Err(RunContainerStepError::Refused(why)) if why == RUN_HAS_ENDED),
            "{step:?}"
        );

        assert!(
            registry.lookup(ended_volume).is_none(),
            "the ended run's volume is still held on this node"
        );
        assert!(
            registry.lookup(other_volume).is_some(),
            "another run's registration went with the ended run's"
        );
        assert_eq!(registry.count(), 1, "only the running step holds one");
        assert!(
            runner.runs(ExecutionId(other)),
            "another run's step was ended"
        );

        // The second step's caller goes away.
        others.abort();
        let _ = others.await;
        assert_eq!(
            registry.count(),
            0,
            "a caller that went away left its registration"
        );
    }

    /// A step the worker still asks for after its run has ended starts no
    /// container. Another run's step runs.
    #[tokio::test]
    async fn a_step_asked_for_after_its_runs_end_is_refused() {
        let runner = Arc::new(StubContainerStepRunner::with_step_outcomes([(
            "build".to_string(),
            vec![StubOutcome::Success(ok_result(0))],
        )]));
        let use_case = placed(runner.clone());
        let (ended, other) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let step_of = |run: uuid::Uuid| RunContainerStepInput {
            workflow_execution_id: Some(run),
            ..make_input("build")
        };
        assert_eq!(use_case.end_run(ended).await, 0, "none was in progress");

        let late = use_case.run(step_of(ended)).await.map(|out| out.exit_code);
        assert!(
            matches!(&late, Err(RunContainerStepError::Refused(why)) if why == RUN_HAS_ENDED),
            "{late:?}"
        );
        assert!(runner.recorded_configs().is_empty(), "a container started");
        let others = use_case.run(step_of(other)).await.map(|out| out.exit_code);
        assert!(matches!(&others, Ok(0)), "{others:?}");
    }

    /// A step's run volume is the run's only when the run owns it, in the
    /// run's own tenant.
    #[test]
    fn a_volume_is_the_runs_only_when_the_run_owns_it_in_its_tenant() {
        use crate::domain::volume::{StorageClass, Volume, VolumeBackend, VolumeOwnership};
        let run = uuid::Uuid::new_v4();
        let tenant = crate::domain::tenant::TenantId::default();
        let volume = |tenant: crate::domain::tenant::TenantId, ownership: VolumeOwnership| {
            Volume::new(
                "run-out".to_string(),
                tenant,
                StorageClass::ephemeral_hours(24),
                VolumeBackend::HostPath {
                    path: std::path::PathBuf::from("/tmp/run-out"),
                },
                1024,
                ownership,
            )
            .unwrap()
        };
        let owned_by = |run: uuid::Uuid| VolumeOwnership::WorkflowExecution {
            workflow_execution_id: run,
        };
        let someones = VolumeOwnership::Persistent {
            owner: "someone".to_string(),
        };

        assert!(run_owns_volume(
            &volume(tenant.clone(), owned_by(run)),
            &tenant,
            run
        ));
        assert!(!run_owns_volume(
            &volume(tenant.clone(), owned_by(uuid::Uuid::new_v4())),
            &tenant,
            run
        ));
        assert!(!run_owns_volume(
            &volume(crate::domain::tenant::TenantId::system(), owned_by(run)),
            &tenant,
            run
        ));
        assert!(!run_owns_volume(
            &volume(tenant.clone(), someones),
            &tenant,
            run
        ));
    }
}

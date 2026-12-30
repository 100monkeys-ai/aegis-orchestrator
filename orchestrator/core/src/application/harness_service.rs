// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Harness children, spawned and run (AEGIS ADR-172 D1, D2)
//!
//! A spawn names a parent, a profile and a task. The service resolves the
//! profile, reads who is at the root of the parent's tree and the security
//! context there, gives the child an ephemeral working volume and a place on
//! a run network of its own, records it, and runs it through the container
//! step runner: the same one a ContainerRun state uses, so what holds a step
//! (its network policy, its dropped capabilities, its volume checks) holds a
//! harness. The child runs in the background and its record is ended once.
//!
//! When the node restarts, a child whose container is still there is taken
//! up again: its network and volume are bound as they were and its end is
//! waited for. One whose container is gone, or can no longer be served, is
//! failed with the reason. None is run a second time.
//!
//! Nothing here reads a security context from a request, and no key is put
//! in the container: the network layer adds a model API's key to each
//! request, and a profile whose key it cannot add is refused (ADR-172 D3).
//! What a child's key is read under is its root's: [`HarnessProposedRuns`]
//! and [`HarnessSecretReaders`] answer for a child as for the workflow run or
//! the person at the root of its tree.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use tracing::{info, warn};

use crate::application::nfs_gateway::{NfsVolumeRegistry, VolumeRegistration};
use crate::application::run_container_step::{StepNetworks, NO_NETWORK_LAYER};
use crate::application::run_context::{run_context, starting_person, TenantRunContexts};
use crate::application::volume_manager::VolumeService;
use crate::domain::execution::{ExecutionId, ExecutionStatus};
use crate::domain::fsal::FsalAccessPolicy;
use crate::domain::harness::{
    HarnessExecution, HarnessExecutionId, HarnessOutcome, HarnessParent, HarnessProfiles,
    HarnessRepository, HarnessState, HarnessUsage, TaskDelivery, HARNESS_KIND,
};
use crate::domain::iam::UserIdentity;
use crate::domain::network_policy::NetworkPolicy;
use crate::domain::proposed_run::ProposedRuns;
use crate::domain::repository::{ExecutionRepository, WorkflowExecutionRepository};
use crate::domain::runtime::{
    ContainerResources, ContainerStepConfig, ContainerStepError, ContainerStepFile,
    ContainerStepResult, ContainerStepRunner, ContainerVolumeMount, RunEndpoint,
};
use crate::domain::runtime_registry::StandardRuntimeRegistry;
use crate::domain::secrets::SensitiveBytes;
use crate::domain::shared_kernel::{ImagePullPolicy, TenantId};
use crate::domain::step_output::KeptOutput;
use crate::domain::volume::{AccessMode, StorageClass, VolumeOwnership};
use crate::domain::workflow::StateName;
use crate::domain::workspace_secrets::{
    SecretReaders, TeamRoles, MEMBER_RUN_READS_NO_TEAM_SECRET, UNOWNED_RUN_READS_NO_TEAM_SECRET,
};

/// How long after its longest run a child's working volume is kept, so what
/// started it can read what it left.
const VOLUME_KEPT_HOURS: i64 = 24;

/// The longest run a working volume's expiry is counted from.
const A_YEAR_IN_HOURS: i64 = 365 * 24;

/// Why a harness child was not spawned.
#[derive(Debug, thiserror::Error)]
pub enum HarnessError {
    /// A refusal, in its own sentence.
    #[error("{0}")]
    Refused(String),
    #[error(transparent)]
    Failed(#[from] anyhow::Error),
}

fn refused(why: impl Into<String>) -> HarnessError {
    HarnessError::Refused(why.into())
}

/// A spawn, as each of its surfaces asks for it.
#[derive(Debug, Clone)]
pub struct SpawnHarness {
    pub tenant_id: TenantId,
    pub parent: HarnessParent,
    /// The authenticated caller. Read only when the parent is a person.
    pub starter: Option<UserIdentity>,
    /// The name of one of the node's profiles.
    pub profile: String,
    pub task: String,
}

/// Who and what is at the root of a harness child's tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessRoot {
    pub person: Option<String>,
    /// The workflow run, when the tree starts in one.
    pub run: Option<uuid::Uuid>,
    pub security_context_name: String,
}

/// Where the root of a parent's tree is read.
#[async_trait]
pub trait HarnessRoots: Send + Sync {
    async fn root_of(
        &self,
        tenant_id: &TenantId,
        parent: &HarnessParent,
        starter: Option<&UserIdentity>,
    ) -> Result<HarnessRoot, HarnessError>;
}

/// [`HarnessRoots`] read from the parent's own record. A parent of another
/// tenant, or one that has ended, starts nothing.
pub struct RecordedHarnessRoots {
    pub harnesses: Arc<dyn HarnessRepository>,
    pub executions: Arc<dyn ExecutionRepository>,
    pub workflow_executions: Arc<dyn WorkflowExecutionRepository>,
    /// A tenant's own tier context, for a tree no person is at the root of.
    pub tenant_contexts: Option<Arc<dyn TenantRunContexts>>,
}

fn ended(status: &ExecutionStatus) -> bool {
    matches!(
        status,
        ExecutionStatus::Completed | ExecutionStatus::Failed | ExecutionStatus::Cancelled
    )
}

#[async_trait]
impl HarnessRoots for RecordedHarnessRoots {
    async fn root_of(
        &self,
        tenant_id: &TenantId,
        parent: &HarnessParent,
        starter: Option<&UserIdentity>,
    ) -> Result<HarnessRoot, HarnessError> {
        let unread = |e: crate::domain::repository::RepositoryError| {
            HarnessError::Failed(anyhow::anyhow!("{parent} could not be read: {e}"))
        };
        let unknown = || refused(format!("{parent} is not one of this tenant's"));
        let over = || refused(format!("{parent} has ended, so it starts no harness child"));
        let tenants = self.tenant_contexts.as_deref();
        match parent {
            HarnessParent::Person { sub } => {
                let person = starting_person(starter)
                    .filter(|person| person.sub == *sub)
                    .ok_or_else(|| refused(format!("{parent} is not who asked for this spawn")))?;
                Ok(HarnessRoot {
                    person: Some(sub.clone()),
                    run: None,
                    security_context_name: run_context(tenant_id, Some(person), tenants)
                        .await
                        .map_err(refused)?,
                })
            }
            HarnessParent::Harness { id } => {
                let harness = self
                    .harnesses
                    .find(tenant_id, *id)
                    .await
                    .map_err(unread)?
                    .ok_or_else(unknown)?;
                if harness.state != HarnessState::Running {
                    return Err(over());
                }
                Ok(HarnessRoot {
                    person: harness.root_person,
                    run: harness.root_run,
                    security_context_name: harness.security_context_name,
                })
            }
            HarnessParent::WorkflowExecution { id, .. } => self.root_of_run(tenant_id, *id).await,
            HarnessParent::Execution { id } => {
                let execution = self
                    .executions
                    .find_by_id_for_tenant(tenant_id, ExecutionId(*id))
                    .await
                    .map_err(unread)?
                    .ok_or_else(unknown)?;
                if ended(&execution.status) {
                    return Err(over());
                }
                // An execution's own context is its agent's SEAL context, not
                // the one its tree started under: that is its workflow run's,
                // else its person's, else its tenant's.
                if let Some(run) = execution.input.workflow_execution_id {
                    return self.root_of_run(tenant_id, run).await;
                }
                // A child reads what the workflow run or the person at its
                // root may read. A machine's execution outside a run has
                // neither.
                if execution.workload_initiator.is_some()
                    || matches!(
                        execution.initiating_user_kind,
                        Some(crate::domain::iam::IdentityKind::Workload { .. })
                    )
                {
                    return Err(refused(format!(
                        "{parent} was started by a machine outside a workflow run, so it starts no harness child"
                    )));
                }
                let person = match (
                    execution.initiating_user_sub,
                    execution.initiating_user_kind,
                ) {
                    (Some(sub), Some(identity_kind)) => Some(UserIdentity {
                        sub,
                        realm_slug: String::new(),
                        email: None,
                        email_verified: false,
                        name: None,
                        identity_kind,
                    }),
                    (Some(_), None) => {
                        return Err(refused(format!(
                            "{parent} does not record what kind of person started it, so its harness child's security context cannot be determined"
                        )));
                    }
                    (None, _) => None,
                };
                Ok(HarnessRoot {
                    security_context_name: run_context(tenant_id, person.as_ref(), tenants)
                        .await
                        .map_err(refused)?,
                    person: person.map(|person| person.sub),
                    run: None,
                })
            }
        }
    }
}

impl RecordedHarnessRoots {
    /// The person and the context a workflow run is recorded under.
    async fn root_of_run(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
    ) -> Result<HarnessRoot, HarnessError> {
        let execution = self
            .workflow_executions
            .find_by_id_for_tenant(tenant_id, ExecutionId(run))
            .await
            .map_err(|e| {
                HarnessError::Failed(anyhow::anyhow!(
                    "workflow execution {run} could not be read: {e}"
                ))
            })?
            .ok_or_else(|| {
                refused(format!(
                    "workflow execution {run} is not one of this tenant's"
                ))
            })?;
        if ended(&execution.status) {
            return Err(refused(format!(
                "workflow execution {run} has ended, so it starts no harness child"
            )));
        }
        Ok(HarnessRoot {
            person: execution.initiating_user_sub,
            run: Some(run),
            security_context_name: execution.security_context_name,
        })
    }
}

/// [`ProposedRuns`] of a node that also runs harness children: a child of a
/// proposed or a shadow run's tree reads no vault either, one of a person's
/// may, and any other run is `runs`'s.
pub struct HarnessProposedRuns {
    pub harnesses: Arc<dyn HarnessRepository>,
    pub runs: Arc<dyn ProposedRuns>,
}

#[async_trait]
impl ProposedRuns for HarnessProposedRuns {
    async fn vault_refusal(
        &self,
        tenant: &TenantId,
        run: uuid::Uuid,
    ) -> anyhow::Result<Option<&'static str>> {
        let harness = self.harnesses.find(tenant, HarnessExecutionId(run)).await?;
        match harness.map(|harness| harness.root_run) {
            Some(None) => Ok(None),
            Some(Some(root)) => self.runs.vault_refusal(tenant, root).await,
            None => self.runs.vault_refusal(tenant, run).await,
        }
    }
}

/// [`SecretReaders`] of a node that also runs harness children: a child reads
/// a team's secrets as the workflow run at the root of its tree does, else
/// when the person there is an owner or admin of the team, and any other run
/// is `runs`'s.
pub struct HarnessSecretReaders {
    pub harnesses: Arc<dyn HarnessRepository>,
    pub runs: Arc<dyn SecretReaders>,
    pub roles: Arc<dyn TeamRoles>,
}

#[async_trait]
impl SecretReaders for HarnessSecretReaders {
    async fn read_refusal(
        &self,
        team: &TenantId,
        run: uuid::Uuid,
    ) -> anyhow::Result<Option<&'static str>> {
        let Some(harness) = self.harnesses.find(team, HarnessExecutionId(run)).await? else {
            return self.runs.read_refusal(team, run).await;
        };
        if let Some(root) = harness.root_run {
            return self.runs.read_refusal(team, root).await;
        }
        let Some(person) = harness.root_person.filter(|sub| !sub.is_empty()) else {
            return Ok(Some(UNOWNED_RUN_READS_NO_TEAM_SECRET));
        };
        if self.roles.is_owner_or_admin(team, &person).await? {
            Ok(None)
        } else {
            Ok(Some(MEMBER_RUN_READS_NO_TEAM_SECRET))
        }
    }
}

/// What the service runs harness children with.
pub struct HarnessServiceDeps {
    pub harnesses: Arc<dyn HarnessRepository>,
    pub roots: Arc<dyn HarnessRoots>,
    pub profiles: HarnessProfiles,
    pub runtimes: Arc<StandardRuntimeRegistry>,
    pub runner: Arc<dyn ContainerStepRunner>,
    /// The node's run networks; `None` on a node with no network layer,
    /// which runs no harness child (ADR-169 D8).
    pub networks: Option<Arc<dyn StepNetworks>>,
    pub volumes: Arc<dyn VolumeService>,
    pub volume_registry: NfsVolumeRegistry,
    pub node_id: String,
}

/// Spawns harness children and runs each to its end.
#[derive(Clone)]
pub struct HarnessService {
    deps: Arc<HarnessServiceDeps>,
}

impl HarnessService {
    pub fn new(deps: HarnessServiceDeps) -> Self {
        Self {
            deps: Arc::new(deps),
        }
    }

    /// Spawn a harness child and answer its record; it runs in the
    /// background. A refusal says why and leaves nothing running.
    pub async fn spawn(&self, request: SpawnHarness) -> Result<HarnessExecution, HarnessError> {
        let deps = &self.deps;
        let Some(networks) = &deps.networks else {
            return Err(refused(NO_NETWORK_LAYER));
        };
        if request.task.trim().is_empty() {
            return Err(refused("a harness child needs a task"));
        }
        let profile = deps.profiles.get(&request.profile).map_err(refused)?;
        let network = profile.network_policy().map_err(refused)?;
        let image = match (&profile.image, &profile.runtime) {
            (Some(image), _) => image.clone(),
            (None, Some(runtime)) => deps
                .runtimes
                .resolve(&runtime.language, &runtime.version)
                .map_err(|e| refused(format!("harness profile {}: {e}", profile.name)))?,
            (None, None) => {
                return Err(refused(format!(
                    "harness profile {} names no image",
                    profile.name
                )));
            }
        };
        let root = deps
            .roots
            .root_of(
                &request.tenant_id,
                &request.parent,
                request.starter.as_ref(),
            )
            .await?;

        let id = HarnessExecutionId::new();
        let longest = profile.timeout().as_secs().div_ceil(3600);
        let hours = i64::try_from(longest).map_or(A_YEAR_IN_HOURS, |h| h.min(A_YEAR_IN_HOURS));
        let working_volume_id = deps
            .volumes
            .create_volume(
                format!("harness-{id}"),
                request.tenant_id.clone(),
                StorageClass::ephemeral_hours(hours + VOLUME_KEPT_HOURS),
                profile.volume_size_mb,
                VolumeOwnership::execution(ExecutionId(id.0)),
            )
            .await?;
        let mut harness = HarnessExecution {
            id,
            tenant_id: request.tenant_id,
            parent: request.parent,
            root_person: root.person,
            root_run: root.run,
            security_context_name: root.security_context_name,
            profile: profile.clone(),
            image,
            task: request.task,
            working_volume_id,
            node_id: deps.node_id.clone(),
            endpoint: None,
            state: HarnessState::Running,
            exit_code: None,
            error: None,
            usage: HarnessUsage::default(),
            started_at: Utc::now(),
            ended_at: None,
        };
        // Recorded before it is placed: its network is bounded by the
        // context its record holds.
        if let Err(e) = deps.harnesses.insert(&harness).await {
            self.remove_volume(&harness).await;
            return Err(HarnessError::Failed(e.into()));
        }
        let started = self.place(networks.as_ref(), &harness, &network).await;
        let (endpoint, run_ca) = match started {
            Ok(started) => started,
            Err(e) => {
                self.finish(&harness, HarnessOutcome::failed(e.to_string()))
                    .await;
                self.remove_volume(&harness).await;
                return Err(e);
            }
        };
        harness.endpoint = Some(endpoint.clone());
        info!(
            harness_id = %harness.id,
            tenant_id = %harness.tenant_id,
            parent = %harness.parent,
            profile = %harness.profile.name,
            image = %harness.image,
            "a harness child is spawned"
        );
        let mut config = self.step_config(&harness, &network, endpoint, profile.timeout());
        if let Some(ca) = run_ca {
            config = config.trusting_run_ca(ca);
        }
        let service = self.clone();
        let running = harness.clone();
        tokio::spawn(async move {
            let result = service.deps.runner.run_step(config).await;
            service.finish(&running, outcome_of(&running, result)).await;
        });
        Ok(harness)
    }

    /// Take up the children this node ran before it restarted. Answers how
    /// many still run. Called once at startup, before any run is given a
    /// network.
    pub async fn recover(&self) -> anyhow::Result<usize> {
        let mut resumed = 0;
        for harness in self.deps.harnesses.running_on(&self.deps.node_id).await? {
            match self.take_up(&harness).await {
                Ok((container, config)) => {
                    resumed += 1;
                    info!(harness_id = %harness.id, container_id = %container, "a harness child still running after a restart is taken up again");
                    let service = self.clone();
                    tokio::spawn(async move {
                        let result = service
                            .deps
                            .runner
                            .resume_step(&container, config)
                            .await
                            .map(|mut result| {
                                // It has run since its spawn, not since it
                                // was taken up.
                                let ran = (Utc::now() - harness.started_at).num_milliseconds();
                                result.duration_ms = ran.try_into().unwrap_or_default();
                                result
                            });
                        service.finish(&harness, outcome_of(&harness, result)).await;
                    });
                }
                Err(why) => {
                    self.finish(&harness, HarnessOutcome::failed(why)).await;
                }
            }
        }
        Ok(resumed)
    }

    /// Bind a running child's network and volume again, or say why it can no
    /// longer run; its container is then removed.
    async fn take_up(
        &self,
        harness: &HarnessExecution,
    ) -> Result<(String, ContainerStepConfig), String> {
        let runner = &self.deps.runner;
        let container = runner.find_step(ExecutionId(harness.id.0)).await;
        // Bound even when the container is gone, so that ending the child
        // removes the networks the last process left it.
        let bound = async {
            let networks = self.deps.networks.as_ref().ok_or(NO_NETWORK_LAYER)?;
            let network = harness.profile.network_policy()?;
            let endpoint = harness
                .endpoint
                .clone()
                .ok_or("its place on its run network was not recorded")?;
            networks
                .adopt_step(
                    harness.id.0,
                    &harness.tenant_id,
                    &state_name(),
                    &network,
                    &endpoint,
                )
                .await?;
            // The container trusts the CA the last process held in its
            // memory alone (ADR-169 D3), so it can verify no such host now.
            if let Some(rule) = network.terminate_rule() {
                return Err(format!(
                    "egress rule {rule} was served under a CA that went with the last process"
                ));
            }
            self.register_volume(harness)
                .await
                .map_err(|e| e.to_string())?;
            Ok((network, endpoint))
        }
        .await;
        let Some(container) = container else {
            return Err("the orchestrator restarted and the harness's container is gone".into());
        };
        match bound {
            Ok((network, endpoint)) => {
                let ran = (Utc::now() - harness.started_at)
                    .to_std()
                    .unwrap_or_default();
                let left = harness.profile.timeout().saturating_sub(ran);
                let config = self.step_config(harness, &network, endpoint, left);
                Ok((container, config))
            }
            Err(why) => {
                runner.remove_step(&container).await;
                Err(format!(
                    "the orchestrator restarted and could not take the harness up again: {why}"
                ))
            }
        }
    }

    /// Give a new child its volume and its place on its run network, and
    /// answer that place with the CA it verifies a host by whose TLS the
    /// network layer ends.
    async fn place(
        &self,
        networks: &dyn StepNetworks,
        harness: &HarnessExecution,
        network: &NetworkPolicy,
    ) -> Result<(RunEndpoint, Option<String>), HarnessError> {
        self.register_volume(harness).await?;
        let endpoint = networks
            .place_step(harness.id.0, &harness.tenant_id, &state_name(), network)
            .await
            .map_err(HarnessError::Refused)?;
        let run_ca = match network.terminate_rule() {
            None => None,
            Some(rule) => {
                let ca = networks.run_ca(harness.id.0, &endpoint).await;
                Some(ca.ok_or_else(|| {
                    refused(format!(
                        "egress rule {rule} cannot be served: the run has no CA to end TLS with"
                    ))
                })?)
            }
        };
        self.deps
            .harnesses
            .set_endpoint(harness.id, &endpoint)
            .await
            .map_err(|e| HarnessError::Failed(e.into()))?;
        Ok((endpoint, run_ca))
    }

    /// Register the child's working volume as its own, for its length. Its
    /// storage events are then the child's.
    async fn register_volume(&self, harness: &HarnessExecution) -> anyhow::Result<()> {
        let volume = self
            .deps
            .volumes
            .get_volume(harness.working_volume_id)
            .await?;
        let execution_id = ExecutionId(harness.id.0);
        let mount_point = PathBuf::from(&harness.profile.workdir);
        self.deps.volume_registry.mark_harness(execution_id);
        self.deps.volume_registry.register(VolumeRegistration {
            volume_id: volume.id,
            execution_id,
            workflow_execution_id: None,
            run_repository: None,
            container_uid: 1000,
            container_gid: 1000,
            policy: FsalAccessPolicy::for_step_volume(false),
            remote_path: volume
                .to_mount(mount_point.clone(), AccessMode::ReadWrite)
                .remote_path,
            mount_point,
        });
        Ok(())
    }

    /// The child's container, as the step runner runs it.
    fn step_config(
        &self,
        harness: &HarnessExecution,
        network: &NetworkPolicy,
        endpoint: RunEndpoint,
        timeout: Duration,
    ) -> ContainerStepConfig {
        let profile = &harness.profile;
        let mut env: HashMap<String, String> = profile.env.clone().into_iter().collect();
        for key in ["NO_PROXY", "no_proxy"] {
            env.entry(key.to_string())
                .or_insert_with(|| network.no_proxy());
        }
        let limits = profile.resources.as_ref();
        ContainerStepConfig {
            name: profile.name.clone(),
            image: harness.image.clone(),
            image_pull_policy: ImagePullPolicy::IfNotPresent,
            entrypoint: None,
            command: profile.command_for(&harness.task),
            stdin: matches!(profile.task, TaskDelivery::Stdin)
                .then(|| SensitiveBytes::new(harness.task.as_bytes())),
            env,
            workdir: Some(profile.workdir.clone()),
            volumes: vec![ContainerVolumeMount {
                name: harness.working_volume_id.0.to_string(),
                mount_path: profile.workdir.clone(),
                read_only: false,
            }],
            resources: Some(ContainerResources {
                cpu: limits.and_then(|r| r.cpu),
                memory: limits.and_then(|r| r.memory.clone()),
                timeout: Some(timeout),
            }),
            registry_credentials: None,
            tenant_id: Some(harness.tenant_id.clone()),
            execution_id: ExecutionId(harness.id.0),
            state_name: state_name(),
            read_only_root_filesystem: false,
            run_as_user: Some(profile.run_as_user.clone()),
            network_mode: None,
            run_endpoint: Some(endpoint),
            workflow_execution_id: None,
            files: match &profile.task {
                TaskDelivery::File { path } => vec![ContainerStepFile {
                    path: path.clone(),
                    content: harness.task.clone().into_bytes(),
                    mode: 0o644,
                }],
                TaskDelivery::Stdin | TaskDelivery::Argument => Vec::new(),
            },
            restore: Vec::new(),
            collect: Vec::new(),
            // It says what it used on its last line.
            output: KeptOutput::both_ends(),
        }
    }

    /// End the child: its registration and its networks go, then its record
    /// is ended. Its volume stays until it expires.
    async fn finish(&self, harness: &HarnessExecution, outcome: HarnessOutcome) {
        let execution_id = ExecutionId(harness.id.0);
        self.deps.volume_registry.deregister_execution(execution_id);
        self.deps.volume_registry.end_harness(execution_id);
        if let Some(networks) = &self.deps.networks {
            networks.end_run(harness.id.0).await;
        }
        match self.deps.harnesses.end(harness.id, &outcome).await {
            Ok(true) => info!(
                harness_id = %harness.id,
                state = outcome.state.as_str(),
                exit_code = ?outcome.exit_code,
                error = ?outcome.error,
                "a harness child ended"
            ),
            Ok(false) => warn!(harness_id = %harness.id, "a harness child had already ended"),
            Err(e) => {
                warn!(harness_id = %harness.id, error = %e, "a harness child's end was not recorded")
            }
        }
    }

    async fn remove_volume(&self, harness: &HarnessExecution) {
        if let Err(e) = self
            .deps
            .volumes
            .delete_volume(harness.working_volume_id)
            .await
        {
            warn!(harness_id = %harness.id, volume_id = %harness.working_volume_id, error = %e, "the volume of a harness child that did not start was not removed");
        }
    }
}

/// The state a harness child's container is run as: a harness child is not
/// a workflow's state, and its events name its kind.
fn state_name() -> StateName {
    StateName::new(HARNESS_KIND).expect("the kind is not empty")
}

/// How `harness` ended, from what the step runner answered.
fn outcome_of(
    harness: &HarnessExecution,
    result: Result<ContainerStepResult, ContainerStepError>,
) -> HarnessOutcome {
    match result {
        Ok(result) => HarnessOutcome::exited(
            result.exit_code,
            HarnessUsage {
                wall_ms: Some(result.duration_ms),
                tokens: harness.profile.usage.read(&result.stdout),
            },
        ),
        Err(e) => HarnessOutcome::failed(e.to_string()),
    }
}

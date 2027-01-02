// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Start Workflow Execution Use Case
//!
//! Application service for starting workflow executions with Temporal.
//!
//! # DDD Pattern: Application Service
//!
//! - **Layer:** Application
//! - **Responsibility:** Orchestrate workflow execution startup
//! - **Collaborators:**
//!   - Domain: Workflow, WorkflowExecution aggregates
//!   - Infrastructure: WorkflowRepository, WorkflowExecutionRepository, TemporalClient, EventBus
//!
//! # Architecture
//!
//! - **Layer:** Application Layer
//! - **Purpose:** Implements internal responsibilities for start workflow execution

use crate::application::edge::run_placement::{
    say_hosted_instead, NoRunner, RunPlaces, WaitingPlace, EDGE_RUN_MEMBER_INPUT_KEY, HOSTED_AFTER,
    HOSTED_INSTEAD_INPUT_KEY, LOOKS_BEFORE_READING_AGAIN, LOOK_EVERY, NONE_CONNECTED, NOT_STARTED,
    WAITING_AT_MOST, WAITS_AT_MOST,
};
use crate::application::git_repo_service::{
    Cloning, NamedRepositories, RunHoldGuard, RunRepositoryError,
};
use crate::application::ports::WorkflowEnginePort;
use crate::application::run_start::Starting;
use crate::application::stimulus_router::StartHold;
use crate::application::work_apart;
use crate::domain::edge::Enrolment;
use crate::domain::execution::ExecutionId;
use crate::domain::git_repo::RunRepository;
use crate::domain::iam::UserIdentity;
use crate::domain::proposed_run::{carries_lane_code, is_proposed, HeldRun};
use crate::domain::rate_limit::{
    RateLimitEnforcer, RateLimitExceeded, RateLimitPolicy, RateLimitPolicyResolver,
    RateLimitResourceType, RateLimitScope,
};
use crate::domain::repository::{ArchivedTarget, WorkflowExecutionRepository, WorkflowRepository};
use crate::domain::run_start::{RunStarts, StartPhase};
use crate::domain::runner_choice::{
    named_machine, run_on, runs_on, what_not_carried, RunsOn, NAMED_MACHINE_INPUT_KEY,
};
use crate::domain::shared_kernel::NodeId;
use crate::domain::tenant::TenantId;
use crate::domain::tenant_schema::check_tenant_value;
use crate::domain::workflow::{
    Workflow, WorkflowExecution, WorkflowId, WorkflowScope, WorkflowStatus,
};
use crate::infrastructure::event_bus::EventBus;
use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::Utc;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tracing::error;

/// How often a run whose repository is being cloned is looked at, to see
/// whether it was ended meanwhile.
const LOOK_AT_A_CLONING_RUN_EVERY: Duration = Duration::from_secs(2);

/// Why a run that was ended before it had its runner is not started.
const ENDED_AS_IT_WAITED: &str = "This run was ended while it waited for its runner.";

/// Workflow execution start request
#[derive(Debug, Clone, serde::Deserialize)]
pub struct StartWorkflowExecutionRequest {
    /// Workflow ID to execute
    pub workflow_id: String,

    /// Input context/parameters for workflow
    pub input: serde_json::Value,

    /// Optional blackboard seed: key-value context forwarded to the TypeScript worker at startup.
    /// Values are included in the `StartWorkflowExecution` Temporal payload and accessible
    /// inside the worker via Handlebars templates (e.g. `{{blackboard.judges}}`).
    /// Rust does not mutate the blackboard during workflow execution.
    pub blackboard: Option<serde_json::Value>,

    /// Optional version qualifier for workflow resolution. When set, the workflow is
    /// looked up by name **and** version rather than name alone.
    #[serde(default)]
    pub version: Option<String>,

    #[serde(default)]
    pub tenant_id: Option<TenantId>,

    /// Security context name resolved from the calling agent's SEAL session (ADR-083).
    /// Propagated so the workflow engine can enforce the same security boundary on
    /// child agent executions spawned within workflow states.
    #[serde(default)]
    pub security_context_name: Option<String>,

    /// Optional intent string passed as a top-level field in the Temporal workflow
    /// input (sibling of `input`, not nested inside it).  The TypeScript worker
    /// destructures `GenericWorkflowInput` as `{ intent, ...inputFields }`.
    #[serde(default)]
    pub intent: Option<String>,

    /// The workload starting the run (AEGIS ADR-164 W9), from the attested
    /// SEAL session the start was called on; never read from a request
    /// body. Recorded on the run with its kind, and carried to every agent
    /// state it runs.
    #[serde(skip)]
    pub workload_initiator: Option<crate::domain::workload_identity_exchange::WorkloadInitiator>,

    /// The SEAL envelope that called the start (AEGIS ADR-167 D1), from the
    /// verified envelope only; never read from a request body. Kept on the
    /// run's start record.
    #[serde(skip)]
    pub seal_attestation: Option<crate::domain::seal_session::SealStartAttestation>,

    /// The scopes of the API key that starts the run (aa ITEM-417), from the
    /// call's own scope; never read from a request body. Kept on the run's
    /// record and carried to everything it starts. `None` for a run no key
    /// starts.
    #[serde(skip)]
    pub key_scopes: Option<Vec<String>>,
}

/// Started workflow execution response
#[derive(Debug, Clone, serde::Serialize)]
pub struct StartedWorkflowExecution {
    pub execution_id: String,
    pub workflow_id: String,
    /// The version started, `<name>@<version>` (AEGIS ADR-173 D7, U4).
    pub workflow: String,
    /// Empty while the run is `pending`.
    pub temporal_run_id: String,
    /// `running`, or `pending` for a run that is accepted and starts by
    /// itself once its runner is free or its repository is cloned.
    pub status: String,
    pub started_at: chrono::DateTime<chrono::Utc>,
}

/// Start Workflow Execution Use Case
#[async_trait]
pub trait StartWorkflowExecutionUseCase: Send + Sync {
    async fn start_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        request: StartWorkflowExecutionRequest,
        identity: Option<&UserIdentity>,
    ) -> Result<StartedWorkflowExecution>;

    /// Starts a run under an idempotency key (AEGIS ADR-173, Update of
    /// 2026-12-23): as the execution `claim` names, passing `claim.launch`
    /// straight before the engine is asked to start it.
    async fn start_held_for_tenant(
        &self,
        tenant_id: &TenantId,
        request: StartWorkflowExecutionRequest,
        identity: Option<&UserIdentity>,
        _claim: &StartHold,
    ) -> Result<StartedWorkflowExecution> {
        self.start_execution_for_tenant(tenant_id, request, identity)
            .await
    }

    /// Whether the engine holds the run of `execution_id`; an error when it
    /// cannot say. A run it holds is linked to its execution, which a start
    /// that died may have left undone.
    async fn started_run(&self, _tenant_id: &TenantId, _execution_id: ExecutionId) -> Result<bool> {
        anyhow::bail!("this service cannot say whether a run started")
    }

    /// The refusal a new run or schedule naming `workflow_id` (and
    /// `version`) would be answered with when the row it resolves to is
    /// archived (AEGIS ADR-148, A10); `None` when it resolves to an active
    /// row or to none.
    async fn archived_target(
        &self,
        _tenant_id: &TenantId,
        _workflow_id: &str,
        _version: Option<&str>,
    ) -> Result<Option<ArchivedTarget>> {
        Ok(None)
    }

    /// Start a workflow execution
    ///
    /// # Arguments
    ///
    /// * `request` - Start execution request with workflow_id and input
    ///
    /// # Returns
    ///
    /// Started execution metadata with Temporal run_id
    ///
    /// # Errors
    ///
    /// - WorkflowNotFound: Specified workflow_id doesn't exist
    /// - TemporalError: Temporal server unavailable
    /// - PersistenceError: Database save failed
    async fn start_execution(
        &self,
        request: StartWorkflowExecutionRequest,
    ) -> Result<StartedWorkflowExecution> {
        // ADR-097 footgun #4: refuse to silently fall back to
        // `TenantId::consumer()` when the request omits a tenant. The
        // caller must either supply a tenant explicitly (the
        // authenticated path) or use `start_execution_for_tenant` with a
        // deliberate `TenantId::system()` (system-initiated path —
        // operator dashboards, internal cron, system agents). Silent
        // fallback to consumer was leaking system executions into the
        // shared consumer tenant.
        let tenant_id = request.tenant_id.clone().ok_or_else(|| {
            anyhow::anyhow!(
                "StartWorkflowExecutionRequest.tenant_id is required: \
                 caller must supply an explicit tenant or invoke \
                 start_execution_for_tenant directly with TenantId::system() \
                 for system-initiated workflows"
            )
        })?;
        self.start_execution_for_tenant(&tenant_id, request, None)
            .await
    }
}

/// Standard implementation of StartWorkflowExecutionUseCase
pub struct StandardStartWorkflowExecutionUseCase {
    workflow_repository: Arc<dyn WorkflowRepository>,
    execution_repository: Arc<dyn WorkflowExecutionRepository>,
    workflow_engine: Arc<tokio::sync::RwLock<Option<Arc<dyn WorkflowEnginePort>>>>,
    event_bus: Arc<EventBus>,
    /// What each run is charged through (ADR-072); unset, no run is counted.
    run_charges: Option<RunCharges>,
    /// Where a workflow run's repositories are prepared (AEGIS ADR-136 G3
    /// to G5). Set once at the composition root via `set_repositories()`;
    /// unset, a start that names repositories is refused.
    run_repositories:
        std::sync::OnceLock<Arc<dyn crate::application::git_repo_service::RunRepositories>>,
    /// Where a start reads the profile its input names (AEGIS ADR-140 D6).
    /// Set once at the composition root via `set_profiles()`; unset, a
    /// start that names a profile is refused.
    run_profiles: std::sync::OnceLock<Arc<dyn crate::application::profile_service::RunProfiles>>,
    /// Where a workflow run's Carbon Forge trees are materialized (AEGIS
    /// ADR-147 C4). Set once at the composition root via `set_trees()`;
    /// unset, a start that names trees is refused.
    run_trees: std::sync::OnceLock<Arc<dyn crate::domain::run_tree::RunTrees>>,
    /// Mints a run's execution token at its start (AEGIS ADR-147 Update
    /// `execution-token-2026-10-17` X2): the same service as `run_trees`,
    /// set with it by `set_trees()`.
    execution_tokens: std::sync::OnceLock<Arc<dyn crate::domain::execution_token::ExecutionTokens>>,
    /// Where a run no person started reads its tenant's tier context (AEGIS
    /// ADR-169 D2). Set once at the composition root via
    /// `set_run_contexts()`; unset, such a run off the system tenant is
    /// refused.
    run_contexts: std::sync::OnceLock<Arc<dyn crate::application::run_context::TenantRunContexts>>,
    /// Where a run is on record while it starts (zaru ITEM-2054). Set once
    /// at the composition root via `set_run_starts()`; unset, a run is on
    /// record once its repositories and trees are prepared.
    run_starts: std::sync::OnceLock<Arc<dyn RunStarts>>,
    /// This use case itself, which a run whose repository is being cloned is
    /// started by after its start was answered. Set with `run_starts`: such a
    /// run is on record while it waits.
    me: std::sync::OnceLock<std::sync::Weak<Self>>,
    /// The room the servers have for steps (AEGIS ADR-152, Update
    /// `steps-by-size-2026-12-23`, P4). Set once at the composition root via
    /// `set_step_rooms()`; unset, no run is refused for its steps' size.
    step_rooms: std::sync::OnceLock<Arc<crate::application::step_room::StepRooms>>,
    /// Whose Carbon pipelines this node runs (`spec.carbon_pipelines`). Set
    /// once at the composition root via `set_carbon_pipelines()`; unset,
    /// every workspace's.
    carbon_pipelines: std::sync::OnceLock<crate::domain::carbon_pipelines::CarbonPipelines>,
    /// Where a run whose steps name a runner is placed (DEC-117 clause 10),
    /// and this use case itself, which a waiting run is started by. Set once
    /// at the composition root via `set_run_places()`; unset, such a run is
    /// refused.
    run_places: std::sync::OnceLock<(RunPlaces, std::sync::Weak<Self>)>,
    /// The registry a start reads its tenant's status in (ADR-073 §6). Set
    /// once at the composition root via `set_tenants()`; unset, as on a node
    /// with no database, no tenant is suspended.
    tenants: std::sync::OnceLock<Arc<dyn crate::domain::repository::TenantRepository>>,
}

/// The machines a run may be placed on, found at its start.
struct Placing<'a> {
    places: &'a RunPlaces,
    starts: Arc<StandardStartWorkflowExecutionUseCase>,
    runs_on: RunsOn,
    found: Vec<Enrolment>,
    /// Its place among the runs that wait, should it have to.
    place: WaitingPlace,
}

/// Where a run whose steps name a runner goes.
enum Place<'a> {
    /// To one of these machines, once one is free.
    Runner(Placing<'a>),
    /// To our servers at once. Its record keeps this, which says why.
    OurServers(serde_json::Value),
}

/// What the wait of a run for its runner ended with.
enum Free {
    Runner(Enrolment),
    /// Our servers take the run, for this reason.
    OurServers(String),
}

/// The refusal of a start because of `why`, with nothing on record.
fn not_placed(why: String) -> anyhow::Error {
    crate::domain::execution::ExecutionError::Refused(format!("{why}; {NOT_STARTED}")).into()
}

/// Where a run for `on` goes that is given no machine because of `why`: to our
/// servers where its pipeline allows that, else nowhere.
fn without_a_runner<'a>(on: &RunsOn, why: String) -> Result<Option<Place<'a>>> {
    if !on.or_hosted {
        return Err(not_placed(why));
    }
    let said = say_hosted_instead(on, &why, Utc::now());
    Ok(Some(Place::OurServers(said)))
}

/// A run that is on record and waits for its runner.
struct WaitingRun {
    tenant_id: TenantId,
    request: StartWorkflowExecutionRequest,
    identity: Option<UserIdentity>,
    charge: StartCharge,
    accepted: Accepted,
    starting: Starting,
    runs_on: RunsOn,
    /// The machines it may run on, as they were read last.
    found: Vec<Enrolment>,
    place: WaitingPlace,
}

/// A run that is on record and waits until its repositories are cloned.
struct CloningRun {
    tenant_id: TenantId,
    request: StartWorkflowExecutionRequest,
    identity: Option<UserIdentity>,
    charge: StartCharge,
    accepted: Accepted,
    starting: Starting,
    cloning: Cloning,
}

/// A run whose request passed every check that needs nothing prepared.
struct Accepted {
    workflow: Workflow,
    execution_id: ExecutionId,
    /// The run's input as it is kept, with its profiles resolved.
    input: serde_json::Value,
    /// Its input as the workflow engine is given it.
    engine_input: serde_json::Value,
    blackboard: Option<HashMap<String, serde_json::Value>>,
    connections_dropped: Vec<crate::domain::execution::DroppedConnection>,
    /// The context the run is recorded under, or why it has none.
    context: Result<String, String>,
    /// The edge host the run has taken; `None` for a run on our servers.
    edge: Option<Enrolment>,
    /// The run's repositories once each is a binding; `None` until its start
    /// has named them. They are cloned by the time the run is prepared.
    repositories: Option<Vec<RunRepository>>,
}

/// Whether `input` says that the run's files are a fork's. What does not read
/// as a no is a yes.
fn says_fork(input: &serde_json::Value) -> bool {
    use crate::domain::execution_token::CARBON_PIPELINE_INPUT_KEY;
    let said = input
        .get(CARBON_PIPELINE_INPUT_KEY)
        .and_then(|pipeline| pipeline.get("from_fork"));
    !matches!(
        said,
        None | Some(serde_json::Value::Null | serde_json::Value::Bool(false))
    )
}

/// Write into `input` that `member` holds the run, whose steps go there.
fn held_by(member: NodeId, input: &mut serde_json::Value) {
    write_own(
        EDGE_RUN_MEMBER_INPUT_KEY,
        serde_json::json!(member.0),
        input,
    );
}

/// Write `value` into a run's `input` under `key`, which is core's own.
fn write_own(key: &str, value: serde_json::Value, input: &mut serde_json::Value) {
    if !input.is_object() {
        // As the workflow engine is given an input that is no object.
        let given = input.take();
        *input = match given {
            serde_json::Value::Null => serde_json::json!({}),
            given => serde_json::json!({ "input": given }),
        };
    }
    input[key] = value;
}

/// The workflows that `workflow` starts, each with the state that does, by
/// the state's name. One named by a template is known only when it runs.
fn children_of(workflow: &Workflow) -> Vec<(crate::domain::workflow::StateName, String)> {
    use crate::domain::workflow::StateKind;
    let states = workflow.spec.states.iter();
    let mut children: Vec<_> = states
        .filter_map(|(name, state)| match &state.kind {
            StateKind::Subworkflow { workflow_id, .. } if !workflow_id.contains("{{") => {
                Some((name.clone(), workflow_id.clone()))
            }
            _ => None,
        })
        .collect();
    children.sort_by(|(a, _), (b, _)| a.as_str().cmp(b.as_str()));
    children
}

impl StandardStartWorkflowExecutionUseCase {
    /// The row a run naming `workflow_id` (and `version`) resolves to: a
    /// UUID names the tenant's row or a built-in's global row, as the
    /// Postgres repository reads it; a name and version name that row in any
    /// status; a name alone names the active row (AEGIS ADR-148).
    async fn resolve_workflow(
        &self,
        tenant_id: &TenantId,
        workflow_id: &str,
        version: Option<&str>,
    ) -> Result<Option<Workflow>> {
        if let Ok(uuid) = uuid::Uuid::parse_str(workflow_id) {
            let id = WorkflowId::from_uuid(uuid);
            self.workflow_repository
                .find_by_id_visible(tenant_id, id)
                .await
                .map(|found| {
                    found.filter(|w| w.tenant_id == *tenant_id || w.scope == WorkflowScope::Global)
                })
        } else if let Some(version) = version {
            self.workflow_repository
                .resolve_by_name_and_version(tenant_id, workflow_id, version)
                .await
        } else {
            self.workflow_repository
                .resolve_by_name(tenant_id, workflow_id)
                .await
        }
        .context("Failed to query workflow repository")
    }

    /// The refusal of an archived `workflow`, naming its name's active
    /// version (AEGIS ADR-148, A10); `None` for an active row.
    async fn archived_refusal(
        &self,
        tenant_id: &TenantId,
        workflow: &Workflow,
    ) -> Result<Option<ArchivedTarget>> {
        if workflow.status != WorkflowStatus::Archived {
            return Ok(None);
        }
        let active_version = self
            .workflow_repository
            .resolve_by_name(tenant_id, &workflow.metadata.name)
            .await
            .context("Failed to query workflow repository")?
            .and_then(|w| w.metadata.version.clone());
        Ok(Some(ArchivedTarget::workflow(workflow, active_version)))
    }

    const RESERVED_BLACKBOARD_KEYS: [&'static str; 7] = [
        "instruction",
        "input",
        "iteration_number",
        "previous_error",
        "context",
        "workflow",
        crate::domain::run_tree::TREE_BLACKBOARD_KEY,
    ];

    pub fn new(
        workflow_repository: Arc<dyn WorkflowRepository>,
        execution_repository: Arc<dyn WorkflowExecutionRepository>,
        workflow_engine: Arc<tokio::sync::RwLock<Option<Arc<dyn WorkflowEnginePort>>>>,
        event_bus: Arc<EventBus>,
    ) -> Self {
        Self {
            workflow_repository,
            execution_repository,
            workflow_engine,
            event_bus,
            run_charges: None,
            run_repositories: std::sync::OnceLock::new(),
            run_profiles: std::sync::OnceLock::new(),
            run_trees: std::sync::OnceLock::new(),
            execution_tokens: std::sync::OnceLock::new(),
            run_contexts: std::sync::OnceLock::new(),
            run_starts: std::sync::OnceLock::new(),
            me: std::sync::OnceLock::new(),
            step_rooms: std::sync::OnceLock::new(),
            carbon_pipelines: std::sync::OnceLock::new(),
            run_places: std::sync::OnceLock::new(),
            tenants: std::sync::OnceLock::new(),
        }
    }

    /// Start no run in a tenant that `tenants` holds as suspended (ADR-073
    /// §6) or deleted. Wired once at startup.
    pub fn set_tenants(&self, tenants: Arc<dyn crate::domain::repository::TenantRepository>) {
        // OnceLock silently ignores a second set; it is wired once at startup.
        let _ = self.tenants.set(tenants);
    }

    /// Refuse a start in a suspended or deleted tenant, whatever asks for it.
    /// The status is read each time; one that cannot be read starts nothing.
    async fn refuse_suspended(&self, tenant_id: &TenantId) -> Result<()> {
        let Some(tenants) = self.tenants.get() else {
            return Ok(());
        };
        let closed = crate::application::tenant_standing::closed_now(tenants.as_ref(), tenant_id)
            .await
            .context("The workspace's status could not be read, so the run was not started")?;
        if let Some(message) = closed {
            return Err(
                crate::domain::execution::ExecutionError::Refused(message.to_string()).into(),
            );
        }
        Ok(())
    }

    /// Place a run whose steps name a runner through `places` (DEC-117 clause
    /// 10). Wired once at startup, on a server that holds edge runs.
    pub fn set_run_places(self: &Arc<Self>, places: RunPlaces) {
        // OnceLock silently ignores a second set; it is wired once at startup.
        let _ = self.run_places.set((places, Arc::downgrade(self)));
    }

    /// Where the run `request` starts goes, or `None` when its steps name no
    /// runner. Whatever keeps it off every machine is found here, before
    /// anything is on record: it refuses the run, or sends it to our servers
    /// where its pipeline allows that (ADR-117, Update of 2027-01-02).
    async fn placing(
        &self,
        tenant_id: &TenantId,
        workflow: &Workflow,
        request: &StartWorkflowExecutionRequest,
        identity: Option<&UserIdentity>,
    ) -> Result<Option<Place<'_>>> {
        use crate::domain::run_tree::TREES_INPUT_KEY;
        if let Some(why) = self.child_on_a_runner(tenant_id, workflow).await? {
            return Err(not_placed(why));
        }
        let named = named_machine(&request.input).map_err(not_placed)?;
        let Some(runs_on) = run_on(&workflow.spec, named).map_err(not_placed)? else {
            return Ok(None);
        };
        // A run that waits is on record, so a server that keeps no starts
        // places none.
        let keeps_starts = self.run_starts.get().is_some();
        let places = self.run_places.get().filter(|_| keeps_starts);
        let places = places.and_then(|(places, me)| Some((places, me.upgrade()?)));
        let Some((places, starts)) = places else {
            let why = "This server places no run on an edge host";
            return without_a_runner(&runs_on, why.to_string());
        };
        // A run that another run starts has that run's workload, so its claims
        // speak for this one too, and its input does not.
        let workload = request.workload_initiator.as_ref();
        if workload.is_none() && workload_started(identity) {
            return Err(not_placed(
                "The run does not name the workload that starts it, so where its files come from is not known"
                    .to_string(),
            ));
        }
        let from_fork = workload.and_then(|workload| workload.signed_from_fork());
        let input = &request.input;
        if says_fork(input) || from_fork == Some(true) {
            let why = "The files of this run are a fork's, and a fork's code is run on no runner";
            return without_a_runner(&runs_on, why.to_string());
        }
        let of_no_fork = workload.is_some_and(|workload| workload.on_a_lane_of_no_fork());
        // A proposed run is a lane's, also where it names none.
        let of_a_lane = is_proposed(input) || carries_lane_code(input, workload);
        if of_a_lane && !of_no_fork {
            let why = "A lane's run is run on a runner only when Carbon Forge signed that the lane is no fork's, and nothing says so for this one";
            return without_a_runner(&runs_on, why.to_string());
        }
        // A tree is read as the workload alone, whose grant Carbon Forge
        // checks against the lane the token is for.
        let has_trees = input.get(TREES_INPUT_KEY).is_some();
        if has_trees && carries_lane_code(input, None) && !workload_started(identity) {
            let why =
                "A run on a lane's files is run on a runner only when Carbon Forge started it";
            return without_a_runner(&runs_on, why.to_string());
        }
        let found = match places.runners.matching(tenant_id, workflow, &runs_on).await {
            Ok(found) => found,
            Err(NoRunner::NoneFits(why)) => return without_a_runner(&runs_on, why),
            Err(none) => return Err(not_placed(none.why())),
        };
        // Asked of a run that has a machine: our servers give a run all of it.
        if let Some(why) = what_not_carried(&workflow.spec) {
            return Err(not_placed(why));
        }
        let place = places.runners.place_to_wait(tenant_id).ok_or_else(|| {
            not_placed(format!(
                "{WAITING_AT_MOST} runs of this workspace wait for a runner already"
            ))
        })?;
        Ok(Some(Place::Runner(Placing {
            places,
            starts,
            runs_on,
            found,
            place,
        })))
    }

    /// Why `workflow` is not started: a workflow it starts, or one that this
    /// one starts, is for a runner, and a child run is given none.
    async fn child_on_a_runner(
        &self,
        tenant_id: &TenantId,
        workflow: &Workflow,
    ) -> Result<Option<String>> {
        let mut children = children_of(workflow);
        let mut seen = std::collections::HashSet::new();
        let mut at = 0;
        while let Some((state, id)) = children.get(at).cloned() {
            at += 1;
            if !seen.insert(id.clone()) {
                continue;
            }
            // One that is not there fails at its state, as before.
            let Some(child) = self.resolve_workflow(tenant_id, &id, None).await? else {
                continue;
            };
            if !matches!(runs_on(&child.spec), Ok(None)) {
                return Ok(Some(format!(
                    "State {state} starts the workflow {}, whose steps are for a runner, and a run that another run starts is given none",
                    child.metadata.name
                )));
            }
            let further = children_of(&child).into_iter();
            children.extend(further.map(|(_, id)| (state.clone(), id)));
        }
        Ok(None)
    }

    /// Wait until `run` has its runner, then start it, or leave it failed
    /// with the reason.
    async fn start_when_free(self: Arc<Self>, run: WaitingRun) {
        let WaitingRun {
            tenant_id,
            request,
            identity,
            charge,
            mut accepted,
            starting,
            runs_on,
            found,
            place,
        } = run;
        let free = self
            .free_runner(&tenant_id, &accepted, &starting, &runs_on, found)
            .await;
        drop(place);
        let ready = match free {
            Ok(Free::Runner(edge)) => Ok(Some(edge)),
            Ok(Free::OurServers(why)) => {
                match self.refuse_unlisted_pipeline(&tenant_id, &request, identity.as_ref()) {
                    Ok(()) => self
                        .hand_to_our_servers(&runs_on, &why, &mut accepted)
                        .await
                        .map(|()| None),
                    Err(refused) => Err(refused),
                }
            }
            Err(error) => Err(error),
        };
        match ready {
            Ok(edge) => {
                starting.enter(StartPhase::Accepted);
                accepted.edge = edge;
                self.start_alone(tenant_id, request, identity, charge, accepted, starting)
                    .await;
            }
            Err(error) => leave_failed(&tenant_id, &error, starting, charge).await,
        }
    }

    /// Wait until the repositories of `run` are cloned, then start it, or
    /// leave it failed with the clone's own sentence (zaru ITEM-758).
    async fn start_when_cloned(self: Arc<Self>, run: CloningRun) {
        let CloningRun {
            tenant_id,
            request,
            identity,
            charge,
            accepted,
            starting,
            cloning,
        } = run;
        match cloned(cloning, &starting).await {
            Ok(()) => {
                self.start_alone(tenant_id, request, identity, charge, accepted, starting)
                    .await;
            }
            Err(error) => leave_failed(&tenant_id, &error, starting, charge).await,
        }
    }

    /// Start the run `accepted`, whose start was answered before, or leave it
    /// failed with the reason.
    async fn start_alone(
        &self,
        tenant_id: TenantId,
        request: StartWorkflowExecutionRequest,
        identity: Option<UserIdentity>,
        mut charge: StartCharge,
        accepted: Accepted,
        mut starting: Starting,
    ) {
        // Its tenant may have been suspended while it waited.
        let started = match self.refuse_suspended(&tenant_id).await {
            Ok(()) => {
                self.start_accepted(
                    &tenant_id,
                    request,
                    identity.as_ref(),
                    &mut charge,
                    accepted,
                    Some(&mut starting),
                    None,
                )
                .await
            }
            Err(refused) => Err(refused),
        };
        match started {
            Ok(_) => charge.settle().await,
            Err(error) => leave_failed(&tenant_id, &error, starting, charge).await,
        }
    }

    /// Note on `accepted`, which waited for `runs_on`, that it starts on our
    /// servers because of `why`. Refused where none of them could hold one of
    /// its steps, as any hosted run is.
    async fn hand_to_our_servers(
        &self,
        runs_on: &RunsOn,
        why: &str,
        accepted: &mut Accepted,
    ) -> Result<()> {
        if let Some(rooms) = self.step_rooms.get() {
            if let Some(sentence) = rooms.refuse_start(&accepted.workflow).await {
                return Err(crate::domain::execution::ExecutionError::Refused(sentence).into());
            }
        }
        let said = say_hosted_instead(runs_on, why, Utc::now());
        write_own(HOSTED_INSTEAD_INPUT_KEY, said, &mut accepted.input);
        Ok(())
    }

    /// Whether `run` is on record with a machine, or `None` where its record
    /// could not be read. One it asked for may be its own although the answer
    /// was lost.
    async fn has_a_machine(&self, tenant_id: &TenantId, run: ExecutionId) -> Option<bool> {
        let runs = &self.execution_repository;
        let record = runs.find_by_id_for_tenant(tenant_id, run).await;
        Some(record.ok()??.edge_id.is_some())
    }

    /// The runner `accepted` has taken, once one was on and free, or that our
    /// servers take it, once none fits any more or none was on for
    /// [`HOSTED_AFTER`], where its pipeline allows that; an error when it was
    /// ended, has waited too long, or has no runner any more. The runs that
    /// wait here ask for a machine one at a time, so many of them ask the
    /// database no more often than one; `found` are the machines as they were
    /// read last.
    async fn free_runner(
        &self,
        tenant_id: &TenantId,
        accepted: &Accepted,
        starting: &Starting,
        runs_on: &RunsOn,
        mut found: Vec<Enrolment>,
    ) -> Result<Free> {
        let refused = |why: String| {
            anyhow::Error::new(crate::domain::execution::ExecutionError::Refused(why))
        };
        let (places, _) = self.run_places.get().context("no runner can be taken")?;
        let runners = &places.runners;
        let (workflow, run) = (&accepted.workflow, accepted.execution_id);
        let until = tokio::time::Instant::now() + WAITS_AT_MOST;
        let mut last_on = tokio::time::Instant::now();
        let mut looks_before_reading = 0;
        loop {
            tokio::time::sleep(LOOK_EVERY).await;
            let mut read_again = looks_before_reading == 0;
            let to_ask_for = runners.to_ask_for(&found);
            if read_again || !to_ask_for.is_empty() {
                // Read just before it asks: a machine may have been revoked or
                // turned off since.
                match runners.matching(tenant_id, workflow, runs_on).await {
                    Ok(now) => found = now,
                    Err(NoRunner::Unread(_)) => found.clear(),
                    Err(none) => {
                        let moves = runs_on.or_hosted && matches!(none, NoRunner::NoneFits(_));
                        let has_one = if moves {
                            self.has_a_machine(tenant_id, run).await
                        } else {
                            Some(true)
                        };
                        match has_one {
                            Some(false) if starting.over().await => {
                                return Err(refused(ENDED_AS_IT_WAITED.to_string()));
                            }
                            Some(false) => return Ok(Free::OurServers(none.why())),
                            // A run that was given the machine that is gone
                            // is not moved.
                            Some(true) => {
                                return Err(refused(format!(
                                    "{}; the run was not started, and it is not run hosted instead",
                                    none.why()
                                )));
                            }
                            // Its record is read again at the next look.
                            None => found.clear(),
                        }
                    }
                }
                let mut asks = to_ask_for;
                asks.retain(|edge| found.contains(edge));
                let runs = self.execution_repository.as_ref();
                match runners.claim(runs, tenant_id, run, &asks).await {
                    Ok(Some(edge)) => return Ok(Free::Runner(edge)),
                    // The machine is busy, or this run was ended and keeps
                    // the others from asking.
                    Ok(None) => read_again |= !asks.is_empty(),
                    Err(error) => {
                        tracing::warn!(execution_id = %run, %error, "a waiting run could not ask for its runner; it asks again");
                    }
                }
            }
            // Machines that could not be read are not taken for off.
            if found.is_empty() || runners.any_on(&found) {
                last_on = tokio::time::Instant::now();
            }
            if read_again {
                if starting.over().await {
                    return Err(refused(ENDED_AS_IT_WAITED.to_string()));
                }
                let hosted = runs_on.or_hosted && last_on.elapsed() >= HOSTED_AFTER;
                if hosted && self.has_a_machine(tenant_id, run).await == Some(false) {
                    return Ok(Free::OurServers(NONE_CONNECTED.to_string()));
                }
                looks_before_reading = LOOKS_BEFORE_READING_AGAIN;
            }
            looks_before_reading -= 1;
            if tokio::time::Instant::now() >= until {
                return Err(refused(format!(
                    "This run waited 24 hours for {}, which was off or busy; the run was not started, and it is not run hosted instead",
                    runs_on.said()
                )));
            }
        }
    }

    /// Keep each run on record from its acceptance on, with what its start
    /// is doing in `starts` (zaru ITEM-2054). Wired once at startup.
    pub fn set_run_starts(self: &Arc<Self>, starts: Arc<dyn RunStarts>) {
        // OnceLock silently ignores a second set; the store is wired once at startup.
        let _ = self.me.set(Arc::downgrade(self));
        let _ = self.run_starts.set(starts);
    }

    /// The record of the run `id` of `workflow` with `input`, under the
    /// security context `context`.
    fn run_record(
        workflow: &Workflow,
        id: ExecutionId,
        input: serde_json::Value,
        context: String,
        identity: Option<&UserIdentity>,
        request: &StartWorkflowExecutionRequest,
    ) -> WorkflowExecution {
        let mut run = WorkflowExecution::new(workflow, id, input, context);
        // The person who started it, never a service account: the agents its
        // states run act for this person (AEGIS ADR-132's Update, G2).
        run.initiating_user_sub = crate::application::execution::person_sub(identity);
        // With the person, what kind of person (AEGIS security-audits/015,
        // so a state's manifest naming the tenant users' context is judged
        // by its starter), from the authenticated caller only, and the
        // workload that started the run, from its attested session only,
        // never from the input (AEGIS ADR-164 W9).
        run.initiating_identity_kind = crate::application::execution::person_kind(identity);
        run.workload_initiator = request.workload_initiator.clone().filter(|_| {
            matches!(
                run.initiating_identity_kind,
                Some(crate::domain::iam::IdentityKind::Workload { .. })
            )
        });
        // The SEAL envelope that started the run, from the verified call
        // only, never from the input (AEGIS ADR-167 D1; ADR-164 W6).
        run.seal_attestation = request.seal_attestation.clone();
        // The scopes of the key that started it, from the call only (aa
        // ITEM-417).
        run.key_scopes = request.key_scopes.clone();
        run
    }

    /// Materialize a workflow run's trees through `trees` (AEGIS ADR-147
    /// C4). Wired once at startup, after the tool invocation service exists.
    /// The same service mints and releases a run's execution token (AEGIS
    /// ADR-147 Update `execution-token-2026-10-17` X2).
    pub fn set_trees<T>(&self, trees: Arc<T>)
    where
        T: crate::domain::run_tree::RunTrees
            + crate::domain::execution_token::ExecutionTokens
            + 'static,
    {
        // OnceLock silently ignores a second set; the service is wired once at startup.
        let _ = self.execution_tokens.set(trees.clone());
        let _ = self.run_trees.set(trees);
    }

    /// AEGIS ADR-147 C2, ADR-149 C2: the trees a start names, parsed once,
    /// each named on a lane pinned to that lane's composition before the
    /// run's token is minted, so the mint, the tree and the run's record
    /// all hold the composition the start read. A release that Carbon Forge
    /// dispatched is pinned to the manifest it was sealed with (Carbon SCM
    /// R12.11a).
    async fn requested_trees(
        &self,
        tenant_id: &TenantId,
        identity: Option<&UserIdentity>,
        run: ExecutionId,
        input: &serde_json::Value,
    ) -> Result<Vec<crate::domain::run_tree::RunTree>> {
        use crate::domain::execution::ExecutionError;
        use crate::domain::run_tree::{parse_requested_trees, NO_TREE_SERVICE, TREES_INPUT_KEY};
        let refused = |sentence: String| anyhow::Error::new(ExecutionError::Refused(sentence));
        let requested = match input.get(TREES_INPUT_KEY) {
            None => return Ok(Vec::new()),
            Some(value) => parse_requested_trees(value).map_err(refused)?,
        };
        if requested
            .iter()
            .all(|tree| tree.lane.is_none() && tree.release.is_none())
        {
            return Ok(requested);
        }
        // AEGIS ADR-147 Update `issuer-mint-2026-12-22`: a run a workload
        // started has no binding to read its lane with before its token
        // exists. Its lane is pinned at the composition Carbon Forge
        // dispatched it at, which Carbon Forge checks against its own record
        // at the grant, and the granted token reads the lane again.
        if workload_started(identity) {
            let dispatch = crate::domain::execution_token::PipelineDispatch::of_input(input)
                .map_err(refused)?;
            return requested
                .into_iter()
                .map(|tree| dispatch.pin(tree).map_err(refused))
                .collect();
        }
        let Some(trees) = self.run_trees.get() else {
            return Err(refused(NO_TREE_SERVICE.to_string()));
        };
        let person = crate::application::execution::person_sub(identity);
        let contexts = crate::domain::execution::ExecutionContexts::from_value(
            input.get(crate::domain::execution::CONTEXTS_INPUT_KEY),
        );
        let mut pinned = Vec::with_capacity(requested.len());
        for tree in requested {
            pinned.push(
                trees
                    .pin_lane(tenant_id, person.as_deref(), run.0, &contexts, tree)
                    .await
                    .map_err(tree_error)?,
            );
        }
        Ok(pinned)
    }

    /// AEGIS ADR-147 Update `execution-token-2026-10-17` X2: a run naming a
    /// tree whose workflow declares a Carbon Forge reach (X1) is given its
    /// execution token before its tree is prepared, minted with the binding
    /// its `contexts` chose for Carbon Forge, for the tree's workspace and
    /// path, its own lane, the declared tools and a day. A refusal refuses
    /// the run with Carbon Forge's sentence, before anything is persisted;
    /// the run never starts on the binding's wider reach. The guard releases
    /// the token if the start fails after the mint.
    async fn mint_execution_token(
        &self,
        workflow: &Workflow,
        tenant_id: &TenantId,
        identity: Option<&UserIdentity>,
        run: ExecutionId,
        input: &serde_json::Value,
        requested: &[crate::domain::run_tree::RunTree],
    ) -> Result<ExecutionTokenGuard> {
        use crate::domain::execution::ExecutionError;
        use crate::domain::execution_token::declared_reach;
        use crate::domain::run_tree::NO_TREE_SERVICE;
        let unarmed = ExecutionTokenGuard { armed: None };
        let Some(tree) = requested.first() else {
            return self
                .mint_workspace_token(workflow, tenant_id, identity, run, input)
                .await;
        };
        let tokens = self.execution_tokens.get();
        let tree_server = tokens.and_then(|tokens| tokens.tree_server());
        let reach = declared_reach(workflow, tree_server.as_deref());
        if reach.is_empty() {
            return Ok(unarmed);
        }
        let Some(tokens) = tokens else {
            return Err(ExecutionError::Refused(NO_TREE_SERVICE.to_string()).into());
        };
        let reach: Vec<&str> = reach.iter().map(String::as_str).collect();
        let person = crate::application::execution::person_sub(identity);
        let contexts = crate::domain::execution::ExecutionContexts::from_value(
            input.get(crate::domain::execution::CONTEXTS_INPUT_KEY),
        );
        // ADR-167 D12, Update of 2026-12-21: a cut.prepared run is minted
        // for the candidate it checks.
        let candidate = crate::domain::execution_token::checked_candidate(input)
            .map_err(|sentence| anyhow::Error::new(ExecutionError::Refused(sentence)))?;
        let run_workflow = crate::domain::execution_token::RunWorkflow::of(workflow);
        // AEGIS ADR-147 Update `issuer-mint-2026-12-22`: a run a workload
        // started acts as the workload, with no person mapped (ADR-164
        // Updates, 2026-12-17), so no binding mints its token: Carbon Forge
        // grants it to the issuer, on the attestation of the pipeline run it
        // dispatched.
        let issued = workload_started(identity);
        let minted = match (issued, person.as_deref()) {
            (true, Some(workload)) => {
                let dispatch = crate::domain::execution_token::PipelineDispatch::of_input(input)
                    .map_err(|sentence| anyhow::Error::new(ExecutionError::Refused(sentence)))?;
                tokens
                    .grant_for_workload_run(
                        tenant_id,
                        workload,
                        run.0,
                        &run_workflow,
                        &dispatch,
                        tree,
                        candidate.as_deref(),
                        &reach,
                    )
                    .await
            }
            (_, person) => {
                tokens
                    .mint_for_run(
                        tenant_id,
                        person,
                        run.0,
                        &run_workflow,
                        &contexts,
                        tree,
                        candidate.as_deref(),
                        &reach,
                    )
                    .await
            }
        };
        minted.map_err(tree_error)?;
        Ok(ExecutionTokenGuard {
            armed: Some(ArmedExecutionToken {
                tokens: tokens.clone(),
                tenant_id: tenant_id.clone(),
                person,
                run: run.0,
                contexts,
                issued,
            }),
        })
    }

    /// AEGIS ADR-147 Update `run-without-a-tree-2026-12-31` W2, W7: a run a
    /// person started that names a Carbon Forge workspace and no tree, and
    /// whose workflow names a Carbon Forge tool, is given its execution
    /// token for that workspace and those tools alone, by the same mint. A
    /// refusal refuses the run with Carbon Forge's sentence. A run that names
    /// no workspace, whose workflow names no such tool, or that a workload
    /// started, is given none.
    async fn mint_workspace_token(
        &self,
        workflow: &Workflow,
        tenant_id: &TenantId,
        identity: Option<&UserIdentity>,
        run: ExecutionId,
        input: &serde_json::Value,
    ) -> Result<ExecutionTokenGuard> {
        use crate::domain::execution::ExecutionError;
        use crate::domain::execution_token::named_reach;
        use crate::domain::run_tree::{named_workspace, NO_WORKSPACE_SERVICE};
        let unarmed = ExecutionTokenGuard { armed: None };
        let Some(workspace) = named_workspace(input) else {
            return Ok(unarmed);
        };
        if workload_started(identity) {
            return Ok(unarmed);
        }
        let tokens = self.execution_tokens.get();
        let tree_server = tokens.and_then(|tokens| tokens.tree_server());
        let reach = named_reach(workflow, tree_server.as_deref());
        if reach.is_empty() {
            return Ok(unarmed);
        }
        let Some(tokens) = tokens else {
            return Err(ExecutionError::Refused(NO_WORKSPACE_SERVICE.to_string()).into());
        };
        let reach: Vec<&str> = reach.iter().map(String::as_str).collect();
        let person = crate::application::execution::person_sub(identity);
        let contexts = crate::domain::execution::ExecutionContexts::from_value(
            input.get(crate::domain::execution::CONTEXTS_INPUT_KEY),
        );
        let run_workflow = crate::domain::execution_token::RunWorkflow::of(workflow);
        tokens
            .mint_for_workspace_run(
                tenant_id,
                person.as_deref(),
                run.0,
                &run_workflow,
                &contexts,
                workspace,
                &reach,
            )
            .await
            .map_err(tree_error)?;
        Ok(ExecutionTokenGuard {
            armed: Some(ArmedExecutionToken {
                tokens: tokens.clone(),
                tenant_id: tenant_id.clone(),
                person,
                run: run.0,
                contexts,
                issued: false,
            }),
        })
    }

    /// AEGIS ADR-147 C2, C4: the trees a start names, by
    /// `[{workspace, path, revision | lane | release}]`, each materialized into the run's
    /// volume `tree` before its first agent, as the run's person, through
    /// the binding the run's `contexts` chose for Carbon Forge. The
    /// persisted input keeps each tree with its volume and the blob refs
    /// its files were verified against. A workflow whose every state is an
    /// Action needing only the tree's name (AEGIS ADR-149 C2,
    /// `ActionNeed::RunTreeRef`) has nothing materialized: each tree is kept
    /// as named, with no volume.
    async fn prepare_trees(
        &self,
        workflow: &Workflow,
        tenant_id: &TenantId,
        identity: Option<&UserIdentity>,
        run: ExecutionId,
        input: &mut serde_json::Value,
        requested: Vec<crate::domain::run_tree::RunTree>,
    ) -> Result<()> {
        use crate::domain::execution::ExecutionError;
        use crate::domain::run_tree::{NO_TREE_SERVICE, TREES_INPUT_KEY};
        use crate::domain::workflow::StateKind;
        if requested.is_empty() {
            return Ok(());
        }
        let materializes = workflow
            .spec
            .states
            .values()
            .any(|state| match &state.kind {
                StateKind::Action { action, args, .. } => action.needs_tree_files(args),
                _ => true,
            });
        if !materializes {
            if let serde_json::Value::Object(map) = input {
                map.insert(
                    TREES_INPUT_KEY.to_string(),
                    serde_json::to_value(&requested)?,
                );
            }
            return Ok(());
        }
        let Some(trees) = self.run_trees.get() else {
            return Err(ExecutionError::Refused(NO_TREE_SERVICE.to_string()).into());
        };
        let person = crate::application::execution::person_sub(identity);
        let contexts = crate::domain::execution::ExecutionContexts::from_value(
            input.get(crate::domain::execution::CONTEXTS_INPUT_KEY),
        );
        // AEGIS ADR-147 Update `issuer-mint-2026-12-22`: a workload's run
        // reads its tree with the token granted to the issuer alone.
        let filled = match (workload_started(identity), person.as_deref()) {
            (true, Some(workload)) => {
                trees
                    .materialize_for_issued_run(tenant_id, workload, run.0, requested)
                    .await
            }
            (_, person) => {
                trees
                    .materialize_for_run(tenant_id, person, run.0, &contexts, requested)
                    .await
            }
        };
        let filled = filled.map_err(tree_error)?;
        if let serde_json::Value::Object(map) = input {
            map.insert(TREES_INPUT_KEY.to_string(), serde_json::to_value(&filled)?);
        }
        Ok(())
    }

    /// Prepare a workflow run's repositories through `repositories` (AEGIS
    /// ADR-136 G3 to G5). Wired once at startup, after the git repository
    /// service exists.
    pub fn set_repositories(
        &self,
        repositories: Arc<dyn crate::application::git_repo_service::RunRepositories>,
    ) {
        // OnceLock silently ignores a second set; the service is wired once at startup.
        let _ = self.run_repositories.set(repositories);
    }

    /// Read a tenant's tier context, for a run no person started, through
    /// `contexts` (AEGIS ADR-169 D2). Wired once at startup.
    pub fn set_run_contexts(
        &self,
        contexts: Arc<dyn crate::application::run_context::TenantRunContexts>,
    ) {
        // OnceLock silently ignores a second set; the source is wired once at startup.
        let _ = self.run_contexts.set(contexts);
    }

    /// Refuse a run with a step no server could hold, as `rooms` knows the
    /// servers. Wired once at startup.
    pub fn set_step_rooms(&self, rooms: Arc<crate::application::step_room::StepRooms>) {
        let _ = self.step_rooms.set(rooms);
    }

    /// Run the Carbon pipelines of the workspaces `rule` names only. Wired
    /// once at startup.
    pub fn set_carbon_pipelines(&self, rule: crate::domain::carbon_pipelines::CarbonPipelines) {
        let _ = self.carbon_pipelines.set(rule);
    }

    /// Refuse the run that `identity` starts by `request` where it is a
    /// Carbon pipeline's whose workspace our servers do not run. Asked of a
    /// run that our servers are to hold.
    fn refuse_unlisted_pipeline(
        &self,
        tenant_id: &TenantId,
        request: &StartWorkflowExecutionRequest,
        identity: Option<&UserIdentity>,
    ) -> Result<()> {
        let Some(rule) = self.carbon_pipelines.get() else {
            return Ok(());
        };
        rule.admit(tenant_id, identity, request.workload_initiator.as_ref())
            .map_err(|why| crate::domain::execution::ExecutionError::Refused(why).into())
    }

    /// Read the profile a start's input names through `profiles` (AEGIS
    /// ADR-140 D6). Wired once at startup, after the profile service exists.
    pub fn set_profiles(
        &self,
        profiles: Arc<dyn crate::application::profile_service::RunProfiles>,
    ) {
        // OnceLock silently ignores a second set; the source is wired once at startup.
        let _ = self.run_profiles.set(profiles);
    }

    /// AEGIS ADR-140 D6; Updates, 2026-12-13, D-b revised item 4 (d): a
    /// workflow run carries the starter's profiles bounded by the workflow
    /// definition's, each read as the starting person's (another person's,
    /// or one deleted, refuses with "The profile chosen for this run no
    /// longer exists."), and the bindings every one of them holds, narrowed
    /// by any the start names, are written into `contexts` for the agent
    /// states to inherit. Answers the bindings left out, for the start
    /// event.
    async fn resolve_profiles(
        &self,
        tenant_id: &TenantId,
        identity: Option<&UserIdentity>,
        definition: Option<uuid::Uuid>,
        input: &mut serde_json::Value,
    ) -> Result<Vec<crate::domain::execution::DroppedConnection>> {
        use crate::application::profile_chain::{resolve_start, ChainRefusal};
        let profiles = self.run_profiles.get().map(|profiles| profiles.as_ref());
        let mut person = crate::application::execution::person_sub(identity);
        // A workload is no person of its own: its binding's profile, the
        // one its session's call gave the run, is read as that profile's
        // owner reads it, as each of its calls is (AEGIS ADR-164 W6).
        if let (Some(profiles), Some(crate::domain::iam::IdentityKind::Workload { .. })) =
            (profiles, identity.map(|identity| &identity.identity_kind))
        {
            let key = crate::domain::execution::ProfileChain::from_input(input)
                .ok()
                .and_then(|chain| chain.primary());
            if let Some(key) = key {
                person = profiles.owner_of(tenant_id, key).await;
            }
        }
        match resolve_start(profiles, tenant_id, person.as_deref(), definition, input).await {
            Ok(dropped) => Ok(dropped),
            Err(ChainRefusal::Refused(sentence)) => Err(anyhow::anyhow!(
                "{}",
                crate::domain::execution::ExecutionError::Refused(sentence)
            )),
            Err(failed @ ChainRefusal::Failed(_)) => Err(anyhow::anyhow!("{failed}")),
        }
    }

    /// The repositories `input` names, each entry naming one by its URL
    /// replaced by a binding of the person's, whose clone may still run
    /// (AEGIS ADR-141 F2a). Each entry also carries how its tree is reset and
    /// which test files it lists, from the run's `tree_reset`, `purge` and
    /// `test_globs` or the workflow's `input_schema` defaults for them (AEGIS
    /// ADR-141's Update of 2026-10-14, R1 and R5). Nothing is held yet.
    async fn name_repositories(
        &self,
        tenant_id: &TenantId,
        identity: Option<&UserIdentity>,
        input: &serde_json::Value,
        input_schema: Option<&serde_json::Value>,
    ) -> Result<NamedRepositories> {
        use crate::domain::execution::ExecutionError;
        use crate::domain::git_repo::{
            parse_requested_repositories, RunTreePreparation, REPOSITORIES_INPUT_KEY,
        };
        let requested = match input.get(REPOSITORIES_INPUT_KEY) {
            None => return Ok(NamedRepositories::default()),
            Some(value) => parse_requested_repositories(value).map_err(|sentence| {
                anyhow::Error::new(ExecutionError::Refused(sentence.to_string()))
            })?,
        };
        if requested.is_empty() {
            return Ok(NamedRepositories::default());
        }
        // Refused before anything is held.
        let tree = RunTreePreparation::from_input(input, input_schema)
            .map_err(|sentence| anyhow::Error::new(ExecutionError::Refused(sentence)))?;
        let repositories = self.repositories()?;
        let person = crate::application::execution::person_sub(identity);
        // AEGIS ADR-141 F2a: a repository named by its URL becomes a binding
        // of the person's before anything is held.
        // Zaru ADR-0071 D1 (d): only through the GitHub binding the run
        // named (a profile's bindings are written into `contexts` first).
        let github = crate::domain::execution::ExecutionContexts::from_value(
            input.get(crate::domain::execution::CONTEXTS_INPUT_KEY),
        )
        .server(crate::application::git_repo_service::GITHUB_PROVIDER);
        let mut named = repositories
            .name_requested(
                tenant_id,
                person.as_deref(),
                crate::application::git_repo_service::zaru_tier_of(identity),
                &github,
                requested,
            )
            .await
            .map_err(repository_refusal)?;
        for entry in &mut named.entries {
            tree.apply_to(entry);
        }
        Ok(named)
    }

    /// Where a run's repositories are prepared, or the refusal of a node that
    /// has none.
    fn repositories(
        &self,
    ) -> Result<&Arc<dyn crate::application::git_repo_service::RunRepositories>> {
        self.run_repositories.get().ok_or_else(|| {
            anyhow::Error::new(crate::domain::execution::ExecutionError::Refused(
                "this node has no git repository service, so a run cannot be given repositories"
                    .to_string(),
            ))
        })
    }

    /// AEGIS ADR-136 G3 to G5: a workflow execution is its run. Before it is
    /// started, its repositories `entries` are checked, held and their work
    /// branches checked out, and each entry's branch is written back into
    /// `input` for the agent states to inherit. Answers the guard that
    /// releases them should the start not complete.
    async fn prepare_repositories(
        &self,
        tenant_id: &TenantId,
        identity: Option<&UserIdentity>,
        run: ExecutionId,
        input: &mut serde_json::Value,
        entries: &[RunRepository],
    ) -> Result<RunHoldGuard> {
        if entries.is_empty() {
            return Ok(RunHoldGuard::new(None, run.0));
        }
        let repositories = self.repositories()?;
        let person = crate::application::execution::person_sub(identity);
        let filled = repositories
            .prepare_for_run(tenant_id, person.as_deref(), run.0, entries)
            .await
            .map_err(repository_refusal)?;
        if let serde_json::Value::Object(map) = input {
            map.insert(
                crate::domain::git_repo::REPOSITORIES_INPUT_KEY.to_string(),
                serde_json::to_value(&filled)?,
            );
        }
        Ok(RunHoldGuard::new(Some(repositories.clone()), run.0))
    }

    /// AEGIS ADR-141 F2: the number of repositories a run names against
    /// the number its workflow works on, when the workflow declares one.
    fn refuse_repository_count(workflow: &Workflow, input: &serde_json::Value) -> Result<()> {
        let Some(count) = workflow.spec.repositories else {
            return Ok(());
        };
        let named = match input.get(crate::domain::git_repo::REPOSITORIES_INPUT_KEY) {
            None => 0,
            Some(serde_json::Value::Array(entries)) => entries.len(),
            Some(_) => return Ok(()),
        };
        if named == count as usize {
            return Ok(());
        }
        Err(crate::domain::execution::ExecutionError::Refused(
            crate::domain::workflow::repository_count_refusal(
                &workflow.metadata.name,
                count,
                named,
            ),
        )
        .into())
    }

    /// Attach rate limiting enforcement for workflow execution quotas (ADR-072).
    pub fn with_rate_limiting(
        mut self,
        enforcer: Arc<dyn crate::domain::rate_limit::RateLimitEnforcer>,
        resolver: Arc<dyn crate::domain::rate_limit::RateLimitPolicyResolver>,
    ) -> Self {
        self.run_charges = Some(RunCharges::new(enforcer, resolver));
        self
    }

    /// Whether a blackboard key names a volume or a storage path a state
    /// mounts (AEGIS ITEM-176): the run's workspace (`workspace_volume_id`
    /// and `workspace_volume_id_remote_path`) and every `<name>_volume_id`
    /// a ContainerRun volume entry resolves through, with its
    /// `_remote_path`. Only the run itself writes them.
    fn drives_a_mount(key: &str) -> bool {
        key.ends_with("_volume_id") || key.ends_with("_remote_path")
    }

    fn normalize_blackboard(
        blackboard: Option<serde_json::Value>,
    ) -> Result<Option<HashMap<String, serde_json::Value>>> {
        match blackboard {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::Object(map)) => {
                if let Some(key) = map.keys().find(|key| {
                    Self::RESERVED_BLACKBOARD_KEYS
                        .iter()
                        .any(|reserved| reserved == key)
                        || Self::drives_a_mount(key)
                }) {
                    anyhow::bail!("Workflow blackboard overrides contain reserved key '{key}'");
                }

                Ok(Some(map.into_iter().collect()))
            }
            Some(_) => Err(anyhow::anyhow!(
                "Workflow blackboard overrides must be a JSON/YAML object"
            )),
        }
    }
}

#[async_trait]
impl StartWorkflowExecutionUseCase for StandardStartWorkflowExecutionUseCase {
    async fn archived_target(
        &self,
        tenant_id: &TenantId,
        workflow_id: &str,
        version: Option<&str>,
    ) -> Result<Option<ArchivedTarget>> {
        match self
            .resolve_workflow(tenant_id, workflow_id, version)
            .await?
        {
            Some(workflow) => self.archived_refusal(tenant_id, &workflow).await,
            None => Ok(None),
        }
    }

    async fn start_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        request: StartWorkflowExecutionRequest,
        identity: Option<&UserIdentity>,
    ) -> Result<StartedWorkflowExecution> {
        self.start(tenant_id, request, identity, None).await
    }

    async fn start_held_for_tenant(
        &self,
        tenant_id: &TenantId,
        request: StartWorkflowExecutionRequest,
        identity: Option<&UserIdentity>,
        claim: &StartHold,
    ) -> Result<StartedWorkflowExecution> {
        self.start(tenant_id, request, identity, Some(claim)).await
    }

    async fn started_run(&self, tenant_id: &TenantId, execution_id: ExecutionId) -> Result<bool> {
        let engine = {
            let lock = self.workflow_engine.read().await;
            lock.clone()
                .ok_or_else(|| anyhow::anyhow!("Workflow engine not connected yet"))?
        };
        let Some(temporal_run_id) = engine.run_of(execution_id).await? else {
            return Ok(false);
        };
        if let Err(error) = self
            .execution_repository
            .update_temporal_linkage_for_tenant(
                tenant_id,
                execution_id,
                &execution_id.0.to_string(),
                &temporal_run_id,
            )
            .await
        {
            error!(
                tenant_id = %tenant_id.as_str(),
                execution_id = %execution_id.0,
                error = %error,
                "A run found started could not be linked to its execution"
            );
        }
        Ok(true)
    }
}

impl StandardStartWorkflowExecutionUseCase {
    /// Starts a run, under `claim`'s key when it has one.
    async fn start(
        &self,
        tenant_id: &TenantId,
        request: StartWorkflowExecutionRequest,
        identity: Option<&UserIdentity>,
        claim: Option<&StartHold>,
    ) -> Result<StartedWorkflowExecution> {
        let normalized_blackboard = Self::normalize_blackboard(request.blackboard.clone())?;

        // ADR-073 §6: before anything is charged or on record.
        self.refuse_suspended(tenant_id).await?;

        // Step 0: Rate limit check (ADR-072): the run is charged before it
        // starts, so starts at the same moment cannot pass the limit, and
        // the charge is given back when no run starts (zaru ITEM-1895).
        let mut charge = match &self.run_charges {
            Some(charges) => {
                charges
                    .charge(tenant_id, &request.workflow_id, identity)
                    .await?
            }
            None => StartCharge::default(),
        };
        let started = self
            .start_charged(
                tenant_id,
                request,
                identity,
                normalized_blackboard,
                &mut charge,
                claim,
            )
            .await;
        charge.settle().await;
        started
    }
}

/// The charges a start has made that no run stands for yet (ADR-072; zaru
/// ITEM-1895). [`Self::keep`] keeps them once the run exists; otherwise
/// [`Self::settle`] gives them back, or the drop of a start its caller
/// abandoned does. The per-minute window is not given back, so a caller
/// cannot repeat a failing start without end.
#[derive(Default)]
pub(crate) struct StartCharge {
    enforcer: Option<Arc<dyn RateLimitEnforcer>>,
    charges: Vec<(RateLimitScope, RateLimitPolicy, chrono::DateTime<Utc>)>,
}

impl StartCharge {
    /// No charge yet; what is added is given back through `enforcer`.
    pub(crate) fn through(enforcer: &Arc<dyn RateLimitEnforcer>) -> Self {
        Self {
            enforcer: Some(enforcer.clone()),
            charges: Vec::new(),
        }
    }

    /// `enforcer` has just charged one start to `scope` under `policy`.
    pub(crate) fn add(&mut self, scope: RateLimitScope, policy: RateLimitPolicy) {
        self.charges.push((scope, policy, Utc::now()));
    }

    /// The run exists: it costs what was charged.
    pub(crate) fn keep(&mut self) {
        self.charges.clear();
    }

    /// Give back every charge no run stands for.
    pub(crate) async fn settle(mut self) {
        let charges = std::mem::take(&mut self.charges);
        if charges.is_empty() {
            return;
        }
        if let Some(enforcer) = self.enforcer.take() {
            // On a task of its own, so a caller going away now loses nothing.
            let _ = tokio::spawn(Self::give_back(enforcer, charges)).await;
        }
    }

    async fn give_back(
        enforcer: Arc<dyn RateLimitEnforcer>,
        charges: Vec<(RateLimitScope, RateLimitPolicy, chrono::DateTime<Utc>)>,
    ) {
        for (scope, policy, charged_at) in charges {
            if let Err(e) = enforcer.give_back(&scope, &policy, 1, charged_at).await {
                tracing::error!(
                    scope = ?scope,
                    error = %e,
                    "A start that started nothing was charged, and the charge could not be given back"
                );
            }
        }
    }
}

impl Drop for StartCharge {
    fn drop(&mut self) {
        let charges = std::mem::take(&mut self.charges);
        let Some(enforcer) = self.enforcer.take() else {
            return;
        };
        if charges.is_empty() {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(Self::give_back(enforcer, charges));
        }
    }
}

/// What a workflow run is charged through (ADR-072): one that a person, a
/// schedule, a webhook or a tool call starts, and one that a run starts (AEGIS
/// ADR-065), all by the same rule.
#[derive(Clone)]
pub struct RunCharges {
    enforcer: Arc<dyn RateLimitEnforcer>,
    resolver: Arc<dyn RateLimitPolicyResolver>,
}

impl RunCharges {
    pub fn new(
        enforcer: Arc<dyn RateLimitEnforcer>,
        resolver: Arc<dyn RateLimitPolicyResolver>,
    ) -> Self {
        Self { enforcer, resolver }
    }

    /// Charge one run to `tenant_id`, then to the person starting it, or
    /// refuse it with the limit that is used up (ADR-072 §9), or as unchecked
    /// when a policy does not resolve or the counter store fails
    /// (aegis-architecture ITEM-297). A refusal by the second gives the
    /// first back.
    pub(crate) async fn charge(
        &self,
        tenant_id: &TenantId,
        workflow_id: &str,
        identity: Option<&UserIdentity>,
    ) -> Result<StartCharge> {
        let Self { enforcer, resolver } = self;
        let mut charge = StartCharge::through(enforcer);

        // The tenant scope's identity: the resolver holds a tenant user to
        // the tier `tenant_id` is held to (its quotas' tier), so a Free
        // person's own tenant is held to Free (aegis-architecture W95).
        let tenant_identity = UserIdentity {
            sub: "tenant-scope".to_string(),
            realm_slug: "aegis-system".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: crate::domain::iam::IdentityKind::TenantUser {
                tenant_slug: tenant_id.as_str().to_string(),
            },
        };
        let mut scopes = vec![(
            RateLimitScope::Tenant {
                tenant_id: tenant_id.clone(),
            },
            &tenant_identity,
        )];
        // ADR-072: dual-scope — the user scope is charged to the person who
        // starts the run, or who started the run that starts it; a service
        // account is never charged, the tenant scope above charging the run
        // at its tenant's tier (aegis-architecture W95).
        if let Some(person) = identity.filter(|id| {
            !matches!(
                id.identity_kind,
                crate::domain::iam::IdentityKind::ServiceAccount { .. }
            )
        }) {
            scopes.push((
                RateLimitScope::User {
                    tenant_id: tenant_id.clone(),
                    user_id: person.sub.clone(),
                },
                person,
            ));
        }

        let resource_type = RateLimitResourceType::WorkflowExecution;
        for (scope, identity) in scopes {
            let policy = match resolver
                .resolve_policy(identity, tenant_id, &resource_type)
                .await
            {
                Ok(policy) => policy,
                Err(e) => {
                    tracing::warn!(
                        scope = ?scope,
                        error = %e,
                        "Rate limit policy resolution failed: the workflow execution is refused (aegis-architecture ITEM-297)"
                    );
                    charge.settle().await;
                    return Err(crate::domain::rate_limit::RateLimitUnchecked::new(
                        resource_type.clone(),
                        scope,
                    )
                    .into());
                }
            };
            let checked = enforcer.check_and_increment(&scope, &policy, 1).await;
            match checked {
                Ok(decision) if !decision.allowed => {
                    tracing::warn!(
                        scope = ?scope,
                        workflow_id = %workflow_id,
                        bucket = ?decision.exhausted_bucket,
                        "Rate limit exceeded for WorkflowExecution"
                    );
                    charge.settle().await;
                    // ADR-072 §9: the refusal carries its limit, so a transport
                    // answers 429 with it rather than reading this sentence.
                    return Err(RateLimitExceeded::from_decision(&decision, &policy).into());
                }
                Ok(_) => charge.charges.push((scope, policy, Utc::now())),
                Err(e) => {
                    tracing::warn!(
                        scope = ?scope,
                        error = %e,
                        "Rate limit enforcement error: the workflow execution is refused (aegis-architecture ITEM-297)"
                    );
                    charge.settle().await;
                    return Err(crate::domain::rate_limit::RateLimitUnchecked::new(
                        resource_type.clone(),
                        scope,
                    )
                    .into());
                }
            }
        }
        Ok(charge)
    }
}

impl StandardStartWorkflowExecutionUseCase {
    /// Start the run `charge` was made for, keeping the charge once the
    /// workflow engine has it. A start under `claim`'s key that was taken
    /// over starts nothing, so its charge is given back.
    async fn start_charged(
        &self,
        tenant_id: &TenantId,
        mut request: StartWorkflowExecutionRequest,
        identity: Option<&UserIdentity>,
        normalized_blackboard: Option<HashMap<String, serde_json::Value>>,
        charge: &mut StartCharge,
        claim: Option<&StartHold>,
    ) -> Result<StartedWorkflowExecution> {
        // Which server holds a run on an edge host, and that our servers took
        // a run over, is core's to write.
        if let serde_json::Value::Object(input) = &mut request.input {
            input.remove(EDGE_RUN_MEMBER_INPUT_KEY);
            input.remove(HOSTED_INSTEAD_INPUT_KEY);
        }

        // Step 1: Load workflow from repository
        let workflow = self
            .resolve_workflow(tenant_id, &request.workflow_id, request.version.as_deref())
            .await?
            .ok_or_else(|| anyhow::anyhow!("Workflow not found: {}", request.workflow_id))?;

        // AEGIS ADR-148, A10: an archived version stays readable, and a new
        // run naming it is refused with the name's active version.
        if let Some(refusal) = self.archived_refusal(tenant_id, &workflow).await? {
            return Err(refusal.into());
        }

        // Carbon Forge ADR-0217 D2.4: a proposed run reads no vault and its
        // token writes nothing, so a workflow naming a vault path or a
        // Carbon Forge tool that writes is refused before anything is held.
        if crate::domain::proposed_run::is_proposed(&request.input) {
            let tree_server = self
                .execution_tokens
                .get()
                .and_then(|tokens| tokens.tree_server());
            if let Some(sentence) =
                crate::domain::proposed_run::start_refusal(&workflow, tree_server.as_deref())
            {
                return Err(crate::domain::execution::ExecutionError::Refused(sentence).into());
            }
        } else if let Some(sentence) =
            HeldRun::of(&request.input, request.workload_initiator.as_ref())
                .and_then(|held| held.workflow_volume_refusal(&workflow))
        {
            // Its Update of 2026-12-30: a run that only its workload's token
            // marks declares no persistent volume either.
            return Err(crate::domain::execution::ExecutionError::Refused(sentence).into());
        }
        // Nor is either given a repository or an attachment of its starter,
        // for its steps or its agents, so none is held or copied.
        if let Some(sentence) = HeldRun::of(&request.input, request.workload_initiator.as_ref())
            .and_then(|held| held.starter_files_refusal(&request.input))
        {
            return Err(crate::domain::execution::ExecutionError::Refused(sentence).into());
        }

        // Nor does either act with a person's profile, its workflow's or its
        // starter's.
        let by_workload = workload_started(identity);
        if let Some(sentence) = crate::domain::proposed_run::HeldRun::of(
            &request.input,
            request.workload_initiator.as_ref(),
        )
        .and_then(|held| held.profile_refusal(&workflow, &request.input, by_workload))
        {
            return Err(crate::domain::execution::ExecutionError::Refused(sentence).into());
        }

        // AEGIS ADR-141 F2: a workflow that works on a fixed number of
        // repositories refuses a run naming another number, before anything
        // is held. A `repositories` of another shape is refused by its own
        // sentence before the run is on record.
        Self::refuse_repository_count(&workflow, &request.input)?;

        // DEC-117 clause 10: a run whose steps name a runner is placed on one
        // of its workspace's own machines, or refused. One that no machine can
        // take starts on our servers where its pipeline allows that, as any
        // hosted run does from here on.
        let place = self
            .placing(tenant_id, &workflow, &request, identity)
            .await?;
        let (placing, hosted_instead) = match place {
            None => (None, None),
            Some(Place::Runner(placing)) => (Some(placing), None),
            Some(Place::OurServers(said)) => (None, Some(said)),
        };

        // Whose Carbon pipelines our servers run is about their room, and a
        // run on its workspace's own machine takes none.
        if placing.is_none() {
            self.refuse_unlisted_pipeline(tenant_id, &request, identity)?;
        }

        // AEGIS ADR-152, Update `steps-by-size-2026-12-23`, P4: a step that
        // no server could hold is said to be before the run's tree is copied.
        // A runner's steps take no room on a server.
        if let (None, Some(rooms)) = (&placing, self.step_rooms.get()) {
            if let Some(sentence) = rooms.refuse_start(&workflow).await {
                return Err(crate::domain::execution::ExecutionError::Refused(sentence).into());
            }
        }

        // The dispatch's binding choices (Zaru ADR-0055 D14) are the
        // platform's: the workflow's schema and its Temporal input never see
        // them; the persisted execution keeps them for its agent states.
        // So are the run's repositories (AEGIS ADR-136 G3), the
        // conversation it was started from (AEGIS ADR-126, Update of
        // 2026-10-07 (2), clause 3), its profile (AEGIS ADR-140 D6) and its
        // trees (AEGIS ADR-147 C2), and the Carbon Forge workspace of a run
        // that names none (Update `run-without-a-tree-2026-12-31`, W1).
        let input_without_contexts = match &request.input {
            serde_json::Value::Object(map)
                if map.contains_key(crate::domain::execution::CONTEXTS_INPUT_KEY)
                    || map.contains_key(crate::domain::execution::STARTED_FROM_INPUT_KEY)
                    || map.contains_key(crate::domain::git_repo::REPOSITORIES_INPUT_KEY)
                    || map.contains_key(crate::domain::execution::CONVERSATION_INPUT_KEY)
                    || map.contains_key(crate::domain::execution::PROFILE_INPUT_KEY)
                    || map.contains_key(crate::domain::execution::PROFILE_BOUNDS_INPUT_KEY)
                    || map.contains_key(crate::domain::run_tree::TREES_INPUT_KEY)
                    || map.contains_key(crate::domain::run_tree::CARBON_FORGE_INPUT_KEY)
                    || map.contains_key(NAMED_MACHINE_INPUT_KEY) =>
            {
                let mut map = map.clone();
                map.remove(NAMED_MACHINE_INPUT_KEY);
                map.remove(crate::domain::execution::PROFILE_BOUNDS_INPUT_KEY);
                map.remove(crate::domain::execution::CONTEXTS_INPUT_KEY);
                map.remove(crate::domain::git_repo::REPOSITORIES_INPUT_KEY);
                map.remove(crate::domain::execution::CONVERSATION_INPUT_KEY);
                map.remove(crate::domain::execution::PROFILE_INPUT_KEY);
                map.remove(crate::domain::run_tree::TREES_INPUT_KEY);
                map.remove(crate::domain::run_tree::CARBON_FORGE_INPUT_KEY);
                map.remove(crate::domain::execution::STARTED_FROM_INPUT_KEY);
                serde_json::Value::Object(map)
            }
            other => other.clone(),
        };

        // Step 1.5: Validate request input against workflow's declared input_schema (ADR-092 D7)
        if let Some(schema) = &workflow.metadata.input_schema {
            // aegis-architecture ITEM-229: local references only, nothing
            // outside the schema fetched or read.
            let (schema, value) = (schema.clone(), input_without_contexts.clone());
            let check = move || check_tenant_value(&schema, &value);
            if let Err(unmet) = work_apart::run(tenant_id, check).await? {
                return Err(
                    crate::domain::execution::ExecutionError::InvalidExecutionInput(
                        unmet.told("Workflow"),
                    )
                    .into(),
                );
            }
        }

        // Step 2: Create workflow execution aggregate. A start under a key
        // runs as the execution its receipt names.
        let execution_id = claim.map_or_else(ExecutionId::new, StartHold::execution_id);
        let mut persisted_input = request.input.clone();
        let connections_dropped = self
            .resolve_profiles(
                tenant_id,
                identity,
                workflow.spec.profile,
                &mut persisted_input,
            )
            .await?;
        // The context the run is recorded under (AEGIS ADR-169 D2): its
        // starting person's, else its tenant's own tier context. The
        // request's `security_context_name` is its child agents' SEAL
        // context and never this.
        let context = crate::application::run_context::run_context(
            tenant_id,
            identity,
            self.run_contexts.get().map(|contexts| contexts.as_ref()),
        )
        .await;
        // As an agent's start does: a `repositories` of another shape starts
        // nothing (AEGIS ADR-136 G3).
        if let Some(value) = persisted_input.get(crate::domain::git_repo::REPOSITORIES_INPUT_KEY) {
            crate::domain::git_repo::parse_requested_repositories(value).map_err(|sentence| {
                crate::domain::execution::ExecutionError::Refused(sentence.to_string())
            })?;
        }
        // AEGIS ADR-147 Update `run-without-a-tree-2026-12-31` W1: the one
        // Carbon Forge workspace of a run that names no tree, by its manifest
        // or its start. One that does not read, or that differs from the
        // manifest's or the tree's, starts nothing. The run's record keeps it
        // for its steps.
        let named_workspace = crate::domain::run_tree::run_workspace(
            workflow
                .spec
                .carbon_forge
                .as_ref()
                .map(|forge| forge.workspace.as_str()),
            &persisted_input,
        )
        .map_err(crate::domain::execution::ExecutionError::Refused)?;
        if let Some(workspace) = named_workspace {
            crate::domain::run_tree::name_workspace(&mut persisted_input, &workspace);
        }
        if let Some(said) = hosted_instead {
            write_own(HOSTED_INSTEAD_INPUT_KEY, said, &mut persisted_input);
        }
        // From here on the run is accepted: what follows may take minutes,
        // and it is on record while it does (zaru ITEM-2054).
        let mut starting = match (self.run_starts.get(), &context) {
            (Some(starts), Ok(context)) => Some(
                Starting::begin(
                    starts.clone(),
                    self.execution_repository.clone(),
                    self.run_trees.get().cloned(),
                    self.event_bus.clone(),
                    tenant_id.clone(),
                    Self::run_record(
                        &workflow,
                        execution_id,
                        persisted_input.clone(),
                        context.clone(),
                        identity,
                        &request,
                    ),
                )
                .await
                .context("Failed to persist workflow execution to repository")?,
            ),
            _ => None,
        };
        let mut accepted = Accepted {
            workflow,
            execution_id,
            input: persisted_input,
            engine_input: input_without_contexts,
            blackboard: normalized_blackboard,
            connections_dropped,
            context,
            edge: None,
            repositories: None,
        };
        // A run with no context is on no record and is refused below, before
        // it is saved.
        if let (Some(placing), true) = (placing, starting.is_some()) {
            let runs = self.execution_repository.as_ref();
            let runners = &placing.places.runners;
            // A claim that failed is made again by the run as it waits.
            accepted.edge = runners
                .claim(runs, tenant_id, execution_id, &placing.found)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(execution_id = %execution_id, %error, "a run could not ask for its runner; it waits");
                    None
                });
            let waits = starting.take_if(|_| accepted.edge.is_none());
            if let Some(mut waits) = waits {
                waits.enter(StartPhase::WaitingForRunner);
                let answer = answer_pending(claim, &accepted, &mut waits).await?;
                tokio::spawn(placing.starts.start_when_free(WaitingRun {
                    tenant_id: tenant_id.clone(),
                    request,
                    identity: identity.cloned(),
                    charge: std::mem::take(charge),
                    accepted,
                    starting: waits,
                    runs_on: placing.runs_on,
                    found: placing.found,
                    place: placing.place,
                }));
                return Ok(answer);
            }
        }
        // zaru ITEM-758: a clone may take longer than a caller waits. What
        // can be refused without it is refused here; the run then waits for
        // it alone, and is pending.
        let me = self.me.get().and_then(std::sync::Weak::upgrade);
        if let (Some(starts), true) = (me, starting.is_some()) {
            let schema = accepted.workflow.metadata.input_schema.as_ref();
            let named = self
                .name_repositories(tenant_id, identity, &accepted.input, schema)
                .await;
            let named = match named {
                Ok(named) => named,
                Err(error) => {
                    if let Some(starting) = &mut starting {
                        starting.failed(&error.to_string()).await;
                    }
                    return Err(error);
                }
            };
            accepted.repositories = Some(named.entries);
            if let Some(cloning) = named.cloning {
                if let Some(mut starting) = starting.take() {
                    let answer = answer_pending(claim, &accepted, &mut starting).await?;
                    tokio::spawn(starts.start_when_cloned(CloningRun {
                        tenant_id: tenant_id.clone(),
                        request,
                        identity: identity.cloned(),
                        charge: std::mem::take(charge),
                        accepted,
                        starting,
                        cloning,
                    }));
                    return Ok(answer);
                }
            }
        }
        let started = self
            .start_accepted(
                tenant_id,
                request,
                identity,
                charge,
                accepted,
                starting.as_mut(),
                claim,
            )
            .await;
        if let (Err(error), Some(starting)) = (&started, &mut starting) {
            starting.failed(&error.to_string()).await;
        }
        started
    }

    /// Prepare what the run `accepted` needs and hand it to the workflow
    /// engine. `starting` is its record while it starts, where this node keeps
    /// one; `claim` the key it starts under, until that key answers it.
    #[allow(clippy::too_many_arguments)]
    async fn start_accepted(
        &self,
        tenant_id: &TenantId,
        request: StartWorkflowExecutionRequest,
        identity: Option<&UserIdentity>,
        charge: &mut StartCharge,
        accepted: Accepted,
        mut starting: Option<&mut Starting>,
        claim: Option<&StartHold>,
    ) -> Result<StartedWorkflowExecution> {
        let Accepted {
            workflow,
            execution_id,
            input: mut persisted_input,
            engine_input: input_without_contexts,
            blackboard: mut normalized_blackboard,
            connections_dropped,
            context,
            edge,
            repositories,
        } = accepted;
        let enter = |starting: &Option<&mut Starting>, phase| {
            if let Some(starting) = starting {
                starting.enter(phase);
            }
        };
        let repositories = match repositories {
            Some(named) => named,
            // A run that waited for its runner, or a node that keeps no
            // starts: its clones are awaited here.
            None => {
                let schema = workflow.metadata.input_schema.as_ref();
                let named = self
                    .name_repositories(tenant_id, identity, &persisted_input, schema)
                    .await?;
                if let Some(cloning) = named.cloning {
                    cloning.await.map_err(repository_refusal)?;
                }
                named.entries
            }
        };
        let hold = self
            .prepare_repositories(
                tenant_id,
                identity,
                execution_id,
                &mut persisted_input,
                &repositories,
            )
            .await?;
        // AEGIS ADR-147 Update `execution-token-2026-10-17` X2: the run's
        // `tokens.mint_execution`, once, after its execution id is made and
        // before its trees are prepared.
        // AEGIS ADR-149 C2: a tree named on a lane is pinned to the lane's
        // composition first, so the token is minted for the lane it reads.
        enter(&starting, StartPhase::GettingAccess);
        let requested_trees = self
            .requested_trees(tenant_id, identity, execution_id, &persisted_input)
            .await?;
        // How long each step of a start takes, by its run (zaru ITEM-1781).
        let began = std::time::Instant::now();
        let execution_token = self
            .mint_execution_token(
                &workflow,
                tenant_id,
                identity,
                execution_id,
                &persisted_input,
                &requested_trees,
            )
            .await?;
        let token_ms = began.elapsed().as_millis() as u64;
        if !requested_trees.is_empty() {
            enter(&starting, StartPhase::CopyingFiles);
        }
        self.prepare_trees(
            &workflow,
            tenant_id,
            identity,
            execution_id,
            &mut persisted_input,
            requested_trees,
        )
        .await?;
        let trees_ms = began.elapsed().as_millis() as u64 - token_ms;
        enter(&starting, StartPhase::Starting);
        // ADR-167 D12.2: the run's tree, as its templates read it, so a
        // `tool_call` on the tree server names the lane the run checked and
        // the composition its start pinned (`{{tree.lane}}`).
        if let Some(tree) = persisted_input
            .get(crate::domain::run_tree::TREES_INPUT_KEY)
            .and_then(|trees| trees.get(0))
            .cloned()
            .and_then(|tree| serde_json::from_value::<crate::domain::run_tree::RunTree>(tree).ok())
        {
            normalized_blackboard
                .get_or_insert_with(HashMap::new)
                .insert(
                    crate::domain::run_tree::TREE_BLACKBOARD_KEY.to_string(),
                    tree.on_blackboard(execution_id.0),
                );
        }
        let security_context_name = context.map_err(|why| {
            anyhow::Error::new(crate::domain::execution::ExecutionError::Refused(format!(
                "the run's security context cannot be determined: {why}"
            )))
        })?;
        let placed = match edge {
            None => None,
            Some(edge) => {
                let (places, _) = self.run_places.get().context("no run can be placed")?;
                held_by(places.member, &mut persisted_input);
                Some((places, edge))
            }
        };
        let mut workflow_execution = Self::run_record(
            &workflow,
            execution_id,
            persisted_input,
            security_context_name,
            identity,
            &request,
        );
        if let Some(starting) = &starting {
            workflow_execution.started_at = starting.accepted_at();
        }
        workflow_execution.edge_id = placed.as_ref().map(|(_, edge)| edge.node_id.0);

        // Step 3: Merge initial blackboard if provided
        if let Some(blackboard_map) = normalized_blackboard.clone() {
            for (key, value) in blackboard_map {
                workflow_execution.blackboard.set(key, value);
            }
        }

        // Step 4: Persist execution to repository (establishes idempotency key).
        // A run that was ended while it was starting stays ended.
        let runs = &self.execution_repository;
        let saved = if starting.is_some() {
            runs.save_started(tenant_id, &workflow_execution).await
        } else {
            let saved = runs.save_for_tenant(tenant_id, &workflow_execution).await;
            saved.map(|()| true)
        };
        let saved = saved
            .map_err(|error| {
                error!(
                    tenant_id = %tenant_id.as_str(),
                    execution_id = %workflow_execution.id.0,
                    workflow_id = %workflow_execution.workflow_id.0,
                    error = %error,
                    "Failed to persist workflow execution before Temporal start"
                );
                anyhow::Error::new(error)
            })
            .context("Failed to persist workflow execution to repository")?;
        if !saved {
            return Err(crate::domain::execution::ExecutionError::Refused(
                "This run was ended while it was starting.".to_string(),
            )
            .into());
        }

        // Step 5: Start execution in Temporal via gRPC
        let engine = {
            let lock = self.workflow_engine.read().await;
            lock.clone()
                .ok_or_else(|| crate::application::ports::WorkflowEngineUnavailable {
                    reason: "Workflow engine not connected yet".to_string(),
                    may_have_started: false,
                })?
        };

        // What was prepared above can have taken minutes. A machine that was
        // revoked meanwhile, or left the run's group, is not given the run.
        if let Some((places, edge)) = &placed {
            let refused = |why: String| {
                anyhow::Error::new(crate::domain::execution::ExecutionError::Refused(format!(
                    "{why}; the run was not started, and it is not run hosted instead"
                )))
            };
            let named = named_machine(&request.input).map_err(refused)?;
            if let Some(on) = run_on(&workflow.spec, named).map_err(refused)? {
                let runners = &places.runners;
                let still = runners.may_still_run(tenant_id, &workflow, &on, edge).await;
                still.map_err(|none| refused(none.why()))?;
            }
        }

        // The last step before the engine: a start whose key was taken over
        // stops here, so one key never starts two runs.
        let started_version = started_version(&workflow);
        if let Some(claim) = claim {
            claim.launch(&started_version).await?;
        }

        // Known here before the engine sends the run's first step.
        if let Some((places, edge)) = placed {
            places.runs.place(execution_id.0, edge);
        }

        let workflow_id = workflow.id.to_string();
        let temporal_workflow_id = execution_id.0.to_string();

        let engine_started = engine
            .start_workflow(crate::application::ports::StartWorkflowParams {
                workflow_id: &workflow_id,
                execution_id,
                tenant_id: tenant_id.as_str(),
                input: match &input_without_contexts {
                    serde_json::Value::Object(map) => {
                        map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
                    }
                    _ => {
                        // Wrap non-object inputs
                        let mut map = HashMap::new();
                        map.insert("input".to_string(), input_without_contexts.clone());
                        map
                    }
                },
                blackboard: normalized_blackboard,
                security_context_name: request.security_context_name.clone(),
                intent: request.intent.clone(),
                repositories: workflow_execution
                    .input
                    .get(crate::domain::git_repo::REPOSITORIES_INPUT_KEY)
                    .cloned(),
            })
            .await;
        // The engine may have the run even when its answer was lost, so from
        // here on the run's record is not this start's to fail.
        if let Some(starting) = &mut starting {
            starting.begun().await;
        }
        let temporal_run_id =
            engine_started.context("Failed to start workflow execution in Temporal")?;
        charge.keep();
        tracing::info!(
            tenant_id = %tenant_id.as_str(),
            execution_id = %execution_id.0,
            token_ms,
            trees_ms,
            started_ms = began.elapsed().as_millis() as u64,
            "A run started: its token, its trees, then the whole start from its token on"
        );

        self.execution_repository
            .update_temporal_linkage_for_tenant(
                tenant_id,
                execution_id,
                &temporal_workflow_id,
                &temporal_run_id,
            )
            .await
            .map_err(|error| {
                error!(
                    tenant_id = %tenant_id.as_str(),
                    execution_id = %execution_id.0,
                    workflow_id = %workflow.id.0,
                    temporal_workflow_id = %temporal_workflow_id,
                    temporal_run_id = %temporal_run_id,
                    error = %error,
                    "Failed to persist Temporal linkage for workflow execution"
                );
                anyhow::Error::new(error)
            })
            .context("Failed to persist Temporal linkage for workflow execution")?;

        // The workflow has started: its end releases its repositories, and
        // its terminal event its execution token.
        hold.disarm();
        execution_token.disarm();

        // Step 7: Publish domain event
        self.event_bus.publish_workflow_event(
            crate::domain::events::WorkflowEvent::WorkflowExecutionStarted {
                execution_id,
                workflow_id: workflow.id,
                started_at: Utc::now(),
                connections_dropped,
                network_presets: Vec::new(),
            },
        );

        // Step 8: Record Prometheus metrics (ADR-058, BC-3)
        metrics::counter!("aegis_workflow_executions_total", "status" => "started").increment(1);
        metrics::gauge!("aegis_workflow_executions_active").increment(1.0);

        Ok(StartedWorkflowExecution {
            execution_id: execution_id.0.to_string(),
            workflow_id,
            workflow: started_version,
            temporal_run_id,
            status: "running".to_string(),
            started_at: Utc::now(),
        })
    }
}

/// The error of a start whose tree was not read, or whose token was not
/// given: a refusal, a host that may answer later, or any other failure.
fn tree_error(e: crate::domain::run_tree::RunTreeError) -> anyhow::Error {
    use crate::domain::run_tree::{RunTreeError, TreeHostUnavailable};
    match e {
        RunTreeError::Refused(sentence) => {
            crate::domain::execution::ExecutionError::Refused(sentence).into()
        }
        RunTreeError::Unavailable(sentence) => TreeHostUnavailable(sentence).into(),
        RunTreeError::Failed(sentence) => anyhow::Error::msg(sentence),
    }
}

/// Why a run is not given its repositories, as the error of its start.
fn repository_refusal(error: RunRepositoryError) -> anyhow::Error {
    match error {
        RunRepositoryError::Refused(sentence) => {
            anyhow::Error::new(crate::domain::execution::ExecutionError::Refused(sentence))
        }
        RunRepositoryError::Failed(e) => {
            anyhow::anyhow!("preparing the run's repositories failed: {e}")
        }
    }
}

/// Wait for `cloning`, or until the run `starting` was ended meanwhile. The
/// clone goes on without the run.
async fn cloned(mut cloning: Cloning, starting: &Starting) -> Result<()> {
    loop {
        tokio::select! {
            cloned = &mut cloning => return cloned.map_err(repository_refusal),
            () = tokio::time::sleep(LOOK_AT_A_CLONING_RUN_EVERY) => {
                if starting.over().await {
                    return Err(crate::domain::execution::ExecutionError::Refused(
                        "This run was ended while its repository was being cloned.".to_string(),
                    )
                    .into());
                }
            }
        }
    }
}

/// The answer to a start whose run goes on alone. The call ends before the
/// run starts, and its lease on `claim` with it, so the key answers the run
/// first; when it cannot, the run is left failed.
async fn answer_pending(
    claim: Option<&StartHold>,
    accepted: &Accepted,
    starting: &mut Starting,
) -> Result<StartedWorkflowExecution> {
    let version = started_version(&accepted.workflow);
    if let Some(claim) = claim {
        if let Err(error) = claim.answer(&version).await {
            starting.failed(&error.to_string()).await;
            return Err(error);
        }
    }
    Ok(StartedWorkflowExecution {
        execution_id: accepted.execution_id.0.to_string(),
        workflow_id: accepted.workflow.id.to_string(),
        workflow: version,
        temporal_run_id: String::new(),
        status: "pending".to_string(),
        started_at: starting.accepted_at(),
    })
}

/// Leave a run whose start was answered before failed with `error`, and give
/// back what it was charged.
async fn leave_failed(
    tenant_id: &TenantId,
    error: &anyhow::Error,
    mut starting: Starting,
    charge: StartCharge,
) {
    tracing::warn!(tenant_id = %tenant_id, error = %error, "an accepted run did not start");
    starting.failed(&error.to_string()).await;
    charge.settle().await;
}

/// The version a run is started with, `<name>@<version>` (AEGIS ADR-173 D7).
fn started_version(workflow: &Workflow) -> String {
    format!(
        "{}@{}",
        workflow.metadata.name,
        workflow.metadata.version.as_deref().unwrap_or_default()
    )
}

/// A run's execution token minted at its start, released when dropped
/// unless the run started (AEGIS ADR-147 Update `execution-token-2026-10-17`
/// X2, X4): every early return of a start after the mint drops it.
struct ExecutionTokenGuard {
    armed: Option<ArmedExecutionToken>,
}

struct ArmedExecutionToken {
    tokens: Arc<dyn crate::domain::execution_token::ExecutionTokens>,
    tenant_id: TenantId,
    person: Option<String>,
    run: uuid::Uuid,
    contexts: crate::domain::execution::ExecutionContexts,
    /// Whether Carbon Forge granted the token to the issuer, for a run a
    /// workload started (AEGIS ADR-147 Update `issuer-mint-2026-12-22`).
    issued: bool,
}

/// Whether `identity` is a workload's (AEGIS ADR-164 W6), read from the
/// authenticated caller only, never from the input: its run's Carbon Forge
/// token is granted to the issuer (ADR-147 Update `issuer-mint-2026-12-22`).
fn workload_started(identity: Option<&UserIdentity>) -> bool {
    matches!(
        identity.map(|identity| &identity.identity_kind),
        Some(crate::domain::iam::IdentityKind::Workload { .. })
    )
}

impl ExecutionTokenGuard {
    /// Keep the token: the run has started and its terminal event releases it.
    fn disarm(mut self) {
        self.armed = None;
    }
}

impl Drop for ExecutionTokenGuard {
    fn drop(&mut self) {
        let Some(armed) = self.armed.take() else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                match (armed.issued, armed.person.as_deref()) {
                    (true, Some(workload)) => {
                        armed
                            .tokens
                            .release_issued_for_run(&armed.tenant_id, workload, armed.run)
                            .await
                    }
                    (_, person) => {
                        armed
                            .tokens
                            .release_for_run(&armed.tenant_id, person, armed.run, &armed.contexts)
                            .await
                    }
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::events::WorkflowEvent;
    use crate::domain::repository::{RepositoryError, WorkflowExecutionRepository};
    use crate::domain::workflow::{
        StateKind, StateName, TransitionCondition, TransitionRule, Workflow, WorkflowId,
        WorkflowMetadata, WorkflowSpec, WorkflowState,
    };
    use crate::infrastructure::event_bus::DomainEvent;
    use crate::infrastructure::repositories::{
        InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
    };
    use async_trait::async_trait;
    use serde_json::json;
    use std::sync::Mutex;

    #[derive(Debug, Clone)]
    struct StartCall {
        workflow_id: String,
        execution_id: ExecutionId,
        input: HashMap<String, serde_json::Value>,
        blackboard: Option<HashMap<String, serde_json::Value>>,
    }

    struct RecordingWorkflowEngine {
        calls: Mutex<Vec<StartCall>>,
        run_id: String,
    }

    impl RecordingWorkflowEngine {
        fn new(run_id: &str) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                run_id: run_id.to_string(),
            }
        }

        fn calls(&self) -> Vec<StartCall> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl WorkflowEnginePort for RecordingWorkflowEngine {
        async fn register_workflow(
            &self,
            _definition: &crate::application::temporal_mapper::TemporalWorkflowDefinition,
        ) -> Result<()> {
            Ok(())
        }

        async fn start_workflow(
            &self,
            params: crate::application::ports::StartWorkflowParams<'_>,
        ) -> Result<String> {
            self.calls.lock().unwrap().push(StartCall {
                workflow_id: params.workflow_id.to_string(),
                execution_id: params.execution_id,
                input: params.input,
                blackboard: params.blackboard,
            });
            Ok(self.run_id.clone())
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct TemporalLinkageCall {
        tenant_id: TenantId,
        execution_id: ExecutionId,
        temporal_workflow_id: String,
        temporal_run_id: String,
    }

    #[derive(Default)]
    struct RecordingWorkflowExecutionRepository {
        executions: Mutex<HashMap<ExecutionId, WorkflowExecution>>,
        temporal_linkage_updates: Mutex<Vec<TemporalLinkageCall>>,
    }

    impl RecordingWorkflowExecutionRepository {
        fn temporal_linkage_updates(&self) -> Vec<TemporalLinkageCall> {
            self.temporal_linkage_updates.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl WorkflowExecutionRepository for RecordingWorkflowExecutionRepository {
        async fn add_running_state(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            _execution_id: crate::domain::execution::ExecutionId,
            _state: &crate::domain::workflow::StateName,
        ) -> Result<(), crate::domain::repository::RepositoryError> {
            Ok(())
        }

        async fn remove_running_state(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            _execution_id: crate::domain::execution::ExecutionId,
            _state: &crate::domain::workflow::StateName,
        ) -> Result<(), crate::domain::repository::RepositoryError> {
            Ok(())
        }
        async fn find_tenant_id_by_execution(
            &self,
            id: ExecutionId,
        ) -> Result<Option<TenantId>, RepositoryError> {
            Ok(self
                .executions
                .lock()
                .unwrap()
                .get(&id)
                .map(|e| e.tenant_id.clone()))
        }

        async fn save_for_tenant(
            &self,
            _tenant_id: &TenantId,
            execution: &WorkflowExecution,
        ) -> Result<(), RepositoryError> {
            self.executions
                .lock()
                .unwrap()
                .insert(execution.id, execution.clone());
            Ok(())
        }

        async fn find_by_id_for_tenant(
            &self,
            _tenant_id: &TenantId,
            id: ExecutionId,
        ) -> Result<Option<WorkflowExecution>, RepositoryError> {
            Ok(self.executions.lock().unwrap().get(&id).cloned())
        }

        async fn find_active_for_tenant(
            &self,
            _tenant_id: &TenantId,
        ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
            Ok(self.executions.lock().unwrap().values().cloned().collect())
        }

        async fn find_by_workflow_for_tenant(
            &self,
            _tenant_id: &TenantId,
            workflow_id: crate::domain::workflow::WorkflowId,
            limit: usize,
            offset: usize,
        ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
            let mut matches: Vec<_> = self
                .executions
                .lock()
                .unwrap()
                .values()
                .filter(|execution| execution.workflow_id == workflow_id)
                .cloned()
                .collect();
            matches.sort_by_key(|execution| execution.started_at);
            matches.reverse();
            Ok(matches.into_iter().skip(offset).take(limit).collect())
        }

        async fn update_temporal_linkage_for_tenant(
            &self,
            tenant_id: &TenantId,
            execution_id: ExecutionId,
            temporal_workflow_id: &str,
            temporal_run_id: &str,
        ) -> Result<(), RepositoryError> {
            self.temporal_linkage_updates
                .lock()
                .unwrap()
                .push(TemporalLinkageCall {
                    tenant_id: tenant_id.clone(),
                    execution_id,
                    temporal_workflow_id: temporal_workflow_id.to_string(),
                    temporal_run_id: temporal_run_id.to_string(),
                });
            Ok(())
        }

        async fn append_event(
            &self,
            _execution_id: ExecutionId,
            _sequence_number: i64,
            _event_type: String,
            _payload: serde_json::Value,
            _iteration_number: Option<u8>,
        ) -> Result<(), RepositoryError> {
            Ok(())
        }

        async fn find_events_by_execution(
            &self,
            _id: ExecutionId,
            _limit: usize,
            _offset: usize,
        ) -> Result<Vec<crate::domain::workflow::WorkflowExecutionEventRecord>, RepositoryError>
        {
            Ok(vec![])
        }

        async fn count_by_workflow_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _workflow_id: WorkflowId,
        ) -> Result<i64, RepositoryError> {
            Ok(0)
        }

        async fn list_paginated_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _limit: usize,
            _offset: usize,
        ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
            Ok(vec![])
        }

        async fn list_paginated_all(
            &self,
            _limit: usize,
            _offset: usize,
        ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
            Ok(vec![])
        }
    }

    fn build_test_workflow(name: &str) -> Workflow {
        let mut states = HashMap::new();
        states.insert(
            StateName::new("START").unwrap(),
            WorkflowState {
                kind: StateKind::System {
                    command: "echo ready".to_string(),
                    env: HashMap::new(),
                    workdir: None,
                },
                transitions: vec![TransitionRule {
                    condition: TransitionCondition::Always,
                    target: StateName::new("END").unwrap(),
                    feedback: None,
                }],
                timeout: None,
                max_state_visits: None,
                outcome: Default::default(),
                needs: Vec::new(),
                concurrency: None,
                services: Vec::new(),
                cache: None,
                artifacts: None,
                environment: None,
            },
        );
        states.insert(
            StateName::new("END").unwrap(),
            WorkflowState {
                kind: StateKind::System {
                    command: "echo done".to_string(),
                    env: HashMap::new(),
                    workdir: None,
                },
                transitions: vec![],
                timeout: None,
                max_state_visits: None,
                outcome: Default::default(),
                needs: Vec::new(),
                concurrency: None,
                services: Vec::new(),
                cache: None,
                artifacts: None,
                environment: None,
            },
        );

        Workflow::new(
            WorkflowMetadata {
                name: name.to_string(),
                version: Some("1.0.0".to_string()),
                description: None,
                labels: HashMap::new(),
                annotations: HashMap::new(),
                input_schema: None,
                output_schema: None,
                output_template: None,
            },
            WorkflowSpec {
                initial_state: StateName::new("START").unwrap(),
                context: HashMap::new(),
                states,
                storage: Default::default(),
                max_total_transitions: None,
                timeout: None,
                default_schedule: None,
                repositories: None,
                profile: None,
                approvals: Vec::new(),
                network: None,
                concurrency: None,
                carbon_forge: None,
            },
        )
        .unwrap()
    }

    fn identity(sub: &str, identity_kind: crate::domain::iam::IdentityKind) -> UserIdentity {
        UserIdentity {
            sub: sub.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind,
        }
    }

    async fn started_by(identity: Option<&UserIdentity>) -> Option<String> {
        started_record(identity, None).await.initiating_user_sub
    }

    /// The record of a workflow execution `identity` started, its request
    /// naming `workload`.
    async fn started_record(
        identity: Option<&UserIdentity>,
        workload: Option<crate::domain::workload_identity_exchange::WorkloadInitiator>,
    ) -> crate::domain::workflow::WorkflowExecution {
        started_record_sealed(identity, workload, None).await
    }

    /// As [`started_record`], the start called with the SEAL envelope
    /// `seal` names.
    async fn started_record_sealed(
        identity: Option<&UserIdentity>,
        workload: Option<crate::domain::workload_identity_exchange::WorkloadInitiator>,
        seal: Option<crate::domain::seal_session::SealStartAttestation>,
    ) -> crate::domain::workflow::WorkflowExecution {
        let workflow = build_test_workflow("outreach");
        let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
        workflow_repo
            .save_for_tenant(&TenantId::consumer(), &workflow)
            .await
            .unwrap();
        let execution_repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let engine = Arc::new(RecordingWorkflowEngine::new("temporal-run-1"));
        let service = StandardStartWorkflowExecutionUseCase::new(
            workflow_repo,
            execution_repo.clone(),
            Arc::new(tokio::sync::RwLock::new(Some(engine))),
            Arc::new(EventBus::new(32)),
        );
        service.set_run_contexts(Arc::new(TenantTier("zaru-business")));
        let started = service
            .start_execution_for_tenant(
                &TenantId::consumer(),
                StartWorkflowExecutionRequest {
                    key_scopes: None,
                    workload_initiator: workload,
                    seal_attestation: seal,
                    workflow_id: workflow.metadata.name.clone(),
                    input: json!({}),
                    blackboard: None,
                    version: None,
                    tenant_id: Some(TenantId::consumer()),
                    security_context_name: Some("aegis-system-agent-runtime".to_string()),
                    intent: None,
                },
                identity,
            )
            .await
            .unwrap();
        execution_repo
            .find_by_id_for_tenant(
                &TenantId::consumer(),
                ExecutionId::from_string(&started.execution_id).unwrap(),
            )
            .await
            .unwrap()
            .expect("the workflow execution is stored")
    }

    /// ADR-073 §6: no run starts in a suspended or a deleted tenant, whatever
    /// asks for it (a person, a schedule, a webhook, a stimulus): nothing is
    /// on record and the engine is asked nothing. An active tenant's run
    /// starts.
    #[tokio::test]
    async fn a_suspended_or_deleted_tenants_run_is_not_started() {
        use crate::application::tenant_quota::test_support::{mk_tenant, FakeTenantRepo};
        use crate::domain::tenancy::{
            TenantStatus, TENANT_DELETED_MESSAGE, TENANT_SUSPENDED_MESSAGE,
        };
        let acme = TenantId::from_string("acme-corp").unwrap();
        for (held, message) in [
            (TenantStatus::Suspended, Some(TENANT_SUSPENDED_MESSAGE)),
            (TenantStatus::Deleted, Some(TENANT_DELETED_MESSAGE)),
            (TenantStatus::Active, None),
        ] {
            let workflow = build_test_workflow("outreach");
            let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
            workflow_repo
                .save_for_tenant(&acme, &workflow)
                .await
                .unwrap();
            let runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
            let engine = Arc::new(RecordingWorkflowEngine::new("temporal-run-1"));
            let service = StandardStartWorkflowExecutionUseCase::new(
                workflow_repo,
                runs.clone(),
                Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
                Arc::new(EventBus::new(32)),
            );
            service.set_run_contexts(Arc::new(TenantTier("zaru-business")));
            let mut tenant = mk_tenant(&acme);
            tenant.status = held;
            service.set_tenants(Arc::new(FakeTenantRepo::with_tenant(tenant)));
            let started = service
                .start_execution_for_tenant(
                    &acme,
                    StartWorkflowExecutionRequest {
                        key_scopes: None,
                        workload_initiator: None,
                        seal_attestation: None,
                        workflow_id: workflow.metadata.name.clone(),
                        input: json!({}),
                        blackboard: None,
                        version: None,
                        tenant_id: Some(acme.clone()),
                        security_context_name: Some("aegis-system-agent-runtime".to_string()),
                        intent: None,
                    },
                    None,
                )
                .await;
            if let Some(message) = message {
                let refusal = started.unwrap_err();
                assert!(
                    matches!(
                        refusal.downcast_ref::<crate::domain::execution::ExecutionError>(),
                        Some(crate::domain::execution::ExecutionError::Refused(why))
                            if why == message
                    ),
                    "{refusal:?}"
                );
                assert!(engine.calls().is_empty(), "the engine was asked");
                let recorded = runs.list_paginated_for_tenant(&acme, 10, 0).await.unwrap();
                assert!(recorded.is_empty(), "a refused run is on record");
            } else {
                started.expect("an active tenant's run starts");
                assert_eq!(engine.calls().len(), 1);
            }
        }
    }

    /// AEGIS ADR-173, Update of 2026-12-23 (V1, V2): a start under a key
    /// runs as the execution its receipt names, and a start whose key was
    /// taken over hands nothing to the engine.
    #[tokio::test]
    async fn a_held_start_runs_as_its_receipts_execution_or_not_at_all() {
        use crate::application::stimulus_router::{
            claim, Claim, InMemoryStimulusReceipts, ReceiptKey, StimulusReceipts,
        };
        for taken_over in [false, true] {
            let workflow = build_test_workflow("outreach");
            let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
            workflow_repo
                .save_for_tenant(&TenantId::consumer(), &workflow)
                .await
                .unwrap();
            let engine = Arc::new(RecordingWorkflowEngine::new("temporal-run-1"));
            let service = StandardStartWorkflowExecutionUseCase::new(
                workflow_repo,
                Arc::new(InMemoryWorkflowExecutionRepository::new()),
                Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
                Arc::new(EventBus::new(32)),
            );
            service.set_run_contexts(Arc::new(TenantTier("zaru-business")));
            let receipts = Arc::new(InMemoryStimulusReceipts::default());
            let held: Arc<dyn StimulusReceipts> = receipts.clone();
            let key = ReceiptKey {
                tenant_id: TenantId::consumer(),
                source: "carbon-forge".to_string(),
                idempotency_key: "k1".to_string(),
            };
            let Claim::Held(first) = claim(&held, None, key.clone()).await.unwrap() else {
                panic!("a new key is held");
            };
            if taken_over {
                receipts.lapse(&key).await;
                assert!(matches!(
                    claim(&held, None, key.clone()).await.unwrap(),
                    Claim::Held(_)
                ));
            }
            let started = service
                .start_held_for_tenant(
                    &TenantId::consumer(),
                    StartWorkflowExecutionRequest {
                        key_scopes: None,
                        workload_initiator: None,
                        seal_attestation: None,
                        workflow_id: workflow.metadata.name.clone(),
                        input: json!({}),
                        blackboard: None,
                        version: None,
                        tenant_id: Some(TenantId::consumer()),
                        security_context_name: Some("aegis-system-agent-runtime".to_string()),
                        intent: None,
                    },
                    None,
                    &first,
                )
                .await;
            if taken_over {
                assert!(started.is_err(), "{started:?}");
                assert!(engine.calls().is_empty(), "a second run was started");
            } else {
                assert_eq!(
                    started.unwrap().execution_id,
                    first.execution_id().0.to_string()
                );
                assert_eq!(engine.calls()[0].execution_id, first.execution_id());
            }
        }
    }

    /// A start in the consumer tenant, on a node whose configuration lists
    /// `listed`; `None` for one without the setting.
    async fn start_on_a_node_that_lists(
        listed: Option<&[&str]>,
        identity: Option<&UserIdentity>,
        workload: Option<crate::domain::workload_identity_exchange::WorkloadInitiator>,
        input: serde_json::Value,
    ) -> Result<StartedWorkflowExecution> {
        use crate::domain::carbon_pipelines::CarbonPipelines;
        use crate::domain::node_config::CarbonPipelinesConfig;
        let workflow = build_test_workflow("outreach");
        let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
        workflow_repo
            .save_for_tenant(&TenantId::consumer(), &workflow)
            .await
            .unwrap();
        let engine = Arc::new(RecordingWorkflowEngine::new("temporal-run-1"));
        let service = StandardStartWorkflowExecutionUseCase::new(
            workflow_repo,
            Arc::new(InMemoryWorkflowExecutionRepository::new()),
            Arc::new(tokio::sync::RwLock::new(Some(engine))),
            Arc::new(EventBus::new(32)),
        );
        service.set_run_contexts(Arc::new(TenantTier("zaru-business")));
        let config = listed.map(|tenants| CarbonPipelinesConfig {
            tenants: tenants.iter().map(|t| t.to_string()).collect(),
        });
        service.set_carbon_pipelines(CarbonPipelines::new(config.as_ref()).unwrap());
        service
            .start_execution_for_tenant(
                &TenantId::consumer(),
                StartWorkflowExecutionRequest {
                    key_scopes: None,
                    workload_initiator: workload,
                    seal_attestation: None,
                    workflow_id: workflow.metadata.name.clone(),
                    input,
                    blackboard: None,
                    version: None,
                    tenant_id: Some(TenantId::consumer()),
                    security_context_name: None,
                    intent: None,
                },
                identity,
            )
            .await
    }

    /// `spec.carbon_pipelines`: a Carbon pipeline's run starts on a node
    /// that lists its workspace or has no list, and on no other.
    #[tokio::test]
    async fn a_carbon_pipelines_run_starts_only_where_its_workspace_is_listed() {
        let (mut initiator, workload) = a_workload();
        initiator.src = json!({
            "iss": crate::domain::workload_identity::CARBON_FORGE_ISSUER,
            "sub": "carbon-forge:instance:i:workspace:w:tree:t:pipeline:ci",
        });
        let consumer = TenantId::consumer();
        let here = [consumer.as_str()];
        for listed in [None, Some(&here[..])] {
            let started = start_on_a_node_that_lists(
                listed,
                Some(&workload),
                Some(initiator.clone()),
                json!({}),
            )
            .await;
            assert!(started.is_ok(), "{listed:?}: {started:?}");
        }
        for listed in [&[][..], &["t-listed"][..]] {
            let refused = start_on_a_node_that_lists(
                Some(listed),
                Some(&workload),
                Some(initiator.clone()),
                json!({}),
            )
            .await
            .unwrap_err();
            assert!(
                matches!(
                    refused.downcast_ref::<crate::domain::execution::ExecutionError>(),
                    Some(crate::domain::execution::ExecutionError::Refused(sentence))
                        if sentence == crate::domain::carbon_pipelines::NOT_RUN_HERE_YET
                ),
                "{refused}"
            );
        }
    }

    /// A person's run is a plain workflow's, whatever its input says.
    #[tokio::test]
    async fn a_persons_run_is_not_held_to_the_pipelines_list() {
        let person = identity(
            "person-1",
            crate::domain::iam::IdentityKind::ConsumerUser {
                zaru_tier: crate::domain::iam::ZaruTier::Pro,
                tenant_id: TenantId::consumer(),
            },
        );
        let input = json!({ "carbon_pipeline": { "run_id": "r" } });
        let started = start_on_a_node_that_lists(Some(&[]), Some(&person), None, input).await;
        assert!(started.is_ok(), "{started:?}");
    }

    /// Every tenant's own tier context, as a test reads it.
    struct TenantTier(&'static str);

    #[async_trait]
    impl crate::application::run_context::TenantRunContexts for TenantTier {
        async fn tenant_context(&self, _: &TenantId) -> Result<String, String> {
            Ok(self.0.to_string())
        }
    }

    /// AEGIS ADR-169 D2: a run is recorded under its starting person's
    /// context, never the SEAL context its start request names for its
    /// child agents.
    #[tokio::test]
    async fn a_run_records_its_starting_persons_context_not_its_requests() {
        let person = identity(
            "person-1",
            crate::domain::iam::IdentityKind::ConsumerUser {
                zaru_tier: crate::domain::iam::ZaruTier::Pro,
                tenant_id: TenantId::consumer(),
            },
        );
        let record = started_record(Some(&person), None).await;
        assert_eq!(record.security_context_name, "zaru-pro");
    }

    /// AEGIS ADR-169 D2: a run no person started, a workload's or a
    /// service account's, is recorded under its tenant's own tier context.
    #[tokio::test]
    async fn a_run_no_person_started_records_its_tenants_tier_context() {
        let (initiator, workload) = a_workload();
        let record = started_record(Some(&workload), Some(initiator)).await;
        assert_eq!(record.security_context_name, "zaru-business");
        let service = UserIdentity::internal_service("webhook");
        let record = started_record(Some(&service), None).await;
        assert_eq!(record.security_context_name, "zaru-business");
        let record = started_record(None, None).await;
        assert_eq!(record.security_context_name, "zaru-business");
    }

    fn a_workload() -> (
        crate::domain::workload_identity_exchange::WorkloadInitiator,
        UserIdentity,
    ) {
        let initiator = crate::domain::workload_identity_exchange::WorkloadInitiator {
            binding: crate::domain::workload_identity_exchange::MachineTokenBinding {
                id: uuid::Uuid::new_v4(),
                revision: 4,
            },
            issuer: uuid::Uuid::new_v4(),
            src: json!({ "sha": "0123abcd", "run_url": "https://ci.example/runs/1" }),
        };
        let sub = initiator.subject(&TenantId::consumer());
        let identity = initiator.identity(&sub, &TenantId::consumer());
        (initiator, identity)
    }

    /// AEGIS ADR-164 W9: a workflow run a workload's session starts records
    /// the workload's subject, its kind and the workload itself.
    #[tokio::test]
    async fn a_workload_started_run_records_its_kind_and_initiator() {
        let (initiator, workload) = a_workload();
        let record = started_record(Some(&workload), Some(initiator.clone())).await;
        assert_eq!(
            record.initiating_user_sub.as_deref(),
            Some(workload.sub.as_str())
        );
        assert_eq!(
            record.initiating_identity_kind,
            Some(workload.identity_kind)
        );
        assert_eq!(record.workload_initiator, Some(initiator));
    }

    /// AEGIS ADR-167 D1: a run started over a SEAL envelope keeps the
    /// envelope on its start record (its session's id and its digest),
    /// beside the workload that started it; a run no envelope started keeps
    /// none.
    #[tokio::test]
    async fn a_run_keeps_the_seal_envelope_that_started_it() {
        let (initiator, workload) = a_workload();
        let sealed = crate::domain::seal_session::SealStartAttestation {
            session_id: "5e55-1011".to_string(),
            envelope_digest: "ab".repeat(32),
        };
        let record = started_record_sealed(
            Some(&workload),
            Some(initiator.clone()),
            Some(sealed.clone()),
        )
        .await;
        assert_eq!(record.seal_attestation, Some(sealed));
        assert_eq!(record.workload_initiator, Some(initiator.clone()));

        let unsealed = started_record(Some(&workload), Some(initiator)).await;
        assert_eq!(unsealed.seal_attestation, None);
    }

    /// The profiles of one owner, read only as that owner reads them.
    struct OwnersProfiles {
        owner: &'static str,
        profile: uuid::Uuid,
    }

    #[async_trait]
    impl crate::application::profile_service::RunProfiles for OwnersProfiles {
        async fn contexts_of(
            &self,
            _tenant: &TenantId,
            person: Option<&str>,
            id: uuid::Uuid,
        ) -> Result<
            serde_json::Map<String, serde_json::Value>,
            crate::application::profile_service::ProfileError,
        > {
            if id == self.profile && person == Some(self.owner) {
                Ok(serde_json::Map::new())
            } else {
                Err(crate::application::profile_service::ProfileError::NotFound)
            }
        }
        async fn admission_of(
            &self,
            _tenant: &TenantId,
            _person: Option<&str>,
            _id: uuid::Uuid,
        ) -> Result<
            crate::application::profile_service::ProfileAdmission,
            crate::application::profile_service::ProfileError,
        > {
            Err(crate::application::profile_service::ProfileError::NotFound)
        }
        async fn owner_of(&self, _tenant: &TenantId, id: uuid::Uuid) -> Option<String> {
            (id == self.profile).then(|| self.owner.to_string())
        }
    }

    /// AEGIS ADR-164 W6: a run a workload's session starts carries its
    /// binding's profile, and the start reads that profile as its owner
    /// reads it, as each of the session's calls is read. The workload's own
    /// subject owns no profile, so read as the workload the start was
    /// refused "The profile chosen for this run no longer exists."
    #[tokio::test]
    async fn a_workload_started_run_reads_its_binding_profile_as_its_owner() {
        let (initiator, workload) = a_workload();
        let profile = uuid::Uuid::new_v4();
        let workflow = build_test_workflow("deploy");
        let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
        workflow_repo
            .save_for_tenant(&TenantId::consumer(), &workflow)
            .await
            .unwrap();
        let execution_repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let engine = Arc::new(RecordingWorkflowEngine::new("temporal-run-wi"));
        let service = StandardStartWorkflowExecutionUseCase::new(
            workflow_repo,
            execution_repo.clone(),
            Arc::new(tokio::sync::RwLock::new(Some(engine))),
            Arc::new(EventBus::new(32)),
        );
        service.set_run_contexts(Arc::new(TenantTier("zaru-business")));
        service.set_profiles(Arc::new(OwnersProfiles {
            owner: "binding-owner-sub",
            profile,
        }));
        let request = |input: serde_json::Value| StartWorkflowExecutionRequest {
            key_scopes: None,
            workload_initiator: Some(initiator.clone()),
            seal_attestation: None,
            workflow_id: workflow.metadata.name.clone(),
            input,
            blackboard: None,
            version: None,
            tenant_id: Some(TenantId::consumer()),
            security_context_name: None,
            intent: None,
        };

        let started = service
            .start_execution_for_tenant(
                &TenantId::consumer(),
                request(
                    json!({ crate::domain::execution::PROFILE_INPUT_KEY: profile.to_string() }),
                ),
                Some(&workload),
            )
            .await
            .expect("the workload's run starts under its binding's profile");
        let record = execution_repo
            .find_by_id_for_tenant(
                &TenantId::consumer(),
                ExecutionId::from_string(&started.execution_id).unwrap(),
            )
            .await
            .unwrap()
            .expect("the workflow execution is stored");
        assert_eq!(
            record.initiating_user_sub.as_deref(),
            Some(workload.sub.as_str())
        );

        // A profile its owner does not hold is still refused.
        let refused = service
            .start_execution_for_tenant(
                &TenantId::consumer(),
                request(json!({
                    crate::domain::execution::PROFILE_INPUT_KEY: uuid::Uuid::new_v4().to_string()
                })),
                Some(&workload),
            )
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("no longer exists"),
            "{refused}"
        );
    }

    /// Carbon Forge ADR-0217 D2.4, Update of 2026-12-30, and ADR-0229 D1.3:
    /// a proposed run and a shadow run whose workflow declares a persistent
    /// workspace are refused before anything is on record or sent to the
    /// engine, whether their input or only their workload's token says what
    /// they are. A run of the trunk starts.
    #[tokio::test]
    async fn a_proposed_or_shadow_run_starts_on_no_persistent_workspace() {
        let trunk = json!({
            "iss": crate::domain::workload_identity::CARBON_FORGE_ISSUER,
            "sub": "carbon-forge:instance:i:workspace:w:tree:t:pipeline:ci",
            "run_on": "trunk",
            "run_event": "manual",
            "pipeline_from": "trunk",
            "deploy_environment": true,
        });
        let mut lanes_own_file = trunk.clone();
        lanes_own_file["run_on"] = json!("lane");
        lanes_own_file["pipeline_from"] = json!("lane");
        let mut shadow = trunk.clone();
        shadow["deploy_environment"] = json!(false);
        let marked = json!({ "carbon_pipeline": { "proposed": true } });

        let mut wrong = Vec::new();
        for (what, input, src, starts) in [
            ("proposed by its input", marked, trunk.clone(), false),
            ("proposed by its token", json!({}), lanes_own_file, false),
            ("a shadow by its token", json!({}), shadow, false),
            ("of the trunk", json!({}), trunk, true),
        ] {
            let mut workflow = build_test_workflow("lane-ci");
            workflow.spec.storage.workspace = Some(
                serde_json::from_value(json!({
                    "storage_class": "persistent",
                    "volume_id": uuid::Uuid::new_v4().to_string(),
                }))
                .unwrap(),
            );
            let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
            workflow_repo
                .save_for_tenant(&TenantId::consumer(), &workflow)
                .await
                .unwrap();
            let execution_repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
            let engine = Arc::new(RecordingWorkflowEngine::new("temporal-run-volume"));
            let service = StandardStartWorkflowExecutionUseCase::new(
                workflow_repo,
                execution_repo.clone(),
                Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
                Arc::new(EventBus::new(32)),
            );
            service.set_run_contexts(Arc::new(TenantTier("zaru-business")));
            let (mut initiator, _) = a_workload();
            initiator.src = src;
            let caller = initiator.identity(
                &initiator.subject(&TenantId::consumer()),
                &TenantId::consumer(),
            );

            let answer = service
                .start_execution_for_tenant(
                    &TenantId::consumer(),
                    StartWorkflowExecutionRequest {
                        key_scopes: None,
                        workload_initiator: Some(initiator),
                        seal_attestation: None,
                        workflow_id: workflow.metadata.name.clone(),
                        input,
                        blackboard: None,
                        version: None,
                        tenant_id: Some(TenantId::consumer()),
                        security_context_name: None,
                        intent: None,
                    },
                    Some(&caller),
                )
                .await;
            let on_record = execution_repo
                .find_by_workflow_for_tenant(&TenantId::consumer(), workflow.id, 10, 0)
                .await
                .unwrap()
                .len();
            let sent = engine.calls().len();
            let said = match answer {
                Ok(_) => "started".to_string(),
                Err(e) => e.to_string(),
            };
            let as_due = if starts {
                said == "started" && (on_record, sent) == (1, 1)
            } else {
                said.contains("no persistent volume") && (on_record, sent) == (0, 0)
            };
            if !as_due {
                wrong.push(format!(
                    "a run {what}: {said} ({on_record} on record, {sent} sent)"
                ));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// Carbon Forge ADR-0217 D2.4 and ADR-0229 D1.3: a proposed run and a
    /// shadow run are given no repository and no attachment of their starter,
    /// whether their input or only their workload's token says what they are.
    /// Nothing is on record or sent to the engine. A run of the trunk keeps
    /// its attachments.
    #[tokio::test]
    async fn a_proposed_or_shadow_run_is_given_no_files_of_its_starter() {
        let trunk = json!({
            "iss": crate::domain::workload_identity::CARBON_FORGE_ISSUER,
            "sub": "carbon-forge:instance:i:workspace:w:tree:t:pipeline:ci",
            "run_on": "trunk",
            "run_event": "manual",
            "pipeline_from": "trunk",
            "deploy_environment": true,
        });
        let mut lanes_own_file = trunk.clone();
        lanes_own_file["run_on"] = json!("lane");
        lanes_own_file["pipeline_from"] = json!("lane");
        let mut shadow = trunk.clone();
        shadow["deploy_environment"] = json!(false);
        let started_from = crate::domain::execution::STARTED_FROM_INPUT_KEY;
        let repositories = json!([{ "binding_id": uuid::Uuid::new_v4().to_string() }]);
        let attachments = json!([{
            "volume_id": uuid::Uuid::new_v4().to_string(),
            "path": "/notes.txt",
            "name": "notes.txt",
            "mime_type": "text/plain",
            "size": 5,
        }]);

        let mut wrong = Vec::new();
        for (what, input, src, held) in [
            (
                "proposed by its input",
                json!({ "carbon_pipeline": { "proposed": true } }),
                trunk.clone(),
                true,
            ),
            (
                "started from a proposed run",
                json!({ started_from: { "as": "proposed" } }),
                trunk.clone(),
                true,
            ),
            ("proposed by its token", json!({}), lanes_own_file, true),
            ("a shadow by its token", json!({}), shadow, true),
            ("of the trunk", json!({}), trunk, false),
        ] {
            for (key, value) in [
                ("repositories", &repositories),
                ("attachments", &attachments),
            ] {
                // A trunk's repositories need a repository service.
                if !held && key == "repositories" {
                    continue;
                }
                let workflow = build_test_workflow("lane-ci");
                let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
                workflow_repo
                    .save_for_tenant(&TenantId::consumer(), &workflow)
                    .await
                    .unwrap();
                let execution_repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
                let engine = Arc::new(RecordingWorkflowEngine::new("temporal-run-files"));
                let service = StandardStartWorkflowExecutionUseCase::new(
                    workflow_repo,
                    execution_repo.clone(),
                    Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
                    Arc::new(EventBus::new(32)),
                );
                service.set_run_contexts(Arc::new(TenantTier("zaru-business")));
                let (mut initiator, _) = a_workload();
                initiator.src = src.clone();
                let caller = initiator.identity(
                    &initiator.subject(&TenantId::consumer()),
                    &TenantId::consumer(),
                );
                let mut input = input.clone();
                input[key] = value.clone();

                let answer = service
                    .start_execution_for_tenant(
                        &TenantId::consumer(),
                        StartWorkflowExecutionRequest {
                            key_scopes: None,
                            workload_initiator: Some(initiator),
                            seal_attestation: None,
                            workflow_id: workflow.metadata.name.clone(),
                            input,
                            blackboard: None,
                            version: None,
                            tenant_id: Some(TenantId::consumer()),
                            security_context_name: None,
                            intent: None,
                        },
                        Some(&caller),
                    )
                    .await;
                let on_record = execution_repo
                    .find_by_workflow_for_tenant(&TenantId::consumer(), workflow.id, 10, 0)
                    .await
                    .unwrap()
                    .len();
                let sent = engine.calls().len();
                let said = match answer {
                    Ok(_) => "started".to_string(),
                    Err(e) => e.to_string(),
                };
                let as_due = if held {
                    said.contains(&format!("was given {key}")) && (on_record, sent) == (0, 0)
                } else {
                    said == "started" && (on_record, sent) == (1, 1)
                };
                if !as_due {
                    wrong.push(format!(
                        "a run {what} with {key}: {said} ({on_record} on record, {sent} sent)"
                    ));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// Carbon Forge ADR-0217 D2.4 and ADR-0229 D1.3: a proposed run and a
    /// shadow run act with no person's profile, whether their workflow names
    /// it or the person who starts them. Nothing is on record or sent to the
    /// engine. The profile of a workload's binding, which its session gives
    /// every run it starts, refuses none.
    #[tokio::test]
    async fn a_proposed_or_shadow_run_starts_on_no_profile_of_a_person() {
        let started_from = crate::domain::execution::STARTED_FROM_INPUT_KEY;
        let profile = uuid::Uuid::new_v4();
        let (initiator, workload) = a_workload();
        let person = identity(
            "binding-owner-sub",
            crate::domain::iam::IdentityKind::ConsumerUser {
                zaru_tier: crate::domain::iam::ZaruTier::Pro,
                tenant_id: TenantId::consumer(),
            },
        );
        let proposed = json!({ "carbon_pipeline": { "proposed": true } });
        let shadow = json!({ started_from: { "as": "shadow" } });
        let trunk = json!({});

        let mut wrong = Vec::new();
        for (input, whose, by_workload, starts) in [
            (&proposed, "workflow", false, false),
            (&proposed, "workflow", true, false),
            (&proposed, "starter", false, false),
            (&proposed, "starter", true, true),
            (&shadow, "workflow", false, false),
            (&shadow, "starter", false, false),
            (&trunk, "workflow", false, true),
            (&trunk, "starter", false, true),
        ] {
            let what = format!("on {input}, its {whose}'s, by a workload: {by_workload}");
            let mut workflow = build_test_workflow("lane-ci");
            workflow.spec.profile = (whose == "workflow").then_some(profile);
            let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
            workflow_repo
                .save_for_tenant(&TenantId::consumer(), &workflow)
                .await
                .unwrap();
            let execution_repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
            let engine = Arc::new(RecordingWorkflowEngine::new("temporal-run-profile"));
            let service = StandardStartWorkflowExecutionUseCase::new(
                workflow_repo,
                execution_repo.clone(),
                Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
                Arc::new(EventBus::new(32)),
            );
            service.set_run_contexts(Arc::new(TenantTier("zaru-business")));
            service.set_profiles(Arc::new(OwnersProfiles {
                owner: "binding-owner-sub",
                profile,
            }));
            let mut input = input.clone();
            if whose == "starter" {
                input[crate::domain::execution::PROFILE_INPUT_KEY] = json!(profile.to_string());
            }
            let caller = if by_workload { &workload } else { &person };

            let answer = service
                .start_execution_for_tenant(
                    &TenantId::consumer(),
                    StartWorkflowExecutionRequest {
                        key_scopes: None,
                        workload_initiator: by_workload.then(|| initiator.clone()),
                        seal_attestation: None,
                        workflow_id: workflow.metadata.name.clone(),
                        input,
                        blackboard: None,
                        version: None,
                        tenant_id: Some(TenantId::consumer()),
                        security_context_name: None,
                        intent: None,
                    },
                    Some(caller),
                )
                .await;
            let on_record = execution_repo
                .find_by_workflow_for_tenant(&TenantId::consumer(), workflow.id, 10, 0)
                .await
                .unwrap()
                .len();
            let sent = engine.calls().len();
            let said = match answer {
                Ok(_) => "started".to_string(),
                Err(e) => e.to_string(),
            };
            let as_due = if starts {
                said == "started" && (on_record, sent) == (1, 1)
            } else {
                said.contains("no person's profile") && (on_record, sent) == (0, 0)
            };
            if !as_due {
                wrong.push(format!(
                    "a run {what}: {said} ({on_record} on record, {sent} sent)"
                ));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// An operator's run records the operator's kind, a person's run the
    /// person's; neither records a workload, even one its request names. A
    /// service account's records none of the three.
    #[tokio::test]
    async fn a_person_or_operator_started_run_records_its_kind_and_no_workload() {
        let (initiator, _) = a_workload();
        let operator = identity(
            "u-operator",
            crate::domain::iam::IdentityKind::Operator {
                aegis_role: crate::domain::iam::AegisRole::Operator,
            },
        );
        let person = identity(
            "u-starter",
            crate::domain::iam::IdentityKind::ConsumerUser {
                zaru_tier: crate::domain::iam::ZaruTier::Pro,
                tenant_id: TenantId::consumer(),
            },
        );
        for caller in [&operator, &person] {
            let record = started_record(Some(caller), Some(initiator.clone())).await;
            assert_eq!(
                record.initiating_user_sub.as_deref(),
                Some(caller.sub.as_str())
            );
            assert_eq!(
                record.initiating_identity_kind.as_ref(),
                Some(&caller.identity_kind)
            );
            assert_eq!(record.workload_initiator, None);
        }
    }

    /// AEGIS security-audits/015: a workflow execution records what kind of
    /// person started it, so a state's manifest naming the tenant users'
    /// context is judged by its starter; a service account or no caller
    /// records none.
    #[tokio::test]
    async fn a_workflow_execution_records_its_starters_identity_kind() {
        let tenant_user_kind = crate::domain::iam::IdentityKind::TenantUser {
            tenant_slug: "acme".to_string(),
        };
        let tenant_user = identity("u-tenant", tenant_user_kind.clone());
        assert_eq!(
            started_record(Some(&tenant_user), None)
                .await
                .initiating_identity_kind,
            Some(tenant_user_kind)
        );

        let worker = identity(
            "service-account-aegis-temporal-worker",
            crate::domain::iam::IdentityKind::ServiceAccount {
                client_id: "aegis-temporal-worker".to_string(),
            },
        );
        let record = started_record(Some(&worker), Some(a_workload().0)).await;
        assert_eq!(record.initiating_user_sub, None);
        assert_eq!(record.initiating_identity_kind, None);
        assert_eq!(record.workload_initiator, None);
        assert_eq!(
            started_record(Some(&worker), None)
                .await
                .initiating_identity_kind,
            None
        );
        assert_eq!(
            started_record(None, None).await.initiating_identity_kind,
            None
        );
    }

    /// AEGIS ADR-132's Update, G2: a workflow execution records the person
    /// who started it, so the agents its states run act for that person; a
    /// service account or no caller records none.
    #[tokio::test]
    async fn a_workflow_execution_records_the_person_who_started_it_and_never_a_service_account() {
        let person = identity(
            "u-starter",
            crate::domain::iam::IdentityKind::ConsumerUser {
                zaru_tier: crate::domain::iam::ZaruTier::Pro,
                tenant_id: TenantId::consumer(),
            },
        );
        assert_eq!(
            started_by(Some(&person)).await.as_deref(),
            Some("u-starter")
        );

        let worker = identity(
            "service-account-aegis-temporal-worker",
            crate::domain::iam::IdentityKind::ServiceAccount {
                client_id: "aegis-temporal-worker".to_string(),
            },
        );
        assert_eq!(started_by(Some(&worker)).await, None);
        assert_eq!(started_by(None).await, None);
    }

    /// AEGIS ADR-072 §9 (aegis-architecture ITEM-83): a workflow run an
    /// exhausted window refuses answers the typed refusal, so the REST answer
    /// can be 429 with its headers; nothing is started.
    #[tokio::test]
    async fn a_rate_limited_workflow_run_answers_the_typed_refusal() {
        use crate::domain::rate_limit::test_support::{refusal_in, Exhausted, TenAMinute};
        use crate::domain::rate_limit::{RateLimitBucket, RateLimitResourceType};
        let workflow = build_test_workflow("rate-limited");
        let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
        workflow_repo
            .save_for_tenant(&TenantId::consumer(), &workflow)
            .await
            .unwrap();
        let engine = Arc::new(RecordingWorkflowEngine::new("temporal-run-429"));
        let service = StandardStartWorkflowExecutionUseCase::new(
            workflow_repo,
            Arc::new(InMemoryWorkflowExecutionRepository::new()),
            Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
            Arc::new(EventBus::new(32)),
        )
        .with_rate_limiting(Arc::new(Exhausted), Arc::new(TenAMinute));

        let refused = service
            .start_execution_for_tenant(
                &TenantId::consumer(),
                StartWorkflowExecutionRequest {
                    key_scopes: None,
                    workload_initiator: None,
                    seal_attestation: None,
                    workflow_id: workflow.metadata.name.clone(),
                    input: json!({}),
                    blackboard: None,
                    version: None,
                    tenant_id: Some(TenantId::consumer()),
                    security_context_name: None,
                    intent: None,
                },
                None,
            )
            .await
            .expect_err("an exhausted window refuses the run");

        let limit = refusal_in(&refused).unwrap_or_else(|| {
            panic!("the refusal carries no rate limit, only the sentence: {refused}")
        });
        assert_eq!(
            (
                &limit.resource_type,
                limit.bucket,
                limit.limit,
                limit.remaining,
                limit.retry_after_seconds
            ),
            (
                &RateLimitResourceType::WorkflowExecution,
                Some(RateLimitBucket::PerMinute),
                10,
                0,
                42
            )
        );
        assert!(engine.calls().is_empty(), "a refused run started");
    }

    /// aegis-architecture ITEM-297 (DEC-72 CLAUSE-672, CLAUSE-675): a run
    /// whose limit cannot be checked, because the policy does not resolve or
    /// the counter store fails, is refused, retryably, and nothing starts:
    /// the limit fails closed, never open.
    #[tokio::test]
    async fn a_workflow_run_whose_rate_limit_cannot_be_checked_is_refused() {
        use crate::domain::rate_limit::test_support::{
            unchecked_in, Broken, Exhausted, TenAMinute, Unresolvable,
        };
        use crate::domain::rate_limit::{
            RateLimitEnforcer, RateLimitPolicyResolver, RateLimitResourceType,
        };
        let cases: Vec<(Arc<dyn RateLimitEnforcer>, Arc<dyn RateLimitPolicyResolver>)> = vec![
            (Arc::new(Exhausted), Arc::new(Unresolvable)),
            (Arc::new(Broken), Arc::new(TenAMinute)),
        ];
        for (enforcer, resolver) in cases {
            let workflow = build_test_workflow("unchecked");
            let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
            workflow_repo
                .save_for_tenant(&TenantId::consumer(), &workflow)
                .await
                .unwrap();
            let engine = Arc::new(RecordingWorkflowEngine::new("temporal-run-503"));
            let service = StandardStartWorkflowExecutionUseCase::new(
                workflow_repo,
                Arc::new(InMemoryWorkflowExecutionRepository::new()),
                Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
                Arc::new(EventBus::new(32)),
            )
            .with_rate_limiting(enforcer, resolver);

            let refused = service
                .start_execution_for_tenant(
                    &TenantId::consumer(),
                    StartWorkflowExecutionRequest {
                        key_scopes: None,
                        workload_initiator: None,
                        seal_attestation: None,
                        workflow_id: workflow.metadata.name.clone(),
                        input: json!({}),
                        blackboard: None,
                        version: None,
                        tenant_id: Some(TenantId::consumer()),
                        security_context_name: None,
                        intent: None,
                    },
                    None,
                )
                .await
                .expect_err("a run whose limit cannot be checked is refused");

            let unchecked = unchecked_in(&refused)
                .unwrap_or_else(|| panic!("the refusal is not the unchecked one: {refused}"));
            assert_eq!(
                unchecked.resource_type,
                RateLimitResourceType::WorkflowExecution
            );
            assert!(unchecked.retry_after_seconds > 0);
            assert!(
                engine.calls().is_empty(),
                "a run whose limit was not checked started"
            );
        }
    }

    #[tokio::test]
    async fn start_execution_wraps_scalar_input_seeds_blackboard_and_publishes_event() {
        let workflow = build_test_workflow("build-and-test");
        let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
        workflow_repo
            .save_for_tenant(&TenantId::consumer(), &workflow)
            .await
            .unwrap();
        let execution_repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let engine = Arc::new(RecordingWorkflowEngine::new("temporal-run-123"));
        let event_bus = Arc::new(EventBus::new(32));
        let mut receiver = event_bus.subscribe();

        let service = StandardStartWorkflowExecutionUseCase::new(
            workflow_repo.clone(),
            execution_repo.clone(),
            Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
            event_bus,
        );

        service.set_run_contexts(Arc::new(TenantTier("zaru-business")));

        let result = service
            .start_execution(StartWorkflowExecutionRequest {
                key_scopes: None,
                workload_initiator: None,
                seal_attestation: None,
                workflow_id: workflow.metadata.name.clone(),
                input: json!("run-ci"),
                blackboard: Some(json!({
                    "judges": ["lint-judge", "security-judge"],
                    "validation_threshold": 0.85
                })),
                version: None,
                tenant_id: Some(TenantId::consumer()),
                security_context_name: None,
                intent: None,
            })
            .await
            .unwrap();

        assert_eq!(result.status, "running");
        assert_eq!(result.temporal_run_id, "temporal-run-123");

        let calls = engine.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].workflow_id, workflow.id.to_string());
        assert_eq!(calls[0].input.get("input"), Some(&json!("run-ci")));
        assert_eq!(
            calls[0]
                .blackboard
                .as_ref()
                .and_then(|blackboard| blackboard.get("validation_threshold")),
            Some(&json!(0.85))
        );
        assert_eq!(calls[0].execution_id.to_string(), result.execution_id);

        let execution_id = ExecutionId::from_string(&result.execution_id).unwrap();
        let persisted = execution_repo
            .find_by_id_for_tenant(&TenantId::consumer(), execution_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            persisted.blackboard.get("validation_threshold"),
            Some(&json!(0.85))
        );
        assert_eq!(
            persisted.blackboard.get("judges"),
            Some(&json!(["lint-judge", "security-judge"]))
        );

        let event = receiver.recv().await.unwrap();
        match event {
            DomainEvent::Workflow(WorkflowEvent::WorkflowExecutionStarted {
                execution_id,
                workflow_id,
                ..
            }) => {
                assert_eq!(execution_id.to_string(), result.execution_id);
                assert_eq!(workflow_id, workflow.id);
            }
            other => panic!("unexpected event type: {other:?}"),
        }
    }

    #[tokio::test]
    async fn start_execution_saves_before_engine_connection_check() {
        let workflow = build_test_workflow("save-first-workflow");
        let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
        workflow_repo
            .save_for_tenant(&TenantId::consumer(), &workflow)
            .await
            .unwrap();
        let execution_repo = Arc::new(InMemoryWorkflowExecutionRepository::new());

        let service = StandardStartWorkflowExecutionUseCase::new(
            workflow_repo,
            execution_repo.clone(),
            Arc::new(tokio::sync::RwLock::new(None)),
            Arc::new(EventBus::new(8)),
        );

        service.set_run_contexts(Arc::new(TenantTier("zaru-business")));

        let err = service
            .start_execution(StartWorkflowExecutionRequest {
                key_scopes: None,
                workload_initiator: None,
                seal_attestation: None,
                workflow_id: workflow.metadata.name.clone(),
                input: json!({ "branch": "main" }),
                blackboard: None,
                version: None,
                tenant_id: Some(TenantId::consumer()),
                security_context_name: None,
                intent: None,
            })
            .await
            .unwrap_err();

        assert!(err
            .to_string()
            .contains("Workflow engine not connected yet"));
        let engine = err
            .downcast_ref::<crate::application::ports::WorkflowEngineUnavailable>()
            .expect("an engine that is not there is told from any other failure");
        assert!(!engine.may_have_started, "nothing was sent");

        let active = execution_repo
            .find_active_for_tenant(&TenantId::consumer())
            .await
            .unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].workflow_id, workflow.id);
    }

    #[tokio::test]
    async fn start_execution_rejects_non_object_blackboard() {
        let workflow = build_test_workflow("invalid-blackboard");
        let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
        workflow_repo
            .save_for_tenant(&TenantId::consumer(), &workflow)
            .await
            .unwrap();
        let execution_repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let engine = Arc::new(RecordingWorkflowEngine::new("temporal-run-invalid"));

        let service = StandardStartWorkflowExecutionUseCase::new(
            workflow_repo,
            execution_repo,
            Arc::new(tokio::sync::RwLock::new(Some(engine))),
            Arc::new(EventBus::new(8)),
        );

        service.set_run_contexts(Arc::new(TenantTier("zaru-business")));

        let err = service
            .start_execution(StartWorkflowExecutionRequest {
                key_scopes: None,
                workload_initiator: None,
                seal_attestation: None,
                workflow_id: workflow.metadata.name.clone(),
                input: json!({ "target": "release" }),
                blackboard: Some(json!(["not", "an", "object"])),
                version: None,
                tenant_id: Some(TenantId::consumer()),
                security_context_name: None,
                intent: None,
            })
            .await
            .unwrap_err();

        assert!(err
            .to_string()
            .contains("Workflow blackboard overrides must be a JSON/YAML object"));
    }

    #[tokio::test]
    async fn start_execution_rejects_reserved_blackboard_keys() {
        let workflow = build_test_workflow("reserved-blackboard");
        let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
        workflow_repo
            .save_for_tenant(&TenantId::consumer(), &workflow)
            .await
            .unwrap();
        let execution_repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let engine = Arc::new(RecordingWorkflowEngine::new("temporal-run-reserved"));

        let service = StandardStartWorkflowExecutionUseCase::new(
            workflow_repo,
            execution_repo,
            Arc::new(tokio::sync::RwLock::new(Some(engine))),
            Arc::new(EventBus::new(8)),
        );

        service.set_run_contexts(Arc::new(TenantTier("zaru-business")));

        let err = service
            .start_execution(StartWorkflowExecutionRequest {
                key_scopes: None,
                workload_initiator: None,
                seal_attestation: None,
                workflow_id: workflow.metadata.name.clone(),
                input: json!({ "target": "release" }),
                blackboard: Some(json!({ "input": "reserved" })),
                version: None,
                tenant_id: Some(TenantId::consumer()),
                security_context_name: None,
                intent: None,
            })
            .await
            .unwrap_err();

        assert!(err.to_string().contains("reserved key 'input'"));
    }

    /// AEGIS ITEM-176: a caller's blackboard never names a volume or a
    /// storage path a state mounts: the run's workspace keys, and every
    /// `*_volume_id` and `*_remote_path` key the worker resolves a mount
    /// from.
    #[test]
    fn blackboard_overrides_never_name_a_mount() {
        for key in [
            "workspace_volume_id",
            "workspace_volume_id_remote_path",
            "data_volume_id",
            "scratch_remote_path",
        ] {
            let overrides = serde_json::Value::Object(serde_json::Map::from_iter([(
                key.to_string(),
                json!("/aegis/volumes"),
            )]));
            let err = StandardStartWorkflowExecutionUseCase::normalize_blackboard(Some(overrides))
                .expect_err("a key that drives a mount is reserved");
            assert!(
                err.to_string().contains(&format!("reserved key '{key}'")),
                "{key}: {err}"
            );
        }
        let plain = json!({ "volume_note": "a key that names no mount" });
        assert!(StandardStartWorkflowExecutionUseCase::normalize_blackboard(Some(plain)).is_ok());
    }

    #[tokio::test]
    async fn start_execution_resolves_workflow_by_uuid_identifier() {
        let workflow = build_test_workflow("uuid-resolve-workflow");
        let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
        workflow_repo
            .save_for_tenant(&TenantId::consumer(), &workflow)
            .await
            .unwrap();
        let execution_repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let engine = Arc::new(RecordingWorkflowEngine::new("temporal-run-xyz"));

        let service = StandardStartWorkflowExecutionUseCase::new(
            workflow_repo,
            execution_repo,
            Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
            Arc::new(EventBus::new(8)),
        );

        service.set_run_contexts(Arc::new(TenantTier("zaru-business")));

        let response = service
            .start_execution(StartWorkflowExecutionRequest {
                key_scopes: None,
                workload_initiator: None,
                seal_attestation: None,
                workflow_id: workflow.id.to_string(),
                input: json!({ "target": "release" }),
                blackboard: None,
                version: None,
                tenant_id: Some(TenantId::consumer()),
                security_context_name: None,
                intent: None,
            })
            .await
            .unwrap();

        let calls = engine.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].workflow_id, workflow.id.to_string());
        assert_eq!(calls[0].input.get("target"), Some(&json!("release")));
        assert_eq!(response.temporal_run_id, "temporal-run-xyz");
    }

    #[tokio::test]
    async fn start_execution_persists_temporal_linkage_after_temporal_start() {
        let workflow = build_test_workflow("temporal-linkage-workflow");
        let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
        workflow_repo
            .save_for_tenant(&TenantId::consumer(), &workflow)
            .await
            .unwrap();
        let execution_repo = Arc::new(RecordingWorkflowExecutionRepository::default());
        let engine = Arc::new(RecordingWorkflowEngine::new("temporal-run-456"));

        let service = StandardStartWorkflowExecutionUseCase::new(
            workflow_repo,
            execution_repo.clone(),
            Arc::new(tokio::sync::RwLock::new(Some(engine))),
            Arc::new(EventBus::new(8)),
        );

        service.set_run_contexts(Arc::new(TenantTier("zaru-business")));

        let response = service
            .start_execution(StartWorkflowExecutionRequest {
                key_scopes: None,
                workload_initiator: None,
                seal_attestation: None,
                workflow_id: workflow.metadata.name.clone(),
                input: json!({ "prompt": "ship it" }),
                blackboard: None,
                version: None,
                tenant_id: Some(TenantId::consumer()),
                security_context_name: None,
                intent: None,
            })
            .await
            .unwrap();

        let execution_id = ExecutionId::from_string(&response.execution_id).unwrap();
        let updates = execution_repo.temporal_linkage_updates();
        assert_eq!(updates.len(), 1);
        assert_eq!(
            updates[0],
            TemporalLinkageCall {
                tenant_id: TenantId::consumer(),
                execution_id,
                temporal_workflow_id: response.execution_id.clone(),
                temporal_run_id: "temporal-run-456".to_string(),
            }
        );
    }

    #[tokio::test]
    async fn start_execution_returns_not_found_for_unknown_workflow() {
        struct EmptyWorkflowRepo;

        #[async_trait]
        impl WorkflowRepository for EmptyWorkflowRepo {
            async fn save_for_tenant(
                &self,
                _tenant_id: &TenantId,
                _workflow: &Workflow,
            ) -> Result<(), RepositoryError> {
                Ok(())
            }

            async fn find_by_id_for_tenant(
                &self,
                _tenant_id: &TenantId,
                _id: WorkflowId,
            ) -> Result<Option<Workflow>, RepositoryError> {
                Ok(None)
            }

            async fn find_by_name_for_tenant(
                &self,
                _tenant_id: &TenantId,
                _name: &str,
            ) -> Result<Option<Workflow>, RepositoryError> {
                Ok(None)
            }

            async fn find_by_name_and_version_for_tenant(
                &self,
                _tenant_id: &TenantId,
                _name: &str,
                _version: &str,
            ) -> Result<Option<Workflow>, RepositoryError> {
                Ok(None)
            }

            async fn list_all_for_tenant(
                &self,
                _tenant_id: &TenantId,
            ) -> Result<Vec<Workflow>, RepositoryError> {
                Ok(vec![])
            }

            async fn list_all(&self) -> Result<Vec<Workflow>, RepositoryError> {
                Ok(vec![])
            }

            async fn resolve_by_name(
                &self,
                _tenant_id: &TenantId,
                _name: &str,
            ) -> Result<Option<Workflow>, RepositoryError> {
                Ok(None)
            }
            async fn resolve_by_name_and_version(
                &self,
                _tenant_id: &TenantId,
                _name: &str,
                _version: &str,
            ) -> Result<Option<Workflow>, RepositoryError> {
                Ok(None)
            }
            async fn list_visible(
                &self,
                _tenant_id: &TenantId,
            ) -> Result<Vec<Workflow>, RepositoryError> {
                Ok(vec![])
            }
            async fn list_global(&self) -> Result<Vec<Workflow>, RepositoryError> {
                Ok(vec![])
            }
            async fn update_scope(
                &self,
                _id: WorkflowId,
                _new_scope: crate::domain::workflow::WorkflowScope,
                _new_tenant_id: &TenantId,
            ) -> Result<(), RepositoryError> {
                Ok(())
            }

            async fn list_by_name_for_tenant(
                &self,
                _tenant_id: &TenantId,
                _name: &str,
            ) -> Result<Vec<Workflow>, RepositoryError> {
                Ok(vec![])
            }

            async fn find_by_name_visible(
                &self,
                _tenant_id: &TenantId,
                _name: &str,
            ) -> Result<Option<Workflow>, RepositoryError> {
                Ok(None)
            }
        }

        let service = StandardStartWorkflowExecutionUseCase::new(
            Arc::new(EmptyWorkflowRepo),
            Arc::new(InMemoryWorkflowExecutionRepository::new()),
            Arc::new(tokio::sync::RwLock::new(None)),
            Arc::new(EventBus::new(8)),
        );

        service.set_run_contexts(Arc::new(TenantTier("zaru-business")));

        let err = service
            .start_execution(StartWorkflowExecutionRequest {
                key_scopes: None,
                workload_initiator: None,
                seal_attestation: None,
                workflow_id: "does-not-exist".to_string(),
                input: json!({}),
                blackboard: None,
                version: None,
                tenant_id: Some(TenantId::consumer()),
                security_context_name: None,
                intent: None,
            })
            .await
            .unwrap_err();

        assert!(err.to_string().contains("Workflow not found"));
    }

    // =========================================================================
    // ADR-092 D7 regression tests: input_schema validation at dispatch
    // =========================================================================

    fn build_workflow_with_schema(name: &str, input_schema: serde_json::Value) -> Workflow {
        let mut states = HashMap::new();
        states.insert(
            StateName::new("START").unwrap(),
            WorkflowState {
                kind: StateKind::System {
                    command: "echo ready".to_string(),
                    env: HashMap::new(),
                    workdir: None,
                },
                transitions: vec![TransitionRule {
                    condition: TransitionCondition::Always,
                    target: StateName::new("END").unwrap(),
                    feedback: None,
                }],
                timeout: None,
                max_state_visits: None,
                outcome: Default::default(),
                needs: Vec::new(),
                concurrency: None,
                services: Vec::new(),
                cache: None,
                artifacts: None,
                environment: None,
            },
        );
        states.insert(
            StateName::new("END").unwrap(),
            WorkflowState {
                kind: StateKind::System {
                    command: "echo done".to_string(),
                    env: HashMap::new(),
                    workdir: None,
                },
                transitions: vec![],
                timeout: None,
                max_state_visits: None,
                outcome: Default::default(),
                needs: Vec::new(),
                concurrency: None,
                services: Vec::new(),
                cache: None,
                artifacts: None,
                environment: None,
            },
        );
        Workflow::new(
            WorkflowMetadata {
                name: name.to_string(),
                version: Some("1.0.0".to_string()),
                description: None,
                labels: HashMap::new(),
                annotations: HashMap::new(),
                input_schema: Some(input_schema),
                output_schema: None,
                output_template: None,
            },
            WorkflowSpec {
                initial_state: StateName::new("START").unwrap(),
                context: HashMap::new(),
                states,
                storage: Default::default(),
                max_total_transitions: None,
                timeout: None,
                default_schedule: None,
                repositories: None,
                profile: None,
                approvals: Vec::new(),
                network: None,
                concurrency: None,
                carbon_forge: None,
            },
        )
        .unwrap()
    }

    /// ADR-092 D7 regression: dispatching a workflow with a required field missing must
    /// return a typed `ExecutionError::InvalidExecutionInput` — never proceed to Temporal.
    #[tokio::test]
    async fn input_schema_validation_rejects_missing_required_field() {
        let schema = json!({
            "type": "object",
            "required": ["branch"],
            "properties": {
                "branch": { "type": "string" }
            }
        });
        let workflow = build_workflow_with_schema("schema-required-field", schema);
        let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
        workflow_repo
            .save_for_tenant(&TenantId::consumer(), &workflow)
            .await
            .unwrap();
        let engine = Arc::new(RecordingWorkflowEngine::new("should-not-be-called"));

        let service = StandardStartWorkflowExecutionUseCase::new(
            workflow_repo,
            Arc::new(InMemoryWorkflowExecutionRepository::new()),
            Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
            Arc::new(EventBus::new(8)),
        );

        service.set_run_contexts(Arc::new(TenantTier("zaru-business")));

        let err = service
            .start_execution(StartWorkflowExecutionRequest {
                key_scopes: None,
                workload_initiator: None,
                seal_attestation: None,
                workflow_id: workflow.metadata.name.clone(),
                input: json!({}), // missing required "branch"
                blackboard: None,
                version: None,
                tenant_id: Some(TenantId::consumer()),
                security_context_name: None,
                intent: None,
            })
            .await
            .unwrap_err();

        assert!(
            err.to_string().contains("Input validation failed"),
            "expected input validation error, got: {err}"
        );
        // The routes answer 422 from the error's type, not from its text.
        assert!(
            matches!(
                err.downcast_ref::<crate::domain::execution::ExecutionError>(),
                Some(crate::domain::execution::ExecutionError::InvalidExecutionInput(_))
            ),
            "not an ExecutionError::InvalidExecutionInput: {err:?}"
        );
        // Temporal must not have been invoked
        assert!(
            engine.calls().is_empty(),
            "Temporal engine must not be called when input validation fails"
        );
    }

    /// ADR-092 D7 regression: dispatching a workflow with valid input matching the declared
    /// input_schema must succeed and proceed to Temporal normally.
    #[tokio::test]
    async fn input_schema_validation_accepts_valid_input() {
        let schema = json!({
            "type": "object",
            "required": ["branch"],
            "properties": {
                "branch": { "type": "string" }
            }
        });
        let workflow = build_workflow_with_schema("schema-valid-input", schema);
        let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
        workflow_repo
            .save_for_tenant(&TenantId::consumer(), &workflow)
            .await
            .unwrap();
        let engine = Arc::new(RecordingWorkflowEngine::new("temporal-run-schema-ok"));

        let service = StandardStartWorkflowExecutionUseCase::new(
            workflow_repo,
            Arc::new(InMemoryWorkflowExecutionRepository::new()),
            Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
            Arc::new(EventBus::new(8)),
        );

        service.set_run_contexts(Arc::new(TenantTier("zaru-business")));

        let result = service
            .start_execution(StartWorkflowExecutionRequest {
                key_scopes: None,
                workload_initiator: None,
                seal_attestation: None,
                workflow_id: workflow.metadata.name.clone(),
                input: json!({ "branch": "main" }),
                blackboard: None,
                version: None,
                tenant_id: Some(TenantId::consumer()),
                security_context_name: None,
                intent: None,
            })
            .await
            .unwrap();

        assert_eq!(result.status, "running");
        assert_eq!(engine.calls().len(), 1);
    }

    // =========================================================================
    // aegis-architecture ITEM-229: an input_schema `$ref` outside the schema
    // is refused, never fetched and never read
    // =========================================================================

    /// A listener on 127.0.0.1 that counts the connections made to it and
    /// closes each at once, so a fetch of a `$ref` naming it is counted and
    /// fails instead of hanging.
    fn counting_listener() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/s.json", listener.local_addr().unwrap());
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                drop(stream);
            }
        });
        (url, hits)
    }

    async fn start_with_schema(name: &str, schema: serde_json::Value) -> String {
        let workflow = build_workflow_with_schema(name, schema);
        let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
        workflow_repo
            .save_for_tenant(&TenantId::consumer(), &workflow)
            .await
            .unwrap();
        let engine = Arc::new(RecordingWorkflowEngine::new("should-not-be-called"));
        let service = StandardStartWorkflowExecutionUseCase::new(
            workflow_repo,
            Arc::new(InMemoryWorkflowExecutionRepository::new()),
            Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
            Arc::new(EventBus::new(8)),
        );
        service.set_run_contexts(Arc::new(TenantTier("zaru-business")));
        let err = service
            .start_execution(StartWorkflowExecutionRequest {
                key_scopes: None,
                workload_initiator: None,
                seal_attestation: None,
                workflow_id: workflow.metadata.name.clone(),
                input: json!({ "x": "anything" }),
                blackboard: None,
                version: None,
                tenant_id: Some(TenantId::consumer()),
                security_context_name: None,
                intent: None,
            })
            .await
            .expect_err("a schema with a $ref outside it must not start");
        assert!(
            engine.calls().is_empty(),
            "Temporal must not be called when the schema is refused"
        );
        err.to_string()
    }

    /// An `http` `$ref` is refused with a sentence naming it, and the
    /// orchestrator makes no request to it (SSRF).
    #[tokio::test]
    async fn an_input_schema_http_ref_is_refused_and_never_fetched() {
        let (url, hits) = counting_listener();
        let message = start_with_schema("schema-http-ref", json!({ "$ref": url.clone() })).await;
        assert!(
            message.contains("outside the schema") && message.contains(&url),
            "got: {message}"
        );
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the $ref target must never be fetched"
        );
    }

    /// A `file` `$ref`, nested under `properties`, is refused, and nothing of
    /// the file reaches the error (local file read).
    #[tokio::test]
    async fn an_input_schema_file_ref_is_refused_and_never_read() {
        let path = std::env::temp_dir().join(format!("item-229-{}.json", uuid::Uuid::new_v4()));
        std::fs::write(
            &path,
            r#"{"leak": "item-229-file-content-must-not-be-read"}"#,
        )
        .unwrap();
        let reference = format!("file://{}#/leak", path.display());
        let message = start_with_schema(
            "schema-file-ref",
            json!({ "type": "object", "properties": { "x": { "$ref": reference } } }),
        )
        .await;
        std::fs::remove_file(&path).ok();
        assert!(message.contains("outside the schema"), "got: {message}");
        assert!(
            !message.contains("item-229-file-content-must-not-be-read"),
            "the file's content must not reach the error: {message}"
        );
    }

    /// A local reference (`#/$defs/...`) still compiles and validates.
    #[tokio::test]
    async fn an_input_schema_local_ref_still_validates() {
        let schema = json!({
            "type": "object",
            "required": ["branch"],
            "properties": { "branch": { "$ref": "#/$defs/name" } },
            "$defs": { "name": { "type": "string" } }
        });
        let message = start_with_schema("schema-local-ref", schema).await;
        assert!(
            message.contains("Input validation failed"),
            "a local $ref is resolved and the input checked against it: {message}"
        );
    }

    // ── ADR-097 footgun #4 regression test ────────────────────────────────
    //
    // The default `start_execution(request)` trait method previously
    // silently coerced a missing `tenant_id` to `TenantId::consumer()`.
    // That was unsafe — system-initiated workflows ended up landing in
    // the shared consumer tenant. The default impl now rejects when
    // `request.tenant_id` is None; callers must either supply a tenant
    // explicitly or invoke `start_execution_for_tenant` deliberately
    // with `TenantId::system()` for system-initiated workflows.
    #[tokio::test]
    async fn start_execution_without_tenant_id_is_rejected() {
        let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
        let engine = Arc::new(RecordingWorkflowEngine::new("ignored"));
        let service = StandardStartWorkflowExecutionUseCase::new(
            workflow_repo,
            Arc::new(InMemoryWorkflowExecutionRepository::new()),
            Arc::new(tokio::sync::RwLock::new(Some(engine.clone()))),
            Arc::new(EventBus::new(8)),
        );
        service.set_run_contexts(Arc::new(TenantTier("zaru-business")));

        let err = service
            .start_execution(StartWorkflowExecutionRequest {
                key_scopes: None,
                workload_initiator: None,
                seal_attestation: None,
                workflow_id: "anything".to_string(),
                input: json!({}),
                blackboard: None,
                version: None,
                tenant_id: None, // ← the footgun condition
                security_context_name: None,
                intent: None,
            })
            .await
            .expect_err("missing tenant_id MUST be rejected (ADR-097)");

        let msg = err.to_string();
        assert!(
            msg.contains("tenant_id is required"),
            "expected ADR-097 rejection message, got: {msg}"
        );
        // Most importantly: the engine was not invoked — no workflow
        // accidentally landed in the consumer tenant.
        assert_eq!(
            engine.calls().len(),
            0,
            "no workflow should be started when tenant_id is missing"
        );
    }
}

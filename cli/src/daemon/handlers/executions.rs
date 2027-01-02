// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Execution handlers: get, cancel, list, delete, stream events, file retrieval.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Extension, FromRef, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, Sse};
use axum::response::IntoResponse;
use futures::StreamExt;
use uuid::Uuid;

use aegis_orchestrator_core::application::cluster::LeftBelow;
use aegis_orchestrator_core::application::execution::ExecutionService;
use aegis_orchestrator_core::application::file_operations_service::{
    FileOperationsError, FileOperationsService, OpenedRunFile, RUN_FILE_PART_BYTES,
};
use aegis_orchestrator_core::application::goal_service::{
    cancel_ending_its_goal, CancelPathError, GoalService,
};
use aegis_orchestrator_core::application::run_access::{
    is_member_now, may_act_on_run, may_remove_run, sees_run, who_asks, Asker, RunAct, RunAnswer,
};
use aegis_orchestrator_core::application::CorrelatedActivityStreamService;
use aegis_orchestrator_core::domain::agent::AgentId;
use aegis_orchestrator_core::domain::execution::{ExecutionError, ExecutionId};
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity};
use aegis_orchestrator_core::domain::repository::{
    ExecutionRepository, ExecutionsOf, ListPage, OperatorRead, WorkflowExecutionRepository,
    WorkflowRepository,
};
use aegis_orchestrator_core::domain::team::{MembershipRepository, TeamRepository};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::{VolumeId, VolumeOwnership};
use aegis_orchestrator_core::presentation::keycloak_auth::ScopeGuard;

use crate::daemon::handlers::workflow_executions::output_for;
use crate::daemon::handlers::{
    is_operator, next_offset_header, tenant_id_from_identity, tenant_id_from_request,
    TENANT_DELEGATION_HEADER,
};
use crate::daemon::state::AppState;

pub(crate) use crate::daemon::handlers::DEFAULT_MAX_EXECUTION_LIST_LIMIT;

/// What the routes of agent runs read of the daemon's state. A state of
/// their own, so that a test serves the routes themselves.
#[derive(Clone)]
pub(crate) struct RunRoutes {
    execution_service: Arc<dyn ExecutionService>,
    execution_repo: Arc<dyn ExecutionRepository>,
    workflow_execution_repo: Arc<dyn WorkflowExecutionRepository>,
    workflow_repo: Arc<dyn WorkflowRepository>,
    activity: Arc<CorrelatedActivityStreamService>,
    files: Arc<FileOperationsService>,
    goals: Option<Arc<GoalService>>,
    teams: Option<Arc<dyn TeamRepository>>,
    memberships: Option<Arc<dyn MembershipRepository>>,
    /// The most executions one list answers.
    max_list_limit: usize,
}

impl FromRef<Arc<AppState>> for RunRoutes {
    fn from_ref(state: &Arc<AppState>) -> Self {
        Self {
            execution_service: state.execution_service.clone(),
            execution_repo: state.execution_repo.clone(),
            workflow_execution_repo: state.workflow_execution_repo.clone(),
            workflow_repo: state.workflow_repo.clone(),
            activity: state.correlated_activity_stream_service.clone(),
            files: state.file_operations_service.clone(),
            goals: state.tool_invocation_service.goal_service().cloned(),
            teams: state.team_repo.clone(),
            memberships: state.membership_repo.clone(),
            max_list_limit: state
                .config
                .spec
                .max_execution_list_limit
                .unwrap_or(DEFAULT_MAX_EXECUTION_LIST_LIMIT),
        }
    }
}

/// A refusal as these routes answer it.
type Refusal = (StatusCode, axum::Json<serde_json::Value>);

/// Whether `identity` is a person. A service account, an operator and a
/// workload are not: what they reach is decided by their kind.
fn is_person(identity: Option<&UserIdentity>) -> bool {
    matches!(
        identity.map(|identity| &identity.identity_kind),
        Some(IdentityKind::ConsumerUser { .. } | IdentityKind::TenantUser { .. })
    )
}

/// The tenant a request about runs acts in: the team a person named
/// (`workspace`, which the tenant middleware admits only for an active
/// member of it, AEGIS ADR-111), and in every other case `otherwise`, the
/// tenant the route takes from the caller alone.
fn run_tenant(
    identity: Option<&UserIdentity>,
    workspace: Option<&TenantId>,
    otherwise: TenantId,
) -> TenantId {
    match workspace {
        Some(team) if team.is_team() && is_person(identity) => team.clone(),
        _ => otherwise,
    }
}

/// How often a followed stream of a team asks whether its reader is still a
/// member: as long as the tenant middleware remembers a membership. Shorter
/// in this crate's tests, which wait for it.
pub(crate) const MEMBERSHIP_ASKED_EVERY: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(30)
};

impl RunRoutes {
    /// Whether `asker` may do `act` with a run `started_by` started in
    /// `tenant` ([`may_act_on_run`]).
    async fn answer(
        &self,
        tenant: &TenantId,
        asker: Asker<'_>,
        started_by: Option<&str>,
        act: RunAct,
    ) -> RunAnswer {
        may_act_on_run(
            self.teams.as_deref(),
            self.memberships.as_deref(),
            asker,
            tenant,
            started_by,
            act,
        )
        .await
    }

    /// [`refuse_non_member`], asked of these routes' stores.
    async fn refuse_non_member(&self, person: &str, tenant: &TenantId) -> Result<(), Refusal> {
        refuse_non_member(
            self.teams.as_deref(),
            self.memberships.as_deref(),
            person,
            tenant,
        )
        .await
    }

    /// Refuses a person whose own tenant is the team `tenant` unless they are
    /// a member of it. The tenant middleware asks that only of a person who
    /// names the team.
    async fn refuse_outsider(
        &self,
        tenant: &TenantId,
        identity: Option<&UserIdentity>,
    ) -> Result<(), Refusal> {
        let Asker::Person(person) = who_asks(identity, tenant) else {
            return Ok(());
        };
        if tenant.is_team() && tenant_id_from_identity(identity) == *tenant {
            self.refuse_non_member(person, tenant).await?;
        }
        Ok(())
    }

    /// Refuses the run `execution_id` unless `tenant` holds it and the caller
    /// may do `act` with it. An operator and a service account are not asked
    /// here, except that an operator who may only read deletes no run.
    async fn refuse_run(
        &self,
        tenant: &TenantId,
        identity: Option<&UserIdentity>,
        execution_id: Uuid,
        act: RunAct,
    ) -> Result<(), Refusal> {
        let asker = who_asks(identity, tenant);
        if asker == Asker::TrustedService {
            if act == RunAct::Delete && !may_remove_run(identity, false, tenant, None).await {
                return Err((
                    StatusCode::FORBIDDEN,
                    axum::Json(serde_json::json!({
                        "error": "An operator who may only read cannot delete a run."
                    })),
                ));
            }
            return Ok(());
        }
        let run = self
            .execution_repo
            .find_by_id_for_tenant(tenant, ExecutionId(execution_id))
            .await
            .map_err(lookup_failed)?
            .ok_or_else(execution_not_found)?;
        let started_by = run.initiating_user_sub.as_deref();
        match self.answer(tenant, asker, started_by, act).await {
            RunAnswer::Allowed => Ok(()),
            RunAnswer::NotFound => Err(execution_not_found()),
            RunAnswer::Refused(why) => Err((
                StatusCode::FORBIDDEN,
                axum::Json(serde_json::json!({"error": why})),
            )),
        }
    }

    /// Refuses `asker` the file `path` of a run's volume in a tenant that
    /// several people share, unless they may read that run's files. The
    /// answer is the one for a volume that does not exist. A person's own
    /// volume is held to its owner where the file is read.
    async fn refuse_volume(
        &self,
        tenant: &TenantId,
        asker: Asker<'_>,
        volume_id: VolumeId,
        path: &str,
    ) -> Result<(), Refusal> {
        let ownership = self
            .files
            .ownership_of_volume(&volume_id, tenant)
            .await
            .map_err(execution_file_error)?;
        let started_by = match ownership {
            None | Some(VolumeOwnership::Persistent { .. }) => return Ok(()),
            Some(VolumeOwnership::Execution { execution_id }) => self
                .execution_repo
                .find_by_id_for_tenant(tenant, execution_id)
                .await
                .map_err(lookup_failed)?
                .and_then(|run| run.initiating_user_sub),
            Some(VolumeOwnership::WorkflowExecution {
                workflow_execution_id,
            }) => self
                .workflow_execution_repo
                .find_by_id_for_tenant(tenant, ExecutionId(workflow_execution_id))
                .await
                .map_err(lookup_failed)?
                .and_then(|run| run.initiating_user_sub),
        };
        let answer = self
            .answer(tenant, asker, started_by.as_deref(), RunAct::ReadFiles)
            .await;
        if answer == RunAnswer::Allowed {
            Ok(())
        } else {
            let unknown = format!("no file {path} in volume {}", volume_id.0);
            Err(execution_file_error(FileOperationsError::NotFound(unknown)))
        }
    }
}

/// Refuses `person` unless they are a member of the team `tenant` is, asked
/// of the stores now ([`is_member_now`]). When that cannot be read, the
/// refusal says so.
pub(crate) async fn refuse_non_member(
    teams: Option<&dyn TeamRepository>,
    memberships: Option<&dyn MembershipRepository>,
    person: &str,
    tenant: &TenantId,
) -> Result<(), Refusal> {
    match is_member_now(teams, memberships, person, tenant).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(not_a_member()),
        Err(error) => {
            tracing::error!(%error, %tenant, "a team membership could not be read");
            Err(membership_not_read())
        }
    }
}

fn execution_not_found() -> Refusal {
    (
        StatusCode::NOT_FOUND,
        axum::Json(serde_json::json!({"error": "Execution not found"})),
    )
}

/// The tenant middleware's answer to a person who names a team they are not
/// a member of.
fn not_a_member() -> Refusal {
    (
        StatusCode::FORBIDDEN,
        axum::Json(serde_json::json!({
            "error": "not_a_team_member",
            "message": "You are not an active member of this team.",
        })),
    )
}

/// The answer to a person of whom nobody can say just now whether they are a
/// member of the team.
fn membership_not_read() -> Refusal {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        axum::Json(serde_json::json!({
            "error": "membership_unavailable",
            "message": "Your membership in this team could not be read just now, so nothing was done. Try again in a moment.",
        })),
    )
}

fn lookup_failed(error: impl std::fmt::Display) -> Refusal {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        axum::Json(serde_json::json!({"error": error.to_string()})),
    )
}

#[derive(serde::Deserialize)]
pub(crate) struct ListExecutionsQuery {
    pub(crate) agent_id: Option<Uuid>,
    pub(crate) workflow_name: Option<String>,
    pub(crate) limit: Option<usize>,
    /// Executions to skip before the page, newest first; 0 when absent.
    pub(crate) offset: Option<usize>,
    /// True answers only the executions that are pending or running. It
    /// goes with `agent_id` or alone, not with `workflow_name`.
    pub(crate) active: Option<bool>,
}

pub(crate) async fn get_execution_handler(
    State(state): State<RunRoutes>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    headers: HeaderMap,
    Path(execution_id): Path<Uuid>,
) -> Result<
    impl axum::response::IntoResponse,
    (axum::http::StatusCode, axum::Json<serde_json::Value>),
> {
    scope_guard.require("execution:read")?;
    let delegation = headers
        .get(TENANT_DELEGATION_HEADER)
        .and_then(|v| v.to_str().ok());
    let identity = identity.as_ref().map(|identity| &identity.0);
    let workspace = workspace.as_ref().map(|workspace| &workspace.0);
    let tenant_id = run_tenant(
        identity,
        workspace,
        tenant_id_from_request(identity, delegation),
    );
    state.refuse_outsider(&tenant_id, identity).await?;
    Ok(execution_or_workflow_status(
        state.execution_repo.as_ref(),
        state.workflow_execution_repo.as_ref(),
        state.workflow_repo.as_ref(),
        &scope_guard,
        identity,
        delegation,
        workspace,
        execution_id,
    )
    .await)
}

/// The status route's answer for `execution_id` as `identity` sees it.
///
/// An operator reads any tenant's execution (ADR-097). Any other caller
/// reads only executions of the tenant its request resolves to, resolved as
/// on every delegated route (ADR-100, [`tenant_id_from_request`]): a service
/// account takes the tenant it names in `X-Tenant-Id` — the Temporal
/// worker's status poll of a user's agent execution. A person who named a
/// team they are a member of (`workspace`) reads the team's executions
/// ([`run_tenant`], [`sees_run`]); without one they keep their own tenant,
/// whatever `delegation` says.
///
/// The answer is `{kind: "agent", id, agent_id, status, tenant_id,
/// started_by}`, the last the object a workflow run's `started_by` is. Once
/// the execution has ended (Completed, Failed or Cancelled) it also carries
/// `final_output`, the output of the last iteration that has one, and
/// `error`, the execution's error, each `null` when there is none, so a
/// caller that finds the run already over (the worker re-attaching to it)
/// reads what it produced. A Pending or Running execution carries neither
/// key.
pub(crate) async fn execution_status(
    execution_repo: &dyn ExecutionRepository,
    identity: Option<&UserIdentity>,
    delegation: Option<&str>,
    workspace: Option<&TenantId>,
    execution_id: Uuid,
) -> (StatusCode, axum::Json<serde_json::Value>) {
    let tenant_id = run_tenant(
        identity,
        workspace,
        tenant_id_from_request(identity, delegation),
    );
    let exec_result = if let Some(operator) = OperatorRead::of_identity(identity) {
        // Operator cross-tenant read (ADR-097) of the path's id: the explicit,
        // audited operator lookup, never `find_by_id_unscoped` (AEGIS DEC-83
        // c7). Each Execution carries its own `tenant_id` for the projection.
        execution_repo
            .find_record_for_operator(&operator, ExecutionId(execution_id))
            .await
    } else {
        execution_repo
            .find_record_for_tenant(&tenant_id, ExecutionId(execution_id))
            .await
    };
    let asker = who_asks(identity, &tenant_id);
    let exec_result = exec_result.map(|found| {
        found.filter(|run| sees_run(asker, &tenant_id, run.initiating_user_sub.as_deref()))
    });
    match exec_result {
        Ok(Some(exec)) => {
            use aegis_orchestrator_core::domain::execution::ExecutionStatus;
            let mut body = serde_json::json!({
                "kind": "agent",
                "id": exec.id.0,
                "agent_id": exec.agent_id.0,
                "status": format!("{:?}", exec.status),
                "tenant_id": exec.tenant_id.as_str(),
                "started_by": exec.started_by(),
            });
            if matches!(
                exec.status,
                ExecutionStatus::Completed | ExecutionStatus::Failed | ExecutionStatus::Cancelled
            ) {
                let final_output = exec
                    .iterations
                    .iter()
                    .rev()
                    .find_map(|iteration| iteration.output.as_deref());
                body["final_output"] = serde_json::json!(final_output);
                body["error"] = serde_json::json!(exec.error);
            }
            (StatusCode::OK, axum::Json(body))
        }
        // Audit 002 §4.37.6 — collapse not-found / not-visible to 404 instead
        // of returning 200 with an error body.
        Ok(None) => (
            StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({"error": "Execution not found"})),
        ),
        Err(e) => {
            tracing::debug!(error = %e, %execution_id, "get_execution failed");
            (
                StatusCode::NOT_FOUND,
                axum::Json(serde_json::json!({"error": "Execution not found"})),
            )
        }
    }
}

/// `GET /v1/executions/{id}`'s answer for an id of either kind.
///
/// An agent execution answers as [`execution_status`] gives it, with
/// `"kind": "agent"`. When no agent execution has the id, a workflow run of
/// the tenant the request resolves to (the same resolution as the agent
/// read, and shown to the same people) answers with `"kind": "workflow"` and
/// the fields `GET /v1/workflows/executions/{id}` gives: `execution_id`,
/// `workflow_id`, `workflow_name`, `status` (lower case, as that route
/// gives it), `current_state`, `started_at`, `last_transition_at` and
/// `tenant_id`; once the run has ended (completed, failed or cancelled) it
/// also carries `final_output`, `null` when the run produced none. That is
/// what the run's steps put out, so a caller whose `scopes` lack
/// `workflow:logs` is answered without it, and `left_out` says so
/// ([`output_for`]). Neither found answers 404 "Execution not found".
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execution_or_workflow_status(
    execution_repo: &dyn ExecutionRepository,
    workflow_execution_repo: &dyn WorkflowExecutionRepository,
    workflow_repo: &dyn WorkflowRepository,
    scopes: &ScopeGuard,
    identity: Option<&UserIdentity>,
    delegation: Option<&str>,
    workspace: Option<&TenantId>,
    execution_id: Uuid,
) -> (StatusCode, axum::Json<serde_json::Value>) {
    let agent_answer = execution_status(
        execution_repo,
        identity,
        delegation,
        workspace,
        execution_id,
    )
    .await;
    if agent_answer.0 != StatusCode::NOT_FOUND {
        return agent_answer;
    }
    let tenant_id = run_tenant(
        identity,
        workspace,
        tenant_id_from_request(identity, delegation),
    );
    let asker = who_asks(identity, &tenant_id);
    let run = match workflow_execution_repo
        .find_by_id_for_tenant(&tenant_id, ExecutionId(execution_id))
        .await
    {
        Ok(Some(run)) if sees_run(asker, &tenant_id, run.initiating_user_sub.as_deref()) => run,
        Ok(_) => return agent_answer,
        Err(e) => {
            tracing::debug!(error = %e, %execution_id, "workflow execution lookup failed");
            return agent_answer;
        }
    };
    let workflow_name = workflow_repo
        .name_visible(&tenant_id, run.workflow_id)
        .await
        .ok()
        .flatten();
    use aegis_orchestrator_core::domain::execution::ExecutionStatus;
    let mut body = serde_json::json!({
        "kind": "workflow",
        "id": run.id.0,
        "execution_id": run.id.0,
        "workflow_id": run.workflow_id.0,
        "workflow_name": workflow_name,
        "status": format!("{:?}", run.status).to_lowercase(),
        "current_state": run.current_state.as_str(),
        "running_states": run.running_states.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
        "edge_id": run.edge_id,
        "started_at": run.started_at,
        "last_transition_at": run.last_transition_at,
        "tenant_id": run.tenant_id.as_str(),
    });
    if matches!(
        run.status,
        ExecutionStatus::Completed | ExecutionStatus::Failed | ExecutionStatus::Cancelled
    ) {
        body["final_output"] = run.final_output.unwrap_or(serde_json::Value::Null);
        body = output_for(scopes, body, &["final_output"]);
    }
    (StatusCode::OK, axum::Json(body))
}

/// `POST /v1/executions/{id}/cancel`'s cancel (AEGIS ADR-131 U33a): the
/// execution is cancelled, and when it is bound to an open goal the goal is
/// closed `cancelled` before the route answers, so no round re-dispatches
/// the work the person stopped. So it is when the execution has stopped but a
/// run below it could not be cancelled; that is answered as an error after.
pub(crate) async fn cancel_execution_ending_its_goal(
    executions: &dyn ExecutionService,
    goals: Option<&GoalService>,
    tenant_id: &TenantId,
    execution_id: ExecutionId,
) -> Result<(), CancelPathError<anyhow::Error>> {
    let mut left_below = None;
    let cancel = async {
        match executions
            .cancel_execution_for_tenant(tenant_id, execution_id)
            .await
        {
            Err(e) if e.is::<LeftBelow>() => {
                left_below = Some(e);
                Ok(())
            }
            answer => answer,
        }
    };
    let ended = cancel_ending_its_goal(goals, tenant_id, execution_id, cancel).await;
    with_left_below(ended, left_below)
}

/// The answer of a cancel that `ended` so, when `left_below` says that runs
/// below the stopped execution go on.
fn with_left_below(
    ended: Result<(), CancelPathError<anyhow::Error>>,
    left_below: Option<anyhow::Error>,
) -> Result<(), CancelPathError<anyhow::Error>> {
    let Some(left) = left_below else {
        return ended;
    };
    Err(match ended {
        Ok(()) => CancelPathError::Cancel(left),
        Err(CancelPathError::GoalStillOpen {
            execution_id,
            goal_id,
            reason,
        }) => CancelPathError::GoalStillOpen {
            execution_id,
            goal_id,
            reason: format!("{reason}. {left}"),
        },
        Err(e) => e,
    })
}

pub(crate) async fn cancel_execution_handler(
    State(state): State<RunRoutes>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    headers: HeaderMap,
    Path(execution_id): Path<Uuid>,
) -> Result<
    impl axum::response::IntoResponse,
    (axum::http::StatusCode, axum::Json<serde_json::Value>),
> {
    scope_guard.require("execution:cancel")?;
    let delegation = headers
        .get(TENANT_DELEGATION_HEADER)
        .and_then(|v| v.to_str().ok());
    let identity = identity.as_ref().map(|identity| &identity.0);
    let workspace = workspace.as_ref().map(|workspace| &workspace.0);
    let tenant_id = run_tenant(
        identity,
        workspace,
        tenant_id_from_request(identity, delegation),
    );
    state.refuse_outsider(&tenant_id, identity).await?;
    // A person's run that is not in this workspace answers 404: Zaru Web
    // asks the next workspace after that answer, and after no other.
    state
        .refuse_run(&tenant_id, identity, execution_id, RunAct::Stop)
        .await?;
    Ok(execution_cancel(
        state.execution_service.as_ref(),
        state.goals.as_deref(),
        identity,
        delegation,
        workspace,
        execution_id,
    )
    .await)
}

/// The cancel route's answer for `execution_id` as `identity` asks it.
///
/// The tenant is resolved as on the status route ([`tenant_id_from_request`],
/// ADR-100): a service account takes the tenant it names in `X-Tenant-Id` —
/// the Temporal worker's cancel of a user's agent execution. A person who
/// named a team they are a member of (`workspace`) acts there
/// ([`run_tenant`]), and otherwise in their own tenant. An execution outside
/// that tenant is not cancelled. Whether a person may stop it is asked before
/// ([`RunRoutes::refuse_run`]).
pub(crate) async fn execution_cancel(
    executions: &dyn ExecutionService,
    goals: Option<&GoalService>,
    identity: Option<&UserIdentity>,
    delegation: Option<&str>,
    workspace: Option<&TenantId>,
    execution_id: Uuid,
) -> (StatusCode, axum::Json<serde_json::Value>) {
    let tenant_id = run_tenant(
        identity,
        workspace,
        tenant_id_from_request(identity, delegation),
    );
    match cancel_execution_ending_its_goal(executions, goals, &tenant_id, ExecutionId(execution_id))
        .await
    {
        Ok(_) => (
            StatusCode::OK,
            axum::Json(serde_json::json!({"success": true})),
        ),
        // Audit 002 §4.37.6 — return 500 on backend error instead of 200.
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(serde_json::json!({"error": e.to_string()})),
        ),
    }
}

/// `GET /v1/executions/{id}/events`: what the run has done, and with `follow`
/// (the default) what it goes on to do. A person is answered 404 for a run
/// that is not in the workspace the request names or that they are not shown
/// ([`sees_run`]). A team's are opened only for somebody who is a member at
/// that moment, and a followed stream ends once its reader is none any more
/// or nobody can say.
pub(crate) async fn stream_events_handler(
    State(state): State<RunRoutes>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(execution_id): Path<Uuid>,
    headers: axum::http::HeaderMap,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Err(e) = scope_guard.require("execution:stream") {
        return e.into_response();
    }
    let follow = params.get("follow").map(|v| v != "false").unwrap_or(true);
    let verbose = params.get("verbose").map(|v| v == "true").unwrap_or(false);
    let exec_id = aegis_orchestrator_core::domain::execution::ExecutionId(execution_id);
    let identity = identity.as_ref().map(|identity| &identity.0);
    let tenant_id = run_tenant(
        identity,
        workspace.as_ref().map(|workspace| &workspace.0),
        tenant_id_from_identity(identity),
    );
    // The reader whose membership is asked for now, and again while the
    // stream is followed.
    let member = match who_asks(identity, &tenant_id) {
        Asker::Person(person) if tenant_id.is_team() => Some(person.to_string()),
        _ => None,
    };
    if let Some(member) = &member {
        if let Err(refusal) = state.refuse_non_member(member, &tenant_id).await {
            return refusal.into_response();
        }
    }
    if let Err(refusal) = state
        .refuse_run(&tenant_id, identity, execution_id, RunAct::See)
        .await
    {
        return refusal.into_response();
    }
    let activity_service = state.activity.clone();
    // ADR-152 D3.5: each event's id is its time; a client reconnecting with
    // Last-Event-ID, to this node or any other, resumes after it.
    let after = last_event_id(&headers);

    let stream = async_stream::stream! {
        if follow {
            let mut activity_stream = activity_service.stream_execution_activity(&tenant_id, exec_id, verbose, after).await?;
            let mut ask_again = tokio::time::interval_at(
                tokio::time::Instant::now() + MEMBERSHIP_ASKED_EVERY,
                MEMBERSHIP_ASKED_EVERY,
            );
            ask_again.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                // `None`: it is time to ask for the membership again.
                let next = tokio::select! {
                    biased;
                    _ = ask_again.tick(), if member.is_some() => None,
                    activity = activity_stream.next() => Some(activity),
                };
                let Some(activity) = next else {
                    let still_a_member = match &member {
                        Some(member) => state
                            .refuse_non_member(member, &tenant_id)
                            .await
                            .is_ok(),
                        None => true,
                    };
                    if still_a_member {
                        continue;
                    }
                    break;
                };
                let Some(activity) = activity else {
                    break;
                };
                let activity = activity?;
                let id = event_id(&activity);
                let payload = serde_json::to_string(&activity)?;
                yield Ok::<_, anyhow::Error>(Event::default().id(id).data(payload));
            }
        } else {
            for activity in activity_service.execution_history(&tenant_id, exec_id, verbose).await? {
                let payload = serde_json::to_string(&activity)?;
                yield Ok::<_, anyhow::Error>(Event::default().data(payload));
            }
        }
    };

    Sse::new(stream)
        .keep_alive(axum::response::sse::KeepAlive::default())
        .into_response()
}

/// An activity's SSE id: its time, to the nanosecond (ADR-152 D3.5).
pub(crate) fn event_id(
    activity: &aegis_orchestrator_core::domain::events::CorrelatedActivityEvent,
) -> String {
    activity
        .timestamp
        .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

/// The time a reconnecting client last received, from `Last-Event-ID`.
pub(crate) fn last_event_id(
    headers: &axum::http::HeaderMap,
) -> Option<chrono::DateTime<chrono::Utc>> {
    let raw = headers.get("last-event-id")?.to_str().ok()?;
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|t| t.with_timezone(&chrono::Utc))
}

pub(crate) async fn delete_execution_handler(
    State(state): State<RunRoutes>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(execution_id): Path<Uuid>,
) -> Result<
    impl axum::response::IntoResponse,
    (axum::http::StatusCode, axum::Json<serde_json::Value>),
> {
    scope_guard.require("execution:remove")?;
    let identity = identity.as_ref().map(|identity| &identity.0);
    let tenant_id = run_tenant(
        identity,
        workspace.as_ref().map(|workspace| &workspace.0),
        tenant_id_from_identity(identity),
    );
    state.refuse_outsider(&tenant_id, identity).await?;
    state
        .refuse_run(&tenant_id, identity, execution_id, RunAct::Delete)
        .await?;
    match state
        .execution_service
        .delete_execution_for_tenant(&tenant_id, ExecutionId(execution_id))
        .await
    {
        Ok(_) => Ok((
            StatusCode::OK,
            axum::Json(serde_json::json!({"success": true})),
        )),
        Err(e) => Ok(delete_failure(&e)),
    }
}

/// The delete route's answer when the record was not deleted: a 409 while the
/// run or one below it goes on, and otherwise a 500, never a 200 (Audit 002
/// §4.37.6), whose cause is in the log.
fn delete_failure(error: &anyhow::Error) -> Refusal {
    let (status, error) = match error.downcast_ref::<ExecutionError>() {
        Some(refusal @ (ExecutionError::NotEnded | ExecutionError::NotEndedBelow)) => {
            (StatusCode::CONFLICT, refusal.to_string())
        }
        _ => {
            tracing::error!(%error, "a run could not be deleted");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "The run could not be deleted.".to_string(),
            )
        }
    };
    (status, axum::Json(serde_json::json!({ "error": error })))
}

/// Maximum number of executions that can be returned by a single
/// `list_executions` request. This upper bound protects the daemon from
/// excessive memory usage and response sizes when clients request very
/// large pages. The effective limit is configurable via NodeConfig to
/// allow tuning based on deployment capacity and client requirements. If
/// not explicitly configured, a safe default of 1000 is used.
pub(crate) async fn list_executions_handler(
    State(state): State<RunRoutes>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    axum::extract::Query(query): axum::extract::Query<ListExecutionsQuery>,
) -> Result<
    impl axum::response::IntoResponse,
    (axum::http::StatusCode, axum::Json<serde_json::Value>),
> {
    scope_guard.require("execution:list")?;
    let identity = identity.as_ref().map(|identity| &identity.0);
    let workspace = workspace.as_ref().map(|workspace| &workspace.0);
    let tenant_id = run_tenant(identity, workspace, tenant_id_from_identity(identity));
    state.refuse_outsider(&tenant_id, identity).await?;

    let (answer, next_offset) = list_executions(
        state.execution_repo.as_ref(),
        state.execution_service.as_ref(),
        state.workflow_repo.as_ref(),
        state.max_list_limit,
        identity,
        workspace,
        &query,
    )
    .await?;
    Ok((next_offset_header(next_offset), axum::Json(answer)))
}

/// `GET /v1/executions`'s answer for `query` as `identity` sees it: an
/// array of executions, newest first, the `limit` (20 when absent, capped
/// at `max_limit`) after the first `offset` (0 when absent); and the offset
/// the next page begins at, `None` when this page is the last.
///
/// A workflow name of which the caller sees no version, active or archived,
/// is refused with 404, and a store that cannot be read with 500: a list is
/// answered only when all of it was read.
///
/// `active=true` lists the pending and the running ones alone. Beside a
/// workflow name it is refused with 400.
///
/// A person who named a team (`workspace`) is listed that team's executions
/// ([`run_tenant`]), whoever started them. In a company's own tenant the list
/// holds the executions the person started and nobody else's ([`sees_run`]).
/// Each says who started it (`started_by`). A caller nobody can name
/// ([`Asker::Unknown`]) is listed none.
pub(crate) async fn list_executions(
    execution_repo: &dyn ExecutionRepository,
    execution_service: &dyn ExecutionService,
    workflow_repo: &dyn WorkflowRepository,
    max_limit: usize,
    identity: Option<&UserIdentity>,
    workspace: Option<&TenantId>,
    query: &ListExecutionsQuery,
) -> Result<(Vec<serde_json::Value>, Option<usize>), Refusal> {
    let active = query.active == Some(true);
    if active && query.workflow_name.is_some() {
        let error = "active goes with agent_id or alone, not with workflow_name";
        return Err((
            StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({"error": error})),
        ));
    }
    let agent_id = query.agent_id.map(AgentId);
    let limit = query.limit.unwrap_or(20).min(max_limit);
    let offset = query.offset.unwrap_or(0);
    let tenant_id = run_tenant(identity, workspace, tenant_id_from_identity(identity));
    let asker = who_asks(identity, &tenant_id);
    if asker == Asker::Unknown {
        return Ok((Vec::new(), None));
    }

    // A workflow name's executions roll up across its versions, active and
    // archived (AEGIS ADR-148).
    let workflow_ids = match &query.workflow_name {
        Some(name) => {
            let ids = workflow_repo
                .version_ids_visible(&tenant_id, name)
                .await
                .map_err(lookup_failed)?;
            if ids.is_empty() {
                let error = format!("Workflow '{name}' not found");
                return Err((
                    StatusCode::NOT_FOUND,
                    axum::Json(serde_json::json!({"error": error})),
                ));
            }
            ids
        }
        None => Vec::new(),
    };

    // Operator cross-tenant aggregation (ADR-097). When agent/workflow
    // filters are present, fall through to the tenant-scoped path —
    // operators wanting to filter cross-tenant by agent/workflow can use
    // the future `?tenant=<slug>` pivot.
    let own_alone = match asker {
        Asker::Person(person) if !tenant_id.is_team() => Some(person),
        _ => None,
    };
    // One row more than the page says whether another page follows. The limit
    // to a person's own executions is part of what is read, so that row is
    // one of theirs too.
    let read = limit.saturating_add(1);
    let rows = if active {
        let every_tenant = is_operator(identity) && agent_id.is_none();
        let of = ExecutionsOf::Active {
            tenant: (!every_tenant).then_some(tenant_id),
            person: own_alone.map(str::to_string),
            agent: agent_id,
        };
        execution_repo
            .list_rows(&of, false, read, offset)
            .await
            .map_err(lookup_failed)?
    } else if let Some(person) = own_alone {
        let of = ExecutionsOf::StartedBy {
            tenant: tenant_id,
            person: person.to_string(),
            agent: agent_id,
            workflows: workflow_ids,
        };
        execution_repo
            .list_rows(&of, false, read, offset)
            .await
            .map_err(lookup_failed)?
    } else if is_operator(identity) && agent_id.is_none() && workflow_ids.is_empty() {
        execution_repo
            .list_rows(&ExecutionsOf::EveryTenant, false, read, offset)
            .await
            .map_err(lookup_failed)?
    } else {
        let of = if !workflow_ids.is_empty() {
            ExecutionsOf::Workflows(tenant_id, workflow_ids)
        } else if let Some(agent_id) = agent_id {
            ExecutionsOf::Agent(tenant_id, agent_id)
        } else {
            ExecutionsOf::Tenant(tenant_id)
        };
        execution_service
            .list_execution_rows(&of, false, read, offset)
            .await
            .map_err(lookup_failed)?
    };

    let page = ListPage::of(rows, limit, offset);
    let executions = page
        .rows
        .into_iter()
        .map(|exec| {
            serde_json::json!({
                "id": exec.id.0,
                "agent_id": exec.agent_id.0,
                "status": format!("{:?}", exec.status),
                "started_at": exec.started_at,
                "ended_at": exec.ended_at,
                "tenant_id": exec.tenant_id.as_str(),
                "started_by": exec.started_by,
            })
        })
        .collect();
    Ok((executions, page.next_offset))
}

/// The files route's query: `volume_id` reads the file from that volume of
/// the caller's tenant in place of the execution's workspace (the volume an
/// `aegis.image.generate` answer names).
#[derive(serde::Deserialize)]
pub(crate) struct ExecutionFileQuery {
    pub(crate) volume_id: Option<Uuid>,
    /// Answer where the execution's file can be fetched from, not the file.
    #[serde(default)]
    pub(crate) place: bool,
}

/// GET /v1/executions/:execution_id/files/*path
///
/// Read a single file from a completed execution's workspace volume post-mortem,
/// or, with `?volume_id=<id>`, from that volume of the caller's tenant, the
/// execution id then not read. The path segment is normalized: a `/workspace/`
/// prefix is stripped if present. With `?place=true` the answer is where the
/// caller can fetch the execution's file from: `kept` in their own files, when
/// they started it, `temporary` until its run's volume is deleted, or `gone`.
///
/// The file is sent as it is read from storage, a part at a time. A `Range`
/// of bytes is answered 206 with that part and its `Content-Range`, one the
/// file does not have 416, and every answer says `Accept-Ranges: bytes`
/// (AEGIS ADR-108 D3).
///
/// A person who named a team they are a member of is answered from that team.
/// Where several people share the tenant, a run's files are read by its
/// starter and, in a team, by its owners and admins (AEGIS ADR-087, Update of
/// 2026-12-25); anybody else is answered as if the run did not exist.
pub(crate) async fn get_execution_file_handler(
    State(state): State<RunRoutes>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    headers: HeaderMap,
    Path((execution_id, file_path)): Path<(Uuid, String)>,
    Query(query): Query<ExecutionFileQuery>,
) -> Result<impl IntoResponse, (StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("execution:read")?;
    let identity = identity.as_ref().map(|identity| &identity.0);
    let tenant_id = run_tenant(
        identity,
        workspace.as_ref().map(|workspace| &workspace.0),
        tenant_id_from_identity(identity),
    );
    state.refuse_outsider(&tenant_id, identity).await?;
    let asker = who_asks(identity, &tenant_id);
    match (asker, query.volume_id) {
        (Asker::OwnWorkspace | Asker::TrustedService, _) => {}
        (Asker::Unknown, _) => return Err(execution_not_found()),
        (Asker::Person(_), Some(volume_id)) if !query.place => {
            let path = below_workspace(&file_path);
            state
                .refuse_volume(&tenant_id, asker, VolumeId(volume_id), path)
                .await?;
        }
        (Asker::Person(_), _) => {
            state
                .refuse_run(&tenant_id, identity, execution_id, RunAct::ReadFiles)
                .await?;
        }
    }
    let person = identity.map(|identity| identity.sub.as_str());
    if query.place {
        let path = below_workspace(&file_path);
        return state
            .files
            .place_of_made_file(ExecutionId(execution_id), &tenant_id, person, path)
            .await
            .map(|place| axum::Json(place).into_response())
            .map_err(execution_file_error);
    }
    execution_file(
        &state.files,
        &tenant_id,
        person,
        ExecutionId(execution_id),
        &file_path,
        query.volume_id.map(VolumeId),
        range_asked(&headers),
    )
    .await
}

/// `path` below the execution's `/workspace`.
fn below_workspace(path: &str) -> &str {
    path.strip_prefix("workspace/")
        .or_else(|| path.strip_prefix("/workspace/"))
        .unwrap_or(path)
}

fn execution_file_error(e: FileOperationsError) -> (StatusCode, axum::Json<serde_json::Value>) {
    let status = match &e {
        FileOperationsError::NotFound(_) => StatusCode::NOT_FOUND,
        FileOperationsError::Unauthorized => StatusCode::FORBIDDEN,
        FileOperationsError::InvalidPath(_) => StatusCode::UNPROCESSABLE_ENTITY,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (
        status,
        axum::Json(serde_json::json!({"error": e.to_string()})),
    )
}

/// What a `Range` header asks of a file (RFC 9110, section 14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AskedRange {
    /// No range, or one this route does not read: the whole file.
    Whole,
    /// The bytes from `first` to `last`, both within the file.
    Part { first: u64, last: u64 },
    /// A range that begins at or past the file's end.
    Unsatisfiable,
}

/// The `Range` a request asks for. One sent with an `If-Range` is not read:
/// the route gives a file no validator, so none can match, and the whole file
/// is the answer.
fn range_asked(headers: &HeaderMap) -> Option<&str> {
    if headers.contains_key(axum::http::header::IF_RANGE) {
        return None;
    }
    headers.get(axum::http::header::RANGE)?.to_str().ok()
}

/// What `range`, a `Range` header, asks of a file of `size` bytes. One range
/// of bytes is read; several ranges, another unit and a range that is not
/// well formed are answered with the whole file, as RFC 9110 allows.
fn asked_range(range: Option<&str>, size: u64) -> AskedRange {
    let Some(spec) = range.and_then(|range| range.trim().strip_prefix("bytes=")) else {
        return AskedRange::Whole;
    };
    let Some((first, last)) = spec.split_once('-') else {
        return AskedRange::Whole;
    };
    let number = |text: &str| {
        let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
        digits.then(|| text.parse::<u64>().ok()).flatten()
    };
    match (first, last) {
        // The last bytes of the file.
        ("", suffix) => match number(suffix) {
            None => AskedRange::Whole,
            Some(0) => AskedRange::Unsatisfiable,
            Some(_) if size == 0 => AskedRange::Unsatisfiable,
            Some(count) => AskedRange::Part {
                first: size.saturating_sub(count),
                last: size - 1,
            },
        },
        // From a byte to the file's end.
        (first, "") => match number(first) {
            None => AskedRange::Whole,
            Some(first) if first >= size => AskedRange::Unsatisfiable,
            Some(first) => AskedRange::Part {
                first,
                last: size - 1,
            },
        },
        (first, last) => match (number(first), number(last)) {
            (Some(first), Some(last)) if first > last => AskedRange::Whole,
            (Some(first), Some(_)) if first >= size => AskedRange::Unsatisfiable,
            (Some(first), Some(last)) => AskedRange::Part {
                first,
                last: last.min(size - 1),
            },
            _ => AskedRange::Whole,
        },
    }
}

/// The files route past its scope check: the file from `volume_id` when the
/// query names one (tenant-checked: another tenant's volume is answered as
/// one that does not exist), otherwise from the execution. It is opened once,
/// and what `range` asks of it is sent as it is read (AEGIS ADR-108 D3).
async fn execution_file(
    file_operations: &Arc<FileOperationsService>,
    tenant_id: &TenantId,
    person: Option<&str>,
    execution_id: ExecutionId,
    file_path: &str,
    volume_id: Option<VolumeId>,
    range: Option<&str>,
) -> Result<axum::response::Response, (StatusCode, axum::Json<serde_json::Value>)> {
    let normalized = below_workspace(file_path);

    let opened = match volume_id {
        Some(volume_id) => {
            file_operations
                .open_file_in_volume_for_tenant(&volume_id, tenant_id, person, normalized)
                .await
        }
        None => {
            file_operations
                .open_file_for_execution(execution_id, tenant_id, person, normalized)
                .await
        }
    };
    let file = opened.map_err(execution_file_error)?;
    let asked = asked_range(range, file.size_bytes);
    Ok(execution_file_response(
        file_operations.clone(),
        file,
        asked,
    ))
}

/// The files route's answer: the part of `file` that was `asked` for, with
/// its content type, its `Content-Length` from the storage stat (AEGIS
/// ADR-005 I8) and, for a part, where it lies in the file. The file is read
/// from storage a part at a time, as the client takes it, and is never whole
/// in memory. A part that cannot be read breaks the answer off before its
/// announced length, so the client sees a failure and not a shorter file.
fn execution_file_response(
    files: Arc<FileOperationsService>,
    file: OpenedRunFile,
    asked: AskedRange,
) -> axum::response::Response {
    use axum::http::header::{ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE};

    let size = file.size_bytes;
    let (status, first, end) = match asked {
        AskedRange::Whole => (StatusCode::OK, 0, size),
        AskedRange::Part { first, last } => (StatusCode::PARTIAL_CONTENT, first, last + 1),
        AskedRange::Unsatisfiable => {
            return (
                StatusCode::RANGE_NOT_SATISFIABLE,
                [
                    (ACCEPT_RANGES, "bytes".to_string()),
                    (CONTENT_RANGE, format!("bytes */{size}")),
                ],
            )
                .into_response();
        }
    };
    let mut headers = vec![
        (CONTENT_TYPE, file.content_type.clone()),
        (CONTENT_LENGTH, (end - first).to_string()),
        (ACCEPT_RANGES, "bytes".to_string()),
    ];
    if status == StatusCode::PARTIAL_CONTENT {
        headers.push((CONTENT_RANGE, format!("bytes {first}-{}/{size}", end - 1)));
    }

    let file = Arc::new(file);
    let parts = futures::stream::try_unfold(first, move |offset| {
        let (files, file) = (files.clone(), file.clone());
        async move {
            if offset >= end {
                return Ok::<_, FileOperationsError>(None);
            }
            let length = (end - offset).min(RUN_FILE_PART_BYTES);
            let part = files.read_run_file_part(&file, offset, length).await?;
            Ok(Some((axum::body::Bytes::from(part), offset + length)))
        }
    });
    let headers = axum::response::AppendHeaders(headers);
    let body = axum::body::Body::from_stream(parts);
    (status, headers, body).into_response()
}

#[cfg(test)]
#[path = "executions_workspace_tests.rs"]
mod workspace_tests;

#[cfg(test)]
#[path = "executions_list_status_tests.rs"]
mod list_status_tests;

#[cfg(test)]
#[path = "executions_output_scope_tests.rs"]
mod output_scope_tests;

#[cfg(test)]
mod file_response_tests {
    //! What the files route reads of its request: the query that asks for a
    //! file's place, and the `Range` header (AEGIS ADR-108 D3).

    use super::*;

    #[test]
    fn the_files_route_is_asked_for_a_files_place_by_its_query() {
        use aegis_orchestrator_core::application::file_operations_service::FilePlace;

        let asked = |query: &str| {
            let uri = format!("/v1/executions/x/files/y{query}");
            Query::<ExecutionFileQuery>::try_from_uri(&uri.parse().unwrap()).unwrap()
        };
        assert!(!asked("").place);
        assert!(asked("?place=true").place);
        let gone = serde_json::to_value(FilePlace::Gone).unwrap();
        assert_eq!(gone, serde_json::json!({"place": "gone"}));
    }

    /// AEGIS ADR-108 D3 (aegis-architecture ITEM-27): what a `Range` asks of
    /// a file of 300 bytes. A range this route does not read is answered
    /// with the whole file, as RFC 9110 allows.
    #[test]
    fn a_range_names_the_part_of_the_file_it_asks_for() {
        let part = |first, last| AskedRange::Part { first, last };
        assert_eq!(asked_range(None, 300), AskedRange::Whole);
        assert_eq!(asked_range(Some("bytes=0-99"), 300), part(0, 99));
        assert_eq!(asked_range(Some(" bytes=0-99 "), 300), part(0, 99));
        assert_eq!(asked_range(Some("bytes=250-"), 300), part(250, 299));
        assert_eq!(asked_range(Some("bytes=-20"), 300), part(280, 299));
        assert_eq!(asked_range(Some("bytes=-500"), 300), part(0, 299));
        assert_eq!(asked_range(Some("bytes=100-9999"), 300), part(100, 299));
        assert_eq!(asked_range(Some("bytes=299-299"), 300), part(299, 299));

        assert_eq!(
            asked_range(Some("bytes=300-"), 300),
            AskedRange::Unsatisfiable
        );
        assert_eq!(
            asked_range(Some("bytes=-0"), 300),
            AskedRange::Unsatisfiable
        );
        assert_eq!(asked_range(Some("bytes=0-"), 0), AskedRange::Unsatisfiable);
        assert_eq!(asked_range(Some("bytes=-5"), 0), AskedRange::Unsatisfiable);

        for unread in [
            "bytes=0-9,20-29",
            "lines=1-2",
            "bytes=9-3",
            "bytes=a-b",
            "bytes=-",
            "bytes=5",
            "bytes=1-2-3",
        ] {
            assert_eq!(
                asked_range(Some(unread), 300),
                AskedRange::Whole,
                "{unread}"
            );
        }
    }

    /// A `Range` sent with an `If-Range` is not read: the route gives a file
    /// no validator, so none can match, and the whole file is the answer.
    #[test]
    fn a_range_under_a_condition_is_not_read() {
        let mut headers = HeaderMap::new();
        assert_eq!(range_asked(&headers), None);
        headers.insert(axum::http::header::RANGE, "bytes=0-99".parse().unwrap());
        assert_eq!(range_asked(&headers), Some("bytes=0-99"));
        headers.insert(axum::http::header::IF_RANGE, "\"v1\"".parse().unwrap());
        assert_eq!(range_asked(&headers), None);
    }
}

#[cfg(test)]
mod file_volume_tests {
    //! The files route with `?volume_id=`: the bytes of a file an
    //! `aegis.image.generate` answer names, read from the volume it names
    //! (row `image-generate-file-unfetchable`), tenant-checked.

    use super::execution_file;
    use aegis_orchestrator_core::application::file_operations_service::FileOperationsService;
    use aegis_orchestrator_core::domain::events::StorageEvent;
    use aegis_orchestrator_core::domain::execution::ExecutionId;
    use aegis_orchestrator_core::domain::fsal::{AegisFSAL, EventPublisher};
    use aegis_orchestrator_core::domain::repository::{ExecutionRepository, VolumeRepository};
    use aegis_orchestrator_core::domain::tenant::TenantId;
    use aegis_orchestrator_core::domain::volume::{
        StorageClass, Volume, VolumeBackend, VolumeId, VolumeOwnership,
    };
    use aegis_orchestrator_core::infrastructure::repositories::{
        InMemoryAgentRepository, InMemoryExecutionRepository, InMemoryVolumeRepository,
    };
    use aegis_orchestrator_core::infrastructure::storage::LocalHostStorageProvider;
    use std::collections::HashMap;
    use std::sync::Arc;

    /// The first bytes of a JPEG file, then a few more.
    const JPEG: &[u8] = b"\xff\xd8\xff\xe0\x00\x10JFIFgenerated-image";
    const PATH: &str = "generated/54a33efd/1.jpg";

    struct NoStorageEvents;

    #[async_trait::async_trait]
    impl EventPublisher for NoStorageEvents {
        async fn publish_storage_event(&self, _event: StorageEvent) {}
    }

    /// A file service over a scratch root holding one person's
    /// `chat-attachments` volume in `tenant` with [`JPEG`] at [`PATH`].
    async fn person_volume(
        tenant: &TenantId,
    ) -> (tempfile::TempDir, Arc<FileOperationsService>, VolumeId) {
        let root = tempfile::tempdir().expect("scratch root");
        let volumes = Arc::new(InMemoryVolumeRepository::new());
        let fsal = Arc::new(AegisFSAL::new(
            Arc::new(LocalHostStorageProvider::new(root.path()).expect("storage root")),
            volumes.clone() as Arc<dyn VolumeRepository>,
            Arc::new(parking_lot::RwLock::new(HashMap::new())),
            Arc::new(NoStorageEvents),
        ));
        let mut volume = Volume::new(
            "chat-attachments".to_string(),
            tenant.clone(),
            StorageClass::persistent(),
            VolumeBackend::HostPath {
                path: std::path::PathBuf::from("/placeholder"),
            },
            64 * 1024 * 1024,
            VolumeOwnership::persistent("image-person"),
        )
        .expect("volume");
        volume.backend = VolumeBackend::HostPath {
            path: std::path::PathBuf::from(format!("/hosts/{}", volume.id)),
        };
        volume.mark_available().expect("available");
        volumes.save(&volume).await.expect("saved");
        let on_disk = root.path().join(format!("hosts/{}", volume.id)).join(PATH);
        std::fs::create_dir_all(on_disk.parent().expect("a parent")).expect("dirs");
        std::fs::write(on_disk, JPEG).expect("written");
        let service = Arc::new(FileOperationsService::new(
            fsal,
            Arc::new(InMemoryExecutionRepository::new()) as Arc<dyn ExecutionRepository>,
            Arc::new(InMemoryAgentRepository::new()),
        ));
        (root, service, volume.id)
    }

    /// The route answers the file's bytes from the volume its query names,
    /// with its content type and length; the execution id is not read.
    #[tokio::test]
    async fn the_route_answers_the_bytes_of_the_volume_it_names() {
        let tenant = TenantId::for_consumer_user("image-person").expect("tenant");
        let (_root, files, volume) = person_volume(&tenant).await;
        let response = execution_file(
            &files,
            &tenant,
            Some("image-person"),
            ExecutionId(volume.0),
            PATH,
            Some(volume),
            None,
        )
        .await
        .expect("the file is answered");
        let headers = response.headers().clone();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("the body");
        println!(
            "files route with volume_id: content-type {:?}, content-length {:?}, {} bytes",
            headers.get(axum::http::header::CONTENT_TYPE),
            headers.get(axum::http::header::CONTENT_LENGTH),
            body.len()
        );
        assert_eq!(body.as_ref(), JPEG);
        assert_eq!(headers[axum::http::header::CONTENT_TYPE], "image/jpeg");
        assert_eq!(
            headers[axum::http::header::CONTENT_LENGTH],
            JPEG.len().to_string()
        );
    }

    /// AEGIS ADR-005 I8: the route answers `Content-Length` from the storage
    /// stat, so a download names its size before its first byte.
    #[tokio::test]
    async fn the_files_route_answers_content_length_from_the_stat() {
        let tenant = TenantId::for_consumer_user("image-person").expect("tenant");
        let (root, files, volume) = person_volume(&tenant).await;
        let on_disk = root
            .path()
            .join(format!("hosts/{volume}"))
            .join("report.pdf");
        std::fs::write(on_disk, b"%PDF-1.7 the report").expect("written");

        let response = execution_file(
            &files,
            &tenant,
            Some("image-person"),
            ExecutionId(volume.0),
            "report.pdf",
            Some(volume),
            None,
        )
        .await
        .expect("the file is answered");
        let headers = response.headers();
        println!(
            "files route headers: content-type {:?}, content-length {:?}",
            headers.get(axum::http::header::CONTENT_TYPE),
            headers.get(axum::http::header::CONTENT_LENGTH)
        );
        assert_eq!(headers[axum::http::header::CONTENT_TYPE], "application/pdf");
        assert_eq!(
            headers[axum::http::header::CONTENT_LENGTH],
            "19",
            "I8: the files route answers no Content-Length from the stat"
        );
    }

    /// Another tenant's volume is answered as one that does not exist: 404
    /// with the same body form, no byte of the file.
    #[tokio::test]
    async fn the_route_answers_another_tenants_volume_as_missing() {
        let owner = TenantId::for_consumer_user("image-person").expect("tenant");
        let caller = TenantId::for_consumer_user("intruder").expect("tenant");
        let (_root, files, volume) = person_volume(&owner).await;
        let missing = VolumeId::new();
        let answer = |volume: VolumeId| {
            let files = &files;
            let caller = &caller;
            async move {
                match execution_file(
                    files,
                    caller,
                    Some("intruder"),
                    ExecutionId::new(),
                    PATH,
                    Some(volume),
                    None,
                )
                .await
                {
                    Ok(_) => panic!("another tenant's file was answered"),
                    Err((status, axum::Json(body))) => (status, body),
                }
            }
        };
        let (refused_status, refused) = answer(volume).await;
        let (absent_status, absent) = answer(missing).await;
        println!("another tenant's volume: {refused_status} {refused}; a missing one: {absent_status} {absent}");
        assert_eq!(refused_status, axum::http::StatusCode::NOT_FOUND);
        assert_eq!(absent_status, axum::http::StatusCode::NOT_FOUND);
        assert_eq!(
            refused,
            serde_json::json!({"error": format!("not found: no file {PATH} in volume {volume}")})
        );
        assert_eq!(
            absent,
            serde_json::json!({"error": format!("not found: no file {PATH} in volume {missing}")})
        );
    }

    /// aegis-architecture ITEM-330 (DEC-79 CLAUSE-722): in a tenant several
    /// people share, the route answers another member's volume, or a caller
    /// with no person, as a missing one (404, no byte of the file); its
    /// owner still gets the bytes.
    #[tokio::test]
    async fn the_route_answers_another_members_volume_as_missing() {
        let team = TenantId::from_realm_slug("t-shared-team").expect("tenant");
        let (_root, files, volume) = person_volume(&team).await;
        for person in [Some("teammate"), None] {
            match execution_file(
                &files,
                &team,
                person,
                ExecutionId::new(),
                PATH,
                Some(volume),
                None,
            )
            .await
            {
                Ok(_) => panic!("{person:?} was answered another member's file"),
                Err((status, axum::Json(body))) => {
                    assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{person:?}");
                    assert_eq!(
                        body,
                        serde_json::json!({"error": format!("not found: no file {PATH} in volume {volume}")}),
                        "{person:?}"
                    );
                }
            }
        }
        let owned = execution_file(
            &files,
            &team,
            Some("image-person"),
            ExecutionId::new(),
            PATH,
            Some(volume),
            None,
        )
        .await
        .expect("the owner's file is answered");
        let body = axum::body::to_bytes(owned.into_body(), usize::MAX)
            .await
            .expect("the body");
        assert_eq!(body.as_ref(), JPEG);
    }

    /// What the route answered: its status, one header's text, its body.
    struct Answered {
        status: axum::http::StatusCode,
        headers: axum::http::HeaderMap,
        body: axum::body::Bytes,
    }

    impl Answered {
        fn header(&self, name: axum::http::HeaderName) -> Option<&str> {
            self.headers.get(name).and_then(|value| value.to_str().ok())
        }
    }

    /// `path` of `volume` as its owner asks for it, with `range`.
    async fn asked(
        files: &Arc<FileOperationsService>,
        tenant: &TenantId,
        volume: VolumeId,
        path: &str,
        range: Option<&str>,
    ) -> Answered {
        let response = execution_file(
            files,
            tenant,
            Some("image-person"),
            ExecutionId(volume.0),
            path,
            Some(volume),
            range,
        )
        .await
        .expect("the file is answered");
        Answered {
            status: response.status(),
            headers: response.headers().clone(),
            body: axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("the body"),
        }
    }

    /// AEGIS ADR-108 D3 (aegis-architecture ITEM-27): `Range: bytes=0-99`
    /// is answered 206 with those 100 bytes and where they lie in the file;
    /// a range the file does not have, 416 with the file's length; no
    /// range, the whole file and that ranges are taken. Red before the fix:
    /// the route had no `Range`.
    #[tokio::test]
    async fn the_route_answers_a_range_of_the_file_as_a_part() {
        use axum::http::header::{ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE};
        use axum::http::StatusCode;

        let tenant = TenantId::for_consumer_user("image-person").expect("tenant");
        let (root, files, volume) = person_volume(&tenant).await;
        let film: Vec<u8> = (0..300u32).map(|i| (i % 251) as u8).collect();
        let on_disk = root.path().join(format!("hosts/{volume}")).join("film.mp4");
        std::fs::write(on_disk, &film).expect("written");

        let whole = asked(&files, &tenant, volume, "film.mp4", None).await;
        assert_eq!(whole.status, StatusCode::OK);
        assert_eq!(whole.header(ACCEPT_RANGES), Some("bytes"));
        assert_eq!(whole.header(CONTENT_LENGTH), Some("300"));
        assert_eq!(whole.header(CONTENT_RANGE), None);
        assert_eq!(whole.body.as_ref(), film);

        for (range, first, last) in [
            ("bytes=0-99", 0usize, 99usize),
            ("bytes=250-", 250, 299),
            ("bytes=-20", 280, 299),
            ("bytes=100-9999", 100, 299),
        ] {
            let part = asked(&files, &tenant, volume, "film.mp4", Some(range)).await;
            println!(
                "files route, Range: {range}: {} {:?}, {} bytes",
                part.status,
                part.header(CONTENT_RANGE),
                part.body.len()
            );
            assert_eq!(part.status, StatusCode::PARTIAL_CONTENT, "{range}");
            assert_eq!(
                part.header(CONTENT_RANGE),
                Some(format!("bytes {first}-{last}/300").as_str()),
                "{range}"
            );
            assert_eq!(
                part.header(CONTENT_LENGTH),
                Some((last - first + 1).to_string().as_str()),
                "{range}"
            );
            assert_eq!(part.header(ACCEPT_RANGES), Some("bytes"), "{range}");
            assert_eq!(part.body.as_ref(), &film[first..=last], "{range}");
        }

        let outside = asked(&files, &tenant, volume, "film.mp4", Some("bytes=300-")).await;
        assert_eq!(outside.status, StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(outside.header(CONTENT_RANGE), Some("bytes */300"));

        let unread = asked(&files, &tenant, volume, "film.mp4", Some("bytes=0-9,20-29")).await;
        assert_eq!(unread.status, StatusCode::OK);
        assert_eq!(unread.body.as_ref(), film);
    }

    /// A file larger than one part is read from storage in parts and is
    /// answered whole, and a range across two parts is the file's bytes.
    #[tokio::test]
    async fn the_route_answers_a_large_file_in_parts_and_whole() {
        use aegis_orchestrator_core::application::file_operations_service::RUN_FILE_PART_BYTES;

        let tenant = TenantId::for_consumer_user("image-person").expect("tenant");
        let (root, files, volume) = person_volume(&tenant).await;
        let size = RUN_FILE_PART_BYTES as usize + 3;
        let film: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        let on_disk = root.path().join(format!("hosts/{volume}")).join("film.mp4");
        std::fs::write(on_disk, &film).expect("written");

        let whole = asked(&files, &tenant, volume, "film.mp4", None).await;
        assert_eq!(
            whole.header(axum::http::header::CONTENT_LENGTH),
            Some(size.to_string().as_str())
        );
        assert!(whole.body.as_ref() == film, "the parts are not the file");

        let (first, last) = (size - 10, size - 1);
        let range = format!("bytes={first}-{last}");
        let end = asked(&files, &tenant, volume, "film.mp4", Some(&range)).await;
        assert_eq!(end.status, axum::http::StatusCode::PARTIAL_CONTENT);
        assert_eq!(end.body.as_ref(), &film[first..=last]);
    }
}

#[cfg(test)]
mod tests {
    //! The status route `GET /v1/executions/{id}` resolves its tenant as the
    //! other delegated routes do (ADR-100): a service account that names a
    //! tenant in `X-Tenant-Id` reads that tenant's execution — the Temporal
    //! worker's status poll of a user's agent execution — and any other
    //! caller stays in its own tenant. Driven through the daemon's real
    //! authentication stack (`test_support::serve`).

    use super::execution_status;
    use crate::daemon::handlers::test_support::{
        consumer, identity_provider, operator, serve, service_account,
    };
    use aegis_orchestrator_core::domain::agent::AgentId;
    use aegis_orchestrator_core::domain::execution::{Execution, ExecutionId, ExecutionInput};
    use aegis_orchestrator_core::domain::iam::{AegisRole, UserIdentity};
    use aegis_orchestrator_core::domain::repository::ExecutionRepository;
    use aegis_orchestrator_core::domain::shared_kernel::TenantId;
    use aegis_orchestrator_core::infrastructure::repositories::InMemoryExecutionRepository;
    use axum::extract::{Extension, Path, State};
    use axum::http::HeaderMap;
    use axum::routing::get;
    use axum::Router;
    use std::sync::Arc;
    use uuid::Uuid;

    const SCOPES: &str = "execution:read";

    async fn status_route(
        State(repo): State<Arc<InMemoryExecutionRepository>>,
        identity: Option<Extension<UserIdentity>>,
        headers: HeaderMap,
        Path(execution_id): Path<Uuid>,
    ) -> impl axum::response::IntoResponse {
        let delegation = headers
            .get(super::TENANT_DELEGATION_HEADER)
            .and_then(|v| v.to_str().ok());
        execution_status(
            repo.as_ref(),
            identity.as_ref().map(|identity| &identity.0),
            delegation,
            None,
            execution_id,
        )
        .await
    }

    /// One running execution in the tenant of the consumer `owner-sub`.
    async fn owner_execution(repo: &InMemoryExecutionRepository) -> (TenantId, ExecutionId) {
        let tenant = TenantId::for_consumer_user("owner-sub").expect("owner tenant");
        let mut execution = Execution::new(
            AgentId::new(),
            ExecutionInput {
                intent: Some("work".to_string()),
                input: serde_json::json!({}),
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: None,
                attachments: Vec::new(),
            },
            1,
            "aegis-system-operator".to_string(),
        );
        execution.tenant_id = tenant.clone();
        execution.start();
        repo.save_for_tenant(&tenant, &execution).await.unwrap();
        (tenant, execution.id)
    }

    async fn get_status(
        repo: Arc<InMemoryExecutionRepository>,
        caller: UserIdentity,
        execution_id: ExecutionId,
        tenant_header: Option<&str>,
    ) -> (u16, serde_json::Value) {
        let router = Router::new()
            .route("/v1/executions/{execution_id}", get(status_route))
            .with_state(repo);
        let base = serve(
            router,
            Some(identity_provider(&[("caller", caller, SCOPES)])),
            None,
        )
        .await;
        let mut request = reqwest::Client::new()
            .get(format!("{base}/v1/executions/{}", execution_id.0))
            .bearer_auth("caller");
        if let Some(tenant) = tenant_header {
            request = request.header("x-tenant-id", tenant);
        }
        let response = request.send().await.expect("loopback request");
        let status = response.status().as_u16();
        let body = response.json().await.unwrap_or(serde_json::Value::Null);
        (status, body)
    }

    /// The Temporal worker's status poll: a service account naming the
    /// execution's tenant reads it (today: 404, "execution not found in
    /// tenant scope tenant_id=aegis-system").
    #[tokio::test]
    async fn a_service_account_naming_the_tenant_reads_its_execution() {
        let repo = Arc::new(InMemoryExecutionRepository::new());
        let (tenant, id) = owner_execution(&repo).await;
        let (status, body) = get_status(repo, service_account(), id, Some(tenant.as_str())).await;
        assert_eq!(status, 200, "body: {body}");
        assert_eq!(body["status"], "Running");
        assert_eq!(body["tenant_id"], tenant.as_str());
    }

    /// A service account that names no tenant stays in the system tenant,
    /// as today: another tenant's execution is not found.
    #[tokio::test]
    async fn a_service_account_without_the_header_stays_in_the_system_tenant() {
        let repo = Arc::new(InMemoryExecutionRepository::new());
        let (_tenant, id) = owner_execution(&repo).await;
        let (status, body) = get_status(repo, service_account(), id, None).await;
        assert_eq!(status, 404, "body: {body}");
    }

    /// AEGIS ADR-100 D3: a service account naming a tenant that does not
    /// exist finds nothing there, and is answered as for a tenant that exists
    /// and holds no such execution.
    #[tokio::test]
    async fn an_unknown_tenant_looks_empty_to_a_service_account() {
        let repo = Arc::new(InMemoryExecutionRepository::new());
        let (tenant, id) = owner_execution(&repo).await;
        let unknown = "u-nobody";

        let of_unknown = get_status(repo.clone(), service_account(), id, Some(unknown)).await;
        let not_in_known = get_status(
            repo.clone(),
            service_account(),
            ExecutionId::new(),
            Some(tenant.as_str()),
        )
        .await;
        assert_eq!(of_unknown.0, 404, "body: {}", of_unknown.1);
        assert_eq!(of_unknown, not_in_known);

        let acting = super::tenant_id_from_request(Some(&service_account()), Some(unknown));
        assert_eq!(acting.as_str(), unknown);
        let listed = repo.find_recent_for_tenant(&acting, 20, 0).await.unwrap();
        assert!(listed.is_empty(), "{} executions", listed.len());
    }

    /// A user naming another user's tenant is refused by the tenant
    /// middleware (`forbidden_tenant_switch`), as on every delegated route.
    #[tokio::test]
    async fn a_user_naming_another_tenant_is_refused() {
        let repo = Arc::new(InMemoryExecutionRepository::new());
        let (tenant, id) = owner_execution(&repo).await;
        let (status, body) =
            get_status(repo, consumer("intruder-sub"), id, Some(tenant.as_str())).await;
        assert_eq!(status, 403, "body: {body}");
    }

    /// The owner reads its own execution without any header, as today.
    #[tokio::test]
    async fn the_owner_reads_its_execution_without_the_header() {
        let repo = Arc::new(InMemoryExecutionRepository::new());
        let (_tenant, id) = owner_execution(&repo).await;
        let (status, body) = get_status(repo, consumer("owner-sub"), id, None).await;
        assert_eq!(status, 200, "body: {body}");
        assert_eq!(body["status"], "Running");
    }

    /// Past the middleware, the handler itself ignores the header for a
    /// caller that may not delegate (`resolve_effective_tenant`): a user
    /// naming another tenant is scoped to its own and does not see it.
    #[tokio::test]
    async fn the_handler_scopes_a_user_naming_another_tenant_to_its_own() {
        let repo = InMemoryExecutionRepository::new();
        let (tenant, id) = owner_execution(&repo).await;
        let (status, _) = execution_status(
            &repo,
            Some(&consumer("intruder-sub")),
            Some(tenant.as_str()),
            None,
            id.0,
        )
        .await;
        assert_eq!(status.as_u16(), 404);
    }

    /// AEGIS DEC-83 c7 (CLAUSE-1040), ITEM-219: the status route's
    /// cross-tenant read by the path's id is the operator lookup, and only an
    /// operator identity opens it: a service account, a consumer and a
    /// request with no identity do not.
    #[test]
    fn only_an_operator_identity_opens_the_operator_lookup() {
        use aegis_orchestrator_core::domain::repository::OperatorRead;
        assert!(OperatorRead::of_identity(Some(&operator(AegisRole::Operator))).is_some());
        assert!(OperatorRead::of_identity(Some(&operator(AegisRole::Admin))).is_some());
        assert!(OperatorRead::of_identity(Some(&service_account())).is_none());
        assert!(OperatorRead::of_identity(Some(&consumer("owner-sub"))).is_none());
        assert!(OperatorRead::of_identity(None).is_none());
    }

    /// The owner's running execution, ended by `end`, as the Temporal
    /// worker's poll (a service account naming the tenant) and an
    /// operator's cross-tenant read each see it.
    async fn ended_status_reads(end: impl FnOnce(&mut Execution)) -> [(u16, serde_json::Value); 2] {
        let repo = InMemoryExecutionRepository::new();
        let (tenant, id) = owner_execution(&repo).await;
        let mut execution = repo
            .find_by_id_for_tenant(&tenant, id)
            .await
            .unwrap()
            .expect("the owner's execution");
        end(&mut execution);
        repo.save_for_tenant(&tenant, &execution).await.unwrap();
        let worker = execution_status(
            &repo,
            Some(&service_account()),
            Some(tenant.as_str()),
            None,
            id.0,
        )
        .await;
        let operator_read = execution_status(
            &repo,
            Some(&operator(AegisRole::Operator)),
            None,
            None,
            id.0,
        )
        .await;
        [
            (worker.0.as_u16(), worker.1 .0),
            (operator_read.0.as_u16(), operator_read.1 .0),
        ]
    }

    /// A completed execution answers the output of its last iteration and
    /// no error, so a worker re-attaching to it after it ended answers what
    /// it produced.
    #[tokio::test]
    async fn a_completed_execution_answers_its_last_iterations_output() {
        for (status, body) in ended_status_reads(|execution| {
            execution.max_iterations = 2;
            execution.start_iteration("first".to_string()).unwrap();
            execution.complete_iteration("first answer".to_string());
            execution.start_iteration("second".to_string()).unwrap();
            execution.complete_iteration("second answer".to_string());
            execution.complete();
        })
        .await
        {
            assert_eq!(status, 200, "body: {body}");
            assert_eq!(body["status"], "Completed");
            assert_eq!(body["final_output"], "second answer", "body: {body}");
            assert!(
                body.get("error").is_some_and(|error| error.is_null()),
                "a completed execution answers `error: null`: {body}"
            );
        }
    }

    /// A failed execution answers its error.
    #[tokio::test]
    async fn a_failed_execution_answers_its_error() {
        for (status, body) in ended_status_reads(|execution| {
            execution.fail("the model refused the request".to_string());
        })
        .await
        {
            assert_eq!(status, 200, "body: {body}");
            assert_eq!(body["status"], "Failed");
            assert_eq!(
                body["error"], "the model refused the request",
                "body: {body}"
            );
            assert!(
                body.get("final_output")
                    .is_some_and(|output| output.is_null()),
                "a failed execution with no output answers `final_output: null`: {body}"
            );
        }
    }

    /// A running execution carries neither key, so a poller sees the shape
    /// it saw before until the run ends.
    #[tokio::test]
    async fn a_running_execution_carries_no_output_and_no_error() {
        let repo = InMemoryExecutionRepository::new();
        let (tenant, id) = owner_execution(&repo).await;
        for identity in [service_account(), operator(AegisRole::Operator)] {
            let (status, body) =
                execution_status(&repo, Some(&identity), Some(tenant.as_str()), None, id.0).await;
            assert_eq!(status.as_u16(), 200, "body: {:?}", body.0);
            assert_eq!(body.0["status"], "Running");
            assert!(body.0.get("final_output").is_none(), "body: {:?}", body.0);
            assert!(body.0.get("error").is_none(), "body: {:?}", body.0);
        }
    }

    // ── A workflow run's id on the executions route ──
    //
    // `GET /v1/executions/{id}` answers a workflow run of the caller's tenant
    // when no agent execution has the id, with `"kind": "workflow"` and the
    // fields the workflow route gives; an agent execution answers
    // `"kind": "agent"`; another tenant's workflow run stays 404.

    use super::{execution_or_workflow_status, ScopeGuard};
    use aegis_orchestrator_core::domain::execution::ExecutionStatus;
    use aegis_orchestrator_core::domain::repository::{
        WorkflowExecutionRepository, WorkflowRepository,
    };
    use aegis_orchestrator_core::domain::workflow::{
        StateKind, StateName, Workflow, WorkflowExecution, WorkflowMetadata, WorkflowSpec,
        WorkflowState,
    };
    use aegis_orchestrator_core::infrastructure::repositories::{
        InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
    };
    use std::collections::HashMap;

    #[derive(Clone)]
    struct BothKinds {
        executions: Arc<InMemoryExecutionRepository>,
        workflow_executions: Arc<InMemoryWorkflowExecutionRepository>,
        workflows: Arc<InMemoryWorkflowRepository>,
    }

    impl BothKinds {
        fn new() -> Self {
            Self {
                executions: Arc::new(InMemoryExecutionRepository::new()),
                workflow_executions: Arc::new(InMemoryWorkflowExecutionRepository::new()),
                workflows: Arc::new(InMemoryWorkflowRepository::new()),
            }
        }
    }

    async fn both_kinds_route(
        State(repos): State<BothKinds>,
        scope_guard: ScopeGuard,
        identity: Option<Extension<UserIdentity>>,
        headers: HeaderMap,
        Path(execution_id): Path<Uuid>,
    ) -> impl axum::response::IntoResponse {
        let delegation = headers
            .get(super::TENANT_DELEGATION_HEADER)
            .and_then(|v| v.to_str().ok());
        execution_or_workflow_status(
            repos.executions.as_ref(),
            repos.workflow_executions.as_ref(),
            repos.workflows.as_ref(),
            &scope_guard,
            identity.as_ref().map(|identity| &identity.0),
            delegation,
            None,
            execution_id,
        )
        .await
    }

    async fn get_any_status(
        repos: BothKinds,
        caller: UserIdentity,
        id: Uuid,
        tenant_header: Option<&str>,
    ) -> (u16, serde_json::Value) {
        let router = Router::new()
            .route("/v1/executions/{execution_id}", get(both_kinds_route))
            .with_state(repos);
        let scopes = "execution:read workflow:logs";
        let base = serve(
            router,
            Some(identity_provider(&[("caller", caller, scopes)])),
            None,
        )
        .await;
        let mut request = reqwest::Client::new()
            .get(format!("{base}/v1/executions/{id}"))
            .bearer_auth("caller");
        if let Some(tenant) = tenant_header {
            request = request.header("x-tenant-id", tenant);
        }
        let response = request.send().await.expect("loopback request");
        let status = response.status().as_u16();
        let body = response.json().await.unwrap_or(serde_json::Value::Null);
        (status, body)
    }

    pub(super) fn two_state_workflow() -> Workflow {
        let mut states = HashMap::new();
        for name in ["ANALYZE", "BUILD"] {
            states.insert(
                StateName::new(name).unwrap(),
                WorkflowState {
                    kind: StateKind::System {
                        command: "echo".to_string(),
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
                    artifacts: None,
                    cache: None,
                    environment: None,
                },
            );
        }
        Workflow::new(
            WorkflowMetadata {
                name: "the-forge".to_string(),
                version: Some("1.0.0".to_string()),
                description: None,
                labels: HashMap::new(),
                annotations: HashMap::new(),
                input_schema: None,
                output_schema: None,
                output_template: None,
            },
            WorkflowSpec {
                initial_state: StateName::new("ANALYZE").unwrap(),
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

    /// A workflow run of the consumer `owner-sub`, moved to `BUILD` and
    /// shaped by `shape`, with its workflow saved in the same tenant.
    async fn owner_workflow_run(
        repos: &BothKinds,
        shape: impl FnOnce(&mut WorkflowExecution),
    ) -> (TenantId, ExecutionId) {
        let tenant = TenantId::for_consumer_user("owner-sub").expect("owner tenant");
        let workflow = two_state_workflow();
        repos
            .workflows
            .save_for_tenant(&tenant, &workflow)
            .await
            .unwrap();
        let mut run = WorkflowExecution::new(
            &workflow,
            ExecutionId::new(),
            serde_json::json!({}),
            "aegis-system-operator".to_string(),
        );
        run.tenant_id = tenant.clone();
        run.transition_to(StateName::new("BUILD").unwrap());
        shape(&mut run);
        repos
            .workflow_executions
            .save_for_tenant(&tenant, &run)
            .await
            .unwrap();
        (tenant, run.id)
    }

    /// A workflow run's id answers 200 with `kind: workflow` and the run's
    /// state (today: 404 "Execution not found", the route reading agent
    /// executions only), for its owner and for the worker's delegated poll.
    #[tokio::test]
    async fn a_workflow_runs_id_answers_kind_workflow_and_its_current_state() {
        let repos = BothKinds::new();
        let (tenant, id) = owner_workflow_run(&repos, |_| {}).await;
        for (caller, header) in [
            (consumer("owner-sub"), None),
            (service_account(), Some(tenant.as_str())),
        ] {
            let (status, body) = get_any_status(repos.clone(), caller, id.0, header).await;
            assert_eq!(status, 200, "a workflow run's id answered: {body}");
            assert_eq!(body["kind"], "workflow", "body: {body}");
            assert_eq!(body["current_state"], "BUILD", "body: {body}");
            assert_eq!(body["status"], "running", "body: {body}");
            assert_eq!(body["workflow_name"], "the-forge", "body: {body}");
            assert_eq!(body["execution_id"], id.0.to_string(), "body: {body}");
            assert!(body["started_at"].is_string(), "body: {body}");
            assert!(body["last_transition_at"].is_string(), "body: {body}");
            assert!(
                body.get("final_output").is_none(),
                "a running workflow run carries no final output: {body}"
            );
        }
    }

    /// An ended workflow run answers its final output.
    #[tokio::test]
    async fn an_ended_workflow_run_answers_its_final_output() {
        let repos = BothKinds::new();
        let (_tenant, id) = owner_workflow_run(&repos, |run| {
            run.status = ExecutionStatus::Completed;
            run.final_output = Some(serde_json::json!({"summary": "built and tested"}));
        })
        .await;
        let (status, body) = get_any_status(repos, consumer("owner-sub"), id.0, None).await;
        assert_eq!(status, 200, "body: {body}");
        assert_eq!(body["kind"], "workflow", "body: {body}");
        assert_eq!(body["status"], "completed", "body: {body}");
        assert_eq!(
            body["final_output"],
            serde_json::json!({"summary": "built and tested"}),
            "body: {body}"
        );
    }

    /// An agent execution's id still answers as an agent execution, now
    /// with `kind: agent`.
    #[tokio::test]
    async fn an_agent_executions_id_answers_kind_agent() {
        let repos = BothKinds::new();
        let (tenant, id) = owner_execution(&repos.executions).await;
        let (status, body) = get_any_status(repos, consumer("owner-sub"), id.0, None).await;
        assert_eq!(status, 200, "body: {body}");
        assert_eq!(body["kind"], "agent", "body: {body}");
        assert_eq!(body["status"], "Running", "body: {body}");
        assert_eq!(body["tenant_id"], tenant.as_str(), "body: {body}");
    }

    /// Another tenant's workflow run is not found, as another tenant's
    /// agent execution is not.
    #[tokio::test]
    async fn another_tenants_workflow_run_answers_404() {
        let repos = BothKinds::new();
        let (_tenant, id) = owner_workflow_run(&repos, |_| {}).await;
        let (status, body) = get_any_status(repos, consumer("intruder-sub"), id.0, None).await;
        assert_eq!(status, 404, "body: {body}");
        assert_eq!(body["error"], "Execution not found", "body: {body}");
    }
}

#[cfg(test)]
mod cancel_ends_goal_tests {
    //! AEGIS ADR-131 U33a: `POST /v1/executions/{id}/cancel` (Zaru Web's
    //! stop) cancels the execution and closes the open goal it is bound to
    //! `cancelled`, with the reason naming it, before it answers; a following
    //! starting call is refused `goal_not_open`. Driven through the route's
    //! own cancel with a real `GoalService` over the in-memory store.

    use super::cancel_execution_ending_its_goal;
    use aegis_orchestrator_core::application::execution::ExecutionService;
    use aegis_orchestrator_core::application::goal_service::{GoalCaller, GoalService};
    use aegis_orchestrator_core::domain::agent::AgentId;
    use aegis_orchestrator_core::domain::events::ExecutionEvent;
    use aegis_orchestrator_core::domain::execution::{
        Execution, ExecutionId, ExecutionInput, ExecutionStatus, Iteration,
    };
    use aegis_orchestrator_core::domain::goal::{
        BoundKind, GoalChannel, GoalRepository, GoalState,
    };
    use aegis_orchestrator_core::domain::iam::UserIdentity;
    use aegis_orchestrator_core::domain::node_config::GoalsConfig;
    use aegis_orchestrator_core::domain::tenant::TenantId;
    use aegis_orchestrator_core::infrastructure::event_bus::{DomainEvent, EventBus};
    use aegis_orchestrator_core::infrastructure::repositories::postgres_goal::InMemoryGoalRepository;
    use anyhow::Result;
    use futures::Stream;
    use std::collections::HashMap;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    /// One running execution per id; a cancel ends it as the real service does.
    #[derive(Default)]
    pub(super) struct Executions(
        pub(super) Mutex<HashMap<ExecutionId, Execution>>,
        /// The runs below that a cancel leaves going.
        Mutex<Vec<ExecutionId>>,
    );

    #[async_trait::async_trait]
    impl ExecutionService for Executions {
        async fn start_execution(
            &self,
            _: AgentId,
            _: ExecutionInput,
            _: String,
            _: Option<&UserIdentity>,
        ) -> Result<ExecutionId> {
            anyhow::bail!("not exercised")
        }
        async fn start_execution_with_id(
            &self,
            _: ExecutionId,
            _: AgentId,
            _: ExecutionInput,
            _: String,
            _: Option<&UserIdentity>,
        ) -> Result<ExecutionId> {
            anyhow::bail!("not exercised")
        }
        async fn start_child_execution(
            &self,
            _: AgentId,
            _: ExecutionInput,
            _: ExecutionId,
        ) -> Result<ExecutionId> {
            anyhow::bail!("not exercised")
        }
        async fn get_execution_for_tenant(
            &self,
            _: &TenantId,
            _: ExecutionId,
        ) -> Result<Execution> {
            anyhow::bail!("not exercised")
        }
        async fn get_execution_unscoped(&self, _: ExecutionId) -> Result<Execution> {
            anyhow::bail!("not exercised")
        }
        async fn get_iterations_for_tenant(
            &self,
            _: &TenantId,
            _: ExecutionId,
        ) -> Result<Vec<Iteration>> {
            anyhow::bail!("not exercised")
        }
        async fn cancel_execution_for_tenant(
            &self,
            tenant: &TenantId,
            id: ExecutionId,
        ) -> Result<()> {
            let mut all = self.0.lock().unwrap();
            let e = all
                .get_mut(&id)
                .filter(|e| &e.tenant_id == tenant)
                .ok_or_else(|| anyhow::anyhow!("Execution not found"))?;
            e.status = ExecutionStatus::Cancelled;
            let left = self.1.lock().unwrap().clone();
            if !left.is_empty() {
                return Err(aegis_orchestrator_core::application::cluster::LeftBelow {
                    execution_id: id,
                    left,
                }
                .into());
            }
            Ok(())
        }
        async fn stream_execution(
            &self,
            _: ExecutionId,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ExecutionEvent>> + Send>>> {
            anyhow::bail!("not exercised")
        }
        async fn stream_agent_events(
            &self,
            _: AgentId,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<DomainEvent>> + Send>>> {
            anyhow::bail!("not exercised")
        }
        async fn list_executions_for_tenant(
            &self,
            _: &TenantId,
            _: Option<AgentId>,
            _: Option<aegis_orchestrator_core::domain::workflow::WorkflowId>,
            _: usize,
            _: usize,
        ) -> Result<Vec<Execution>> {
            anyhow::bail!("not exercised")
        }
        async fn delete_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<()> {
            anyhow::bail!("not exercised")
        }
        async fn record_llm_interaction(
            &self,
            _: ExecutionId,
            _: u8,
            _: aegis_orchestrator_core::domain::execution::LlmInteraction,
        ) -> Result<()> {
            anyhow::bail!("not exercised")
        }
        async fn store_iteration_trajectory(
            &self,
            _: ExecutionId,
            _: u8,
            _: Vec<aegis_orchestrator_core::domain::execution::TrajectoryStep>,
        ) -> Result<()> {
            anyhow::bail!("not exercised")
        }
    }

    #[tokio::test]
    async fn the_rest_cancel_of_a_bound_execution_closes_its_goal_before_it_answers() {
        let tenant = TenantId::for_consumer_user("owner-sub").unwrap();
        let caller = GoalCaller {
            tenant_id: tenant.clone(),
            user_sub: "owner-sub".to_string(),
        };
        let repo = Arc::new(InMemoryGoalRepository::new());
        let goals = GoalService::new(
            repo.clone(),
            Arc::new(EventBus::new(16)),
            GoalsConfig::default(),
        );
        let goal = goals
            .create(
                &caller,
                "Solve the routing problem.",
                "conversation-1",
                GoalChannel::Web,
            )
            .await
            .unwrap();
        let mut execution = Execution::new(
            AgentId::new(),
            ExecutionInput {
                intent: Some("solve".to_string()),
                input: serde_json::json!({}),
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: None,
                attachments: Vec::new(),
            },
            5,
            "zaru-free".to_string(),
        );
        execution.tenant_id = tenant.clone();
        execution.start();
        let id = execution.id;
        goals.bind(goal.id, id, BoundKind::Agent).await.unwrap();
        let executions = Executions::default();
        executions.0.lock().unwrap().insert(id, execution);

        cancel_execution_ending_its_goal(&executions, Some(&goals), &tenant, id)
            .await
            .unwrap();

        assert_eq!(
            executions.0.lock().unwrap()[&id].status,
            ExecutionStatus::Cancelled
        );
        let stored = repo.find_goal(goal.id).await.unwrap().unwrap();
        println!(
            "after POST /v1/executions/{id}/cancel: the goal is {} ({:?})",
            stored.state.as_str(),
            stored.closed_reason
        );
        assert_eq!(
            stored.state,
            GoalState::Cancelled,
            "the REST cancel ends the goal"
        );
        assert_eq!(
            stored.closed_reason,
            Some(format!("its execution {id} was cancelled"))
        );
        let refused = goals.open_goal_for(&caller, goal.id).await.unwrap_err();
        assert_eq!(
            refused.code(),
            "goal_not_open",
            "a following starting call is refused"
        );
    }

    /// When the goal could not be closed and a run below goes on as well, the
    /// answer tells both.
    #[test]
    fn a_goal_still_open_hides_no_run_left_below() {
        use aegis_orchestrator_core::application::cluster::LeftBelow;
        use aegis_orchestrator_core::application::goal_service::CancelPathError;
        let (execution_id, left) = (ExecutionId::new(), ExecutionId::new());
        let still_open = CancelPathError::GoalStillOpen {
            execution_id,
            goal_id: None,
            reason: "no answer".to_string(),
        };
        let below = LeftBelow {
            execution_id,
            left: vec![left],
        };

        let error = super::with_left_below(Err(still_open), Some(below.into()))
            .expect_err("neither is a success");

        let text = error.to_string();
        assert!(text.contains("may still be open: no answer"), "{text}");
        assert!(text.contains(&left.to_string()), "{text}");
    }

    /// A run that has stopped ends its goal also when a run below it could
    /// not be cancelled, so no round starts the work again; the answer is an
    /// error that names what is left.
    #[tokio::test]
    async fn a_cancel_that_leaves_a_run_below_closes_the_goal_and_names_it() {
        let tenant = TenantId::for_consumer_user("owner-sub").unwrap();
        let caller = GoalCaller {
            tenant_id: tenant.clone(),
            user_sub: "owner-sub".to_string(),
        };
        let repo = Arc::new(InMemoryGoalRepository::new());
        let bus = Arc::new(EventBus::new(16));
        let goals = GoalService::new(repo.clone(), bus, GoalsConfig::default());
        let goal = goals
            .create(&caller, "Solve it.", "conversation-1", GoalChannel::Web)
            .await
            .unwrap();
        let input = ExecutionInput {
            intent: Some("solve".to_string()),
            input: serde_json::json!({}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        };
        let mut execution = Execution::new(AgentId::new(), input, 5, "zaru-free".to_string());
        execution.tenant_id = tenant.clone();
        execution.start();
        let id = execution.id;
        goals.bind(goal.id, id, BoundKind::Agent).await.unwrap();
        let executions = Executions::default();
        executions.0.lock().unwrap().insert(id, execution);
        let left = ExecutionId::new();
        executions.1.lock().unwrap().push(left);

        let error = cancel_execution_ending_its_goal(&executions, Some(&goals), &tenant, id)
            .await
            .expect_err("a run goes on");

        assert!(error.to_string().contains(&left.to_string()), "{error}");
        let stored = repo.find_goal(goal.id).await.unwrap().unwrap();
        assert_eq!(stored.state, GoalState::Cancelled);
    }
}

#[cfg(test)]
mod delete_answer_tests {
    use super::delete_failure;
    use aegis_orchestrator_core::domain::execution::ExecutionError;
    use axum::http::StatusCode;

    /// A run that goes on, or one below it, is a 409 that says what to do.
    /// Any other failure is a 500 that keeps the store's words to the log.
    #[test]
    fn a_run_that_has_not_ended_answers_409_and_what_to_do() {
        for (error, words) in [
            (
                ExecutionError::NotEnded,
                "The run has not ended yet. Cancel it first.",
            ),
            (
                ExecutionError::NotEndedBelow,
                "A run that this run started has not ended yet. Cancel it first.",
            ),
        ] {
            let (status, body) = delete_failure(&error.into());
            assert_eq!(status, StatusCode::CONFLICT, "{words}");
            assert_eq!(body.0["error"], words);
        }

        let (status, body) = delete_failure(&anyhow::anyhow!("the database is away"));
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        let body = body.0.to_string();
        assert!(!body.contains("the database is away"), "{body}");
    }
}

#[cfg(test)]
mod cancel_tenant_tests {
    //! The cancel route `POST /v1/executions/{id}/cancel` resolves its tenant
    //! as the status route does (ADR-100): a service account that names a
    //! tenant in `X-Tenant-Id` cancels that tenant's execution — the Temporal
    //! worker's cancel of a user's agent execution — and any other caller
    //! stays in its own tenant. Driven through the daemon's real
    //! authentication stack (`test_support::serve`).

    use super::cancel_ends_goal_tests::Executions;
    use super::execution_cancel;
    use crate::daemon::handlers::test_support::{
        consumer, identity_provider, serve, service_account,
    };
    use aegis_orchestrator_core::domain::agent::AgentId;
    use aegis_orchestrator_core::domain::execution::{
        Execution, ExecutionId, ExecutionInput, ExecutionStatus,
    };
    use aegis_orchestrator_core::domain::iam::UserIdentity;
    use aegis_orchestrator_core::domain::tenant::TenantId;
    use axum::extract::{Extension, Path, State};
    use axum::http::HeaderMap;
    use axum::routing::post;
    use axum::Router;
    use std::sync::Arc;
    use uuid::Uuid;

    const SCOPES: &str = "execution:cancel";

    async fn cancel_route(
        State(executions): State<Arc<Executions>>,
        identity: Option<Extension<UserIdentity>>,
        headers: HeaderMap,
        Path(execution_id): Path<Uuid>,
    ) -> impl axum::response::IntoResponse {
        let delegation = headers
            .get(super::TENANT_DELEGATION_HEADER)
            .and_then(|v| v.to_str().ok());
        execution_cancel(
            executions.as_ref(),
            None,
            identity.as_ref().map(|identity| &identity.0),
            delegation,
            None,
            execution_id,
        )
        .await
    }

    /// One running execution in the tenant of the consumer `owner-sub`.
    fn owner_execution(executions: &Executions) -> (TenantId, ExecutionId) {
        let tenant = TenantId::for_consumer_user("owner-sub").expect("owner tenant");
        let mut execution = Execution::new(
            AgentId::new(),
            ExecutionInput {
                intent: Some("work".to_string()),
                input: serde_json::json!({}),
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: None,
                attachments: Vec::new(),
            },
            1,
            "aegis-system-operator".to_string(),
        );
        execution.tenant_id = tenant.clone();
        execution.start();
        let id = execution.id;
        executions.0.lock().unwrap().insert(id, execution);
        (tenant, id)
    }

    fn status_of(executions: &Executions, id: ExecutionId) -> ExecutionStatus {
        executions.0.lock().unwrap()[&id].status.clone()
    }

    async fn post_cancel(
        executions: Arc<Executions>,
        caller: UserIdentity,
        execution_id: ExecutionId,
        tenant_header: Option<&str>,
    ) -> (u16, serde_json::Value) {
        let router = Router::new()
            .route("/v1/executions/{execution_id}/cancel", post(cancel_route))
            .with_state(executions);
        let base = serve(
            router,
            Some(identity_provider(&[("caller", caller, SCOPES)])),
            None,
        )
        .await;
        let mut request = reqwest::Client::new()
            .post(format!("{base}/v1/executions/{}/cancel", execution_id.0))
            .bearer_auth("caller");
        if let Some(tenant) = tenant_header {
            request = request.header("x-tenant-id", tenant);
        }
        let response = request.send().await.expect("loopback request");
        let status = response.status().as_u16();
        let body = response.json().await.unwrap_or(serde_json::Value::Null);
        (status, body)
    }

    /// The Temporal worker's cancel: a service account naming the
    /// execution's tenant cancels it (before: 500, "Execution not found",
    /// the tenant taken from the service account alone).
    #[tokio::test]
    async fn a_service_account_naming_the_tenant_cancels_its_execution() {
        let executions = Arc::new(Executions::default());
        let (tenant, id) = owner_execution(&executions);
        let (status, body) = post_cancel(
            executions.clone(),
            service_account(),
            id,
            Some(tenant.as_str()),
        )
        .await;
        assert_eq!(
            status, 200,
            "a service account naming the tenant was not let cancel its execution; body: {body}"
        );
        assert_eq!(body["success"], true);
        assert_eq!(status_of(&executions, id), ExecutionStatus::Cancelled);
    }

    /// A service account that names no tenant stays in the system tenant,
    /// as before: another tenant's execution is not found and keeps running.
    #[tokio::test]
    async fn a_service_account_without_the_header_keeps_its_answer() {
        let executions = Arc::new(Executions::default());
        let (_tenant, id) = owner_execution(&executions);
        let (status, body) = post_cancel(executions.clone(), service_account(), id, None).await;
        assert_eq!(status, 500, "body: {body}");
        assert_eq!(body["error"], "Execution not found");
        assert_eq!(status_of(&executions, id), ExecutionStatus::Running);
    }

    /// A user naming another user's tenant is refused by the tenant
    /// middleware (`forbidden_tenant_switch`), and the execution keeps
    /// running.
    #[tokio::test]
    async fn a_user_naming_another_tenant_is_refused() {
        let executions = Arc::new(Executions::default());
        let (tenant, id) = owner_execution(&executions);
        let (status, body) = post_cancel(
            executions.clone(),
            consumer("intruder-sub"),
            id,
            Some(tenant.as_str()),
        )
        .await;
        assert_eq!(status, 403, "body: {body}");
        assert_eq!(status_of(&executions, id), ExecutionStatus::Running);
    }

    /// Past the middleware, the cancel itself ignores the header for a
    /// caller that may not delegate (`resolve_effective_tenant`): a user
    /// naming another tenant is scoped to its own and cancels nothing.
    #[tokio::test]
    async fn the_cancel_scopes_a_user_naming_another_tenant_to_its_own() {
        let executions = Executions::default();
        let (tenant, id) = owner_execution(&executions);
        let (status, _) = execution_cancel(
            &executions,
            None,
            Some(&consumer("intruder-sub")),
            Some(tenant.as_str()),
            None,
            id.0,
        )
        .await;
        assert_eq!(status.as_u16(), 500);
        assert_eq!(status_of(&executions, id), ExecutionStatus::Running);
    }
}

#[cfg(test)]
mod list_offset_tests {
    //! `GET /v1/executions` pages by `offset` as the workflow list does:
    //! `?limit=20&offset=20` answers the twenty executions after the first
    //! twenty, newest first, and a missing offset answers from the newest
    //! (row `executions-list-no-offset-2026-10-21`: the offset was dropped,
    //! so every page was the first). Driven through the daemon's real
    //! authentication stack (`test_support::serve`).

    use super::{
        list_executions, next_offset_header, ListExecutionsQuery, Refusal,
        DEFAULT_MAX_EXECUTION_LIST_LIMIT,
    };
    use crate::daemon::handlers::test_support::{consumer, identity_provider, operator, serve};
    use aegis_orchestrator_core::application::execution::ExecutionService;
    use aegis_orchestrator_core::domain::agent::AgentId;
    use aegis_orchestrator_core::domain::events::ExecutionEvent;
    use aegis_orchestrator_core::domain::execution::{
        Execution, ExecutionId, ExecutionInput, Iteration,
    };
    use aegis_orchestrator_core::domain::iam::{AegisRole, UserIdentity};
    use aegis_orchestrator_core::domain::repository::ExecutionRepository;
    use aegis_orchestrator_core::domain::tenant::TenantId;
    use aegis_orchestrator_core::domain::workflow::WorkflowId;
    use aegis_orchestrator_core::infrastructure::event_bus::DomainEvent;
    use aegis_orchestrator_core::infrastructure::repositories::{
        InMemoryExecutionRepository, InMemoryWorkflowRepository,
    };
    use anyhow::Result;
    use axum::extract::{Extension, Query, State};
    use axum::routing::get;
    use axum::Router;
    use futures::Stream;
    use std::collections::HashMap;
    use std::pin::Pin;
    use std::sync::Arc;

    /// Lists the in-memory store's executions the way the daemon's service
    /// does: one agent's, one workflow's (by the ids `workflows` names) or
    /// all of the tenant's, newest first, the `limit` after the first
    /// `offset`.
    #[derive(Default)]
    pub(super) struct StoreListed {
        pub(super) repo: Arc<InMemoryExecutionRepository>,
        pub(super) workflows: HashMap<WorkflowId, Vec<ExecutionId>>,
    }

    #[async_trait::async_trait]
    impl ExecutionService for StoreListed {
        async fn start_execution(
            &self,
            _: AgentId,
            _: ExecutionInput,
            _: String,
            _: Option<&UserIdentity>,
        ) -> Result<ExecutionId> {
            anyhow::bail!("not exercised")
        }
        async fn start_execution_with_id(
            &self,
            _: ExecutionId,
            _: AgentId,
            _: ExecutionInput,
            _: String,
            _: Option<&UserIdentity>,
        ) -> Result<ExecutionId> {
            anyhow::bail!("not exercised")
        }
        async fn start_child_execution(
            &self,
            _: AgentId,
            _: ExecutionInput,
            _: ExecutionId,
        ) -> Result<ExecutionId> {
            anyhow::bail!("not exercised")
        }
        async fn get_execution_for_tenant(
            &self,
            _: &TenantId,
            _: ExecutionId,
        ) -> Result<Execution> {
            anyhow::bail!("not exercised")
        }
        async fn get_execution_unscoped(&self, _: ExecutionId) -> Result<Execution> {
            anyhow::bail!("not exercised")
        }
        async fn get_iterations_for_tenant(
            &self,
            _: &TenantId,
            _: ExecutionId,
        ) -> Result<Vec<Iteration>> {
            anyhow::bail!("not exercised")
        }
        async fn cancel_execution_for_tenant(
            &self,
            tenant: &TenantId,
            id: ExecutionId,
        ) -> Result<()> {
            let mut run = self
                .repo
                .find_by_id_for_tenant(tenant, id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("Execution not found"))?;
            run.status = aegis_orchestrator_core::domain::execution::ExecutionStatus::Cancelled;
            self.repo.save_for_tenant(tenant, &run).await?;
            Ok(())
        }
        async fn stream_execution(
            &self,
            _: ExecutionId,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ExecutionEvent>> + Send>>> {
            anyhow::bail!("not exercised")
        }
        async fn stream_agent_events(
            &self,
            _: AgentId,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<DomainEvent>> + Send>>> {
            anyhow::bail!("not exercised")
        }
        async fn list_executions_for_tenant(
            &self,
            tenant: &TenantId,
            agent_id: Option<AgentId>,
            workflow_id: Option<WorkflowId>,
            limit: usize,
            offset: usize,
        ) -> Result<Vec<Execution>> {
            if let Some(workflow_id) = workflow_id {
                let members = self
                    .workflows
                    .get(&workflow_id)
                    .cloned()
                    .unwrap_or_default();
                let mut rows: Vec<Execution> = self
                    .repo
                    .find_recent_for_tenant(tenant, usize::MAX, 0)
                    .await?
                    .into_iter()
                    .filter(|e| members.contains(&e.id))
                    .collect();
                rows.sort_by_key(|e| std::cmp::Reverse(e.started_at));
                return Ok(rows.into_iter().skip(offset).take(limit).collect());
            }
            Ok(match agent_id {
                Some(agent_id) => {
                    self.repo
                        .find_by_agent_for_tenant(tenant, agent_id, limit, offset)
                        .await?
                }
                None => {
                    self.repo
                        .find_recent_for_tenant(tenant, limit, offset)
                        .await?
                }
            })
        }
        async fn delete_execution_for_tenant(
            &self,
            tenant: &TenantId,
            id: ExecutionId,
        ) -> Result<()> {
            self.repo.delete_for_tenant(tenant, id).await?;
            Ok(())
        }
        async fn record_llm_interaction(
            &self,
            _: ExecutionId,
            _: u8,
            _: aegis_orchestrator_core::domain::execution::LlmInteraction,
        ) -> Result<()> {
            anyhow::bail!("not exercised")
        }
        async fn store_iteration_trajectory(
            &self,
            _: ExecutionId,
            _: u8,
            _: Vec<aegis_orchestrator_core::domain::execution::TrajectoryStep>,
        ) -> Result<()> {
            anyhow::bail!("not exercised")
        }
    }

    #[derive(Clone)]
    struct ListState {
        service: Arc<StoreListed>,
        workflows: Arc<InMemoryWorkflowRepository>,
    }

    async fn list_route(
        State(state): State<ListState>,
        identity: Option<Extension<UserIdentity>>,
        Query(query): Query<ListExecutionsQuery>,
    ) -> Result<(axum::http::HeaderMap, axum::Json<Vec<serde_json::Value>>), Refusal> {
        let (answer, next_offset) = list_executions(
            state.service.repo.as_ref(),
            state.service.as_ref(),
            state.workflows.as_ref(),
            DEFAULT_MAX_EXECUTION_LIST_LIMIT,
            identity.as_ref().map(|identity| &identity.0),
            None,
            &query,
        )
        .await?;
        Ok((next_offset_header(next_offset), axum::Json(answer)))
    }

    /// One execution of `agent` in `tenant`, started `second` seconds after
    /// a fixed instant.
    fn execution(tenant: &TenantId, agent: AgentId, second: i64) -> Execution {
        let mut execution = Execution::new(
            agent,
            ExecutionInput {
                intent: Some("work".to_string()),
                input: serde_json::json!({}),
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: None,
                attachments: Vec::new(),
            },
            1,
            "aegis-system-operator".to_string(),
        );
        execution.tenant_id = tenant.clone();
        execution.started_at =
            chrono::DateTime::from_timestamp(1_760_000_000 + second, 0).expect("an instant");
        execution
    }

    /// Store `executions` and answer their ids newest first.
    async fn stored(repo: &InMemoryExecutionRepository, executions: &[Execution]) -> Vec<String> {
        for execution in executions {
            repo.save_for_tenant(&execution.tenant_id, execution)
                .await
                .unwrap();
        }
        let mut newest_first: Vec<&Execution> = executions.iter().collect();
        newest_first.sort_by_key(|e| std::cmp::Reverse(e.started_at));
        newest_first.iter().map(|e| e.id.0.to_string()).collect()
    }

    /// `GET /v1/executions{query}` as `caller`.
    async fn answer(service: StoreListed, caller: UserIdentity, query: &str) -> reqwest::Response {
        let router = Router::new()
            .route("/v1/executions", get(list_route))
            .with_state(ListState {
                service: Arc::new(service),
                workflows: Arc::new(InMemoryWorkflowRepository::new()),
            });
        let base = serve(
            router,
            Some(identity_provider(&[("caller", caller, "execution:list")])),
            None,
        )
        .await;
        reqwest::Client::new()
            .get(format!("{base}/v1/executions{query}"))
            .bearer_auth("caller")
            .send()
            .await
            .expect("loopback request")
    }

    /// The status and the ids `GET /v1/executions{query}` answers `caller`,
    /// in order.
    async fn list(service: StoreListed, caller: UserIdentity, query: &str) -> (u16, Vec<String>) {
        let response = answer(service, caller, query).await;
        let status = response.status().as_u16();
        let body: serde_json::Value = response.json().await.unwrap_or(serde_json::Value::Null);
        let ids = body
            .as_array()
            .unwrap_or_else(|| panic!("an array of executions, not {body}"))
            .iter()
            .map(|e| e["id"].as_str().expect("an id").to_string())
            .collect();
        (status, ids)
    }

    /// A consumer with forty-five executions: no offset answers the newest
    /// twenty, `offset=20` the next twenty, `offset=40` the last five.
    #[tokio::test]
    async fn a_tenants_list_answers_the_rows_after_the_offset() {
        let owner = consumer("owner-sub");
        let tenant = TenantId::for_consumer_user("owner-sub").expect("owner tenant");
        let agent = AgentId::new();
        let mut pages = Vec::new();
        for query in ["?limit=20", "?limit=20&offset=20", "?limit=20&offset=40"] {
            let service = StoreListed::default();
            let executions: Vec<Execution> =
                (0..45).map(|i| execution(&tenant, agent, i)).collect();
            let expected = stored(&service.repo, &executions).await;
            let (status, ids) = list(service, owner.clone(), query).await;
            println!("{query}: {status}, {} rows", ids.len());
            assert_eq!(status, 200);
            pages.push((query, ids, expected));
        }
        for ((query, ids, expected), range) in pages.into_iter().zip([0..20, 20..40, 40..45]) {
            assert_eq!(
                ids,
                expected[range.clone()].to_vec(),
                "{query} answers the rows {range:?}, newest first"
            );
        }
    }

    /// `active=true` answers the pending and the running executions alone,
    /// newest first, of the caller's tenant, or of every tenant for an
    /// operator; with an agent it answers that agent's.
    #[tokio::test]
    async fn the_active_executions_are_listed_alone() {
        use aegis_orchestrator_core::domain::execution::ExecutionStatus;
        let tenant = TenantId::for_consumer_user("owner-sub").expect("owner tenant");
        let other = TenantId::for_consumer_user("other-sub").expect("other tenant");
        let (agent, second_agent) = (AgentId::new(), AgentId::new());
        for (caller, filter, expected) in [
            (consumer("owner-sub"), String::new(), vec![3, 1, 0]),
            (consumer("owner-sub"), "&limit=1&offset=1".into(), vec![1]),
            (
                consumer("owner-sub"),
                format!("&agent_id={}", second_agent.0),
                vec![3],
            ),
            (operator(AegisRole::Admin), String::new(), vec![4, 3, 1, 0]),
        ] {
            let executions: Vec<Execution> = [
                (&tenant, agent, ExecutionStatus::Running),
                (&tenant, agent, ExecutionStatus::Pending),
                (&tenant, agent, ExecutionStatus::Completed),
                (&tenant, second_agent, ExecutionStatus::Running),
                (&other, agent, ExecutionStatus::Running),
            ]
            .into_iter()
            .zip(0..)
            .map(|((tenant, agent, status), second)| {
                let mut execution = execution(tenant, agent, second);
                execution.status = status;
                execution
            })
            .collect();
            let service = StoreListed::default();
            stored(&service.repo, &executions).await;
            let (status, ids) = list(service, caller, &format!("?active=true{filter}")).await;
            assert_eq!(status, 200);
            let expected: Vec<String> = expected
                .into_iter()
                .map(|at: usize| executions[at].id.0.to_string())
                .collect();
            assert_eq!(ids, expected, "{filter}");
        }
    }

    #[tokio::test]
    async fn the_active_executions_of_a_workflow_name_are_refused() {
        let query = "?active=true&workflow_name=ci";
        let response = answer(StoreListed::default(), consumer("owner-sub"), query).await;
        assert_eq!(response.status().as_u16(), 400);
    }

    /// An operator's list of every tenant pages the same way.
    #[tokio::test]
    async fn an_operators_list_of_every_tenant_answers_the_rows_after_the_offset() {
        let tenant_a = TenantId::for_consumer_user("a-sub").expect("tenant a");
        let tenant_b = TenantId::for_consumer_user("b-sub").expect("tenant b");
        let agent = AgentId::new();
        let mut answered = Vec::new();
        for query in ["?limit=20", "?limit=20&offset=20"] {
            let service = StoreListed::default();
            let executions: Vec<Execution> = (0..30)
                .map(|i| {
                    let tenant = if i % 2 == 0 { &tenant_a } else { &tenant_b };
                    execution(tenant, agent, i)
                })
                .collect();
            let expected = stored(&service.repo, &executions).await;
            let (status, ids) = list(service, operator(AegisRole::Admin), query).await;
            println!("operator {query}: {status}, {} rows", ids.len());
            assert_eq!(status, 200);
            answered.push((query, ids, expected));
        }
        for ((query, ids, expected), range) in answered.into_iter().zip([0..20, 20..30]) {
            assert_eq!(
                ids,
                expected[range.clone()].to_vec(),
                "{query} answers the rows {range:?}, newest first"
            );
        }
    }

    /// A page that others follow names the offset of the next one, also
    /// when the server's highest page cut what `limit` asked; the last page
    /// names none.
    #[tokio::test]
    async fn a_page_names_the_offset_of_the_next_one() {
        let tenant = TenantId::for_consumer_user("owner-sub").expect("owner tenant");
        let agent = AgentId::new();
        for (held, query, rows, next) in [
            (45, "?limit=20", 20, Some("20")),
            (45, "?limit=20&offset=20", 20, Some("40")),
            (45, "?limit=20&offset=40", 5, None),
            (40, "?limit=20&offset=20", 20, None),
            (1001, "?limit=5000", 1000, Some("1000")),
        ] {
            let service = StoreListed::default();
            let executions: Vec<Execution> =
                (0..held).map(|i| execution(&tenant, agent, i)).collect();
            stored(&service.repo, &executions).await;
            let response = answer(service, consumer("owner-sub"), query).await;
            let named = response
                .headers()
                .get("x-next-offset")
                .map(|value| value.to_str().expect("a number").to_string());
            let body: Vec<serde_json::Value> = response.json().await.expect("an array");
            assert_eq!(body.len(), rows, "{held} held, {query}");
            assert_eq!(named.as_deref(), next, "{held} held, {query}");
        }
    }

    /// One agent's executions page by offset among another agent's.
    #[tokio::test]
    async fn one_agents_list_answers_the_rows_after_the_offset() {
        let owner = consumer("owner-sub");
        let tenant = TenantId::for_consumer_user("owner-sub").expect("owner tenant");
        let agent = AgentId::new();
        let other = AgentId::new();
        let service = StoreListed::default();
        let mine: Vec<Execution> = (0..6).map(|i| execution(&tenant, agent, 2 * i)).collect();
        let theirs: Vec<Execution> = (0..6)
            .map(|i| execution(&tenant, other, 2 * i + 1))
            .collect();
        let expected = stored(&service.repo, &mine).await;
        stored(&service.repo, &theirs).await;
        let query = format!("?agent_id={}&limit=2&offset=2", agent.0);
        let (status, ids) = list(service, owner, &query).await;
        println!("{query}: {status}, {ids:?}");
        assert_eq!(status, 200);
        assert_eq!(ids, expected[2..4].to_vec(), "the agent's third and fourth");
    }

    /// A workflow name's executions across two versions page by offset over
    /// the merged list, newest first.
    #[tokio::test]
    async fn a_workflow_names_list_across_versions_answers_the_rows_after_the_offset() {
        let tenant = TenantId::for_consumer_user("owner-sub").expect("owner tenant");
        let agent = AgentId::new();
        let (v1, v2) = (WorkflowId::new(), WorkflowId::new());
        let mut service = StoreListed::default();
        let executions: Vec<Execution> = (0..10).map(|i| execution(&tenant, agent, i)).collect();
        let expected = stored(&service.repo, &executions).await;
        for (i, e) in executions.iter().enumerate() {
            let version = if i % 2 == 0 { v1 } else { v2 };
            service.workflows.entry(version).or_default().push(e.id);
        }
        let rows = service
            .list_executions_for_workflows_for_tenant(&tenant, &[v1, v2], 3, 3)
            .await
            .expect("the merged list");
        let ids: Vec<String> = rows.iter().map(|e| e.id.0.to_string()).collect();
        println!("versions v1, v2, limit 3, offset 3: {ids:?}");
        assert_eq!(ids, expected[3..6].to_vec(), "the merged fourth to sixth");
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `GET /v1/workflow-gates` (`status=pending`, `answered` and `any`) driven
//! over HTTP through the daemon's authentication stack. One world of runs is seeded through the
//! repository traits, as the Temporal listener persists them: once on an
//! in-memory trail (the repository trait's default query) and once on the
//! real PostgreSQL repositories with every migration applied (the Postgres
//! query), when `AEGIS_TEST_POSTGRES_URL` names a server.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use aegis_orchestrator_core::domain::execution::{ExecutionId, ExecutionStatus};
use aegis_orchestrator_core::domain::repository::{
    RepositoryError, WorkflowExecutionRepository, WorkflowRepository,
};
use aegis_orchestrator_core::domain::team::Team;
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{
    StateKind, StateName, TransitionCondition, TransitionRule, Workflow, WorkflowExecution,
    WorkflowExecutionEventRecord, WorkflowMetadata, WorkflowSpec, WorkflowState,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow::PostgresWorkflowRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow_execution::PostgresWorkflowExecutionRepository;
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
};
use aegis_orchestrator_core::infrastructure::TemporalEventPayload;
use reqwest::Method;
use serde_json::{json, Value};

use super::{workflow_gates_router, WorkflowGatesState};
use crate::daemon::handlers::test_support::{
    consumer, identity_provider, send, send_with_headers, serve, serve_with_teams, service_account,
    tenant_user, Teams,
};

const OWNER: &str = "owner-sub";
const OTHER: &str = "other-sub";
const MEMBER_A: &str = "member-a";
const MEMBER_B: &str = "member-b";
const TEAM: &str = "acme";
const READ: &str = "workflow:read";

/// The in-memory execution repository with an event trail: it stores what
/// `append_event` is given and pages it back in sequence order. It does not
/// override `find_running_with_latest_event_for_tenant`, so the trait's
/// default answers.
struct TrailRepository {
    executions: InMemoryWorkflowExecutionRepository,
    events: Mutex<HashMap<ExecutionId, Vec<WorkflowExecutionEventRecord>>>,
}

#[async_trait::async_trait]
impl WorkflowExecutionRepository for TrailRepository {
    async fn add_running_state(
        &self,
        _tenant_id: &aegis_orchestrator_core::domain::tenant::TenantId,
        _execution_id: aegis_orchestrator_core::domain::execution::ExecutionId,
        _state: &aegis_orchestrator_core::domain::workflow::StateName,
    ) -> Result<(), aegis_orchestrator_core::domain::repository::RepositoryError> {
        Ok(())
    }

    async fn remove_running_state(
        &self,
        _tenant_id: &aegis_orchestrator_core::domain::tenant::TenantId,
        _execution_id: aegis_orchestrator_core::domain::execution::ExecutionId,
        _state: &aegis_orchestrator_core::domain::workflow::StateName,
    ) -> Result<(), aegis_orchestrator_core::domain::repository::RepositoryError> {
        Ok(())
    }
    async fn save_for_tenant(
        &self,
        tenant_id: &TenantId,
        execution: &WorkflowExecution,
    ) -> Result<(), RepositoryError> {
        self.executions.save_for_tenant(tenant_id, execution).await
    }

    async fn find_by_id_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<Option<WorkflowExecution>, RepositoryError> {
        self.executions.find_by_id_for_tenant(tenant_id, id).await
    }

    async fn find_active_for_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
        self.executions.find_active_for_tenant(tenant_id).await
    }

    async fn find_by_workflow_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_id: aegis_orchestrator_core::domain::workflow::WorkflowId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
        self.executions
            .find_by_workflow_for_tenant(tenant_id, workflow_id, limit, offset)
            .await
    }

    async fn list_paginated_for_tenant(
        &self,
        tenant_id: &TenantId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
        self.executions
            .list_paginated_for_tenant(tenant_id, limit, offset)
            .await
    }

    async fn list_paginated_all(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
        self.executions.list_paginated_all(limit, offset).await
    }

    async fn count_by_workflow_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_id: aegis_orchestrator_core::domain::workflow::WorkflowId,
    ) -> Result<i64, RepositoryError> {
        self.executions
            .count_by_workflow_for_tenant(tenant_id, workflow_id)
            .await
    }

    async fn update_temporal_linkage_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _execution_id: ExecutionId,
        _temporal_workflow_id: &str,
        _temporal_run_id: &str,
    ) -> Result<(), RepositoryError> {
        Ok(())
    }

    async fn append_event(
        &self,
        execution_id: ExecutionId,
        sequence_number: i64,
        event_type: String,
        payload: Value,
        iteration_number: Option<u8>,
    ) -> Result<(), RepositoryError> {
        let mut events = self.events.lock().unwrap();
        let trail = events.entry(execution_id).or_default();
        if trail.iter().all(|event| event.sequence != sequence_number) {
            trail.push(WorkflowExecutionEventRecord {
                sequence: sequence_number,
                event_type,
                state_name: None,
                iteration_number,
                payload,
                recorded_at: chrono::Utc::now(),
            });
        }
        Ok(())
    }

    async fn find_events_by_execution(
        &self,
        id: ExecutionId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<WorkflowExecutionEventRecord>, RepositoryError> {
        let mut trail = self
            .events
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .unwrap_or_default();
        trail.sort_by_key(|event| event.sequence);
        Ok(trail.into_iter().skip(offset).take(limit).collect())
    }

    async fn find_tenant_id_by_execution(
        &self,
        id: ExecutionId,
    ) -> Result<Option<TenantId>, RepositoryError> {
        self.executions.find_tenant_id_by_execution(id).await
    }
}

fn forge() -> Workflow {
    let mut states = HashMap::new();
    states.insert(
        StateName::new("AWAIT_REQUIREMENTS_APPROVAL").unwrap(),
        WorkflowState {
            kind: StateKind::System {
                command: "echo gate".to_string(),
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
            artifacts: None,
            cache: None,
            environment: None,
        },
    );
    states.insert(
        StateName::new("END").unwrap(),
        WorkflowState {
            kind: StateKind::System {
                command: "echo end".to_string(),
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
            initial_state: StateName::new("AWAIT_REQUIREMENTS_APPROVAL").unwrap(),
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

/// An event as the listener persists it: the worker's body, read into the
/// payload struct and written back whole.
fn persisted(
    execution: ExecutionId,
    workflow: &Workflow,
    sequence: i64,
    event_type: &str,
    at: &str,
    extra: Value,
) -> Value {
    let mut body = json!({
        "event_type": event_type,
        "execution_id": execution.to_string(),
        "temporal_sequence_number": sequence,
        "workflow_id": workflow.id.to_string(),
        "timestamp": at,
    });
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    let payload: TemporalEventPayload = serde_json::from_value(body).unwrap();
    serde_json::to_value(&payload).unwrap()
}

/// What the world holds, by run.
struct World {
    base: String,
    waiting: ExecutionId,
    reposted: ExecutionId,
    past: ExecutionId,
    ended: ExecutionId,
    others: ExecutionId,
    member_b: ExecutionId,
    answered_yes: ExecutionId,
    answered_no: ExecutionId,
    timed_out: ExecutionId,
    others_answered: ExecutionId,
}

/// Seed the runs through the repositories and serve the route over them.
async fn world(
    executions: Arc<dyn WorkflowExecutionRepository>,
    workflows: Arc<dyn WorkflowRepository>,
) -> World {
    let owner_tenant = TenantId::for_consumer_user(OWNER).unwrap();
    let other_tenant = TenantId::for_consumer_user(OTHER).unwrap();
    let team_tenant = TenantId::from_realm_slug(TEAM).unwrap();
    // One workflow of the name per tenant: a workflow's id is unique.
    let mut forges = HashMap::new();
    for tenant in [&owner_tenant, &other_tenant, &team_tenant] {
        let workflow = forge();
        workflows.save_for_tenant(tenant, &workflow).await.unwrap();
        forges.insert(tenant.clone(), workflow);
    }

    // (tenant, starter, status, events as (sequence, type, at, extra))
    type Event = (i64, &'static str, &'static str, Value);
    let gate = |prompt: &str| {
        json!({
            "state_name": "AWAIT_REQUIREMENTS_APPROVAL",
            "prompt": prompt,
            "responses": ["yes", "no"],
            "expires_at": "2026-10-13T07:00:00.000Z",
        })
    };
    let entered = json!({ "state_name": "AWAIT_REQUIREMENTS_APPROVAL" });
    let runs: Vec<(TenantId, Option<&str>, ExecutionStatus, Vec<Event>)> = vec![
        // waiting: its latest event is the gate
        (
            owner_tenant.clone(),
            Some(OWNER),
            ExecutionStatus::Running,
            vec![
                (
                    1,
                    "WorkflowExecutionStarted",
                    "2026-10-13T05:58:00.000Z",
                    json!({}),
                ),
                (
                    2,
                    "WorkflowStateEntered",
                    "2026-10-13T05:59:00.000Z",
                    entered.clone(),
                ),
                (3, "HumanInputRequested", "2026-10-13T06:00:00.000Z", {
                    let mut g = gate("Approve the requirements?");
                    g["default_response"] = json!("no");
                    g
                }),
            ],
        ),
        // reposted: the gate posted again after a refused word
        (
            owner_tenant.clone(),
            Some(OWNER),
            ExecutionStatus::Running,
            vec![
                (
                    1,
                    "WorkflowExecutionStarted",
                    "2026-10-13T06:01:00.000Z",
                    json!({}),
                ),
                (
                    2,
                    "WorkflowStateEntered",
                    "2026-10-13T06:02:00.000Z",
                    entered.clone(),
                ),
                (
                    3,
                    "HumanInputRequested",
                    "2026-10-13T06:03:00.000Z",
                    gate("Approve?"),
                ),
                (
                    5,
                    "HumanInputRequested",
                    "2026-10-13T06:10:00.000Z",
                    gate(
                        "\"maybe\" is not an answer this gate takes; answer yes or no.\n\nApprove?",
                    ),
                ),
            ],
        ),
        // past: the run went on after its gate
        (
            owner_tenant.clone(),
            Some(OWNER),
            ExecutionStatus::Running,
            vec![
                (
                    1,
                    "WorkflowExecutionStarted",
                    "2026-10-13T05:00:00.000Z",
                    json!({}),
                ),
                (
                    2,
                    "HumanInputRequested",
                    "2026-10-13T05:01:00.000Z",
                    gate("Approve?"),
                ),
                (
                    3,
                    "WorkflowStateEntered",
                    "2026-10-13T05:02:00.000Z",
                    json!({ "state_name": "END" }),
                ),
            ],
        ),
        // ended: the record ended with the gate its last event
        (
            owner_tenant.clone(),
            Some(OWNER),
            ExecutionStatus::Failed,
            vec![
                (
                    1,
                    "WorkflowExecutionStarted",
                    "2026-10-13T04:00:00.000Z",
                    json!({}),
                ),
                (
                    2,
                    "HumanInputRequested",
                    "2026-10-13T04:01:00.000Z",
                    gate("Approve?"),
                ),
            ],
        ),
        // another tenant's waiting run
        (
            other_tenant.clone(),
            Some(OTHER),
            ExecutionStatus::Running,
            vec![(
                1,
                "HumanInputRequested",
                "2026-10-13T06:05:00.000Z",
                gate("Theirs?"),
            )],
        ),
        // a waiting run in a shared tenant, started by member B
        (
            team_tenant.clone(),
            Some(MEMBER_B),
            ExecutionStatus::Running,
            vec![(
                1,
                "HumanInputRequested",
                "2026-10-13T06:06:00.000Z",
                gate("B's?"),
            )],
        ),
        // a waiting run in the shared tenant that records no starter
        (
            team_tenant.clone(),
            None,
            ExecutionStatus::Running,
            vec![(
                1,
                "HumanInputRequested",
                "2026-10-13T06:07:00.000Z",
                gate("Nobody's?"),
            )],
        ),
        // answered yes after a refused word: the gate posted twice, then left
        // with the word, and the run went on to its next state
        (
            owner_tenant.clone(),
            Some(OWNER),
            ExecutionStatus::Running,
            vec![
                (
                    1,
                    "WorkflowExecutionStarted",
                    "2026-10-13T06:19:00.000Z",
                    json!({}),
                ),
                (
                    2,
                    "WorkflowStateEntered",
                    "2026-10-13T06:19:30.000Z",
                    entered.clone(),
                ),
                (
                    3,
                    "HumanInputRequested",
                    "2026-10-13T06:20:00.000Z",
                    gate("Approve the design?"),
                ),
                (
                    4,
                    "HumanInputRequested",
                    "2026-10-13T06:22:00.000Z",
                    gate(
                        "\"ok\" is not an answer this gate takes; answer yes or no.\n\nApprove the design?",
                    ),
                ),
                (
                    5,
                    "WorkflowStateExited",
                    "2026-10-13T06:25:00.000Z",
                    json!({
                        "state_name": "AWAIT_REQUIREMENTS_APPROVAL",
                        "output": { "response": "yes", "timeout": false },
                    }),
                ),
                (
                    6,
                    "WorkflowStateEntered",
                    "2026-10-13T06:25:01.000Z",
                    json!({ "state_name": "ARCHITECT" }),
                ),
            ],
        ),
        // answered no with feedback, and the run ended on the answer
        (
            owner_tenant.clone(),
            Some(OWNER),
            ExecutionStatus::Completed,
            vec![
                (
                    1,
                    "WorkflowExecutionStarted",
                    "2026-10-13T05:29:00.000Z",
                    json!({}),
                ),
                (
                    2,
                    "HumanInputRequested",
                    "2026-10-13T05:30:00.000Z",
                    gate("Ship it?"),
                ),
                (
                    3,
                    "WorkflowStateExited",
                    "2026-10-13T05:40:00.000Z",
                    json!({
                        "state_name": "AWAIT_REQUIREMENTS_APPROVAL",
                        "output": {
                            "response": "no",
                            "feedback": "Narrow the scope.",
                            "timeout": false,
                            "answered_by": OWNER,
                        },
                    }),
                ),
                (
                    4,
                    "WorkflowExecutionCompleted",
                    "2026-10-13T05:40:01.000Z",
                    json!({}),
                ),
            ],
        ),
        // nobody answered: the gate closed on its timeout and failed the run
        (
            owner_tenant.clone(),
            Some(OWNER),
            ExecutionStatus::Failed,
            vec![
                (
                    1,
                    "WorkflowExecutionStarted",
                    "2026-10-13T04:29:00.000Z",
                    json!({}),
                ),
                (
                    2,
                    "HumanInputRequested",
                    "2026-10-13T04:30:00.000Z",
                    gate("Anyone?"),
                ),
                (
                    3,
                    "WorkflowExecutionFailed",
                    "2026-10-13T05:30:00.000Z",
                    json!({ "error": "Human input timeout" }),
                ),
            ],
        ),
        // another tenant's answered gate
        (
            other_tenant.clone(),
            Some(OTHER),
            ExecutionStatus::Completed,
            vec![
                (
                    1,
                    "HumanInputRequested",
                    "2026-10-13T06:30:00.000Z",
                    gate("Theirs, answered?"),
                ),
                (
                    2,
                    "WorkflowStateExited",
                    "2026-10-13T06:31:00.000Z",
                    json!({
                        "state_name": "AWAIT_REQUIREMENTS_APPROVAL",
                        "output": { "response": "yes", "timeout": false },
                    }),
                ),
                (
                    3,
                    "WorkflowExecutionCompleted",
                    "2026-10-13T06:31:01.000Z",
                    json!({}),
                ),
            ],
        ),
    ];

    let mut ids = Vec::new();
    for (tenant, starter, status, events) in runs {
        let id = ExecutionId::new();
        let workflow = &forges[&tenant];
        let mut execution =
            WorkflowExecution::new(workflow, id, json!({}), "aegis-system-operator".to_string());
        execution.tenant_id = tenant.clone();
        execution.status = status;
        execution.initiating_user_sub = starter.map(str::to_string);
        executions
            .save_for_tenant(&tenant, &execution)
            .await
            .unwrap();
        for (sequence, event_type, at, extra) in events {
            executions
                .append_event(
                    id,
                    sequence,
                    event_type.to_string(),
                    persisted(id, workflow, sequence, event_type, at, extra),
                    None,
                )
                .await
                .unwrap();
        }
        ids.push(id);
    }

    let iam = identity_provider(&[
        ("owner", consumer(OWNER), READ),
        ("other", consumer(OTHER), READ),
        ("member-a", tenant_user(MEMBER_A, TEAM), READ),
        ("member-b", tenant_user(MEMBER_B, TEAM), READ),
        ("owner-no-scope", consumer(OWNER), "workflow:signal"),
        ("service", service_account(), READ),
    ]);
    let base = serve(
        workflow_gates_router(WorkflowGatesState {
            executions,
            workflows,
            approvals: None,
        }),
        Some(iam),
        None,
    )
    .await;
    World {
        base,
        waiting: ids[0],
        reposted: ids[1],
        past: ids[2],
        ended: ids[3],
        others: ids[4],
        member_b: ids[5],
        answered_yes: ids[7],
        answered_no: ids[8],
        timed_out: ids[9],
        others_answered: ids[10],
    }
}

async fn in_memory_world() -> World {
    world(
        Arc::new(TrailRepository {
            executions: InMemoryWorkflowExecutionRepository::new(),
            events: Mutex::new(HashMap::new()),
        }),
        Arc::new(InMemoryWorkflowRepository::new()),
    )
    .await
}

/// The caller's pending gates, by execution id.
async fn gates(world: &World, token: &str) -> Vec<Value> {
    listing(world, token, "status=pending").await
}

/// The caller's gates for a query string such as `status=answered`.
async fn listing(world: &World, token: &str, query: &str) -> Vec<Value> {
    let (status, answer) = send(
        &world.base,
        &Method::GET,
        &format!("/v1/workflow-gates?{query}"),
        &None,
        Some(token),
    )
    .await;
    assert_eq!(
        status, 200,
        "the gates ({query}) were not answered: {answer}"
    );
    let listed = answer["gates"].as_array().cloned().unwrap_or_default();
    assert_eq!(
        answer["count"],
        json!(listed.len()),
        "count is not the number of gates: {answer}"
    );
    listed
}

fn ids(listed: &[Value]) -> Vec<String> {
    listed
        .iter()
        .map(|gate| {
            gate["execution_id"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}

fn gate_of(listed: &[Value], id: ExecutionId) -> Option<&Value> {
    listed
        .iter()
        .find(|gate| gate["execution_id"] == json!(id.to_string()))
}

/// A waiting run is listed with its workflow, state, prompt, the words its
/// gate takes, its default and its deadline.
#[tokio::test]
async fn a_waiting_run_is_listed_with_its_prompt_words_and_deadline() {
    let world = in_memory_world().await;
    let listed = gates(&world, "owner").await;
    let gate = gate_of(&listed, world.waiting)
        .unwrap_or_else(|| panic!("the waiting run was not listed: {listed:?}"));
    assert_eq!(
        gate,
        &json!({
            "execution_id": world.waiting.to_string(),
            "workflow_name": "the-forge",
            "state_name": "AWAIT_REQUIREMENTS_APPROVAL",
            "prompt": "Approve the requirements?",
            "responses": ["yes", "no"],
            "default_response": "no",
            "expires_at": "2026-10-13T07:00:00+00:00",
            "sequence": 3,
            "requested_at": "2026-10-13T06:00:00+00:00",
        }),
        "the waiting run's gate is not as the worker posted it"
    );
}

/// A run whose latest event follows its gate is past it, and is not listed.
#[tokio::test]
async fn a_run_past_its_gate_is_not_listed() {
    let world = in_memory_world().await;
    let listed = gates(&world, "owner").await;
    assert!(
        gate_of(&listed, world.waiting).is_some(),
        "the waiting run was not listed: {listed:?}"
    );
    assert!(
        gate_of(&listed, world.past).is_none(),
        "a run past its gate was listed: {listed:?}"
    );
}

/// An ended run is not listed, though its last event is a gate.
#[tokio::test]
async fn an_ended_run_is_not_listed() {
    let world = in_memory_world().await;
    let listed = gates(&world, "owner").await;
    assert!(
        gate_of(&listed, world.waiting).is_some(),
        "the waiting run was not listed: {listed:?}"
    );
    assert!(
        gate_of(&listed, world.ended).is_none(),
        "an ended run was listed: {listed:?}"
    );
}

/// Another tenant's waiting run is not listed; its own person sees it.
#[tokio::test]
async fn another_tenants_run_is_not_listed() {
    let world = in_memory_world().await;
    let owners = gates(&world, "owner").await;
    assert!(
        gate_of(&owners, world.others).is_none(),
        "another tenant's run was listed: {owners:?}"
    );
    assert_eq!(
        ids(&gates(&world, "other").await),
        vec![world.others.to_string()],
        "the other person's own gate was not listed to them alone"
    );
}

/// A gate posted again after a refused word is listed once, with the
/// latest sequence and prompt.
#[tokio::test]
async fn a_reposted_gate_is_listed_once_with_its_latest_sequence() {
    let world = in_memory_world().await;
    let listed = gates(&world, "owner").await;
    let reposted: Vec<&Value> = listed
        .iter()
        .filter(|gate| gate["execution_id"] == json!(world.reposted.to_string()))
        .collect();
    assert_eq!(
        reposted.len(),
        1,
        "the reposted gate was not listed once: {listed:?}"
    );
    assert_eq!(reposted[0]["sequence"], json!(5));
    assert_eq!(
        reposted[0]["prompt"],
        json!("\"maybe\" is not an answer this gate takes; answer yes or no.\n\nApprove?")
    );
    assert_eq!(
        ids(&listed),
        vec![world.reposted.to_string(), world.waiting.to_string()],
        "the owner's gates are not exactly theirs, newest first"
    );
}

/// In a tenant several people share, a run is listed only to the person
/// who started it; a run that records no starter is listed to nobody.
#[tokio::test]
async fn a_run_another_person_started_in_the_tenant_is_not_listed() {
    let world = in_memory_world().await;
    assert_eq!(
        ids(&gates(&world, "member-a").await),
        Vec::<String>::new(),
        "member A was shown runs they did not start"
    );
    assert_eq!(
        ids(&gates(&world, "member-b").await),
        vec![world.member_b.to_string()],
        "member B was not shown their own run alone"
    );
}

/// The route needs `workflow:read` and a person, and a status it knows.
#[tokio::test]
async fn the_route_needs_workflow_read_a_person_and_a_known_status() {
    let world = in_memory_world().await;
    let mut answers = Vec::new();
    for (token, path) in [
        (Some("owner-no-scope"), "/v1/workflow-gates?status=pending"),
        (Some("service"), "/v1/workflow-gates?status=pending"),
        (None, "/v1/workflow-gates?status=pending"),
        (Some("owner"), "/v1/workflow-gates?status=closed"),
        (Some("owner"), "/v1/workflow-gates"),
    ] {
        let (status, _) = send(&world.base, &Method::GET, path, &None, token).await;
        answers.push((token, path, status));
    }
    assert_eq!(
        answers,
        vec![
            (
                Some("owner-no-scope"),
                "/v1/workflow-gates?status=pending",
                403
            ),
            (Some("service"), "/v1/workflow-gates?status=pending", 403),
            (None, "/v1/workflow-gates?status=pending", 401),
            (Some("owner"), "/v1/workflow-gates?status=closed", 400),
            (Some("owner"), "/v1/workflow-gates", 200),
        ]
    );
}

/// The answered gate of `world.answered_yes`, as the route lists it.
fn answered_yes_view(world: &World) -> Value {
    json!({
        "execution_id": world.answered_yes.to_string(),
        "workflow_name": "the-forge",
        "state_name": "AWAIT_REQUIREMENTS_APPROVAL",
        "prompt": "\"ok\" is not an answer this gate takes; answer yes or no.\n\nApprove the design?",
        "responses": ["yes", "no"],
        "response": "yes",
        "feedback": null,
        "answered_at": "2026-10-13T06:25:00+00:00",
        "answered_by": null,
        "sequence": 4,
        "requested_at": "2026-10-13T06:22:00+00:00",
        "outcome": "went_on",
    })
}

/// An answered gate is listed under `answered` with the word chosen, when,
/// the feedback, who answered when the gate's exit names them (`null`
/// otherwise), and whether the run went on or ended; newest first.
#[tokio::test]
async fn an_answered_gate_is_listed_with_its_word_and_time() {
    let world = in_memory_world().await;
    let listed = listing(&world, "owner", "status=answered").await;
    assert_eq!(
        gate_of(&listed, world.answered_yes),
        Some(&answered_yes_view(&world)),
        "the gate answered yes is not listed with its word and time: {listed:?}"
    );
    assert_eq!(
        gate_of(&listed, world.answered_no),
        Some(&json!({
            "execution_id": world.answered_no.to_string(),
            "workflow_name": "the-forge",
            "state_name": "AWAIT_REQUIREMENTS_APPROVAL",
            "prompt": "Ship it?",
            "responses": ["yes", "no"],
            "response": "no",
            "feedback": "Narrow the scope.",
            "answered_at": "2026-10-13T05:40:00+00:00",
            "answered_by": OWNER,
            "sequence": 2,
            "requested_at": "2026-10-13T05:30:00+00:00",
            "outcome": "ended",
        })),
        "the gate answered no is not listed with its word, feedback and end: {listed:?}"
    );
    assert_eq!(
        ids(&listed),
        vec![
            world.answered_yes.to_string(),
            world.answered_no.to_string(),
            world.timed_out.to_string(),
        ],
        "the owner's answered gates are not exactly theirs, newest first"
    );
}

/// A gate nobody answered before its timeout is listed under `answered`
/// with no word and the outcome `timed_out`.
#[tokio::test]
async fn a_gate_closed_by_its_timeout_is_listed_as_timed_out() {
    let world = in_memory_world().await;
    let listed = listing(&world, "owner", "status=answered").await;
    assert_eq!(
        gate_of(&listed, world.timed_out),
        Some(&json!({
            "execution_id": world.timed_out.to_string(),
            "workflow_name": "the-forge",
            "state_name": "AWAIT_REQUIREMENTS_APPROVAL",
            "prompt": "Anyone?",
            "responses": ["yes", "no"],
            "response": null,
            "feedback": null,
            "answered_at": "2026-10-13T05:30:00+00:00",
            "answered_by": null,
            "sequence": 2,
            "requested_at": "2026-10-13T04:30:00+00:00",
            "outcome": "timed_out",
        })),
        "the gate closed by its timeout is not listed as timed out: {listed:?}"
    );
}

/// A gate still waiting, or one whose run ended or went on without an
/// answer, is not listed under `answered`.
#[tokio::test]
async fn a_pending_gate_is_not_listed_as_answered() {
    let world = in_memory_world().await;
    let listed = listing(&world, "owner", "status=answered").await;
    for (run, what) in [
        (world.waiting, "a waiting gate"),
        (world.reposted, "a reposted waiting gate"),
        (world.past, "a run past its gate with no answer recorded"),
        (world.ended, "a run that ended at its gate unanswered"),
    ] {
        assert!(
            gate_of(&listed, run).is_none(),
            "{what} was listed as answered: {listed:?}"
        );
    }
}

/// Another tenant's answered gate is not listed; its own person sees it.
#[tokio::test]
async fn another_tenants_answered_gate_is_not_listed() {
    let world = in_memory_world().await;
    let owners = listing(&world, "owner", "status=answered").await;
    assert!(
        gate_of(&owners, world.others_answered).is_none(),
        "another tenant's answered gate was listed: {owners:?}"
    );
    assert_eq!(
        ids(&listing(&world, "other", "status=answered").await),
        vec![world.others_answered.to_string()],
        "the other person's own answered gate was not listed to them alone"
    );
    assert_eq!(
        ids(&listing(&world, "member-a", "status=answered").await),
        Vec::<String>::new(),
        "a member was shown answered gates of runs they did not start"
    );
}

/// `status=any` lists the pending and the answered gates together, newest
/// first by the gate's latest time (its answer, else its post); an answered
/// gate is the one that carries an `outcome`.
#[tokio::test]
async fn any_lists_pending_and_answered_gates() {
    let world = in_memory_world().await;
    let listed = listing(&world, "owner", "status=any").await;
    assert_eq!(
        ids(&listed),
        vec![
            world.answered_yes.to_string(),
            world.reposted.to_string(),
            world.waiting.to_string(),
            world.answered_no.to_string(),
            world.timed_out.to_string(),
        ],
        "status=any does not list the owner's pending and answered gates, newest first"
    );
    assert_eq!(
        gate_of(&listed, world.answered_yes),
        Some(&answered_yes_view(&world)),
        "status=any lists an answered gate unlike status=answered"
    );
    assert_eq!(
        gate_of(&listed, world.waiting),
        gate_of(&gates(&world, "owner").await, world.waiting),
        "status=any lists a pending gate unlike status=pending"
    );
}

/// The answer to a listing query, with its status.
async fn answer(base: &str, query: &str) -> (u16, Value) {
    send(
        base,
        &Method::GET,
        &format!("/v1/workflow-gates?{query}"),
        &None,
        Some("owner"),
    )
    .await
}

/// Follow `next` from `query` with `limit` to the last page: the gates of
/// every page, in order, and how many pages there were.
async fn every_page(base: &str, query: &str, limit: usize) -> (Vec<Value>, usize) {
    let mut gates = Vec::new();
    let mut pages = 0;
    let mut next: Option<String> = None;
    loop {
        let paged = match &next {
            Some(before) => format!("{query}&limit={limit}&before={before}"),
            None => format!("{query}&limit={limit}"),
        };
        let (status, body) = answer(base, &paged).await;
        assert_eq!(status, 200, "{paged}: {body}");
        pages += 1;
        let page = body["gates"].as_array().cloned().unwrap_or_default();
        assert!(page.len() <= limit, "{paged} answered {} gates", page.len());
        gates.extend(page);
        match body.get("next").and_then(Value::as_str) {
            Some(cursor) => next = Some(cursor.to_string()),
            None => break,
        }
        assert!(pages <= 100, "next never ended");
    }
    (gates, pages)
}

/// `limit` and `before` page every listing newest first by `requested_at`:
/// following `next` answers each gate once, in the whole listing's order,
/// and the last page carries no `next`.
#[tokio::test]
async fn limit_and_before_page_the_gates_by_their_latest_post() {
    let world = in_memory_world().await;
    let whole = listing(&world, "owner", "status=any").await;
    let (paged, pages) = every_page(&world.base, "status=any", 2).await;
    assert_eq!(pages, 3, "5 gates at 2 a page took {pages} pages");
    assert_eq!(
        ids(&paged),
        ids(&whole),
        "paging skipped, repeated or reordered a gate"
    );
    assert_eq!(
        ids(&every_page(&world.base, "status=answered", 1).await.0),
        vec![
            world.answered_yes.to_string(),
            world.answered_no.to_string(),
            world.timed_out.to_string(),
        ],
        "the answered gates are not paged newest first by their latest post"
    );

    let mut statuses = Vec::new();
    for query in [
        "status=answered&limit=0",
        "status=answered&limit=201",
        "status=answered&limit=200",
        "status=pending&limit=0",
        "status=any&before=yesterday",
        "status=any&before=1,not-a-run,3",
    ] {
        statuses.push((query, answer(&world.base, query).await.0));
    }
    assert_eq!(
        statuses,
        vec![
            ("status=answered&limit=0", 400),
            ("status=answered&limit=201", 400),
            ("status=answered&limit=200", 200),
            ("status=pending&limit=0", 400),
            ("status=any&before=yesterday", 400),
            ("status=any&before=1,not-a-run,3", 400),
        ]
    );
}

/// The owner's world with `runs` waiting runs, three posted in each second.
async fn crowded_world(runs: usize) -> String {
    let executions: Arc<dyn WorkflowExecutionRepository> = Arc::new(TrailRepository {
        executions: InMemoryWorkflowExecutionRepository::new(),
        events: Mutex::new(HashMap::new()),
    });
    let workflows: Arc<dyn WorkflowRepository> = Arc::new(InMemoryWorkflowRepository::new());
    let tenant = TenantId::for_consumer_user(OWNER).unwrap();
    let workflow = forge();
    workflows.save_for_tenant(&tenant, &workflow).await.unwrap();
    let start = chrono::DateTime::parse_from_rfc3339("2026-10-13T06:00:00Z").unwrap();
    for run in 0..runs {
        let id = ExecutionId::new();
        let mut execution = WorkflowExecution::new(
            &workflow,
            id,
            json!({}),
            "aegis-system-operator".to_string(),
        );
        execution.tenant_id = tenant.clone();
        execution.status = ExecutionStatus::Running;
        execution.initiating_user_sub = Some(OWNER.to_string());
        executions
            .save_for_tenant(&tenant, &execution)
            .await
            .unwrap();
        let at = (start + chrono::Duration::seconds((run / 3) as i64))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        executions
            .append_event(
                id,
                1,
                "HumanInputRequested".to_string(),
                persisted(
                    id,
                    &workflow,
                    1,
                    "HumanInputRequested",
                    &at,
                    json!({
                        "state_name": "AWAIT_REQUIREMENTS_APPROVAL",
                        "prompt": format!("Run {run}?"),
                        "responses": ["yes", "no"],
                    }),
                ),
                None,
            )
            .await
            .unwrap();
    }
    serve(
        workflow_gates_router(WorkflowGatesState {
            executions,
            workflows,
            approvals: None,
        }),
        Some(identity_provider(&[("owner", consumer(OWNER), READ)])),
        None,
    )
    .await
}

/// Without `limit` a listing is whole. Until 2026-12-13 `answered` and
/// `any` silently stopped at 50 gates when no `limit` was named, so a
/// person with more saw only their newest 50: 60 gates come back as 60.
/// Gates posted in one moment are ordered by run, and a page boundary
/// between them neither repeats nor skips one.
#[tokio::test]
async fn without_a_limit_every_gate_is_listed_not_the_newest_50() {
    let base = crowded_world(60).await;
    for query in ["status=pending", "status=any"] {
        let (status, body) = answer(&base, query).await;
        assert_eq!(status, 200, "{query}: {body}");
        assert_eq!(
            body["count"], 60,
            "{query} did not list all 60 gates: {}",
            body["count"]
        );
        assert!(
            body.get("next").is_none(),
            "{query} without a limit answered a next"
        );
    }
    let whole = listing_at(&base, "status=any").await;
    let keys: Vec<(String, String)> = whole
        .iter()
        .map(|gate| {
            (
                gate["requested_at"].as_str().unwrap().to_string(),
                gate["execution_id"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let mut ordered = keys.clone();
    ordered.sort_by(|a, b| b.cmp(a));
    assert_eq!(
        keys, ordered,
        "gates posted in one moment are not ordered by run"
    );
    let (paged, pages) = every_page(&base, "status=any", 7).await;
    assert_eq!(pages, 9, "60 gates at 7 a page took {pages} pages");
    assert_eq!(
        ids(&paged),
        ids(&whole),
        "paging skipped, repeated or reordered a gate"
    );
}

async fn listing_at(base: &str, query: &str) -> Vec<Value> {
    let (status, body) = answer(base, query).await;
    assert_eq!(status, 200, "{query}: {body}");
    body["gates"].as_array().cloned().unwrap_or_default()
}

/// The person whose runs carry a repository row the orchestrator stored
/// itself.
const REPOSITORY_OWNER: &str = "repository-owner-sub";

/// The first sequence number an orchestrator process gives the rows it
/// stores itself, written out so the test pins the value the store bounds
/// on.
const LOCAL_ROW_SEQUENCE: i64 = 1_000_000_000_000;

/// What the repository-row world holds, by run.
struct RepositoryRowWorld {
    base: String,
    waiting: ExecutionId,
    answered: ExecutionId,
}

/// A run's `repository_prepared` row as the persister stores it: the
/// orchestrator's own event, at a local sequence above every worker event.
fn repository_row(execution: ExecutionId) -> Value {
    use aegis_orchestrator_core::domain::agent::AgentId;
    use aegis_orchestrator_core::domain::events::ExecutionEvent;
    use aegis_orchestrator_core::domain::git_repo::TreeReset;
    serde_json::to_value(ExecutionEvent::RepositoryPrepared {
        execution_id: execution,
        agent_id: AgentId::new(),
        label: "aegis-examples".to_string(),
        branch: format!("aegis/{}", &execution.0.to_string()[..8]),
        started_from: "2c665dff0123456789abcdef0123456789abcdef".to_string(),
        created: true,
        tree_reset: TreeReset::Hard,
        removed: vec!["test/".to_string()],
        removed_count: None,
        tests: Some(Vec::new()),
        remote_used: None,
        prepared_at: chrono::Utc::now(),
    })
    .unwrap()
}

/// Two runs of one person, each with its repository row stored at the
/// first local sequence: one waits at its requirements gate, posted after
/// the row; the other's gate was answered after the row and the run went
/// on.
async fn repository_row_world(
    executions: Arc<dyn WorkflowExecutionRepository>,
    workflows: Arc<dyn WorkflowRepository>,
) -> RepositoryRowWorld {
    let tenant = TenantId::for_consumer_user(REPOSITORY_OWNER).unwrap();
    let workflow = forge();
    workflows.save_for_tenant(&tenant, &workflow).await.unwrap();
    let gate = json!({
        "state_name": "AWAIT_REQUIREMENTS_APPROVAL",
        "prompt": "Approve the requirements?",
        "responses": ["yes", "no"],
        "expires_at": "2026-10-15T12:13:46.000Z",
    });
    let entered = json!({ "state_name": "AWAIT_REQUIREMENTS_APPROVAL" });
    let waiting_events: Vec<(i64, &str, &str, Value)> = vec![
        (
            1,
            "WorkflowExecutionStarted",
            "2026-10-15T11:12:00.000Z",
            json!({}),
        ),
        (
            2,
            "WorkflowStateEntered",
            "2026-10-15T11:13:40.000Z",
            entered.clone(),
        ),
        (
            3,
            "HumanInputRequested",
            "2026-10-15T11:13:46.000Z",
            gate.clone(),
        ),
    ];
    let mut answered_events = waiting_events.clone();
    answered_events.extend([
        (
            4,
            "WorkflowStateExited",
            "2026-10-15T11:20:00.000Z",
            json!({
                "state_name": "AWAIT_REQUIREMENTS_APPROVAL",
                "output": {
                    "response": "yes",
                    "timeout": false,
                    "answered_by": REPOSITORY_OWNER,
                },
            }),
        ),
        (
            5,
            "WorkflowStateEntered",
            "2026-10-15T11:20:01.000Z",
            json!({ "state_name": "ARCHITECT" }),
        ),
    ]);

    let mut ids = Vec::new();
    for events in [waiting_events, answered_events] {
        let id = ExecutionId::new();
        let mut execution = WorkflowExecution::new(
            &workflow,
            id,
            json!({}),
            "aegis-system-operator".to_string(),
        );
        execution.tenant_id = tenant.clone();
        execution.status = ExecutionStatus::Running;
        execution.initiating_user_sub = Some(REPOSITORY_OWNER.to_string());
        executions
            .save_for_tenant(&tenant, &execution)
            .await
            .unwrap();
        // The repository row is stored before the gate is posted, as the
        // run prepares its repository first; its sequence is the
        // orchestrator's, above every worker event.
        executions
            .append_event(
                id,
                LOCAL_ROW_SEQUENCE,
                "repository_prepared".to_string(),
                repository_row(id),
                None,
            )
            .await
            .unwrap();
        for (sequence, event_type, at, extra) in events {
            executions
                .append_event(
                    id,
                    sequence,
                    event_type.to_string(),
                    persisted(id, &workflow, sequence, event_type, at, extra),
                    None,
                )
                .await
                .unwrap();
        }
        ids.push(id);
    }

    let iam = identity_provider(&[("repository-owner", consumer(REPOSITORY_OWNER), READ)]);
    let base = serve(
        workflow_gates_router(WorkflowGatesState {
            executions,
            workflows,
            approvals: None,
        }),
        Some(iam),
        None,
    )
    .await;
    RepositoryRowWorld {
        base,
        waiting: ids[0],
        answered: ids[1],
    }
}

async fn in_memory_repository_row_world() -> RepositoryRowWorld {
    repository_row_world(
        Arc::new(TrailRepository {
            executions: InMemoryWorkflowExecutionRepository::new(),
            events: Mutex::new(HashMap::new()),
        }),
        Arc::new(InMemoryWorkflowRepository::new()),
    )
    .await
}

/// The repository-row world's gates for a query string.
async fn repository_row_listing(world: &RepositoryRowWorld, query: &str) -> Vec<Value> {
    let (status, answer) = send(
        &world.base,
        &Method::GET,
        &format!("/v1/workflow-gates?{query}"),
        &None,
        Some("repository-owner"),
    )
    .await;
    assert_eq!(
        status, 200,
        "the gates ({query}) were not answered: {answer}"
    );
    answer["gates"].as_array().cloned().unwrap_or_default()
}

/// The waiting run's pending gate, as the route lists it.
fn repository_row_pending_view(world: &RepositoryRowWorld) -> Value {
    json!({
        "execution_id": world.waiting.to_string(),
        "workflow_name": "the-forge",
        "state_name": "AWAIT_REQUIREMENTS_APPROVAL",
        "prompt": "Approve the requirements?",
        "responses": ["yes", "no"],
        "default_response": null,
        "expires_at": "2026-10-15T12:13:46+00:00",
        "sequence": 3,
        "requested_at": "2026-10-15T11:13:46+00:00",
    })
}

/// The answered run's gate, as `status=answered` lists it.
fn repository_row_answered_view(world: &RepositoryRowWorld) -> Value {
    json!({
        "execution_id": world.answered.to_string(),
        "workflow_name": "the-forge",
        "state_name": "AWAIT_REQUIREMENTS_APPROVAL",
        "prompt": "Approve the requirements?",
        "responses": ["yes", "no"],
        "response": "yes",
        "feedback": null,
        "answered_at": "2026-10-15T11:20:00+00:00",
        "answered_by": REPOSITORY_OWNER,
        "sequence": 3,
        "requested_at": "2026-10-15T11:13:46+00:00",
        "outcome": "went_on",
    })
}

/// AEGIS ADR-141's Update of 2026-10-15 (anchor
/// `pending-gate-survives-local-events-2026-10-15`), clause 1: on run
/// `527d11df` the requirements gate was posted after the run's
/// `repository_prepared` row, stored at the first local sequence (10^12),
/// and the pending list answered `{"count":0}`. The gate is the worker's
/// latest event, and the row the orchestrator stored itself does not hide
/// it.
#[tokio::test]
async fn a_gate_posted_after_a_repository_row_is_listed_as_pending() {
    let world = in_memory_repository_row_world().await;
    let pending = repository_row_listing(&world, "status=pending").await;
    assert_eq!(
        pending,
        vec![repository_row_pending_view(&world)],
        "the gate posted after the run's repository row is not listed as pending"
    );
}

/// The same Update, clause 2: a gate answered after the run's repository
/// row is listed as answered, and not as pending.
#[tokio::test]
async fn a_gate_answered_after_a_repository_row_is_listed_as_answered_not_pending() {
    let world = in_memory_repository_row_world().await;
    let pending = repository_row_listing(&world, "status=pending").await;
    assert!(
        gate_of(&pending, world.answered).is_none(),
        "the gate answered after the run's repository row is listed as pending: {pending:?}"
    );
    let answered = repository_row_listing(&world, "status=answered").await;
    assert_eq!(
        answered,
        vec![repository_row_answered_view(&world)],
        "the gate answered after the run's repository row is not listed as answered"
    );
}

/// The same world on the real PostgreSQL repositories, every migration
/// applied: the Postgres query lists exactly what the default does. Runs
/// when `AEGIS_TEST_POSTGRES_URL` names a server; CI sets it, and there a
/// missing one fails the test.
#[tokio::test]
async fn the_postgres_repository_lists_the_same_gates() {
    let server_url = match std::env::var("AEGIS_TEST_POSTGRES_URL") {
        Ok(url) if !url.is_empty() => url,
        _ if std::env::var_os("CI").is_some() => {
            panic!("AEGIS_TEST_POSTGRES_URL is not set; in CI this test must reach PostgreSQL")
        }
        _ => {
            eprintln!("skipped: AEGIS_TEST_POSTGRES_URL is not set");
            return;
        }
    };
    let server = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&server_url)
        .await
        .expect("connect to the test PostgreSQL");
    let name = format!("aegis_gates_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&server)
        .await
        .expect("create the test database");
    let options = server_url
        .parse::<sqlx::postgres::PgConnectOptions>()
        .expect("the PostgreSQL URL parses")
        .database(&name);
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
        .expect("connect to the test database");
    crate::daemon::migrations::apply_migrations(&pool)
        .await
        .expect("apply the migrations");
    for tenant in [
        TenantId::for_consumer_user(OWNER).unwrap(),
        TenantId::for_consumer_user(OTHER).unwrap(),
        TenantId::from_realm_slug(TEAM).unwrap(),
        TenantId::for_consumer_user(REPOSITORY_OWNER).unwrap(),
        TenantId::for_consumer_user(CROWD_OWNER).unwrap(),
        TenantId::for_consumer_user(WORKLOAD_PERSON).unwrap(),
        TenantId::from_realm_slug(MANAGED_TEAM).unwrap(),
    ] {
        sqlx::query(
            "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
             VALUES ($1, $1, $1, $1) ON CONFLICT (slug) DO NOTHING",
        )
        .bind(tenant.as_str())
        .execute(&pool)
        .await
        .expect("insert the tenant");
    }

    let world = world(
        Arc::new(PostgresWorkflowExecutionRepository::new(pool.clone())),
        Arc::new(PostgresWorkflowRepository::new_with_pool(pool.clone())),
    )
    .await;
    let owners = gates(&world, "owner").await;
    let answered = listing(&world, "owner", "status=answered").await;
    let listed = (
        ids(&owners),
        gate_of(&owners, world.waiting).cloned(),
        ids(&gates(&world, "other").await),
        ids(&gates(&world, "member-a").await),
        ids(&gates(&world, "member-b").await),
    );
    let answered_listed = (
        ids(&answered),
        gate_of(&answered, world.answered_yes).cloned(),
        gate_of(&answered, world.answered_no).map(|gate| gate["answered_by"].clone()),
        ids(&listing(&world, "other", "status=answered").await),
        ids(&listing(&world, "owner", "status=any").await),
    );

    let rows = repository_row_world(
        Arc::new(PostgresWorkflowExecutionRepository::new(pool.clone())),
        Arc::new(PostgresWorkflowRepository::new_with_pool(pool.clone())),
    )
    .await;
    let repository_rows = (
        repository_row_listing(&rows, "status=pending").await,
        repository_row_listing(&rows, "status=answered").await,
    );

    let (crowd_base, crowd_gates) = crowd(
        Arc::new(PostgresWorkflowExecutionRepository::new(pool.clone())),
        Arc::new(PostgresWorkflowRepository::new_with_pool(pool.clone())),
    )
    .await;
    let crowd_listed = crowd_listings(&crowd_base, &crowd_gates).await;

    let workloads = workload_world(
        Arc::new(PostgresWorkflowExecutionRepository::new(pool.clone())),
        Arc::new(PostgresWorkflowRepository::new_with_pool(pool.clone())),
    )
    .await;
    let workloads_listed = workload_listings(&workloads).await;

    pool.close().await;
    sqlx::query(&format!("DROP DATABASE {name} WITH (FORCE)"))
        .execute(&server)
        .await
        .expect("drop the test database");

    assert_eq!(
        listed,
        (
            vec![world.reposted.to_string(), world.waiting.to_string()],
            Some(json!({
                "execution_id": world.waiting.to_string(),
                "workflow_name": "the-forge",
                "state_name": "AWAIT_REQUIREMENTS_APPROVAL",
                "prompt": "Approve the requirements?",
                "responses": ["yes", "no"],
                "default_response": "no",
                "expires_at": "2026-10-13T07:00:00+00:00",
                "sequence": 3,
                "requested_at": "2026-10-13T06:00:00+00:00",
            })),
            vec![world.others.to_string()],
            Vec::<String>::new(),
            vec![world.member_b.to_string()],
        ),
        "the Postgres repository's gates differ from the trail's"
    );
    assert_eq!(
        answered_listed,
        (
            vec![
                world.answered_yes.to_string(),
                world.answered_no.to_string(),
                world.timed_out.to_string(),
            ],
            Some(answered_yes_view(&world)),
            Some(json!(OWNER)),
            vec![world.others_answered.to_string()],
            vec![
                world.answered_yes.to_string(),
                world.reposted.to_string(),
                world.waiting.to_string(),
                world.answered_no.to_string(),
                world.timed_out.to_string(),
            ],
        ),
        "the Postgres repository's answered gates differ from the trail's"
    );
    assert_eq!(
        workloads_listed,
        expected_workload_listings(&workloads),
        "the Postgres repository lists the gates of workloads' runs wrongly"
    );
    assert_eq!(
        repository_rows,
        (
            vec![repository_row_pending_view(&rows)],
            vec![repository_row_answered_view(&rows)],
        ),
        "the Postgres repository lets a run's repository row hide or reopen its gate"
    );
    let (memory_base, memory_gates) = crowd(
        Arc::new(TrailRepository {
            executions: InMemoryWorkflowExecutionRepository::new(),
            events: Mutex::new(HashMap::new()),
        }),
        Arc::new(InMemoryWorkflowRepository::new()),
    )
    .await;
    assert_eq!(
        crowd_listed,
        crowd_listings(&memory_base, &memory_gates).await,
        "the Postgres repository pages the sixty gated runs unlike the trail"
    );
}

/// The person whose own workspace holds runs a workload started.
const WORKLOAD_PERSON: &str = "workload-person-sub";
/// A team with runs a workload started, its manager and another member.
const MANAGED_TEAM: &str = "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d";
const MANAGER: &str = "manager-sub";
const TEAM_MEMBER: &str = "team-member-sub";

struct OneManager;

#[async_trait::async_trait]
impl aegis_orchestrator_core::application::workload_identity_service::TeamManagers for OneManager {
    async fn manages(&self, _: &TenantId, user_sub: &str) -> anyhow::Result<bool> {
        Ok(user_sub == MANAGER)
    }
}

/// The approval service, whose approvers are a personal workspace's person
/// and [`MANAGER`].
fn approvals() -> Arc<super::ToolApprovalService> {
    use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
    use aegis_orchestrator_core::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;
    Arc::new(
        super::ToolApprovalService::new(
            Arc::new(InMemoryToolApprovalRepository::new()),
            Arc::new(EventBus::new(16)),
        )
        .with_workload_approvers(Arc::new(
            aegis_orchestrator_core::application::workload_identity_service::RegistryApprovers {
                managers: Arc::new(OneManager),
            },
        )),
    )
}

fn a_workload() -> aegis_orchestrator_core::domain::workload_identity_exchange::WorkloadInitiator {
    aegis_orchestrator_core::domain::workload_identity_exchange::WorkloadInitiator {
        binding: aegis_orchestrator_core::domain::workload_identity_exchange::MachineTokenBinding {
            id: uuid::Uuid::from_u128(7),
            revision: 2,
        },
        issuer: uuid::Uuid::from_u128(8),
        src: json!({ "repository": "acme/app", "sha": "0123abcd" }),
    }
}

/// Runs a workload started, by where they are, and one a member started.
struct WorkloadWorld {
    base: String,
    personal_waiting: ExecutionId,
    personal_answered: ExecutionId,
    team_waiting: ExecutionId,
    team_answered: ExecutionId,
    members_own: ExecutionId,
}

async fn workload_world(
    executions: Arc<dyn WorkflowExecutionRepository>,
    workflows: Arc<dyn WorkflowRepository>,
) -> WorkloadWorld {
    let personal = TenantId::for_consumer_user(WORKLOAD_PERSON).unwrap();
    let team = TenantId::from_realm_slug(MANAGED_TEAM).unwrap();
    let mut forges = HashMap::new();
    for tenant in [&personal, &team] {
        let workflow = forge();
        workflows.save_for_tenant(tenant, &workflow).await.unwrap();
        forges.insert(tenant.clone(), workflow);
    }
    let workload = a_workload();
    let mut ids = Vec::new();
    for (tenant, by_workload, answered) in [
        (&personal, true, false),
        (&personal, true, true),
        (&team, true, false),
        (&team, true, true),
        (&team, false, false),
    ] {
        let id = ExecutionId::new();
        let workflow = &forges[tenant];
        let mut execution =
            WorkflowExecution::new(workflow, id, json!({}), "aegis-system-operator".to_string());
        execution.tenant_id = tenant.clone();
        execution.status = ExecutionStatus::Running;
        if by_workload {
            execution.initiating_user_sub = Some(workload.subject(tenant));
            execution.workload_initiator = Some(workload.clone());
        } else {
            execution.initiating_user_sub = Some(TEAM_MEMBER.to_string());
        }
        executions
            .save_for_tenant(tenant, &execution)
            .await
            .unwrap();
        let mut events = vec![(
            "HumanInputRequested",
            json!({
                "state_name": "AWAIT_REQUIREMENTS_APPROVAL",
                "prompt": "Release it?",
                "responses": ["yes", "no"],
            }),
        )];
        if answered {
            events.push((
                "WorkflowStateExited",
                json!({
                    "state_name": "AWAIT_REQUIREMENTS_APPROVAL",
                    "output": { "response": "yes", "timeout": false },
                }),
            ));
            events.push(("WorkflowStateEntered", json!({ "state_name": "END" })));
        }
        for (index, (event_type, extra)) in events.into_iter().enumerate() {
            let sequence = index as i64 + 1;
            executions
                .append_event(
                    id,
                    sequence,
                    event_type.to_string(),
                    persisted(
                        id,
                        workflow,
                        sequence,
                        event_type,
                        "2026-12-31T06:00:00.000Z",
                        extra,
                    ),
                    None,
                )
                .await
                .unwrap();
        }
        ids.push(id);
    }
    // A team's requests are let in once its status is read, so the team is in
    // the store the middleware reads.
    let mut managed =
        Team::provision("Managed".into(), MANAGER.into(), TenantTier::Business).expect("a team");
    managed.tenant_id = team.clone();
    let base = serve_with_teams(
        workflow_gates_router(WorkflowGatesState {
            executions,
            workflows,
            approvals: Some(approvals()),
        }),
        Some(identity_provider(&[
            ("person", consumer(WORKLOAD_PERSON), READ),
            ("stranger", consumer("stranger-sub"), READ),
            ("manager", tenant_user(MANAGER, MANAGED_TEAM), READ),
            ("member", tenant_user(TEAM_MEMBER, MANAGED_TEAM), READ),
        ])),
        None,
        Some(Arc::new(Teams(vec![managed]))),
    )
    .await;
    WorkloadWorld {
        base,
        personal_waiting: ids[0],
        personal_answered: ids[1],
        team_waiting: ids[2],
        team_answered: ids[3],
        members_own: ids[4],
    }
}

async fn workload_gates(world: &WorkloadWorld, who: &str, status: &str) -> Vec<Value> {
    let path = format!("/v1/workflow-gates?status={status}");
    let (code, body) = send(&world.base, &Method::GET, &path, &None, Some(who)).await;
    assert_eq!(code, 200, "{who}, {status}: {body}");
    body["gates"].as_array().cloned().unwrap_or_default()
}

/// Who is listed which runs: the caller, the pending and the answered.
type Listed = Vec<(&'static str, Vec<String>, Vec<String>)>;

async fn workload_listings(world: &WorkloadWorld) -> Listed {
    let mut listed = Vec::new();
    for who in ["person", "stranger", "manager", "member"] {
        listed.push((
            who,
            ids(&workload_gates(world, who, "pending").await),
            ids(&workload_gates(world, who, "answered").await),
        ));
    }
    listed
}

fn expected_workload_listings(world: &WorkloadWorld) -> Listed {
    vec![
        (
            "person",
            vec![world.personal_waiting.to_string()],
            vec![world.personal_answered.to_string()],
        ),
        ("stranger", vec![], vec![]),
        (
            "manager",
            vec![world.team_waiting.to_string()],
            vec![world.team_answered.to_string()],
        ),
        ("member", vec![world.members_own.to_string()], vec![]),
    ]
}

/// The gates of a run a workload started are listed to the workspace's
/// approvers, pending and answered: a personal workspace's person, a team's
/// managers. Another member is not listed them, and a manager is not listed
/// the gates of a run a member started.
#[tokio::test]
async fn the_gates_of_a_workloads_run_are_listed_to_the_workspaces_approvers() {
    let world = workload_world(
        Arc::new(TrailRepository {
            executions: InMemoryWorkflowExecutionRepository::new(),
            events: Mutex::new(HashMap::new()),
        }),
        Arc::new(InMemoryWorkflowRepository::new()),
    )
    .await;
    assert_eq!(
        workload_listings(&world).await,
        expected_workload_listings(&world)
    );
    // Each says which workload started its run.
    for status in ["pending", "answered"] {
        let listed = workload_gates(&world, "manager", status).await;
        assert_eq!(listed[0]["workload"]["sha"], "0123abcd", "{listed:?}");
    }
}

/// The answer route takes the answer of the same people, and of nobody else.
#[tokio::test]
async fn a_workloads_run_takes_the_answer_of_the_workspaces_approvers() {
    use crate::daemon::handlers::test_support::operator;
    use crate::daemon::handlers::workflow_executions::run_takes_answer;
    use aegis_orchestrator_core::domain::iam::AegisRole;

    let approvals = approvals();
    let personal = TenantId::for_consumer_user(WORKLOAD_PERSON).unwrap();
    let team = TenantId::from_realm_slug(MANAGED_TEAM).unwrap();
    let run_in = |tenant: &TenantId, workload: bool| {
        let mut run = WorkflowExecution::new(
            &forge(),
            ExecutionId::new(),
            json!({}),
            "aegis-system-operator".to_string(),
        );
        run.tenant_id = tenant.clone();
        run.initiating_user_sub = Some(TEAM_MEMBER.to_string());
        if workload {
            run.initiating_user_sub = Some(a_workload().subject(tenant));
            run.workload_initiator = Some(a_workload());
        }
        run
    };
    let person = consumer(WORKLOAD_PERSON);
    let stranger = consumer("stranger-sub");
    let manager = consumer(MANAGER);
    let member = consumer(TEAM_MEMBER);
    let itself = a_workload().identity(&a_workload().subject(&team), &team);
    let service = service_account();
    let admin = operator(AegisRole::Operator);
    let reader = operator(AegisRole::Readonly);
    for (who, tenant, by_workload, caller, taken) in [
        ("the person", &personal, true, &person, true),
        ("a stranger", &personal, true, &stranger, false),
        ("a manager", &team, true, &manager, true),
        ("a member", &team, true, &member, false),
        ("the workload", &team, true, &itself, false),
        ("a service", &team, true, &service, false),
        ("an operator", &team, true, &admin, true),
        ("a reader", &team, true, &reader, false),
        ("a member's manager", &team, false, &manager, false),
        ("its starter", &team, false, &member, true),
    ] {
        let run = run_in(tenant, by_workload);
        assert_eq!(
            run_takes_answer(tenant, &run, Some(caller), Some(&approvals)).await,
            taken,
            "{who}"
        );
    }
    // Nobody is an approver where no approval store says who is.
    let run = run_in(&personal, true);
    assert!(!run_takes_answer(&personal, &run, Some(&person), None).await);
    assert!(!run_takes_answer(&personal, &run, None, Some(&approvals)).await);
}

/// The gate listing answers an authenticated caller a `Server-Timing` of the
/// fixed stage labels with their durations, and an unauthenticated one none.
#[tokio::test]
async fn the_listing_answers_its_stages_in_server_timing_to_an_authenticated_caller() {
    let world = in_memory_world().await;
    let (status, headers, body) = send_with_headers(
        &world.base,
        &Method::GET,
        "/v1/workflow-gates?status=pending",
        &None,
        Some("owner"),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let timing = headers
        .get("server-timing")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    for stage in [
        "auth;dur=",
        "tier;dur=",
        "tenant;dur=",
        "query;dur=",
        "total;dur=",
    ] {
        assert!(timing.contains(stage), "no {stage} in {timing:?}");
    }
    assert!(
        !timing.contains("decrypt"),
        "the gates decrypt nothing: {timing:?}"
    );

    let (status, headers, _) = send_with_headers(
        &world.base,
        &Method::GET,
        "/v1/workflow-gates?status=pending",
        &None,
        None,
    )
    .await;
    assert_eq!(status, 401);
    assert!(
        headers.get("server-timing").is_none(),
        "an unauthenticated caller got timings"
    );
}

/// The person whose sixty gated runs crowd a page.
const CROWD_OWNER: &str = "crowd-owner-sub";

/// The `run`th run of the crowd: the same id in every world.
fn crowd_run(run: usize) -> ExecutionId {
    ExecutionId(uuid::Uuid::from_u128(
        0x6a7e_0000_0000_4000_8000_0000_0000_0000 + run as u128,
    ))
}

/// Sixty runs of [`CROWD_OWNER`], each gated at `06:00 + run / 3` seconds,
/// so three share each moment: a third wait at the gate, a third were
/// answered and ended, a third were answered and went on. Every fourth also
/// passed an earlier gate, answered an hour before its last, so a run's
/// gates are not all next to one another in the listing. Each run's input
/// and its end carry a bulky body the listing never reads. Answers the
/// served route and every gate as `(execution_id, sequence)`, newest
/// first.
async fn crowd(
    executions: Arc<dyn WorkflowExecutionRepository>,
    workflows: Arc<dyn WorkflowRepository>,
) -> (String, Vec<(String, i64)>) {
    let tenant = TenantId::for_consumer_user(CROWD_OWNER).unwrap();
    let workflow = forge();
    workflows.save_for_tenant(&tenant, &workflow).await.unwrap();
    let start = chrono::DateTime::parse_from_rfc3339("2026-10-13T06:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let at = |time: chrono::DateTime<chrono::Utc>| {
        time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    };
    let bulk = "b".repeat(20_000);
    let gate = |prompt: String| {
        json!({
            "state_name": "AWAIT_REQUIREMENTS_APPROVAL",
            "prompt": prompt,
            "responses": ["yes", "no"],
        })
    };
    let exited = json!({
        "state_name": "AWAIT_REQUIREMENTS_APPROVAL",
        "output": { "response": "yes", "timeout": false, "transcript": bulk.clone() },
    });
    let mut gates: Vec<(chrono::DateTime<chrono::Utc>, String, i64)> = Vec::new();
    for run in 0..60 {
        let id = crowd_run(run);
        let mut execution = WorkflowExecution::new(
            &workflow,
            id,
            json!({ "brief": bulk.clone() }),
            "aegis-system-operator".to_string(),
        );
        execution.tenant_id = tenant.clone();
        execution.initiating_user_sub = Some(CROWD_OWNER.to_string());
        execution.status = match run % 3 {
            1 => ExecutionStatus::Completed,
            _ => ExecutionStatus::Running,
        };
        executions
            .save_for_tenant(&tenant, &execution)
            .await
            .unwrap();
        let last = start + chrono::Duration::seconds((run / 3) as i64);
        let mut events: Vec<(&str, chrono::DateTime<chrono::Utc>, Value)> = vec![(
            "WorkflowExecutionStarted",
            last - chrono::Duration::hours(2),
            json!({}),
        )];
        if run % 4 == 0 {
            let early = last - chrono::Duration::hours(1);
            events.push((
                "HumanInputRequested",
                early,
                gate(format!("Run {run}, first?")),
            ));
            events.push(("WorkflowStateExited", early, exited.clone()));
            events.push((
                "WorkflowStateEntered",
                early,
                json!({ "state_name": "ARCHITECT" }),
            ));
        }
        events.push(("HumanInputRequested", last, gate(format!("Run {run}?"))));
        match run % 3 {
            1 => {
                events.push(("WorkflowStateExited", last, exited.clone()));
                events.push((
                    "WorkflowExecutionCompleted",
                    last,
                    json!({ "final_output": { "text": bulk.clone() } }),
                ));
            }
            2 => {
                events.push(("WorkflowStateExited", last, exited.clone()));
                events.push((
                    "WorkflowStateEntered",
                    last,
                    json!({ "state_name": "ARCHITECT" }),
                ));
            }
            _ => {}
        }
        for (index, (event_type, time, extra)) in events.into_iter().enumerate() {
            let sequence = index as i64 + 1;
            if event_type == "HumanInputRequested" {
                gates.push((time, id.to_string(), sequence));
            }
            executions
                .append_event(
                    id,
                    sequence,
                    event_type.to_string(),
                    persisted(id, &workflow, sequence, event_type, &at(time), extra),
                    None,
                )
                .await
                .unwrap();
        }
    }
    gates.sort_by(|a, b| b.cmp(a));
    let base = serve(
        workflow_gates_router(WorkflowGatesState {
            executions,
            workflows,
            approvals: None,
        }),
        Some(identity_provider(&[("crowd", consumer(CROWD_OWNER), READ)])),
        None,
    )
    .await;
    (
        base,
        gates
            .into_iter()
            .map(|(_, id, sequence)| (id, sequence))
            .collect(),
    )
}

/// A listing of the crowd, as its status and body.
async fn crowd_answer(base: &str, query: &str) -> (u16, Value) {
    send(
        base,
        &Method::GET,
        &format!("/v1/workflow-gates?{query}"),
        &None,
        Some("crowd"),
    )
    .await
}

/// The gates of a listing as `(execution_id, sequence)`.
fn gate_keys(listed: &[Value]) -> Vec<(String, i64)> {
    listed
        .iter()
        .map(|gate| {
            (
                gate["execution_id"].as_str().unwrap().to_string(),
                gate["sequence"].as_i64().unwrap(),
            )
        })
        .collect()
}

/// Every listing of the crowd that the paging reads, by query: the whole
/// listing of each status, its first page of 50 with the page's `next`,
/// and every page of 50, then of 7, followed to the end.
async fn crowd_listings(base: &str, gates: &[(String, i64)]) -> Vec<(String, Value)> {
    let mut listings = Vec::new();
    for status in ["any", "answered", "pending"] {
        let (code, whole) = crowd_answer(base, &format!("status={status}")).await;
        assert_eq!(code, 200, "status={status}: {whole}");
        let whole_gates = whole["gates"].as_array().cloned().unwrap_or_default();
        if status == "any" {
            assert_eq!(
                gate_keys(&whole_gates),
                gates,
                "the crowd's gates are not every gate, newest first"
            );
        }

        let first = format!("status={status}&limit=50");
        let (code, page) = crowd_answer(base, &first).await;
        assert_eq!(code, 200, "{first}: {page}");
        let page_gates = page["gates"].as_array().cloned().unwrap_or_default();
        let expected = whole_gates.len().min(50);
        assert_eq!(
            page_gates,
            whole_gates[..expected].to_vec(),
            "{first} is not the newest 50 of the whole listing"
        );
        assert_eq!(
            page.get("next").is_some(),
            whole_gates.len() > 50,
            "{first} answered next wrongly: {:?}",
            page.get("next")
        );

        let mut paged = Vec::new();
        let mut next: Option<String> = None;
        loop {
            let query = match &next {
                Some(before) => format!("status={status}&limit=50&before={before}"),
                None => first.clone(),
            };
            let (code, body) = crowd_answer(base, &query).await;
            assert_eq!(code, 200, "{query}: {body}");
            paged.extend(body["gates"].as_array().cloned().unwrap_or_default());
            listings.push((query, body.clone()));
            match body.get("next").and_then(Value::as_str) {
                Some(cursor) => next = Some(cursor.to_string()),
                None => break,
            }
            assert!(
                paged.len() <= whole_gates.len(),
                "{status}: next never ended"
            );
        }
        assert_eq!(
            paged, whole_gates,
            "status={status}: paging by 50 skipped, repeated or reordered a gate"
        );

        // Pages of 7: a page boundary falls between gates of one moment and
        // between a run's two gates, and most pages read past their first
        // runs.
        let mut paged = Vec::new();
        let mut next: Option<String> = None;
        loop {
            let query = match &next {
                Some(before) => format!("status={status}&limit=7&before={before}"),
                None => format!("status={status}&limit=7"),
            };
            let (code, body) = crowd_answer(base, &query).await;
            assert_eq!(code, 200, "{query}: {body}");
            paged.extend(body["gates"].as_array().cloned().unwrap_or_default());
            listings.push((query, body.clone()));
            match body.get("next").and_then(Value::as_str) {
                Some(cursor) => next = Some(cursor.to_string()),
                None => break,
            }
            assert!(
                paged.len() <= whole_gates.len(),
                "{status}: next never ended"
            );
        }
        assert_eq!(
            paged, whole_gates,
            "status={status}: paging by 7 skipped, repeated or reordered a gate"
        );
        listings.push((format!("status={status}"), whole));
    }
    listings
}

/// Sixty gated runs and fifteen earlier gates, paged by 50: the first page
/// is the newest 50 of the whole listing, newest first, and following
/// `next` lists the rest once each, for every status. The pages read only
/// the runs they need (AEGIS ADR-126, Status tracking of 2026-12-13) and
/// list exactly what the whole listing does.
#[tokio::test]
async fn sixty_gated_runs_page_as_their_newest_50_then_the_rest() {
    let (base, gates) = crowd(
        Arc::new(TrailRepository {
            executions: InMemoryWorkflowExecutionRepository::new(),
            events: Mutex::new(HashMap::new()),
        }),
        Arc::new(InMemoryWorkflowRepository::new()),
    )
    .await;
    assert_eq!(gates.len(), 75);
    let listings = crowd_listings(&base, &gates).await;
    let any = &listings
        .iter()
        .find(|(query, _)| query == "status=any")
        .unwrap()
        .1;
    assert_eq!(any["count"], 75);
}

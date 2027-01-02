// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a list of runs reads from a real PostgreSQL, with the migrations
//! this binary ships.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.
//!
//! They cover: a list's rows hold what the list shows, of the tenant asked
//! for alone; runs that started at one instant are each on one page; an
//! execution's input and iterations are not read for a list; the pages of a
//! person's own executions hold nobody else's; the pages of the active runs
//! hold none that has ended; a row says where its run came from.

use aegis_orchestrator::daemon::migrations::apply_migrations;
use aegis_orchestrator_core::application::run_steps::origin_view;
use aegis_orchestrator_core::domain::agent::AgentId;
use aegis_orchestrator_core::domain::execution::{
    Execution, ExecutionId, ExecutionInput, ExecutionStatus,
};
use aegis_orchestrator_core::domain::iam::IdentityKind;
use aegis_orchestrator_core::domain::repository::{
    ExecutionRepository, ExecutionsOf, WorkflowExecutionRepository, WorkflowRepository,
    WorkflowRunsOf, LISTED_INTENT_CHARS,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{
    Blackboard, StateName, WorkflowExecution, WorkflowId,
};
use aegis_orchestrator_core::domain::workload_identity_exchange::{
    machine_subject, MachineTokenBinding, WorkloadInitiator,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_execution::PostgresExecutionRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow::PostgresWorkflowRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow_execution::PostgresWorkflowExecutionRepository;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use std::collections::HashMap;
use uuid::Uuid;

fn postgres_url() -> Option<String> {
    match std::env::var("AEGIS_TEST_POSTGRES_URL") {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var_os("CI").is_some() => {
            panic!("AEGIS_TEST_POSTGRES_URL is not set; in CI these tests must reach PostgreSQL")
        }
        _ => {
            eprintln!("skipped: AEGIS_TEST_POSTGRES_URL is not set");
            None
        }
    }
}

struct Db {
    server: PgPool,
    name: String,
    pool: PgPool,
}

impl Db {
    async fn new() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_runlists_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let options: PgConnectOptions = url.parse::<PgConnectOptions>().unwrap().database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .expect("connect to the test database");
        apply_migrations(&pool).await.expect("migrations apply");
        Some(Self { server, name, pool })
    }

    async fn drop(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }
}

async fn insert_tenant(pool: &PgPool, slug: &str) -> TenantId {
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, $1, 'zaru-consumer', $1) ON CONFLICT DO NOTHING",
    )
    .bind(slug)
    .execute(pool)
    .await
    .expect("insert the tenant");
    TenantId::new(slug).unwrap()
}

async fn insert_agent(pool: &PgPool, tenant: &TenantId) -> AgentId {
    let id = AgentId::new();
    sqlx::query(
        "INSERT INTO agents (id, tenant_id, name, manifest_yaml, manifest_json, runtime, security_policy) \
         VALUES ($1, $2, $3, '', '{}'::jsonb, 'python:3.11', '{}'::jsonb)",
    )
    .bind(id.0)
    .bind(tenant.as_str())
    .bind(format!("listed-agent-{}", &id.0.simple().to_string()[..8]))
    .execute(pool)
    .await
    .expect("insert an agent");
    id
}

async fn insert_workflow(pool: &PgPool, tenant: &TenantId, name: &str) -> WorkflowId {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO workflows (id, tenant_id, name, version, yaml_source, domain_json, temporal_def_json) \
         VALUES ($1, $2, $3, '1.0.0', 'x', '{}', '{}')",
    )
    .bind(id)
    .bind(tenant.as_str())
    .bind(name)
    .execute(pool)
    .await
    .expect("insert a workflow");
    WorkflowId(id)
}

fn at(second: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp(1_760_000_000 + second, 0).expect("an instant")
}

/// An execution of `agent` in `tenant` that has begun its first iteration.
fn execution(tenant: &TenantId, agent: AgentId, second: i64, intent: &str) -> Execution {
    let input = ExecutionInput {
        intent: Some(intent.to_string()),
        input: serde_json::json!({"rows": [1, 2, 3]}),
        workspace_volume_id: None,
        workspace_volume_mount_path: None,
        workspace_remote_path: None,
        workflow_execution_id: None,
        attachments: Vec::new(),
    };
    let mut execution = Execution::new(agent, input, 3, "aegis-system-operator".to_string());
    execution.tenant_id = tenant.clone();
    execution.start();
    execution
        .start_iteration("the first try".to_string())
        .expect("start an iteration");
    execution.started_at = at(second);
    execution
}

#[tokio::test]
async fn a_list_of_executions_holds_what_it_shows_and_reads_nothing_else() {
    let Some(db) = Db::new().await else { return };
    let repo = PostgresExecutionRepository::new(db.pool.clone());
    let mine = insert_tenant(&db.pool, "listed-mine").await;
    let theirs = insert_tenant(&db.pool, "listed-theirs").await;
    let (agent, second_agent) = (
        insert_agent(&db.pool, &mine).await,
        insert_agent(&db.pool, &mine).await,
    );
    let their_agent = insert_agent(&db.pool, &theirs).await;

    let long = "x".repeat(LISTED_INTENT_CHARS + 500);
    let newest = execution(&mine, agent, 9, &long);
    repo.save_for_tenant(&mine, &newest).await.unwrap();
    // Three that started at one instant.
    let mut same: Vec<Uuid> = Vec::new();
    for _ in 0..3 {
        let run = execution(&mine, second_agent, 5, "work");
        repo.save_for_tenant(&mine, &run).await.unwrap();
        same.push(run.id.0);
    }
    same.sort();
    same.reverse();
    let foreign = execution(&theirs, their_agent, 7, "theirs");
    repo.save_for_tenant(&theirs, &foreign).await.unwrap();

    // An input and iterations that no execution can be read from: a list
    // that read them whole would fail.
    sqlx::query("UPDATE executions SET iterations = '7'::jsonb, input = input - 'input'")
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(repo.find_by_id_for_tenant(&mine, newest.id).await.is_err());

    let of_mine = ExecutionsOf::Tenant(mine.clone());
    let rows = repo.list_rows(&of_mine, true, 10, 0).await.unwrap();
    let mut expected = vec![newest.id.0];
    expected.extend(&same);
    let ids: Vec<Uuid> = rows.iter().map(|row| row.id.0).collect();
    assert_eq!(ids, expected, "newest first, one instant by id");
    let first = &rows[0];
    assert_eq!(first.agent_id, agent);
    assert_eq!(first.tenant_id, mine);
    assert!(matches!(first.status, ExecutionStatus::Running));
    assert_eq!(first.started_at, at(9));
    assert_eq!(first.ended_at, None);
    assert_eq!(first.iteration_count, 1);
    assert_eq!(
        first.intent_start.as_deref(),
        Some(&long[..LISTED_INTENT_CHARS])
    );

    // Every run is on one page and no more.
    let mut paged = Vec::new();
    for offset in 0..5 {
        for row in repo.list_rows(&of_mine, false, 1, offset).await.unwrap() {
            assert_eq!(row.intent_start, None, "no intent was asked for");
            paged.push(row.id.0);
        }
    }
    assert_eq!(paged, expected);

    let of_agent = ExecutionsOf::Agent(mine.clone(), second_agent);
    let ids: Vec<Uuid> = repo
        .list_rows(&of_agent, false, 10, 0)
        .await
        .unwrap()
        .iter()
        .map(|row| row.id.0)
        .collect();
    assert_eq!(ids, same);
    let not_mine = ExecutionsOf::Agent(mine.clone(), their_agent);
    assert!(repo
        .list_rows(&not_mine, false, 10, 0)
        .await
        .unwrap()
        .is_empty());
    let every = repo
        .list_rows(&ExecutionsOf::EveryTenant, false, 10, 0)
        .await
        .unwrap();
    assert_eq!(every.len(), 5);
    assert_eq!(every[1].tenant_id, theirs);

    db.drop().await;
}

/// The ids on the pages of one row each, until a page is empty.
async fn each_page_of_executions(
    repo: &PostgresExecutionRepository,
    of: &ExecutionsOf,
) -> Vec<ExecutionId> {
    let mut ids = Vec::new();
    loop {
        let page = repo.list_rows(of, false, 1, ids.len()).await.unwrap();
        let Some(row) = page.first() else { return ids };
        ids.push(row.id);
    }
}

#[tokio::test]
async fn the_pages_of_a_persons_own_executions_hold_nobody_elses() {
    let Some(db) = Db::new().await else { return };
    let repo = PostgresExecutionRepository::new(db.pool.clone());
    let shared = insert_tenant(&db.pool, "listed-shared").await;
    let elsewhere = insert_tenant(&db.pool, "listed-elsewhere").await;
    let agent = insert_agent(&db.pool, &shared).await;
    let other_agent = insert_agent(&db.pool, &shared).await;
    let agent_elsewhere = insert_agent(&db.pool, &elsewhere).await;

    // One of mine and the colleague's run in a workflow, which a save stores
    // in their input.
    let workflow = insert_workflow(&db.pool, &shared, "outreach").await;
    let in_run = workflow_run(&shared, workflow, 1, serde_json::json!({}));
    PostgresWorkflowExecutionRepository::new(db.pool.clone())
        .save_for_tenant(&shared, &in_run)
        .await
        .unwrap();

    let mut mine = Vec::new();
    for (tenant, agent, starter, second) in [
        (&shared, other_agent, Some("me"), 9),
        (&shared, agent, Some("colleague"), 8),
        (&shared, agent, Some("me"), 7),
        (&shared, agent, None, 6),
        (&elsewhere, agent_elsewhere, Some("me"), 5),
        (&shared, agent, Some("me"), 4),
    ] {
        let mut run = execution(tenant, agent, second, "work");
        run.initiating_user_sub = starter.map(str::to_string);
        run.input.workflow_execution_id = matches!(second, 7 | 8).then_some(in_run.id.0);
        repo.save_for_tenant(tenant, &run).await.unwrap();
        if starter == Some("me") && tenant == &shared {
            mine.push(run);
        }
    }
    let ids: Vec<ExecutionId> = mine.iter().map(|run| run.id).collect();
    let of_me = |agent, workflows| ExecutionsOf::StartedBy {
        tenant: shared.clone(),
        person: "me".to_string(),
        agent,
        workflows,
    };
    let all = of_me(None, Vec::new());
    assert_eq!(each_page_of_executions(&repo, &all).await, ids);
    for row in repo.list_rows(&all, false, 10, 0).await.unwrap() {
        assert_eq!(row.started_by, mine[0].started_by());
    }
    let of_agent = of_me(Some(agent), Vec::new());
    assert_eq!(each_page_of_executions(&repo, &of_agent).await, ids[1..]);

    let of_workflow = of_me(None, vec![workflow]);
    assert_eq!(
        each_page_of_executions(&repo, &of_workflow).await,
        ids[1..2]
    );
    let of_another = of_me(None, vec![WorkflowId::new()]);
    assert!(each_page_of_executions(&repo, &of_another).await.is_empty());
    let whole = repo
        .find_started_by_for_tenant(&shared, "me", None, &[workflow], 10, 0)
        .await
        .unwrap();
    assert_eq!(whole.iter().map(|e| e.id).collect::<Vec<_>>(), ids[1..2]);

    // The workflow's own list has the colleague's too, the newer of the two.
    let everyones = ExecutionsOf::Workflows(shared.clone(), vec![workflow]);
    let listed = each_page_of_executions(&repo, &everyones).await;
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[1], ids[1]);
    let whole = repo
        .find_by_workflow_for_tenant(&shared, workflow, 10, 0)
        .await
        .unwrap();
    assert_eq!(whole.iter().map(|e| e.id).collect::<Vec<_>>(), listed);
    let elsewheres = ExecutionsOf::Workflows(elsewhere.clone(), vec![workflow]);
    assert!(each_page_of_executions(&repo, &elsewheres).await.is_empty());

    db.drop().await;
}

/// The pages of a workload's executions, of one agent or of every agent, hold
/// those started for its binding, whether the record names the workload or its caller's kind
/// does alone, and none of another binding of the same issuer.
#[tokio::test]
async fn the_pages_of_a_workloads_executions_hold_its_own_bindings() {
    let Some(db) = Db::new().await else { return };
    let repo = PostgresExecutionRepository::new(db.pool.clone());
    let shared = insert_tenant(&db.pool, "listed-shared").await;
    let agent = insert_agent(&db.pool, &shared).await;
    let other_agent = insert_agent(&db.pool, &shared).await;
    let issuer = Uuid::new_v4();
    let (mine, anothers) = (Uuid::new_v4(), Uuid::new_v4());
    let initiator = |binding: Uuid| WorkloadInitiator {
        binding: MachineTokenBinding {
            id: binding,
            revision: 1,
        },
        issuer,
        src: serde_json::json!({}),
    };
    let kind = |binding: Uuid| IdentityKind::Workload {
        tenant_id: shared.clone(),
        binding,
        issuer,
    };

    let mut ids = Vec::new();
    for (at, (agent, workload, recorded)) in [
        (agent, Some(initiator(mine)), None),
        (agent, Some(initiator(anothers)), None),
        (agent, None, None),
        (agent, None, Some(kind(mine))),
        (other_agent, Some(initiator(mine)), None),
        (agent, None, Some(kind(anothers))),
    ]
    .into_iter()
    .enumerate()
    {
        let mut run = execution(&shared, agent, 20 - at as i64, "work");
        run.initiating_user_sub = Some(machine_subject(&shared, issuer));
        run.workload_initiator = workload;
        run.initiating_user_kind = recorded;
        repo.save_for_tenant(&shared, &run).await.unwrap();
        ids.push(run.id);
    }
    for (agent, expected) in [
        (Some(agent), vec![ids[0], ids[3]]),
        (None, vec![ids[0], ids[3], ids[4]]),
    ] {
        let of_mine = ExecutionsOf::OfWorkload {
            tenant: shared.clone(),
            binding: mine,
            agent,
        };
        let paged = each_page_of_executions(&repo, &of_mine).await;
        assert_eq!(paged, expected, "{of_mine:?}");
    }

    db.drop().await;
}

#[tokio::test]
async fn the_pages_of_the_active_runs_hold_none_that_has_ended() {
    let Some(db) = Db::new().await else { return };
    let repo = PostgresWorkflowExecutionRepository::new(db.pool.clone());
    let mine = insert_tenant(&db.pool, "listed-mine").await;
    let theirs = insert_tenant(&db.pool, "listed-theirs").await;
    let first = insert_workflow(&db.pool, &mine, "outreach").await;
    let second = insert_workflow(&db.pool, &mine, "digest").await;
    let foreign = insert_workflow(&db.pool, &theirs, "secret-plan").await;

    let mut ids = Vec::new();
    for (at, (tenant, workflow, status)) in [
        (&mine, first, ExecutionStatus::Running),
        (&mine, first, ExecutionStatus::Completed),
        (&theirs, foreign, ExecutionStatus::Running),
        (&mine, second, ExecutionStatus::Pending),
        (&mine, first, ExecutionStatus::Failed),
        (&mine, second, ExecutionStatus::Cancelled),
        (&mine, first, ExecutionStatus::Running),
    ]
    .into_iter()
    .enumerate()
    {
        let mut run = workflow_run(tenant, workflow, 20 - at as i64, serde_json::json!({}));
        run.status = status;
        repo.save_for_tenant(tenant, &run).await.unwrap();
        ids.push(run.id);
    }
    let active = |tenant: Option<&TenantId>, workflow| WorkflowRunsOf::Active {
        tenant: tenant.cloned(),
        workflow,
    };
    for (of, expected) in [
        (active(Some(&mine), None), vec![ids[0], ids[3], ids[6]]),
        (active(Some(&mine), Some(first)), vec![ids[0], ids[6]]),
        (active(Some(&mine), Some(foreign)), vec![]),
        (active(None, None), vec![ids[0], ids[2], ids[3], ids[6]]),
    ] {
        let mut paged = Vec::new();
        for offset in 0..5 {
            let page = repo.list_rows(&of, false, 1, offset).await.unwrap();
            paged.extend(page.iter().map(|row| row.id));
        }
        assert_eq!(paged, expected, "{of:?}");
    }

    db.drop().await;
}

#[tokio::test]
async fn the_pages_of_the_active_executions_hold_none_that_has_ended() {
    let Some(db) = Db::new().await else { return };
    let repo = PostgresExecutionRepository::new(db.pool.clone());
    let mine = insert_tenant(&db.pool, "listed-mine").await;
    let theirs = insert_tenant(&db.pool, "listed-theirs").await;
    let first = insert_agent(&db.pool, &mine).await;
    let second = insert_agent(&db.pool, &mine).await;
    let foreign = insert_agent(&db.pool, &theirs).await;

    let mut ids = Vec::new();
    for (at, (tenant, agent, starter, status)) in [
        (&mine, first, "me", ExecutionStatus::Running),
        (&mine, first, "me", ExecutionStatus::Completed),
        (&theirs, foreign, "me", ExecutionStatus::Running),
        (&mine, second, "colleague", ExecutionStatus::Pending),
        (&mine, first, "me", ExecutionStatus::Failed),
        (&mine, second, "me", ExecutionStatus::Cancelled),
        (&mine, second, "me", ExecutionStatus::Running),
    ]
    .into_iter()
    .enumerate()
    {
        let mut run = execution(tenant, agent, 20 - at as i64, "work");
        run.status = status;
        run.initiating_user_sub = Some(starter.to_string());
        repo.save_for_tenant(tenant, &run).await.unwrap();
        ids.push(run.id);
    }
    let active = |tenant: Option<&TenantId>, person: Option<&str>, agent| ExecutionsOf::Active {
        tenant: tenant.cloned(),
        person: person.map(str::to_string),
        agent,
    };
    for (of, expected) in [
        (
            active(Some(&mine), None, None),
            vec![ids[0], ids[3], ids[6]],
        ),
        (active(Some(&mine), Some("me"), None), vec![ids[0], ids[6]]),
        (
            active(Some(&mine), None, Some(second)),
            vec![ids[3], ids[6]],
        ),
        (active(Some(&mine), Some("me"), Some(second)), vec![ids[6]]),
        (active(Some(&mine), None, Some(foreign)), vec![]),
        (
            active(None, None, None),
            vec![ids[0], ids[2], ids[3], ids[6]],
        ),
    ] {
        let paged = each_page_of_executions(&repo, &of).await;
        assert_eq!(paged, expected, "{of:?}");
    }

    db.drop().await;
}

/// A row's origin is the one the run's own page answers, whatever the input
/// holds in its place.
#[tokio::test]
async fn a_listed_run_says_where_it_came_from() {
    let Some(db) = Db::new().await else { return };
    let repo = PostgresWorkflowExecutionRepository::new(db.pool.clone());
    let mine = insert_tenant(&db.pool, "listed-mine").await;
    let workflow = insert_workflow(&db.pool, &mine, "ci").await;
    let mut runs = Vec::new();
    for (at, (starter, input)) in [
        (
            None,
            serde_json::json!({"password": "p", "carbon_pipeline": {
                "run_id": "r-1", "event": "lane.landed", "tree": "repos/app",
                "revision_id": 42, "lane": "a/lane", "cut": "app-1", "token": "t"
            }}),
        ),
        (
            Some("me"),
            serde_json::json!({"carbon_pipeline": {
                "run_id": 7, "event": null, "lane": "", "revision_id": "42"
            }}),
        ),
        (
            None,
            serde_json::json!({"carbon_pipeline": {"revision_id": 1e30}}),
        ),
        (
            None,
            serde_json::json!({"carbon_pipeline": {"revision_id": 4.5}}),
        ),
        (
            None,
            serde_json::json!({"carbon_pipeline": {"tree": "x".repeat(100_000)}}),
        ),
        (Some("me"), serde_json::json!({"carbon_pipeline": "text"})),
        (None, serde_json::json!({})),
        (None, serde_json::json!([1, 2, 3])),
    ]
    .into_iter()
    .enumerate()
    {
        let mut run = workflow_run(&mine, workflow, 20 - at as i64, input);
        run.initiating_user_sub = starter.map(str::to_string);
        repo.save_for_tenant(&mine, &run).await.unwrap();
        runs.push(run);
    }
    let rows = repo
        .list_rows(&WorkflowRunsOf::Tenant(mine.clone()), false, 10, 0)
        .await
        .unwrap();
    assert_eq!(rows.len(), runs.len());
    for (row, run) in rows.iter().zip(&runs) {
        assert_eq!(row.id, run.id);
        assert_eq!(row.origin, origin_view(run));
        assert!(row.origin.to_string().len() < 6_000, "a row stays small");
    }
    assert_eq!(rows[0].origin["revision"], 42);
    assert_eq!(rows[5].origin, serde_json::json!({"kind": "person"}));

    db.drop().await;
}

fn workflow_run(
    tenant: &TenantId,
    workflow: WorkflowId,
    second: i64,
    input: serde_json::Value,
) -> WorkflowExecution {
    WorkflowExecution {
        key_scopes: None,
        workload_initiator: None,
        seal_attestation: None,
        id: ExecutionId::new(),
        workflow_id: workflow,
        tenant_id: tenant.clone(),
        status: ExecutionStatus::Running,
        current_state: StateName::new("START").unwrap(),
        blackboard: Blackboard::new(),
        input,
        state_outputs: HashMap::new(),
        final_output: None,
        started_at: at(second),
        last_transition_at: at(second),
        initiating_user_sub: Some("u-starter".to_string()),
        initiating_identity_kind: None,
        security_context_name: "aegis-system-operator".to_string(),
        parent_execution_id: None,
        running_states: Vec::new(),
        edge_id: None,
    }
}

#[tokio::test]
async fn a_list_of_workflow_runs_holds_what_it_shows() {
    let Some(db) = Db::new().await else { return };
    let repo = PostgresWorkflowExecutionRepository::new(db.pool.clone());
    let mine = insert_tenant(&db.pool, "listed-mine").await;
    let theirs = insert_tenant(&db.pool, "listed-theirs").await;
    let first = insert_workflow(&db.pool, &mine, "outreach").await;
    let second = insert_workflow(&db.pool, &mine, "digest").await;
    let foreign = insert_workflow(&db.pool, &theirs, "secret-plan").await;

    let mut runs = Vec::new();
    for (tenant, workflow, second, input) in [
        (
            &mine,
            first,
            9,
            serde_json::json!({"intent": "Plan the week"}),
        ),
        (
            &mine,
            second,
            5,
            serde_json::json!({"intent": {"not": "text"}}),
        ),
        (&mine, first, 5, serde_json::json!([1, 2, 3])),
        (&theirs, foreign, 7, serde_json::json!({"intent": "theirs"})),
    ] {
        let run = workflow_run(tenant, workflow, second, input);
        repo.save_for_tenant(tenant, &run).await.unwrap();
        runs.push(run);
    }
    let mut same = [runs[1].id.0, runs[2].id.0];
    same.sort();
    let expected = vec![runs[0].id.0, same[1], same[0]];

    let of_mine = WorkflowRunsOf::Tenant(mine.clone());
    let rows = repo.list_rows(&of_mine, true, 10, 0).await.unwrap();
    let ids: Vec<Uuid> = rows.iter().map(|row| row.id.0).collect();
    assert_eq!(ids, expected, "newest first, one instant by id");
    assert_eq!(rows[0].workflow_id, first);
    assert_eq!(rows[0].current_state.as_str(), "START");
    assert_eq!(rows[0].started_by, runs[0].started_by());
    assert_eq!(rows[0].intent_start.as_deref(), Some("Plan the week"));
    assert_eq!(rows[1].intent_start, None, "an intent that is no text");
    assert_eq!(rows[2].intent_start, None, "an input that is no object");

    let mut paged = Vec::new();
    for offset in 0..4 {
        for row in repo.list_rows(&of_mine, false, 1, offset).await.unwrap() {
            assert_eq!(row.intent_start, None, "no intent was asked for");
            paged.push(row.id.0);
        }
    }
    assert_eq!(paged, expected);

    let of_second = WorkflowRunsOf::Workflow(mine.clone(), second);
    let rows = repo.list_rows(&of_second, false, 10, 0).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, runs[1].id);
    let not_mine = WorkflowRunsOf::Workflow(mine.clone(), foreign);
    assert!(repo
        .list_rows(&not_mine, false, 10, 0)
        .await
        .unwrap()
        .is_empty());
    let every = repo
        .list_rows(&WorkflowRunsOf::EveryTenant, false, 10, 0)
        .await
        .unwrap();
    assert_eq!(every.len(), 4);
    assert_eq!(every[1].tenant_id, theirs);

    // A run's workflow is named only where its tenant sees the workflow.
    let names = PostgresWorkflowRepository::new_with_pool(db.pool.clone())
        .names_visible(&mine, &[first, second, foreign, first])
        .await
        .unwrap();
    assert_eq!(
        names,
        HashMap::from([
            (first, "outreach".to_string()),
            (second, "digest".to_string()),
        ])
    );

    db.drop().await;
}

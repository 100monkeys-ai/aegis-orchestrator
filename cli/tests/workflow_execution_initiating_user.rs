// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The workflow execution's starter (AEGIS ADR-132's Update, G2; migration
//! 041) against a real PostgreSQL, with the migrations this binary ships.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.
//!
//! They cover: the starter round-trips through the repository and a later
//! save that carries none leaves it in place; a row written before migration
//! 041 reads as it did, with no starter; migration 041 run again changes
//! nothing; a gate's trail, read for its starter, keeps who answered the gate
//! from the gate exit's output and drops the rest of a state's output.

use aegis_orchestrator_core::domain::execution::{ExecutionId, ExecutionStatus};
use aegis_orchestrator_core::domain::repository::{
    ChildSaved, GatedRunsPage, WorkflowExecutionRepository,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{
    Blackboard, StateName, WorkflowExecution, WorkflowId,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow_execution::PostgresWorkflowExecutionRepository;
use chrono::Utc;
use serde_json::json;
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::Row;
use std::collections::HashMap;
use uuid::Uuid;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// A tenant every migrated database holds (migration 001).
const TENANT: &str = "aegis-system";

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

struct TestDb {
    server: PgPool,
    name: String,
    pool: PgPool,
}

impl TestDb {
    /// A database holding every migration before `version` (all of them
    /// when `None`).
    async fn create(before: Option<i64>) -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_wfstarter_{}", Uuid::new_v4().simple());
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
        match before {
            None => MIGRATOR.run(&pool).await.expect("apply every migration"),
            Some(version) => {
                for migration in MIGRATOR.iter().filter(|m| m.version < version) {
                    sqlx::raw_sql(&migration.sql)
                        .execute(&pool)
                        .await
                        .unwrap_or_else(|e| panic!("migration {}: {e}", migration.version));
                }
            }
        }
        Some(Self { server, name, pool })
    }

    async fn apply(&self, version: i64) {
        let migration = MIGRATOR
            .iter()
            .find(|m| m.version == version)
            .expect("the migration ships");
        sqlx::raw_sql(&migration.sql)
            .execute(&self.pool)
            .await
            .unwrap_or_else(|e| panic!("migration {version}: {e}"));
    }

    /// Applies every shipped migration from `version` on, as an upgrade
    /// of a database at `version - 1` does.
    async fn upgrade_from(&self, version: i64) {
        let mut versions: Vec<i64> = MIGRATOR
            .iter()
            .map(|m| m.version)
            .filter(|v| *v >= version)
            .collect();
        versions.sort_unstable();
        for v in versions {
            self.apply(v).await;
        }
    }

    async fn remove(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }
}

async fn insert_workflow(pool: &PgPool) -> Uuid {
    let workflow = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO workflows (id, tenant_id, name, version, yaml_source, domain_json, temporal_def_json) \
         VALUES ($1, $2, 'outreach', '1.0.0', 'x', '{}', '{}')",
    )
    .bind(workflow)
    .bind(TENANT)
    .execute(pool)
    .await
    .unwrap();
    workflow
}

fn execution(workflow: Uuid, starter: Option<&str>) -> WorkflowExecution {
    let now = Utc::now();
    WorkflowExecution {
        key_scopes: None,
        workload_initiator: None,
        seal_attestation: None,
        id: ExecutionId::new(),
        workflow_id: WorkflowId(workflow),
        tenant_id: TenantId::new(TENANT).unwrap(),
        status: ExecutionStatus::Running,
        current_state: StateName::new("START").unwrap(),
        blackboard: Blackboard::new(),
        input: json!({}),
        state_outputs: HashMap::new(),
        final_output: None,
        started_at: now,
        last_transition_at: now,
        initiating_user_sub: starter.map(str::to_string),
        initiating_identity_kind: None,
        security_context_name: "aegis-system-operator".to_string(),
        parent_execution_id: None,
        running_states: Vec::new(),
        edge_id: None,
    }
}

#[tokio::test]
async fn the_starter_round_trips_and_a_later_save_without_one_leaves_it() {
    let Some(db) = TestDb::create(None).await else {
        return;
    };
    let repo = PostgresWorkflowExecutionRepository::new(db.pool.clone());
    let tenant = TenantId::new(TENANT).unwrap();
    let workflow = insert_workflow(&db.pool).await;

    let mut started = execution(workflow, Some("u-starter"));
    repo.save_for_tenant(&tenant, &started).await.unwrap();
    let read = repo
        .find_by_id_for_tenant(&tenant, started.id)
        .await
        .unwrap()
        .expect("stored");
    assert_eq!(read.initiating_user_sub.as_deref(), Some("u-starter"));

    // A transition saved from an aggregate that carries no starter.
    started.initiating_user_sub = None;
    started.status = ExecutionStatus::Completed;
    repo.save_for_tenant(&tenant, &started).await.unwrap();
    let read = repo
        .find_by_id_for_tenant(&tenant, started.id)
        .await
        .unwrap()
        .expect("stored");
    assert_eq!(read.initiating_user_sub.as_deref(), Some("u-starter"));
    assert!(matches!(read.status, ExecutionStatus::Completed));

    let unowned = execution(workflow, None);
    repo.save_for_tenant(&tenant, &unowned).await.unwrap();
    let read = repo
        .find_by_id_for_tenant(&tenant, unowned.id)
        .await
        .unwrap()
        .expect("stored");
    assert_eq!(read.initiating_user_sub, None);
    db.remove().await;
}

/// AEGIS security-audits/015: the starter's identity kind round-trips, and a
/// later save from an aggregate that carries none leaves it.
#[tokio::test]
async fn the_starters_identity_kind_round_trips_and_a_later_save_without_one_leaves_it() {
    let Some(db) = TestDb::create(None).await else {
        return;
    };
    let repo = PostgresWorkflowExecutionRepository::new(db.pool.clone());
    let tenant = TenantId::new(TENANT).unwrap();
    let workflow = insert_workflow(&db.pool).await;
    let kind = aegis_orchestrator_core::domain::iam::IdentityKind::TenantUser {
        tenant_slug: "acme".to_string(),
    };

    let mut started = execution(workflow, Some("u-tenant"));
    started.initiating_identity_kind = Some(kind.clone());
    repo.save_for_tenant(&tenant, &started).await.unwrap();
    let read = repo
        .find_by_id_for_tenant(&tenant, started.id)
        .await
        .unwrap()
        .expect("stored");
    assert_eq!(read.initiating_identity_kind.as_ref(), Some(&kind));

    started.initiating_identity_kind = None;
    started.status = ExecutionStatus::Completed;
    repo.save_for_tenant(&tenant, &started).await.unwrap();
    let read = repo
        .find_by_id_for_tenant(&tenant, started.id)
        .await
        .unwrap()
        .expect("stored");
    assert_eq!(read.initiating_identity_kind, Some(kind));
    db.remove().await;
}

/// Migration 213 (aa ITEM-448): a child run's parent round-trips, no later
/// save changes it, and a run from before the migration has none.
#[tokio::test]
async fn a_childs_parent_round_trips_and_is_never_changed() {
    let Some(db) = TestDb::create(None).await else {
        return;
    };
    db.apply(213).await;
    let repo = PostgresWorkflowExecutionRepository::new(db.pool.clone());
    let tenant = TenantId::new(TENANT).unwrap();
    let workflow = insert_workflow(&db.pool).await;
    let parent = execution(workflow, Some("u-starter"));
    repo.save_for_tenant(&tenant, &parent).await.unwrap();
    let mut child = execution(workflow, Some("u-starter"));
    child.parent_execution_id = Some(parent.id);
    repo.save_for_tenant(&tenant, &child).await.unwrap();
    for changed in [None, Some(ExecutionId::new())] {
        child.parent_execution_id = changed;
        repo.save_for_tenant(&tenant, &child).await.unwrap();
        let read = repo
            .find_by_id_for_tenant(&tenant, child.id)
            .await
            .unwrap()
            .expect("stored");
        assert_eq!(read.parent_execution_id, Some(parent.id));
    }
    let read = repo
        .find_by_id_for_tenant(&tenant, parent.id)
        .await
        .unwrap()
        .expect("stored");
    assert_eq!(read.parent_execution_id, None);
    db.remove().await;
}

/// Migration 214 (aa ITEM-537): children told of at the same moment get no
/// more places than there are, whichever connection asks.
#[tokio::test]
async fn runs_below_a_started_run_are_counted_one_at_a_time() {
    let Some(db) = TestDb::create(None).await else {
        return;
    };
    db.apply(214).await;
    let tenant = TenantId::new(TENANT).unwrap();
    let workflow = insert_workflow(&db.pool).await;
    let first = execution(workflow, Some("u-starter"));
    let repo = PostgresWorkflowExecutionRepository::new(db.pool.clone());
    repo.save_for_tenant(&tenant, &first).await.unwrap();
    let child = || {
        let mut run = execution(workflow, Some("u-starter"));
        run.parent_execution_id = Some(first.id);
        run
    };
    let save = |run: WorkflowExecution, at_most: u32| {
        let repo = PostgresWorkflowExecutionRepository::new(db.pool.clone());
        let (tenant, first) = (tenant.clone(), first.id);
        tokio::spawn(async move {
            repo.save_child_for_tenant(&tenant, first, &run, at_most)
                .await
                .unwrap()
        })
    };

    let at_once: Vec<_> = (0..8).map(|_| save(child(), 3)).collect();
    let mut answers = Vec::new();
    for answer in at_once {
        answers.push(answer.await.unwrap());
    }
    let of = |what: ChildSaved| answers.iter().filter(|a| **a == what).count();
    assert_eq!(
        (of(ChildSaved::Saved), of(ChildSaved::LimitReached)),
        (3, 5)
    );
    let recorded = || async {
        let row = sqlx::query(
            "SELECT (SELECT COUNT(*) FROM workflow_executions WHERE parent_execution_id = $1) AS runs, \
             (SELECT child_runs FROM workflow_executions WHERE id = $1) AS counted",
        )
        .bind(first.id.0)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        (row.get::<i64, _>("runs"), row.get::<i32, _>("counted"))
    };
    assert_eq!(recorded().await, (3, 3));

    // One child told of twice at the same moment takes one place.
    let twice = child();
    let told = [save(twice.clone(), 5), save(twice, 5)];
    let mut answers = Vec::new();
    for answer in told {
        answers.push(answer.await.unwrap());
    }
    assert!(
        answers.contains(&ChildSaved::Saved) && answers.contains(&ChildSaved::AlreadyThere),
        "{answers:?}"
    );
    assert_eq!(recorded().await, (4, 4));

    // A later save of the started run does not start the count again.
    repo.save_for_tenant(&tenant, &first).await.unwrap();
    assert_eq!(save(child(), 4).await.unwrap(), ChildSaved::LimitReached);
    assert_eq!(recorded().await, (4, 4));
    db.remove().await;
}

#[tokio::test]
async fn a_row_from_before_migration_041_reads_as_it_did_with_no_starter() {
    let Some(db) = TestDb::create(Some(41)).await else {
        return;
    };
    let workflow = insert_workflow(&db.pool).await;
    let row = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO workflow_executions (id, tenant_id, workflow_id, temporal_workflow_id, temporal_run_id, \
         input_params, status, current_state, started_at) \
         VALUES ($1, $2, $3, 't', 'r', '{\"topic\":\"rc cars\"}', 'running', 'START', NOW())",
    )
    .bind(row)
    .bind(TENANT)
    .bind(workflow)
    .execute(&db.pool)
    .await
    .unwrap();

    db.upgrade_from(41).await;

    let repo = PostgresWorkflowExecutionRepository::new(db.pool.clone());
    let read = repo
        .find_by_id_for_tenant(&TenantId::new(TENANT).unwrap(), ExecutionId(row))
        .await
        .unwrap()
        .expect("the old row is still there");
    assert_eq!(read.initiating_user_sub, None);
    assert_eq!(read.input, json!({"topic": "rc cars"}));
    assert_eq!(read.current_state.as_str(), "START");
    assert!(matches!(read.status, ExecutionStatus::Running));
    // AEGIS ADR-169 D2: the migrations alone give an old row its context,
    // the system tenant's being the system operator's.
    assert_eq!(read.security_context_name, "aegis-system-operator");
    db.remove().await;
}

/// AEGIS ADR-169 D2 under active-active (ADR-152): during a rolling deploy a
/// member still on an image from before migration 104 inserts a run through
/// the old column set, with no context. A new member reads that row under
/// its tenant's own tier context and does not fail.
#[tokio::test]
async fn a_row_inserted_through_the_old_columns_after_104_reads_under_its_tenants_tier_context() {
    let Some(db) = TestDb::create(None).await else {
        return;
    };
    let team_tenant = "t-9b0c2a54-6a54-4d6e-8f0e-6e3c1f0c7a11";
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, 'Team', 'zaru-consumer', 'tenant-zaru-consumer')",
    )
    .bind(team_tenant)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tenant_subscriptions (tenant_id, stripe_customer_id, tier, status) \
         VALUES ($1, 'cus_net736', 'business', 'active')",
    )
    .bind(team_tenant)
    .execute(&db.pool)
    .await
    .unwrap();
    let workflow = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO workflows (id, tenant_id, name, version, yaml_source, domain_json, temporal_def_json) \
         VALUES ($1, $2, 'outreach', '1.0.0', 'x', '{}', '{}')",
    )
    .bind(workflow)
    .bind(team_tenant)
    .execute(&db.pool)
    .await
    .unwrap();
    let row = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO workflow_executions (id, tenant_id, workflow_id, temporal_workflow_id, temporal_run_id, \
         input_params, status, current_state, started_at) \
         VALUES ($1, $2, $3, 't', 'r', '{}', 'running', 'START', NOW())",
    )
    .bind(row)
    .bind(team_tenant)
    .bind(workflow)
    .execute(&db.pool)
    .await
    .expect("an old member's insert, naming no context, is accepted");

    let repo = PostgresWorkflowExecutionRepository::new(db.pool.clone());
    let read = repo
        .find_by_id_for_tenant(&TenantId::new(team_tenant).unwrap(), ExecutionId(row))
        .await
        .unwrap()
        .expect("the row is stored");
    assert_eq!(read.security_context_name, "zaru-business");
    db.remove().await;
}

#[tokio::test]
async fn migration_041_run_again_changes_nothing() {
    let Some(db) = TestDb::create(None).await else {
        return;
    };
    let columns = || async {
        sqlx::query(
            "SELECT string_agg(column_name || ':' || data_type, ',' ORDER BY column_name) AS c \
             FROM information_schema.columns WHERE table_name = 'workflow_executions'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap()
        .get::<String, _>("c")
    };
    let before = columns().await;
    assert!(before.contains("initiating_user_sub:text"), "{before}");
    db.apply(41).await;
    assert_eq!(columns().await, before);
    db.remove().await;
}

#[tokio::test]
async fn a_gate_trail_keeps_who_answered_from_the_gate_exit() {
    let Some(db) = TestDb::create(None).await else {
        return;
    };
    let repo = PostgresWorkflowExecutionRepository::new(db.pool.clone());
    let tenant = TenantId::new(TENANT).unwrap();
    let workflow = insert_workflow(&db.pool).await;
    let run = execution(workflow, Some("u-starter"));
    repo.save_for_tenant(&tenant, &run).await.unwrap();
    let events = [
        (
            1,
            "HumanInputRequested",
            json!({"state_name": "AWAIT_REQUIREMENTS_APPROVAL", "prompt": "Approve?"}),
        ),
        (
            2,
            "WorkflowStateExited",
            json!({
                "state_name": "AWAIT_REQUIREMENTS_APPROVAL",
                "output": {
                    "response": "yes",
                    "feedback": null,
                    "timeout": false,
                    "answered_by": "d1e2f3a4-b5c6-4d7e-8f90-a1b2c3d4e5f6",
                    "transcript": "an Agent state's output is not kept",
                },
            }),
        ),
        (
            3,
            "WorkflowStateExited",
            json!({"state_name": "AWAIT_DESIGN_APPROVAL", "output": {"response": "no"}}),
        ),
    ];
    for (sequence, event_type, payload) in events {
        repo.append_event(run.id, sequence, event_type.to_string(), payload, None)
            .await
            .unwrap();
    }

    let runs = repo
        .find_gated_runs_for_initiator(&tenant, "u-starter", &GatedRunsPage::default())
        .await
        .unwrap();
    let outputs: Vec<_> = runs
        .iter()
        .flat_map(|run| run.trail.iter())
        .filter(|event| event.event_type == "WorkflowStateExited")
        .map(|event| event.payload["output"].clone())
        .collect();
    db.remove().await;

    assert_eq!(
        outputs,
        vec![
            json!({
                "response": "yes",
                "timeout": false,
                "answered_by": "d1e2f3a4-b5c6-4d7e-8f90-a1b2c3d4e5f6",
            }),
            json!({"response": "no"}),
        ],
        "the gate exits' outputs as the gate trail reads them"
    );
}

/// AEGIS ADR-169 D2: `workflow_run_security_context` (migration 106) gives a
/// row naming no context the one a start records by the same rule: the
/// system operator's on the system tenant; a person's own by their recorded
/// kind; an older row's starter's tier; else the tenant's own tier, a
/// person's tenant its person's (raised by their teams), another tenant its
/// subscription's, the consumer pool the narrowest.
#[tokio::test]
async fn the_database_determines_a_runs_context_by_the_starts_rule() {
    let Some(db) = TestDb::create(None).await else {
        return;
    };
    let person = "1f0e2d3c-4b5a-6978-8a9b-0c1d2e3f4a5b";
    let personal_tenant = "u-1f0e2d3c4b5a69788a9b0c1d2e3f4a5b";
    let team_tenant = "t-2a3b4c5d-6e7f-4081-9203-a4b5c6d7e8f9";
    for slug in [personal_tenant, team_tenant] {
        sqlx::query(
            "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
             VALUES ($1, 'T', 'zaru-consumer', 'tenant-zaru-consumer')",
        )
        .bind(slug)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO tenant_subscriptions (tenant_id, stripe_customer_id, tier, status) \
         VALUES ($1, 'cus_net736_p', 'pro', 'active'), ($2, 'cus_net736_t', 'business', 'active')",
    )
    .bind(personal_tenant)
    .bind(team_tenant)
    .execute(&db.pool)
    .await
    .unwrap();
    let team = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO teams (id, slug, display_name, owner_user_id, tier, tenant_id) \
         VALUES ($1, 'infra', 'Infra', $2, 'enterprise', $3)",
    )
    .bind(team)
    .bind(person)
    .bind(team_tenant)
    .execute(&db.pool)
    .await
    .unwrap();

    let context =
        |tenant: &'static str, starter: Option<&'static str>, kind: Option<serde_json::Value>| {
            let pool = db.pool.clone();
            async move {
                sqlx::query("SELECT workflow_run_security_context($1, $2, $3) AS c")
                    .bind(tenant)
                    .bind(starter)
                    .bind(kind)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
                    .get::<String, _>("c")
            }
        };
    let consumer = json!({"ConsumerUser": {"zaru_tier": "Pro", "tenant_id": personal_tenant}});
    let operator = json!({"Operator": {"aegis_role": "Admin"}});
    let tenant_user = json!({"TenantUser": {"tenant_slug": "acme"}});
    let workload = json!({"Workload": {"binding": Uuid::nil(), "issuer": Uuid::nil(), "tenant_id": team_tenant}});

    assert_eq!(
        context("aegis-system", None, None).await,
        "aegis-system-operator"
    );
    assert_eq!(
        context(team_tenant, Some(person), Some(consumer)).await,
        "zaru-pro"
    );
    assert_eq!(
        context(team_tenant, Some("op"), Some(operator)).await,
        "aegis-system-operator"
    );
    assert_eq!(
        context(team_tenant, Some("tu"), Some(tenant_user)).await,
        "aegis-tenant-user"
    );
    assert_eq!(
        context(team_tenant, Some("wl"), Some(workload)).await,
        "zaru-business"
    );
    assert_eq!(context(team_tenant, None, None).await, "zaru-business");
    assert_eq!(context("t-unsubscribed", None, None).await, "zaru-free");
    assert_eq!(context("zaru-consumer", None, None).await, "zaru-free");
    // A person's tier is raised by an active team's only once they are an
    // active member of it.
    assert_eq!(context(personal_tenant, None, None).await, "zaru-pro");
    sqlx::query(
        "INSERT INTO team_memberships (team_id, user_id, role, status) VALUES ($1, $2, 'member', 'active')",
    )
    .bind(team)
    .bind(person)
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        context(personal_tenant, None, None).await,
        "zaru-enterprise"
    );
    assert_eq!(
        context(team_tenant, Some(person), None).await,
        "zaru-enterprise"
    );
    db.remove().await;
}

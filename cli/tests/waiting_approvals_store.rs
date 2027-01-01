// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Whose answer requests wait for, read from a real PostgreSQL with the
//! migrations this binary ships: gated tool calls and workflow gates.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL` to a database a superuser can connect
//! to; the test makes its own database there and drops it at the end. In CI a
//! missing URL fails the test; elsewhere it says it was skipped and passes.

use aegis_orchestrator_core::application::approval_notices::{PersonWaitedOn, WaitingApprovals};
use aegis_orchestrator_core::domain::repository::LOCAL_SEQUENCE_START;
use aegis_orchestrator_core::infrastructure::repositories::postgres_approval_notices::PostgresWaitingApprovals;
use chrono::{DateTime, Utc};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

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

/// 2026-12-31, `minute` past ten.
fn at(minute: u32) -> DateTime<Utc> {
    format!("2026-12-31T10:{minute:02}:00Z").parse().unwrap()
}

/// A gated tool call of `sub`; `workload` when no person made it.
async fn call(pool: &PgPool, sub: &str, status: &str, asked: DateTime<Utc>, workload: bool) {
    sqlx::query(
        "INSERT INTO tool_approval_requests (id, tenant_id, user_sub, execution_id, agent_id, \
         tool_name, arguments, summary, security_context_name, status, created_at, \
         workload_initiator) \
         VALUES ($1, 'zaru-consumer', $2, $3, $4, 'a.tool', '{}', 's', 'zaru-free', $5, $6, \
         CASE WHEN $7 THEN '{}'::jsonb END)",
    )
    .bind(Uuid::new_v4())
    .bind(sub)
    .bind(Uuid::new_v4())
    .bind(Uuid::new_v4())
    .bind(status)
    .bind(asked)
    .bind(workload)
    .execute(pool)
    .await
    .unwrap();
}

/// A workload's gated call in `tenant`, under the workload's own subject.
async fn workload_call(pool: &PgPool, tenant: &str, asked: DateTime<Utc>) {
    sqlx::query(
        "INSERT INTO tool_approval_requests (id, tenant_id, user_sub, execution_id, agent_id, \
         tool_name, arguments, summary, security_context_name, status, created_at, \
         workload_initiator) \
         VALUES ($1, $2, $3, $4, $5, 'a.tool', '{}', 's', 'zaru-free', 'pending', $6, \
         '{}'::jsonb)",
    )
    .bind(Uuid::new_v4())
    .bind(tenant)
    .bind(format!("wi:{tenant}:{}", Uuid::nil()))
    .bind(Uuid::new_v4())
    .bind(Uuid::new_v4())
    .bind(asked)
    .execute(pool)
    .await
    .unwrap();
}

/// A person's own gated call in `tenant`.
async fn call_in(pool: &PgPool, tenant: &str, sub: &str, asked: DateTime<Utc>) {
    sqlx::query(
        "INSERT INTO tool_approval_requests (id, tenant_id, user_sub, execution_id, agent_id, \
         tool_name, arguments, summary, security_context_name, status, created_at) \
         VALUES ($1, $2, $3, $4, $5, 'a.tool', '{}', 's', 'zaru-free', 'pending', $6)",
    )
    .bind(Uuid::new_v4())
    .bind(tenant)
    .bind(sub)
    .bind(Uuid::new_v4())
    .bind(Uuid::new_v4())
    .bind(asked)
    .execute(pool)
    .await
    .unwrap();
}

/// A team anchored at `tenant` with these members: the person, the role and
/// the membership's status.
async fn team(pool: &PgPool, tenant: &str, members: &[(&str, &str, &str)]) {
    let id = Uuid::new_v4();
    let mut tx = pool.begin().await.unwrap();
    // No tenant row of its own.
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO teams (id, slug, display_name, owner_user_id, tier, tenant_id) \
         VALUES ($1, $2, 'Team', 'nobody', 'business', $2)",
    )
    .bind(id)
    .bind(tenant)
    .execute(&mut *tx)
    .await
    .unwrap();
    for (person, role, status) in members {
        sqlx::query(
            "INSERT INTO team_memberships (team_id, user_id, role, status) VALUES ($1, $2, $3, $4)",
        )
        .bind(id)
        .bind(*person)
        .bind(*role)
        .bind(*status)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
}

/// A database of its own with the migrations applied; `None` where the test
/// is skipped. [`dropped`] ends it.
async fn database() -> Option<(PgPool, String, PgPool)> {
    let url = postgres_url()?;
    let server = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .expect("connect to the test PostgreSQL");
    let name = format!("aegis_waiting_{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&server)
        .await
        .expect("create the test database");
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(url.parse::<PgConnectOptions>().unwrap().database(&name))
        .await
        .expect("connect to the test database");
    MIGRATOR.run(&pool).await.expect("apply the migrations");
    Some((server, name, pool))
}

async fn dropped(server: PgPool, name: String, pool: PgPool) {
    pool.close().await;
    sqlx::query(&format!("DROP DATABASE {name} WITH (FORCE)"))
        .execute(&server)
        .await
        .expect("drop the test database");
}

/// A workload's call is nobody's own. It waits for each person who may
/// answer it, as the request list shows it to them: the person of a personal
/// workspace, and a team's owner and its admins while their membership is
/// active (zaru ITEM-2577).
#[tokio::test]
async fn a_workloads_call_waits_for_each_person_who_may_answer_it() {
    let Some((server, name, pool)) = database().await else {
        return;
    };

    // A person's own workspace: its tenant is `u-` and the person's id
    // without its hyphens.
    const PERSON: &str = "0f0e0d0c-0b0a-4908-8706-050403020100";
    const PERSONAL: &str = "u-0f0e0d0c0b0a49088706050403020100";
    workload_call(&pool, PERSONAL, at(0)).await;
    // Their own, asked too lately to be due: it counts beside the workload's.
    call_in(&pool, PERSONAL, PERSON, at(12)).await;

    // A team: its owner and its admin answer, a member and an admin who left
    // do not.
    const TEAM: &str = "t-acme";
    team(
        &pool,
        TEAM,
        &[
            ("owner", "owner", "active"),
            ("admin", "admin", "active"),
            ("member", "member", "active"),
            ("left", "admin", "revoked"),
        ],
    )
    .await;
    workload_call(&pool, TEAM, at(2)).await;
    workload_call(&pool, TEAM, at(11)).await;

    // Another team's managers are not waited on by this team's calls, and a
    // call asked too lately waits for nobody yet.
    team(&pool, "t-other", &[("elsewhere", "owner", "active")]).await;
    workload_call(&pool, "t-other", at(11)).await;
    // A tenant that is neither a person's nor a team's has nobody to tell.
    workload_call(&pool, "zaru-consumer", at(0)).await;

    let mut people = PostgresWaitingApprovals::new(pool.clone())
        .waited_on(at(10))
        .await
        .unwrap();
    people.sort_by(|a, b| a.user_sub.cmp(&b.user_sub));
    assert_eq!(
        people,
        vec![
            PersonWaitedOn {
                user_sub: PERSON.to_string(),
                waiting: 2,
                newest_at: at(12),
                newest_due_at: at(0),
            },
            PersonWaitedOn {
                user_sub: "admin".to_string(),
                waiting: 2,
                newest_at: at(11),
                newest_due_at: at(2),
            },
            PersonWaitedOn {
                user_sub: "owner".to_string(),
                waiting: 2,
                newest_at: at(11),
                newest_due_at: at(2),
            },
        ]
    );

    dropped(server, name, pool).await;
}

/// A person's pending request in `tenant` for `tool`, under the security
/// context `context`.
async fn request_of(
    pool: &PgPool,
    tenant: &str,
    sub: &str,
    tool: &str,
    context: &str,
    asked: DateTime<Utc>,
) {
    sqlx::query(
        "INSERT INTO tool_approval_requests (id, tenant_id, user_sub, execution_id, agent_id, \
         tool_name, arguments, summary, security_context_name, status, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, '{}', 's', $7, 'pending', $8)",
    )
    .bind(Uuid::new_v4())
    .bind(tenant)
    .bind(sub)
    .bind(Uuid::new_v4())
    .bind(Uuid::new_v4())
    .bind(tool)
    .bind(context)
    .bind(asked)
    .execute(pool)
    .await
    .unwrap();
}

/// Three more kinds of request are answered by the workspace's approvers,
/// whoever asked (`ToolApprovalRequest::is_answered_by_approvers`), and wait
/// for them: a team's `host-admin` step and the review of a run entering a
/// deploy environment, which their own person does not answer unless they are
/// an approver, and a member's change to a team's secret, which its own
/// person answers too (zaru ITEM-2579).
#[tokio::test]
async fn a_request_the_approvers_answer_waits_for_each_of_them() {
    use aegis_orchestrator_core::domain::tool_approval::{
        ENVIRONMENT_ENTER_TOOL, TEAM_HOST_ADMIN_STEP_CONTEXT,
    };

    let Some((server, name, pool)) = database().await else {
        return;
    };

    const TEAM: &str = "t-acme";
    team(
        &pool,
        TEAM,
        &[
            ("owner", "owner", "active"),
            ("admin", "admin", "active"),
            ("member", "member", "active"),
        ],
    )
    .await;
    const FREE: &str = "zaru-free";
    // A member's step of a `host-admin` state: the managers' alone.
    let (apply, step) = ("aegis.host_state.apply", TEAM_HOST_ADMIN_STEP_CONTEXT);
    request_of(&pool, TEAM, "member", apply, step, at(1)).await;
    // The review of a member's run: the approvers', not the member's.
    let review = ENVIRONMENT_ENTER_TOOL;
    request_of(&pool, TEAM, "member", review, FREE, at(2)).await;
    // A member's change to a team's secret: the member's and the managers'.
    request_of(&pool, TEAM, "member", "aegis.secret.write", FREE, at(3)).await;
    // The owner's own change counts once for the owner.
    request_of(&pool, TEAM, "owner", "aegis.secret.delete", FREE, at(4)).await;
    // A member's other call stays the member's alone.
    request_of(&pool, TEAM, "member", "a.tool", FREE, at(5)).await;

    // A personal workspace: its person is its approver, counted once for a
    // review, and a change to a secret of their own is theirs as any call.
    const PERSON: &str = "0f0e0d0c-0b0a-4908-8706-050403020100";
    const PERSONAL: &str = "u-0f0e0d0c0b0a49088706050403020100";
    request_of(&pool, PERSONAL, PERSON, review, FREE, at(6)).await;
    request_of(&pool, PERSONAL, PERSON, "aegis.secret.write", FREE, at(7)).await;

    // Another team's managers are waited on by none of these.
    team(&pool, "t-other", &[("elsewhere", "owner", "active")]).await;
    // A tenant that is neither a person's nor a team's has no approver: a
    // review there waits for nobody, its own person included.
    request_of(&pool, "zaru-consumer", "nobody", review, FREE, at(0)).await;

    let mut people = PostgresWaitingApprovals::new(pool.clone())
        .waited_on(at(10))
        .await
        .unwrap();
    people.sort_by(|a, b| a.user_sub.cmp(&b.user_sub));
    assert_eq!(
        people,
        vec![
            PersonWaitedOn {
                user_sub: PERSON.to_string(),
                waiting: 2,
                newest_at: at(7),
                newest_due_at: at(7),
            },
            PersonWaitedOn {
                user_sub: "admin".to_string(),
                waiting: 4,
                newest_at: at(4),
                newest_due_at: at(4),
            },
            PersonWaitedOn {
                user_sub: "member".to_string(),
                waiting: 2,
                newest_at: at(5),
                newest_due_at: at(5),
            },
            PersonWaitedOn {
                user_sub: "owner".to_string(),
                waiting: 4,
                newest_at: at(4),
                newest_due_at: at(4),
            },
        ]
    );

    dropped(server, name, pool).await;
}

/// A Human gate of a run a workload started waits for the people who answer
/// the workload's calls: the person of a personal workspace, a team's owner
/// and its admins, and no other member.
#[tokio::test]
async fn a_gate_of_a_run_a_workload_started_waits_for_each_approver() {
    let Some((server, name, pool)) = database().await else {
        return;
    };

    const TEAM: &str = "t-acme";
    team(
        &pool,
        TEAM,
        &[
            ("owner", "owner", "active"),
            ("admin", "admin", "active"),
            ("member", "member", "active"),
            ("left", "admin", "revoked"),
        ],
    )
    .await;
    const PERSON: &str = "0f0e0d0c-0b0a-4908-8706-050403020100";
    const PERSONAL: &str = "u-0f0e0d0c0b0a49088706050403020100";
    // A tenant that is neither a person's nor a team's has nobody to tell.
    for tenant in [TEAM, PERSONAL, "zaru-consumer"] {
        let id = Uuid::new_v4();
        let mut tx = pool.begin().await.unwrap();
        // No workflow and no tenant of its own.
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO workflow_executions (id, tenant_id, workflow_id, temporal_workflow_id, \
             temporal_run_id, status, security_context_name, initiating_user_sub, \
             workload_initiator) \
             VALUES ($1, $2, $3, 'w', 'r', 'running', 'zaru-free', $4, '{}'::jsonb)",
        )
        .bind(id)
        .bind(tenant)
        .bind(Uuid::new_v4())
        .bind(format!("wi:{tenant}:{}", Uuid::nil()))
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO execution_events (execution_id, sequence_number, event_type, created_at) \
             VALUES ($1, 1, 'HumanInputRequested', $2)",
        )
        .bind(id)
        .bind(at(0))
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    let mut people = PostgresWaitingApprovals::new(pool.clone())
        .waited_on(at(10))
        .await
        .unwrap();
    people.sort_by(|a, b| a.user_sub.cmp(&b.user_sub));
    let once = |user_sub: &str| PersonWaitedOn {
        user_sub: user_sub.to_string(),
        waiting: 1,
        newest_at: at(0),
        newest_due_at: at(0),
    };
    assert_eq!(people, vec![once(PERSON), once("admin"), once("owner")]);

    dropped(server, name, pool).await;
}

/// A workflow run of `sub` with these events, in order.
async fn run(
    pool: &PgPool,
    sub: Option<&str>,
    status: &str,
    events: &[(i64, &str, DateTime<Utc>)],
) {
    let id = Uuid::new_v4();
    let mut tx = pool.begin().await.unwrap();
    // No workflow and no tenant of its own.
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO workflow_executions (id, tenant_id, workflow_id, temporal_workflow_id, \
         temporal_run_id, status, security_context_name, initiating_user_sub) \
         VALUES ($1, 'zaru-consumer', $2, 'w', 'r', $3, 'zaru-free', $4)",
    )
    .bind(id)
    .bind(Uuid::new_v4())
    .bind(status)
    .bind(sub)
    .execute(&mut *tx)
    .await
    .unwrap();
    for (sequence, event, posted) in events {
        sqlx::query(
            "INSERT INTO execution_events (execution_id, sequence_number, event_type, created_at) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(id)
        .bind(*sequence)
        .bind(*event)
        .bind(*posted)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn a_person_is_waited_on_once_something_of_theirs_has_waited_long_enough() {
    let Some((server, name, pool)) = database().await else {
        return;
    };

    const GATE: &str = "HumanInputRequested";

    // Two calls and a gate, of which the newest has not waited long enough:
    // it counts, and only the due ones say when the person is told.
    call(&pool, "both", "pending", at(0), false).await;
    call(&pool, "both", "pending", at(15), false).await;
    run(
        &pool,
        Some("both"),
        "running",
        &[
            (1, "WorkflowExecutionStarted", at(1)),
            (2, GATE, at(5)),
            // Core's own rows, far above the worker's, answer no gate.
            (LOCAL_SEQUENCE_START, "IterationStarted", at(6)),
        ],
    )
    .await;
    // Exactly long enough.
    call(&pool, "edge", "pending", at(10), false).await;

    // Nobody else is waited on: asked too lately, answered, a workload's
    // call in a tenant with nobody to answer it, a gate that was answered, a
    // run that ended, a run of nobody.
    call(&pool, "late", "pending", at(11), false).await;
    call(&pool, "answered", "denied", at(0), false).await;
    call(&pool, "workload", "pending", at(0), true).await;
    let passed = [(1, GATE, at(0)), (2, "WorkflowStateEntered", at(2))];
    run(&pool, Some("passed"), "running", &passed).await;
    run(&pool, Some("ended"), "cancelled", &[(1, GATE, at(0))]).await;
    run(&pool, None, "running", &[(1, GATE, at(0))]).await;

    let mut people = PostgresWaitingApprovals::new(pool.clone())
        .waited_on(at(10))
        .await
        .unwrap();
    people.sort_by(|a, b| a.user_sub.cmp(&b.user_sub));
    assert_eq!(
        people,
        vec![
            PersonWaitedOn {
                user_sub: "both".to_string(),
                waiting: 3,
                newest_at: at(15),
                newest_due_at: at(5),
            },
            PersonWaitedOn {
                user_sub: "edge".to_string(),
                waiting: 1,
                newest_at: at(10),
                newest_due_at: at(10),
            },
        ]
    );

    dropped(server, name, pool).await;
}

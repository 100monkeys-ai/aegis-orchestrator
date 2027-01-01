// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The kept output of a run's steps (AEGIS ADR-050 E5; zaru ITEM-2054)
//! against a real PostgreSQL, with the migrations this binary ships.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL` to a database a superuser can connect
//! to. Each test creates its own database there and drops it at the end. In
//! CI (`CI` set) a missing URL fails the test; elsewhere the tests say they
//! were skipped and pass.

use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::step_log::{
    LogBatch, LogPiece, LogStream, NewTry, Server, StepEnd, StepLogs, StepPhase, TryRecord,
    KEPT_DAYS, KEPT_FIRST, KEPT_LAST, PIECE,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::repositories::postgres_step_logs::{
    InMemoryStepLogs, PostgresStepLogs,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow_execution::PostgresWorkflowExecutionRepository;
use chrono::Utc;
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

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
    async fn create() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_step_logs_{}", Uuid::new_v4().simple());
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
        MIGRATOR.run(&pool).await.expect("apply every migration");
        Some(Self { server, name, pool })
    }

    async fn remove(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }
}

fn tenant() -> TenantId {
    TenantId::new("u-reader").unwrap()
}

fn new_try(run: Uuid, call: &str, taken_over: bool) -> NewTry {
    NewTry {
        execution_id: run,
        tenant_id: tenant(),
        state_name: "TEST".into(),
        step_name: "test".into(),
        call: Some(call.into()),
        taken_over,
        server: Server {
            id: "id-2".into(),
            name: "aegis-node-2".into(),
        },
        image: "node:24".into(),
        cpu_millis: Some(4000),
        memory: Some("8Gi".into()),
    }
}

/// `text` at `at`, all of stdout.
fn batch(at: u64, text: &str) -> LogBatch {
    let written = at + text.len() as u64;
    LogBatch {
        pieces: vec![LogPiece {
            at,
            stream: LogStream::Stdout,
            time: Utc::now(),
            text: text.into(),
        }],
        written,
        stdout: written,
        ..Default::default()
    }
}

fn end(written: u64) -> LogBatch {
    LogBatch {
        written,
        stdout: written,
        end: Some(StepEnd {
            at: Utc::now(),
            exit_code: Some(1),
            error: None,
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_try_is_written_read_by_position_and_ended_once() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let logs = PostgresStepLogs::new(db.pool.clone());
    let run = Uuid::new_v4();
    let begun = logs.begin(&new_try(run, "c1", false)).await.unwrap();
    assert_eq!((begun.visit, begun.attempt, begun.written), (1, 1, 0));

    let mut first = batch(0, "one ─\n");
    first.phase = Some((StepPhase::Running, Utc::now()));
    first.container = Some(("c0ffee".into(), Utc::now()));
    assert!(logs.write(begun.log, &first).await.unwrap());
    // Its answer was lost and it is sent again.
    assert!(logs.write(begun.log, &first).await.unwrap());
    assert!(logs.write(begun.log, &batch(8, "two\n")).await.unwrap());

    let kept = logs.find(&tenant(), run, begun.log).await.unwrap().unwrap();
    assert_eq!(kept.written, 12);
    assert_eq!(kept.phase, StepPhase::Running);
    assert_eq!(kept.container_id.as_deref(), Some("c0ffee"));
    assert_eq!(
        (kept.cpu_millis, kept.memory.as_deref()),
        (Some(4000), Some("8Gi"))
    );
    let texts = |pieces: Vec<LogPiece>| pieces.into_iter().map(|p| p.text).collect::<Vec<_>>();
    assert_eq!(
        texts(logs.pieces(begun.log, 0, 1 << 20).await.unwrap()),
        ["one ─\n", "two\n"]
    );
    assert_eq!(
        texts(logs.pieces(begun.log, 8, 1 << 20).await.unwrap()),
        ["two\n"]
    );
    // A position inside a piece answers the whole piece.
    assert_eq!(
        texts(logs.pieces(begun.log, 9, 1 << 20).await.unwrap()),
        ["two\n"]
    );

    assert!(logs.write(begun.log, &end(12)).await.unwrap());
    assert!(!logs.write(begun.log, &batch(12, "late\n")).await.unwrap());
    let ended = logs.tries_of(&tenant(), run).await.unwrap().remove(0);
    assert_eq!((ended.exit_code, ended.written), (Some(1), 12));
    let other = TenantId::new("u-other").unwrap();
    assert!(logs.tries_of(&other, run).await.unwrap().is_empty());
    assert!(logs.find(&other, run, begun.log).await.unwrap().is_none());
    db.remove().await;
}

/// The visit is counted from the run's own events; a new try of the same
/// visit closes one that nobody ended; one taken over goes on.
#[tokio::test]
async fn tries_are_numbered_by_visit_and_a_taken_over_one_goes_on() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let logs = PostgresStepLogs::new(db.pool.clone());
    let run = Uuid::new_v4();
    let enter = |sequence: i64| {
        sqlx::query(
            "INSERT INTO execution_events (execution_id, sequence_number, event_type, event_payload) \
             VALUES ($1, $2, 'WorkflowStateEntered', '{\"state_name\": \"TEST\"}')",
        )
        .bind(run)
        .bind(sequence)
        .execute(&db.pool)
    };
    enter(1).await.unwrap();
    let first = logs.begin(&new_try(run, "c1", false)).await.unwrap();
    logs.write(first.log, &batch(0, "one\n")).await.unwrap();

    let taken = logs.begin(&new_try(run, "c1", true)).await.unwrap();
    assert_eq!((taken.log, taken.written, taken.stdout), (first.log, 4, 4));

    let second = logs.begin(&new_try(run, "c1", false)).await.unwrap();
    assert_eq!((second.visit, second.attempt), (1, 2));
    let closed = logs.find(&tenant(), run, first.log).await.unwrap().unwrap();
    assert!(closed.ended_at.is_some() && closed.error.is_some());

    enter(5).await.unwrap();
    let again = logs.begin(&new_try(run, "c2", false)).await.unwrap();
    assert_eq!((again.visit, again.attempt), (2, 1));
    db.remove().await;
}

/// A step takes over or closes a try of its own tenant only.
async fn a_try_is_its_tenants_own(logs: &dyn StepLogs) {
    let run = Uuid::new_v4();
    let other = TenantId::new("u-other").unwrap();
    let of_other = |taken_over| NewTry {
        tenant_id: other.clone(),
        ..new_try(run, "c1", taken_over)
    };
    let first = logs.begin(&of_other(false)).await.unwrap();
    for taken_over in [true, false] {
        let own = logs.begin(&new_try(run, "c1", taken_over)).await.unwrap();
        assert_ne!(own.log, first.log, "taken over: {taken_over}");
        let kept = logs.find(&other, run, first.log).await.unwrap().unwrap();
        assert!(
            kept.ended_at.is_none() && kept.error.is_none(),
            "taken over: {taken_over}"
        );
    }
    // The reader's first try was closed by the reader's second.
    let open = |tries: Vec<TryRecord>| tries.iter().filter(|t| t.ended_at.is_none()).count();
    let own = logs.tries_of(&tenant(), run).await.unwrap();
    assert_eq!((own.len(), open(own)), (2, 1));
    let again = logs.begin(&of_other(true)).await.unwrap();
    assert_eq!(again.log, first.log);
}

#[tokio::test]
async fn a_kept_try_is_taken_over_and_closed_by_its_own_tenant() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    a_try_is_its_tenants_own(&PostgresStepLogs::new(db.pool.clone())).await;
    db.remove().await;
}

#[tokio::test]
async fn a_try_in_memory_is_taken_over_and_closed_by_its_own_tenant() {
    a_try_is_its_tenants_own(&InMemoryStepLogs::default()).await;
}

/// A run of the reader, recorded.
async fn recorded_run(pool: &PgPool) -> Uuid {
    let (workflow, run) = (Uuid::new_v4(), Uuid::new_v4());
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, $1, 'zaru-consumer', $1) ON CONFLICT DO NOTHING",
    )
    .bind(tenant().as_str())
    .execute(pool)
    .await
    .expect("insert the tenant");
    sqlx::query(
        "INSERT INTO workflows (id, tenant_id, name, version, yaml_source, domain_json, temporal_def_json) \
         VALUES ($1, $2, $3, '1.0.0', 'x', '{}', '{}')",
    )
    .bind(workflow)
    .bind(tenant().as_str())
    .bind(format!("w-{workflow}"))
    .execute(pool)
    .await
    .expect("insert the workflow");
    sqlx::query(
        "INSERT INTO workflow_executions (id, tenant_id, workflow_id, temporal_workflow_id, temporal_run_id, started_at) \
         VALUES ($1, $2, $3, 't', 'r', NOW())",
    )
    .bind(run)
    .bind(tenant().as_str())
    .bind(workflow)
    .execute(pool)
    .await
    .expect("insert the run");
    run
}

/// What a run's steps printed is removed with the run, and no other run's.
#[tokio::test]
async fn a_removed_run_leaves_nothing_its_steps_printed() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let logs = PostgresStepLogs::new(db.pool.clone());
    let runs = PostgresWorkflowExecutionRepository::new(db.pool.clone());
    let (run, stays) = (recorded_run(&db.pool).await, recorded_run(&db.pool).await);
    let mut begun = Vec::new();
    for id in [run, stays] {
        let log = logs.begin(&new_try(id, "c1", false)).await.unwrap().log;
        assert!(logs.write(log, &batch(0, "one\n")).await.unwrap());
        begun.push(log);
    }
    // The runs, the tries and the pieces that are left.
    let left = || {
        sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT (SELECT count(*) FROM workflow_executions), \
                    (SELECT count(*) FROM workflow_step_tries), \
                    (SELECT count(*) FROM workflow_step_output)",
        )
        .fetch_one(&db.pool)
    };

    let other = TenantId::new("u-other").unwrap();
    runs.delete_for_tenant(&other, ExecutionId(run))
        .await
        .unwrap();
    assert_eq!(left().await.unwrap(), (2, 2, 2));

    runs.delete_for_tenant(&tenant(), ExecutionId(run))
        .await
        .unwrap();
    assert_eq!(left().await.unwrap(), (1, 1, 1));
    // A step that still writes is told that its log takes no more.
    assert!(!logs.write(begun[0], &batch(4, "two\n")).await.unwrap());
    assert!(logs.write(begun[1], &batch(4, "two\n")).await.unwrap());
    assert_eq!(left().await.unwrap(), (1, 1, 2));
    db.remove().await;
}

/// A step that changes its stream at each character: its log keeps a fixed
/// number of rows, and says how much it does not keep.
#[tokio::test]
async fn a_log_of_many_short_pieces_keeps_its_first_and_its_last() {
    const EACH_END: u64 = 32 * 1024;
    let Some(db) = TestDb::create().await else {
        return;
    };
    let logs = PostgresStepLogs::new(db.pool.clone());
    let run = Uuid::new_v4();
    let log = logs.begin(&new_try(run, "c1", false)).await.unwrap().log;
    let rows = || {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM workflow_step_output WHERE log_id = $1")
            .bind(log)
            .fetch_one(&db.pool)
    };
    let total: u64 = 100_000;
    // Longer than one end, so what is sent again holds pieces already removed.
    let each: u64 = 50_000;
    for begin in (0..total).step_by(each as usize) {
        let written = begin + each;
        let batch = LogBatch {
            pieces: (begin..written)
                .map(|at| LogPiece {
                    at,
                    stream: if at % 2 == 0 {
                        LogStream::Stdout
                    } else {
                        LogStream::Stderr
                    },
                    time: Utc::now(),
                    text: "x".into(),
                })
                .collect(),
            written,
            stdout: written / 2,
            stderr: written / 2,
            ..Default::default()
        };
        // Its answer was lost and it is sent again.
        for _ in 0..2 {
            assert!(logs.write(log, &batch).await.unwrap());
            let kept = logs.find(&tenant(), run, log).await.unwrap().unwrap();
            let expected = written.min(2 * EACH_END);
            assert_eq!(rows().await.unwrap() as u64, expected);
            assert_eq!((kept.written, kept.left_out), (written, written - expected));
        }
    }

    let before = logs.pieces(log, EACH_END - 1, 1).await.unwrap();
    assert_eq!(before[0].at, EACH_END - 1);
    let after = logs.pieces(log, EACH_END, 1).await.unwrap();
    assert_eq!(after[0].at, total - EACH_END);
    db.remove().await;
}

#[tokio::test]
async fn the_middle_of_a_long_output_is_left_out_and_an_old_one_is_removed() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let logs = PostgresStepLogs::new(db.pool.clone());
    let run = Uuid::new_v4();
    let begun = logs.begin(&new_try(run, "c1", false)).await.unwrap();
    let text = "x".repeat(PIECE);
    let all = 2 * (KEPT_FIRST + KEPT_LAST);
    let mut at = 0;
    while at < all {
        logs.write(begun.log, &batch(at, &text)).await.unwrap();
        at += PIECE as u64;
    }
    logs.write(begun.log, &end(all)).await.unwrap();

    let kept = logs.find(&tenant(), run, begun.log).await.unwrap().unwrap();
    assert_eq!(kept.left_out, KEPT_FIRST + KEPT_LAST);
    let after = logs.pieces(begun.log, KEPT_FIRST, PIECE).await.unwrap();
    assert_eq!(after[0].at, all - KEPT_LAST);

    assert_eq!(logs.sweep(Utc::now()).await.unwrap(), 0);
    let later = Utc::now() + chrono::Duration::days(KEPT_DAYS + 1);
    assert_eq!(logs.sweep(later).await.unwrap(), 1);
    assert_eq!(logs.sweep(later).await.unwrap(), 0);
    let kept = logs.find(&tenant(), run, begun.log).await.unwrap().unwrap();
    assert!(kept.expired);
    assert!(logs.pieces(begun.log, 0, PIECE).await.unwrap().is_empty());
    db.remove().await;
}

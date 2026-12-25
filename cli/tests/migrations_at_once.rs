// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Two orchestrator processes that start at once both apply the database
//! migrations. They must not both apply one: the second must wait for the
//! first, find the migrations applied, and carry on.
//!
//! The deployment reaches PostgreSQL through PgBouncer in transaction
//! pooling mode, where a lock a session takes does not stay with the client
//! that took it. So these tests go through a PgBouncer in that mode, with one
//! server connection: CI runs one and sets `AEGIS_TEST_PGBOUNCER_URL` to it,
//! beside `AEGIS_TEST_POSTGRES_URL` for the PostgreSQL behind it. Without
//! them the tests do nothing and say so; in CI they fail instead.

use aegis_orchestrator::daemon::migrations::{
    apply_migrations, apply_migrations_waiting_at_most, refused_in_a_transaction, MigrationError,
    DROPPED_BY_MIGRATION_1, MIGRATOR,
};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};

fn url(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var_os("CI").is_some() => {
            panic!("{name} is not set; in CI these tests must reach PostgreSQL through PgBouncer")
        }
        _ => {
            eprintln!("skipped: {name} is not set");
            None
        }
    }
}

/// A pool on `database` through PgBouncer, as an orchestrator process has.
async fn process_pool(bouncer: &str, database: &str) -> PgPool {
    let options = bouncer
        .parse::<PgConnectOptions>()
        .expect("the PgBouncer URL parses")
        .database(database);
    PgPoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await
        .expect("connect through PgBouncer")
}

/// Two processes start at once on a new database, each applying the
/// migrations. Both carry on, and every migration is applied once.
#[tokio::test]
async fn two_processes_that_migrate_at_once_both_carry_on() {
    let (Some(postgres), Some(bouncer)) = (
        url("AEGIS_TEST_POSTGRES_URL"),
        url("AEGIS_TEST_PGBOUNCER_URL"),
    ) else {
        return;
    };
    let server = PgPoolOptions::new()
        .max_connections(1)
        .connect(&postgres)
        .await
        .expect("connect to the test PostgreSQL");

    let total = MIGRATOR.iter().count() as i64;
    let mut failures = Vec::new();
    for round in 0..3 {
        let name = format!("aegis_migrate_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let (a, b) = tokio::join!(process_pool(&bouncer, &name), process_pool(&bouncer, &name));
        let (first, second) = tokio::join!(apply_migrations(&a), apply_migrations(&b));
        for (which, result) in [("first", first), ("second", second)] {
            if let Err(e) = result {
                failures.push(format!("round {round}, {which} process: {e}"));
            }
        }
        let applied: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations")
            .fetch_one(&a)
            .await
            .unwrap_or(-1);
        if applied != total {
            failures.push(format!(
                "round {round}: {applied} migrations recorded, {total} shipped"
            ));
        }
        a.close().await;
        b.close().await;
        sqlx::query(&format!("DROP DATABASE {name} WITH (FORCE)"))
            .execute(&server)
            .await
            .expect("drop the test database");
    }
    assert!(
        failures.is_empty(),
        "two processes that migrated at once did not both carry on: {failures:?}"
    );
}

/// Creates a database on the test PostgreSQL and connects to it: the server,
/// the new database's name, and a pool on it.
async fn new_database(postgres: &str) -> (PgPool, String, PgPool) {
    let server = PgPoolOptions::new()
        .max_connections(1)
        .connect(postgres)
        .await
        .expect("connect to the test PostgreSQL");
    let name = format!("aegis_migrate_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&server)
        .await
        .expect("create the test database");
    let options = postgres
        .parse::<PgConnectOptions>()
        .expect("the PostgreSQL URL parses")
        .database(&name);
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("connect to the test database");
    (server, name, pool)
}

async fn drop_database(server: PgPool, name: &str, pool: PgPool) {
    pool.close().await;
    sqlx::query(&format!("DROP DATABASE {name} WITH (FORCE)"))
        .execute(&server)
        .await
        .expect("drop the test database");
}

/// What a start says when migration 1 would drop a table that holds data.
const NO_RECORD: &str = "no record that migration 1 was applied";

/// zaru ITEM-1460: `001_initial.sql` drops the core tables before it creates
/// them. A migrated database whose `_sqlx_migrations` was emptied is refused
/// with a sentence saying so, and keeps its rows.
#[tokio::test]
async fn a_database_that_lost_its_migration_record_is_refused_and_keeps_its_rows() {
    let Some(postgres) = url("AEGIS_TEST_POSTGRES_URL") else {
        return;
    };
    let (server, name, pool) = new_database(&postgres).await;
    apply_migrations(&pool).await.expect("the first start");
    let count = "SELECT count(*) FROM tenants";
    let before: i64 = sqlx::query_scalar(count).fetch_one(&pool).await.unwrap();
    sqlx::query("TRUNCATE _sqlx_migrations")
        .execute(&pool)
        .await
        .unwrap();

    let again = apply_migrations(&pool).await.map_err(|e| e.to_string());
    let after: i64 = sqlx::query_scalar(count)
        .fetch_one(&pool)
        .await
        .unwrap_or(-1);
    drop_database(server, &name, pool).await;

    assert!(before > 0, "the migrations seed tenants");
    assert_eq!(after, before, "tenants were lost: {again:?}");
    assert!(
        matches!(&again, Err(e) if e.contains(NO_RECORD) && e.contains("tenants")),
        "the start does not say why it refused: {again:?}"
    );
}

/// The same, where nothing later in migration 1 fails: a database holding
/// only a core table and no `_sqlx_migrations`, as a partial restore leaves.
#[tokio::test]
async fn a_core_table_with_a_row_is_never_dropped() {
    let Some(postgres) = url("AEGIS_TEST_POSTGRES_URL") else {
        return;
    };
    let (server, name, pool) = new_database(&postgres).await;
    sqlx::query("CREATE TABLE tenants (slug TEXT PRIMARY KEY)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO tenants (slug) VALUES ('kept')")
        .execute(&pool)
        .await
        .unwrap();

    let started = apply_migrations(&pool).await.map_err(|e| e.to_string());
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM tenants WHERE slug = 'kept'")
        .fetch_one(&pool)
        .await
        .unwrap_or(-1);
    drop_database(server, &name, pool).await;

    assert_eq!(kept, 1, "the tenant was dropped: {started:?}");
    assert!(
        matches!(&started, Err(e) if e.contains(NO_RECORD)),
        "the start does not say why it refused: {started:?}"
    );
}

/// A release may bring a migration numbered below one that is applied
/// already, as 138 after 140 (zaru ITEM-2054): the next start applies it,
/// once, and none of the others again.
#[tokio::test]
async fn a_migration_numbered_below_an_applied_one_is_applied() {
    let Some(postgres) = url("AEGIS_TEST_POSTGRES_URL") else {
        return;
    };
    let (server, name, pool) = new_database(&postgres).await;
    apply_migrations(&pool).await.expect("the first start");
    // The database as a release without migration 138 leaves it.
    sqlx::query("DROP TABLE workflow_starts")
        .execute(&pool)
        .await
        .unwrap();
    let forgotten = sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 138")
        .execute(&pool)
        .await
        .unwrap()
        .rows_affected();
    let later: i64 =
        sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version >= 140")
            .fetch_one(&pool)
            .await
            .unwrap();

    let again = apply_migrations(&pool).await.map_err(|e| e.to_string());
    let recorded: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .unwrap_or(-1);
    let made: bool = sqlx::query_scalar("SELECT to_regclass('workflow_starts') IS NOT NULL")
        .fetch_one(&pool)
        .await
        .unwrap_or(false);
    drop_database(server, &name, pool).await;

    assert_eq!(forgotten, 1, "migration 138 was recorded");
    assert!(later > 0, "migration 140 or a later one is recorded");
    assert_eq!(again, Ok(()));
    assert_eq!(recorded, MIGRATOR.iter().count() as i64);
    assert!(made, "migration 138 made its table again");
}

/// An empty core table holds nothing to lose, so the start goes on.
#[tokio::test]
async fn an_empty_core_table_does_not_stop_the_first_start() {
    let Some(postgres) = url("AEGIS_TEST_POSTGRES_URL") else {
        return;
    };
    let (server, name, pool) = new_database(&postgres).await;
    sqlx::query("CREATE TABLE tenants (slug TEXT PRIMARY KEY)")
        .execute(&pool)
        .await
        .unwrap();
    let started = apply_migrations(&pool).await.map_err(|e| e.to_string());
    drop_database(server, &name, pool).await;
    assert_eq!(started, Ok(()));
}

/// The tables the start checks are the ones migration 1 drops, in its order.
#[test]
fn the_tables_checked_are_the_ones_migration_1_drops() {
    let first = MIGRATOR
        .iter()
        .find(|m| m.version == 1)
        .expect("migration 1 is shipped");
    let dropped: Vec<&str> = first
        .sql
        .lines()
        .filter_map(|line| line.strip_prefix("DROP TABLE IF EXISTS "))
        .filter_map(|rest| rest.split_whitespace().next())
        .collect();
    assert_eq!(dropped, DROPPED_BY_MIGRATION_1);
}

/// Every migration is applied inside one transaction (so that one lock
/// holds for every process). PostgreSQL refuses some statements inside a
/// transaction block; a migration holding one would fail at every start.
#[test]
fn no_migration_holds_a_statement_refused_inside_a_transaction() {
    let refused: Vec<String> = MIGRATOR
        .iter()
        .filter_map(|m| {
            refused_in_a_transaction(&m.sql)
                .map(|statement| format!("{} {}: {statement}", m.version, m.description))
        })
        .collect();
    assert!(
        refused.is_empty(),
        "these migrations hold a statement PostgreSQL refuses inside a transaction, and every \
         migration is applied inside one: {refused:?}. Do the work another way (a plain \
         CREATE INDEX; a new enum value in a migration of its own, used only by a later \
         migration's release) or apply it outside the migrations"
    );
}

/// The check above catches each statement it is meant to, whatever its
/// case and spacing, and ignores one written only in a comment.
#[test]
fn the_statement_check_catches_what_postgresql_refuses_in_a_transaction() {
    for sql in [
        "CREATE INDEX CONCURRENTLY idx ON t (c);",
        "create unique index  concurrently idx on t (c);",
        "DROP INDEX CONCURRENTLY idx;",
        "REINDEX INDEX CONCURRENTLY idx;",
        "VACUUM t;",
        "vacuum analyze t;",
        "CREATE DATABASE other;",
        "DROP DATABASE other;",
        "ALTER SYSTEM SET work_mem = '64MB';",
        "CREATE TABLESPACE fast LOCATION '/x';",
        "ALTER TYPE status ADD VALUE 'new';",
        "alter type status add value if not exists 'new' after 'old';",
    ] {
        assert!(
            refused_in_a_transaction(sql).is_some(),
            "the check missed a statement refused in a transaction: {sql}"
        );
    }
    for sql in [
        "CREATE INDEX idx ON t (c);",
        "-- CREATE INDEX CONCURRENTLY is not used here\nCREATE INDEX idx ON t (c);",
        "/* VACUUM later */ CREATE TABLE t (c int);",
        "ALTER TABLE t ADD COLUMN vacuumed boolean;",
        "INSERT INTO notes VALUES ('run vacuum at night');",
    ] {
        assert!(
            refused_in_a_transaction(sql).is_none(),
            "the check refused a statement PostgreSQL accepts in a transaction: {sql}"
        );
    }
}

/// A process that waits for another applying migrations waits no longer
/// than it is given, then fails with a sentence saying so, and applies
/// nothing.
#[tokio::test]
async fn a_process_waits_a_stated_time_for_another_that_is_migrating() {
    let Some(postgres) = url("AEGIS_TEST_POSTGRES_URL") else {
        return;
    };
    let server = PgPoolOptions::new()
        .max_connections(1)
        .connect(&postgres)
        .await
        .expect("connect to the test PostgreSQL");
    let name = format!("aegis_migrate_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&server)
        .await
        .expect("create the test database");
    let options = postgres
        .parse::<PgConnectOptions>()
        .unwrap()
        .database(&name);
    let holder = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .unwrap();
    let waiter = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();

    // Another process is applying migrations: it holds the lock.
    let mut other = holder.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(0x6165_6769_736d_6967_i64)
        .execute(&mut *other)
        .await
        .unwrap();

    let started = std::time::Instant::now();
    let waited = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        apply_migrations_waiting_at_most(&waiter, std::time::Duration::from_secs(2)),
    )
    .await;
    let elapsed = started.elapsed();
    other.rollback().await.unwrap();
    let applied: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM information_schema.tables WHERE table_name = '_sqlx_migrations'",
    )
    .fetch_one(&waiter)
    .await
    .unwrap();
    holder.close().await;
    waiter.close().await;
    sqlx::query(&format!("DROP DATABASE {name} WITH (FORCE)"))
        .execute(&server)
        .await
        .unwrap();

    let result = waited.unwrap_or_else(|_| {
        panic!("a process waited {elapsed:?} for another's migrations, past the 2 seconds it was given")
    });
    match result {
        Err(e @ MigrationError::Busy { .. }) => {
            let message = e.to_string();
            assert!(
                message.contains("2 seconds") && message.contains("applied none"),
                "the refusal does not say what happened: {message}"
            );
        }
        other => panic!("a process that waited too long did not fail plainly: {other:?}"),
    }
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "it waited {elapsed:?}"
    );
    assert_eq!(
        applied, 0,
        "a process that stopped waiting applied migrations"
    );
}

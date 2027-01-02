// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Indexes that are built after the start, on a real PostgreSQL with the
//! migrations this binary ships.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.

use std::time::Duration;

use aegis_orchestrator::daemon::later_indexes::{build_missing, BUILD_LOCK_KEY, LATER_INDEXES};
use aegis_orchestrator::daemon::migrations::apply_migrations;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::{Connection, Executor, PgConnection, Postgres, Transaction};

/// The lock on `executions` that every write to it takes.
const AS_A_WRITE: &str = "LOCK TABLE executions IN ROW EXCLUSIVE MODE";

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
    options: PgConnectOptions,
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
        let name = format!("aegis_indexes_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let options: PgConnectOptions = url.parse::<PgConnectOptions>().unwrap().database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .connect_with(options.clone())
            .await
            .expect("connect to the test database");
        apply_migrations(&pool).await.expect("migrations apply");
        Some(Self {
            server,
            name,
            options,
            pool,
        })
    }

    async fn drop(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }

    /// Whether each index can be used; `None` for one that is not there.
    async fn usable(&self) -> Vec<Option<bool>> {
        let mut usable = Vec::new();
        for index in &LATER_INDEXES {
            usable.push(
                sqlx::query_scalar(
                    "SELECT indisvalid FROM pg_index WHERE indexrelid = to_regclass($1)",
                )
                .bind(index.name)
                .fetch_optional(&self.pool)
                .await
                .expect("read the index"),
            );
        }
        usable
    }

    /// A transaction that has written to `executions`, and waited at most five
    /// seconds to do so.
    async fn a_write(&self) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
        let mut write = self.pool.begin().await?;
        write.execute("SET LOCAL lock_timeout = '5s'").await?;
        write.execute(AS_A_WRITE).await?;
        Ok(write)
    }
}

fn names() -> Vec<&'static str> {
    LATER_INDEXES.iter().map(|index| index.name).collect()
}

/// What [`Db::usable`] answers when every index is there and whole.
fn all_usable() -> Vec<Option<bool>> {
    vec![Some(true); LATER_INDEXES.len()]
}

/// The lists of archived runs are read by these.
#[test]
fn the_indexes_of_the_archived_runs_are_among_them() {
    for name in [
        "idx_executions_archived",
        "idx_workflow_executions_archived",
    ] {
        assert!(names().contains(&name), "{name}");
    }
}

#[tokio::test]
async fn the_migrations_leave_the_indexes_to_be_built_after_the_start() {
    let Some(db) = Db::new().await else { return };
    let after_the_migrations = db.usable().await;
    let built = build_missing(&db.pool).await.expect("it is built");
    let after_the_build = db.usable().await;
    let again = build_missing(&db.pool).await.expect("nothing is to do");
    db.drop().await;
    assert_eq!(after_the_migrations, vec![None; LATER_INDEXES.len()]);
    assert_eq!(built, names());
    assert_eq!(after_the_build, all_usable());
    assert!(again.is_empty(), "built twice: {again:?}");
}

/// A build waits for the writes that began before it. One that begins
/// meanwhile does not wait for the build.
#[tokio::test]
async fn a_write_does_not_wait_while_the_index_is_built() {
    let Some(db) = Db::new().await else { return };
    let earlier = db.a_write().await.expect("nothing is in its way");
    let pool = db.pool.clone();
    let build = tokio::spawn(async move { build_missing(&pool).await });
    let mut begun = false;
    for _ in 0..100 {
        begun = db.usable().await[0] == Some(false);
        if begun {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let meanwhile = db.a_write().await;
    let waited = meanwhile.as_ref().err().map(ToString::to_string);
    drop(meanwhile);
    earlier.rollback().await.unwrap();
    let built = build.await.expect("the build's task ends");
    let usable = db.usable().await;
    db.drop().await;
    assert!(begun, "no build began");
    assert_eq!(waited, None);
    assert_eq!(built.expect("it is built"), names());
    assert_eq!(usable, all_usable());
}

/// A build that broke off leaves an index that is kept up and never read. The
/// next start puts a whole one in its place.
#[tokio::test]
async fn a_build_that_broke_off_is_done_again() {
    let Some(db) = Db::new().await else { return };
    let earlier = db.a_write().await.expect("nothing is in its way");
    let mut cut_short = PgConnection::connect_with(&db.options).await.unwrap();
    cut_short
        .execute("SET statement_timeout = '500ms'")
        .await
        .unwrap();
    let create = LATER_INDEXES[0].create();
    let broke_off = cut_short.execute(create.as_str()).await.is_err();
    cut_short.close().await.unwrap();
    earlier.rollback().await.unwrap();
    let left = db.usable().await;
    let built = build_missing(&db.pool).await.expect("it is built");
    let usable = db.usable().await;
    db.drop().await;
    assert!(broke_off);
    assert_eq!(left[0], Some(false));
    assert_eq!(built, names());
    assert_eq!(usable, all_usable());
}

#[tokio::test]
async fn of_several_starts_one_builds() {
    let Some(db) = Db::new().await else { return };
    let mut other = db.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(BUILD_LOCK_KEY)
        .execute(&mut *other)
        .await
        .unwrap();
    let beside = build_missing(&db.pool).await.expect("it leaves the work");
    other.rollback().await.unwrap();
    let after = build_missing(&db.pool).await.expect("it is built");
    db.drop().await;
    assert!(beside.is_empty(), "two build at once: {beside:?}");
    assert_eq!(after, names());
}

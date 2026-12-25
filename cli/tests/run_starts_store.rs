// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Where the starts of runs are kept (zaru ITEM-2054) against a real
//! PostgreSQL, with the migrations this binary ships (138 makes the table).
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.

use aegis_orchestrator_core::domain::run_start::{RunStarts, StartPhase, StartSaid};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::repositories::postgres_run_starts::PostgresRunStarts;
use chrono::{DateTime, Duration, TimeZone, Utc};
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

struct TestDb {
    server: PgPool,
    name: String,
    pool: PgPool,
    starts: PostgresRunStarts,
}

impl TestDb {
    async fn create() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_run_starts_{}", Uuid::new_v4().simple());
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
        MIGRATOR.run(&pool).await.expect("apply the migrations");
        let starts = PostgresRunStarts::new(pool.clone());
        Some(Self {
            server,
            name,
            pool,
            starts,
        })
    }

    async fn remove(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }

    /// What the store holds of `run` for `tenant`.
    async fn of(&self, tenant: &TenantId, run: Uuid) -> Option<StartSaid> {
        let found = self.starts.find(tenant, &[run]).await.unwrap();
        assert!(found.len() <= 1, "one run has two starts");
        found.into_iter().next().map(|(id, said)| {
            assert_eq!(id, run);
            said
        })
    }

    /// `run` last told something at `at`.
    async fn told_at(&self, run: Uuid, at: DateTime<Utc>) {
        let set = sqlx::query("UPDATE workflow_starts SET told_at = $2 WHERE execution_id = $1")
            .bind(run)
            .bind(at)
            .execute(&self.pool)
            .await
            .unwrap();
        assert_eq!(set.rows_affected(), 1);
    }
}

/// `phase` since `minute` past a fixed hour: PostgreSQL keeps microseconds,
/// so a time of the clock would not come back equal.
fn said(phase: StartPhase, minute: u32, files: Option<(u64, u64)>) -> StartSaid {
    StartSaid {
        phase,
        since: Utc.with_ymd_and_hms(2026, 12, 25, 10, minute, 0).unwrap(),
        files,
    }
}

fn tenant(name: &str) -> TenantId {
    TenantId::new(name).unwrap()
}

#[tokio::test]
async fn a_start_is_kept_as_it_was_told_and_only_for_its_tenant() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let (own, other) = (tenant("u-own"), tenant("u-other"));
    let (run, attempt) = (Uuid::new_v4(), Uuid::new_v4());

    let accepted = said(StartPhase::Accepted, 0, None);
    db.starts
        .begin(&own, run, attempt, &accepted)
        .await
        .unwrap();
    assert_eq!(db.of(&own, run).await, Some(accepted));

    for told in [
        said(StartPhase::GettingAccess, 1, None),
        said(StartPhase::CopyingFiles, 2, Some((3, 40))),
        said(StartPhase::Starting, 3, None),
    ] {
        assert!(db.starts.tell(run, attempt, &told).await.unwrap());
        assert_eq!(db.of(&own, run).await, Some(told));
    }

    assert_eq!(db.of(&other, run).await, None, "another tenant reads it");
    assert_eq!(db.of(&own, Uuid::new_v4()).await, None);
    assert!(db.starts.find(&own, &[]).await.unwrap().is_empty());
    db.remove().await;
}

#[tokio::test]
async fn a_later_attempt_takes_the_start_over_and_the_earlier_changes_nothing() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let own = tenant("u-own");
    let (run, first, second) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let copying = said(StartPhase::CopyingFiles, 1, Some((3, 40)));
    let again = said(StartPhase::Accepted, 5, None);

    db.starts
        .begin(&own, run, first, &said(StartPhase::Accepted, 0, None))
        .await
        .unwrap();
    assert!(db.starts.tell(run, first, &copying).await.unwrap());
    db.starts.begin(&own, run, second, &again).await.unwrap();
    assert_eq!(
        db.of(&own, run).await,
        Some(again.clone()),
        "the second attempt still shows the files of the first"
    );

    assert!(!db.starts.tell(run, first, &copying).await.unwrap());
    assert!(!db.starts.end(run, first).await.unwrap());
    assert_eq!(db.of(&own, run).await, Some(again));

    assert!(db.starts.end(run, second).await.unwrap());
    assert_eq!(db.of(&own, run).await, None);
    assert!(!db.starts.end(run, second).await.unwrap());
    db.remove().await;
}

#[tokio::test]
async fn another_tenant_does_not_take_a_start_over() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let (own, other) = (tenant("u-own"), tenant("u-other"));
    let (run, attempt, foreign) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let accepted = said(StartPhase::Accepted, 0, None);
    db.starts
        .begin(&own, run, attempt, &accepted)
        .await
        .unwrap();

    // Whether the store answers this with an error is not what is tested.
    let later = said(StartPhase::Accepted, 9, None);
    let _ = db.starts.begin(&other, run, foreign, &later).await;

    assert_eq!(db.of(&own, run).await, Some(accepted.clone()));
    assert_eq!(db.of(&other, run).await, None);
    assert!(!db.starts.tell(run, foreign, &later).await.unwrap());
    assert!(db.starts.tell(run, attempt, &accepted).await.unwrap());
    db.remove().await;
}

#[tokio::test]
async fn only_the_starts_that_fell_silent_are_taken_and_each_once() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let (own, other) = (tenant("u-own"), tenant("u-other"));
    let (lost, foreign, spoke, alive) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let attempt = Uuid::new_v4();
    let accepted = said(StartPhase::Accepted, 0, None);
    for (tenant, run) in [
        (&own, lost),
        (&other, foreign),
        (&own, spoke),
        (&own, alive),
    ] {
        db.starts
            .begin(tenant, run, attempt, &accepted)
            .await
            .unwrap();
    }
    let hour_ago = Utc::now() - Duration::hours(1);
    for run in [lost, foreign, spoke] {
        db.told_at(run, hour_ago).await;
    }
    // Telling the same again shows that the start's server is alive.
    assert!(db.starts.tell(spoke, attempt, &accepted).await.unwrap());

    let before = Utc::now() - Duration::minutes(30);
    let taken = db.starts.take_silent(before).await.unwrap();
    assert_eq!(taken.len(), 2, "taken: {taken:?}");
    assert!(taken.contains(&(own.clone(), lost)));
    assert!(taken.contains(&(other.clone(), foreign)));
    assert!(db.starts.take_silent(before).await.unwrap().is_empty());

    assert_eq!(db.of(&own, lost).await, None);
    assert_eq!(db.of(&own, spoke).await, Some(accepted.clone()));
    assert_eq!(db.of(&own, alive).await, Some(accepted));
    db.remove().await;
}

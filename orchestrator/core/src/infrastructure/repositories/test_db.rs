// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A PostgreSQL database of a test's own, through PgBouncer
//!
//! The CI harness (`.github/workflows/pipeline.yml`, job Test): a PostgreSQL
//! at `AEGIS_TEST_POSTGRES_URL` and a PgBouncer in transaction pooling mode,
//! as the deployment runs it, at `AEGIS_TEST_PGBOUNCER_URL`. Each test makes
//! a database of its own on the server, reaches it through PgBouncer, and
//! drops it at the end. Without the two variables a test does nothing and
//! says so; in CI it fails instead, so a database test can never pass by
//! not running.
//!
//! Shared by the crate's unit tests and, by `#[path]`, its integration
//! tests: it names nothing of the crate.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure (tests only)
//! - **Purpose:** The database harness of every PostgreSQL test

#![allow(dead_code)]

use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::Executor;

/// The migrations directory, from this crate's manifest.
const MIGRATIONS_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../cli/migrations");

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

/// A test's own database, reached through PgBouncer.
pub struct TestDb {
    pub pool: PgPool,
    server: PgPool,
    name: String,
}

impl TestDb {
    /// An empty database; `None` (said) outside CI without the harness.
    pub async fn empty() -> Option<Self> {
        Self::reached_by("AEGIS_TEST_PGBOUNCER_URL").await
    }

    /// An empty database, its pool through the URL in `variable`.
    async fn reached_by(variable: &str) -> Option<Self> {
        let postgres = url("AEGIS_TEST_POSTGRES_URL")?;
        let through = url(variable)?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&postgres)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_test_{}", uuid::Uuid::new_v4().simple());
        server
            .execute(format!("CREATE DATABASE {name}").as_str())
            .await
            .expect("create the test database");
        let options = through
            .parse::<PgConnectOptions>()
            .expect("the URL parses")
            .database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .expect("connect to the new database");
        Some(Self { pool, server, name })
    }

    /// A database holding every migration, in order.
    pub async fn migrated() -> Option<Self> {
        Some(Self::empty().await?.with_migrations().await)
    }

    /// [`Self::migrated`], reached without PgBouncer: for a test in which one
    /// transaction waits for another, for which the one server connection that
    /// PgBouncer keeps to a database is not enough.
    pub async fn migrated_direct() -> Option<Self> {
        let db = Self::reached_by("AEGIS_TEST_POSTGRES_URL").await?;
        Some(db.with_migrations().await)
    }

    async fn with_migrations(self) -> Self {
        let mut migrations: Vec<_> = std::fs::read_dir(MIGRATIONS_DIR)
            .expect("the migrations")
            .map(|e| e.expect("a migration").path())
            .filter(|p| p.extension().is_some_and(|e| e == "sql"))
            .collect();
        migrations.sort();
        for migration in migrations {
            self.apply(&std::fs::read_to_string(&migration).expect("read a migration"))
                .await
                .unwrap_or_else(|e| panic!("{}: {e}", migration.display()));
        }
        self
    }

    /// Run `sql` (a migration's whole text) in one round trip.
    pub async fn apply(&self, sql: &str) -> Result<(), sqlx::Error> {
        self.pool.execute(sql).await.map(|_| ())
    }

    /// Close the pool and drop the database.
    pub async fn drop(self) {
        self.pool.close().await;
        self.server
            .execute(format!("DROP DATABASE {} WITH (FORCE)", self.name).as_str())
            .await
            .expect("drop the test database");
    }
}

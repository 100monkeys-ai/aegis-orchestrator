// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Applying the database migrations this binary ships.
//!
//! More than one orchestrator process can start at once against one
//! database (the core and the relay coordinator do on every deploy), and
//! each applies the migrations it finds missing. They must be applied by one
//! process at a time: the others wait, then find them applied and carry on.
//!
//! sqlx's own migrator locks with a session-level advisory lock taken in one
//! statement. The deployment reaches PostgreSQL through PgBouncer in
//! transaction pooling mode, where a session lock stays with the server
//! connection that ran the statement, not with the client: the next
//! statement may run on another connection, and another client may be given
//! the connection that holds the lock (advisory locks are re-entrant within
//! a session). So the lock excludes nobody there. A transaction does stay on
//! one server connection until it ends, so all the migrations are applied in
//! one transaction that first takes a transaction-level advisory lock.
//! Each migration still runs in its own savepoint and is recorded with it.
//!
//! A process that finds the lock held waits for it, for at most
//! [`MIGRATION_WAIT`] (five minutes), and then stops with
//! [`MigrationError::Busy`], having applied nothing. Because all the
//! migrations run in one transaction, none may hold a statement PostgreSQL
//! refuses inside one ([`refused_in_a_transaction`]). An index on a table that
//! is written to all the time is therefore built after the start
//! ([`super::later_indexes`]).
//!
//! Migration 1 drops the core tables before it creates them. It is applied,
//! so its text cannot change: sqlx compares each applied migration's checksum
//! with the shipped one and refuses to start when they differ. Instead, a
//! database with no record of migration 1 that holds a row in one of those
//! tables is refused ([`MigrationError::WouldDropData`]).
//!
//! Every process compares what the database records with what it ships at its
//! own start ([`bring_up_to_date`]), by version and checksum: how many are
//! recorded says nothing about which. A shipped migration the database lacks
//! is applied, also one numbered below an applied one. One applied with
//! another text stops the start; the checksum is of the file's bytes, so a
//! changed comment or line end counts. A recorded one this binary does not
//! ship is a later release's: the start names it in a warning and goes on, so
//! that servers can be updated one after another and a release taken back.

use sqlx::error::BoxDynError;
use sqlx::migrate::{MigrateError, Migration, MigrationSource, Migrator};
use sqlx::{PgConnection, PgPool};
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

/// The migrations under `cli/migrations/`, built into the binary.
pub static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// The advisory lock every process takes to apply migrations. Advisory
/// locks are kept per database, so one key serves every database.
const MIGRATION_LOCK_KEY: i64 = 0x6165_6769_736d_6967; // "aegismig"

/// Why migrations were not applied.
#[derive(Debug, thiserror::Error)]
pub enum MigrationError {
    /// Another process held the migration lock for longer than this one
    /// waits.
    #[error(
        "another process has been applying the database migrations for more than {seconds} \
         seconds; this process stopped waiting and applied none"
    )]
    Busy { seconds: u64 },
    /// A migration holds a statement PostgreSQL refuses inside a
    /// transaction block, and every migration is applied inside one.
    #[error(
        "migration {version} holds {statement}, which PostgreSQL refuses inside a transaction; \
         no migration was applied"
    )]
    RefusedInATransaction {
        version: i64,
        statement: &'static str,
    },
    /// Migration 1 is not recorded as applied, and a table it drops holds
    /// data (zaru ITEM-1460).
    #[error(
        "the table {table} holds data, but this database has no record that migration 1 was \
         applied, and migration 1 drops that table; no migration was applied. Restore \
         _sqlx_migrations before starting again"
    )]
    WouldDropData { table: &'static str },
    /// Migrations are recorded with another checksum than the shipped ones.
    #[error(
        "migrations {versions:?} were applied to this database with another text than this \
         release ships; none was applied now. Ship the text that was applied, and make the \
         change in a new migration"
    )]
    Changed { versions: Vec<i64> },
    #[error(transparent)]
    Migrate(#[from] MigrateError),
}

/// The tables migration 1 (`001_initial.sql`) drops before it creates them.
pub const DROPPED_BY_MIGRATION_1: [&str; 7] = [
    "workflow_executions",
    "workflows",
    "executions",
    "agents",
    "volumes",
    "workflow_definitions",
    "tenants",
];

/// The first table migration 1 would drop with a row in it, on a database
/// that does not record migration 1 as applied.
async fn data_migration_1_would_drop(
    conn: &mut PgConnection,
) -> Result<Option<&'static str>, sqlx::Error> {
    if table_exists(conn, "_sqlx_migrations").await? {
        let recorded: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = 1)")
                .fetch_one(&mut *conn)
                .await?;
        if recorded {
            return Ok(None);
        }
    }
    for table in DROPPED_BY_MIGRATION_1 {
        if !table_exists(conn, table).await? {
            continue;
        }
        let holds_a_row: bool =
            sqlx::query_scalar(&format!("SELECT EXISTS (SELECT 1 FROM {table})"))
                .fetch_one(&mut *conn)
                .await?;
        if holds_a_row {
            return Ok(Some(table));
        }
    }
    Ok(None)
}

/// Whether `table` is found on the search path, as a DROP would find it.
async fn table_exists(conn: &mut PgConnection, table: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(table)
        .fetch_one(&mut *conn)
        .await
}

/// How long a process waits for another that is applying migrations.
pub const MIGRATION_WAIT: std::time::Duration = std::time::Duration::from_secs(300);

/// A statement PostgreSQL refuses inside a transaction block, when `sql`
/// holds one: its name. Comments and quoted text are not read.
///
/// Every migration is applied inside one transaction, so a migration
/// holding such a statement would fail at every start.
pub fn refused_in_a_transaction(sql: &str) -> Option<&'static str> {
    let code = without_comments_or_quotes(sql).to_ascii_lowercase();
    for statement in code.split(';') {
        let words: Vec<&str> = statement.split_whitespace().collect();
        let starts = |prefix: &[&str]| words.starts_with(prefix);
        let refused = if starts(&["vacuum"]) {
            Some("VACUUM")
        } else if starts(&["create", "database"]) || starts(&["drop", "database"]) {
            Some("CREATE or DROP DATABASE")
        } else if starts(&["create", "tablespace"]) || starts(&["drop", "tablespace"]) {
            Some("CREATE or DROP TABLESPACE")
        } else if starts(&["alter", "system"]) {
            Some("ALTER SYSTEM")
        } else if (starts(&["create"]) || starts(&["drop"]) || starts(&["reindex"]))
            && words.contains(&"concurrently")
        {
            Some("an index statement with CONCURRENTLY")
        } else if starts(&["alter", "type"])
            && words.windows(2).any(|pair| pair == ["add", "value"])
        {
            Some("ALTER TYPE ... ADD VALUE")
        } else {
            None
        };
        if refused.is_some() {
            return refused;
        }
    }
    None
}

/// `sql` with its `--` and `/* */` comments and its quoted text replaced
/// by spaces, so a word inside them is not taken for a statement.
fn without_comments_or_quotes(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '-' if chars.peek() == Some(&'-') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
                out.push('\n');
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut last = ' ';
                for c in chars.by_ref() {
                    if last == '*' && c == '/' {
                        break;
                    }
                    last = c;
                }
                out.push(' ');
            }
            '\'' | '"' => {
                for d in chars.by_ref() {
                    if d == c {
                        break;
                    }
                }
                out.push(' ');
            }
            _ => out.push(c),
        }
    }
    out
}

/// What a database records of the migrations, against the shipped ones.
#[derive(Debug, Default)]
pub struct MigrationStatus {
    /// How many are recorded as this binary ships them.
    pub applied: usize,
    /// Shipped, and not recorded as finished.
    pub pending: Vec<i64>,
    /// Recorded with another text than the shipped one.
    pub changed: Vec<i64>,
    /// Recorded, and not shipped: a later release's.
    pub unknown: Vec<i64>,
}

/// Read the [`MigrationStatus`] of the database. It changes nothing.
pub async fn migration_status(pool: &PgPool) -> Result<MigrationStatus, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    let mut recorded: BTreeMap<i64, (Vec<u8>, bool)> = BTreeMap::new();
    if table_exists(&mut conn, "_sqlx_migrations").await? {
        let rows: Vec<(i64, Vec<u8>, bool)> =
            sqlx::query_as("SELECT version, checksum, success FROM _sqlx_migrations")
                .fetch_all(&mut *conn)
                .await?;
        for (version, checksum, success) in rows {
            recorded.insert(version, (checksum, success));
        }
    }
    let mut status = MigrationStatus::default();
    for shipped in MIGRATOR.iter() {
        match recorded.remove(&shipped.version) {
            Some((checksum, true)) if checksum == *shipped.checksum => status.applied += 1,
            Some((_, true)) => status.changed.push(shipped.version),
            _ => status.pending.push(shipped.version),
        }
    }
    status.unknown = recorded.into_keys().collect();
    Ok(status)
}

/// Bring the database up to what this binary ships, or refuse. The answer is
/// the status found before anything was applied.
pub async fn bring_up_to_date(pool: &PgPool) -> Result<MigrationStatus, MigrationError> {
    let status = migration_status(pool).await.map_err(MigrateError::from)?;
    if !status.changed.is_empty() {
        return Err(MigrationError::Changed {
            versions: status.changed,
        });
    }
    if !status.unknown.is_empty() {
        tracing::warn!(
            versions = ?status.unknown,
            "The database holds migrations this release does not know: a later release has \
             migrated it. Starting all the same"
        );
    }
    if !status.pending.is_empty() {
        tracing::info!(versions = ?status.pending, "Applying pending migrations");
        apply_migrations(pool).await?;
    }
    Ok(status)
}

/// Apply every migration the database does not have yet, one process at a
/// time, waiting at most `MIGRATION_WAIT` for another.
pub async fn apply_migrations(pool: &PgPool) -> Result<(), MigrationError> {
    apply_migrations_waiting_at_most(pool, MIGRATION_WAIT).await
}

/// As [`apply_migrations`], waiting at most `wait` for another process.
/// A process that stops waiting returns [`MigrationError::Busy`] and has
/// applied nothing.
pub async fn apply_migrations_waiting_at_most(
    pool: &PgPool,
    wait: std::time::Duration,
) -> Result<(), MigrationError> {
    if let Some((version, statement)) = MIGRATOR
        .iter()
        .find_map(|m| refused_in_a_transaction(&m.sql).map(|s| (m.version, s)))
    {
        return Err(MigrationError::RefusedInATransaction { version, statement });
    }
    let mut tx = pool.begin().await.map_err(MigrateError::from)?;
    // PostgreSQL's lock timeout bounds the wait for the advisory lock. It
    // is set for this transaction only, and lifted once the lock is held,
    // so the migrations' own statements are not bounded by it.
    sqlx::query(&format!(
        "SET LOCAL lock_timeout = {}",
        wait.as_millis().max(1)
    ))
    .execute(&mut *tx)
    .await
    .map_err(MigrateError::from)?;
    let locked = sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(MIGRATION_LOCK_KEY)
        .execute(&mut *tx)
        .await;
    match locked {
        Ok(_) => {}
        Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("55P03") => {
            return Err(MigrationError::Busy {
                seconds: wait.as_secs(),
            });
        }
        Err(e) => return Err(MigrateError::from(e).into()),
    }
    sqlx::query("SET LOCAL lock_timeout = 0")
        .execute(&mut *tx)
        .await
        .map_err(MigrateError::from)?;
    if let Some(table) = data_migration_1_would_drop(&mut tx)
        .await
        .map_err(MigrateError::from)?
    {
        return Err(MigrationError::WouldDropData { table });
    }
    // The lock above holds for the whole transaction; sqlx's own lock would
    // be a second, session-level one.
    let mut migrator = Migrator::new(Shipped).await?;
    migrator.set_locking(false);
    // A later release's migrations are named by `bring_up_to_date`; they do
    // not keep this one from applying its own.
    migrator.set_ignore_missing(true);
    migrator.run_direct(&mut *tx).await?;
    tx.commit().await.map_err(MigrateError::from)?;
    Ok(())
}

/// The shipped migrations, as a source for a migrator whose settings can
/// be changed.
#[derive(Debug)]
struct Shipped;

impl MigrationSource<'static> for Shipped {
    fn resolve(self) -> Pin<Box<dyn Future<Output = Result<Vec<Migration>, BoxDynError>> + Send>> {
        Box::pin(async { Ok(MIGRATOR.iter().cloned().collect()) })
    }
}

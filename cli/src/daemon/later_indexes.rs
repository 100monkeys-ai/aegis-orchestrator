// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Indexes that are built after the daemon's start, while writes go on.
//!
//! Every migration runs inside one transaction ([`super::migrations`]), where
//! an index can only be built with a lock that holds up each write to its
//! table until the build, and every migration after it, is done. An index on a
//! table that is written to all the time is therefore none of the migrations.
//! It is built here with `CONCURRENTLY`, once the daemon serves. Until it is
//! there, what would use it reads the table without it.
//!
//! **One process builds.** It holds an advisory lock in a transaction of its
//! own, the kind that PgBouncer keeps with one connection. That transaction
//! reads nothing after it, so the build does not wait for it. A process that
//! finds the lock held leaves the work to the other.
//!
//! **A build that broke off** (the process ended, the connection was lost, a
//! time limit passed) leaves an index that PostgreSQL marks as not valid: it is
//! kept up at every write and never read. The next start drops it, also
//! without holding up a write, and builds it again.

use sqlx::{Executor, PgPool};
use tracing::{error, info};

/// The advisory lock a process holds while it builds.
pub const BUILD_LOCK_KEY: i64 = 0x6165_6769_7369_6478; // "aegisidx"

/// An index that is built after the start.
pub struct LaterIndex {
    pub name: &'static str,
    /// The table, and what of it the index holds.
    pub on: &'static str,
}

impl LaterIndex {
    /// The statement that builds it. PostgreSQL refuses it in a transaction.
    pub fn create(&self) -> String {
        format!(
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS {} ON {}",
            self.name, self.on
        )
    }
}

/// Every such index.
pub const LATER_INDEXES: [LaterIndex; 3] = [
    // The executions of a workflow run, which their stored input names; the
    // column `workflow_execution_id` is never written.
    LaterIndex {
        name: "idx_executions_tenant_input_workflow_run",
        on: "executions (tenant_id, (input ->> 'workflow_execution_id')) \
             WHERE input ->> 'workflow_execution_id' IS NOT NULL",
    },
    // The archived runs of a workspace, the last archived first.
    LaterIndex {
        name: "idx_executions_archived",
        on: "executions (tenant_id, archived_at DESC) WHERE archived_at IS NOT NULL",
    },
    LaterIndex {
        name: "idx_workflow_executions_archived",
        on: "workflow_executions (tenant_id, archived_at DESC) WHERE archived_at IS NOT NULL",
    },
];

/// Build each index that is missing or broke off: the names of those built.
/// None when another process builds. It takes two connections of `pool`.
pub async fn build_missing(pool: &PgPool) -> Result<Vec<&'static str>, sqlx::Error> {
    let mut alone = pool.begin().await?;
    let is_alone: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
        .bind(BUILD_LOCK_KEY)
        .fetch_one(&mut *alone)
        .await?;
    if !is_alone {
        return Ok(Vec::new());
    }
    let mut built = Vec::new();
    for index in &LATER_INDEXES {
        let valid: Option<bool> = sqlx::query_scalar(
            "SELECT indisvalid FROM pg_index WHERE indexrelid = to_regclass($1)",
        )
        .bind(index.name)
        .fetch_optional(pool)
        .await?;
        match valid {
            Some(true) => continue,
            Some(false) if is_being_built(pool, index).await? => continue,
            Some(false) => {
                info!(
                    index = index.name,
                    "Dropping an index whose build broke off"
                );
                let remove = format!("DROP INDEX CONCURRENTLY IF EXISTS {}", index.name);
                pool.execute(remove.as_str()).await?;
            }
            None => {}
        }
        info!(index = index.name, "Building an index while writes go on");
        // Sent as it is, so that it runs outside every transaction.
        pool.execute(index.create().as_str()).await?;
        built.push(index.name);
    }
    alone.rollback().await?;
    Ok(built)
}

/// Whether the server still builds `index` for a process that is gone.
async fn is_being_built(pool: &PgPool, index: &LaterIndex) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_stat_progress_create_index \
         WHERE index_relid = to_regclass($1))",
    )
    .bind(index.name)
    .fetch_one(pool)
    .await
}

/// [`build_missing`] beside a daemon that serves. A build that fails is logged,
/// and the next start does it again.
pub async fn build_after_start(pool: &PgPool) {
    match build_missing(pool).await {
        Ok(built) => info!(built = built.len(), "The later indexes were looked after"),
        Err(error) => error!(
            %error,
            "An index could not be built; the daemon serves without it, and the next start tries again"
        ),
    }
}

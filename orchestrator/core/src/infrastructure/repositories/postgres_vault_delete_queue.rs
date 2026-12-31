// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The pending vault deletes in PostgreSQL (migration 077; ADR-164, Update
//! of 2026-12-10): written by the transaction that deletes the owning
//! record ([`enqueue`]), claimed with `FOR UPDATE SKIP LOCKED` by any
//! node's drain.

use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::application::vault_delete_outbox::{PendingVaultDelete, VaultDeleteQueue, LATE_WRITE};

pub const ENQUEUE_SQL: &str = "INSERT INTO pending_vault_deletes (mount, path, prefix) \
     VALUES ($1, $2, $3) ON CONFLICT (mount, path, prefix) DO NOTHING";

/// Due rows no live claim holds, taken for this node for the lease. The
/// inner SELECT skips the rows another claim has locked, so two concurrent
/// claims never return the same row.
pub const CLAIM_SQL: &str = "UPDATE pending_vault_deletes p \
     SET claimed_by = $1, claimed_until = $2 + make_interval(secs => $4), attempts = p.attempts + 1 \
     FROM (SELECT id FROM pending_vault_deletes \
           WHERE next_attempt_at <= $2 AND (claimed_until IS NULL OR claimed_until < $2) \
           ORDER BY next_attempt_at, enqueued_at LIMIT $3 FOR UPDATE SKIP LOCKED) due \
     WHERE p.id = due.id \
     RETURNING p.id, p.mount, p.path, p.prefix, p.attempts - 1 AS attempts, p.late_until";

/// This node's claim on one row, for the lease again. No row when another
/// node has claimed it since, or it is done.
pub const RENEW_SQL: &str = "UPDATE pending_vault_deletes \
     SET claimed_until = $3 + make_interval(secs => $4) \
     WHERE id = $1 AND claimed_by = $2";

/// Asked in the same statement whether a write may still come: that can be
/// learned while the delete is done.
pub const COMPLETE_SQL: &str = "DELETE FROM pending_vault_deletes \
     WHERE id = $1 AND (late_until IS NULL OR late_until <= $2)";

pub const RETRY_LATER_SQL: &str = "UPDATE pending_vault_deletes \
     SET claimed_by = NULL, claimed_until = NULL, next_attempt_at = $3, last_error = $2 \
     WHERE id = $1";

/// Owe the delete of `path` in `mount` (every entry under it when
/// `prefix`), in the caller's transaction.
pub async fn enqueue(
    conn: &mut PgConnection,
    mount: &str,
    path: &str,
    prefix: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(ENQUEUE_SQL)
        .bind(mount)
        .bind(path)
        .bind(prefix)
        .execute(conn)
        .await?;
    Ok(())
}

/// [`enqueue`], where a write that was under way may still come for
/// [`LATE_WRITE`]. A delete that is owed there already is kept as long. Only
/// for a path that nothing new is stored at meanwhile: that would go too.
pub async fn enqueue_late(
    conn: &mut PgConnection,
    mount: &str,
    path: &str,
    prefix: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO pending_vault_deletes AS p (mount, path, prefix, late_until) \
         VALUES ($1, $2, $3, now() + make_interval(secs => $4)) \
         ON CONFLICT (mount, path, prefix) DO UPDATE \
         SET late_until = GREATEST(p.late_until, EXCLUDED.late_until)",
    )
    .bind(mount)
    .bind(path)
    .bind(prefix)
    .bind(LATE_WRITE.as_secs_f64())
    .execute(conn)
    .await?;
    Ok(())
}

/// Owe the delete of the one entry at `path` in `mount` from `due` on, in
/// the caller's transaction. `false` when a delete there is already owed.
pub async fn enqueue_from(
    conn: &mut PgConnection,
    mount: &str,
    path: &str,
    due: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let owed = sqlx::query(
        "INSERT INTO pending_vault_deletes (mount, path, prefix, next_attempt_at) \
         VALUES ($1, $2, FALSE, $3) ON CONFLICT (mount, path, prefix) DO NOTHING",
    )
    .bind(mount)
    .bind(path)
    .bind(due)
    .execute(conn)
    .await?;
    Ok(owed.rows_affected() == 1)
}

/// Take back the delete owed at `path` in `mount`, in the caller's
/// transaction. `false` when none is owed or a drain has claimed it: the
/// entry may then be gone.
pub async fn take_back(
    conn: &mut PgConnection,
    mount: &str,
    path: &str,
) -> Result<bool, sqlx::Error> {
    let taken = sqlx::query(
        "DELETE FROM pending_vault_deletes \
         WHERE mount = $1 AND path = $2 AND NOT prefix AND attempts = 0",
    )
    .bind(mount)
    .bind(path)
    .execute(conn)
    .await?;
    Ok(taken.rows_affected() == 1)
}

/// The delete owed at `path` in `mount`, if no drain has tried it, is due
/// now.
pub async fn due_now(conn: &mut PgConnection, mount: &str, path: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE pending_vault_deletes SET next_attempt_at = now() \
         WHERE mount = $1 AND path = $2 AND NOT prefix AND attempts = 0",
    )
    .bind(mount)
    .bind(path)
    .execute(conn)
    .await?;
    Ok(())
}

pub struct PgVaultDeleteQueue {
    pool: PgPool,
}

impl PgVaultDeleteQueue {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl VaultDeleteQueue for PgVaultDeleteQueue {
    async fn claim(
        &self,
        node: &str,
        limit: i64,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Vec<PendingVaultDelete>> {
        let rows = sqlx::query(CLAIM_SQL)
            .bind(node)
            .bind(now)
            .bind(limit)
            .bind(lease.as_secs_f64())
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .iter()
            .map(|r| PendingVaultDelete {
                id: r.get("id"),
                mount: r.get("mount"),
                path: r.get("path"),
                prefix: r.get("prefix"),
                attempts: r.get("attempts"),
                late_until: r.get("late_until"),
            })
            .collect())
    }

    async fn renew(
        &self,
        id: Uuid,
        node: &str,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let renewed = sqlx::query(RENEW_SQL)
            .bind(id)
            .bind(node)
            .bind(now)
            .bind(lease.as_secs_f64())
            .execute(&self.pool)
            .await?;
        Ok(renewed.rows_affected() == 1)
    }

    async fn complete(&self, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<bool> {
        let removed = sqlx::query(COMPLETE_SQL)
            .bind(id)
            .bind(now)
            .execute(&self.pool)
            .await?;
        Ok(removed.rows_affected() == 1)
    }

    async fn retry_later(&self, id: Uuid, error: &str, next: DateTime<Utc>) -> anyhow::Result<()> {
        sqlx::query(RETRY_LATER_SQL)
            .bind(id)
            .bind(error)
            .bind(next)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

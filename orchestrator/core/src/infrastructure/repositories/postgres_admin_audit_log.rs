// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! [`AuditLogReader`] over `admin_audit_log` (migration 003).

use async_trait::async_trait;
use sqlx::postgres::PgPool;
use sqlx::Row;

use crate::domain::admin_audit_log::{
    AuditLogEntry, AuditLogQuery, AuditLogReader, HIDDEN_SECRET_PATH,
};
use crate::domain::repository::RepositoryError;

pub struct PostgresAuditLogReader {
    pool: PgPool,
}

impl PostgresAuditLogReader {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl AuditLogReader for PostgresAuditLogReader {
    async fn read(&self, query: &AuditLogQuery) -> Result<Vec<AuditLogEntry>, RepositoryError> {
        // A text filter has no index: a search that finds little reads the
        // whole log, so it is given a bounded time.
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET LOCAL statement_timeout = '10s'")
            .execute(&mut *tx)
            .await?;
        let rows = sqlx::query(
            "WITH entries AS ( \
                 SELECT id, actor_id, action, \
                        CASE WHEN $1::boolean AND target_resource LIKE 'secret:%' \
                             THEN $2::text ELSE target_resource END AS target_resource, \
                        before_state, after_state, created_at \
                 FROM admin_audit_log \
             ) \
             SELECT id, actor_id, action, target_resource, before_state, after_state, created_at \
             FROM entries \
             WHERE ($3::text IS NULL OR strpos(actor_id, $3) > 0) \
               AND ($4::text IS NULL OR strpos(action, $4) > 0) \
               AND ($5::text IS NULL OR strpos(target_resource, $5) > 0) \
               AND ($6::timestamptz IS NULL OR created_at >= $6) \
               AND ($7::timestamptz IS NULL OR created_at < $7) \
             ORDER BY created_at DESC, id DESC \
             LIMIT $8 OFFSET $9",
        )
        .bind(query.hide_secret_paths)
        .bind(HIDDEN_SECRET_PATH)
        .bind(&query.actor)
        .bind(&query.action)
        .bind(&query.target)
        .bind(query.from)
        .bind(query.before)
        .bind(query.limit)
        .bind(query.offset)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        rows.iter()
            .map(|row| {
                Ok(AuditLogEntry {
                    id: row.try_get("id")?,
                    actor_id: row.try_get("actor_id")?,
                    action: row.try_get("action")?,
                    target_resource: row.try_get("target_resource")?,
                    before_state: row.try_get("before_state")?,
                    after_state: row.try_get("after_state")?,
                    created_at: row.try_get("created_at")?,
                })
            })
            .collect::<Result<Vec<_>, sqlx::Error>>()
            .map_err(RepositoryError::from)
    }
}

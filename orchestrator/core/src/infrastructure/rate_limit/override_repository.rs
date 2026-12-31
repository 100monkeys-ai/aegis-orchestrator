// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Rate Limit Override Repository (ADR-072)
//!
//! CRUD operations for the `rate_limit_overrides` table, plus current-usage
//! queries against `rate_limit_counters`.  Used by the admin HTTP endpoints
//! at `/v1/admin/rate-limits/overrides` and `/v1/admin/rate-limits/usage`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::infrastructure::admin_audit::append_admin_audit;

// ── Row Types ────────────────────────────────────────────────────────────────

/// A single row from `rate_limit_overrides`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RateLimitOverrideRow {
    pub id: Uuid,
    pub tenant_id: Option<String>,
    pub user_id: Option<String>,
    pub resource_type: String,
    pub bucket: String,
    pub limit_value: i64,
    pub burst_value: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A single row from `rate_limit_counters` (current usage snapshot).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageRow {
    pub scope_type: String,
    pub scope_id: String,
    pub resource_type: String,
    pub bucket: String,
    pub window_start: DateTime<Utc>,
    pub counter: i64,
}

/// One resource and bucket's counters summed over a window
/// ([`RateLimitOverrideRepository::window_usage`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowUsage {
    pub resource_type: String,
    pub bucket: String,
    /// The sum of `counter` over the rows inside the window.
    pub total: i64,
    /// The oldest `window_start` among those rows.
    pub oldest_window_start: DateTime<Utc>,
}

// ── Request Types ────────────────────────────────────────────────────────────

/// Body for `POST /v1/admin/rate-limits/overrides`.
#[derive(Debug, Deserialize)]
pub struct CreateOverrideRequest {
    pub tenant_id: Option<String>,
    pub user_id: Option<String>,
    pub resource_type: String,
    pub bucket: String,
    pub limit_value: i64,
    pub burst_value: Option<i64>,
}

/// The `admin_audit_log.action` of setting an override.
const PUT_ACTION: &str = "rate_limit_override.put";

/// The `admin_audit_log.action` of deleting one.
const DELETE_ACTION: &str = "rate_limit_override.delete";

fn audited(row: &RateLimitOverrideRow) -> Result<serde_json::Value, sqlx::Error> {
    serde_json::to_value(row).map_err(|e| sqlx::Error::Encode(Box::new(e)))
}

// ── Repository ───────────────────────────────────────────────────────────────

/// Thin repository around the `rate_limit_overrides` and
/// `rate_limit_counters` tables.
pub struct RateLimitOverrideRepository {
    pool: PgPool,
}

impl RateLimitOverrideRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Map a [`sqlx::postgres::PgRow`] into a [`RateLimitOverrideRow`].
    fn map_override_row(row: &sqlx::postgres::PgRow) -> RateLimitOverrideRow {
        RateLimitOverrideRow {
            id: row.get("id"),
            tenant_id: row.get("tenant_id"),
            user_id: row.get("user_id"),
            resource_type: row.get("resource_type"),
            bucket: row.get("bucket"),
            limit_value: row.get("limit_value"),
            burst_value: row.get("burst_value"),
            created_at: row.get("created_at"),
            updated_at: row.get("updated_at"),
        }
    }

    /// Map a [`sqlx::postgres::PgRow`] into a [`UsageRow`].
    fn map_usage_row(row: &sqlx::postgres::PgRow) -> UsageRow {
        UsageRow {
            scope_type: row.get("scope_type"),
            scope_id: row.get("scope_id"),
            resource_type: row.get("resource_type"),
            bucket: row.get("bucket"),
            window_start: row.get("window_start"),
            counter: row.get("counter"),
        }
    }

    /// List overrides, optionally filtered by `tenant_id` and/or `user_id`.
    pub async fn list(
        &self,
        tenant_id: Option<&str>,
        user_id: Option<&str>,
    ) -> Result<Vec<RateLimitOverrideRow>, sqlx::Error> {
        let rows = sqlx::query(
            r#"
            SELECT id, tenant_id, user_id, resource_type, bucket,
                   limit_value, burst_value, created_at, updated_at
            FROM rate_limit_overrides
            WHERE ($1::text IS NULL OR tenant_id = $1)
              AND ($2::text IS NULL OR user_id = $2)
            ORDER BY created_at DESC
            "#,
        )
        .bind(tenant_id)
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.iter().map(Self::map_override_row).collect())
    }

    /// Insert or update an override for `actor`, with its `admin_audit_log`
    /// row in the same transaction.  The unique constraint is
    /// `(tenant_id, user_id, resource_type, bucket)`, with NULLs
    /// equal (migration 185).
    pub async fn upsert(
        &self,
        req: &CreateOverrideRequest,
        actor: &str,
    ) -> Result<RateLimitOverrideRow, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        // What the change replaces, if the override is there.
        let held = sqlx::query(
            r#"
            SELECT id, tenant_id, user_id, resource_type, bucket,
                   limit_value, burst_value, created_at, updated_at
            FROM rate_limit_overrides
            WHERE tenant_id IS NOT DISTINCT FROM $1
              AND user_id IS NOT DISTINCT FROM $2
              AND resource_type = $3 AND bucket = $4
            FOR UPDATE
            "#,
        )
        .bind(&req.tenant_id)
        .bind(&req.user_id)
        .bind(&req.resource_type)
        .bind(&req.bucket)
        .fetch_optional(&mut *tx)
        .await?;
        let before = held.as_ref().map(Self::map_override_row);
        let row = sqlx::query(
            r#"
            INSERT INTO rate_limit_overrides
                (tenant_id, user_id, resource_type, bucket, limit_value, burst_value)
            VALUES ($1, $2, $3, $4, $5, $6)
            ON CONFLICT (tenant_id, user_id, resource_type, bucket)
            DO UPDATE SET
                limit_value = EXCLUDED.limit_value,
                burst_value = EXCLUDED.burst_value,
                updated_at  = NOW()
            RETURNING id, tenant_id, user_id, resource_type, bucket,
                      limit_value, burst_value, created_at, updated_at
            "#,
        )
        .bind(&req.tenant_id)
        .bind(&req.user_id)
        .bind(&req.resource_type)
        .bind(&req.bucket)
        .bind(req.limit_value)
        .bind(req.burst_value)
        .fetch_one(&mut *tx)
        .await?;
        let row = Self::map_override_row(&row);
        append_admin_audit(
            &mut tx,
            actor,
            PUT_ACTION,
            &format!("rate_limit_override:{}", row.id),
            before.as_ref().map(audited).transpose()?,
            Some(audited(&row)?),
        )
        .await?;
        tx.commit().await?;

        Ok(row)
    }

    /// Delete an override by `id` for `actor`, with its `admin_audit_log` row
    /// in the same transaction.  Returns `true` if a row was actually
    /// removed; when none was, nothing is recorded.
    pub async fn delete(&self, id: Uuid, actor: &str) -> Result<bool, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let removed = sqlx::query(
            "DELETE FROM rate_limit_overrides WHERE id = $1 \
             RETURNING id, tenant_id, user_id, resource_type, bucket, \
                       limit_value, burst_value, created_at, updated_at",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(removed) = removed.as_ref().map(Self::map_override_row) else {
            return Ok(false);
        };
        append_admin_audit(
            &mut tx,
            actor,
            DELETE_ACTION,
            &format!("rate_limit_override:{id}"),
            Some(audited(&removed)?),
            None,
        )
        .await?;
        tx.commit().await?;

        Ok(true)
    }

    /// Return current counter rows for a given scope (e.g. `scope_type = "user"`,
    /// `scope_id = "u-123"`).
    pub async fn get_usage(
        &self,
        scope_type: &str,
        scope_id: &str,
    ) -> Result<Vec<UsageRow>, sqlx::Error> {
        let rows = sqlx::query(
            r#"
            SELECT scope_type, scope_id, resource_type, bucket,
                   window_start, counter
            FROM rate_limit_counters
            WHERE scope_type = $1 AND scope_id = $2
            ORDER BY resource_type, bucket, window_start DESC
            "#,
        )
        .bind(scope_type)
        .bind(scope_id)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.iter().map(Self::map_usage_row).collect())
    }

    /// Sum one scope's counters per resource and bucket, each bucket over
    /// the rows whose `window_start` is at or after that bucket's `since`.
    ///
    /// `windows` pairs a bucket name with its lower bound; a bucket not
    /// named is not read. A resource and bucket with no row inside its
    /// window is absent from the result.
    pub async fn window_usage(
        &self,
        scope_type: &str,
        scope_id: &str,
        windows: &[(String, DateTime<Utc>)],
    ) -> Result<Vec<WindowUsage>, sqlx::Error> {
        let (buckets, since): (Vec<String>, Vec<DateTime<Utc>>) = windows.iter().cloned().unzip();
        let rows = sqlx::query(
            r#"
            SELECT c.resource_type, c.bucket,
                   SUM(c.counter)::BIGINT AS total,
                   MIN(c.window_start) AS oldest_window_start
            FROM rate_limit_counters c
            JOIN UNNEST($3::TEXT[], $4::TIMESTAMPTZ[]) AS w(bucket, since)
              ON c.bucket = w.bucket AND c.window_start >= w.since
            WHERE c.scope_type = $1 AND c.scope_id = $2
            GROUP BY c.resource_type, c.bucket
            "#,
        )
        .bind(scope_type)
        .bind(scope_id)
        .bind(&buckets)
        .bind(&since)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .iter()
            .map(|row| WindowUsage {
                resource_type: row.get("resource_type"),
                bucket: row.get("bucket"),
                total: row.get("total"),
                oldest_window_start: row.get("oldest_window_start"),
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::repositories::test_db::TestDb;

    const MIGRATION: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../cli/migrations/185_one_rate_limit_override_row.sql"
    );

    fn request(tenant: Option<&str>, user: Option<&str>, limit: i64) -> CreateOverrideRequest {
        CreateOverrideRequest {
            tenant_id: tenant.map(str::to_owned),
            user_id: user.map(str::to_owned),
            resource_type: "agent_execution".into(),
            bucket: "monthly".into(),
            limit_value: limit,
            burst_value: None,
        }
    }

    /// The same override saved twice is one row with the second value, for a
    /// tenant (`user_id` NULL) and for a user (`tenant_id` NULL)
    /// (aegis-architecture ITEM-319).
    #[tokio::test]
    async fn an_override_saved_twice_is_one_row_with_the_second_value() {
        let Some(db) = TestDb::migrated().await else {
            return;
        };
        let repo = RateLimitOverrideRepository::new(db.pool.clone());
        for (tenant, user) in [(Some("aegis-system"), None), (None, Some("person-1"))] {
            let save = |limit| {
                let repo = &repo;
                async move { repo.upsert(&request(tenant, user, limit), "op-1").await }
            };
            let first = save(100).await.unwrap();
            let second = save(900).await.unwrap();
            assert_eq!(first.id, second.id, "the second save updates the row");
            let rows = repo.list(tenant, user).await.unwrap();
            assert_eq!(rows.len(), 1, "one row for {tenant:?} {user:?}");
            assert_eq!(rows[0].limit_value, 900);
        }
        db.drop().await;
    }

    /// Migration 185 keeps the newest row of each override the old constraint
    /// let in twice, and touches no other.
    #[tokio::test]
    async fn the_migration_keeps_the_newest_of_two_rows() {
        let Some(db) = TestDb::migrated().await else {
            return;
        };
        db.apply(
            "ALTER TABLE rate_limit_overrides DROP CONSTRAINT rate_limit_overrides_unique;
             ALTER TABLE rate_limit_overrides ADD CONSTRAINT rate_limit_overrides_unique
                 UNIQUE (tenant_id, user_id, resource_type, bucket);
             INSERT INTO rate_limit_overrides
                 (user_id, resource_type, bucket, limit_value, updated_at)
             VALUES ('person-1', 'llm_call', 'daily', 2, NOW()),
                    ('person-1', 'llm_call', 'daily', 1, NOW() - INTERVAL '1 day'),
                    ('person-1', 'llm_call', 'hourly', 3, NOW()),
                    ('person-2', 'llm_call', 'daily', 4, NOW());",
        )
        .await
        .unwrap();

        let migration = std::fs::read_to_string(MIGRATION).expect("read migration 185");
        db.apply(&migration).await.unwrap();

        let repo = RateLimitOverrideRepository::new(db.pool.clone());
        let mut limits: Vec<i64> = repo
            .list(None, None)
            .await
            .unwrap()
            .iter()
            .map(|row| row.limit_value)
            .collect();
        limits.sort_unstable();
        assert_eq!(limits, [2, 3, 4]);
        db.drop().await;
    }
}

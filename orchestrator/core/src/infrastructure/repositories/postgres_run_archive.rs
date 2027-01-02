// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Archived runs in PostgreSQL (migration 228)
//!
//! The state is on the run's own row. A change locks that row, reads whether
//! the run has ended, writes the row and appends its `admin_audit_log` line,
//! in one transaction: neither is written without the other.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::json;
use sqlx::postgres::PgPool;
use sqlx::Row;
use uuid::Uuid;

use crate::domain::repository::RepositoryError;
use crate::domain::run_archive::{
    ArchiveChange, ArchivedRun, RunArchive, RunKind, RunRecord, SetArchived,
};
use crate::domain::tenant::TenantId;

/// Who started a run. A run a workload started names no person.
const STARTED_BY: &str = "CASE WHEN workload_initiator IS NULL THEN initiating_user_sub END";

/// The run's table, the column that names what ran, and what the audit log
/// calls such a run.
fn names(kind: RunKind) -> (&'static str, &'static str, &'static str) {
    match kind {
        RunKind::Agent => ("executions", "agent_id", "execution"),
        RunKind::Workflow => ("workflow_executions", "workflow_id", "workflow-execution"),
    }
}

pub struct PostgresRunArchive {
    pool: PgPool,
}

impl PostgresRunArchive {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl RunArchive for PostgresRunArchive {
    async fn find(
        &self,
        tenant_id: &TenantId,
        kind: RunKind,
        id: Uuid,
    ) -> Result<Option<RunRecord>, RepositoryError> {
        let (table, _, _) = names(kind);
        let row = sqlx::query(&format!(
            "SELECT {STARTED_BY} AS started_by FROM {table} WHERE tenant_id = $1 AND id = $2"
        ))
        .bind(tenant_id.as_str())
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        Ok(Some(RunRecord {
            started_by: row.try_get("started_by")?,
        }))
    }

    async fn set(&self, change: &ArchiveChange) -> Result<SetArchived, RepositoryError> {
        let (table, _, called) = names(change.kind);
        let tenant = change.tenant_id.as_str();
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(&format!(
            "SELECT status, archived_at, archived_by FROM {table} \
             WHERE tenant_id = $1 AND id = $2 FOR UPDATE"
        ))
        .bind(tenant)
        .bind(change.id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(SetArchived::NotFound);
        };
        let archived_at: Option<DateTime<Utc>> = row.try_get("archived_at")?;
        let archived_by: Option<String> = row.try_get("archived_by")?;
        if archived_at.is_some() == change.archive {
            return Ok(SetArchived::Already);
        }
        let status: String = row.try_get("status")?;
        let ended = matches!(status.as_str(), "completed" | "failed" | "cancelled");
        if change.archive && !ended {
            return Ok(SetArchived::NotEnded);
        }
        let at = change.archive.then_some(change.at);
        let by = change.archive.then_some(change.by.as_str());
        sqlx::query(&format!(
            "UPDATE {table} SET archived_at = $3, archived_by = $4 \
             WHERE tenant_id = $1 AND id = $2"
        ))
        .bind(tenant)
        .bind(change.id)
        .bind(at)
        .bind(by)
        .execute(&mut *tx)
        .await?;
        let action = if change.archive {
            "run.archive"
        } else {
            "run.unarchive"
        };
        sqlx::query(
            "INSERT INTO admin_audit_log (actor_id, action, target_resource, before_state, \
             after_state) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(&change.by)
        .bind(action)
        .bind(format!("{called}:{}", change.id))
        .bind(json!({
            "tenant_id": tenant, "archived_at": archived_at, "archived_by": archived_by,
        }))
        .bind(json!({ "tenant_id": tenant, "archived_at": at, "archived_by": by }))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(SetArchived::Done)
    }

    async fn list(
        &self,
        tenant_id: &TenantId,
        kind: RunKind,
        started_by: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<ArchivedRun>, RepositoryError> {
        let (table, target, _) = names(kind);
        let rows = sqlx::query(&format!(
            "SELECT id, {target} AS target_id, status, started_at, {STARTED_BY} AS started_by, \
             archived_at, archived_by FROM {table} \
             WHERE tenant_id = $1 AND archived_at IS NOT NULL \
             AND ($4::text IS NULL OR {STARTED_BY} = $4) \
             ORDER BY archived_at DESC, id LIMIT $2 OFFSET $3"
        ))
        .bind(tenant_id.as_str())
        .bind(limit as i64)
        .bind(offset as i64)
        .bind(started_by)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(ArchivedRun {
                    execution_id: row.try_get("id")?,
                    target_id: row.try_get("target_id")?,
                    status: row.try_get("status")?,
                    started_at: row.try_get("started_at")?,
                    started_by: row.try_get("started_by")?,
                    archived_at: row.try_get("archived_at")?,
                    archived_by: row.try_get("archived_by")?,
                })
            })
            .collect()
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! [`EnrollmentIssueLog`] in `admin_audit_log`, beside the record of every
//! other act: the caller is the actor and the workspace is the target.

use async_trait::async_trait;
use sqlx::postgres::PgPool;

use crate::domain::edge_enrollment::{
    EnrollmentIssue, EnrollmentIssueLog, ENROLLMENT_ISSUE_ACTION,
};
use crate::domain::shared_kernel::TenantId;

pub struct PgEnrollmentIssueLog {
    pool: PgPool,
}

impl PgEnrollmentIssueLog {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

/// `admin_audit_log.target_resource` of a workspace's issues.
fn target(tenant: &TenantId) -> String {
    format!("edge-enrollment:{}", tenant.as_str())
}

#[async_trait]
impl EnrollmentIssueLog for PgEnrollmentIssueLog {
    async fn record(&self, tenant: &TenantId, issue: &EnrollmentIssue) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO admin_audit_log (actor_id, action, target_resource, after_state) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(&issue.issued_by)
        .bind(ENROLLMENT_ISSUE_ACTION)
        .bind(target(tenant))
        .bind(serde_json::to_value(issue)?)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn list(&self, tenant: &TenantId, limit: i64) -> anyhow::Result<Vec<EnrollmentIssue>> {
        let rows: Vec<serde_json::Value> = sqlx::query_scalar(
            "SELECT after_state FROM admin_audit_log \
             WHERE action = $1 AND target_resource = $2 ORDER BY created_at DESC LIMIT $3",
        )
        .bind(ENROLLMENT_ISSUE_ACTION)
        .bind(target(tenant))
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| Ok(serde_json::from_value(row)?))
            .collect()
    }
}

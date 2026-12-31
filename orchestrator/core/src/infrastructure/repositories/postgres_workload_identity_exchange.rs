// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The workload identity's guards and audit in PostgreSQL
//! (AEGIS ADR-164 W3, W7, W8)
//!
//! `(issuer, jti)` pairs are inserted into `workload_identity_subject_jtis`
//! (migration 092), and `(token jti, path, field)` reads into
//! `machine_token_reads` (migration 093), each shared by every core member:
//! the insert that conflicts is the replay, or the second read. Audit rows
//! of exchanges and reads go to `admin_audit_log`.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::PgPool;
use uuid::Uuid;

use crate::domain::machine_read::MachineTokenReadStore;
use crate::domain::repository::RepositoryError;
use crate::domain::workload_identity_exchange::{
    SubjectJtiStore, WorkloadAuditLog, WorkloadAuditRow,
};

/// The replay guard in PostgreSQL.
pub struct PostgresSubjectJtiStore {
    pool: PgPool,
}

impl PostgresSubjectJtiStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl SubjectJtiStore for PostgresSubjectJtiStore {
    async fn claim(
        &self,
        issuer_id: Uuid,
        jti: &str,
        expires_at: DateTime<Utc>,
    ) -> Result<bool, RepositoryError> {
        let inserted = sqlx::query(
            "INSERT INTO workload_identity_subject_jtis (issuer_id, jti, expires_at) \
             VALUES ($1, $2, $3) ON CONFLICT (issuer_id, jti) DO NOTHING",
        )
        .bind(issuer_id)
        .bind(jti)
        .bind(expires_at)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(inserted == 1)
    }

    async fn release(&self, issuer_id: Uuid, jti: &str) -> Result<(), RepositoryError> {
        sqlx::query(
            "DELETE FROM workload_identity_subject_jtis WHERE issuer_id = $1 AND jti = $2",
        )
        .bind(issuer_id)
        .bind(jti)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn delete_expired(&self, now: DateTime<Utc>) -> Result<u64, RepositoryError> {
        Ok(
            sqlx::query("DELETE FROM workload_identity_subject_jtis WHERE expires_at <= $1")
                .bind(now)
                .execute(&self.pool)
                .await?
                .rows_affected(),
        )
    }
}

/// The machine read's once-per-token guard in PostgreSQL.
pub struct PostgresMachineTokenReadStore {
    pool: PgPool,
}

impl PostgresMachineTokenReadStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl MachineTokenReadStore for PostgresMachineTokenReadStore {
    async fn claim(
        &self,
        token_jti: &str,
        path: &str,
        field: &str,
        expires_at: DateTime<Utc>,
    ) -> Result<bool, RepositoryError> {
        let inserted = sqlx::query(
            "INSERT INTO machine_token_reads (token_jti, path, field, expires_at) \
             VALUES ($1, $2, $3, $4) ON CONFLICT (token_jti, path, field) DO NOTHING",
        )
        .bind(token_jti)
        .bind(path)
        .bind(field)
        .bind(expires_at)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(inserted == 1)
    }

    async fn delete_expired(&self, now: DateTime<Utc>) -> Result<u64, RepositoryError> {
        Ok(
            sqlx::query("DELETE FROM machine_token_reads WHERE expires_at <= $1")
                .bind(now)
                .execute(&self.pool)
                .await?
                .rows_affected(),
        )
    }
}

/// Workload identity audit rows in `admin_audit_log`.
pub struct PostgresWorkloadAuditLog {
    pool: PgPool,
}

impl PostgresWorkloadAuditLog {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl WorkloadAuditLog for PostgresWorkloadAuditLog {
    async fn append(&self, row: &WorkloadAuditRow) -> Result<(), RepositoryError> {
        sqlx::query(
            "INSERT INTO admin_audit_log (actor_id, action, target_resource, before_state, \
             after_state) VALUES ($1, $2, $3, NULL, $4)",
        )
        .bind(&row.actor_id)
        .bind(row.action.as_str())
        .bind(&row.target_resource)
        .bind(&row.after_state)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

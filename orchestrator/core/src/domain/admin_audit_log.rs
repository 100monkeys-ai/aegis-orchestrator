// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Reading the audit log (AEGIS ADR-073, clauses 10 and 13)
//!
//! `admin_audit_log` (migration 003) holds one row per act its writers
//! record: an operator's changes, the vault's acts, the workload identities'
//! and others. No writer puts a secret's value, a code or a token in a row.
//! This is its one reader; nothing here changes a row.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::domain::repository::RepositoryError;

/// The `target_resource` answered in place of a platform secret's path to a
/// reader who may not see one (AEGIS ADR-150 V8).
pub const HIDDEN_SECRET_PATH: &str = "secret:(path not shown to this role)";

/// Which entries to read. A text filter names entries that contain it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditLogQuery {
    pub actor: Option<String>,
    pub action: Option<String>,
    pub target: Option<String>,
    /// Entries at this moment or after it.
    pub from: Option<DateTime<Utc>>,
    /// Entries before this moment.
    pub before: Option<DateTime<Utc>>,
    pub limit: i64,
    pub offset: i64,
    /// Answer [`HIDDEN_SECRET_PATH`] for a platform secret's path, and let no
    /// filter find the path.
    pub hide_secret_paths: bool,
}

/// One row of the log.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AuditLogEntry {
    pub id: Uuid,
    pub actor_id: String,
    pub action: String,
    pub target_resource: String,
    pub before_state: Option<Value>,
    pub after_state: Option<Value>,
    pub created_at: DateTime<Utc>,
}

#[async_trait]
pub trait AuditLogReader: Send + Sync {
    /// The entries `query` names, newest first.
    async fn read(&self, query: &AuditLogQuery) -> Result<Vec<AuditLogEntry>, RepositoryError>;
}

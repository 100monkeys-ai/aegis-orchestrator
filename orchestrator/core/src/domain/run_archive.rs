// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Archived runs
//!
//! A run that ended can be archived: it leaves the lists, and its record, its
//! log and every record that names it stay readable by its id. It can be
//! brought back. Nothing is deleted.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

use crate::domain::repository::RepositoryError;
use crate::domain::tenant::TenantId;

/// Which of the two kinds of run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunKind {
    /// An agent's execution.
    Agent,
    /// A workflow's execution.
    Workflow,
}

impl RunKind {
    /// The kind a caller names, `agent` or `workflow`.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "agent" => Some(Self::Agent),
            "workflow" => Some(Self::Workflow),
            _ => None,
        }
    }
}

/// What a change of a run's archive state is decided from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRecord {
    /// The person who started it; `None` when no person did.
    pub started_by: Option<String>,
}

/// One change: a run archived, or brought back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveChange {
    pub tenant_id: TenantId,
    pub kind: RunKind,
    pub id: Uuid,
    pub archive: bool,
    /// The person who asked for it.
    pub by: String,
    pub at: DateTime<Utc>,
}

/// What became of a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetArchived {
    /// Written, with its line in the audit log.
    Done,
    /// The run was so already. Nothing was written.
    Already,
    /// The run has not ended, so it is not archived.
    NotEnded,
    /// The tenant has no such run.
    NotFound,
}

/// One row of the list of archived runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArchivedRun {
    pub execution_id: Uuid,
    /// The agent or the workflow that ran.
    pub target_id: Uuid,
    pub status: String,
    pub started_at: DateTime<Utc>,
    pub started_by: Option<String>,
    pub archived_at: DateTime<Utc>,
    pub archived_by: Option<String>,
}

/// The runs' archive state, kept with the runs.
#[async_trait]
pub trait RunArchive: Send + Sync {
    async fn find(
        &self,
        tenant_id: &TenantId,
        kind: RunKind,
        id: Uuid,
    ) -> Result<Option<RunRecord>, RepositoryError>;

    /// Write `change` and its line of the audit log together, or neither.
    /// Whether the run has ended is read again here.
    async fn set(&self, change: &ArchiveChange) -> Result<SetArchived, RepositoryError>;

    /// The tenant's archived runs of `kind`, the last archived first; with
    /// `started_by`, those that person started.
    async fn list(
        &self,
        tenant_id: &TenantId,
        kind: RunKind,
        started_by: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<ArchivedRun>, RepositoryError>;
}

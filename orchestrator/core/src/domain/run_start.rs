// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What the start of a workflow run is doing, before the run has steps (zaru
//! ITEM-2054): a run is on record from the moment it is accepted, and its
//! repositories and files may take many minutes after that.

use crate::domain::repository::RepositoryError;
use crate::domain::tenant::TenantId;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartPhase {
    /// Checked and on record; every runner it may run on is off or busy.
    WaitingForRunner,
    /// Checked and on record; its repositories are being prepared.
    Accepted,
    /// Its access to its tree is asked for.
    GettingAccess,
    /// The files of its tree are copied to its volume.
    CopyingFiles,
    /// It is handed to the workflow engine.
    Starting,
}

impl StartPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WaitingForRunner => "waiting_for_runner",
            Self::Accepted => "accepted",
            Self::GettingAccess => "getting_access",
            Self::CopyingFiles => "copying_files",
            Self::Starting => "starting",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        [
            Self::WaitingForRunner,
            Self::Accepted,
            Self::GettingAccess,
            Self::CopyingFiles,
            Self::Starting,
        ]
        .into_iter()
        .find(|phase| phase.as_str() == text)
    }
}

/// What a start says of itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartSaid {
    pub phase: StartPhase,
    pub since: DateTime<Utc>,
    /// The files copied and all files of the tree being copied, once known.
    pub files: Option<(u64, u64)>,
}

/// Where the starts that are under way are kept. A run has one at a time: a
/// later attempt under the same id takes the start over, and the earlier one
/// then changes nothing more.
#[async_trait]
pub trait RunStarts: Send + Sync {
    async fn begin(
        &self,
        tenant_id: &TenantId,
        run: Uuid,
        attempt: Uuid,
        said: &StartSaid,
    ) -> Result<(), RepositoryError>;

    /// Keep what `attempt` says, which also shows that its server is alive.
    /// False when the start is no longer its own.
    async fn tell(
        &self,
        run: Uuid,
        attempt: Uuid,
        said: &StartSaid,
    ) -> Result<bool, RepositoryError>;

    /// Forget the start. False when it was no longer `attempt`'s.
    async fn end(&self, run: Uuid, attempt: Uuid) -> Result<bool, RepositoryError>;

    /// The starts under way among `runs` of `tenant_id`.
    async fn find(
        &self,
        tenant_id: &TenantId,
        runs: &[Uuid],
    ) -> Result<Vec<(Uuid, StartSaid)>, RepositoryError>;

    /// Forget and answer the starts that told nothing since `before`.
    async fn take_silent(
        &self,
        before: DateTime<Utc>,
    ) -> Result<Vec<(TenantId, Uuid)>, RepositoryError>;
}

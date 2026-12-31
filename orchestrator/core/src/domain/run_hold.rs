// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A run's hold on a repository, on record for every node
//!
//! While a run works in a repository's tree no other run does, no refresh
//! begins, and nothing from outside the run commits, pushes or deletes it
//! (AEGIS ADR-136 G3, G4). Requests are spread over the nodes (AEGIS ADR-152
//! D9), so the hold is kept where every node reads it, and is taken in one
//! step there that no other node can come between (AEGIS ADR-136, fourth
//! Update of 2026-12-31). The same holds for the start of a refresh, and for
//! the lock that lets one git step at a time run on a volume (G11b).
//!
//! # Architecture
//!
//! - **Layer:** Domain
//! - **Purpose:** Persistence interfaces for the hold and for the step lock

use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::domain::git_repo::GitRepoBindingId;
use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::VolumeId;

/// The run that holds a repository: the workflow execution, or the root
/// agent execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunHold {
    pub run: Uuid,
    /// The name of the run's workflow or agent, where its record has one.
    pub name: Option<String>,
    /// When the run began; when it took the hold, while it is not on record.
    pub began: DateTime<Utc>,
}

impl RunHold {
    /// The holder as a refusal names it. A repository is one person's, so
    /// the run named is their own.
    pub fn named(&self) -> String {
        let began = self.began.format("%Y-%m-%d %H:%M UTC");
        match &self.name {
            Some(name) => format!("{name}, run {}, begun {began}", self.run),
            None => format!("run {}, begun {began}", self.run),
        }
    }
}

/// What became of a run's taking a repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Taken {
    /// The run holds it from now on.
    New,
    /// The run held it already, and still does.
    Renewed,
    /// Another run holds it, and has not ended.
    ByAnother(RunHold),
    /// It is being cloned or refreshed; the word is its status as a refusal
    /// says it.
    Busy(String),
    /// The repository is not there.
    Gone,
}

/// What became of the start of a refresh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshClaim {
    /// The repository is `Refreshing`, and this refresh is the one.
    Begun,
    /// A run holds it.
    ByRun(RunHold),
    /// A clone or another refresh is going.
    Going,
    /// The repository is not there.
    Gone,
}

/// The holds of runs on repositories, as every node reads them.
///
/// A hold counts until its run is on record as ended. One whose run never
/// came on record counts for as long as a start can take.
#[async_trait]
pub trait RunHoldStore: Send + Sync {
    /// Hold `binding` for `run`, when no other run holds it and, for a new
    /// hold, it is neither being cloned nor refreshed. Read and written in
    /// one step that no other taking, and no start of a refresh, can come
    /// between. Taking it again renews it.
    async fn take(&self, binding: &GitRepoBindingId, run: Uuid) -> Result<Taken, RepositoryError>;

    /// The run that holds `binding`, when it is not `except`.
    async fn holder(
        &self,
        binding: &GitRepoBindingId,
        except: Option<Uuid>,
    ) -> Result<Option<RunHold>, RepositoryError>;

    /// `run` holds nothing any more. Answers how many holds it had.
    async fn release_run(&self, run: Uuid) -> Result<u64, RepositoryError>;

    /// `run`, which was not prepared, holds `bindings` no more.
    async fn release(
        &self,
        run: Uuid,
        bindings: &[GitRepoBindingId],
    ) -> Result<(), RepositoryError>;

    /// Make `binding` `Refreshing`, when it is neither being cloned nor
    /// refreshed and no run holds it, in one step as [`Self::take`]. A
    /// `retried` refresh is one a process left `Refreshing` and this one took
    /// up: it begins only from that status, which stays.
    async fn begin_refresh(
        &self,
        binding: &GitRepoBindingId,
        retried: bool,
    ) -> Result<RefreshClaim, RepositoryError>;
}

/// The lock that lets one git step at a time run on a volume, on all nodes.
#[async_trait]
pub trait GitStepLocks: Send + Sync {
    /// Take the lock of `volume` for `holder`, when nobody holds it. It
    /// lapses `lapse` from now, for a holder that died. Answers whether it
    /// was taken.
    async fn take(
        &self,
        volume: VolumeId,
        holder: Uuid,
        lapse: Duration,
    ) -> Result<bool, RepositoryError>;

    /// Give the lock of `volume` back, when `holder` still has it.
    async fn release(&self, volume: VolumeId, holder: Uuid) -> Result<(), RepositoryError>;
}

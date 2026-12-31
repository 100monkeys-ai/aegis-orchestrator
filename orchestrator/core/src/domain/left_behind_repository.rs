// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Repositories left behind in a team's workspace
//!
//! A git repository binding in a team's workspace whose person is no longer
//! an active member of the team, as its store keeps it (AEGIS ADR-136,
//! second Update of 2026-12-30). Whether one can go is decided by the store,
//! in the transaction that removes it: every node reads the same store.
//!
//! # Architecture
//!
//! - **Layer:** Domain
//! - **Purpose:** Persistence interface for listing and removing them

use std::time::Duration;

use async_trait::async_trait;

use crate::domain::git_repo::{GitRepoBinding, GitRepoBindingId};
use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::TenantId;
use crate::domain::team::TeamId;

/// The `admin_audit_log.action` of a removal.
pub const REMOVED_ACTION: &str = "git_repository.removed_left_behind";

/// What became of a removal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Removal {
    Removed,
    /// A run, a clone or refresh, or somebody else's open Studio session uses
    /// it.
    InUse,
    /// Who asked is not an active owner or admin of the team.
    NotManager,
    /// Not there, in another workspace, not `owner`'s, or `owner` is an
    /// active member of the team.
    NotThere,
}

#[async_trait]
pub trait LeftBehindStore: Send + Sync {
    /// Every binding of the workspace `tenant`, whoever's it is.
    async fn find_by_tenant(
        &self,
        tenant: &TenantId,
    ) -> Result<Vec<GitRepoBinding>, RepositoryError>;

    /// Record that `run` uses the bindings `held` from now on, also before
    /// the run itself is on record. Recording it again renews it.
    async fn record_hold(
        &self,
        run: uuid::Uuid,
        held: &[GitRepoBindingId],
    ) -> Result<(), RepositoryError>;

    /// `run`, which was not prepared, uses the bindings `ids` no more.
    async fn drop_holds(
        &self,
        run: uuid::Uuid,
        ids: &[GitRepoBindingId],
    ) -> Result<(), RepositoryError>;

    /// Remove the binding `id` of `owner`'s in `tenant`, the workspace of
    /// `team`, for `manager`, an active owner or admin of it, when nothing
    /// uses it and `owner` is not an active member. All of it is read and
    /// done in one transaction that no new use, and no change of either
    /// membership, can come between.
    ///
    /// Its volume is marked as being deleted in that transaction; the
    /// clean-up of volumes deletes the files. Who removed what is recorded in
    /// it too, as [`REMOVED_ACTION`].
    ///
    /// A run uses it until its record has ended. A hold whose run is not on
    /// record counts for `unrecorded_hold`, after which its start is taken
    /// for one that never came to a run. An open Studio session of `owner`'s
    /// is ended; anybody else's, or one whose person is not recorded, uses
    /// the binding. An ended one is kept, without the binding's name.
    async fn remove(
        &self,
        id: &GitRepoBindingId,
        tenant: &TenantId,
        team: &TeamId,
        owner: &str,
        manager: &str,
        unrecorded_hold: Duration,
    ) -> Result<Removal, RepositoryError>;
}

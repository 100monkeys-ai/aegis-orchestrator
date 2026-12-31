// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The repositories in a team's workspace whose person is no longer an
//! active member of the team (AEGIS ADR-136, second and third Update of
//! 2026-12-30).
//! An active owner or admin of the team sees that they are there and removes
//! them, with their cloned files. They read nothing about the credential,
//! the note or the files, and cannot use the repository.

use std::collections::HashMap;

use thiserror::Error;
use tracing::{info, warn};

use super::{
    refusal_of, status_word, volume_owner, GitRepoError, GitRepoService, RunRepositoryError,
    INTERRUPTED_AFTER,
};
use crate::domain::git_repo::{GitRepoBinding, GitRepoBindingId};
use crate::domain::left_behind_repository::{LeftBehindStore, Removal};
use crate::domain::secrets::{RedactedUrl, SensitiveUrl, UNPARSEABLE_URL};
use crate::domain::shared_kernel::TenantId;
use crate::domain::team::{MembershipRepository, MembershipStatus, TeamId};
use crate::domain::volume::{Volume, VolumeStatus};

/// What a team's owner or admin sees of such a repository, and all of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftBehindRepository {
    pub id: GitRepoBindingId,
    pub label: String,
    /// Without user info, query and fragment; that there was any is not said.
    /// One that can be read as naming two hosts is not shown at all.
    pub address: String,
    /// The subject of the person who added it.
    pub added_by: String,
    pub added_at: chrono::DateTime<chrono::Utc>,
    /// One word. The reason of a failure is not told: it can speak of the
    /// credential.
    pub state: &'static str,
}

/// Why such repositories were not listed, or one was not removed.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum LeftBehindError {
    #[error("Only an owner or admin of a team can see or remove these repositories.")]
    NotTeamManager,
    /// Not there, in another workspace, or an active member's: not told
    /// apart.
    #[error("There is no such repository to remove.")]
    NotFound,
    #[error("This repository is still in use. It can be removed when that has ended.")]
    InUse,
    #[error("This could not be done now. Try again later.")]
    Unavailable,
}

impl GitRepoService {
    /// The repositories in the team's workspace `tenant` whose person is no
    /// longer an active member, for `person`, its active owner or admin.
    pub async fn left_behind(
        &self,
        tenant: &TenantId,
        person: &str,
    ) -> Result<Vec<LeftBehindRepository>, LeftBehindError> {
        let (team, memberships) = self.team_managed_by(person, tenant).await?;
        let bindings = self
            .left_behind_store()?
            .find_by_tenant(tenant)
            .await
            .map_err(unavailable)?;
        let mut still_members: HashMap<String, bool> = HashMap::new();
        let mut found = Vec::new();
        for binding in bindings {
            let Some((_, owner)) = self.volume_and_owner(&binding).await? else {
                continue;
            };
            let member = match still_members.get(&owner) {
                Some(member) => *member,
                None => {
                    let member = memberships
                        .is_active_member(&owner, &team)
                        .await
                        .map_err(unavailable)?;
                    still_members.insert(owner.clone(), member);
                    member
                }
            };
            if !member {
                found.push(seen_by_a_manager(&binding, owner));
            }
        }
        Ok(found)
    }

    /// Remove one of [`Self::left_behind`] and have its cloned files deleted,
    /// with any work in them that was not pushed. Its person's open Studio
    /// sessions on it end. The credential it named stays as it is. Answers
    /// whether files are still to be deleted.
    pub async fn remove_left_behind(
        &self,
        id: &GitRepoBindingId,
        tenant: &TenantId,
        person: &str,
    ) -> Result<bool, LeftBehindError> {
        let (team, _) = self.team_managed_by(person, tenant).await?;
        let mut binding = self
            .repo
            .find_by_id(id)
            .await
            .map_err(unavailable)?
            .filter(|binding| &binding.tenant_id == tenant)
            .ok_or(LeftBehindError::NotFound)?;
        let (volume, owner) = self
            .volume_and_owner(&binding)
            .await?
            .ok_or(LeftBehindError::NotFound)?;
        // An attached volume is not deleted, so its entry stays too.
        if volume.status == VolumeStatus::Attached {
            return Err(LeftBehindError::InUse);
        }

        // The store removes the entry only when its person is still not a
        // member and nothing on any node uses it, and marks its volume as
        // being deleted with it: the clean-up of volumes deletes the files.
        match self
            .left_behind_store()?
            .remove(id, tenant, &team, &owner, person, INTERRUPTED_AFTER)
            .await
            .map_err(unavailable)?
        {
            Removal::Removed => {}
            Removal::InUse => return Err(LeftBehindError::InUse),
            Removal::NotThere => return Err(LeftBehindError::NotFound),
            Removal::NotManager => return Err(LeftBehindError::NotTeamManager),
        }
        binding.mark_removed_by(person);
        self.drain_and_publish(&mut binding);
        info!(binding_id = %binding.id, tenant_id = %tenant, removed_by = %person, "a former member's repository was removed");
        Ok(volume.status != VolumeStatus::Deleted)
    }

    /// Record that `run` uses the repositories `held` of the workspace
    /// `tenant`, before and between the git steps that prepare them. Only a
    /// team's are recorded: no other can be left behind.
    pub(super) async fn record_hold(
        &self,
        tenant: &TenantId,
        run: uuid::Uuid,
        held: &[GitRepoBindingId],
    ) -> Result<(), GitRepoError> {
        match self.left_behind_store.as_deref() {
            Some(store) if tenant.is_team() => Ok(store.record_hold(run, held).await?),
            _ => Ok(()),
        }
    }

    /// `run` was not prepared: it holds the repositories `taken` no more, in
    /// this process and on record. A record that cannot be dropped lapses.
    pub(super) async fn give_up_holds(
        &self,
        tenant: &TenantId,
        run: uuid::Uuid,
        taken: &[GitRepoBindingId],
    ) {
        self.release_ids(run, taken).await;
        let Some(store) = self.left_behind_store.as_deref() else {
            return;
        };
        if !tenant.is_team() || taken.is_empty() {
            return;
        }
        if let Err(error) = store.drop_holds(run, taken).await {
            warn!(%run, %error, "the use of a repository by a run that was not prepared stays on record");
        }
    }

    /// What a run is told when `refused` ends one of its later mounts: a
    /// refusal, or, when the team or the membership cannot be read, a
    /// failure, which can pass.
    pub(super) async fn refusal_at_mount(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        refused: GitRepoError,
    ) -> RunRepositoryError {
        let unread = matches!(refused, GitRepoError::NotUsableNow)
            && !self.membership_can_be_read(tenant, person).await;
        match unread {
            true => RunRepositoryError::Failed(refused),
            false => refusal_of(refused),
        }
    }

    /// Whether the stores answer for `person` in the team of `tenant`,
    /// whatever the answer.
    async fn membership_can_be_read(&self, tenant: &TenantId, person: Option<&str>) -> bool {
        let (Some((teams, members)), Some(person)) = (self.team_members.as_ref(), person) else {
            return true;
        };
        match teams.find_by_tenant_id(tenant).await {
            Ok(Some(team)) => members.is_active_member(person, &team.id).await.is_ok(),
            Ok(None) => true,
            Err(_) => false,
        }
    }

    fn left_behind_store(&self) -> Result<&dyn LeftBehindStore, LeftBehindError> {
        self.left_behind_store
            .as_deref()
            .ok_or_else(|| unavailable("no store of them is configured"))
    }

    /// The team of `tenant` and the store of its members, when `person` is
    /// its active owner or admin. A personal workspace has no team. A store
    /// that does not answer is not told as a refusal.
    async fn team_managed_by(
        &self,
        person: &str,
        tenant: &TenantId,
    ) -> Result<(TeamId, &dyn MembershipRepository), LeftBehindError> {
        let (teams, memberships) = self
            .team_members
            .as_ref()
            .filter(|_| tenant.is_team() && !person.is_empty())
            .ok_or(LeftBehindError::NotTeamManager)?;
        let team = teams
            .find_by_tenant_id(tenant)
            .await
            .map_err(unavailable)?
            .ok_or(LeftBehindError::NotTeamManager)?;
        let manages = memberships
            .find_active_for_user(person)
            .await
            .map_err(unavailable)?
            .iter()
            .any(|m| {
                m.team_id == team.id
                    && m.status == MembershipStatus::Active
                    && m.role.can_manage_membership()
            });
        if !manages {
            return Err(LeftBehindError::NotTeamManager);
        }
        Ok((team.id, memberships.as_ref()))
    }

    /// The binding's volume and the person it belongs to; `None` when it has
    /// no volume or its volume no person.
    async fn volume_and_owner(
        &self,
        binding: &GitRepoBinding,
    ) -> Result<Option<(Volume, String)>, LeftBehindError> {
        let volume = self
            .volume_service
            .volume_repo
            .find_by_id(binding.volume_id)
            .await
            .map_err(unavailable)?;
        Ok(volume.and_then(|volume| {
            let owner = volume_owner(&volume)?.to_string();
            Some((volume, owner))
        }))
    }
}

/// The log keeps the reason; the caller is told to try again.
fn unavailable(reason: impl std::fmt::Display) -> LeftBehindError {
    warn!(%reason, "a team's repositories could not be read or removed");
    LeftBehindError::Unavailable
}

/// Where the repository is, and nothing else of its address: a query or a
/// fragment can hold a secret under any name. An '@' that is left, in what is
/// cut off or in the path, can end user info: then what looks like the host
/// may be part of it, and nothing is shown.
fn shown_address(address: &SensitiveUrl) -> String {
    let raw = address.expose();
    let (place, cut) = raw.split_at(raw.find(['?', '#']).unwrap_or(raw.len()));
    let shown = RedactedUrl::new(place).to_string();
    if cut.contains('@') || shown.contains('@') {
        return UNPARSEABLE_URL.to_string();
    }
    shown
}

fn seen_by_a_manager(binding: &GitRepoBinding, owner: String) -> LeftBehindRepository {
    LeftBehindRepository {
        id: binding.id,
        label: binding.label.clone(),
        address: shown_address(&binding.repo_url),
        added_by: owner,
        added_at: binding.created_at,
        state: status_word(&binding.status),
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Whether a person acts in a team's workspace now: its team is active and
//! they are an active member of it (AEGIS ADR-111). Read where something is
//! used, so a use that began earlier is held to it too.

use crate::domain::team::{MembershipRepository, TeamRepository, TeamStatus};
use crate::domain::tenant::TenantId;

/// Why a person does not act in a team's workspace now, for the log.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NotActive {
    #[error("no store of teams is configured")]
    NoStore,
    #[error("the workspace has no team")]
    NoTeam,
    #[error("the team is not active")]
    TeamNotActive,
    #[error("its person is not an active member of the team")]
    NotAMember,
    #[error("the team could not be read: {0}")]
    TeamUnread(String),
    #[error("the membership could not be read: {0}")]
    MembershipUnread(String),
}

/// `Ok` when `tenant` is no team's workspace, which has no team to read, or
/// when its team is active and the person `sub` is an active member of it.
/// What cannot be read is refused.
pub async fn acts_in_workspace_now(
    teams: Option<&dyn TeamRepository>,
    memberships: Option<&dyn MembershipRepository>,
    tenant: &TenantId,
    sub: &str,
) -> Result<(), NotActive> {
    if !tenant.is_team() {
        return Ok(());
    }
    let (Some(teams), Some(memberships)) = (teams, memberships) else {
        return Err(NotActive::NoStore);
    };
    let team = teams
        .find_by_tenant_id(tenant)
        .await
        .map_err(|e| NotActive::TeamUnread(e.to_string()))?
        .ok_or(NotActive::NoTeam)?;
    if team.status != TeamStatus::Active {
        return Err(NotActive::TeamNotActive);
    }
    match memberships.is_active_member(sub, &team.id).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(NotActive::NotAMember),
        Err(e) => Err(NotActive::MembershipUnread(e.to_string())),
    }
}

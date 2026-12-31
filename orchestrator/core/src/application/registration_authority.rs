// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Who consents for a workspace to its workflows' runs calling tools
//! unattended (AEGIS ADR-164, Update of 2026-12-16, item 3): the person of
//! their own personal workspace, or an owner or admin of a team's.

use crate::domain::team::{MembershipRepository, MembershipStatus, TeamRepository};
use crate::domain::tenant::TenantId;

/// What a person is told when their role in a team could not be read: it is
/// no statement on the role, and the same call may go through later.
pub const ROLE_UNREADABLE: &str =
    "The role in this team could not be read just now, so nothing was done. Try again in a moment.";

/// Whether the person `sub` holds `tenant`'s authority to register a
/// workflow version that runs calls unattended: `tenant` is their own
/// personal workspace, or a team's in which they are an active owner or
/// admin. Anything this cannot tell, a team with no team store wired
/// included, does not.
pub async fn holds_registration_authority(
    teams: Option<&dyn TeamRepository>,
    memberships: Option<&dyn MembershipRepository>,
    sub: &str,
    tenant: &TenantId,
) -> bool {
    authority_in(teams, memberships, sub, tenant)
        .await
        .unwrap_or(false)
}

/// [`holds_registration_authority`], a team store whose read failed told
/// apart from a person without the role: its error is [`ROLE_UNREADABLE`].
/// A node with no team store wired has no team's managers, so no one holds
/// the role there.
pub async fn authority_in(
    teams: Option<&dyn TeamRepository>,
    memberships: Option<&dyn MembershipRepository>,
    sub: &str,
    tenant: &TenantId,
) -> Result<bool, &'static str> {
    if sub.is_empty() {
        return Ok(false);
    }
    if !tenant.is_team() {
        return Ok(TenantId::for_consumer_user(sub).is_ok_and(|own| &own == tenant));
    }
    let (Some(teams), Some(memberships)) = (teams, memberships) else {
        return Ok(false);
    };
    let unreadable = |e: crate::domain::repository::RepositoryError| {
        tracing::warn!(tenant_id = %tenant.as_str(), error = %e, "a role in a team could not be read");
        ROLE_UNREADABLE
    };
    let Some(team) = teams.find_by_tenant_id(tenant).await.map_err(unreadable)? else {
        return Ok(false);
    };
    Ok(memberships
        .find_active_for_user(sub)
        .await
        .map_err(unreadable)?
        .iter()
        .any(|m| {
            m.team_id == team.id
                && m.status == MembershipStatus::Active
                && m.role.can_manage_membership()
        }))
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Who consents for a workspace to its workflows' runs calling tools
//! unattended (AEGIS ADR-164, Update of 2026-12-16, item 3): the person of
//! their own personal workspace, or an owner or admin of a team's.

use crate::domain::team::{MembershipRepository, MembershipStatus, TeamRepository};
use crate::domain::tenant::TenantId;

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
    if sub.is_empty() {
        return false;
    }
    if !tenant.is_team() {
        return TenantId::for_consumer_user(sub).is_ok_and(|own| &own == tenant);
    }
    let (Some(teams), Some(memberships)) = (teams, memberships) else {
        return false;
    };
    let Ok(Some(team)) = teams.find_by_tenant_id(tenant).await else {
        return false;
    };
    memberships
        .find_active_for_user(sub)
        .await
        .unwrap_or_default()
        .iter()
        .any(|m| {
            m.team_id == team.id
                && m.status == MembershipStatus::Active
                && m.role.can_manage_membership()
        })
}

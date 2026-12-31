// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The stores an API key's workspace is decided against, for tests: teams,
//! memberships, the `api_keys` table and each person's profiles per
//! workspace (AEGIS ADR-111's and ADR-093's entries of 2026-12-07; Zaru
//! ADR-0071's Update of the same date).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use uuid::Uuid;

use aegis_orchestrator_core::domain::iam::UserIdentity;
use aegis_orchestrator_core::domain::repository::RepositoryError;
use aegis_orchestrator_core::domain::team::{
    Membership, MembershipRepository, MembershipRole, MembershipStatus, Team, TeamId,
    TeamRepository, TeamSlug, TeamStatus,
};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::postgres_api_key::{
    ApiKeyRow, CreateApiKeyRow,
};
use aegis_orchestrator_core::presentation::tenant_middleware::TenantMiddlewareState;

use crate::daemon::handlers::api_keys::{ApiKeyStore, KeyProfiles};

/// An active member of the team `Platform` and of the suspended `Lapsed`.
pub(crate) const MEMBER: &str = "4c1d0000-key-owner-member";
/// A member of neither (a former member of `Platform`).
pub(crate) const FORMER: &str = "9e2f0000-key-owner-former";

pub(crate) struct Teams(pub(crate) Vec<Team>);

#[async_trait]
impl TeamRepository for Teams {
    async fn save(&self, _: &Team) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn find_by_id(&self, id: &TeamId) -> Result<Option<Team>, RepositoryError> {
        Ok(self.0.iter().find(|t| &t.id == id).cloned())
    }
    async fn find_by_slug(&self, slug: &TeamSlug) -> Result<Option<Team>, RepositoryError> {
        Ok(self.0.iter().find(|t| &t.slug == slug).cloned())
    }
    async fn find_by_owner(&self, owner: &str) -> Result<Vec<Team>, RepositoryError> {
        Ok(self
            .0
            .iter()
            .filter(|t| t.owner_user_id == owner)
            .cloned()
            .collect())
    }
    async fn find_by_tenant_id(&self, tenant: &TenantId) -> Result<Option<Team>, RepositoryError> {
        Ok(self.0.iter().find(|t| &t.tenant_id == tenant).cloned())
    }
    async fn delete(&self, _: &TeamId) -> Result<(), RepositoryError> {
        Ok(())
    }
}

pub(crate) struct Memberships(pub(crate) Vec<Membership>);

#[async_trait]
impl MembershipRepository for Memberships {
    async fn save(&self, _: &Membership) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn find_by_team(&self, team: &TeamId) -> Result<Vec<Membership>, RepositoryError> {
        Ok(self
            .0
            .iter()
            .filter(|m| &m.team_id == team)
            .cloned()
            .collect())
    }
    async fn find_by_user(&self, user: &str) -> Result<Vec<Membership>, RepositoryError> {
        Ok(self
            .0
            .iter()
            .filter(|m| m.user_id == user)
            .cloned()
            .collect())
    }
    async fn find_active_for_user(&self, user: &str) -> Result<Vec<Membership>, RepositoryError> {
        Ok(self
            .find_by_user(user)
            .await?
            .into_iter()
            .filter(|m| m.status == MembershipStatus::Active)
            .collect())
    }
    async fn find_active_team_tenants_for_user(
        &self,
        _: &str,
    ) -> Result<Vec<String>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn is_active_member(&self, user: &str, team: &TeamId) -> Result<bool, RepositoryError> {
        Ok(self.0.iter().any(|m| {
            &m.team_id == team && m.user_id == user && m.status == MembershipStatus::Active
        }))
    }
    async fn count_active(&self, team: &TeamId) -> Result<u32, RepositoryError> {
        Ok(self.find_by_team(team).await?.len() as u32)
    }
    async fn revoke(&self, _: &TeamId, _: &str) -> Result<(), RepositoryError> {
        Ok(())
    }
}

/// The `api_keys` table as the repository keeps it.
#[derive(Default)]
pub(crate) struct Keys(pub(crate) Mutex<Vec<ApiKeyRow>>);

#[async_trait]
impl ApiKeyStore for Keys {
    async fn list_for_user(&self, user_id: &str) -> Result<Vec<ApiKeyRow>, String> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.user_id == user_id)
            .cloned()
            .collect())
    }

    async fn create(&self, row: &CreateApiKeyRow) -> Result<ApiKeyRow, String> {
        let stored = ApiKeyRow {
            id: row.id,
            user_id: row.user_id.clone(),
            name: row.name.clone(),
            key_hash: row.key_hash.clone(),
            scopes: row.scopes.clone(),
            expires_at: row.expires_at,
            last_used_at: None,
            created_at: chrono::Utc::now(),
            status: "active".into(),
            tenant_id: row.tenant_id.clone(),
            aegis_role: row.aegis_role.clone(),
            profile_id: row.profile_id,
            workspace_tenant_id: row.workspace_tenant_id.clone(),
        };
        self.0.lock().unwrap().push(stored.clone());
        Ok(stored)
    }

    async fn set_name(&self, id: Uuid, user_id: &str, name: &str) -> Result<bool, String> {
        let mut rows = self.0.lock().unwrap();
        match rows
            .iter_mut()
            .find(|r| r.id == id && r.user_id == user_id && r.status == "active")
        {
            Some(row) => {
                row.name = name.to_string();
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn set_profile(
        &self,
        id: Uuid,
        user_id: &str,
        profile_id: Option<Uuid>,
    ) -> Result<bool, String> {
        let mut rows = self.0.lock().unwrap();
        match rows
            .iter_mut()
            .find(|r| r.id == id && r.user_id == user_id && r.status == "active")
        {
            Some(row) => {
                row.profile_id = profile_id;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn set_workspace(
        &self,
        id: Uuid,
        user_id: &str,
        workspace: &str,
        profile_id: Option<Uuid>,
    ) -> Result<bool, String> {
        let mut rows = self.0.lock().unwrap();
        match rows.iter_mut().find(|r| {
            r.id == id && r.user_id == user_id && r.status == "active" && r.aegis_role.is_none()
        }) {
            Some(row) => {
                row.workspace_tenant_id = workspace.to_string();
                row.profile_id = profile_id;
                Ok(true)
            }
            None => Ok(false),
        }
    }
}

/// Each person's profiles by id and name, in each workspace.
#[derive(Default)]
pub(crate) struct WorkspaceProfiles(pub(crate) HashMap<(String, String), Vec<(Uuid, String)>>);

#[async_trait]
impl KeyProfiles for WorkspaceProfiles {
    async fn owned_profiles(
        &self,
        owner: &UserIdentity,
        tenant: &TenantId,
    ) -> Result<Vec<(Uuid, String)>, String> {
        Ok(self
            .0
            .get(&(owner.sub.clone(), tenant.as_str().to_string()))
            .cloned()
            .unwrap_or_default())
    }
}

/// `Platform`, which `MEMBER` belongs to and `FORMER` left; `Lapsed`, a
/// suspended colony `MEMBER` belongs to; `Elsewhere`, which neither
/// belongs to. The event bus the team domain audits on.
pub(crate) struct TeamWorld {
    pub(crate) platform: Team,
    pub(crate) lapsed: Team,
    pub(crate) elsewhere: Team,
    pub(crate) bus: Arc<EventBus>,
    pub(crate) teams: TenantMiddlewareState,
}

pub(crate) fn team_world() -> TeamWorld {
    let platform =
        Team::provision("Platform".into(), MEMBER.into(), TenantTier::Business).expect("a team");
    let mut lapsed =
        Team::provision("Lapsed".into(), MEMBER.into(), TenantTier::Business).expect("a team");
    lapsed.status = TeamStatus::Suspended;
    let elsewhere = Team::provision("Elsewhere".into(), "someone".into(), TenantTier::Business)
        .expect("a team");
    let mut former = Membership::new_active(platform.id, FORMER.into(), MembershipRole::Member);
    former.status = MembershipStatus::Revoked;
    let bus = Arc::new(EventBus::new(64));
    let teams = TenantMiddlewareState {
        team_repo: Some(Arc::new(Teams(vec![
            platform.clone(),
            lapsed.clone(),
            elsewhere.clone(),
        ]))),
        membership_repo: Some(Arc::new(Memberships(vec![
            Membership::new_active(platform.id, MEMBER.into(), MembershipRole::Member),
            Membership::new_active(lapsed.id, MEMBER.into(), MembershipRole::Member),
            former,
        ]))),
        event_bus: bus.clone(),
        team_access: Default::default(),
        tenant_repo: None,
    };
    TeamWorld {
        platform,
        lapsed,
        elsewhere,
        bus,
        teams,
    }
}

/// A person's own tenant.
pub(crate) fn own(sub: &str) -> TenantId {
    TenantId::for_consumer_user(sub).unwrap()
}

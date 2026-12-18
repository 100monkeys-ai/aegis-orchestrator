// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The tenants and teams a realm family's realm may stand for (Zaru ADR-0088
//! Q4), read from the tenant and team repositories.

use crate::domain::iam::{FamilyRealmOwner, RealmFamilyDirectory};
use crate::domain::repository::{RepositoryError, TenantRepository};
use crate::domain::team::{TeamRepository, TeamSlug};
use crate::domain::tenant::TenantId;
use async_trait::async_trait;
use std::sync::Arc;

/// A `tenant-{slug}` realm is held while a tenant of that slug is not
/// deleted; a `team-{slug}` realm while a team of that slug exists. A slug
/// that is no tenant id or team slug at all is not held, and costs no query.
pub struct RepositoryRealmFamilyDirectory {
    tenants: Arc<dyn TenantRepository>,
    teams: Arc<dyn TeamRepository>,
}

impl RepositoryRealmFamilyDirectory {
    pub fn new(tenants: Arc<dyn TenantRepository>, teams: Arc<dyn TeamRepository>) -> Self {
        Self { tenants, teams }
    }
}

#[async_trait]
impl RealmFamilyDirectory for RepositoryRealmFamilyDirectory {
    async fn holds(&self, owner: FamilyRealmOwner<'_>) -> Result<bool, RepositoryError> {
        match owner {
            FamilyRealmOwner::Tenant(slug) => {
                let Ok(tenant) = TenantId::from_realm_slug(slug) else {
                    return Ok(false);
                };
                Ok(self.tenants.find_by_slug(&tenant).await?.is_some())
            }
            FamilyRealmOwner::Team(slug) => {
                let Ok(team) = TeamSlug::parse(slug) else {
                    return Ok(false);
                };
                Ok(self.teams.find_by_slug(&team).await?.is_some())
            }
        }
    }
}

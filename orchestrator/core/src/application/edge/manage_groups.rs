// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! ADR-117 §D — Edge group CRUD.

use chrono::Utc;
use std::sync::Arc;

use crate::domain::edge::{
    EdgeGroup, EdgeGroupChange, EdgeGroupId, EdgeGroupRepoError, EdgeGroupRepository, EdgeSelector,
};
use crate::domain::runner_choice::{is_group_name, GROUP_NAME_RULE};
use crate::domain::shared_kernel::{NodeId, TenantId};

pub struct ManageGroupsService {
    repo: Arc<dyn EdgeGroupRepository>,
}

#[derive(Debug, thiserror::Error)]
pub enum ManageGroupError {
    #[error("group already exists for tenant")]
    Exists,
    #[error("group not found")]
    NotFound,
    #[error("cross-tenant access denied")]
    CrossTenant,
    #[error("a group's name must be {}", GROUP_NAME_RULE)]
    Name,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl From<EdgeGroupRepoError> for ManageGroupError {
    fn from(e: EdgeGroupRepoError) -> Self {
        match e {
            EdgeGroupRepoError::GroupExists => Self::Exists,
            EdgeGroupRepoError::NotFound => Self::NotFound,
            EdgeGroupRepoError::Other(e) => Self::Other(e),
        }
    }
}

impl ManageGroupsService {
    pub fn new(repo: Arc<dyn EdgeGroupRepository>) -> Self {
        Self { repo }
    }

    pub async fn create(
        &self,
        tenant: TenantId,
        name: String,
        selector: EdgeSelector,
        pinned: Vec<NodeId>,
        created_by: String,
    ) -> Result<EdgeGroup, ManageGroupError> {
        if !is_group_name(&name) {
            return Err(ManageGroupError::Name);
        }
        let group = EdgeGroup {
            id: EdgeGroupId::new(),
            tenant_id: tenant,
            name,
            selector,
            pinned_members: pinned,
            created_by,
            created_at: Utc::now(),
        };
        self.repo.create(&group).await?;
        Ok(group)
    }

    pub async fn get(
        &self,
        tenant: &TenantId,
        id: EdgeGroupId,
    ) -> Result<EdgeGroup, ManageGroupError> {
        let g = self
            .repo
            .get(&id)
            .await?
            .ok_or(ManageGroupError::NotFound)?;
        if &g.tenant_id != tenant {
            return Err(ManageGroupError::CrossTenant);
        }
        Ok(g)
    }

    pub async fn list(&self, tenant: &TenantId) -> Result<Vec<EdgeGroup>, ManageGroupError> {
        Ok(self.repo.list_by_tenant(tenant).await?)
    }

    /// Cross-tenant list of every edge group. Operator-only (ADR-097) —
    /// callers MUST verify operator privilege before invoking. Each group
    /// carries its own `tenant_id`.
    pub async fn list_all_unscoped(&self) -> Result<Vec<EdgeGroup>, ManageGroupError> {
        Ok(self.repo.list_all().await?)
    }

    /// Cross-tenant fetch of a group by id. Operator-only (ADR-097).
    pub async fn get_unscoped(&self, id: EdgeGroupId) -> Result<EdgeGroup, ManageGroupError> {
        self.repo.get(&id).await?.ok_or(ManageGroupError::NotFound)
    }

    /// The name that a change gives the tenant's group `id`, or `None` where it
    /// sends the stored one back. That one is neither checked nor written, so a
    /// rename made meanwhile stays.
    async fn new_name(
        &self,
        tenant: &TenantId,
        id: EdgeGroupId,
        name: String,
    ) -> Result<Option<String>, ManageGroupError> {
        if self.get(tenant, id).await?.name == name {
            return Ok(None);
        }
        if !is_group_name(&name) {
            return Err(ManageGroupError::Name);
        }
        Ok(Some(name))
    }

    /// Changes the tenant's group `id`: its name, selector and pinned
    /// members, each only when given.
    pub async fn amend(
        &self,
        tenant: &TenantId,
        id: EdgeGroupId,
        name: Option<String>,
        selector: Option<EdgeSelector>,
        pinned: Option<Vec<NodeId>>,
    ) -> Result<EdgeGroup, ManageGroupError> {
        let name = match name {
            Some(name) => self.new_name(tenant, id, name).await?,
            None => None,
        };
        self.get(tenant, id).await?;
        let change = EdgeGroupChange {
            name,
            selector,
            pinned_members: pinned,
        };
        Ok(self.repo.amend(&id, &change).await?)
    }

    pub async fn delete(&self, tenant: &TenantId, id: EdgeGroupId) -> Result<(), ManageGroupError> {
        let g = self
            .repo
            .get(&id)
            .await?
            .ok_or(ManageGroupError::NotFound)?;
        if &g.tenant_id != tenant {
            return Err(ManageGroupError::CrossTenant);
        }
        self.repo.delete(&id).await?;
        Ok(())
    }
}

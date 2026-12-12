// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! ADR-117 §D — operator-managed tag mutation.

use std::sync::Arc;

use crate::domain::edge::EdgeDaemonRepository;
use crate::domain::shared_kernel::{NodeId, TenantId};

#[derive(Debug, thiserror::Error, Clone, PartialEq)]
pub enum ManageTagsError {
    #[error("edge daemon not found")]
    NotFound,
    #[error("repository error: {0}")]
    Repo(String),
    #[error("name must not be empty")]
    EmptyName,
}

/// A change to an enrolled edge: its display name and its tags. `tags`
/// replaces them; `add_tags` and `remove_tags` then change them.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct HostAmendment {
    pub name: Option<String>,
    pub tags: Option<Vec<String>>,
    pub add_tags: Option<Vec<String>>,
    pub remove_tags: Option<Vec<String>>,
}

pub struct ManageTagsService {
    edge_repo: Arc<dyn EdgeDaemonRepository>,
}

impl ManageTagsService {
    pub fn new(edge_repo: Arc<dyn EdgeDaemonRepository>) -> Self {
        Self { edge_repo }
    }

    /// Applies `amendment` to the tenant's edge `node_id` and answers the
    /// edge as it now is. Another tenant's edge is not found.
    pub async fn amend_host(
        &self,
        tenant: &TenantId,
        node_id: NodeId,
        amendment: HostAmendment,
    ) -> Result<crate::domain::edge::EdgeDaemon, ManageTagsError> {
        let mut edge = self
            .edge_repo
            .get(&node_id)
            .await
            .map_err(|e| ManageTagsError::Repo(e.to_string()))?
            .ok_or(ManageTagsError::NotFound)?;
        if &edge.tenant_id != tenant {
            // Tenant isolation: see `add_tags` below.
            return Err(ManageTagsError::NotFound);
        }
        if let Some(name) = amendment.name {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return Err(ManageTagsError::EmptyName);
            }
            self.edge_repo
                .update_display_name(&node_id, trimmed)
                .await
                .map_err(|e| ManageTagsError::Repo(e.to_string()))?;
            edge.display_name = trimmed.to_string();
        }
        if let Some(replacement) = amendment.tags {
            self.edge_repo
                .update_tags(&node_id, &replacement)
                .await
                .map_err(|e| ManageTagsError::Repo(e.to_string()))?;
            edge.capabilities.tags = replacement;
        }
        if let Some(add) = amendment.add_tags {
            edge.capabilities.tags = self.add_tags(tenant, node_id, add).await?;
        }
        if let Some(remove) = amendment.remove_tags {
            edge.capabilities.tags = self.remove_tags(tenant, node_id, remove).await?;
        }
        Ok(edge)
    }

    pub async fn add_tags(
        &self,
        tenant: &TenantId,
        node_id: NodeId,
        tags: Vec<String>,
    ) -> Result<Vec<String>, ManageTagsError> {
        let edge = self
            .edge_repo
            .get(&node_id)
            .await
            .map_err(|e| ManageTagsError::Repo(e.to_string()))?
            .ok_or(ManageTagsError::NotFound)?;
        if &edge.tenant_id != tenant {
            // Tenant isolation: cross-tenant tag mutation MUST surface
            // as `NotFound` (HTTP 404) so the foreign tenant cannot
            // probe for the existence of another tenant's host. See
            // ADR-083 §4.5–§4.8 and security audit 002 findings
            // 4.33 / 4.37.7.
            return Err(ManageTagsError::NotFound);
        }
        let mut current = edge.capabilities.tags;
        for t in tags {
            if !current.contains(&t) {
                current.push(t);
            }
        }
        self.edge_repo
            .update_tags(&node_id, &current)
            .await
            .map_err(|e| ManageTagsError::Repo(e.to_string()))?;
        Ok(current)
    }

    pub async fn remove_tags(
        &self,
        tenant: &TenantId,
        node_id: NodeId,
        tags: Vec<String>,
    ) -> Result<Vec<String>, ManageTagsError> {
        let edge = self
            .edge_repo
            .get(&node_id)
            .await
            .map_err(|e| ManageTagsError::Repo(e.to_string()))?
            .ok_or(ManageTagsError::NotFound)?;
        if &edge.tenant_id != tenant {
            // Tenant isolation: see `add_tags` above — cross-tenant
            // mutation MUST 404, never 403.
            return Err(ManageTagsError::NotFound);
        }
        let current: Vec<String> = edge
            .capabilities
            .tags
            .into_iter()
            .filter(|t| !tags.contains(t))
            .collect();
        self.edge_repo
            .update_tags(&node_id, &current)
            .await
            .map_err(|e| ManageTagsError::Repo(e.to_string()))?;
        Ok(current)
    }
}

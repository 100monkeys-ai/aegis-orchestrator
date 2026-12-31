// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Register, read and remove a tenant's spokes (ADR-157 D10).
//!
//! A spoke is registered only with a hub that is one of the tenant's own
//! edges and whose configuration declares `ssh-hub`, and only with a pinned
//! host key: a tenant's hubs reach only that tenant's spokes, and no spoke
//! is ever reached on a host key it was not registered with. A daemon host
//! may be a spoke of several hubs, once per hub and always with the same
//! pinned host key (ADR-157 Update R2, migration 072).

use std::sync::Arc;

use crate::domain::edge::{EdgeDaemon, EdgeDaemonRepository};
use crate::domain::edge_spoke::{
    Spoke, SpokeRegistration, SpokeRepoError, SpokeRepository, SSH_HUB_CAPABILITY,
};
use crate::domain::shared_kernel::{NodeId, TenantId};

#[derive(Debug, thiserror::Error)]
pub enum SpokeError {
    #[error("the spoke is not valid: {}", .0.join("; "))]
    Invalid(Vec<String>),
    #[error("no spoke {0}")]
    NotFound(String),
    #[error("a spoke named {0} already exists")]
    Exists(String),
    #[error("{0}")]
    Repository(String),
}

impl From<SpokeRepoError> for SpokeError {
    fn from(e: SpokeRepoError) -> Self {
        SpokeError::Repository(e.to_string())
    }
}

pub struct ManageSpokesService {
    edges: Arc<dyn EdgeDaemonRepository>,
    spokes: Arc<dyn SpokeRepository>,
}

impl ManageSpokesService {
    pub fn new(edges: Arc<dyn EdgeDaemonRepository>, spokes: Arc<dyn SpokeRepository>) -> Self {
        Self { edges, spokes }
    }

    /// The spoke `registration` describes and the hub that would reach it,
    /// or why it is not registered; nothing is stored.
    pub async fn check(
        &self,
        tenant: &TenantId,
        registration: SpokeRegistration,
        actor: &str,
    ) -> Result<(Spoke, EdgeDaemon), SpokeError> {
        let spoke = registration
            .validate(tenant, actor)
            .map_err(SpokeError::Invalid)?;
        let hub = self
            .edges
            .get(&spoke.hub)
            .await
            .map_err(|e| SpokeError::Repository(e.to_string()))?
            .filter(|e| &e.tenant_id == tenant)
            .ok_or_else(|| {
                SpokeError::Invalid(vec![format!(
                    "hub {} is not one of this tenant's edges",
                    spoke.hub
                )])
            })?;
        if !hub
            .capabilities
            .local_tools
            .iter()
            .any(|t| t == SSH_HUB_CAPABILITY)
        {
            return Err(SpokeError::Invalid(vec![format!(
                "edge {} ({}) does not declare the ssh-hub capability in its configuration",
                hub.node_id, hub.display_name
            )]));
        }
        if let Some(daemon) = &spoke.daemon {
            let ours = self
                .edges
                .get(daemon)
                .await
                .map_err(|e| SpokeError::Repository(e.to_string()))?
                .is_some_and(|e| &e.tenant_id == tenant);
            if !ours {
                return Err(SpokeError::Invalid(vec![format!(
                    "daemon {daemon} is not one of this tenant's edges"
                )]));
            }
            let entries = self.spokes.list_by_daemon(tenant, daemon).await?;
            if let Some(other) = entries.iter().find(|s| s.hub == spoke.hub) {
                return Err(SpokeError::Invalid(vec![format!(
                    "hub {} already reaches daemon {daemon} through spoke {}",
                    spoke.hub, other.name
                )]));
            }
            if let Some(other) = entries.iter().find(|s| s.host_key != spoke.host_key) {
                return Err(SpokeError::Invalid(vec![format!(
                    "daemon {daemon}'s host is pinned with another host key on spoke {}; a host \
                     has one host key",
                    other.name
                )]));
            }
        }
        Ok((spoke, hub))
    }

    pub async fn register(
        &self,
        tenant: &TenantId,
        registration: SpokeRegistration,
        actor: &str,
    ) -> Result<Spoke, SpokeError> {
        let (spoke, _) = self.check(tenant, registration, actor).await?;
        self.store(spoke).await
    }

    /// Register a spoke on a yes given while its hub was the one enrolled at
    /// `hub_enrolled_at` (RFC 3339): a hub enrolled again since is refused.
    pub async fn register_approved(
        &self,
        tenant: &TenantId,
        registration: SpokeRegistration,
        actor: &str,
        hub_enrolled_at: &str,
    ) -> Result<Spoke, SpokeError> {
        let (spoke, hub) = self.check(tenant, registration, actor).await?;
        if hub.enrolled_at.to_rfc3339() != hub_enrolled_at {
            return Err(SpokeError::Invalid(vec![format!(
                "hub {} was enrolled again after this registration was asked for; register the \
                 spoke again",
                spoke.hub
            )]));
        }
        self.store(spoke).await
    }

    async fn store(&self, spoke: Spoke) -> Result<Spoke, SpokeError> {
        match self.spokes.create(&spoke).await {
            Ok(()) => Ok(spoke),
            Err(SpokeRepoError::Exists) => Err(SpokeError::Exists(spoke.name)),
            Err(e) => Err(e.into()),
        }
    }

    pub async fn list(&self, tenant: &TenantId) -> Result<Vec<Spoke>, SpokeError> {
        Ok(self.spokes.list_by_tenant(tenant).await?)
    }

    pub async fn get(&self, tenant: &TenantId, id: &NodeId) -> Result<Spoke, SpokeError> {
        self.spokes
            .get(tenant, id)
            .await?
            .ok_or_else(|| SpokeError::NotFound(id.to_string()))
    }

    pub async fn delete(&self, tenant: &TenantId, id: &NodeId) -> Result<(), SpokeError> {
        if self.spokes.delete(tenant, id).await? {
            Ok(())
        } else {
            Err(SpokeError::NotFound(id.to_string()))
        }
    }
}

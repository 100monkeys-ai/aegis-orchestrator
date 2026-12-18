// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Resolves an [`EdgeTarget`] to a concrete `Vec<NodeId>` against the live
//! tenant-scoped edge population.

use std::collections::HashSet;
use std::sync::Arc;

use crate::domain::edge::{EdgeDaemonRepository, EdgeGroupRepository, EdgeRouterError, EdgeTarget};
use crate::domain::edge_spoke::{Spoke, SpokeRepository, SSH_HUB_CAPABILITY};
use crate::domain::shared_kernel::{NodeId, TenantId};
use crate::infrastructure::edge::EdgeConnectionRegistry;

pub struct EdgeFleetResolver {
    edge_repo: Arc<dyn EdgeDaemonRepository>,
    group_repo: Arc<dyn EdgeGroupRepository>,
    registry: EdgeConnectionRegistry,
    spoke_repo: Arc<dyn SpokeRepository>,
}

/// One host a target names: an enrolled daemon, reached over its own
/// stream, or a spoke, reached over SSH through its hub (ADR-157 D10).
#[derive(Debug, Clone)]
pub enum ResolvedHost {
    Daemon(NodeId),
    Spoke(Box<Spoke>),
}

impl EdgeFleetResolver {
    pub fn new(
        edge_repo: Arc<dyn EdgeDaemonRepository>,
        group_repo: Arc<dyn EdgeGroupRepository>,
        registry: EdgeConnectionRegistry,
        spoke_repo: Arc<dyn SpokeRepository>,
    ) -> Self {
        Self {
            edge_repo,
            group_repo,
            registry,
            spoke_repo,
        }
    }

    /// The tenant spokes this resolver reads.
    pub fn spokes(&self) -> &Arc<dyn SpokeRepository> {
        &self.spoke_repo
    }

    /// The hosts `target` names in `tenant`: its connected daemons, and its
    /// spokes whose hub is one of the tenant's connected edges declaring
    /// `ssh-hub`. A spoke of another tenant is never read, and a spoke whose
    /// hub is not one of this tenant's hubs is never reachable.
    pub async fn resolve_hosts(
        &self,
        tenant: &TenantId,
        target: &EdgeTarget,
    ) -> Result<Vec<ResolvedHost>, EdgeRouterError> {
        let spokes = self
            .spoke_repo
            .list_by_tenant(tenant)
            .await
            .map_err(|_| EdgeRouterError::NoMatchingEdges)?;
        let connected: HashSet<NodeId> = self.registry.connected_node_ids().into_iter().collect();
        let edges = self
            .edge_repo
            .list_by_tenant(tenant)
            .await
            .map_err(|_| EdgeRouterError::NoMatchingEdges)?;
        let hub_ok = |hub: &NodeId| {
            connected.contains(hub)
                && edges.iter().any(|e| {
                    &e.node_id == hub
                        && e.capabilities
                            .local_tools
                            .iter()
                            .any(|t| t == SSH_HUB_CAPABILITY)
                })
        };

        if let EdgeTarget::Node(id) = target {
            if let Some(spoke) = spokes.iter().find(|s| &s.id == id) {
                return if hub_ok(&spoke.hub) {
                    Ok(vec![ResolvedHost::Spoke(Box::new(spoke.clone()))])
                } else {
                    Err(EdgeRouterError::EdgeUnavailable { node_id: *id })
                };
            }
            return Ok(self
                .resolve(tenant, target)
                .await?
                .into_iter()
                .map(ResolvedHost::Daemon)
                .collect());
        }

        let daemons = match self.resolve(tenant, target).await {
            Ok(d) => d,
            Err(EdgeRouterError::NoMatchingEdges) => Vec::new(),
            Err(e) => return Err(e),
        };
        let (selector, pinned) = match target {
            EdgeTarget::Selector(sel) => (Some(sel.clone()), Vec::new()),
            EdgeTarget::Group(group_id) => {
                let group = self
                    .group_repo
                    .get(group_id)
                    .await
                    .map_err(|_| EdgeRouterError::GroupNotFound(*group_id))?
                    .filter(|g| &g.tenant_id == tenant)
                    .ok_or(EdgeRouterError::GroupNotFound(*group_id))?;
                (Some(group.selector), group.pinned_members)
            }
            _ => (None, Vec::new()),
        };
        let mut out: Vec<ResolvedHost> = daemons.into_iter().map(ResolvedHost::Daemon).collect();
        out.extend(
            spokes
                .into_iter()
                .filter(|s| hub_ok(&s.hub))
                .filter(|s| {
                    pinned.contains(&s.id)
                        || selector
                            .as_ref()
                            .is_none_or(|sel| s.capabilities().satisfies(sel))
                })
                .map(|s| ResolvedHost::Spoke(Box::new(s))),
        );
        if out.is_empty() {
            Err(EdgeRouterError::NoMatchingEdges)
        } else {
            Ok(out)
        }
    }

    pub async fn resolve(
        &self,
        tenant: &TenantId,
        target: &EdgeTarget,
    ) -> Result<Vec<NodeId>, EdgeRouterError> {
        let connected: HashSet<NodeId> = self.registry.connected_node_ids().into_iter().collect();
        let edges = self
            .edge_repo
            .list_by_tenant(tenant)
            .await
            .map_err(|_| EdgeRouterError::NoMatchingEdges)?;

        match target {
            EdgeTarget::Node(id) => {
                if let Some(e) = edges.iter().find(|e| e.node_id == *id) {
                    if connected.contains(&e.node_id) {
                        Ok(vec![*id])
                    } else {
                        Err(EdgeRouterError::EdgeUnavailable { node_id: *id })
                    }
                } else {
                    Err(EdgeRouterError::CrossTenantAccessDenied {
                        node_id: *id,
                        tenant: tenant.as_str().to_string(),
                    })
                }
            }
            EdgeTarget::Selector(sel) => {
                let out: Vec<NodeId> = edges
                    .iter()
                    .filter(|e| connected.contains(&e.node_id))
                    .filter(|e| e.capabilities.satisfies(sel))
                    .map(|e| e.node_id)
                    .collect();
                if out.is_empty() {
                    Err(EdgeRouterError::NoMatchingEdges)
                } else {
                    Ok(out)
                }
            }
            EdgeTarget::All => {
                let out: Vec<NodeId> = edges
                    .iter()
                    .filter(|e| connected.contains(&e.node_id))
                    .map(|e| e.node_id)
                    .collect();
                if out.is_empty() {
                    Err(EdgeRouterError::NoMatchingEdges)
                } else {
                    Ok(out)
                }
            }
            EdgeTarget::Group(group_id) => {
                let group = self
                    .group_repo
                    .get(group_id)
                    .await
                    .map_err(|_| EdgeRouterError::GroupNotFound(*group_id))?
                    .ok_or(EdgeRouterError::GroupNotFound(*group_id))?;
                if &group.tenant_id != tenant {
                    return Err(EdgeRouterError::GroupNotFound(*group_id));
                }
                let mut set: HashSet<NodeId> = edges
                    .iter()
                    .filter(|e| connected.contains(&e.node_id))
                    .filter(|e| e.capabilities.satisfies(&group.selector))
                    .map(|e| e.node_id)
                    .collect();
                for pinned in &group.pinned_members {
                    if connected.contains(pinned) && edges.iter().any(|e| &e.node_id == pinned) {
                        set.insert(*pinned);
                    }
                }
                if set.is_empty() {
                    return Err(EdgeRouterError::NoMatchingEdges);
                }
                Ok(set.into_iter().collect())
            }
        }
    }
}

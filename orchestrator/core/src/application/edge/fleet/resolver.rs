// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Resolves an [`EdgeTarget`] to a concrete `Vec<NodeId>` against the live
//! tenant-scoped edge population.

use std::collections::HashSet;
use std::sync::Arc;

use crate::domain::edge::{EdgeDaemonRepository, EdgeGroupRepository, EdgeRouterError, EdgeTarget};
use crate::domain::edge_ring::{effective_hub, HubRingRepository, RingState};
use crate::domain::edge_spoke::{Spoke, SpokeRepository, SSH_HUB_CAPABILITY};
use crate::domain::shared_kernel::{NodeId, TenantId};
use crate::infrastructure::edge::EdgeConnectionRegistry;

pub struct EdgeFleetResolver {
    edge_repo: Arc<dyn EdgeDaemonRepository>,
    group_repo: Arc<dyn EdgeGroupRepository>,
    registry: EdgeConnectionRegistry,
    spoke_repo: Arc<dyn SpokeRepository>,
    rings: Option<Arc<dyn HubRingRepository>>,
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
            rings: None,
        }
    }

    /// Route daemons that are members of a hub ring through the ring's
    /// effective hub (ADR-157 Update R3).
    pub fn with_rings(mut self, rings: Arc<dyn HubRingRepository>) -> Self {
        self.rings = Some(rings);
        self
    }

    /// The tenant spokes this resolver reads.
    pub fn spokes(&self) -> &Arc<dyn SpokeRepository> {
        &self.spoke_repo
    }

    /// The hub rings this resolver routes by, when it has them.
    pub fn rings(&self) -> Option<&Arc<dyn HubRingRepository>> {
        self.rings.as_ref()
    }

    /// The connection registry liveness is read from.
    pub fn registry(&self) -> &EdgeConnectionRegistry {
        &self.registry
    }

    /// The tenant's hubs that can reach a spoke now: its edges declaring
    /// `ssh-hub` whose daemons are connected.
    async fn live_hubs(&self, tenant: &TenantId) -> Result<HashSet<NodeId>, EdgeRouterError> {
        let connected: HashSet<NodeId> = self.registry.connected_node_ids().into_iter().collect();
        let edges = self
            .edge_repo
            .list_by_tenant(tenant)
            .await
            .map_err(|_| EdgeRouterError::NoMatchingEdges)?;
        Ok(edges
            .into_iter()
            .filter(|e| {
                connected.contains(&e.node_id)
                    && e.capabilities
                        .local_tools
                        .iter()
                        .any(|t| t == SSH_HUB_CAPABILITY)
            })
            .map(|e| e.node_id)
            .collect())
    }

    /// The spoke entry through which `daemon`'s host is reached now, never
    /// one whose hub is the daemon itself: for a ring member, the entry of
    /// the hub the ring assigned it, or of its nearest live predecessor
    /// while that hub is down within the grace; otherwise the first entry,
    /// by name, whose hub is live. `None` when the host is a spoke of no
    /// other hub.
    pub async fn route_for_daemon(
        &self,
        tenant: &TenantId,
        daemon: &NodeId,
    ) -> Result<Option<Spoke>, EdgeRouterError> {
        let entries = self
            .spoke_repo
            .list_by_daemon(tenant, daemon)
            .await
            .map_err(|_| EdgeRouterError::NoMatchingEdges)?;
        let ring = match &self.rings {
            Some(rings) => rings
                .ring_of(tenant, daemon)
                .await
                .map_err(|_| EdgeRouterError::NoMatchingEdges)?,
            None => None,
        };
        let live = self.live_hubs(tenant).await?;
        Ok(choose_route(&entries, ring.as_ref(), daemon, |h| live.contains(h)).cloned())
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
        let named: Vec<Spoke> = spokes
            .into_iter()
            .filter(|s| {
                pinned.contains(&s.id)
                    || selector
                        .as_ref()
                        .is_none_or(|sel| s.capabilities().satisfies(sel))
            })
            .collect();
        // A spoke entry that names a daemon is a route to that daemon's
        // host, not another host: the host is reached once, by its own
        // stream when it is connected, else through one route.
        let mut routed: HashSet<NodeId> = daemons.iter().copied().collect();
        let mut out: Vec<ResolvedHost> = daemons.into_iter().map(ResolvedHost::Daemon).collect();
        for s in named {
            match s.daemon {
                None => {
                    if hub_ok(&s.hub) {
                        out.push(ResolvedHost::Spoke(Box::new(s)));
                    }
                }
                Some(d) => {
                    if !routed.insert(d) {
                        continue;
                    }
                    if let Some(route) = self.route_for_daemon(tenant, &d).await? {
                        if hub_ok(&route.hub) {
                            out.push(ResolvedHost::Spoke(Box::new(route)));
                        }
                    }
                }
            }
        }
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

/// The spoke entry, among `entries` (one host's, one per hub), through
/// which `daemon`'s host is reached; `live` holds the hubs that can reach a
/// spoke now. A ring member is reached through the hub its ring assigned
/// it, or, while that hub is down and the ring has not yet re-homed it, the
/// nearest live predecessor that has an entry; any other host through the
/// first entry whose hub is live. An entry whose hub is the daemon itself
/// is never chosen. With no live hub, the entry the ring assigned (or the
/// first) is answered, so the failure names its hub.
pub fn choose_route<'a>(
    entries: &'a [Spoke],
    ring: Option<&RingState>,
    daemon: &NodeId,
    live: impl Fn(&NodeId) -> bool,
) -> Option<&'a Spoke> {
    let usable: Vec<&Spoke> = entries.iter().filter(|s| s.hub != *daemon).collect();
    let entry = |hub: &NodeId| usable.iter().copied().find(|s| s.hub == *hub);
    if let Some(state) = ring {
        let assigned = state.hub_of(daemon).flatten();
        if let Some(e) = assigned.filter(&live).and_then(|h| entry(&h)) {
            return Some(e);
        }
        let nearest = effective_hub(&state.ring.members, daemon, |m| {
            live(m) && entry(m).is_some()
        });
        if let Some(e) = nearest.and_then(|h| entry(&h)) {
            return Some(e);
        }
        if let Some(e) = assigned.and_then(|h| entry(&h)) {
            return Some(e);
        }
    }
    usable
        .iter()
        .copied()
        .find(|s| live(&s.hub))
        .or_else(|| usable.first().copied())
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Resolves an [`EdgeTarget`] to a concrete `Vec<NodeId>` against the live
//! tenant-scoped edge population.

use std::collections::HashMap;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};

use crate::domain::edge::{
    EdgeDaemonRepository, EdgeGroupRepository, EdgeRouterError, EdgeSelector, EdgeTarget,
};
use crate::domain::edge_ring::{effective_hub, HubRingRepository, RingState};
use crate::domain::edge_spoke::{Spoke, SpokeRepository, SSH_HUB_CAPABILITY};
use crate::domain::run_tree::HOST_CHECKOUT_TOOL;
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

impl ResolvedHost {
    /// Its id in a run: the daemon's, or the spoke's it is reached by.
    pub fn id(&self) -> NodeId {
        match self {
            Self::Daemon(id) => *id,
            Self::Spoke(spoke) => spoke.id,
        }
    }

    /// The edge that is sent what the host is to do: its own, or the hub of
    /// its spoke.
    pub fn edge(&self) -> NodeId {
        match self {
            Self::Daemon(id) => *id,
            Self::Spoke(spoke) => spoke.hub,
        }
    }

    /// The host itself, however it is reached.
    pub fn host(&self) -> NodeId {
        match self {
            Self::Daemon(id) => *id,
            Self::Spoke(spoke) => host_of(spoke),
        }
    }
}

/// The host a spoke entry leads to: its daemon's id, or the spoke's own when
/// it runs none.
fn host_of(spoke: &Spoke) -> NodeId {
    spoke.daemon.unwrap_or(spoke.id)
}

/// How the hosts a target names are reached for one tool (ADR-157 clause 29).
#[derive(Debug, Clone, Default)]
pub struct FleetReach {
    /// The hosts reached over their own edges' streams.
    pub own: Vec<NodeId>,
    /// The hosts whose own edges are away, each by the spoke entry of the
    /// live hub that reaches it now. Only a command and a checkout go this
    /// way.
    pub through: Vec<Spoke>,
    /// The edges the target names that nothing reaches, each with the words
    /// for the run's record.
    pub left_out: Vec<(NodeId, String)>,
}

/// Why a target reaches no host, and, where its one host is away, what that
/// means for the tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unreached {
    pub error: EdgeRouterError,
    pub why: Option<String>,
}

impl std::fmt::Display for Unreached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.why {
            Some(why) => write!(f, "{}; {why}", self.error),
            None => write!(f, "{}", self.error),
        }
    }
}

impl From<EdgeRouterError> for Unreached {
    fn from(error: EdgeRouterError) -> Self {
        Self { error, why: None }
    }
}

/// Whether `tool` runs through a host's hub while the host's own edge is
/// away: a command and a checkout do, and no other tool.
pub fn goes_through_a_hub(tool: &str) -> bool {
    tool == "cmd.run" || tool == HOST_CHECKOUT_TOOL
}

/// The words for a host that a command or a checkout does not reach.
const NO_LIVE_HUB: &str = "not reached: its own edge is away, and no live hub holds a spoke for it";

/// One host a target names, reached now or not.
#[derive(Debug, Clone)]
pub struct NamedHost {
    pub id: NodeId,
    pub name: String,
    /// When its edge daemon was enrolled; none for a spoke that runs none.
    pub enrolled_at: Option<DateTime<Utc>>,
    /// The spoke entries that lead to it.
    pub spokes: Vec<Spoke>,
    /// How it is reached now; none while nothing reaches it.
    pub reached: Option<ResolvedHost>,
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

    /// When the tenant's edge `id` was enrolled; none when it is not one of
    /// the tenant's edges.
    pub async fn enrolled_at(
        &self,
        tenant: &TenantId,
        id: &NodeId,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, EdgeRouterError> {
        let edge = self
            .edge_repo
            .get(id)
            .await
            .map_err(|_| EdgeRouterError::EdgeUnavailable { node_id: *id })?;
        Ok(edge
            .filter(|e| &e.tenant_id == tenant)
            .map(|e| e.enrolled_at))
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
            let own = self.resolve(tenant, target).await;
            // Its own stream is down: its host is reached as a spoke of the
            // hub that reaches it now, when one does.
            if matches!(own, Err(EdgeRouterError::EdgeUnavailable { .. })) {
                if let Some(route) = self.route_for_daemon(tenant, id).await? {
                    if hub_ok(&route.hub) {
                        return Ok(vec![ResolvedHost::Spoke(Box::new(route))]);
                    }
                }
            }
            return Ok(own?.into_iter().map(ResolvedHost::Daemon).collect());
        }

        let daemons = match self.resolve(tenant, target).await {
            Ok(d) => d,
            Err(EdgeRouterError::NoMatchingEdges) => Vec::new(),
            Err(e) => return Err(e),
        };
        let (selector, pinned) = self.selection(tenant, target).await?;
        let named: Vec<Spoke> = spokes
            .into_iter()
            .filter(|s| names_spoke(&selector, &pinned, s))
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
        // A host whose edge the target names and which is away, whatever its
        // spoke entry is tagged.
        for d in self.named_edges(tenant, target).await? {
            if !routed.insert(d) {
                continue;
            }
            if let Some(route) = self.route_for_daemon(tenant, &d).await? {
                if hub_ok(&route.hub) {
                    out.push(ResolvedHost::Spoke(Box::new(route)));
                }
            }
        }
        if out.is_empty() {
            Err(EdgeRouterError::NoMatchingEdges)
        } else {
            Ok(out)
        }
    }

    /// The tenant's edges a selector, a group or "all" names, connected or
    /// not. A target by id names one host, which resolves or is refused.
    async fn named_edges(
        &self,
        tenant: &TenantId,
        target: &EdgeTarget,
    ) -> Result<Vec<NodeId>, EdgeRouterError> {
        if matches!(target, EdgeTarget::Node(_)) {
            return Ok(Vec::new());
        }
        let (selector, pinned) = self.selection(tenant, target).await?;
        Ok(self
            .edge_repo
            .list_by_tenant(tenant)
            .await
            .map_err(|_| EdgeRouterError::NoMatchingEdges)?
            .into_iter()
            .filter(|e| {
                pinned.contains(&e.node_id)
                    || selector
                        .as_ref()
                        .is_none_or(|sel| e.capabilities.satisfies(sel))
            })
            .map(|e| e.node_id)
            .collect())
    }

    /// What `target` selects hosts by: its selector, none when it names every
    /// host, and the members its group pins.
    async fn selection(
        &self,
        tenant: &TenantId,
        target: &EdgeTarget,
    ) -> Result<(Option<EdgeSelector>, Vec<NodeId>), EdgeRouterError> {
        Ok(match target {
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
            EdgeTarget::Node(_) | EdgeTarget::All => (None, Vec::new()),
        })
    }

    /// Every host `target` names in `tenant`, each once, whether or not it is
    /// reached now: what a person is shown before an apply.
    pub async fn named_hosts(
        &self,
        tenant: &TenantId,
        target: &EdgeTarget,
    ) -> Result<Vec<NamedHost>, EdgeRouterError> {
        let reached = match self.resolve_hosts(tenant, target).await {
            Ok(hosts) => hosts,
            Err(EdgeRouterError::NoMatchingEdges | EdgeRouterError::EdgeUnavailable { .. }) => {
                Vec::new()
            }
            Err(e) => return Err(e),
        };
        let spokes = self
            .spoke_repo
            .list_by_tenant(tenant)
            .await
            .map_err(|_| EdgeRouterError::NoMatchingEdges)?;
        let edges = self
            .edge_repo
            .list_by_tenant(tenant)
            .await
            .map_err(|_| EdgeRouterError::NoMatchingEdges)?;

        let mut ids: Vec<NodeId> = reached.iter().map(ResolvedHost::host).collect();
        if let EdgeTarget::Node(id) = target {
            ids.push(spokes.iter().find(|s| &s.id == id).map_or(*id, host_of));
        } else {
            let (selector, pinned) = self.selection(tenant, target).await?;
            ids.extend(self.named_edges(tenant, target).await?);
            let named = spokes.iter().filter(|s| names_spoke(&selector, &pinned, s));
            ids.extend(named.map(host_of));
        }
        let mut seen = HashSet::new();
        ids.retain(|id| seen.insert(*id));

        Ok(ids
            .into_iter()
            .map(|id| {
                let edge = edges.iter().find(|e| e.node_id == id);
                let routes = spokes.iter().filter(|s| host_of(s) == id);
                let routes: Vec<Spoke> = routes.cloned().collect();
                NamedHost {
                    id,
                    name: edge
                        .map(|e| e.display_name.clone())
                        .or_else(|| routes.first().map(|s| s.name.clone()))
                        .unwrap_or_default(),
                    enrolled_at: edge.map(|e| e.enrolled_at),
                    reached: reached.iter().find(|r| r.host() == id).cloned(),
                    spokes: routes,
                }
            })
            .collect())
    }

    /// When each of the tenant's edges was enrolled.
    pub async fn enrolments(
        &self,
        tenant: &TenantId,
    ) -> Result<HashMap<NodeId, DateTime<Utc>>, EdgeRouterError> {
        let edges = self
            .edge_repo
            .list_by_tenant(tenant)
            .await
            .map_err(|_| EdgeRouterError::NoMatchingEdges)?;
        Ok(edges
            .into_iter()
            .map(|e| (e.node_id, e.enrolled_at))
            .collect())
    }

    /// The security contexts each of the tenant's edges said it holds; none
    /// for an edge that did not say.
    pub async fn declared_contexts(
        &self,
        tenant: &TenantId,
    ) -> Result<HashMap<NodeId, Option<Vec<String>>>, EdgeRouterError> {
        let edges = self
            .edge_repo
            .list_by_tenant(tenant)
            .await
            .map_err(|_| EdgeRouterError::NoMatchingEdges)?;
        Ok(edges
            .into_iter()
            .map(|e| (e.node_id, e.capabilities.security_contexts()))
            .collect())
    }

    /// The edges `target` names whose hosts are not among `hosts`, what it
    /// resolved to: away, and with no live hub that holds a spoke for them.
    pub async fn unreached(
        &self,
        tenant: &TenantId,
        target: &EdgeTarget,
        hosts: &[ResolvedHost],
    ) -> Result<Vec<NodeId>, EdgeRouterError> {
        let reached: HashSet<NodeId> = hosts
            .iter()
            .filter_map(|h| match h {
                ResolvedHost::Daemon(id) => Some(*id),
                ResolvedHost::Spoke(s) => s.daemon,
            })
            .collect();
        let named = self.named_edges(tenant, target).await?;
        Ok(named
            .into_iter()
            .filter(|id| !reached.contains(id))
            .collect())
    }

    /// The hosts `target` names that a tool run on `resolved`, each on its
    /// own edge, does not reach, with the words for the run's record.
    pub async fn left_out(
        &self,
        tenant: &TenantId,
        target: &EdgeTarget,
        resolved: &[NodeId],
    ) -> Result<Vec<(NodeId, String)>, EdgeRouterError> {
        let hosts: Vec<ResolvedHost> = resolved.iter().copied().map(ResolvedHost::Daemon).collect();
        let away = self.unreached(tenant, target, &hosts).await?;
        Ok(away
            .into_iter()
            .map(|id| {
                let why = "not reached: its own edge is away, and this tool runs only there";
                (id, why.to_string())
            })
            .collect())
    }

    /// How `tool` reaches the hosts `target` names in `tenant` (ADR-157
    /// clause 29). A command or a checkout on a host whose own edge is away
    /// goes through the host's live hub; any other tool runs only on a
    /// host's own edge. An edge that nothing reaches is named, with why. A
    /// target that names one host and does not reach it is refused, with
    /// why.
    pub async fn reach(
        &self,
        tenant: &TenantId,
        target: &EdgeTarget,
        tool: &str,
    ) -> Result<FleetReach, Unreached> {
        let through_a_hub = goes_through_a_hub(tool);
        if let EdgeTarget::Node(id) = target {
            let error = match self.resolve(tenant, target).await {
                Ok(own) => {
                    return Ok(FleetReach {
                        own,
                        ..FleetReach::default()
                    })
                }
                Err(e @ EdgeRouterError::EdgeUnavailable { .. }) => e,
                Err(e) => return Err(e.into()),
            };
            let refused = |why: String| Unreached {
                error: error.clone(),
                why: Some(why),
            };
            if !through_a_hub {
                let why = "its own edge is away, and this tool runs only there";
                return Err(refused(why.to_string()));
            }
            let route = self.route_for_daemon(tenant, id).await?;
            let live = self.live_hubs(tenant).await?;
            return match route {
                Some(route) if live.contains(&route.hub) => Ok(FleetReach {
                    through: vec![route],
                    ..FleetReach::default()
                }),
                Some(route) => Err(refused(format!(
                    "its own edge is away, and so is hub {}, which holds a spoke for it",
                    route.hub
                ))),
                None => {
                    let why = "its own edge is away, and no hub holds a spoke for it";
                    Err(refused(why.to_string()))
                }
            };
        }

        if !through_a_hub {
            let own = self.resolve(tenant, target).await?;
            let left_out = self.left_out(tenant, target, &own).await?;
            return Ok(FleetReach {
                own,
                through: Vec::new(),
                left_out,
            });
        }
        let hosts = self.resolve_hosts(tenant, target).await?;
        let away = self.unreached(tenant, target, &hosts).await?;
        let mut reach = FleetReach::default();
        for host in hosts {
            match host {
                ResolvedHost::Daemon(id) => reach.own.push(id),
                // A spoke that runs no edge is no host of an edge call.
                ResolvedHost::Spoke(spoke) if spoke.daemon.is_some() => reach.through.push(*spoke),
                ResolvedHost::Spoke(_) => {}
            }
        }
        if reach.own.is_empty() && reach.through.is_empty() {
            return Err(EdgeRouterError::NoMatchingEdges.into());
        }
        let away = away.into_iter();
        reach.left_out = away.map(|id| (id, NO_LIVE_HUB.to_string())).collect();
        Ok(reach)
    }

    /// The name a person knows each host of `tenant` by, by the ids a run
    /// may name it by: its edge's, and those of the spokes that lead to it.
    /// Empty when they cannot be read.
    pub async fn host_names(&self, tenant: &TenantId) -> BTreeMap<String, String> {
        let edges = self.edge_repo.list_by_tenant(tenant).await;
        let mut names: BTreeMap<String, String> = edges
            .unwrap_or_default()
            .into_iter()
            .filter(|edge| !edge.display_name.is_empty())
            .map(|edge| (edge.node_id.to_string(), edge.display_name))
            .collect();
        let spokes = self.spoke_repo.list_by_tenant(tenant).await;
        for spoke in spokes.unwrap_or_default() {
            let edge = spoke.daemon.and_then(|id| names.get(&id.to_string()));
            let name = edge.cloned().unwrap_or(spoke.name);
            names.insert(spoke.id.to_string(), name);
        }
        names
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
                let out: Vec<NodeId> = edges
                    .iter()
                    .filter(|e| connected.contains(&e.node_id))
                    .filter(|e| group.has(e))
                    .map(|e| e.node_id)
                    .collect();
                if out.is_empty() {
                    return Err(EdgeRouterError::NoMatchingEdges);
                }
                Ok(out)
            }
        }
    }
}

/// Whether a target that selects by `selector` and `pinned` names `spoke`.
fn names_spoke(selector: &Option<EdgeSelector>, pinned: &[NodeId], spoke: &Spoke) -> bool {
    pinned.contains(&spoke.id)
        || selector
            .as_ref()
            .is_none_or(|sel| spoke.capabilities().satisfies(sel))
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

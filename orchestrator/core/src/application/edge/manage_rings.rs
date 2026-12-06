// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Declare a tenant's hub rings and heal them (ADR-157 Update R1 to R6).
//!
//! A ring is declared only over the tenant's own edges, each declaring
//! `ssh-hub`, and only once every member is a spoke of every other member's
//! hub (R2): healing then only chooses among entries already trusted.
//!
//! [`ManageRingsService::heal_once`] observes which members' daemons are
//! connected (the cluster's record of edge streams), steps every ring with
//! its grace and hold (R4), and records the step and its moves (R5). Every
//! process of a cluster runs the healer; a step recorded first by another
//! process is dropped, so a move is kept once.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::domain::edge::EdgeDaemonRepository;
use crate::domain::edge_ring::{
    entry_for, heal_step, missing_trust, HubRingDeclaration, HubRingRepository, RingMove,
    RingMoveRecord, RingRepoError, RingState,
};
use crate::domain::edge_spoke::{SpokeRepository, SSH_HUB_CAPABILITY};
use crate::domain::shared_kernel::{NodeId, TenantId};
use crate::infrastructure::edge::EdgeConnectionRegistry;

/// How often the healer looks at the rings when the node names nothing.
pub const DEFAULT_HEAL_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum RingError {
    #[error("the ring is not valid: {}", .0.join("; "))]
    Invalid(Vec<String>),
    #[error("no ring {0}")]
    NotFound(String),
    #[error("a ring named {0} already exists, or one of its members is in another ring")]
    Exists(String),
    #[error("{0}")]
    Repository(String),
}

impl From<RingRepoError> for RingError {
    fn from(e: RingRepoError) -> Self {
        RingError::Repository(e.to_string())
    }
}

pub struct ManageRingsService {
    edges: Arc<dyn EdgeDaemonRepository>,
    spokes: Arc<dyn SpokeRepository>,
    rings: Arc<dyn HubRingRepository>,
    registry: EdgeConnectionRegistry,
}

impl ManageRingsService {
    pub fn new(
        edges: Arc<dyn EdgeDaemonRepository>,
        spokes: Arc<dyn SpokeRepository>,
        rings: Arc<dyn HubRingRepository>,
        registry: EdgeConnectionRegistry,
    ) -> Self {
        Self {
            edges,
            spokes,
            rings,
            registry,
        }
    }

    /// Declare a ring. Refused, with every reason, unless each member is one
    /// of the tenant's edges declaring `ssh-hub` and every member is already
    /// a spoke of every other member's hub with one pinned host key.
    pub async fn declare(
        &self,
        tenant: &TenantId,
        declaration: HubRingDeclaration,
        actor: &str,
    ) -> Result<RingState, RingError> {
        let name = declaration.name.clone();
        let ring = declaration
            .validate(tenant, actor)
            .map_err(RingError::Invalid)?;
        let mut problems = Vec::new();
        let edges = self
            .edges
            .list_by_tenant(tenant)
            .await
            .map_err(|e| RingError::Repository(e.to_string()))?;
        for m in &ring.members {
            match edges.iter().find(|e| &e.node_id == m) {
                None => problems.push(format!("member {m} is not one of this tenant's edges")),
                Some(e)
                    if !e
                        .capabilities
                        .local_tools
                        .iter()
                        .any(|t| t == SSH_HUB_CAPABILITY) =>
                {
                    problems.push(format!(
                        "member {m} ({}) does not declare the ssh-hub capability: every ring \
                         member is a hub",
                        e.display_name
                    ));
                }
                Some(_) => {}
            }
        }
        let spokes = self
            .spokes
            .list_by_tenant(tenant)
            .await
            .map_err(|e| RingError::Repository(e.to_string()))?;
        problems.extend(missing_trust(&ring.members, &spokes));
        if !problems.is_empty() {
            return Err(RingError::Invalid(problems));
        }
        let health = ring.initial_health(Utc::now());
        match self.rings.create(&ring, &health).await {
            Ok(()) => Ok(RingState {
                ring,
                health,
                revision: 0,
            }),
            Err(RingRepoError::Exists) => Err(RingError::Exists(name)),
            Err(e) => Err(e.into()),
        }
    }

    pub async fn list(&self, tenant: &TenantId) -> Result<Vec<RingState>, RingError> {
        Ok(self.rings.list_by_tenant(tenant).await?)
    }

    pub async fn get(&self, tenant: &TenantId, id: &Uuid) -> Result<RingState, RingError> {
        self.rings
            .get(tenant, id)
            .await?
            .ok_or_else(|| RingError::NotFound(id.to_string()))
    }

    /// Remove a ring. Its moves stay: they are evidence.
    pub async fn delete(&self, tenant: &TenantId, id: &Uuid) -> Result<(), RingError> {
        if self.rings.delete(tenant, id).await? {
            Ok(())
        } else {
            Err(RingError::NotFound(id.to_string()))
        }
    }

    pub async fn moves(
        &self,
        tenant: &TenantId,
        id: &Uuid,
    ) -> Result<Vec<RingMoveRecord>, RingError> {
        self.get(tenant, id).await?;
        Ok(self.rings.moves(tenant, id).await?)
    }

    /// Step every ring once at `now` against the connected edges, and record
    /// each step that changed anything. Returns the moves recorded here.
    pub async fn heal_once(&self, now: DateTime<Utc>) -> Result<Vec<RingMove>, RingError> {
        let live: HashSet<NodeId> = self.registry.connected_node_ids().into_iter().collect();
        let mut recorded = Vec::new();
        for mut state in self.rings.list_all().await? {
            let before = state.health.clone();
            let moves = heal_step(&state.ring, &mut state.health, &live, now);
            if state.health == before {
                continue;
            }
            let spokes = self
                .spokes
                .list_by_tenant(&state.ring.tenant_id)
                .await
                .map_err(|e| RingError::Repository(e.to_string()))?;
            let with_entries: Vec<(RingMove, Option<NodeId>)> = moves
                .iter()
                .map(|m| {
                    let entry =
                        m.to.and_then(|to| entry_for(&spokes, &to, &m.member))
                            .map(|s| s.id);
                    (m.clone(), entry)
                })
                .collect();
            match self
                .rings
                .record_step(&state.ring, state.revision, &state.health, &with_entries)
                .await
            {
                Ok(()) => {
                    for m in &moves {
                        tracing::warn!(
                            ring = %m.ring,
                            ring_id = %m.ring_id,
                            member = %m.member,
                            from = ?m.from.map(|n| n.to_string()),
                            to = ?m.to.map(|n| n.to_string()),
                            reason = m.reason.action(),
                            "hub ring move"
                        );
                    }
                    recorded.extend(moves);
                }
                Err(RingRepoError::Stale) => {
                    tracing::debug!(ring = %state.ring.name, "ring step recorded elsewhere first");
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(recorded)
    }

    /// Run [`Self::heal_once`] every `every`, for the life of the process.
    pub fn spawn_healer(self: Arc<Self>, every: Duration) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                if let Err(e) = self.heal_once(Utc::now()).await {
                    tracing::error!(error = %e, "the hub ring healer could not step the rings");
                }
            }
        })
    }
}

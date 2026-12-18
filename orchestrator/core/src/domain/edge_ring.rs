// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Hub rings: hubs that heal their own ring (ADR-157 Update R1 to R6)
//!
//! A tenant may declare an ordered **hub ring** over its edges. Every member
//! is a hub (it declares `ssh-hub`) and a spoke: the platform's ring is
//! nuclear-vm-1 → aegis-node-1 → aegis-node-2 → aegis-node-3 → nuclear-vm-1,
//! each member reached by the member before it.
//!
//! - **R2, trust ahead.** A ring is declared only when every member is
//!   already a spoke of every other member's hub: one spoke entry per
//!   (hub, member), each pinning the member's host key and naming the hub's
//!   key by its store path. Healing only chooses among those entries; it
//!   never pins a key, adds a key or widens a context.
//! - **R3, the effective hub.** A member's effective hub is the nearest live
//!   predecessor in the declared order, never itself: [`effective_hub`], a
//!   pure function of the order and the live set.
//! - **R4, hysteresis.** The live set the ring is computed from is
//!   *settled*: a member leaves it after it has been down for the ring's
//!   grace period, and comes back after it has been up for the longer hold
//!   period ([`heal_step`]). A flapping member does not churn the ring.
//! - **R5, evidence.** Every change of a member's hub is a [`RingMove`],
//!   kept in a digest chain per ring and in the audit log.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::domain::edge_spoke::Spoke;
use crate::domain::shared_kernel::{NodeId, TenantId};

/// The grace period when a ring names none: how long a member must be down
/// before its spoke re-homes.
pub const DEFAULT_GRACE_SECONDS: u32 = 120;
/// The hold period when a ring names none: how long a member must be back
/// before the declared ring is restored. Always longer than the grace.
pub const DEFAULT_HOLD_SECONDS: u32 = 600;
/// The shortest grace a ring may name, so one missed reconnect does not
/// move a spoke.
pub const MIN_GRACE_SECONDS: u32 = 10;
/// The most members a ring may have.
pub const MAX_MEMBERS: usize = 64;

/// A declared hub ring.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubRing {
    pub id: Uuid,
    pub tenant_id: TenantId,
    pub name: String,
    /// The declared order: each member is reached by the one before it, the
    /// first by the last.
    pub members: Vec<NodeId>,
    pub grace_seconds: u32,
    pub hold_seconds: u32,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

/// What a person, a workflow or Zaru sends to declare a ring.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubRingDeclaration {
    pub name: String,
    /// Edge ids in ring order.
    pub members: Vec<String>,
    #[serde(default)]
    pub grace_seconds: Option<u32>,
    #[serde(default)]
    pub hold_seconds: Option<u32>,
}

impl HubRingDeclaration {
    /// The ring this declaration describes, or every problem with it. The
    /// members' standing (edges of the tenant, hubs, trust provisioned) is
    /// checked by the service against the stores.
    pub fn validate(self, tenant: &TenantId, actor: &str) -> Result<HubRing, Vec<String>> {
        let mut problems = Vec::new();
        let name_ok = !self.name.is_empty()
            && self.name.len() <= 128
            && self
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if !name_ok {
            problems.push("name must be 1 to 128 letters, digits, '-', '_' or '.'".into());
        }
        if self.members.len() < 2 {
            problems
                .push("a ring needs at least two members: a member is never its own hub".into());
        }
        if self.members.len() > MAX_MEMBERS {
            problems.push(format!("a ring has at most {MAX_MEMBERS} members"));
        }
        let mut members = Vec::new();
        let mut seen = HashSet::new();
        for m in &self.members {
            match NodeId::from_string(m) {
                Ok(id) if !seen.insert(id) => {
                    problems.push(format!("member {m} is named twice"));
                }
                Ok(id) => members.push(id),
                Err(_) => problems.push(format!("member {m:?} is not an edge id")),
            }
        }
        let grace = self.grace_seconds.unwrap_or(DEFAULT_GRACE_SECONDS);
        let hold = self.hold_seconds.unwrap_or(DEFAULT_HOLD_SECONDS);
        if grace < MIN_GRACE_SECONDS {
            problems.push(format!(
                "grace_seconds is {grace}, under the {MIN_GRACE_SECONDS} s minimum"
            ));
        }
        if hold <= grace {
            problems.push(format!(
                "hold_seconds ({hold}) must be longer than grace_seconds ({grace}), so a \
                 returning hub is trusted only after it has stayed up"
            ));
        }
        if !problems.is_empty() {
            return Err(problems);
        }
        Ok(HubRing {
            id: Uuid::new_v4(),
            tenant_id: tenant.clone(),
            name: self.name,
            members,
            grace_seconds: grace,
            hold_seconds: hold,
            created_by: actor.to_string(),
            created_at: Utc::now(),
        })
    }
}

impl HubRing {
    /// The member's declared hub: the member before it, the first's being
    /// the last. `None` for a node that is not a member.
    pub fn declared_hub(&self, member: &NodeId) -> Option<NodeId> {
        let i = self.members.iter().position(|m| m == member)?;
        let n = self.members.len();
        Some(self.members[(i + n - 1) % n])
    }

    /// The ring's state at its declaration: every member taken as live and
    /// settled, each reached by its declared hub.
    pub fn initial_health(&self, now: DateTime<Utc>) -> Vec<MemberHealth> {
        let now = chrono::SubsecRound::trunc_subsecs(now, 6);
        self.members
            .iter()
            .map(|m| MemberHealth {
                node: *m,
                live: true,
                settled: true,
                changed_at: now,
                hub: self.declared_hub(m),
                hub_since: now,
            })
            .collect()
    }
}

/// R3: the member's effective hub, the nearest predecessor in `order` that
/// `live` holds, never the member itself. `None` when no other member is
/// live, or when `member` is not in `order`.
pub fn effective_hub(
    order: &[NodeId],
    member: &NodeId,
    live: impl Fn(&NodeId) -> bool,
) -> Option<NodeId> {
    let i = order.iter().position(|m| m == member)?;
    let n = order.len();
    (1..n).map(|k| order[(i + n - k) % n]).find(live)
}

/// R2: what is missing for the ring to heal without new trust. Every member
/// must be a spoke of every other member's hub (one entry per (hub,
/// member), naming the member as its daemon), and every entry for a member
/// must pin the same host key. Empty when the ring may be declared.
pub fn missing_trust(members: &[NodeId], spokes: &[Spoke]) -> Vec<String> {
    let mut out = Vec::new();
    for m in members {
        let entries: Vec<&Spoke> = spokes.iter().filter(|s| s.daemon == Some(*m)).collect();
        for h in members.iter().filter(|h| *h != m) {
            if !entries.iter().any(|s| s.hub == *h) {
                out.push(format!(
                    "member {m} is not a spoke of hub {h}: register it (its pinned host key and \
                     the hub's key path) before the ring is declared"
                ));
            }
        }
        let split = entries
            .first()
            .is_some_and(|first| entries.iter().any(|s| s.host_key != first.host_key));
        if split {
            out.push(format!(
                "member {m}'s spoke entries pin different host keys; a member has one host key"
            ));
        }
    }
    out
}

/// One member's place in the ring's healing: what was last seen of its
/// connection, whether the ring counts it live, and the hub that reaches it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberHealth {
    pub node: NodeId,
    /// Its daemon's connection was up when last observed.
    pub live: bool,
    /// The ring counts it live (R4): it left after `grace` down and came
    /// back after `hold` up.
    pub settled: bool,
    /// When `live` last changed.
    pub changed_at: DateTime<Utc>,
    /// The hub that reaches it now; `None` when no other member is live.
    pub hub: Option<NodeId>,
    pub hub_since: DateTime<Utc>,
}

/// Why a member's hub changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoveReason {
    /// Its hub was down past the grace period; the nearest live predecessor
    /// reaches it now.
    Rehome,
    /// Its declared hub was back past the hold period and reaches it again.
    Restore,
    /// No other member is live: nothing reaches it until one returns.
    Isolated,
}

impl MoveReason {
    /// The audit action for a move of this kind.
    pub fn action(&self) -> &'static str {
        match self {
            MoveReason::Rehome => "edge.ring.rehome",
            MoveReason::Restore => "edge.ring.restore",
            MoveReason::Isolated => "edge.ring.isolated",
        }
    }
}

/// R5: one change of a member's hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RingMove {
    pub ring_id: Uuid,
    pub ring: String,
    /// The member whose hub changed: the spoke.
    pub member: NodeId,
    pub from: Option<NodeId>,
    pub to: Option<NodeId>,
    pub reason: MoveReason,
    pub at: DateTime<Utc>,
}

/// A move as it is kept: in its ring's digest chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RingMoveRecord {
    #[serde(flatten)]
    pub event: RingMove,
    /// The spoke entry the new hub reaches the member through.
    pub spoke_id: Option<NodeId>,
    /// Hex SHA-256 of the record before it in this ring; empty for the first.
    pub prev_digest: String,
    /// Hex SHA-256 over `prev_digest` and this record's fields.
    pub digest: String,
}

impl RingMoveRecord {
    /// Seal `event` after `prev_digest`.
    pub fn seal(event: RingMove, spoke_id: Option<NodeId>, prev_digest: &str) -> Self {
        let digest = move_digest(&event, spoke_id.as_ref(), prev_digest);
        Self {
            event,
            spoke_id,
            prev_digest: prev_digest.to_string(),
            digest,
        }
    }

    /// True when this record's digest is the one its fields give.
    pub fn verifies(&self) -> bool {
        self.digest == move_digest(&self.event, self.spoke_id.as_ref(), &self.prev_digest)
    }
}

fn move_digest(event: &RingMove, spoke_id: Option<&NodeId>, prev: &str) -> String {
    let opt = |n: Option<&NodeId>| n.map(|n| n.to_string()).unwrap_or_default();
    let line = format!(
        "{prev}|{}|{}|{}|{}|{}|{}|{}|{}",
        event.ring_id,
        event.ring,
        event.member,
        opt(event.from.as_ref()),
        opt(event.to.as_ref()),
        event.reason.action(),
        event
            .at
            .to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        opt(spoke_id),
    );
    hex::encode(Sha256::digest(line.as_bytes()))
}

/// R3 and R4: observe `live_now` at `now`, settle each member's liveness
/// with the ring's grace and hold, and give every member the nearest
/// settled-live predecessor as its hub. `health` is updated in place, in
/// ring order; the moves are returned in ring order. The same inputs always
/// give the same ring.
pub fn heal_step(
    ring: &HubRing,
    health: &mut [MemberHealth],
    live_now: &HashSet<NodeId>,
    now: DateTime<Utc>,
) -> Vec<RingMove> {
    // Microseconds, as the store keeps them, so a sealed move verifies
    // after it is read back.
    let now = chrono::SubsecRound::trunc_subsecs(now, 6);
    let grace = chrono::Duration::seconds(i64::from(ring.grace_seconds));
    let hold = chrono::Duration::seconds(i64::from(ring.hold_seconds));
    for h in health.iter_mut() {
        let live = live_now.contains(&h.node);
        if live != h.live {
            h.live = live;
            h.changed_at = now;
        }
        let steady = now - h.changed_at;
        if h.settled && !h.live && steady >= grace {
            h.settled = false;
        } else if !h.settled && h.live && steady >= hold {
            h.settled = true;
        }
    }
    let settled: HashSet<NodeId> = health
        .iter()
        .filter(|h| h.settled)
        .map(|h| h.node)
        .collect();
    let mut moves = Vec::new();
    for h in health.iter_mut() {
        let to = effective_hub(&ring.members, &h.node, |m| settled.contains(m));
        if to == h.hub {
            continue;
        }
        let reason = match to {
            None => MoveReason::Isolated,
            Some(t) if Some(t) == ring.declared_hub(&h.node) => MoveReason::Restore,
            Some(_) => MoveReason::Rehome,
        };
        moves.push(RingMove {
            ring_id: ring.id,
            ring: ring.name.clone(),
            member: h.node,
            from: h.hub,
            to,
            reason,
            at: now,
        });
        h.hub = to;
        h.hub_since = now;
    }
    moves
}

/// The spoke entry through which `hub` reaches `member`, among `spokes`.
pub fn entry_for<'a>(spokes: &'a [Spoke], hub: &NodeId, member: &NodeId) -> Option<&'a Spoke> {
    spokes
        .iter()
        .find(|s| s.hub == *hub && s.daemon == Some(*member))
}

#[derive(Debug, thiserror::Error)]
pub enum RingRepoError {
    #[error("a ring with that name already exists in this tenant, or a member is in another ring")]
    Exists,
    /// Another process recorded a step first; this one is dropped.
    #[error("the ring changed under this step")]
    Stale,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// A ring with its healing state, in ring order, and the revision a step
/// must name to record over it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RingState {
    pub ring: HubRing,
    pub health: Vec<MemberHealth>,
    pub revision: i64,
}

impl RingState {
    /// The hub that reaches `member` now, when it is a member.
    pub fn hub_of(&self, member: &NodeId) -> Option<Option<NodeId>> {
        self.health
            .iter()
            .find(|h| h.node == *member)
            .map(|h| h.hub)
    }
}

/// Where rings, their healing state and their moves are kept. Every read
/// but [`HubRingRepository::list_all`] (the healer's) is scoped to a tenant.
#[async_trait::async_trait]
pub trait HubRingRepository: Send + Sync {
    /// Keep a new ring with its initial health. A name already used in the
    /// tenant, or a member already in a ring, is [`RingRepoError::Exists`].
    async fn create(&self, ring: &HubRing, health: &[MemberHealth]) -> Result<(), RingRepoError>;
    async fn get(&self, tenant: &TenantId, id: &Uuid) -> Result<Option<RingState>, RingRepoError>;
    async fn list_by_tenant(&self, tenant: &TenantId) -> Result<Vec<RingState>, RingRepoError>;
    async fn list_all(&self) -> Result<Vec<RingState>, RingRepoError>;
    /// The ring `member` belongs to in `tenant`, if any.
    async fn ring_of(
        &self,
        tenant: &TenantId,
        member: &NodeId,
    ) -> Result<Option<RingState>, RingRepoError>;
    /// True when a ring was removed.
    async fn delete(&self, tenant: &TenantId, id: &Uuid) -> Result<bool, RingRepoError>;
    /// Record a step over `revision`: the new health and the moves it made,
    /// each sealed after the ring's last move and written to the audit log.
    /// [`RingRepoError::Stale`] when another step was recorded first.
    async fn record_step(
        &self,
        ring: &HubRing,
        revision: i64,
        health: &[MemberHealth],
        moves: &[(RingMove, Option<NodeId>)],
    ) -> Result<(), RingRepoError>;
    /// The ring's moves, oldest first.
    async fn moves(
        &self,
        tenant: &TenantId,
        id: &Uuid,
    ) -> Result<Vec<RingMoveRecord>, RingRepoError>;
}

/// Rings in memory, for tests.
#[derive(Default)]
pub struct InMemoryHubRingRepository {
    rings: parking_lot::Mutex<Vec<RingState>>,
    moves: parking_lot::Mutex<Vec<RingMoveRecord>>,
}

#[async_trait::async_trait]
impl HubRingRepository for InMemoryHubRingRepository {
    async fn create(&self, ring: &HubRing, health: &[MemberHealth]) -> Result<(), RingRepoError> {
        let mut rings = self.rings.lock();
        if rings.iter().any(|r| {
            (r.ring.tenant_id == ring.tenant_id && r.ring.name == ring.name)
                || r.ring.members.iter().any(|m| ring.members.contains(m))
        }) {
            return Err(RingRepoError::Exists);
        }
        rings.push(RingState {
            ring: ring.clone(),
            health: health.to_vec(),
            revision: 0,
        });
        Ok(())
    }
    async fn get(&self, tenant: &TenantId, id: &Uuid) -> Result<Option<RingState>, RingRepoError> {
        Ok(self
            .rings
            .lock()
            .iter()
            .find(|r| &r.ring.tenant_id == tenant && &r.ring.id == id)
            .cloned())
    }
    async fn list_by_tenant(&self, tenant: &TenantId) -> Result<Vec<RingState>, RingRepoError> {
        Ok(self
            .rings
            .lock()
            .iter()
            .filter(|r| &r.ring.tenant_id == tenant)
            .cloned()
            .collect())
    }
    async fn list_all(&self) -> Result<Vec<RingState>, RingRepoError> {
        Ok(self.rings.lock().clone())
    }
    async fn ring_of(
        &self,
        tenant: &TenantId,
        member: &NodeId,
    ) -> Result<Option<RingState>, RingRepoError> {
        Ok(self
            .rings
            .lock()
            .iter()
            .find(|r| &r.ring.tenant_id == tenant && r.ring.members.contains(member))
            .cloned())
    }
    async fn delete(&self, tenant: &TenantId, id: &Uuid) -> Result<bool, RingRepoError> {
        let mut rings = self.rings.lock();
        let before = rings.len();
        rings.retain(|r| !(&r.ring.tenant_id == tenant && &r.ring.id == id));
        Ok(rings.len() != before)
    }
    async fn record_step(
        &self,
        ring: &HubRing,
        revision: i64,
        health: &[MemberHealth],
        moves: &[(RingMove, Option<NodeId>)],
    ) -> Result<(), RingRepoError> {
        let mut rings = self.rings.lock();
        let state = rings
            .iter_mut()
            .find(|r| r.ring.id == ring.id)
            .ok_or(RingRepoError::Stale)?;
        if state.revision != revision {
            return Err(RingRepoError::Stale);
        }
        state.health = health.to_vec();
        state.revision += 1;
        let mut kept = self.moves.lock();
        for (event, spoke) in moves {
            let prev = kept
                .iter()
                .rev()
                .find(|m| m.event.ring_id == ring.id)
                .map(|m| m.digest.clone())
                .unwrap_or_default();
            kept.push(RingMoveRecord::seal(event.clone(), *spoke, &prev));
        }
        Ok(())
    }
    async fn moves(
        &self,
        tenant: &TenantId,
        id: &Uuid,
    ) -> Result<Vec<RingMoveRecord>, RingRepoError> {
        let ours = self
            .rings
            .lock()
            .iter()
            .any(|r| &r.ring.tenant_id == tenant && &r.ring.id == id);
        if !ours {
            return Ok(Vec::new());
        }
        Ok(self
            .moves
            .lock()
            .iter()
            .filter(|m| &m.event.ring_id == id)
            .cloned()
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::edge_spoke::SpokeRegistration;

    const HOST_KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIazEu89wgQZ4bqs3d63QSMzYVa0MuJ2e2gKTKqu+UUO";

    fn tenant() -> TenantId {
        TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap()
    }

    /// The platform's ring: nuclear-vm-1, aegis-node-1, -2, -3.
    fn platform() -> (HubRing, [NodeId; 4]) {
        let ids = [NodeId::new(), NodeId::new(), NodeId::new(), NodeId::new()];
        let ring = HubRingDeclaration {
            name: "platform".into(),
            members: ids.iter().map(|m| m.to_string()).collect(),
            grace_seconds: Some(60),
            hold_seconds: Some(300),
        }
        .validate(&tenant(), "user-1")
        .unwrap();
        (ring, ids)
    }

    fn live(of: &[NodeId]) -> HashSet<NodeId> {
        of.iter().copied().collect()
    }

    fn at(t0: DateTime<Utc>, s: i64) -> DateTime<Utc> {
        t0 + chrono::Duration::seconds(s)
    }

    fn hubs(health: &[MemberHealth]) -> Vec<Option<NodeId>> {
        health.iter().map(|h| h.hub).collect()
    }

    #[test]
    fn the_effective_hub_is_the_nearest_live_predecessor_and_never_the_member() {
        let (ring, [a, b, c, d]) = platform();
        let all = live(&[a, b, c, d]);
        let o = &ring.members;
        assert_eq!(effective_hub(o, &b, |m| all.contains(m)), Some(a));
        assert_eq!(
            effective_hub(o, &a, |m| all.contains(m)),
            Some(d),
            "the first's is the last"
        );
        let no_a = live(&[b, c, d]);
        assert_eq!(effective_hub(o, &b, |m| no_a.contains(m)), Some(d));
        let only_b_c = live(&[b, c]);
        assert_eq!(effective_hub(o, &b, |m| only_b_c.contains(m)), Some(c));
        let only_b = live(&[b]);
        assert_eq!(
            effective_hub(o, &b, |m| only_b.contains(m)),
            None,
            "never itself"
        );
        assert_eq!(effective_hub(o, &NodeId::new(), |_| true), None);
    }

    #[test]
    fn no_member_is_ever_its_own_hub_whatever_is_live() {
        let (ring, ids) = platform();
        for mask in 0u8..16 {
            let up: HashSet<NodeId> = ids
                .iter()
                .enumerate()
                .filter(|(i, _)| mask & (1 << i) != 0)
                .map(|(_, m)| *m)
                .collect();
            for m in &ids {
                let hub = effective_hub(&ring.members, m, |n| up.contains(n));
                assert_ne!(hub, Some(*m), "mask {mask:04b}");
                // R6: every member stays reachable while one other is live.
                let others = up.iter().filter(|n| *n != m).count();
                assert_eq!(hub.is_some(), others > 0, "mask {mask:04b}");
            }
        }
    }

    #[test]
    fn a_hub_down_past_the_grace_rehomes_its_spoke_and_its_return_restores_after_the_hold() {
        let (ring, [a, b, c, d]) = platform();
        let t0 = Utc::now();
        let mut health = ring.initial_health(t0);
        assert_eq!(hubs(&health), vec![Some(d), Some(a), Some(b), Some(c)]);

        // a goes down: nothing moves within the grace.
        assert!(heal_step(&ring, &mut health, &live(&[b, c, d]), at(t0, 1)).is_empty());
        assert!(heal_step(&ring, &mut health, &live(&[b, c, d]), at(t0, 60)).is_empty());
        // Past the grace, b (a's spoke) re-homes to d, a's nearest live predecessor.
        let moves = heal_step(&ring, &mut health, &live(&[b, c, d]), at(t0, 61));
        assert_eq!(moves.len(), 1, "{moves:?}");
        assert_eq!(moves[0].member, b);
        assert_eq!((moves[0].from, moves[0].to), (Some(a), Some(d)));
        assert_eq!(moves[0].reason, MoveReason::Rehome);
        assert_eq!(moves[0].ring, "platform");

        // a returns: nothing moves within the hold.
        assert!(heal_step(&ring, &mut health, &live(&[a, b, c, d]), at(t0, 100)).is_empty());
        assert!(heal_step(&ring, &mut health, &live(&[a, b, c, d]), at(t0, 399)).is_empty());
        // Past the hold, the declared ring is restored.
        let moves = heal_step(&ring, &mut health, &live(&[a, b, c, d]), at(t0, 400));
        assert_eq!(moves.len(), 1, "{moves:?}");
        assert_eq!(
            (moves[0].member, moves[0].from, moves[0].to),
            (b, Some(d), Some(a))
        );
        assert_eq!(moves[0].reason, MoveReason::Restore);
        assert_eq!(hubs(&health), vec![Some(d), Some(a), Some(b), Some(c)]);
    }

    #[test]
    fn a_flapping_hub_does_not_churn_the_ring() {
        let (ring, [a, b, c, d]) = platform();
        let t0 = Utc::now();
        let mut health = ring.initial_health(t0);
        // Down and up again inside every grace: never re-homed.
        for k in 0..20 {
            let up = if k % 2 == 0 {
                live(&[b, c, d])
            } else {
                live(&[a, b, c, d])
            };
            assert!(
                heal_step(&ring, &mut health, &up, at(t0, k * 30)).is_empty(),
                "step {k}"
            );
        }
        // Down past the grace, then flapping: re-homed once and not restored
        // until it has stayed up for the hold.
        let mut moved = Vec::new();
        moved.extend(heal_step(
            &ring,
            &mut health,
            &live(&[b, c, d]),
            at(t0, 1000),
        ));
        moved.extend(heal_step(
            &ring,
            &mut health,
            &live(&[b, c, d]),
            at(t0, 1061),
        ));
        for k in 0..10 {
            let up = if k % 2 == 0 {
                live(&[a, b, c, d])
            } else {
                live(&[b, c, d])
            };
            moved.extend(heal_step(&ring, &mut health, &up, at(t0, 1100 + k * 50)));
        }
        assert_eq!(moved.len(), 1, "{moved:?}");
        assert_eq!(moved[0].reason, MoveReason::Rehome);
    }

    #[test]
    fn two_hubs_down_leave_every_live_member_reached_and_one_left_alone_is_isolated() {
        let (ring, [_, b, _, d]) = platform();
        let t0 = Utc::now();
        let mut health = ring.initial_health(t0);
        heal_step(&ring, &mut health, &live(&[b, d]), at(t0, 1));
        let moves = heal_step(&ring, &mut health, &live(&[b, d]), at(t0, 61));
        // b was reached by a, c by b (still live), d by c, a by d.
        assert_eq!(hubs(&health), vec![Some(d), Some(d), Some(b), Some(b)]);
        assert_eq!(moves.len(), 2, "{moves:?}");
        assert!(moves.iter().all(|m| m.to != Some(m.member)));
        heal_step(&ring, &mut health, &live(&[b]), at(t0, 62));
        let moves = heal_step(&ring, &mut health, &live(&[b]), at(t0, 123));
        assert!(moves
            .iter()
            .any(|m| m.member == b && m.to.is_none() && m.reason == MoveReason::Isolated));
    }

    #[test]
    fn the_same_inputs_always_give_the_same_ring() {
        let (ring, [a, b, c, d]) = platform();
        let t0 = Utc::now();
        let script = [
            (live(&[b, c, d]), 1),
            (live(&[b, c, d]), 61),
            (live(&[b, d]), 70),
            (live(&[b, d]), 131),
            (live(&[a, b, c, d]), 140),
            (live(&[a, b, c, d]), 441),
        ];
        let run = || {
            let mut health = ring.initial_health(t0);
            let mut all = Vec::new();
            for (up, s) in &script {
                all.extend(heal_step(&ring, &mut health, up, at(t0, *s)));
            }
            (all, health)
        };
        assert_eq!(run(), run());
    }

    fn entry(hub: NodeId, member: NodeId, host_key: &str) -> Spoke {
        let mut s = SpokeRegistration {
            name: format!("ring-{member}-via-{hub}"),
            hub: hub.to_string(),
            address: "10.121.0.9".into(),
            port: None,
            user: "root".into(),
            host_key: host_key.into(),
            ssh_key: "edge-hub/key#private_key".into(),
            tags: vec![],
            labels: Default::default(),
            daemon: Some(member.to_string()),
        }
        .validate(&tenant(), "user-1")
        .unwrap();
        s.daemon = Some(member);
        s
    }

    fn full_mesh(ids: &[NodeId]) -> Vec<Spoke> {
        let mut out = Vec::new();
        for m in ids {
            for h in ids.iter().filter(|h| *h != m) {
                out.push(entry(*h, *m, HOST_KEY));
            }
        }
        out
    }

    #[test]
    fn a_ring_is_declared_only_with_every_member_a_spoke_of_every_other_hub() {
        let (ring, ids) = platform();
        let mesh = full_mesh(&ids);
        assert!(missing_trust(&ring.members, &mesh).is_empty());
        let partial: Vec<Spoke> = mesh
            .iter()
            .filter(|s| !(s.hub == ids[3] && s.daemon == Some(ids[1])))
            .cloned()
            .collect();
        let missing = missing_trust(&ring.members, &partial);
        assert_eq!(missing.len(), 1, "{missing:?}");
        assert!(
            missing[0].contains(&ids[1].to_string()) && missing[0].contains(&ids[3].to_string())
        );

        let other =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8g";
        let mut split = mesh.clone();
        let i = split.iter().position(|s| s.daemon == Some(ids[2])).unwrap();
        split[i] = entry(split[i].hub, ids[2], other);
        assert!(missing_trust(&ring.members, &split)
            .iter()
            .any(|p| p.contains("different host keys")));
    }

    #[test]
    fn healing_moves_only_onto_entries_already_trusted_and_adds_none() {
        let (ring, ids) = platform();
        let mesh = full_mesh(&ids);
        let before = mesh.clone();
        let t0 = Utc::now();
        for mask in 1u8..16 {
            let up: HashSet<NodeId> = ids
                .iter()
                .enumerate()
                .filter(|(i, _)| mask & (1 << i) != 0)
                .map(|(_, m)| *m)
                .collect();
            let mut health = ring.initial_health(t0);
            heal_step(&ring, &mut health, &up, at(t0, 1));
            for m in heal_step(&ring, &mut health, &up, at(t0, 1000)) {
                if let Some(to) = m.to {
                    assert!(
                        entry_for(&mesh, &to, &m.member).is_some(),
                        "mask {mask:04b}: {m:?} has no trusted entry"
                    );
                }
            }
        }
        assert_eq!(mesh, before, "healing adds no spoke, pin or key");
    }

    #[test]
    fn a_declaration_needs_two_members_once_each_and_a_hold_longer_than_the_grace() {
        let one = HubRingDeclaration {
            name: "r".into(),
            members: vec![NodeId::new().to_string()],
            ..Default::default()
        }
        .validate(&tenant(), "u")
        .unwrap_err();
        assert!(one.iter().any(|p| p.contains("at least two")), "{one:?}");
        let a = NodeId::new().to_string();
        let twice = HubRingDeclaration {
            name: "r".into(),
            members: vec![a.clone(), a],
            grace_seconds: Some(300),
            hold_seconds: Some(300),
        }
        .validate(&tenant(), "u")
        .unwrap_err();
        assert!(twice.iter().any(|p| p.contains("named twice")), "{twice:?}");
        assert!(twice.iter().any(|p| p.contains("longer than")), "{twice:?}");
        let ok = HubRingDeclaration {
            name: "r".into(),
            members: vec![NodeId::new().to_string(), NodeId::new().to_string()],
            ..Default::default()
        }
        .validate(&tenant(), "u")
        .unwrap();
        assert_eq!((ok.grace_seconds, ok.hold_seconds), (120, 600));
    }

    #[test]
    fn a_move_is_sealed_in_its_rings_chain() {
        let (ring, [a, b, _, d]) = platform();
        let event = RingMove {
            ring_id: ring.id,
            ring: ring.name.clone(),
            member: b,
            from: Some(a),
            to: Some(d),
            reason: MoveReason::Rehome,
            at: Utc::now(),
        };
        let first = RingMoveRecord::seal(event.clone(), Some(NodeId::new()), "");
        assert!(first.verifies());
        let second = RingMoveRecord::seal(
            RingMove {
                reason: MoveReason::Restore,
                from: Some(d),
                to: Some(a),
                ..event
            },
            None,
            &first.digest,
        );
        assert!(second.verifies());
        assert_eq!(second.prev_digest, first.digest);
        let mut forged = second.clone();
        forged.event.to = Some(NodeId::new());
        assert!(!forged.verifies(), "a changed record no longer verifies");
    }
}

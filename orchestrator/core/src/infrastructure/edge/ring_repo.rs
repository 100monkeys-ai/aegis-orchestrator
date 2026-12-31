// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Postgres-backed [`HubRingRepository`] (ADR-157 Update R1 to R6,
//! migration 072).
//!
//! A step is recorded in one transaction over the ring's revision: the
//! members' health, each move sealed after the ring's last one, and an
//! `admin_audit_log` row per move. A step over a stale revision (another
//! process of the cluster recorded first) writes nothing.

use async_trait::async_trait;
use sqlx::postgres::{PgPool, PgRow};
use sqlx::Row;
use uuid::Uuid;

use crate::domain::edge_ring::{
    HubRing, HubRingRepository, MemberHealth, MoveReason, RingMove, RingMoveRecord, RingRepoError,
    RingState,
};
use crate::domain::shared_kernel::{NodeId, TenantId};

/// Reads the columns of `edge_hub_rings` that [`row_to_ring`] and
/// [`PgHubRingRepository::state_of`] take.
macro_rules! rings {
    ($rest:literal) => {
        concat!(
            "SELECT id, tenant_id, name, members, grace_seconds, hold_seconds, created_by, ",
            "created_at, revision FROM edge_hub_rings ",
            $rest
        )
    };
}

/// The actor the healer's audit rows name.
pub const RING_HEALER_ACTOR: &str = "aegis-edge-ring-healer";

pub struct PgHubRingRepository {
    pool: PgPool,
}

impl PgHubRingRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    async fn state_of(&self, row: &PgRow) -> Result<RingState, RingRepoError> {
        let ring = row_to_ring(row)?;
        let revision: i64 = row.try_get("revision").map_err(other)?;
        let rows = sqlx::query(
            "SELECT node_id, live, settled, changed_at, hub_node_id, hub_since \
             FROM edge_hub_ring_members WHERE ring_id = $1 ORDER BY position",
        )
        .bind(ring.id)
        .fetch_all(&self.pool)
        .await
        .map_err(other)?;
        let health = rows
            .iter()
            .map(|r| {
                Ok(MemberHealth {
                    node: NodeId(r.try_get::<Uuid, _>("node_id").map_err(other)?),
                    live: r.try_get("live").map_err(other)?,
                    settled: r.try_get("settled").map_err(other)?,
                    changed_at: r.try_get("changed_at").map_err(other)?,
                    hub: r
                        .try_get::<Option<Uuid>, _>("hub_node_id")
                        .map_err(other)?
                        .map(NodeId),
                    hub_since: r.try_get("hub_since").map_err(other)?,
                })
            })
            .collect::<Result<Vec<_>, RingRepoError>>()?;
        Ok(RingState {
            ring,
            health,
            revision,
        })
    }

    async fn states(&self, rows: Vec<PgRow>) -> Result<Vec<RingState>, RingRepoError> {
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(self.state_of(row).await?);
        }
        Ok(out)
    }
}

fn other(e: impl Into<anyhow::Error>) -> RingRepoError {
    RingRepoError::Other(e.into())
}

fn row_to_ring(row: &PgRow) -> Result<HubRing, RingRepoError> {
    let tenant: String = row.try_get("tenant_id").map_err(other)?;
    let members: Vec<Uuid> = row.try_get("members").map_err(other)?;
    let grace: i32 = row.try_get("grace_seconds").map_err(other)?;
    let hold: i32 = row.try_get("hold_seconds").map_err(other)?;
    Ok(HubRing {
        id: row.try_get("id").map_err(other)?,
        tenant_id: TenantId::new(tenant).map_err(|e| other(anyhow::anyhow!("tenant: {e}")))?,
        name: row.try_get("name").map_err(other)?,
        members: members.into_iter().map(NodeId).collect(),
        grace_seconds: u32::try_from(grace).map_err(other)?,
        hold_seconds: u32::try_from(hold).map_err(other)?,
        created_by: row.try_get("created_by").map_err(other)?,
        created_at: row.try_get("created_at").map_err(other)?,
    })
}

fn parse_reason(s: &str) -> MoveReason {
    match s {
        "restore" => MoveReason::Restore,
        "isolated" => MoveReason::Isolated,
        _ => MoveReason::Rehome,
    }
}

fn reason_str(r: MoveReason) -> &'static str {
    match r {
        MoveReason::Rehome => "rehome",
        MoveReason::Restore => "restore",
        MoveReason::Isolated => "isolated",
    }
}

#[async_trait]
impl HubRingRepository for PgHubRingRepository {
    async fn create(&self, ring: &HubRing, health: &[MemberHealth]) -> Result<(), RingRepoError> {
        let mut tx = self.pool.begin().await.map_err(other)?;
        let res = sqlx::query(
            r#"
            INSERT INTO edge_hub_rings (
                id, tenant_id, name, members, grace_seconds, hold_seconds, created_by, created_at
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
            "#,
        )
        .bind(ring.id)
        .bind(ring.tenant_id.as_str())
        .bind(&ring.name)
        .bind(ring.members.iter().map(|m| m.0).collect::<Vec<Uuid>>())
        .bind(i32::try_from(ring.grace_seconds).map_err(other)?)
        .bind(i32::try_from(ring.hold_seconds).map_err(other)?)
        .bind(&ring.created_by)
        .bind(ring.created_at)
        .execute(&mut *tx)
        .await;
        exists_or(res)?;
        for (position, h) in health.iter().enumerate() {
            let res = sqlx::query(
                r#"
                INSERT INTO edge_hub_ring_members (
                    ring_id, position, node_id, live, settled, changed_at, hub_node_id, hub_since
                ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                "#,
            )
            .bind(ring.id)
            .bind(i32::try_from(position).map_err(other)?)
            .bind(h.node.0)
            .bind(h.live)
            .bind(h.settled)
            .bind(h.changed_at)
            .bind(h.hub.map(|n| n.0))
            .bind(h.hub_since)
            .execute(&mut *tx)
            .await;
            exists_or(res)?;
        }
        tx.commit().await.map_err(other)
    }

    async fn get(&self, tenant: &TenantId, id: &Uuid) -> Result<Option<RingState>, RingRepoError> {
        let row = sqlx::query(rings!("WHERE tenant_id = $1 AND id = $2"))
            .bind(tenant.as_str())
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(other)?;
        match row {
            Some(r) => Ok(Some(self.state_of(&r).await?)),
            None => Ok(None),
        }
    }

    async fn list_by_tenant(&self, tenant: &TenantId) -> Result<Vec<RingState>, RingRepoError> {
        let rows = sqlx::query(rings!("WHERE tenant_id = $1 ORDER BY name"))
            .bind(tenant.as_str())
            .fetch_all(&self.pool)
            .await
            .map_err(other)?;
        self.states(rows).await
    }

    async fn list_all(&self) -> Result<Vec<RingState>, RingRepoError> {
        let rows = sqlx::query(rings!("ORDER BY tenant_id, name"))
            .fetch_all(&self.pool)
            .await
            .map_err(other)?;
        self.states(rows).await
    }

    async fn ring_of(
        &self,
        tenant: &TenantId,
        member: &NodeId,
    ) -> Result<Option<RingState>, RingRepoError> {
        let row = sqlx::query(
            r#"
            SELECT r.id, r.tenant_id, r.name, r.members, r.grace_seconds, r.hold_seconds,
                   r.created_by, r.created_at, r.revision
            FROM edge_hub_rings r
            JOIN edge_hub_ring_members m ON m.ring_id = r.id
            WHERE r.tenant_id = $1 AND m.node_id = $2
            "#,
        )
        .bind(tenant.as_str())
        .bind(member.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(other)?;
        match row {
            Some(r) => Ok(Some(self.state_of(&r).await?)),
            None => Ok(None),
        }
    }

    async fn delete(&self, tenant: &TenantId, id: &Uuid) -> Result<bool, RingRepoError> {
        let done = sqlx::query("DELETE FROM edge_hub_rings WHERE tenant_id = $1 AND id = $2")
            .bind(tenant.as_str())
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(other)?;
        Ok(done.rows_affected() > 0)
    }

    async fn record_step(
        &self,
        ring: &HubRing,
        revision: i64,
        health: &[MemberHealth],
        moves: &[(RingMove, Option<NodeId>)],
    ) -> Result<(), RingRepoError> {
        let mut tx = self.pool.begin().await.map_err(other)?;
        let bumped = sqlx::query(
            "UPDATE edge_hub_rings SET revision = revision + 1 WHERE id = $1 AND revision = $2",
        )
        .bind(ring.id)
        .bind(revision)
        .execute(&mut *tx)
        .await
        .map_err(other)?;
        if bumped.rows_affected() != 1 {
            return Err(RingRepoError::Stale);
        }
        for h in health {
            sqlx::query(
                r#"
                UPDATE edge_hub_ring_members
                SET live = $3, settled = $4, changed_at = $5, hub_node_id = $6, hub_since = $7
                WHERE ring_id = $1 AND node_id = $2
                "#,
            )
            .bind(ring.id)
            .bind(h.node.0)
            .bind(h.live)
            .bind(h.settled)
            .bind(h.changed_at)
            .bind(h.hub.map(|n| n.0))
            .bind(h.hub_since)
            .execute(&mut *tx)
            .await
            .map_err(other)?;
        }
        let mut prev: String = sqlx::query_scalar(
            "SELECT digest FROM edge_hub_ring_moves WHERE ring_id = $1 ORDER BY seq DESC LIMIT 1",
        )
        .bind(ring.id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(other)?
        .unwrap_or_default();
        for (event, spoke) in moves {
            let record = RingMoveRecord::seal(event.clone(), *spoke, &prev);
            sqlx::query(
                r#"
                INSERT INTO edge_hub_ring_moves (
                    ring_id, tenant_id, ring_name, member, from_hub, to_hub, reason, spoke_id,
                    at, prev_digest, digest
                ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
                "#,
            )
            .bind(ring.id)
            .bind(ring.tenant_id.as_str())
            .bind(&ring.name)
            .bind(event.member.0)
            .bind(event.from.map(|n| n.0))
            .bind(event.to.map(|n| n.0))
            .bind(reason_str(event.reason))
            .bind(spoke.map(|n| n.0))
            .bind(event.at)
            .bind(&record.prev_digest)
            .bind(&record.digest)
            .execute(&mut *tx)
            .await
            .map_err(other)?;
            sqlx::query(
                "INSERT INTO admin_audit_log (actor_id, action, target_resource, before_state, \
                 after_state) VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(RING_HEALER_ACTOR)
            .bind(event.reason.action())
            .bind(format!("edge-ring:{}/{}", ring.id, event.member))
            .bind(serde_json::json!({ "hub": event.from.map(|n| n.to_string()) }))
            .bind(serde_json::to_value(&record).map_err(other)?)
            .execute(&mut *tx)
            .await
            .map_err(other)?;
            prev = record.digest;
        }
        tx.commit().await.map_err(other)
    }

    async fn moves(
        &self,
        tenant: &TenantId,
        id: &Uuid,
    ) -> Result<Vec<RingMoveRecord>, RingRepoError> {
        let rows = sqlx::query(
            "SELECT ring_id, ring_name, member, from_hub, to_hub, reason, at, spoke_id, \
                    prev_digest, digest \
             FROM edge_hub_ring_moves WHERE tenant_id = $1 AND ring_id = $2 ORDER BY seq",
        )
        .bind(tenant.as_str())
        .bind(id)
        .fetch_all(&self.pool)
        .await
        .map_err(other)?;
        rows.iter()
            .map(|r| {
                let reason: String = r.try_get("reason").map_err(other)?;
                Ok(RingMoveRecord {
                    event: RingMove {
                        ring_id: r.try_get("ring_id").map_err(other)?,
                        ring: r.try_get("ring_name").map_err(other)?,
                        member: NodeId(r.try_get::<Uuid, _>("member").map_err(other)?),
                        from: r
                            .try_get::<Option<Uuid>, _>("from_hub")
                            .map_err(other)?
                            .map(NodeId),
                        to: r
                            .try_get::<Option<Uuid>, _>("to_hub")
                            .map_err(other)?
                            .map(NodeId),
                        reason: parse_reason(&reason),
                        at: r.try_get("at").map_err(other)?,
                    },
                    spoke_id: r
                        .try_get::<Option<Uuid>, _>("spoke_id")
                        .map_err(other)?
                        .map(NodeId),
                    prev_digest: r.try_get("prev_digest").map_err(other)?,
                    digest: r.try_get("digest").map_err(other)?,
                })
            })
            .collect()
    }
}

fn exists_or(res: Result<sqlx::postgres::PgQueryResult, sqlx::Error>) -> Result<(), RingRepoError> {
    match res {
        Ok(_) => Ok(()),
        Err(sqlx::Error::Database(db)) if db.code().as_deref() == Some("23505") => {
            Err(RingRepoError::Exists)
        }
        Err(e) => Err(other(e)),
    }
}

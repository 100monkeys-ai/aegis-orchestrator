// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The nodes an operator has drained, in PostgreSQL (migration 227)
//!
//! AEGIS ADR-152, Update `node-drain-2027-01-01`. Orders and their ends are
//! decided one at a time under one advisory lock of their transaction, so two
//! orders at once cannot take the last two nodes out. Each act writes its
//! `admin_audit_log` row in that transaction.

use async_trait::async_trait;
use sqlx::postgres::{PgConnection, PgPool};
use sqlx::Row;

use crate::domain::cluster::NodeId;
use crate::domain::cluster_membership::{DrainAct, DrainOrder, DrainView, NodeDrainRepository};
use crate::infrastructure::admin_audit::append_admin_audit;

/// Held by the transaction that orders a drain or ends one.
pub const LOCK_SQL: &str = "SELECT pg_advisory_xact_lock(hashtextextended('aegis.node_drain', 0))";

pub const KNOWN_SQL: &str = "SELECT EXISTS (SELECT 1 FROM cluster_nodes WHERE node_id = $1)";

pub const STANDS_SQL: &str = "SELECT EXISTS (SELECT 1 FROM node_drains WHERE node_id = $1)";

/// Whether another live, active node that runs work remains. A worker that
/// joined through a controller holds no lease; the health sweep takes it out
/// of `active` when its heartbeats stop.
pub const ANOTHER_RUNS_WORK_SQL: &str = r#"
SELECT EXISTS (
    SELECT 1 FROM cluster_nodes n
    WHERE n.node_id <> $1
      AND n.status = 'active'
      AND n.role IN ('worker', 'hybrid')
      AND (n.lease_expires_at IS NULL OR n.lease_expires_at > now())
      AND NOT EXISTS (SELECT 1 FROM node_drains d WHERE d.node_id = n.node_id)
      AND NOT EXISTS (
          SELECT 1 FROM registered_nodes r
          WHERE r.node_id = n.node_id AND r.registry_status = 'decommissioned'
      )
)
"#;

pub const ORDER_SQL: &str = "INSERT INTO node_drains (node_id, ordered_by) VALUES ($1, $2)";

/// No new work from the order on, before the node has heard of it.
pub const DRAINING_SQL: &str =
    "UPDATE cluster_nodes SET status = 'draining' WHERE node_id = $1 AND status = 'active'";

/// The node itself turns active again, at its next renewal or heartbeat.
pub const END_SQL: &str = "DELETE FROM node_drains WHERE node_id = $1";

/// What is still on a node. Its runs are those it owns, or as many as its
/// last heartbeat reported, for a worker that owns none in this database.
pub const VIEW_SQL: &str = r#"
SELECT d.ordered_by, d.ordered_at,
       GREATEST(
           (SELECT count(*) FROM executions e
            WHERE e.owner_node_id = asked.node_id AND e.status IN ('pending', 'running')),
           COALESCE(n.active_executions, 0)
       )::bigint AS runs,
       (SELECT count(*) FROM step_room r
        JOIN workflow_executions w ON w.id = r.execution_id
        WHERE r.node_id = asked.node_id AND w.status IN ('pending', 'running')) AS states,
       (SELECT count(*) FROM edge_stream_owners s
        WHERE s.member_node_id = asked.node_id) AS edge_streams,
       EXISTS (
           SELECT 1 FROM cluster_nodes o
           JOIN step_room_lent l ON l.node_id = o.node_id
           WHERE o.node_id <> asked.node_id
             AND o.status = 'active'
             AND o.lease_expires_at > now()
             AND o.role IN ('worker', 'hybrid')
             AND l.takes_steps AND l.cpu_millis > 0 AND l.memory_bytes > 0
       ) AS others_lend_room
FROM (SELECT $1::uuid AS node_id) asked
LEFT JOIN cluster_nodes n ON n.node_id = asked.node_id
LEFT JOIN node_drains d ON d.node_id = asked.node_id
WHERE n.node_id IS NOT NULL OR d.node_id IS NOT NULL
"#;

/// Every statement of this module, for the `pg_strict` regression test.
pub const STATEMENTS: [(&str, &str); 8] = [
    ("lock", LOCK_SQL),
    ("known", KNOWN_SQL),
    ("stands", STANDS_SQL),
    ("another_runs_work", ANOTHER_RUNS_WORK_SQL),
    ("order", ORDER_SQL),
    ("draining", DRAINING_SQL),
    ("end", END_SQL),
    ("view", VIEW_SQL),
];

pub struct PgNodeDrainRepository {
    pool: PgPool,
}

impl PgNodeDrainRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

async fn holds(tx: &mut PgConnection, sql: &str, node: NodeId) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(sql)
        .bind(node.0)
        .fetch_one(&mut *tx)
        .await?)
}

async fn audit(
    tx: &mut PgConnection,
    operator: &str,
    action: &str,
    node: NodeId,
    draining: bool,
) -> anyhow::Result<()> {
    append_admin_audit(
        tx,
        operator,
        action,
        &format!("node/{}", node.0),
        Some(serde_json::json!({ "draining": !draining })),
        Some(serde_json::json!({ "draining": draining })),
    )
    .await?;
    Ok(())
}

#[async_trait]
impl NodeDrainRepository for PgNodeDrainRepository {
    async fn order(&self, node: NodeId, operator: &str) -> anyhow::Result<DrainAct> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(LOCK_SQL).execute(&mut *tx).await?;
        if holds(&mut tx, STANDS_SQL, node).await? {
            return Ok(DrainAct::Unchanged);
        }
        if !holds(&mut tx, KNOWN_SQL, node).await? {
            return Ok(DrainAct::UnknownNode);
        }
        if !holds(&mut tx, ANOTHER_RUNS_WORK_SQL, node).await? {
            return Ok(DrainAct::LastNode);
        }
        sqlx::query(ORDER_SQL)
            .bind(node.0)
            .bind(operator)
            .execute(&mut *tx)
            .await?;
        sqlx::query(DRAINING_SQL)
            .bind(node.0)
            .execute(&mut *tx)
            .await?;
        audit(&mut tx, operator, "cluster.node.drain", node, true).await?;
        tx.commit().await?;
        Ok(DrainAct::Changed)
    }

    async fn end(&self, node: NodeId, operator: &str) -> anyhow::Result<DrainAct> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(LOCK_SQL).execute(&mut *tx).await?;
        let ended = sqlx::query(END_SQL).bind(node.0).execute(&mut *tx).await?;
        if ended.rows_affected() == 0 {
            return Ok(if holds(&mut tx, KNOWN_SQL, node).await? {
                DrainAct::Unchanged
            } else {
                DrainAct::UnknownNode
            });
        }
        audit(&mut tx, operator, "cluster.node.drain_end", node, false).await?;
        tx.commit().await?;
        Ok(DrainAct::Changed)
    }

    async fn view(&self, node: NodeId) -> anyhow::Result<Option<DrainView>> {
        let Some(row) = sqlx::query(VIEW_SQL)
            .bind(node.0)
            .fetch_optional(&self.pool)
            .await?
        else {
            return Ok(None);
        };
        let ordered_by: Option<String> = row.try_get("ordered_by")?;
        let order = match ordered_by {
            Some(ordered_by) => Some(DrainOrder {
                ordered_by,
                ordered_at: row.try_get("ordered_at")?,
            }),
            None => None,
        };
        Ok(Some(DrainView {
            order,
            runs: row.try_get("runs")?,
            states: row.try_get("states")?,
            edge_streams: row.try_get("edge_streams")?,
            others_lend_room: row.try_get("others_lend_room")?,
        }))
    }
}

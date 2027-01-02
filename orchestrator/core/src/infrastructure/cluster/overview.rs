// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The operator's view of the cluster (ADR-152): members with their leases,
//! load and edge streams, the duties and who holds them, and executions by
//! owner; and the runs on one node. Read-only, one round of queries per call.

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::domain::cluster::{NodeHardware, NodeId};
use crate::domain::step_room::Room;
use crate::infrastructure::cluster::step_room_repo::MEMBERS_SQL as STEP_ROOM_MEMBERS_SQL;

pub const MEMBERS_SQL: &str = r#"
SELECT n.node_id, n.display_name, n.role, n.status, n.incarnation, n.vrack_address,
       n.grpc_address, n.max_executions, n.lease_expires_at, n.last_renewed_at,
       COALESCE(n.lease_expires_at > now(), false) AS live,
       (SELECT count(*) FROM executions e
          WHERE e.owner_node_id = n.node_id AND e.status IN ('pending', 'running')) AS running,
       (SELECT count(*) FROM executions e
          WHERE e.owner_node_id = n.node_id AND e.status = 'completed'
            AND e.started_at > now() - interval '24 hours') AS completed_24h,
       (SELECT count(*) FROM executions e
          WHERE e.owner_node_id = n.node_id AND e.status IN ('failed', 'cancelled')
            AND e.started_at > now() - interval '24 hours') AS failed_24h,
       (SELECT count(*) FROM edge_stream_owners s WHERE s.member_node_id = n.node_id) AS edge_streams,
       n.cpu_utilization_percent, n.active_executions,
       r.region, r.hardware, COALESCE(r.tags, '{}') AS tags
FROM cluster_nodes n
LEFT JOIN registered_nodes r ON r.node_id = n.node_id
ORDER BY n.vrack_address NULLS LAST, n.node_id
"#;

pub const DUTIES_SQL: &str = r#"
SELECT d.duty, d.holder_node_id, d.epoch, d.lease_expires_at,
       COALESCE(d.lease_expires_at > now(), false) AS held
FROM cluster_duties d
ORDER BY d.duty
"#;

/// The unfinished executions a node owns: those `MEMBERS_SQL` counts as
/// running there.
pub const RUNS_ON_SQL: &str = r#"
SELECT e.id, e.tenant_id, e.agent_id, a.name AS agent_name, e.workflow_execution_id,
       e.status, e.started_at
FROM executions e
LEFT JOIN agents a ON a.id = e.agent_id
WHERE e.owner_node_id = $1 AND e.status IN ('pending', 'running')
ORDER BY e.started_at DESC, e.id
LIMIT $2
"#;

pub const EXECUTIONS_SQL: &str = r#"
SELECT status, count(*) AS n FROM executions
WHERE started_at > now() - interval '24 hours'
GROUP BY status
"#;

/// The states of unfinished runs that wait for room on a server.
pub const STEP_ROOM_WAITING_SQL: &str = r#"
SELECT count(*) AS n
FROM step_room r
JOIN workflow_executions w ON w.id = r.execution_id
WHERE r.node_id IS NULL AND w.status IN ('pending', 'running')
"#;

/// What one server lends to workflow steps (AEGIS ADR-152, Update
/// `steps-by-size-2026-12-23`; zaru ITEM-2313).
#[derive(Debug, Clone, Serialize)]
pub struct ServerRoomView {
    pub node_id: String,
    /// Whether it takes a new step now: not while it drains, is away, cannot
    /// run a container or is short of disk space.
    pub takes_steps: bool,
    /// `None` for a server that has not said what it lends yet.
    pub lends: Option<Room>,
    pub taken: Room,
}

/// The room of every server, and how many states wait for some.
#[derive(Debug, Clone, Serialize)]
pub struct StepRoomView {
    pub servers: Vec<ServerRoomView>,
    pub waiting: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct MemberView {
    pub node_id: String,
    pub name: Option<String>,
    pub role: String,
    pub status: String,
    pub live: bool,
    pub incarnation: i64,
    pub vrack_address: Option<String>,
    pub grpc_address: String,
    pub max_executions: Option<i32>,
    pub lease_expires_at: Option<DateTime<Utc>>,
    pub last_renewed_at: Option<DateTime<Utc>>,
    pub running_executions: i64,
    pub completed_24h: i64,
    pub failed_24h: i64,
    pub edge_streams: i64,
    /// The CPU of its server in use at its last heartbeat; `None` when it
    /// reported none.
    pub cpu_percent: Option<f32>,
    /// The runs its last heartbeat reported; `None` when it sent none.
    pub reported_executions: Option<i32>,
    /// From the node registry; `None` when the node has not said.
    pub region: Option<String>,
    /// From the node registry; `None` when the node has not said.
    pub hardware: Option<NodeHardware>,
    pub tags: Vec<String>,
}

/// One unfinished execution, as an operator sees it on its node: whose it is
/// and what runs, never what it was given or said.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NodeRun {
    pub execution_id: Uuid,
    pub tenant_id: String,
    pub agent_id: Uuid,
    pub agent_name: Option<String>,
    pub workflow_execution_id: Option<Uuid>,
    pub status: String,
    pub started_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DutyView {
    pub duty: String,
    pub holder_node_id: Option<String>,
    pub epoch: i64,
    pub held: bool,
    pub lease_expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClusterOverview {
    pub generated_at: DateTime<Utc>,
    pub members: Vec<MemberView>,
    pub duties: Vec<DutyView>,
    /// Executions started in the last 24 h, by status.
    pub executions_24h: std::collections::BTreeMap<String, i64>,
    pub step_room: StepRoomView,
}

pub struct PgClusterOverview {
    pool: PgPool,
    /// The one node there is, when this node is in no cluster.
    alone: Option<NodeId>,
}

impl PgClusterOverview {
    pub fn new(pool: PgPool, alone: Option<NodeId>) -> Self {
        Self { pool, alone }
    }

    /// What each server lends to workflow steps, what is taken of it, and how
    /// many states wait.
    pub async fn step_room(&self) -> Result<StepRoomView> {
        let amount = |cpu_millis: i64, memory_bytes: i64| Room {
            cpu_millis: cpu_millis.max(0) as u64,
            memory_bytes: memory_bytes.max(0) as u64,
        };
        let servers = sqlx::query(STEP_ROOM_MEMBERS_SQL)
            .bind(self.alone.map(|node| node.0))
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| ServerRoomView {
                node_id: r.get::<uuid::Uuid, _>("node_id").to_string(),
                takes_steps: r.get::<bool, _>("takes_steps") && !r.get::<bool, _>("short_of_disk"),
                lends: r
                    .get::<Option<i64>, _>("lent_cpu_millis")
                    .zip(r.get::<Option<i64>, _>("lent_memory_bytes"))
                    .map(|(cpu, memory)| amount(cpu, memory)),
                taken: amount(r.get("taken_cpu_millis"), r.get("taken_memory_bytes")),
            })
            .collect();
        let waiting = sqlx::query(STEP_ROOM_WAITING_SQL)
            .fetch_one(&self.pool)
            .await?
            .get("n");
        Ok(StepRoomView { servers, waiting })
    }

    pub async fn overview(&self) -> Result<ClusterOverview> {
        let members = sqlx::query(MEMBERS_SQL)
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| MemberView {
                node_id: r.get::<uuid::Uuid, _>("node_id").to_string(),
                name: r.get("display_name"),
                role: r.get("role"),
                status: r.get("status"),
                live: r.get("live"),
                incarnation: r.get("incarnation"),
                vrack_address: r.get("vrack_address"),
                grpc_address: r.get("grpc_address"),
                max_executions: r.get("max_executions"),
                lease_expires_at: r.get("lease_expires_at"),
                last_renewed_at: r.get("last_renewed_at"),
                running_executions: r.get("running"),
                completed_24h: r.get("completed_24h"),
                failed_24h: r.get("failed_24h"),
                edge_streams: r.get("edge_streams"),
                cpu_percent: r.get("cpu_utilization_percent"),
                reported_executions: r.get("active_executions"),
                region: r.get("region"),
                hardware: r
                    .get::<Option<serde_json::Value>, _>("hardware")
                    .and_then(|hardware| serde_json::from_value(hardware).ok()),
                tags: r.get("tags"),
            })
            .collect();
        let duties = sqlx::query(DUTIES_SQL)
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| DutyView {
                duty: r.get("duty"),
                holder_node_id: r
                    .get::<Option<uuid::Uuid>, _>("holder_node_id")
                    .map(|u| u.to_string()),
                epoch: r.get("epoch"),
                held: r.get("held"),
                lease_expires_at: r.get("lease_expires_at"),
            })
            .collect();
        let executions_24h = sqlx::query(EXECUTIONS_SQL)
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| (r.get::<String, _>("status"), r.get::<i64, _>("n")))
            .collect();
        Ok(ClusterOverview {
            generated_at: Utc::now(),
            members,
            duties,
            executions_24h,
            step_room: self.step_room().await?,
        })
    }

    /// The unfinished executions on `node`, the newest first, at most
    /// `limit`.
    pub async fn runs_on(&self, node: &NodeId, limit: i64) -> Result<Vec<NodeRun>> {
        let rows = sqlx::query(RUNS_ON_SQL)
            .bind(node.0)
            .bind(limit)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| NodeRun {
                execution_id: r.get("id"),
                tenant_id: r.get("tenant_id"),
                agent_id: r.get("agent_id"),
                agent_name: r.get("agent_name"),
                workflow_execution_id: r.get("workflow_execution_id"),
                status: r.get("status"),
                started_at: r.get("started_at"),
            })
            .collect())
    }
}

/// The graphs the operator views draw (ADR-152): each a fixed PromQL
/// expression over the cluster's Prometheus, grouped by member. Callers
/// name a series; no caller-supplied PromQL is ever evaluated.
pub const METRIC_SERIES: &[(&str, &str)] = &[
    (
        "executions_active",
        "sum by (member) (aegis_execution_active)",
    ),
    (
        "executions_rate",
        "sum by (member) (rate(aegis_executions_total[5m]))",
    ),
    (
        "workflows_active",
        "sum by (member) (aegis_workflow_executions_active)",
    ),
    (
        "forwarded_rate",
        "sum by (member) (rate(aegis_cluster_executions_forwarded_total[5m]))",
    ),
    (
        "relayed_events_rate",
        "sum by (member) (rate(aegis_cluster_events_relayed_in_total[5m]))",
    ),
    (
        "seal_sessions",
        "sum by (member) (aegis_seal_sessions_active)",
    ),
    (
        "lease_renewal_failures_rate",
        "sum by (member) (rate(aegis_cluster_lease_renewal_failures_total[5m]))",
    ),
    // A member's health over time: how many percent of its services answer.
    ("services_up", "100 * avg by (member) (up)"),
    (
        "host_cpu_used",
        "100 * sum by (member) (rate(aegis_host_cpu_seconds_total{mode=\"busy\"}[5m])) \
         / sum by (member) (rate(aegis_host_cpu_seconds_total[5m]))",
    ),
    (
        "host_memory_used",
        "100 * (1 - sum by (member) (aegis_host_memory_available_bytes) \
         / sum by (member) (aegis_host_memory_total_bytes))",
    ),
];

/// The status matrix: every scrape target's `up`, by job and member.
pub const TARGETS_UP_QUERY: &str = "up";

pub fn series_query(name: &str) -> Option<&'static str> {
    METRIC_SERIES
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, q)| *q)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_named_series_are_evaluated() {
        assert_eq!(
            series_query("executions_active"),
            Some("sum by (member) (aegis_execution_active)")
        );
        assert_eq!(
            series_query("up or vector(1)"),
            None,
            "caller PromQL is never evaluated"
        );
        for (name, promql) in METRIC_SERIES {
            assert!(
                promql.contains("by (member)"),
                "{name} is grouped by member"
            );
        }
    }
}

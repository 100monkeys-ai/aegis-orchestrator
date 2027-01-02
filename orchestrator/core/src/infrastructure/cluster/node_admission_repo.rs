// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Which nodes an operator has admitted, in PostgreSQL (migration 231)
//!
//! AEGIS ADR-061, Update of 2027-01-01. A controller, worker or hybrid that
//! the registry does not know is recorded as `pending` and is given no work
//! until an operator approves it. The first of an installation is `active` at
//! once: nobody could approve it. Each act writes its `admin_audit_log` row
//! in its own transaction.

use async_trait::async_trait;
use sqlx::postgres::{PgConnection, PgPool};
use sqlx::Row;

use crate::application::cluster::registry_refusal;
use crate::domain::cluster::{NodeId, RegistryStatus};
use crate::domain::cluster_membership::{AdmissionAct, NodeAdmissionRepository, WaitingNode};
use crate::infrastructure::admin_audit::append_admin_audit;
use crate::infrastructure::cluster::node_registry_repo::{
    parse_status, row_to_registered_node, status_str,
};

/// Held by the transaction a member joins in, so that of two that start
/// together on an empty registry only one is the first.
pub const LOCK_SQL: &str =
    "SELECT pg_advisory_xact_lock(hashtextextended('aegis.node_registry', 0))";

/// Record a member the registry does not know. An edge daemon or a relay
/// coordinator is no member and makes nobody the second.
pub const RECORD_SQL: &str = r#"
INSERT INTO registered_nodes (node_id, role, registry_status)
SELECT $1::uuid, $2::text,
       CASE WHEN EXISTS (
           SELECT 1 FROM registered_nodes WHERE role IN ('controller', 'worker', 'hybrid')
       ) THEN 'pending' ELSE 'active' END
ON CONFLICT (node_id) DO NOTHING
RETURNING registry_status
"#;

pub const STATUS_SQL: &str = r#"
SELECT registry_status FROM registered_nodes
WHERE node_id = $1 AND role IN ('controller', 'worker', 'hybrid')
FOR UPDATE
"#;

pub const DECIDE_SQL: &str = "UPDATE registered_nodes SET registry_status = $2 WHERE node_id = $1";

/// An approved node is given work from now on, before it has heard of it. Of
/// one whose lease ran out, or whose heartbeats stopped, the lease and the
/// health sweep still say so.
pub const GIVE_WORK_SQL: &str = r#"
UPDATE cluster_nodes SET status = 'active'
WHERE node_id = $1 AND status = 'unhealthy'
  AND NOT EXISTS (SELECT 1 FROM node_drains d WHERE d.node_id = $1)
"#;

/// The enrolment tokens of a rejected node that nobody has used.
pub const END_TOKENS_SQL: &str =
    "DELETE FROM cluster_enrolment_tokens WHERE node_id = $1 AND redeemed_at IS NULL";

pub const WAITING_SQL: &str = r#"
SELECT r.node_id, r.hostname, r.role, r.software_version, r.metadata,
       r.registry_status, r.current_config_version, r.registered_at,
       r.decommissioned_at, r.region, r.hardware, r.tags,
       n.display_name, n.grpc_address, n.last_heartbeat_at
FROM registered_nodes r
LEFT JOIN cluster_nodes n ON n.node_id = r.node_id
WHERE r.registry_status = 'pending' AND r.role IN ('controller', 'worker', 'hybrid')
ORDER BY r.registered_at, r.node_id
"#;

/// Whether what a node asks of its peers is answered. A relay coordinator
/// waits for nobody, and is refused only once it was taken out.
pub const ADMITTED_SQL: &str = r#"
SELECT EXISTS (
    SELECT 1 FROM registered_nodes WHERE node_id = $1 AND registry_status = 'active'
) OR (
    EXISTS (
        SELECT 1 FROM cluster_nodes
        WHERE node_id = $1 AND role NOT IN ('controller', 'worker', 'hybrid')
    ) AND NOT EXISTS (
        SELECT 1 FROM registered_nodes
        WHERE node_id = $1 AND registry_status IN ('rejected', 'decommissioned')
    )
)
"#;

/// Every statement of this module, for the `pg_strict` regression test.
pub const STATEMENTS: [(&str, &str); 8] = [
    ("lock", LOCK_SQL),
    ("record", RECORD_SQL),
    ("status", STATUS_SQL),
    ("decide", DECIDE_SQL),
    ("give_work", GIVE_WORK_SQL),
    ("end_tokens", END_TOKENS_SQL),
    ("waiting", WAITING_SQL),
    ("admitted", ADMITTED_SQL),
];

pub struct PgNodeAdmissionRepository {
    pool: PgPool,
}

impl PgNodeAdmissionRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Move a node that waits to `to`.
    async fn decide(
        &self,
        node_id: &NodeId,
        operator: &str,
        to: RegistryStatus,
        action: &str,
    ) -> anyhow::Result<AdmissionAct> {
        let mut tx = self.pool.begin().await?;
        let status: Option<String> = sqlx::query_scalar(STATUS_SQL)
            .bind(node_id.0)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(status) = status else {
            return Ok(AdmissionAct::UnknownNode);
        };
        let before = parse_status(&status)?;
        if before == to {
            return Ok(AdmissionAct::Unchanged);
        }
        if before != RegistryStatus::Pending {
            return Ok(AdmissionAct::NotWaiting(before));
        }
        sqlx::query(DECIDE_SQL)
            .bind(node_id.0)
            .bind(status_str(to))
            .execute(&mut *tx)
            .await?;
        let follows = if to == RegistryStatus::Active {
            GIVE_WORK_SQL
        } else {
            END_TOKENS_SQL
        };
        sqlx::query(follows)
            .bind(node_id.0)
            .execute(&mut *tx)
            .await?;
        append_admin_audit(
            &mut tx,
            operator,
            action,
            &format!("node/{}", node_id.0),
            Some(serde_json::json!({ "registry_status": before })),
            Some(serde_json::json!({ "registry_status": to })),
        )
        .await?;
        tx.commit().await?;
        Ok(AdmissionAct::Changed)
    }
}

/// Record a member that joins in `tx`, and refuse one that an operator
/// rejected or decommissioned. One the registry does not know waits; the
/// first of an installation is admitted, and an audit row says why.
pub(super) async fn admit(
    tx: &mut PgConnection,
    node_id: NodeId,
    role: &str,
) -> anyhow::Result<()> {
    sqlx::query(LOCK_SQL).execute(&mut *tx).await?;
    let recorded: Option<String> = sqlx::query_scalar(RECORD_SQL)
        .bind(node_id.0)
        .bind(role)
        .fetch_optional(&mut *tx)
        .await?;
    if let Some(status) = recorded {
        if parse_status(&status)? == RegistryStatus::Active {
            let node = format!("node/{}", node_id.0);
            append_admin_audit(
                &mut *tx,
                &node,
                "cluster.node.approve",
                &node,
                None,
                Some(serde_json::json!({
                    "registry_status": RegistryStatus::Active,
                    "reason": "the first node of the cluster: nobody is there to approve it",
                })),
            )
            .await?;
        } else {
            tracing::warn!(node_id = %node_id, "This node waits for an operator's approval");
        }
        return Ok(());
    }
    let status: String =
        sqlx::query_scalar("SELECT registry_status FROM registered_nodes WHERE node_id = $1")
            .bind(node_id.0)
            .fetch_one(&mut *tx)
            .await?;
    match registry_refusal(parse_status(&status)?) {
        Some(refusal) => Err(anyhow::anyhow!(refusal)),
        None => Ok(()),
    }
}

#[async_trait]
impl NodeAdmissionRepository for PgNodeAdmissionRepository {
    async fn waiting(&self) -> anyhow::Result<Vec<WaitingNode>> {
        let rows = sqlx::query(WAITING_SQL).fetch_all(&self.pool).await?;
        rows.iter()
            .map(|row| {
                Ok(WaitingNode {
                    node: row_to_registered_node(row)?,
                    display_name: row.try_get("display_name")?,
                    grpc_address: row.try_get("grpc_address")?,
                    last_heartbeat_at: row.try_get("last_heartbeat_at")?,
                })
            })
            .collect()
    }

    async fn approve(&self, node_id: &NodeId, operator: &str) -> anyhow::Result<AdmissionAct> {
        let to = RegistryStatus::Active;
        self.decide(node_id, operator, to, "cluster.node.approve")
            .await
    }

    async fn reject(&self, node_id: &NodeId, operator: &str) -> anyhow::Result<AdmissionAct> {
        let to = RegistryStatus::Rejected;
        self.decide(node_id, operator, to, "cluster.node.reject")
            .await
    }

    async fn is_admitted(&self, node_id: &NodeId) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar(ADMITTED_SQL)
            .bind(node_id.0)
            .fetch_one(&self.pool)
            .await?)
    }
}

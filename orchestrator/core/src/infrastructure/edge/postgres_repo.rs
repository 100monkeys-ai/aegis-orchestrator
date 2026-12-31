// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Postgres-backed [`EdgeDaemonRepository`] (ADR-117).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::PgPool;
use sqlx::Row;

use crate::domain::cluster::NodePeerStatus;
use crate::domain::edge::{
    EdgeCapabilities, EdgeConnectionState, EdgeDaemon, EdgeDaemonRepository, EdgeStatus,
    KeyRevoked, NodeHeldByAnotherKey,
};
use crate::domain::edge_enrollment::TokenIssuedBy;
use crate::domain::shared_kernel::{NodeId, TenantId};

/// The blacklist entry of one token (see `node_envelope::node_token_id`).
fn token_blacklist_id(token_id: &str) -> String {
    format!("sha256:{token_id}")
}

/// The blacklist entry that refuses every token of a revoked edge.
fn node_blacklist_id(node_id: &NodeId) -> String {
    format!("node:{}", node_id.0)
}

/// Marks the enrolled edge `$1` revoked and blacklists every token of it
/// until `$2`, in one statement.
const REVOKE_EDGE: &str = r#"
    WITH revoked AS (
        UPDATE edge_daemons SET revoked_at = NOW(), runs_builds = FALSE
        WHERE node_id = $1 AND revoked_at IS NULL
        RETURNING node_id
    )
    INSERT INTO edge_token_blacklist (token_id, node_id, expires_at)
    SELECT 'node:' || node_id::text, node_id, $2::timestamptz FROM revoked
    ON CONFLICT (token_id) DO UPDATE
        SET expires_at = GREATEST(edge_token_blacklist.expires_at, EXCLUDED.expires_at)
    RETURNING node_id
"#;

/// The same for every enrolled edge of the tenant `$1`.
const REVOKE_TENANT_EDGES: &str = r#"
    WITH revoked AS (
        UPDATE edge_daemons SET revoked_at = NOW(), runs_builds = FALSE
        WHERE tenant_id = $1 AND revoked_at IS NULL
        RETURNING node_id
    )
    INSERT INTO edge_token_blacklist (token_id, node_id, expires_at)
    SELECT 'node:' || node_id::text, node_id, $2::timestamptz FROM revoked
    ON CONFLICT (token_id) DO UPDATE
        SET expires_at = GREATEST(edge_token_blacklist.expires_at, EXCLUDED.expires_at)
    RETURNING node_id
"#;

/// Entries whose tokens have expired refuse nothing; they are dropped.
const PRUNE_BLACKLIST: &str = "DELETE FROM edge_token_blacklist WHERE expires_at <= NOW()";

/// Revoke every enrolled edge of `tenant` inside the caller's transaction
/// (DEC-97 clause 7, DEC-111 clause 8): mark each Revoked, keeping its row,
/// and blacklist every token issued to it until `tokens_valid_until`.
/// Answers the edges revoked.
pub async fn revoke_tenant_edges(
    conn: &mut sqlx::PgConnection,
    tenant: &str,
    tokens_valid_until: DateTime<Utc>,
) -> Result<Vec<NodeId>, sqlx::Error> {
    let revoked: Vec<uuid::Uuid> = sqlx::query_scalar(REVOKE_TENANT_EDGES)
        .bind(tenant)
        .bind(tokens_valid_until)
        .fetch_all(&mut *conn)
        .await?;
    Ok(revoked.into_iter().map(NodeId).collect())
}

/// Whether `edge` is the machine that its node is enrolled as, by its key. The
/// enrollments of one node take turns from here to their commit, also while
/// the node has no row yet. Refused where another key holds the node and
/// either of the two machines is for builds, and for every key where the node
/// was revoked, in whichever workspace that was.
async fn is_the_enrolled_machine(
    conn: &mut sqlx::PgConnection,
    edge: &EdgeDaemon,
    runs_builds: bool,
) -> anyhow::Result<bool> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("edge-enrollment:{}", edge.node_id.0))
        .execute(&mut *conn)
        .await?;
    let known: Option<(Vec<u8>, bool, bool)> = sqlx::query_as(
        "SELECT public_key, runs_builds, revoked_at IS NOT NULL FROM edge_daemons \
         WHERE node_id = $1 AND (tenant_id = $2 OR revoked_at IS NOT NULL) FOR UPDATE",
    )
    .bind(edge.node_id.0)
    .bind(edge.tenant_id.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    match known {
        None => Ok(false),
        Some((_, _, true)) => Err(KeyRevoked.into()),
        Some((key, _, _)) if key == edge.public_key => Ok(true),
        Some((_, ran_builds, _)) if runs_builds || ran_builds => Err(NodeHeldByAnotherKey.into()),
        Some(_) => Ok(false),
    }
}

/// Take the node of `edge` out of its workspace's groups. A pin is for the
/// machine that somebody chose, and `edge` is the next one under its node.
async fn unpin(conn: &mut sqlx::PgConnection, edge: &EdgeDaemon) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE edge_groups SET pinned_members = array_remove(pinned_members, $1::uuid) \
         WHERE tenant_id = $2 AND $1::uuid = ANY(pinned_members)",
    )
    .bind(edge.node_id.0)
    .bind(edge.tenant_id.as_str())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub struct PgEdgeDaemonRepository {
    pool: PgPool,
}

impl PgEdgeDaemonRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn status_to_str(s: NodePeerStatus) -> &'static str {
    match s {
        NodePeerStatus::Active => "active",
        NodePeerStatus::Draining => "draining",
        NodePeerStatus::Unhealthy => "unhealthy",
    }
}

fn parse_status(s: &str) -> NodePeerStatus {
    match s {
        "active" => NodePeerStatus::Active,
        "draining" => NodePeerStatus::Draining,
        _ => NodePeerStatus::Unhealthy,
    }
}

fn row_to_edge(row: &sqlx::postgres::PgRow) -> anyhow::Result<EdgeDaemon> {
    let node_id: uuid::Uuid = row.try_get("node_id")?;
    let tenant_id_str: String = row.try_get("tenant_id")?;
    let public_key: Vec<u8> = row.try_get("public_key")?;
    let caps_json: serde_json::Value = row.try_get("capabilities_json")?;
    let mut capabilities: EdgeCapabilities = serde_json::from_value(caps_json)?;
    let tags: Vec<String> = row.try_get("tags")?;
    capabilities.tags = tags;
    let status: String = row.try_get("status")?;
    let enrolled_at: DateTime<Utc> = row.try_get("enrolled_at")?;
    let last_heartbeat_at: Option<DateTime<Utc>> = row.try_get("last_heartbeat_at")?;
    let display_name: String = row.try_get("display_name")?;
    Ok(EdgeDaemon {
        node_id: NodeId(node_id),
        tenant_id: TenantId::new(tenant_id_str)
            .map_err(|e| anyhow::anyhow!("invalid tenant_id: {e}"))?,
        public_key,
        capabilities,
        status: parse_status(&status),
        connection: EdgeConnectionState::Disconnected { since: Utc::now() },
        last_heartbeat_at,
        enrolled_at,
        display_name,
    })
}

/// An update that found no row stored nothing: its edge is not enrolled.
fn found(updated: sqlx::postgres::PgQueryResult, node_id: &NodeId) -> anyhow::Result<()> {
    anyhow::ensure!(
        updated.rows_affected() > 0,
        "edge {node_id} is not enrolled"
    );
    Ok(())
}

#[async_trait]
impl EdgeDaemonRepository for PgEdgeDaemonRepository {
    async fn upsert(&self, edge: &EdgeDaemon) -> anyhow::Result<()> {
        self.enroll(edge, None, false).await
    }

    async fn enroll(
        &self,
        edge: &EdgeDaemon,
        by: Option<&TokenIssuedBy>,
        runs_builds: bool,
    ) -> anyhow::Result<()> {
        let caps_json = serde_json::to_value(&edge.capabilities)?;
        let mut tx = self.pool.begin().await?;
        // No edge is written under a deleted tenant (ITEM-12: a deleted
        // team's enrolment tokens enrol nothing). The tenant's row is held
        // until the edge is stored. Whoever writes both takes the tenant's
        // row before its edges.
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM tenants WHERE slug = $1 FOR SHARE")
                .bind(edge.tenant_id.as_str())
                .fetch_optional(&mut *tx)
                .await?;
        if status.as_deref() == Some("deleted") {
            anyhow::bail!(
                "the tenant of edge {} is deleted; refusing to enrol the edge",
                edge.node_id.0
            );
        }
        let same_machine = is_the_enrolled_machine(&mut tx, edge, runs_builds).await?;
        let result = sqlx::query(
            r#"
            INSERT INTO edge_daemons (
                node_id, tenant_id, public_key, capabilities_json, tags, status,
                enrolled_at, last_heartbeat_at, display_name, enrolled_by, enrolled_door,
                runs_builds
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
            ON CONFLICT (node_id) DO UPDATE SET
                tenant_id = EXCLUDED.tenant_id,
                public_key = EXCLUDED.public_key,
                capabilities_json = EXCLUDED.capabilities_json,
                tags = EXCLUDED.tags,
                status = EXCLUDED.status,
                last_heartbeat_at = EXCLUDED.last_heartbeat_at,
                display_name = EXCLUDED.display_name,
                enrolled_by = EXCLUDED.enrolled_by,
                enrolled_door = EXCLUDED.enrolled_door,
                runs_builds = EXCLUDED.runs_builds,
                enrolled_at = CASE WHEN edge_daemons.public_key = EXCLUDED.public_key
                                   THEN edge_daemons.enrolled_at
                                   ELSE EXCLUDED.enrolled_at END
            WHERE edge_daemons.tenant_id = EXCLUDED.tenant_id
              AND edge_daemons.revoked_at IS NULL
            "#,
        )
        .bind(edge.node_id.0)
        .bind(edge.tenant_id.as_str())
        .bind(&edge.public_key)
        .bind(&caps_json)
        .bind(&edge.capabilities.tags)
        .bind(status_to_str(edge.status))
        .bind(edge.enrolled_at)
        .bind(edge.last_heartbeat_at)
        .bind(&edge.display_name)
        .bind(by.map(|by| by.caller.as_str()))
        .bind(by.map(|by| by.door.as_str()))
        .bind(runs_builds)
        .execute(&mut *tx)
        .await?;
        // An edge's tenant is immutable (ITEM-1474): a conflicting row owned by
        // another tenant is left untouched and the write is refused, as it is
        // for a revoked edge.
        if result.rows_affected() == 0 {
            anyhow::bail!(
                "edge {} is enrolled under another tenant; refusing",
                edge.node_id.0
            );
        }
        if !same_machine {
            unpin(&mut tx, edge).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn get(&self, node_id: &NodeId) -> anyhow::Result<Option<EdgeDaemon>> {
        let row = sqlx::query(
            r#"
            SELECT node_id, tenant_id, public_key, capabilities_json, tags, status,
                   enrolled_at, last_heartbeat_at, display_name
            FROM edge_daemons WHERE node_id = $1 AND revoked_at IS NULL
            "#,
        )
        .bind(node_id.0)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|r| row_to_edge(&r)).transpose()
    }

    async fn list_by_tenant(&self, tenant_id: &TenantId) -> anyhow::Result<Vec<EdgeDaemon>> {
        let rows = sqlx::query(
            r#"
            SELECT node_id, tenant_id, public_key, capabilities_json, tags, status,
                   enrolled_at, last_heartbeat_at, display_name
            FROM edge_daemons WHERE tenant_id = $1 AND revoked_at IS NULL
            "#,
        )
        .bind(tenant_id.as_str())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_edge).collect()
    }

    async fn list_all(&self) -> anyhow::Result<Vec<EdgeDaemon>> {
        let rows = sqlx::query(
            r#"
            SELECT node_id, tenant_id, public_key, capabilities_json, tags, status,
                   enrolled_at, last_heartbeat_at, display_name
            FROM edge_daemons WHERE revoked_at IS NULL
            "#,
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_edge).collect()
    }

    async fn update_status(&self, node_id: &NodeId, status: NodePeerStatus) -> anyhow::Result<()> {
        sqlx::query("UPDATE edge_daemons SET status = $1 WHERE node_id = $2")
            .bind(status_to_str(status))
            .bind(node_id.0)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn record_heartbeat(&self, node_id: &NodeId) -> anyhow::Result<()> {
        // ADR-117: an inbound heartbeat is the canonical proof of liveness.
        // Stamp `last_heartbeat_at` and reset status to `active` in one
        // round-trip so a host that briefly went `unhealthy` recovers as soon
        // as its next heartbeat arrives.
        sqlx::query(
            "UPDATE edge_daemons SET last_heartbeat_at = NOW(), status = 'active' WHERE node_id = $1",
        )
        .bind(node_id.0)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn update_tags(&self, node_id: &NodeId, tags: &[String]) -> anyhow::Result<()> {
        let updated =
            sqlx::query("UPDATE edge_daemons SET tags = $1 WHERE node_id = $2 AND NOT runs_builds")
                .bind(tags)
                .bind(node_id.0)
                .execute(&self.pool)
                .await?;
        if updated.rows_affected() == 0 {
            anyhow::bail!(
                "edge {} runs builds, or is gone; its tags were not changed",
                node_id.0
            );
        }
        Ok(())
    }

    async fn update_display_name(
        &self,
        node_id: &NodeId,
        display_name: &str,
    ) -> anyhow::Result<()> {
        let updated = sqlx::query("UPDATE edge_daemons SET display_name = $1 WHERE node_id = $2")
            .bind(display_name)
            .bind(node_id.0)
            .execute(&self.pool)
            .await?;
        found(updated, node_id)
    }

    async fn update_capabilities(
        &self,
        node_id: &NodeId,
        capabilities: &EdgeCapabilities,
    ) -> anyhow::Result<()> {
        let caps_json = serde_json::to_value(capabilities)?;
        let updated =
            sqlx::query("UPDATE edge_daemons SET capabilities_json = $1 WHERE node_id = $2")
                .bind(caps_json)
                .bind(node_id.0)
                .execute(&self.pool)
                .await?;
        found(updated, node_id)
    }

    async fn update_public_key(&self, node_id: &NodeId, public_key: &[u8]) -> anyhow::Result<()> {
        sqlx::query("UPDATE edge_daemons SET public_key = $1 WHERE node_id = $2")
            .bind(public_key)
            .bind(node_id.0)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn delete(&self, node_id: &NodeId) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM edge_daemons WHERE node_id = $1")
            .bind(node_id.0)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn enrolled_by(&self, node_id: &NodeId) -> anyhow::Result<Option<TokenIssuedBy>> {
        let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT enrolled_by, enrolled_door FROM edge_daemons \
             WHERE node_id = $1 AND revoked_at IS NULL",
        )
        .bind(node_id.0)
        .fetch_optional(&self.pool)
        .await?;
        Ok(match row {
            Some((Some(caller), Some(door))) => Some(TokenIssuedBy { caller, door }),
            _ => None,
        })
    }

    async fn runs_builds(&self, node_id: &NodeId) -> anyhow::Result<bool> {
        let runs: Option<bool> = sqlx::query_scalar(
            "SELECT runs_builds FROM edge_daemons WHERE node_id = $1 AND revoked_at IS NULL",
        )
        .bind(node_id.0)
        .fetch_optional(&self.pool)
        .await?;
        Ok(runs.unwrap_or(false))
    }

    async fn registered_for_builds(&self, tenant_id: &TenantId) -> anyhow::Result<Vec<NodeId>> {
        let registered: Vec<uuid::Uuid> = sqlx::query_scalar(
            "SELECT node_id FROM edge_daemons \
             WHERE tenant_id = $1 AND runs_builds AND revoked_at IS NULL",
        )
        .bind(tenant_id.as_str())
        .fetch_all(&self.pool)
        .await?;
        Ok(registered.into_iter().map(NodeId).collect())
    }

    async fn edge_status(&self, node_id: &NodeId) -> anyhow::Result<Option<EdgeStatus>> {
        let row: Option<Option<DateTime<Utc>>> =
            sqlx::query_scalar("SELECT revoked_at FROM edge_daemons WHERE node_id = $1")
                .bind(node_id.0)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|revoked_at| match revoked_at {
            Some(at) => EdgeStatus::Revoked { at },
            None => EdgeStatus::Enrolled,
        }))
    }

    async fn revoke(
        &self,
        node_id: &NodeId,
        tokens_valid_until: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        sqlx::query(REVOKE_EDGE)
            .bind(node_id.0)
            .bind(tokens_valid_until)
            .execute(&self.pool)
            .await?;
        sqlx::query(PRUNE_BLACKLIST).execute(&self.pool).await?;
        Ok(())
    }

    async fn rotate_key(
        &self,
        node_id: &NodeId,
        old_public_key: &[u8],
        public_key: &[u8],
        old_token_id: &str,
        old_token_expires_at: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        let updated = sqlx::query(
            "UPDATE edge_daemons SET public_key = $1 \
             WHERE node_id = $2 AND public_key = $3 AND revoked_at IS NULL",
        )
        .bind(public_key)
        .bind(node_id.0)
        .bind(old_public_key)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            anyhow::bail!(
                "edge {} is not enrolled with the key that signed this; refusing the key rotation",
                node_id.0
            );
        }
        // A rotation that presented no token blacklists nothing (ITEM-318).
        if !old_token_id.is_empty() {
            sqlx::query(
                r#"
            INSERT INTO edge_token_blacklist (token_id, node_id, expires_at)
            VALUES ($1, $2, $3)
            ON CONFLICT (token_id) DO UPDATE
                SET expires_at = GREATEST(edge_token_blacklist.expires_at, EXCLUDED.expires_at)
            "#,
            )
            .bind(token_blacklist_id(old_token_id))
            .bind(node_id.0)
            .bind(old_token_expires_at)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        sqlx::query(PRUNE_BLACKLIST).execute(&self.pool).await?;
        Ok(())
    }

    async fn is_token_blacklisted(&self, node_id: &NodeId, token_id: &str) -> anyhow::Result<bool> {
        let hit: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM edge_token_blacklist \
             WHERE token_id IN ($1, $2) AND expires_at > NOW() LIMIT 1",
        )
        .bind(token_blacklist_id(token_id))
        .bind(node_blacklist_id(node_id))
        .fetch_optional(&self.pool)
        .await?;
        Ok(hit.is_some())
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Postgres-backed [`SpokeRepository`] (ADR-157 D10, migrations 070, 071 and 072).

use async_trait::async_trait;
use sqlx::postgres::PgPool;
use sqlx::Row;
use uuid::Uuid;

use crate::domain::edge_spoke::{Spoke, SpokeRepoError, SpokeRepository};
use crate::domain::git_host_keys::SshHostKey;
use crate::domain::shared_kernel::{NodeId, TenantId};

/// Reads the columns of `edge_spokes` that [`row_to_spoke`] takes.
macro_rules! spokes {
    ($rest:literal) => {
        concat!(
            "SELECT id, tenant_id, name, hub_node_id, address, port, ssh_user, host_key, ssh_key, ",
            "tags, labels, daemon_node_id, created_by, created_at FROM edge_spokes ",
            $rest
        )
    };
}

pub struct PgSpokeRepository {
    pool: PgPool,
}

impl PgSpokeRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn other(e: impl Into<anyhow::Error>) -> SpokeRepoError {
    SpokeRepoError::Other(e.into())
}

fn row_to_spoke(row: &sqlx::postgres::PgRow) -> Result<Spoke, SpokeRepoError> {
    let tenant: String = row.try_get("tenant_id").map_err(other)?;
    let host_key: String = row.try_get("host_key").map_err(other)?;
    let labels: serde_json::Value = row.try_get("labels").map_err(other)?;
    let port: i32 = row.try_get("port").map_err(other)?;
    Ok(Spoke {
        id: NodeId(row.try_get::<Uuid, _>("id").map_err(other)?),
        tenant_id: TenantId::new(tenant).map_err(|e| other(anyhow::anyhow!("tenant: {e}")))?,
        name: row.try_get("name").map_err(other)?,
        hub: NodeId(row.try_get::<Uuid, _>("hub_node_id").map_err(other)?),
        address: row.try_get("address").map_err(other)?,
        port: u16::try_from(port).map_err(other)?,
        user: row.try_get("ssh_user").map_err(other)?,
        host_key: SshHostKey::parse(&host_key).map_err(|e| other(anyhow::anyhow!(e)))?,
        ssh_key: row.try_get("ssh_key").map_err(other)?,
        tags: row.try_get("tags").map_err(other)?,
        labels: serde_json::from_value(labels).map_err(other)?,
        daemon: row
            .try_get::<Option<Uuid>, _>("daemon_node_id")
            .map_err(other)?
            .map(NodeId),
        created_by: row.try_get("created_by").map_err(other)?,
        created_at: row.try_get("created_at").map_err(other)?,
    })
}

#[async_trait]
impl SpokeRepository for PgSpokeRepository {
    async fn create(&self, spoke: &Spoke) -> Result<(), SpokeRepoError> {
        let res = sqlx::query(
            r#"
            INSERT INTO edge_spokes (
                id, tenant_id, name, hub_node_id, address, port, ssh_user,
                host_key, ssh_key, tags, labels, created_by, created_at, daemon_node_id
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
            "#,
        )
        .bind(spoke.id.0)
        .bind(spoke.tenant_id.as_str())
        .bind(&spoke.name)
        .bind(spoke.hub.0)
        .bind(&spoke.address)
        .bind(i32::from(spoke.port))
        .bind(&spoke.user)
        .bind(spoke.host_key.to_line())
        .bind(&spoke.ssh_key)
        .bind(&spoke.tags)
        .bind(serde_json::to_value(&spoke.labels).map_err(other)?)
        .bind(&spoke.created_by)
        .bind(spoke.created_at)
        .bind(spoke.daemon.map(|d| d.0))
        .execute(&self.pool)
        .await;
        match res {
            Ok(_) => Ok(()),
            Err(sqlx::Error::Database(db)) if db.code().as_deref() == Some("23505") => {
                Err(SpokeRepoError::Exists)
            }
            Err(sqlx::Error::Database(db)) if db.code().as_deref() == Some("23514") => Err(other(
                anyhow::anyhow!("a spoke's daemon is never its own hub"),
            )),
            Err(e) => Err(other(e)),
        }
    }

    async fn get(&self, tenant: &TenantId, id: &NodeId) -> Result<Option<Spoke>, SpokeRepoError> {
        let row = sqlx::query(spokes!("WHERE tenant_id = $1 AND id = $2"))
            .bind(tenant.as_str())
            .bind(id.0)
            .fetch_optional(&self.pool)
            .await
            .map_err(other)?;
        row.as_ref().map(row_to_spoke).transpose()
    }

    async fn list_by_tenant(&self, tenant: &TenantId) -> Result<Vec<Spoke>, SpokeRepoError> {
        let rows = sqlx::query(spokes!("WHERE tenant_id = $1 ORDER BY name"))
            .bind(tenant.as_str())
            .fetch_all(&self.pool)
            .await
            .map_err(other)?;
        rows.iter().map(row_to_spoke).collect()
    }

    async fn set_daemon(
        &self,
        tenant: &TenantId,
        id: &NodeId,
        daemon: &NodeId,
    ) -> Result<(), SpokeRepoError> {
        let res = sqlx::query(
            "UPDATE edge_spokes SET daemon_node_id = $3 WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant.as_str())
        .bind(id.0)
        .bind(daemon.0)
        .execute(&self.pool)
        .await;
        match res {
            Ok(_) => Ok(()),
            Err(sqlx::Error::Database(db)) if db.code().as_deref() == Some("23505") => {
                Err(SpokeRepoError::Exists)
            }
            Err(e) => Err(other(e)),
        }
    }

    async fn list_by_daemon(
        &self,
        tenant: &TenantId,
        daemon: &NodeId,
    ) -> Result<Vec<Spoke>, SpokeRepoError> {
        let rows = sqlx::query(spokes!(
            "WHERE tenant_id = $1 AND daemon_node_id = $2 \
             ORDER BY name"
        ))
        .bind(tenant.as_str())
        .bind(daemon.0)
        .fetch_all(&self.pool)
        .await
        .map_err(other)?;
        rows.iter().map(row_to_spoke).collect()
    }

    async fn delete(&self, tenant: &TenantId, id: &NodeId) -> Result<bool, SpokeRepoError> {
        let done = sqlx::query("DELETE FROM edge_spokes WHERE tenant_id = $1 AND id = $2")
            .bind(tenant.as_str())
            .bind(id.0)
            .execute(&self.pool)
            .await
            .map_err(other)?;
        Ok(done.rows_affected() > 0)
    }
}

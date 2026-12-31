// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Applies split by host in PostgreSQL (migration 078; ADR-157 D6, Update
//! of 2026-12-11).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::application::host_apply_handoff::{
    HostApply, HostApplyStatus, HostApplyStore, MemberHost, LOST,
};
use crate::domain::shared_kernel::{NodeId, TenantId};

const COLUMNS: &str = "apply_id, host, tenant_id, state_name, version, executor, principal, \
     status, report, error, attempts, planned";

pub struct PgHostApplyStore {
    pool: PgPool,
}

impl PgHostApplyStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn row_of(r: &sqlx::postgres::PgRow) -> anyhow::Result<HostApply> {
    let status: String = r.try_get("status")?;
    let tenant: String = r.try_get("tenant_id")?;
    Ok(HostApply {
        apply_id: r.try_get("apply_id")?,
        host: r.try_get("host")?,
        tenant_id: TenantId::from_string(&tenant)
            .map_err(|e| anyhow::anyhow!("tenant {tenant}: {e}"))?,
        state_name: r.try_get("state_name")?,
        version: r.try_get("version")?,
        executor: NodeId(r.try_get("executor")?),
        principal: r.try_get("principal")?,
        status: HostApplyStatus::parse(&status)
            .ok_or_else(|| anyhow::anyhow!("status {status}"))?,
        report: r.try_get::<Option<Value>, _>("report")?,
        error: r.try_get("error")?,
        attempts: r.try_get("attempts")?,
        planned: r.try_get("planned")?,
    })
}

#[async_trait]
impl HostApplyStore for PgHostApplyStore {
    async fn live_member_hosts(&self) -> anyhow::Result<Vec<MemberHost>> {
        let rows = sqlx::query(
            "SELECT h.node_id, h.host_edge FROM cluster_member_hosts h \
             JOIN cluster_nodes n ON n.node_id = h.node_id \
             WHERE n.status = 'active' AND n.lease_expires_at > now() \
             ORDER BY h.node_id",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(MemberHost {
                    node_id: NodeId(r.try_get("node_id")?),
                    host_edge: NodeId(r.try_get("host_edge")?),
                })
            })
            .collect()
    }

    async fn record_member_host(&self, node: NodeId, host_edge: NodeId) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO cluster_member_hosts (node_id, host_edge) VALUES ($1, $2) \
             ON CONFLICT (node_id) DO UPDATE SET host_edge = EXCLUDED.host_edge, updated_at = now()",
        )
        .bind(node.0)
        .bind(host_edge.0)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn open(
        &self,
        row: &HostApply,
        enrolled_at: Option<DateTime<Utc>>,
    ) -> anyhow::Result<HostApply> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO host_state_host_applies \
             (apply_id, host, tenant_id, state_name, version, executor, principal, status) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, 'pending') \
             ON CONFLICT (apply_id, host) DO UPDATE SET \
               status = 'pending', executor = EXCLUDED.executor, report = NULL, error = NULL, \
               claimed_until = NULL, finished_at = NULL, created_at = now() \
             WHERE host_state_host_applies.status = 'failed' \
                OR (host_state_host_applies.status = 'applied' \
                    AND host_state_host_applies.created_at < $8)",
        )
        .bind(row.apply_id)
        .bind(&row.host)
        .bind(row.tenant_id.as_str())
        .bind(&row.state_name)
        .bind(row.version)
        .bind(row.executor.0)
        .bind(&row.principal)
        .bind(enrolled_at)
        .execute(&mut *tx)
        .await?;
        let now = sqlx::query(&format!(
            "SELECT {COLUMNS} FROM host_state_host_applies WHERE apply_id = $1 AND host = $2"
        ))
        .bind(row.apply_id)
        .bind(&row.host)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        row_of(&now)
    }

    async fn open_once(&self, row: &HostApply) -> anyhow::Result<HostApply> {
        sqlx::query(
            "INSERT INTO host_state_host_applies \
             (apply_id, host, tenant_id, state_name, version, executor, principal, status, \
              planned) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, 'pending', $8) \
             ON CONFLICT (apply_id, host) DO NOTHING",
        )
        .bind(row.apply_id)
        .bind(&row.host)
        .bind(row.tenant_id.as_str())
        .bind(&row.state_name)
        .bind(row.version)
        .bind(row.executor.0)
        .bind(&row.principal)
        .bind(&row.planned)
        .execute(&self.pool)
        .await?;
        self.get(row.apply_id, &row.host)
            .await?
            .ok_or_else(|| anyhow::anyhow!("apply {} has no row for {}", row.apply_id, row.host))
    }

    async fn rows_of(&self, apply_id: Uuid) -> anyhow::Result<Vec<HostApply>> {
        let rows = sqlx::query(&format!(
            "SELECT {COLUMNS} FROM host_state_host_applies WHERE apply_id = $1 \
             ORDER BY created_at"
        ))
        .bind(apply_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_of).collect()
    }

    async fn claim(
        &self,
        apply_id: Uuid,
        host: &str,
        executor: NodeId,
        until: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let done = sqlx::query(
            "UPDATE host_state_host_applies \
             SET status = 'running', attempts = attempts + 1, claimed_until = $4 \
             WHERE apply_id = $1 AND host = $2 AND executor = $3 AND status = 'pending'",
        )
        .bind(apply_id)
        .bind(host)
        .bind(executor.0)
        .bind(until)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() == 1)
    }

    async fn pending_for(&self, executor: NodeId) -> anyhow::Result<Vec<HostApply>> {
        let rows = sqlx::query(&format!(
            "SELECT {COLUMNS} FROM host_state_host_applies \
             WHERE executor = $1 AND status = 'pending' ORDER BY created_at"
        ))
        .bind(executor.0)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_of).collect()
    }

    async fn fail_lapsed(&self, now: DateTime<Utc>) -> anyhow::Result<u64> {
        let done = sqlx::query(
            "UPDATE host_state_host_applies \
             SET status = 'failed', error = $2, finished_at = $1 \
             WHERE status = 'running' AND claimed_until < $1",
        )
        .bind(now)
        .bind(LOST)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected())
    }

    async fn finish(
        &self,
        apply_id: Uuid,
        host: &str,
        applied: bool,
        report: Option<Value>,
        error: Option<String>,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        let done = sqlx::query(
            "UPDATE host_state_host_applies \
             SET status = $3, report = $4, error = $5, finished_at = now() \
             WHERE apply_id = $1 AND host = $2 AND status = 'running' \
             RETURNING tenant_id, state_name, version",
        )
        .bind(apply_id)
        .bind(host)
        .bind(if applied { "applied" } else { "failed" })
        .bind(report)
        .bind(error)
        .fetch_optional(&mut *tx)
        .await?;
        if let (true, Some(r)) = (applied, done) {
            sqlx::query(
                "INSERT INTO host_state_applied_versions \
                 (tenant_id, state_name, host, version, apply_id) VALUES ($1, $2, $3, $4, $5) \
                 ON CONFLICT (tenant_id, state_name, host) DO UPDATE SET \
                   version = EXCLUDED.version, apply_id = EXCLUDED.apply_id, applied_at = now()",
            )
            .bind(r.try_get::<String, _>("tenant_id")?)
            .bind(r.try_get::<String, _>("state_name")?)
            .bind(host)
            .bind(r.try_get::<i32, _>("version")?)
            .bind(apply_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn get(&self, apply_id: Uuid, host: &str) -> anyhow::Result<Option<HostApply>> {
        sqlx::query(&format!(
            "SELECT {COLUMNS} FROM host_state_host_applies WHERE apply_id = $1 AND host = $2"
        ))
        .bind(apply_id)
        .bind(host)
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(row_of)
        .transpose()
    }

    async fn applied_versions(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> anyhow::Result<Vec<(String, i32)>> {
        let rows = sqlx::query(
            "SELECT host, version FROM host_state_applied_versions \
             WHERE tenant_id = $1 AND state_name = $2 ORDER BY host",
        )
        .bind(tenant.as_str())
        .bind(name)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| Ok((r.try_get("host")?, r.try_get("version")?)))
            .collect()
    }

    async fn approvals(
        &self,
        tenant: &TenantId,
        name: &str,
        version: i32,
    ) -> anyhow::Result<Vec<(String, DateTime<Utc>)>> {
        Ok(sqlx::query_as(
            "SELECT host, max(since) FROM ( \
               SELECT host, created_at AS since FROM host_state_host_applies \
               WHERE tenant_id = $1 AND state_name = $2 AND version = $3 \
               UNION ALL \
               SELECT named.host, opened.began AS since FROM ( \
                 SELECT planned, min(created_at) OVER (PARTITION BY apply_id) AS began \
                 FROM host_state_host_applies \
                 WHERE tenant_id = $1 AND state_name = $2 AND version = $3 \
               ) AS opened \
               CROSS JOIN LATERAL unnest(opened.planned) AS named(host) \
             ) AS approved GROUP BY host ORDER BY host",
        )
        .bind(tenant.as_str())
        .bind(name)
        .bind(version)
        .fetch_all(&self.pool)
        .await?)
    }
}

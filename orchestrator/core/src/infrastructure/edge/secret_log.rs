// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! [`EdgeSecretLog`] in `edge_secrets_sent`.

use std::collections::BTreeSet;

use anyhow::ensure;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::PgPool;

use crate::domain::edge::Enrolment;
use crate::domain::edge_secrets::{EdgeSecretLog, SentSecret};
use crate::domain::shared_kernel::{NodeId, TenantId};

pub struct PgEdgeSecretLog {
    pool: PgPool,
}

impl PgEdgeSecretLog {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl EdgeSecretLog for PgEdgeSecretLog {
    async fn sending(
        &self,
        edge: &Enrolment,
        run: Option<&str>,
        secrets: &BTreeSet<String>,
    ) -> anyhow::Result<()> {
        // In the order of their names, so that two runs that send a machine
        // the same secrets at once do not wait for each other.
        let names: Vec<String> = secrets.iter().cloned().collect();
        let kept = sqlx::query(
            "INSERT INTO edge_secrets_sent (tenant_id, node_id, name, last_run) \
             SELECT e.tenant_id, e.node_id, s.name, $3 \
             FROM edge_daemons e CROSS JOIN UNNEST($2::TEXT[]) AS s(name) \
             WHERE e.node_id = $1 AND e.revoked_at IS NULL \
               AND e.tenant_id = $4 AND e.enrolled_at = $5 \
             ORDER BY s.name \
             ON CONFLICT (tenant_id, node_id, name) \
             DO UPDATE SET last_sent_at = now(), last_run = EXCLUDED.last_run",
        )
        .bind(edge.node_id.0)
        .bind(names)
        .bind(run)
        .bind(edge.tenant_id.as_str())
        .bind(edge.enrolled_at)
        .execute(&self.pool)
        .await?
        .rows_affected();
        ensure!(kept == secrets.len() as u64, "the edge is not enrolled so");
        Ok(())
    }

    async fn sent(&self, tenant: &TenantId, edge: &NodeId) -> anyhow::Result<Vec<SentSecret>> {
        type Row = (String, DateTime<Utc>, DateTime<Utc>, Option<String>);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT name, first_sent_at, last_sent_at, last_run FROM edge_secrets_sent \
             WHERE tenant_id = $1 AND node_id = $2 ORDER BY name",
        )
        .bind(tenant.as_str())
        .bind(edge.0)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(name, first_sent_at, last_sent_at, last_run)| SentSecret {
                name,
                first_sent_at,
                last_sent_at,
                last_run,
            })
            .collect())
    }
}

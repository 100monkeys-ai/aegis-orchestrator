// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The stimulus router's receipts in PostgreSQL (`stimulus_receipts`,
//! migration 096): one per (tenant, source, key), held for 24 hours by the
//! database clock, with the workflow version its run started (migration
//! 107, AEGIS ADR-173 D7).

use async_trait::async_trait;
use sqlx::postgres::PgPool;

use crate::application::stimulus_router::{
    ReceiptKey, Reservation, StimulusReceipts, RECEIPT_TTL_HOURS,
};
use crate::domain::shared_kernel::StimulusId;

pub struct PostgresStimulusReceipts {
    pool: PgPool,
}

impl PostgresStimulusReceipts {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl StimulusReceipts for PostgresStimulusReceipts {
    /// One statement: insert the key, or take over a row past its 24 hours;
    /// a row inside them is left as it is and read back.
    async fn reserve(
        &self,
        key: &ReceiptKey,
        stimulus_id: StimulusId,
    ) -> anyhow::Result<Reservation> {
        let taken: Option<(uuid::Uuid,)> = sqlx::query_as(
            "INSERT INTO stimulus_receipts \
               (tenant_id, source, idempotency_key, stimulus_id, workflow_execution_id, received_at) \
             VALUES ($1, $2, $3, $4, NULL, now()) \
             ON CONFLICT (tenant_id, source, idempotency_key) DO UPDATE \
               SET stimulus_id = EXCLUDED.stimulus_id, \
                   workflow_execution_id = NULL, \
                   workflow = NULL, \
                   received_at = EXCLUDED.received_at \
               WHERE stimulus_receipts.received_at <= now() - make_interval(hours => $5) \
             RETURNING stimulus_id",
        )
        .bind(key.tenant_id.as_str())
        .bind(&key.source)
        .bind(&key.idempotency_key)
        .bind(stimulus_id.0)
        .bind(RECEIPT_TTL_HOURS as i32)
        .fetch_optional(&self.pool)
        .await?;
        if taken.is_some() {
            return Ok(Reservation::Fresh);
        }
        let (held, execution, workflow): (uuid::Uuid, Option<String>, Option<String>) =
            sqlx::query_as(
                "SELECT stimulus_id, workflow_execution_id, workflow FROM stimulus_receipts \
             WHERE tenant_id = $1 AND source = $2 AND idempotency_key = $3",
            )
            .bind(key.tenant_id.as_str())
            .bind(&key.source)
            .bind(&key.idempotency_key)
            .fetch_one(&self.pool)
            .await?;
        Ok(Reservation::Held {
            stimulus_id: StimulusId(held),
            workflow_execution_id: execution,
            workflow,
        })
    }

    async fn complete(
        &self,
        key: &ReceiptKey,
        workflow_execution_id: &str,
        workflow: &str,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE stimulus_receipts SET workflow_execution_id = $4, workflow = $5 \
             WHERE tenant_id = $1 AND source = $2 AND idempotency_key = $3",
        )
        .bind(key.tenant_id.as_str())
        .bind(&key.source)
        .bind(&key.idempotency_key)
        .bind(workflow_execution_id)
        .bind(workflow)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn release(&self, key: &ReceiptKey) -> anyhow::Result<()> {
        sqlx::query(
            "DELETE FROM stimulus_receipts \
             WHERE tenant_id = $1 AND source = $2 AND idempotency_key = $3 \
               AND workflow_execution_id IS NULL",
        )
        .bind(key.tenant_id.as_str())
        .bind(&key.source)
        .bind(&key.idempotency_key)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

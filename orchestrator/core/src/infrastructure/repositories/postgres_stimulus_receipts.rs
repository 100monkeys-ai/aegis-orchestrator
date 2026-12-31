// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The stimulus router's receipts in PostgreSQL (`stimulus_receipts`,
//! migration 096): one per (tenant, source, key), held for 24 hours by the
//! database clock, with the workflow version its run started (migration
//! 107, AEGIS ADR-173 D7), and, while its run starts, the execution that
//! run will be and the lease its call renews (migration 184, ADR-173's
//! Update of 2026-12-23).

use async_trait::async_trait;
use sqlx::postgres::PgPool;

use crate::application::stimulus_router::{
    Holder, ReceiptKey, Reservation, StimulusReceipts, LEASE_SECONDS, RECEIPT_TTL_HOURS,
};
use crate::domain::shared_kernel::{ExecutionId, StimulusId};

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
    ///
    /// Its lease counts only if it was set after the row was received: a
    /// core from before migration 184 sets none, and leaves an old one
    /// behind when it takes over a row past its 24 hours.
    async fn reserve(&self, key: &ReceiptKey, holder: Holder) -> anyhow::Result<Reservation> {
        let taken: Option<(uuid::Uuid,)> = sqlx::query_as(
            "INSERT INTO stimulus_receipts \
               (tenant_id, source, idempotency_key, stimulus_id, workflow_execution_id, \
                received_at, starting_execution_id, lease_until) \
             VALUES ($1, $2, $3, $4, NULL, now(), $6, now() + make_interval(secs => $7)) \
             ON CONFLICT (tenant_id, source, idempotency_key) DO UPDATE \
               SET stimulus_id = EXCLUDED.stimulus_id, \
                   workflow_execution_id = NULL, \
                   workflow = NULL, \
                   received_at = EXCLUDED.received_at, \
                   starting_execution_id = EXCLUDED.starting_execution_id, \
                   lease_until = EXCLUDED.lease_until \
               WHERE stimulus_receipts.received_at <= now() - make_interval(hours => $5) \
             RETURNING stimulus_id",
        )
        .bind(key.tenant_id.as_str())
        .bind(&key.source)
        .bind(&key.idempotency_key)
        .bind(holder.stimulus_id.0)
        .bind(RECEIPT_TTL_HOURS as i32)
        .bind(holder.execution_id.0)
        .bind(LEASE_SECONDS as f64)
        .fetch_optional(&self.pool)
        .await?;
        if taken.is_some() {
            return Ok(Reservation::Fresh);
        }
        let (held, execution, workflow, starting, lapsed): (
            uuid::Uuid,
            Option<String>,
            Option<String>,
            Option<uuid::Uuid>,
            bool,
        ) = sqlx::query_as(
            "SELECT stimulus_id, workflow_execution_id, workflow, \
                    CASE WHEN workflow_execution_id IS NULL AND lease_until > received_at \
                         THEN starting_execution_id END, \
                    COALESCE(lease_until <= now(), FALSE) \
             FROM stimulus_receipts \
             WHERE tenant_id = $1 AND source = $2 AND idempotency_key = $3",
        )
        .bind(key.tenant_id.as_str())
        .bind(&key.source)
        .bind(&key.idempotency_key)
        .fetch_one(&self.pool)
        .await?;
        let stimulus_id = StimulusId(held);
        let starting = starting.map(ExecutionId);
        if let (Some(execution_id), true) = (starting, lapsed) {
            return Ok(Reservation::Lapsed {
                holder: Holder {
                    stimulus_id,
                    execution_id,
                },
                launched: workflow,
            });
        }
        Ok(Reservation::Held {
            stimulus_id,
            workflow_execution_id: execution,
            workflow,
            starting,
        })
    }

    async fn renew(&self, key: &ReceiptKey, stimulus_id: StimulusId) -> anyhow::Result<bool> {
        let renewed = sqlx::query(
            "UPDATE stimulus_receipts SET lease_until = now() + make_interval(secs => $5) \
             WHERE tenant_id = $1 AND source = $2 AND idempotency_key = $3 \
               AND stimulus_id = $4 AND workflow_execution_id IS NULL",
        )
        .bind(key.tenant_id.as_str())
        .bind(&key.source)
        .bind(&key.idempotency_key)
        .bind(stimulus_id.0)
        .bind(LEASE_SECONDS as f64)
        .execute(&self.pool)
        .await?;
        Ok(renewed.rows_affected() == 1)
    }

    /// `workflow` set with no execution says the run was handed to the
    /// engine.
    async fn launching(
        &self,
        key: &ReceiptKey,
        stimulus_id: StimulusId,
        workflow: &str,
    ) -> anyhow::Result<bool> {
        let marked = sqlx::query(
            "UPDATE stimulus_receipts \
                SET workflow = $5, lease_until = now() + make_interval(secs => $6) \
             WHERE tenant_id = $1 AND source = $2 AND idempotency_key = $3 \
               AND stimulus_id = $4 AND workflow_execution_id IS NULL",
        )
        .bind(key.tenant_id.as_str())
        .bind(&key.source)
        .bind(&key.idempotency_key)
        .bind(stimulus_id.0)
        .bind(workflow)
        .bind(LEASE_SECONDS as f64)
        .execute(&self.pool)
        .await?;
        Ok(marked.rows_affected() == 1)
    }

    async fn take_over(
        &self,
        key: &ReceiptKey,
        lapsed: Holder,
        launched: bool,
        holder: Holder,
    ) -> anyhow::Result<bool> {
        let taken = sqlx::query(
            "UPDATE stimulus_receipts \
                SET stimulus_id = $7, starting_execution_id = $8, workflow = NULL, \
                    received_at = now(), lease_until = now() + make_interval(secs => $9) \
             WHERE tenant_id = $1 AND source = $2 AND idempotency_key = $3 \
               AND stimulus_id = $4 AND starting_execution_id = $5 \
               AND (workflow IS NOT NULL) = $6 \
               AND workflow_execution_id IS NULL AND lease_until <= now()",
        )
        .bind(key.tenant_id.as_str())
        .bind(&key.source)
        .bind(&key.idempotency_key)
        .bind(lapsed.stimulus_id.0)
        .bind(lapsed.execution_id.0)
        .bind(launched)
        .bind(holder.stimulus_id.0)
        .bind(holder.execution_id.0)
        .bind(LEASE_SECONDS as f64)
        .execute(&self.pool)
        .await?;
        Ok(taken.rows_affected() == 1)
    }

    async fn complete(
        &self,
        key: &ReceiptKey,
        stimulus_id: StimulusId,
        workflow_execution_id: &str,
        workflow: &str,
    ) -> anyhow::Result<bool> {
        let completed = sqlx::query(
            "UPDATE stimulus_receipts SET workflow_execution_id = $5, workflow = $6 \
             WHERE tenant_id = $1 AND source = $2 AND idempotency_key = $3 \
               AND stimulus_id = $4 AND workflow_execution_id IS NULL",
        )
        .bind(key.tenant_id.as_str())
        .bind(&key.source)
        .bind(&key.idempotency_key)
        .bind(stimulus_id.0)
        .bind(workflow_execution_id)
        .bind(workflow)
        .execute(&self.pool)
        .await?;
        Ok(completed.rows_affected() == 1)
    }

    async fn release(&self, key: &ReceiptKey, stimulus_id: StimulusId) -> anyhow::Result<()> {
        sqlx::query(
            "DELETE FROM stimulus_receipts \
             WHERE tenant_id = $1 AND source = $2 AND idempotency_key = $3 \
               AND stimulus_id = $4 AND workflow_execution_id IS NULL",
        )
        .bind(key.tenant_id.as_str())
        .bind(&key.source)
        .bind(&key.idempotency_key)
        .bind(stimulus_id.0)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

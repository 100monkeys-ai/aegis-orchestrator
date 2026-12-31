// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! PostgreSQL store of who applies to which provider's server now (ADR-157
//! E3; migration 198). The time is the database's own, so members whose
//! clocks differ agree on when a hold has ended.

use std::time::Duration;

use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::application::provider_apply_holds::{ApplyName, ProviderApplyHolds, Taken};
use crate::domain::shared_kernel::TenantId;

pub struct PgProviderApplyHolds {
    pool: PgPool,
}

impl PgProviderApplyHolds {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait::async_trait]
impl ProviderApplyHolds for PgProviderApplyHolds {
    async fn take(
        &self,
        tenant: &TenantId,
        server: &str,
        name: &ApplyName,
        lease: Duration,
    ) -> anyhow::Result<Taken> {
        // The hold that stood in the way can end between the two statements:
        // then it is asked for again.
        for _ in 0..3 {
            let taken = sqlx::query(
                "INSERT INTO provider_apply_holds \
                 (tenant_id, server, apply_id, state_name, version, held_until) \
                 VALUES ($1, $2, $3, $4, $5, now() + make_interval(secs => $6)) \
                 ON CONFLICT (tenant_id, server) DO UPDATE SET \
                   apply_id = EXCLUDED.apply_id, state_name = EXCLUDED.state_name, \
                   version = EXCLUDED.version, held_until = EXCLUDED.held_until \
                 WHERE provider_apply_holds.held_until <= now() \
                    OR provider_apply_holds.apply_id = EXCLUDED.apply_id",
            )
            .bind(tenant.as_str())
            .bind(server)
            .bind(name.id)
            .bind(&name.state)
            .bind(name.version)
            .bind(lease.as_secs_f64())
            .execute(&self.pool)
            .await?;
            if taken.rows_affected() == 1 {
                return Ok(Taken::Yes);
            }
            let first = sqlx::query(
                "SELECT apply_id, state_name, version FROM provider_apply_holds \
                 WHERE tenant_id = $1 AND server = $2 AND held_until > now()",
            )
            .bind(tenant.as_str())
            .bind(server)
            .fetch_optional(&self.pool)
            .await?;
            if let Some(first) = first {
                return Ok(Taken::HeldBy(ApplyName {
                    id: first.try_get("apply_id")?,
                    state: first.try_get("state_name")?,
                    version: first.try_get("version")?,
                }));
            }
        }
        anyhow::bail!("the hold changed hands three times while it was asked for")
    }

    async fn renew(
        &self,
        tenant: &TenantId,
        server: &str,
        id: Uuid,
        lease: Duration,
    ) -> anyhow::Result<bool> {
        let renewed = sqlx::query(
            "UPDATE provider_apply_holds SET held_until = now() + make_interval(secs => $4) \
             WHERE tenant_id = $1 AND server = $2 AND apply_id = $3 AND held_until > now()",
        )
        .bind(tenant.as_str())
        .bind(server)
        .bind(id)
        .bind(lease.as_secs_f64())
        .execute(&self.pool)
        .await?;
        Ok(renewed.rows_affected() == 1)
    }

    async fn release(&self, tenant: &TenantId, server: &str, id: Uuid) -> anyhow::Result<()> {
        sqlx::query(
            "DELETE FROM provider_apply_holds \
             WHERE tenant_id = $1 AND server = $2 AND apply_id = $3",
        )
        .bind(tenant.as_str())
        .bind(server)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

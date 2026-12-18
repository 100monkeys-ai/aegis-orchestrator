// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Volume leases in Postgres (migration 087), and in memory
//!
//! The statements follow `cluster_duties` (ADR-152 D2.2): acquire and renew
//! are one UPDATE judged by the database clock, and the epoch moves on every
//! change of holder and never on a renewal. The in-memory store keeps the
//! same rules against a clock the tests move.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** `VolumeLeaseRepository` over `volume_leases`

use async_trait::async_trait;
use parking_lot::Mutex;
use sqlx::PgPool;
use std::collections::HashMap;
use std::time::Duration;

use crate::domain::volume::VolumeId;
use crate::domain::volume_lease::{LeaseEpoch, LeaseHolder, VolumeLeaseRepository};

/// Create a volume's lease row if it has none.
pub const ENSURE_LEASE_SQL: &str = r#"
INSERT INTO volume_leases (volume_id) VALUES ($1) ON CONFLICT (volume_id) DO NOTHING
"#;

/// Acquire or renew: granted when the volume is unheld, when its lease has
/// run out by the database clock, or when this node holds it at this or an
/// older incarnation. `SET` expressions read the row as it was.
pub const ACQUIRE_LEASE_SQL: &str = r#"
UPDATE volume_leases SET
    epoch = CASE
        WHEN holder_node_id = $2 AND holder_incarnation = $3 THEN epoch
        ELSE epoch + 1
    END,
    holder_node_id     = $2,
    holder_incarnation = $3,
    lease_expires_at   = now() + make_interval(secs => $4)
WHERE volume_id = $1
  AND (
        holder_node_id IS NULL
     OR lease_expires_at IS NULL
     OR lease_expires_at < now()
     OR (holder_node_id = $2 AND holder_incarnation <= $3)
  )
RETURNING epoch
"#;

/// Give a lease up, only under the epoch it was held at.
pub const RELEASE_LEASE_SQL: &str = r#"
UPDATE volume_leases SET
    holder_node_id     = NULL,
    holder_incarnation = NULL,
    lease_expires_at   = NULL
WHERE volume_id = $1 AND holder_node_id = $2 AND holder_incarnation = $3 AND epoch = $4
"#;

/// The fence: the lease is still this holder's, at this epoch, unexpired.
pub const HOLDS_LEASE_SQL: &str = r#"
SELECT EXISTS (
    SELECT 1 FROM volume_leases
    WHERE volume_id = $1 AND holder_node_id = $2 AND holder_incarnation = $3
      AND epoch = $4 AND lease_expires_at > now()
)
"#;

pub struct PgVolumeLeaseRepository {
    pool: PgPool,
}

impl PgVolumeLeaseRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl VolumeLeaseRepository for PgVolumeLeaseRepository {
    async fn acquire(
        &self,
        volume: VolumeId,
        holder: LeaseHolder,
        ttl: Duration,
    ) -> anyhow::Result<Option<LeaseEpoch>> {
        sqlx::query(ENSURE_LEASE_SQL)
            .bind(volume.0)
            .execute(&self.pool)
            .await?;
        let epoch: Option<i64> = sqlx::query_scalar(ACQUIRE_LEASE_SQL)
            .bind(volume.0)
            .bind(holder.node_id)
            .bind(holder.incarnation)
            .bind(ttl.as_secs_f64())
            .fetch_optional(&self.pool)
            .await?;
        Ok(epoch.map(LeaseEpoch))
    }

    async fn release(
        &self,
        volume: VolumeId,
        holder: LeaseHolder,
        epoch: LeaseEpoch,
    ) -> anyhow::Result<bool> {
        let done = sqlx::query(RELEASE_LEASE_SQL)
            .bind(volume.0)
            .bind(holder.node_id)
            .bind(holder.incarnation)
            .bind(epoch.0)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() == 1)
    }

    async fn holds(
        &self,
        volume: VolumeId,
        holder: LeaseHolder,
        epoch: LeaseEpoch,
    ) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar(HOLDS_LEASE_SQL)
            .bind(volume.0)
            .bind(holder.node_id)
            .bind(holder.incarnation)
            .bind(epoch.0)
            .fetch_one(&self.pool)
            .await?)
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct LeaseRow {
    holder: Option<LeaseHolder>,
    epoch: i64,
    expires_at: Option<Duration>,
}

/// The same rules in memory, against a clock that only [`Self::advance`]
/// moves, standing in for the database clock.
#[derive(Default)]
pub struct InMemoryVolumeLeaseRepository {
    rows: Mutex<HashMap<VolumeId, LeaseRow>>,
    now: Mutex<Duration>,
}

impl InMemoryVolumeLeaseRepository {
    pub fn new() -> Self {
        Self::default()
    }

    /// Move the store's clock on.
    pub fn advance(&self, by: Duration) {
        *self.now.lock() += by;
    }
}

#[async_trait]
impl VolumeLeaseRepository for InMemoryVolumeLeaseRepository {
    async fn acquire(
        &self,
        volume: VolumeId,
        holder: LeaseHolder,
        ttl: Duration,
    ) -> anyhow::Result<Option<LeaseEpoch>> {
        let now = *self.now.lock();
        let mut rows = self.rows.lock();
        let row = rows.entry(volume).or_default();
        let grantable = match (row.holder, row.expires_at) {
            (None, _) | (_, None) => true,
            (Some(_), Some(expires)) if expires < now => true,
            (Some(held), _) => {
                held.node_id == holder.node_id && held.incarnation <= holder.incarnation
            }
        };
        if !grantable {
            return Ok(None);
        }
        if row.holder != Some(holder) {
            row.epoch += 1;
        }
        row.holder = Some(holder);
        row.expires_at = Some(now + ttl);
        Ok(Some(LeaseEpoch(row.epoch)))
    }

    async fn release(
        &self,
        volume: VolumeId,
        holder: LeaseHolder,
        epoch: LeaseEpoch,
    ) -> anyhow::Result<bool> {
        let mut rows = self.rows.lock();
        match rows.get_mut(&volume) {
            Some(row) if row.holder == Some(holder) && row.epoch == epoch.0 => {
                row.holder = None;
                row.expires_at = None;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn holds(
        &self,
        volume: VolumeId,
        holder: LeaseHolder,
        epoch: LeaseEpoch,
    ) -> anyhow::Result<bool> {
        let now = *self.now.lock();
        Ok(self.rows.lock().get(&volume).is_some_and(|row| {
            row.holder == Some(holder)
                && row.epoch == epoch.0
                && row.expires_at.is_some_and(|expires| expires > now)
        }))
    }
}

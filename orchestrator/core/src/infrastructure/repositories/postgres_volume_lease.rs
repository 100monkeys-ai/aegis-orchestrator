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
use crate::domain::volume_lease::{
    LeaseEpoch, LeaseGrant, LeaseHolder, StoreInstant, VolumeLeaseRepository,
};

/// Create a volume's lease row if it has none.
pub const ENSURE_LEASE_SQL: &str = r#"
INSERT INTO volume_leases (volume_id) VALUES ($1) ON CONFLICT (volume_id) DO NOTHING
"#;

/// Acquire or renew: granted when the volume is unheld, when its lease has
/// run out by the database clock, or when this node holds it at this or an
/// older incarnation. A process that gave the lease up does not get it again.
/// `SET` expressions read the row as it was.
pub const ACQUIRE_LEASE_SQL: &str = r#"
UPDATE volume_leases SET
    epoch = CASE
        WHEN holder_node_id = $2 AND holder_incarnation = $3 THEN epoch
        ELSE epoch + 1
    END,
    holder_node_id     = $2,
    holder_incarnation = $3,
    lease_expires_at   = now() + make_interval(secs => $4),
    drained_at         = CASE WHEN $5 THEN now() ELSE drained_at END,
    -- A drain is asked of the holder it was asked of: a change of holder
    -- clears it, and a host still wanting it asks again on its next pass.
    wanted_until       = CASE
        WHEN holder_node_id = $2 AND holder_incarnation = $3 THEN wanted_until
        ELSE NULL
    END
WHERE volume_id = $1
  AND (
        holder_node_id IS NULL
     OR lease_expires_at IS NULL
     OR lease_expires_at < now()
     OR (holder_node_id = $2 AND holder_incarnation <= $3)
  )
  AND NOT COALESCE(
        holder_node_id = $2 AND holder_incarnation = $3 AND lease_expires_at IS NULL,
        false
  )
RETURNING epoch, COALESCE(wanted_until > now(), false) AS wanted
"#;

/// Ask the holder, whoever it is, for a drain: the ask runs until the later
/// of any ask already running and `$2` seconds from now. Answers the store's
/// time of asking, in microseconds since the Unix epoch.
pub const WANT_LEASE_SQL: &str = r#"
UPDATE volume_leases SET
    wanted_until = GREATEST(wanted_until, now() + make_interval(secs => $2))
WHERE volume_id = $1
RETURNING (extract(epoch FROM now()) * 1000000)::bigint
"#;

/// Whether every write the holder made before `$2` (microseconds since the
/// Unix epoch, on the store's clock) is in storage: it drained at or after
/// then, or no live holder remains.
pub const DRAINED_SINCE_SQL: &str = r#"
SELECT COALESCE((
    SELECT holder_node_id IS NULL
        OR lease_expires_at IS NULL
        OR lease_expires_at < now()
        OR (drained_at IS NOT NULL
            AND (extract(epoch FROM drained_at) * 1000000)::bigint >= $2)
    FROM volume_leases WHERE volume_id = $1
), true)
"#;

/// Give a lease up, only under the epoch it was held at.
pub const RELEASE_LEASE_SQL: &str = r#"
UPDATE volume_leases SET
    holder_node_id     = NULL,
    holder_incarnation = NULL,
    lease_expires_at   = NULL
WHERE volume_id = $1 AND holder_node_id = $2 AND holder_incarnation = $3 AND epoch = $4
"#;

/// A stopping process gives its lease up with everything stored: the row
/// keeps its name, and a lease that never runs out by itself says so.
pub const GIVE_UP_LEASE_SQL: &str = r#"
UPDATE volume_leases SET
    lease_expires_at = NULL
WHERE volume_id = $1 AND holder_node_id = $2 AND holder_incarnation = $3
"#;

/// What earlier incarnations of a node were the last to hold, and whether
/// each was given up.
pub const LEFT_BY_EARLIER_STARTS_SQL: &str = r#"
SELECT volume_id, lease_expires_at IS NULL AS given_up
FROM volume_leases
WHERE holder_node_id = $1 AND holder_incarnation < $2
"#;

/// Whether anybody but this holder has ever held the volume: the epoch moves
/// with every change of holder, from 0.
pub const HELD_BEFORE_SQL: &str = r#"
SELECT COALESCE((
    SELECT epoch > CASE
        WHEN holder_node_id = $2 AND holder_incarnation = $3 THEN 1
        ELSE 0
    END
    FROM volume_leases WHERE volume_id = $1
), false)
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
        drained: bool,
    ) -> anyhow::Result<Option<LeaseGrant>> {
        self.ensure(volume).await?;
        let granted: Option<(i64, bool)> = sqlx::query_as(ACQUIRE_LEASE_SQL)
            .bind(volume.0)
            .bind(holder.node_id)
            .bind(holder.incarnation)
            .bind(ttl.as_secs_f64())
            .bind(drained)
            .fetch_optional(&self.pool)
            .await?;
        Ok(granted.map(|(epoch, wanted)| LeaseGrant {
            epoch: LeaseEpoch(epoch),
            wanted,
        }))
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

    async fn give_up(&self, volume: VolumeId, holder: LeaseHolder) -> anyhow::Result<bool> {
        let done = sqlx::query(GIVE_UP_LEASE_SQL)
            .bind(volume.0)
            .bind(holder.node_id)
            .bind(holder.incarnation)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() == 1)
    }

    async fn left_by_earlier_starts(
        &self,
        holder: LeaseHolder,
    ) -> anyhow::Result<Vec<(VolumeId, bool)>> {
        let left: Vec<(uuid::Uuid, bool)> = sqlx::query_as(LEFT_BY_EARLIER_STARTS_SQL)
            .bind(holder.node_id)
            .bind(holder.incarnation)
            .fetch_all(&self.pool)
            .await?;
        Ok(left
            .into_iter()
            .map(|(volume, given_up)| (VolumeId(volume), given_up))
            .collect())
    }

    async fn held_before(&self, volume: VolumeId, holder: LeaseHolder) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar(HELD_BEFORE_SQL)
            .bind(volume.0)
            .bind(holder.node_id)
            .bind(holder.incarnation)
            .fetch_one(&self.pool)
            .await?)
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

    async fn want(&self, volume: VolumeId, ttl: Duration) -> anyhow::Result<StoreInstant> {
        self.ensure(volume).await?;
        let asked: i64 = sqlx::query_scalar(WANT_LEASE_SQL)
            .bind(volume.0)
            .bind(ttl.as_secs_f64())
            .fetch_one(&self.pool)
            .await?;
        Ok(StoreInstant(asked))
    }

    async fn drained_since(&self, volume: VolumeId, asked: StoreInstant) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar(DRAINED_SINCE_SQL)
            .bind(volume.0)
            .bind(asked.0)
            .fetch_one(&self.pool)
            .await?)
    }
}

impl PgVolumeLeaseRepository {
    async fn ensure(&self, volume: VolumeId) -> anyhow::Result<()> {
        sqlx::query(ENSURE_LEASE_SQL)
            .bind(volume.0)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct LeaseRow {
    holder: Option<LeaseHolder>,
    epoch: i64,
    expires_at: Option<Duration>,
    wanted_until: Option<Duration>,
    drained_at: Option<Duration>,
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
        drained: bool,
    ) -> anyhow::Result<Option<LeaseGrant>> {
        let now = *self.now.lock();
        let mut rows = self.rows.lock();
        let row = rows.entry(volume).or_default();
        let grantable = match (row.holder, row.expires_at) {
            (None, _) => true,
            // Given up, for good by the one that did.
            (Some(held), None) => held != holder,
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
            row.wanted_until = None;
        }
        row.holder = Some(holder);
        row.expires_at = Some(now + ttl);
        if drained {
            row.drained_at = Some(now);
        }
        Ok(Some(LeaseGrant {
            epoch: LeaseEpoch(row.epoch),
            wanted: row.wanted_until.is_some_and(|until| until > now),
        }))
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

    async fn give_up(&self, volume: VolumeId, holder: LeaseHolder) -> anyhow::Result<bool> {
        let mut rows = self.rows.lock();
        match rows.get_mut(&volume) {
            Some(row) if row.holder == Some(holder) => {
                row.expires_at = None;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn left_by_earlier_starts(
        &self,
        holder: LeaseHolder,
    ) -> anyhow::Result<Vec<(VolumeId, bool)>> {
        let rows = self.rows.lock();
        let left = rows.iter().filter_map(|(volume, row)| {
            let held = row.holder?;
            let earlier = held.node_id == holder.node_id && held.incarnation < holder.incarnation;
            earlier.then_some((*volume, row.expires_at.is_none()))
        });
        Ok(left.collect())
    }

    async fn held_before(&self, volume: VolumeId, holder: LeaseHolder) -> anyhow::Result<bool> {
        Ok(self.rows.lock().get(&volume).is_some_and(|row| {
            let own = i64::from(row.holder == Some(holder));
            row.epoch > own
        }))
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

    async fn want(&self, volume: VolumeId, ttl: Duration) -> anyhow::Result<StoreInstant> {
        let now = *self.now.lock();
        let mut rows = self.rows.lock();
        let row = rows.entry(volume).or_default();
        row.wanted_until = Some(row.wanted_until.map_or(now + ttl, |w| w.max(now + ttl)));
        Ok(StoreInstant(now.as_micros() as i64))
    }

    async fn drained_since(&self, volume: VolumeId, asked: StoreInstant) -> anyhow::Result<bool> {
        let now = *self.now.lock();
        Ok(self.rows.lock().get(&volume).is_none_or(|row| {
            row.holder.is_none()
                || row.expires_at.is_none_or(|expires| expires < now)
                || row
                    .drained_at
                    .is_some_and(|at| at.as_micros() as i64 >= asked.0)
        }))
    }
}

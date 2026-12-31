// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Volume ownership lease (ADR-036 Updates, storage step 3a)
//!
//! Each core runs one AegisFSAL, and a volume can be mounted on two hosts at
//! once. A write-back queue is correct only on the one host that holds the
//! volume's lease: one queue per volume orders every mutation, and a flush
//! carries the lease's epoch, so a flush made after the lease changed hands
//! is refused. A host without the lease writes through, as every host does
//! today.
//!
//! # Architecture
//!
//! - **Layer:** Domain
//! - **Purpose:** The lease's identity, epoch and repository contract

use async_trait::async_trait;
use std::time::Duration;
use uuid::Uuid;

use crate::domain::storage::StorageError;
use crate::domain::volume::VolumeId;

/// The process that holds, or asks for, a lease: a cluster node and the
/// incarnation of its core. A newer incarnation of the same node takes over
/// its predecessor's leases at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LeaseHolder {
    pub node_id: Uuid,
    pub incarnation: i64,
}

/// The fencing token of a volume's lease: it moves on every change of
/// holder and never on a renewal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LeaseEpoch(pub i64);

/// A moment on the store's own clock, in microseconds since the Unix epoch.
/// A host compares these only with each other, never with its own clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StoreInstant(pub i64);

/// A lease granted or renewed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseGrant {
    /// The epoch the lease is now held at.
    pub epoch: LeaseEpoch,
    /// Another host has asked for a drain that has not run out yet: while
    /// this holds, the holder drains its queue and writes through
    /// (storage step 4, migration 102).
    pub wanted: bool,
}

/// The volume leases, judged by the store's own clock.
#[async_trait]
pub trait VolumeLeaseRepository: Send + Sync {
    /// Acquire or renew `volume`'s lease for `ttl`. It is granted when the
    /// volume is unheld, when its lease has run out, or when `holder` (or an
    /// older incarnation of its node) holds it. Answers the epoch it is now
    /// held at, and whether a drain is asked for, or `None` when another
    /// holder's lease still runs.
    ///
    /// `drained` says the holder's queue for `volume` is empty and stays
    /// empty while the drain is asked for: the store then stamps the moment,
    /// which the hosts that asked are waiting on.
    async fn acquire(
        &self,
        volume: VolumeId,
        holder: LeaseHolder,
        ttl: Duration,
        drained: bool,
    ) -> anyhow::Result<Option<LeaseGrant>>;

    /// Give the lease up, only under the epoch it was held at. Answers
    /// whether it was given up.
    async fn release(
        &self,
        volume: VolumeId,
        holder: LeaseHolder,
        epoch: LeaseEpoch,
    ) -> anyhow::Result<bool>;

    /// The stopping process `holder` holds `volume` no more, and all that
    /// `volume` gained under it is in storage. The row keeps naming it, with
    /// no time at which the lease runs out: that is how a later start of its
    /// node tells this from a process that died. Anybody else may take the
    /// lease at once. Answers whether `holder` was still the last to hold it.
    async fn give_up(&self, volume: VolumeId, holder: LeaseHolder) -> anyhow::Result<bool>;

    /// The volumes whose last holder is an earlier incarnation of `holder`'s
    /// node, each with whether it gave the lease up ([`Self::give_up`]).
    async fn left_by_earlier_starts(
        &self,
        holder: LeaseHolder,
    ) -> anyhow::Result<Vec<(VolumeId, bool)>>;

    /// Whether anybody but `holder` has ever held `volume`'s lease: when
    /// nobody has, nobody has queued a change of it.
    async fn held_before(&self, volume: VolumeId, holder: LeaseHolder) -> anyhow::Result<bool>;

    /// The fence: whether `holder` still holds `volume`'s lease at `epoch`,
    /// unexpired. A flush is made only while this holds.
    async fn holds(
        &self,
        volume: VolumeId,
        holder: LeaseHolder,
        epoch: LeaseEpoch,
    ) -> anyhow::Result<bool>;

    /// Ask `volume`'s holder, whoever it is, to drain and write through for
    /// the next `ttl`. Answers the store's time of asking, which
    /// [`Self::drained_since`] is asked against.
    async fn want(&self, volume: VolumeId, ttl: Duration) -> anyhow::Result<StoreInstant>;

    /// Whether every write `volume`'s holder made before `asked` is in
    /// storage: it has drained since then, or no live holder remains.
    async fn drained_since(&self, volume: VolumeId, asked: StoreInstant) -> anyhow::Result<bool>;
}

/// How a volume's writes go on this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteMode {
    /// This host holds the lease at this epoch, and nobody has asked for a
    /// drain: writes may be queued.
    WriteBack(LeaseEpoch),
    /// Another host holds it, it could not be had, or a drain is asked for:
    /// every write goes straight to storage.
    WriteThrough,
}

/// The fence's answer before a flush (ruling (a), 2026-12-13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fence {
    /// This host holds the lease at the epoch, by the store's clock and its
    /// own: flush, with requests that end by `until`.
    Held { until: std::time::Instant },
    /// Another host holds it: nothing may be flushed under the epoch. The
    /// queue is dropped and the loss answered as EIO; it is never written
    /// late over another holder's work.
    Lost,
    /// The store did not say who holds it: nothing is flushed now, and the
    /// queue is kept for the next try.
    Unanswered,
}

/// What the write-back queue needs of this host's volume leases.
#[async_trait::async_trait]
pub trait WriteBackLease: Send + Sync {
    /// How `volume`'s new writes go now.
    fn mode(&self, volume: VolumeId) -> WriteMode;
    /// The fence before a flush under `epoch`.
    async fn fence(&self, volume: VolumeId, epoch: LeaseEpoch) -> Fence;
    /// This host's queue of `volume` is empty (`true`) or holds writes.
    fn set_drained(&self, volume: VolumeId, drained: bool);
    /// Wait until this host may read and write `volume` in storage: it
    /// holds the lease, or the holder has drained its queue since this host
    /// asked, or no live holder remains.
    async fn clear_to_read(&self, volume: VolumeId) -> anyhow::Result<()>;
    /// The volumes mounted on this host. By default, none.
    fn mounted(&self) -> Vec<VolumeId> {
        Vec::new()
    }
    /// This process is stopping, and all `volume` gained here is in storage:
    /// its lease is given up for good, so that the next start of this node
    /// knows it ([`VolumeLeaseRepository::give_up`]). By default, nothing.
    async fn give_up(&self, _volume: VolumeId) {}
}

/// What the volume leases tell the write-back queue.
#[async_trait::async_trait]
pub trait LeaseListener: Send + Sync {
    /// Another host asked for `volume` to be drained.
    fn wanted(&self, volume: VolumeId);
    /// `volume` is mounted here no more: whether its lease may be released,
    /// with nothing left to send under it. Answers at once. What is left is
    /// sent meanwhile, for each time this is asked, and is dropped from `by`
    /// on.
    fn releasing(&self, volume: VolumeId, by: std::time::Instant) -> bool;
    /// Wait until all `volume` gained here is in storage, for at most
    /// `within`.
    async fn stored(&self, volume: VolumeId, within: Duration) -> Result<(), StorageError>;
}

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

/// The volume leases, judged by the store's own clock.
#[async_trait]
pub trait VolumeLeaseRepository: Send + Sync {
    /// Acquire or renew `volume`'s lease for `ttl`. It is granted when the
    /// volume is unheld, when its lease has run out, or when `holder` (or an
    /// older incarnation of its node) holds it. Answers the epoch it is now
    /// held at, or `None` when another holder's lease still runs.
    async fn acquire(
        &self,
        volume: VolumeId,
        holder: LeaseHolder,
        ttl: Duration,
    ) -> anyhow::Result<Option<LeaseEpoch>>;

    /// Give the lease up, only under the epoch it was held at. Answers
    /// whether it was given up.
    async fn release(
        &self,
        volume: VolumeId,
        holder: LeaseHolder,
        epoch: LeaseEpoch,
    ) -> anyhow::Result<bool>;

    /// The fence: whether `holder` still holds `volume`'s lease at `epoch`,
    /// unexpired. A flush is made only while this holds.
    async fn holds(
        &self,
        volume: VolumeId,
        holder: LeaseHolder,
        epoch: LeaseEpoch,
    ) -> anyhow::Result<bool>;
}

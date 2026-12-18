// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # This host's volume leases (ADR-036 Updates, storage step 3a)
//!
//! A volume mounted on this host is entered here when its first registration
//! arrives, and left when its last one goes. One loop does every lease
//! statement, so an enter and a leave can never race each other: each pass
//! acquires or renews the lease of every volume entered, and releases the
//! lease of every volume left.
//!
//! A volume is written back only while this host holds its lease, judged
//! twice: by the store's clock (the fence, [`VolumeLeases::flush`]) and by
//! this host's own monotonic clock from the moment the grant was asked for,
//! less a margin, so a flush never starts on a lease that could run out
//! before the flush ends. Every other volume is written through, exactly as
//! every write is today.
//!
//! # Architecture
//!
//! - **Layer:** Application
//! - **Purpose:** Hold, renew and release volume leases; fence the flushes

use parking_lot::Mutex;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;

use crate::domain::volume::VolumeId;
use crate::domain::volume_lease::{LeaseEpoch, LeaseHolder, VolumeLeaseRepository};

/// How long a lease is granted for.
pub const VOLUME_LEASE_TTL: Duration = Duration::from_secs(30);

/// How long before its local deadline this host stops trusting a lease: a
/// flush must start at least this long before the lease could run out.
pub const VOLUME_LEASE_MARGIN: Duration = Duration::from_secs(10);

/// How a volume's writes go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteMode {
    /// This host holds the lease at this epoch: writes may be queued.
    WriteBack(LeaseEpoch),
    /// Another host holds it, or it could not be had: every write goes
    /// straight to storage.
    WriteThrough,
}

/// How a flush went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flushed {
    /// Made under the lease.
    UnderLease,
    /// The lease was no longer this host's at the epoch, so the batch was
    /// written through instead.
    WroteThrough,
}

#[derive(Debug, Default)]
struct Entered {
    /// Registrations of the volume present on this host.
    refs: usize,
    /// The epoch held, with when this host stops trusting it.
    held: Option<(LeaseEpoch, Instant)>,
}

pub struct VolumeLeases {
    repository: Arc<dyn VolumeLeaseRepository>,
    holder: LeaseHolder,
    ttl: Duration,
    margin: Duration,
    volumes: Mutex<HashMap<VolumeId, Entered>>,
    wake: Notify,
}

impl VolumeLeases {
    pub fn new(repository: Arc<dyn VolumeLeaseRepository>, holder: LeaseHolder) -> Self {
        Self::with_timing(repository, holder, VOLUME_LEASE_TTL, VOLUME_LEASE_MARGIN)
    }

    pub fn with_timing(
        repository: Arc<dyn VolumeLeaseRepository>,
        holder: LeaseHolder,
        ttl: Duration,
        margin: Duration,
    ) -> Self {
        Self {
            repository,
            holder,
            ttl,
            margin,
            volumes: Mutex::new(HashMap::new()),
            wake: Notify::new(),
        }
    }

    pub fn holder(&self) -> LeaseHolder {
        self.holder
    }

    /// A registration of `volume` arrived on this host.
    pub fn enter(&self, volume: VolumeId) {
        self.volumes.lock().entry(volume).or_default().refs += 1;
        self.wake.notify_one();
    }

    /// A registration of `volume` left this host.
    pub fn leave(&self, volume: VolumeId) {
        if let Some(entered) = self.volumes.lock().get_mut(&volume) {
            entered.refs = entered.refs.saturating_sub(1);
        }
        self.wake.notify_one();
    }

    /// The epoch this host holds `volume`'s lease at and still trusts by its
    /// own clock, if any.
    fn trusted(entered: &Entered, now: Instant) -> Option<LeaseEpoch> {
        match entered.held {
            Some((epoch, until)) if entered.refs > 0 && now < until => Some(epoch),
            _ => None,
        }
    }

    /// How `volume`'s writes go now.
    pub fn mode(&self, volume: VolumeId) -> WriteMode {
        let now = Instant::now();
        self.volumes
            .lock()
            .get(&volume)
            .and_then(|entered| Self::trusted(entered, now))
            .map_or(WriteMode::WriteThrough, WriteMode::WriteBack)
    }

    /// The volumes whose lease this host holds.
    pub fn held(&self) -> usize {
        let now = Instant::now();
        self.volumes
            .lock()
            .values()
            .filter(|entered| Self::trusted(entered, now).is_some())
            .count()
    }

    /// One pass: acquire or renew the lease of every volume entered, release
    /// the lease of every volume left.
    pub async fn reconcile(&self) {
        self.pass().await;
        metrics::gauge!("aegis_volume_leases_held").set(self.held() as f64);
    }

    async fn pass(&self) {
        let snapshot: Vec<(VolumeId, usize, Option<LeaseEpoch>)> = self
            .volumes
            .lock()
            .iter()
            .map(|(volume, entered)| (*volume, entered.refs, entered.held.map(|(e, _)| e)))
            .collect();
        for (volume, refs, held) in snapshot {
            if refs > 0 {
                // The local deadline counts from before the store was asked,
                // so it can only fall before the store's.
                let asked_at = Instant::now();
                let granted = self.repository.acquire(volume, self.holder, self.ttl).await;
                let mut volumes = self.volumes.lock();
                let Some(entered) = volumes.get_mut(&volume) else {
                    continue;
                };
                match granted {
                    Ok(Some(epoch)) => {
                        let until = asked_at + self.ttl.saturating_sub(self.margin);
                        entered.held = Some((epoch, until));
                    }
                    Ok(None) => entered.held = None,
                    // Unanswered: keep what is held, which this host stops
                    // trusting at its own deadline.
                    Err(error) => tracing::warn!(%volume, %error, "volume lease not renewed"),
                }
            } else {
                if let Some(epoch) = held {
                    if let Err(error) = self.repository.release(volume, self.holder, epoch).await {
                        // It runs out by itself.
                        tracing::warn!(%volume, %error, "volume lease not released");
                    }
                }
                let mut volumes = self.volumes.lock();
                if let Some(entered) = volumes.get_mut(&volume) {
                    if entered.refs == 0 {
                        volumes.remove(&volume);
                    } else {
                        // Entered again while it was being released.
                        entered.held = None;
                    }
                }
            }
        }
    }

    /// Flush `batch` under the lease at `epoch` if this host still holds it,
    /// by the store's clock and its own; otherwise write it through. The
    /// batch is never dropped: it goes one way or the other.
    pub async fn flush<T, B, BF, W, WF>(
        &self,
        volume: VolumeId,
        epoch: LeaseEpoch,
        batch: T,
        write_back: B,
        write_through: W,
    ) -> anyhow::Result<Flushed>
    where
        B: FnOnce(T) -> BF,
        BF: Future<Output = anyhow::Result<()>>,
        W: FnOnce(T) -> WF,
        WF: Future<Output = anyhow::Result<()>>,
    {
        let trusted = self.mode(volume) == WriteMode::WriteBack(epoch);
        let fenced = trusted
            && match self.repository.holds(volume, self.holder, epoch).await {
                Ok(holds) => holds,
                Err(error) => {
                    tracing::warn!(%volume, %error, "volume lease fence unanswered");
                    false
                }
            };
        if fenced {
            write_back(batch).await?;
            return Ok(Flushed::UnderLease);
        }
        self.forget(volume, epoch);
        write_through(batch).await?;
        Ok(Flushed::WroteThrough)
    }

    /// This host no longer holds `volume`'s lease at `epoch`.
    fn forget(&self, volume: VolumeId, epoch: LeaseEpoch) {
        if let Some(entered) = self.volumes.lock().get_mut(&volume) {
            if entered.held.is_some_and(|(held, _)| held == epoch) {
                entered.held = None;
            }
        }
    }

    /// Run the loop: a pass every third of the lease, and at once after an
    /// enter or a leave.
    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut every = tokio::time::interval(self.ttl / 3);
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = every.tick() => {}
                    _ = self.wake.notified() => {}
                }
                self.reconcile().await;
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::repositories::postgres_volume_lease::InMemoryVolumeLeaseRepository;

    const TTL: Duration = Duration::from_secs(30);
    const LOCAL_MARGIN: Duration = Duration::from_secs(1);

    fn holder(n: u128) -> LeaseHolder {
        LeaseHolder {
            node_id: uuid::Uuid::from_u128(n),
            incarnation: 1,
        }
    }

    fn two_hosts() -> (
        Arc<InMemoryVolumeLeaseRepository>,
        VolumeLeases,
        VolumeLeases,
    ) {
        let store = Arc::new(InMemoryVolumeLeaseRepository::new());
        let a = VolumeLeases::with_timing(store.clone(), holder(1), TTL, LOCAL_MARGIN);
        let b = VolumeLeases::with_timing(store.clone(), holder(2), TTL, LOCAL_MARGIN);
        (store, a, b)
    }

    fn epoch_of(mode: WriteMode) -> LeaseEpoch {
        match mode {
            WriteMode::WriteBack(epoch) => epoch,
            WriteMode::WriteThrough => panic!("expected the lease, got write-through"),
        }
    }

    #[tokio::test]
    async fn two_hosts_contending_for_a_volume_only_one_holds_it() {
        let (_store, a, b) = two_hosts();
        let volume = VolumeId::new();
        a.enter(volume);
        b.enter(volume);
        a.reconcile().await;
        b.reconcile().await;
        assert!(
            matches!(a.mode(volume), WriteMode::WriteBack(_)),
            "the first host holds it"
        );
        assert_eq!(
            b.mode(volume),
            WriteMode::WriteThrough,
            "the second writes through"
        );
        assert_eq!((a.held(), b.held()), (1, 0));

        // Once the holder's last registration leaves, the other host takes it,
        // at a new epoch.
        let first = epoch_of(a.mode(volume));
        a.leave(volume);
        a.reconcile().await;
        b.reconcile().await;
        assert_eq!(a.mode(volume), WriteMode::WriteThrough);
        assert!(
            epoch_of(b.mode(volume)) > first,
            "the epoch moves with the holder"
        );
    }

    #[tokio::test]
    async fn renewal_is_judged_by_the_stores_clock() {
        let (store, a, b) = two_hosts();
        let volume = VolumeId::new();
        a.enter(volume);
        b.enter(volume);
        a.reconcile().await;
        let epoch = epoch_of(a.mode(volume));

        // Renewed before it runs out, the lease stays a's at the same epoch,
        // past the end of the first grant.
        for _ in 0..3 {
            store.advance(TTL * 2 / 3);
            a.reconcile().await;
            b.reconcile().await;
            assert_eq!(
                a.mode(volume),
                WriteMode::WriteBack(epoch),
                "renewal keeps the epoch"
            );
            assert_eq!(b.mode(volume), WriteMode::WriteThrough);
        }

        // Not renewed, it runs out by the store's clock and b takes it.
        store.advance(TTL + Duration::from_secs(1));
        b.reconcile().await;
        assert!(epoch_of(b.mode(volume)) > epoch);
        a.reconcile().await;
        assert_eq!(
            a.mode(volume),
            WriteMode::WriteThrough,
            "a learns it lost the lease"
        );
    }

    #[tokio::test]
    async fn a_flush_under_a_superseded_epoch_is_refused() {
        let (store, a, b) = two_hosts();
        let volume = VolumeId::new();
        a.enter(volume);
        b.enter(volume);
        a.reconcile().await;
        let stale = epoch_of(a.mode(volume));
        store.advance(TTL + Duration::from_secs(1));
        b.reconcile().await;

        assert!(
            !store.holds(volume, a.holder(), stale).await.unwrap(),
            "the store refuses the old epoch"
        );
        let wrote_back = Arc::new(Mutex::new(false));
        let flag = wrote_back.clone();
        let flushed = a
            .flush(
                volume,
                stale,
                (),
                |_| async move {
                    *flag.lock() = true;
                    Ok(())
                },
                |_| async { Ok(()) },
            )
            .await
            .unwrap();
        assert_eq!(flushed, Flushed::WroteThrough);
        assert!(
            !*wrote_back.lock(),
            "nothing was flushed under the old epoch"
        );
        assert!(
            !store.release(volume, a.holder(), stale).await.unwrap(),
            "nor can the old holder release the new holder's lease"
        );
        assert!(matches!(b.mode(volume), WriteMode::WriteBack(_)));
    }

    #[tokio::test]
    async fn a_lease_lost_while_a_write_is_queued_writes_it_through_whole() {
        let (store, a, b) = two_hosts();
        let volume = VolumeId::new();
        a.enter(volume);
        b.enter(volume);
        a.reconcile().await;
        // A write is queued under the lease...
        let epoch = epoch_of(a.mode(volume));
        let queued = vec![b"first".to_vec(), b"second".to_vec(), b"third".to_vec()];

        // ...and before it is flushed the lease runs out and b takes it.
        store.advance(TTL + Duration::from_secs(1));
        b.reconcile().await;

        let through = Arc::new(Mutex::new(Vec::new()));
        let sink = through.clone();
        let flushed = a
            .flush(
                volume,
                epoch,
                queued.clone(),
                |_| async { anyhow::bail!("must not be flushed under the lost lease") },
                |batch: Vec<Vec<u8>>| async move {
                    sink.lock().extend(batch);
                    Ok(())
                },
            )
            .await
            .unwrap();
        assert_eq!(flushed, Flushed::WroteThrough);
        assert_eq!(
            *through.lock(),
            queued,
            "every write, in order, nothing lost"
        );
        assert_eq!(
            a.mode(volume),
            WriteMode::WriteThrough,
            "and a writes through from now on"
        );
    }

    #[tokio::test]
    async fn a_lease_this_host_can_no_longer_trust_is_not_flushed_under() {
        // The store still says yes, but the lease is within its margin of
        // this host's own deadline: a flush could outlive it.
        let store = Arc::new(InMemoryVolumeLeaseRepository::new());
        let a = VolumeLeases::with_timing(
            store.clone(),
            holder(1),
            Duration::from_millis(200),
            Duration::from_millis(150),
        );
        let volume = VolumeId::new();
        a.enter(volume);
        a.reconcile().await;
        let epoch = epoch_of(a.mode(volume));
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(a.mode(volume), WriteMode::WriteThrough);
        let flushed = a
            .flush(
                volume,
                epoch,
                (),
                |_| async { anyhow::bail!("must not be flushed") },
                |_| async { Ok(()) },
            )
            .await
            .unwrap();
        assert_eq!(flushed, Flushed::WroteThrough);
    }

    #[tokio::test]
    async fn leaving_releases_the_lease_and_entering_twice_needs_two_leaves() {
        let (store, a, _b) = two_hosts();
        let volume = VolumeId::new();
        a.enter(volume);
        a.enter(volume);
        a.reconcile().await;
        let epoch = epoch_of(a.mode(volume));
        a.leave(volume);
        a.reconcile().await;
        assert_eq!(
            a.mode(volume),
            WriteMode::WriteBack(epoch),
            "one registration still here"
        );
        a.leave(volume);
        a.reconcile().await;
        assert_eq!(a.held(), 0);
        assert!(
            !store.holds(volume, a.holder(), epoch).await.unwrap(),
            "released"
        );
    }
}

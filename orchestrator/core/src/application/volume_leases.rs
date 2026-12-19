// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # This host's volume leases (ADR-036 Updates, storage steps 3a and 4)
//!
//! A volume mounted on this host is entered here when its first registration
//! arrives, and left when its last one goes. One loop does every lease
//! statement, so an enter and a leave can never race each other: each pass
//! acquires or renews the lease of every volume entered, and releases the
//! lease of every volume left.
//!
//! A volume is written back only while this host holds its lease, judged
//! twice: by the store's clock ([`VolumeLeases::fence`]) and by this host's
//! own monotonic clock from the moment the grant was asked for, less a
//! margin, so a flush never starts on a lease that could run out before the
//! flush ends. Every other volume is written through.
//!
//! **Drain requests (storage step 4, migration 102).** A host that has a
//! volume entered without holding its lease asks the holder for a drain on
//! every pass, and before its first read waits until the holder has drained
//! since it asked ([`VolumeLeases::clear_to_read`]). A holder whose renewal
//! says a drain is asked for writes through ([`VolumeLeases::mode`]) until
//! the ask runs out, drains what it queued, and says so on its next renewal.
//! While this host holds any lease it renews every [`BUSY_RENEWAL`], so a
//! drain asked for is seen within that.
//!
//! # Architecture
//!
//! - **Layer:** Application
//! - **Purpose:** Hold, renew and release volume leases; fence the flushes;
//!   answer drain requests

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

use crate::domain::volume::VolumeId;
pub use crate::domain::volume_lease::{Fence, WriteMode};
use crate::domain::volume_lease::{
    LeaseEpoch, LeaseHolder, LeaseListener, StoreInstant, VolumeLeaseRepository, WriteBackLease,
};

/// How long a lease is granted for.
pub const VOLUME_LEASE_TTL: Duration = Duration::from_secs(30);

/// How long before its local deadline this host stops trusting a lease: a
/// flush must start at least this long before the lease could run out.
pub const VOLUME_LEASE_MARGIN: Duration = Duration::from_secs(10);

/// How often this host renews while it holds any lease, so another host's
/// drain request waits at most about this long to be seen.
pub const BUSY_RENEWAL: Duration = Duration::from_secs(2);

/// How often a host waiting on a drain asks whether it has run.
const DRAIN_POLL: Duration = Duration::from_millis(250);

#[derive(Debug)]
struct Entered {
    /// Registrations of the volume present on this host.
    refs: usize,
    /// The epoch held, with when this host stops trusting it.
    held: Option<(LeaseEpoch, Instant)>,
    /// The holder's renewal says another host asked for a drain.
    wanted: bool,
    /// This host's queue of the volume is empty and stays empty while the
    /// drain is asked for: said on the next renewal.
    drained: bool,
    /// This host asked another holder for a drain at this store time.
    asked: Option<StoreInstant>,
    /// Since this host asked, the holder has drained: reads may go on.
    clear: bool,
}

impl Default for Entered {
    fn default() -> Self {
        Self {
            refs: 0,
            held: None,
            wanted: false,
            // Nothing is queued until a write is.
            drained: true,
            asked: None,
            clear: false,
        }
    }
}

pub struct VolumeLeases {
    repository: Arc<dyn VolumeLeaseRepository>,
    holder: LeaseHolder,
    ttl: Duration,
    margin: Duration,
    volumes: Mutex<HashMap<VolumeId, Entered>>,
    wake: Notify,
    listener: OnceLock<Arc<dyn LeaseListener>>,
    /// Volumes not entered here that were cleared to read, until when: an
    /// ask keeps the holder writing through until it runs out, so nothing
    /// it writes in the meantime waits in its queue.
    cleared: Mutex<HashMap<VolumeId, Instant>>,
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
            listener: OnceLock::new(),
            cleared: Mutex::new(HashMap::new()),
        }
    }

    pub fn holder(&self) -> LeaseHolder {
        self.holder
    }

    /// Tell `listener` of every drain asked for and every lease about to be
    /// released. Set once, by the write-back queue.
    pub fn listen(&self, listener: Arc<dyn LeaseListener>) {
        let _ = self.listener.set(listener);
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
    /// own clock, with that deadline, if any.
    fn trusted(entered: &Entered, now: Instant) -> Option<(LeaseEpoch, Instant)> {
        match entered.held {
            Some((epoch, until)) if entered.refs > 0 && now < until => Some((epoch, until)),
            _ => None,
        }
    }

    /// How `volume`'s new writes go now.
    pub fn mode(&self, volume: VolumeId) -> WriteMode {
        let now = Instant::now();
        self.volumes
            .lock()
            .get(&volume)
            .filter(|entered| !entered.wanted)
            .and_then(|entered| Self::trusted(entered, now))
            .map_or(WriteMode::WriteThrough, |(epoch, _)| {
                WriteMode::WriteBack(epoch)
            })
    }

    /// Whether this host holds `volume`'s lease and trusts it, drain asked
    /// for or not.
    pub fn holds(&self, volume: VolumeId) -> bool {
        let now = Instant::now();
        self.volumes
            .lock()
            .get(&volume)
            .and_then(|entered| Self::trusted(entered, now))
            .is_some()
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

    /// This host's queue of `volume` is empty (`true`), or holds writes
    /// again (`false`). While a drain is asked for, an empty queue is said
    /// on every renewal.
    pub fn set_drained(&self, volume: VolumeId, drained: bool) {
        if let Some(entered) = self.volumes.lock().get_mut(&volume) {
            entered.drained = drained;
        }
    }

    /// One pass: acquire or renew the lease of every volume entered, ask for
    /// a drain of every volume entered that another host holds, release the
    /// lease of every volume left.
    pub async fn reconcile(&self) {
        self.pass().await;
        metrics::gauge!("aegis_volume_leases_held").set(self.held() as f64);
    }

    async fn pass(&self) {
        let snapshot: Vec<(VolumeId, usize, Option<LeaseEpoch>, bool)> = self
            .volumes
            .lock()
            .iter()
            .map(|(volume, entered)| {
                (
                    *volume,
                    entered.refs,
                    entered.held.map(|(e, _)| e),
                    entered.wanted && entered.drained,
                )
            })
            .collect();
        for (volume, refs, held, drained) in snapshot {
            if refs > 0 {
                // The local deadline counts from before the store was asked,
                // so it can only fall before the store's.
                let asked_at = Instant::now();
                let granted = self
                    .repository
                    .acquire(volume, self.holder, self.ttl, drained)
                    .await;
                let not_held = matches!(granted, Ok(None));
                let newly_wanted = {
                    let mut volumes = self.volumes.lock();
                    let Some(entered) = volumes.get_mut(&volume) else {
                        continue;
                    };
                    match granted {
                        Ok(Some(grant)) => {
                            let until = asked_at + self.ttl.saturating_sub(self.margin);
                            entered.held = Some((grant.epoch, until));
                            let newly = grant.wanted && !entered.wanted;
                            entered.wanted = grant.wanted;
                            entered.asked = None;
                            entered.clear = true;
                            newly
                        }
                        Ok(None) => {
                            entered.held = None;
                            entered.wanted = false;
                            false
                        }
                        // Unanswered: keep what is held, which this host
                        // stops trusting at its own deadline.
                        Err(error) => {
                            tracing::warn!(%volume, %error, "volume lease not renewed");
                            false
                        }
                    }
                };
                if newly_wanted {
                    if let Some(listener) = self.listener.get() {
                        listener.wanted(volume);
                    }
                }
                if not_held {
                    self.ask_for_drain(volume).await;
                }
            } else {
                if let Some(epoch) = held {
                    // What is queued under the lease goes to storage first.
                    if let Some(listener) = self.listener.get() {
                        listener.releasing(volume).await;
                    }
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

    /// Another host holds `volume`: keep a drain asked for while it is
    /// entered here, remembering when it was first asked.
    async fn ask_for_drain(&self, volume: VolumeId) {
        match self.repository.want(volume, self.ttl).await {
            Ok(asked) => {
                if let Some(entered) = self.volumes.lock().get_mut(&volume) {
                    if entered.asked.is_none() {
                        entered.asked = Some(asked);
                        entered.clear = false;
                    }
                }
            }
            Err(error) => tracing::warn!(%volume, %error, "volume drain not asked for"),
        }
    }

    /// Wait until this host may read `volume`: it holds the lease (its own
    /// queue answers), or the holder has drained since this host asked, or
    /// no live holder remains. A volume not entered here is asked for once.
    /// Gives up after a lease and its margin, when the holder's lease has
    /// run out if it never answered.
    pub async fn clear_to_read(&self, volume: VolumeId) -> anyhow::Result<()> {
        if self.holds(volume) {
            return Ok(());
        }
        let known = self
            .volumes
            .lock()
            .get(&volume)
            .map(|entered| (entered.clear, entered.asked));
        let asked = match known {
            Some((true, _)) => return Ok(()),
            Some((false, Some(asked))) => asked,
            Some((false, None)) => {
                let asked = self.repository.want(volume, self.ttl).await?;
                if let Some(entered) = self.volumes.lock().get_mut(&volume) {
                    entered.asked.get_or_insert(asked);
                }
                asked
            }
            None => {
                if self
                    .cleared
                    .lock()
                    .get(&volume)
                    .is_some_and(|until| Instant::now() < *until)
                {
                    return Ok(());
                }
                let asked_at = Instant::now();
                let asked = self.repository.want(volume, self.ttl).await?;
                self.wait_drained(volume, asked).await?;
                let mut cleared = self.cleared.lock();
                cleared.retain(|_, until| Instant::now() < *until);
                cleared.insert(volume, asked_at + self.ttl.saturating_sub(self.margin));
                return Ok(());
            }
        };
        self.wait_drained(volume, asked).await
    }

    /// Wait until the holder of `volume` drained since `asked`, or no live
    /// holder remains; give up after a lease and its margin.
    async fn wait_drained(&self, volume: VolumeId, asked: StoreInstant) -> anyhow::Result<()> {
        let give_up = Instant::now() + self.ttl + self.margin;
        loop {
            if self.repository.drained_since(volume, asked).await? {
                if let Some(entered) = self.volumes.lock().get_mut(&volume) {
                    if entered.asked == Some(asked) {
                        entered.clear = true;
                    }
                }
                return Ok(());
            }
            if Instant::now() >= give_up {
                anyhow::bail!(
                    "volume {volume}: its holder neither drained nor let its lease run out"
                );
            }
            tokio::time::sleep(DRAIN_POLL).await;
        }
    }

    /// The fence before a flush under `epoch`: held by this host's clock and
    /// the store's. When this host no longer trusts it by its own clock but
    /// the store still names it, it is renewed at the same epoch and the
    /// flush goes on; when another host holds it, it is [`Fence::Lost`].
    pub async fn fence(&self, volume: VolumeId, epoch: LeaseEpoch) -> Fence {
        let now = Instant::now();
        let trusted = self
            .volumes
            .lock()
            .get(&volume)
            .and_then(|entered| Self::trusted(entered, now));
        if let Some((held, until)) = trusted {
            if held == epoch {
                match self.repository.holds(volume, self.holder, epoch).await {
                    Ok(true) => return Fence::Held { until },
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(%volume, %error, "volume lease fence unanswered");
                    }
                }
            }
        }
        // Not trusted, or the store did not confirm: renew at once. The
        // same node and incarnation keep their epoch; another holder means
        // the epoch is gone.
        let asked_at = Instant::now();
        let drained = false;
        match self
            .repository
            .acquire(volume, self.holder, self.ttl, drained)
            .await
        {
            Ok(Some(grant)) if grant.epoch == epoch => {
                let until = asked_at + self.ttl.saturating_sub(self.margin);
                if let Some(entered) = self.volumes.lock().get_mut(&volume) {
                    entered.held = Some((epoch, until));
                    entered.wanted = grant.wanted;
                }
                Fence::Held { until }
            }
            Ok(Some(grant)) => {
                // Granted again, but at a new epoch: someone held it between.
                let until = asked_at + self.ttl.saturating_sub(self.margin);
                if let Some(entered) = self.volumes.lock().get_mut(&volume) {
                    entered.held = Some((grant.epoch, until));
                    entered.wanted = grant.wanted;
                }
                Fence::Lost
            }
            Ok(None) => {
                self.forget(volume, epoch);
                Fence::Lost
            }
            Err(error) => {
                tracing::warn!(%volume, %error, "volume lease not confirmed before a flush");
                Fence::Lost
            }
        }
    }

    /// This host no longer holds `volume`'s lease at `epoch`.
    fn forget(&self, volume: VolumeId, epoch: LeaseEpoch) {
        if let Some(entered) = self.volumes.lock().get_mut(&volume) {
            if entered.held.is_some_and(|(held, _)| held == epoch) {
                entered.held = None;
                entered.wanted = false;
            }
        }
    }

    /// How long to wait before the next pass: [`BUSY_RENEWAL`] while this
    /// host holds any lease, else a third of the lease.
    fn next_pass(&self) -> Duration {
        if self.held() > 0 {
            BUSY_RENEWAL.min(self.ttl / 3)
        } else {
            self.ttl / 3
        }
    }

    /// Run the loop: a pass every [`BUSY_RENEWAL`] while this host holds a
    /// lease, else every third of one, and at once after an enter or a
    /// leave.
    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(self.next_pass()) => {}
                    _ = self.wake.notified() => {}
                }
                self.reconcile().await;
            }
        })
    }
}

#[async_trait::async_trait]
impl WriteBackLease for VolumeLeases {
    fn mode(&self, volume: VolumeId) -> WriteMode {
        VolumeLeases::mode(self, volume)
    }

    async fn fence(&self, volume: VolumeId, epoch: LeaseEpoch) -> Fence {
        VolumeLeases::fence(self, volume, epoch).await
    }

    async fn clear_to_read(&self, volume: VolumeId) -> anyhow::Result<()> {
        VolumeLeases::clear_to_read(self, volume).await
    }

    fn set_drained(&self, volume: VolumeId, drained: bool) {
        VolumeLeases::set_drained(self, volume, drained)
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

    struct Seen(Arc<Mutex<Vec<VolumeId>>>);

    #[async_trait::async_trait]
    impl LeaseListener for Seen {
        fn wanted(&self, volume: VolumeId) {
            self.0.lock().push(volume);
        }
        async fn releasing(&self, _volume: VolumeId) {}
    }

    #[tokio::test]
    async fn two_hosts_contending_for_a_volume_only_one_holds_it() {
        let (_store, a, b) = two_hosts();
        let volume = VolumeId::new();
        a.enter(volume);
        b.enter(volume);
        a.reconcile().await;
        b.reconcile().await;
        assert!(matches!(a.mode(volume), WriteMode::WriteBack(_)));
        assert_eq!(b.mode(volume), WriteMode::WriteThrough);
        assert_eq!((a.held(), b.held()), (1, 0));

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
        for _ in 0..3 {
            store.advance(TTL * 2 / 3);
            a.reconcile().await;
            b.reconcile().await;
            // b asked for a drain each pass; a drains (nothing queued) and
            // writes through while it is asked for, keeping the lease.
            assert!(a.holds(volume), "renewal keeps the lease");
            assert_eq!(b.mode(volume), WriteMode::WriteThrough);
        }
        store.advance(TTL + Duration::from_secs(1));
        b.reconcile().await;
        assert!(epoch_of(b.mode(volume)) > epoch);
        a.reconcile().await;
        assert!(!a.holds(volume), "a learns it lost the lease");
    }

    #[tokio::test]
    async fn the_fence_refuses_a_superseded_epoch_as_lost() {
        let (store, a, b) = two_hosts();
        let volume = VolumeId::new();
        a.enter(volume);
        b.enter(volume);
        a.reconcile().await;
        let stale = epoch_of(a.mode(volume));
        store.advance(TTL + Duration::from_secs(1));
        b.reconcile().await;

        assert_eq!(a.fence(volume, stale).await, Fence::Lost);
        assert_eq!(a.mode(volume), WriteMode::WriteThrough);
        assert!(
            !store.release(volume, a.holder(), stale).await.unwrap(),
            "nor can the old holder release the new holder's lease"
        );
        assert!(matches!(b.mode(volume), WriteMode::WriteBack(_)));
    }

    /// Ruling (a): a lease that lapsed with nobody else taking it is renewed
    /// at the same epoch, and the queue flushes as it was.
    #[tokio::test]
    async fn a_lease_lapsed_with_nobody_else_holding_it_is_renewed_at_the_same_epoch() {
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
        // Past this host's own deadline, and past the store's.
        tokio::time::sleep(Duration::from_millis(80)).await;
        store.advance(Duration::from_secs(1));
        assert_eq!(a.mode(volume), WriteMode::WriteThrough, "no longer trusted");
        assert!(matches!(a.fence(volume, epoch).await, Fence::Held { .. }));
        assert_eq!(a.mode(volume), WriteMode::WriteBack(epoch), "same epoch");
    }

    /// The fence's deadline is this host's own, never later than the lease.
    #[tokio::test]
    async fn the_fences_deadline_is_the_local_deadline() {
        let (_store, a, _b) = two_hosts();
        let volume = VolumeId::new();
        a.enter(volume);
        let before = Instant::now();
        a.reconcile().await;
        let epoch = epoch_of(a.mode(volume));
        let Fence::Held { until } = a.fence(volume, epoch).await else {
            panic!("held");
        };
        assert!(until <= Instant::now() + TTL - LOCAL_MARGIN);
        assert!(until >= before + TTL - LOCAL_MARGIN - Duration::from_secs(1));
    }

    /// Step 4's drain request: the host without the lease asks; the holder
    /// sees it on its next renewal, writes through, says it drained; the
    /// asker reads only then.
    #[tokio::test]
    async fn a_drain_asked_for_is_answered_before_the_asker_reads() {
        let (_store, a, b) = two_hosts();
        let volume = VolumeId::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        a.listen(Arc::new(Seen(seen.clone())));

        a.enter(volume);
        a.reconcile().await;
        let epoch = epoch_of(a.mode(volume));
        a.set_drained(volume, false); // a has writes queued

        b.enter(volume);
        b.reconcile().await; // b cannot hold it, so it asks
        assert_eq!(b.mode(volume), WriteMode::WriteThrough);

        let b = Arc::new(b);
        let waiting = {
            let b = b.clone();
            tokio::spawn(async move { b.clear_to_read(volume).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !waiting.is_finished(),
            "b waits while a's queue is not drained"
        );

        a.reconcile().await; // a's renewal says a drain is asked for
        assert_eq!(*seen.lock(), vec![volume], "a is told at once");
        assert_eq!(a.mode(volume), WriteMode::WriteThrough, "a queues no more");
        assert!(a.holds(volume), "but keeps the lease at the same epoch");
        a.reconcile().await;
        tokio::time::sleep(DRAIN_POLL * 2).await;
        assert!(!waiting.is_finished(), "not until a says it drained");

        a.set_drained(volume, true); // a's queue is flushed
        a.reconcile().await;
        tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .expect("b reads once a has drained")
            .unwrap()
            .unwrap();
        assert!(matches!(a.fence(volume, epoch).await, Fence::Held { .. }));
    }

    /// A host reading a volume it has not entered (an API read) asks once
    /// and waits the same way; with no live holder it reads at once.
    #[tokio::test]
    async fn a_read_of_a_volume_not_entered_asks_once() {
        let (_store, a, b) = two_hosts();
        let volume = VolumeId::new();
        b.clear_to_read(volume).await.expect("nobody holds it");

        a.enter(volume);
        a.reconcile().await;
        let b = Arc::new(b);
        let waiting = {
            let b = b.clone();
            tokio::spawn(async move { b.clear_to_read(volume).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        a.reconcile().await; // asked for; a's queue is empty, so drained
        a.reconcile().await;
        tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .expect("answered")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_host_holding_a_lease_renews_every_two_seconds() {
        let (_store, a, _b) = two_hosts();
        let volume = VolumeId::new();
        assert_eq!(a.next_pass(), TTL / 3);
        a.enter(volume);
        a.reconcile().await;
        assert_eq!(a.next_pass(), BUSY_RENEWAL);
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
        assert_eq!(a.mode(volume), WriteMode::WriteBack(epoch));
        a.leave(volume);
        a.reconcile().await;
        assert_eq!(a.held(), 0);
        assert!(
            !store.holds(volume, a.holder(), epoch).await.unwrap(),
            "released"
        );
    }
}

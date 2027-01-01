// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Running usage count per volume
//!
//! The FSAL holds every write to a volume's quota (AEGIS ADR-036). It read
//! the volume's usage from the storage provider before every write, and the
//! SeaweedFS provider reads it by listing the whole volume, so a clone of a
//! repository of n files listed the volume n times over (`storage-faults`
//! (d), 2026-12-12: a 12.7-minute preparation of aegis-examples).
//!
//! The ledger keeps the count instead:
//!
//! - **seeded** by one full reading of the volume's usage, the first time
//!   the volume is written after the FSAL starts (or after it was evicted or
//!   marked unknown);
//! - **kept** by every write, truncate, create, delete and rename the FSAL
//!   makes, from each file's size before and after; a file's size is learned
//!   once, by `stat`, and kept from then on;
//! - **reconciled** by a fresh full reading when the count is older than the
//!   reconcile interval, and at once after a folder was removed with what it
//!   held. A reading that raced no change replaces the count, and a
//!   difference is logged as drift corrected. One that raced changes puts
//!   the count between two bounds, as each change may or may not be in the
//!   reading: at least what was read less every byte taken away since, at
//!   most what was read and every byte added. One during which a folder moved
//!   changes nothing, and the volume is read again soon. Writes the FSAL does
//!   not see (another node's, the filer's own) reach the count here.
//!
//! A change the FSAL makes keeps the count right or leaves it too high for a
//! while: an empty folder removed and a folder renamed change no total, and a
//! full folder's bytes come off with the reading after it. Where a size could
//! not be read, the volume's count is dropped and the next write seeds it
//! again.
//!
//! A reading lists the whole volume, so [`ReadingLimits`] bound them: each
//! volume is read in its own turn, a host reads few at a time, a customer has
//! a share of those, and a reading ends in time. After one that failed, the
//! volume's writes are refused for a while without another.
//!
//! # Architecture
//!
//! - **Layer:** Domain
//! - **Purpose:** The volume usage the FSAL's quota check reads (ADR-036)

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::sync::{OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};
use tracing::{debug, warn};

use crate::domain::storage::{FileType, StorageError, StorageProvider};
use crate::domain::volume::TenantId;

/// How old a volume's count may grow before a full reading reconciles it.
pub const DEFAULT_RECONCILE_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// How long a volume's count is kept with no write to the volume.
pub const DEFAULT_IDLE_EVICTION: Duration = Duration::from_secs(60 * 60);

/// How long a volume that could not be read is not read again: the time the
/// failed reading took, within these two.
const UNREAD_PAUSE: Duration = Duration::from_secs(5);
const LONGEST_UNREAD_PAUSE: Duration = Duration::from_secs(60);

/// How often a volume is read one time after the other while its folders move,
/// and the least pause after that. The pause is longer after a long reading,
/// so that most of the time the volume is not read.
const READINGS_WHILE_FOLDERS_MOVE: usize = 3;
const FOLDERS_MOVE_PAUSE: Duration = Duration::from_secs(30);

/// How many volumes a host reads in full at a time.
#[derive(Debug, Clone, Copy)]
pub struct ReadingLimits {
    pub at_once: usize,
    /// Of `at_once`, the most for one customer's volumes.
    pub per_customer: usize,
    /// When one reading is given up, the wait for its place not counted. It
    /// ends one that hangs, and is far above what the largest volume takes:
    /// one cut off starts from the beginning, so a volume that needed longer
    /// would never be counted.
    pub within: Duration,
}

impl Default for ReadingLimits {
    fn default() -> Self {
        Self {
            at_once: 16,
            per_customer: 2,
            within: Duration::from_secs(60 * 60),
        }
    }
}

/// The running count of one volume.
#[derive(Debug)]
struct VolumeTally {
    /// Bytes the volume holds.
    total: u64,
    /// Sizes of the files the ledger has learned, by full storage path. Each
    /// is part of `total`.
    files: HashMap<String, u64>,
    /// Bumped by every change counted, so a reconcile can tell whether its
    /// reading raced one.
    generation: u64,
    /// Every byte ever added, those of a file that moved included: what a
    /// reading may have missed is part of what was added since it began.
    grown: u64,
    /// Every byte ever taken away, those of a file that moved included: what a
    /// reading may have too much is part of what was taken since it began.
    shrunk: u64,
    /// `grown` when a full folder was last removed, until it is read again.
    count_from: Option<u64>,
    /// Bumped when a folder moves: a reading that raced it may have missed
    /// everything in it, or have it twice.
    folders_moved: u64,
    /// Bumped when a full folder is removed, whose bytes are not known.
    folders_removed: u64,
    /// When to reconcile, if before the interval is over.
    sooner: Option<Instant>,
    /// Which full reading the count is from.
    reading: u64,
    last_reconciled: Instant,
    last_used: Instant,
    reconciling: bool,
    /// Reconcile once more when the one that runs has ended.
    again: bool,
}

/// A volume that could not be read, and until when it is not tried again.
struct Unread {
    until: Instant,
    why: String,
}

/// Held while a volume is seeded, so its first writes do not all seed it and
/// no change is counted against a count not yet in place.
type Turn = tokio::sync::Mutex<Option<Unread>>;

/// What a reading did to the count it was compared with.
enum Compared {
    /// Put in place of it, with this difference (new count minus old).
    Corrected(i128),
    /// Nothing.
    Kept,
    /// Nothing, because a folder moved during the reading, which took so long.
    FolderMoved(Duration),
}

/// The task that reconciles a volume. However it ends, the volume can be
/// reconciled again.
struct Reconciling {
    ledger: Arc<VolumeUsageLedger>,
    path: String,
    ended: bool,
}

impl Drop for Reconciling {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        if let Some(tally) = self.ledger.tallies.lock().get_mut(&self.path) {
            tally.reconciling = false;
            tally.last_reconciled = Instant::now();
        }
    }
}

/// The running usage count of every volume the FSAL writes, by the volume's
/// usage path.
pub struct VolumeUsageLedger {
    tallies: Mutex<HashMap<String, VolumeTally>>,
    turns: Mutex<HashMap<String, Arc<Turn>>>,
    /// The volumes read for a first count, and whether anything moved in them
    /// since the reading began. Locked after `tallies`, never before.
    first_readings: Mutex<HashMap<String, bool>>,
    /// The places for full readings: the host's, and each customer's own.
    places: Arc<Semaphore>,
    customers: Mutex<HashMap<TenantId, Arc<Semaphore>>>,
    limits: ReadingLimits,
    /// Numbers the readings a count is taken from.
    readings: AtomicU64,
    reconcile_interval: Duration,
    idle_eviction: Duration,
}

impl Default for VolumeUsageLedger {
    fn default() -> Self {
        Self::new(DEFAULT_RECONCILE_INTERVAL, DEFAULT_IDLE_EVICTION)
    }
}

impl VolumeUsageLedger {
    /// A ledger that reconciles a count older than `reconcile_interval` and
    /// drops a count unused for `idle_eviction`.
    pub fn new(reconcile_interval: Duration, idle_eviction: Duration) -> Self {
        let limits = ReadingLimits::default();
        Self {
            tallies: Mutex::new(HashMap::new()),
            turns: Mutex::new(HashMap::new()),
            first_readings: Mutex::new(HashMap::new()),
            places: Arc::new(Semaphore::new(limits.at_once)),
            customers: Mutex::new(HashMap::new()),
            limits,
            readings: AtomicU64::new(0),
            reconcile_interval,
            idle_eviction,
        }
    }

    /// The same ledger, reading volumes within `limits`.
    pub fn with_limits(mut self, limits: ReadingLimits) -> Self {
        self.places = Arc::new(Semaphore::new(limits.at_once));
        self.limits = limits;
        self
    }

    /// The bytes the volume of `customer` at `usage_path` holds: the running
    /// count, seeded by one full reading when there is none. A count due for
    /// reconciling is reconciled in the background.
    pub async fn usage(
        self: &Arc<Self>,
        provider: &Arc<dyn StorageProvider>,
        customer: &TenantId,
        usage_path: &str,
    ) -> Result<u64, StorageError> {
        if let Some(total) = self.counted(provider, customer, usage_path) {
            return Ok(total);
        }

        // In a task of its own, which goes on when the caller gives up: the
        // next one finds the count, or waits for the rest of the reading.
        let turn = self.turn(usage_path).lock_owned().await;
        let ledger = Arc::clone(self);
        let (provider, customer) = (Arc::clone(provider), customer.clone());
        let path = usage_path.to_string();
        let seeding =
            tokio::spawn(async move { ledger.seed(turn, &provider, &customer, &path).await });
        seeding.await.unwrap_or_else(|error| {
            let why = format!("the reading of {usage_path} broke off: {error}");
            Err(StorageError::UsageUnreadable(why))
        })
    }

    /// Read the volume in its `unread` turn, unless it was counted, or could
    /// not be read, while the turn was waited for.
    async fn seed(
        self: &Arc<Self>,
        mut unread: OwnedMutexGuard<Option<Unread>>,
        provider: &Arc<dyn StorageProvider>,
        customer: &TenantId,
        usage_path: &str,
    ) -> Result<u64, StorageError> {
        if let Some(total) = self.counted(provider, customer, usage_path) {
            return Ok(total);
        }
        if let Some(last) = unread.as_ref().filter(|last| Instant::now() < last.until) {
            return Err(StorageError::UsageUnreadable(last.why.clone()));
        }
        let place = self.place(customer).await;
        let started = Instant::now();
        self.first_readings
            .lock()
            .insert(usage_path.to_string(), false);
        let walked = self.read(provider, usage_path).await;
        drop(place);
        let now = Instant::now();
        let walked = match walked {
            Ok(walked) => walked,
            Err(error) => {
                self.first_readings.lock().remove(usage_path);
                let why = match &error {
                    StorageError::UsageUnreadable(why) => why.clone(),
                    other => other.to_string(),
                };
                let took = now.duration_since(started);
                let until = now + took.clamp(UNREAD_PAUSE, LONGEST_UNREAD_PAUSE);
                *unread = Some(Unread { until, why });
                return Err(error);
            }
        };
        *unread = None;
        let mut tallies = self.tallies.lock();
        let moved = self.first_readings.lock().remove(usage_path);
        tallies.retain(|_, t| now.duration_since(t.last_used) < self.idle_eviction);
        let mut tally = VolumeTally {
            total: walked,
            files: HashMap::new(),
            generation: 0,
            grown: 0,
            shrunk: 0,
            count_from: None,
            folders_moved: 0,
            folders_removed: 0,
            sooner: None,
            reading: self.next_reading(),
            last_reconciled: now,
            last_used: now,
            reconciling: false,
            again: false,
        };
        if moved == Some(true) {
            // The reading may have missed what moved.
            self.count_again(&mut tally, provider, customer, usage_path);
        }
        tallies.insert(usage_path.to_string(), tally);
        debug!(
            usage_path,
            bytes = walked,
            "seeded the volume's usage count"
        );
        Ok(walked)
    }

    /// The volume's turn. The turns nobody waits for go, except of a volume
    /// that is not to be read again yet.
    fn turn(&self, usage_path: &str) -> Arc<Turn> {
        let now = Instant::now();
        let mut turns = self.turns.lock();
        turns.retain(|_, turn| {
            Arc::strong_count(turn) > 1
                || turn
                    .try_lock()
                    .is_ok_and(|last| last.as_ref().is_some_and(|last| now < last.until))
        });
        turns.entry(usage_path.to_string()).or_default().clone()
    }

    /// A place to read one volume of `customer`, the customer's own first, so
    /// that its other volumes do not wait in front of anybody else's.
    async fn place(&self, customer: &TenantId) -> (OwnedSemaphorePermit, OwnedSemaphorePermit) {
        let own = {
            let mut customers = self.customers.lock();
            customers.retain(|_, places| Arc::strong_count(places) > 1);
            let own = customers
                .entry(customer.clone())
                .or_insert_with(|| Arc::new(Semaphore::new(self.limits.per_customer)));
            own.clone()
        };
        let own = own.acquire_owned().await.expect("never closed");
        let host = self.places.clone().acquire_owned().await;
        (own, host.expect("never closed"))
    }

    /// Read the volume's usage in full, within the time a reading has.
    async fn read(
        &self,
        provider: &Arc<dyn StorageProvider>,
        usage_path: &str,
    ) -> Result<u64, StorageError> {
        let within = self.limits.within;
        match tokio::time::timeout(within, provider.get_usage(usage_path)).await {
            Ok(walked) => walked,
            Err(_) => Err(StorageError::UsageUnreadable(format!(
                "the usage of {usage_path} was not read within {within:?}"
            ))),
        }
    }

    fn next_reading(&self) -> u64 {
        self.readings.fetch_add(1, Ordering::Relaxed)
    }

    /// Which full reading the volume's count is from, for
    /// [`Self::record_rename`].
    pub fn reading(&self, usage_path: &str) -> Option<u64> {
        self.tallies.lock().get(usage_path).map(|t| t.reading)
    }

    /// The running count, if there is one, starting a reconcile when due.
    fn counted(
        self: &Arc<Self>,
        provider: &Arc<dyn StorageProvider>,
        customer: &TenantId,
        usage_path: &str,
    ) -> Option<u64> {
        let mut tallies = self.tallies.lock();
        let tally = tallies.get_mut(usage_path)?;
        let now = Instant::now();
        tally.last_used = now;
        let due = now.duration_since(tally.last_reconciled) >= self.reconcile_interval
            || tally.sooner.is_some_and(|at| now >= at);
        if due && !tally.reconciling {
            self.count_again(tally, provider, customer, usage_path);
        }
        Some(tally.total)
    }

    /// Reconcile the volume's count in the background, after the reconcile
    /// that runs already if one does.
    fn count_again(
        self: &Arc<Self>,
        tally: &mut VolumeTally,
        provider: &Arc<dyn StorageProvider>,
        customer: &TenantId,
        usage_path: &str,
    ) {
        if tally.reconciling {
            tally.again = true;
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        tally.reconciling = true;
        let provider = Arc::clone(provider);
        let customer = customer.clone();
        let ledger = Arc::clone(self);
        let path = usage_path.to_string();
        runtime.spawn(async move {
            // Not before the task runs: a runtime that stops drops it in
            // `spawn`, where the caller holds the lock on the tallies.
            let mut task = Reconciling {
                ledger,
                path,
                ended: false,
            };
            let mut readings = 0;
            loop {
                let ledger = &task.ledger;
                let compared = ledger.compare(&provider, &customer, &task.path).await;
                readings += 1;
                let mut tallies = ledger.tallies.lock();
                let Some(tally) = tallies.get_mut(&task.path) else {
                    task.ended = true;
                    break;
                };
                let mut again = std::mem::take(&mut tally.again);
                if let Compared::FolderMoved(took) = compared {
                    again |= readings < READINGS_WHILE_FOLDERS_MOVE;
                    let pause = took.saturating_mul(3).max(FOLDERS_MOVE_PAUSE);
                    tally.sooner = Some(Instant::now() + pause);
                }
                tally.reconciling = again;
                if !again {
                    task.ended = true;
                    break;
                }
            }
        });
    }

    /// Read the volume's usage in full and put it in place of the count,
    /// logging any drift corrected. When changes raced the reading, the count
    /// is moved between what was read less all that was taken away since, and
    /// what was read and all that was added. Returns the drift corrected (new
    /// count minus old), or `None` when nothing was replaced.
    pub async fn reconcile(
        &self,
        provider: &Arc<dyn StorageProvider>,
        customer: &TenantId,
        usage_path: &str,
    ) -> Option<i128> {
        match self.compare(provider, customer, usage_path).await {
            Compared::Corrected(drift) => Some(drift),
            Compared::Kept | Compared::FolderMoved(_) => None,
        }
    }

    async fn compare(
        &self,
        provider: &Arc<dyn StorageProvider>,
        customer: &TenantId,
        usage_path: &str,
    ) -> Compared {
        let place = self.place(customer).await;
        let (reading, generation, folders_moved, folders_removed, from, shrunk) = {
            let mut tallies = self.tallies.lock();
            let Some(tally) = tallies.get_mut(usage_path) else {
                return Compared::Kept;
            };
            tally.sooner = None;
            (
                tally.reading,
                tally.generation,
                tally.folders_moved,
                tally.folders_removed,
                tally.count_from.take().unwrap_or(tally.grown),
                tally.shrunk,
            )
        };
        let started = Instant::now();
        let walked = self.read(provider, usage_path).await;
        drop(place);

        let mut tallies = self.tallies.lock();
        let Some(tally) = tallies.get_mut(usage_path) else {
            return Compared::Kept;
        };
        if tally.reading != reading {
            // Another reading's count took its place.
            return Compared::Kept;
        }
        tally.last_reconciled = Instant::now();
        let walked = match walked {
            Ok(walked) => walked,
            Err(error) => {
                warn!(usage_path, %error, "the volume's usage could not be read to reconcile its count");
                return Compared::Kept;
            }
        };
        if tally.folders_moved != folders_moved {
            debug!(usage_path, "a folder moved while the volume was read");
            return Compared::FolderMoved(started.elapsed());
        }
        let grown = tally.grown - from;
        let raced = tally.generation != generation || grown > 0;
        let most = walked.saturating_add(grown);
        let least = if tally.folders_removed == folders_removed {
            walked.saturating_sub(tally.shrunk - shrunk)
        } else {
            // How much of what was read went with the folder is not known.
            0
        };
        if raced && (least..=most).contains(&tally.total) {
            // Tried again a full interval from now, not on the next change:
            // under steady writes every reading races one, and reading again
            // at once walked the whole volume end to end for as long as the
            // writes lasted.
            debug!(
                usage_path,
                "a change raced the reconcile reading; it is tried again after the interval"
            );
            return Compared::Kept;
        }
        let total = tally.total.clamp(least, most);
        let drift = total as i128 - tally.total as i128;
        if drift != 0 {
            warn!(
                usage_path,
                counted = tally.total,
                read = walked,
                drift,
                "corrected drift in the volume's usage count"
            );
        }
        tally.total = total;
        tally.files.clear();
        tally.reading = self.next_reading();
        Compared::Corrected(drift)
    }

    /// Have a volume that is read for its first count read again after it:
    /// what changed now may be missing from the reading.
    fn changed_unseen(&self, usage_path: &str) {
        if let Some(moved) = self.first_readings.lock().get_mut(usage_path) {
            *moved = true;
        }
    }

    /// The size the file at `file_path` holds now, for counting a change to
    /// it: the size the ledger keeps, else read by `stat` and kept (a missing
    /// file holds 0). `None` when the volume has no count, `file_path` is a
    /// directory, or its size cannot be read, in which case the count is
    /// dropped.
    pub async fn size_before(
        &self,
        provider: &Arc<dyn StorageProvider>,
        usage_path: &str,
        file_path: &str,
    ) -> Option<u64> {
        {
            let tallies = self.tallies.lock();
            let tally = tallies.get(usage_path)?;
            if let Some(size) = tally.files.get(file_path) {
                return Some(*size);
            }
        }
        match provider.stat(file_path).await {
            Ok(attrs) if attrs.file_type == FileType::Directory => None,
            Ok(attrs) => Some(self.keep_size(usage_path, file_path, attrs.size)),
            Err(StorageError::FileNotFound(_) | StorageError::NotFound(_)) => Some(0),
            Err(error) => {
                warn!(usage_path, file_path, %error, "a file's size could not be read; the volume's usage count is read again");
                self.forget(usage_path);
                None
            }
        }
    }

    /// Keep `size` as what the file at `file_path` holds before a change to
    /// it, unless its size is kept already. Returns the size kept.
    pub fn keep_size(&self, usage_path: &str, file_path: &str, size: u64) -> u64 {
        let mut tallies = self.tallies.lock();
        match tallies.get_mut(usage_path) {
            Some(tally) if size > 0 => {
                let kept = tally.files.entry(file_path.to_string());
                *kept.or_insert(size)
            }
            _ => size,
        }
    }

    /// Count a write of `[offset, end)` into a file of `before` bytes.
    pub fn record_write(&self, usage_path: &str, file_path: &str, before: Option<u64>, end: u64) {
        self.change(usage_path, file_path, before, |old| old.max(end));
    }

    /// Count a file set to `size` bytes (a truncate, a create).
    pub fn record_size(&self, usage_path: &str, file_path: &str, before: Option<u64>, size: u64) {
        self.change(usage_path, file_path, before, |_| size);
    }

    /// Count a file removed, whose size was kept before. When it is kept no
    /// more, the volume was read since, and may have been without the file.
    pub fn record_removed(&self, usage_path: &str, file_path: &str) {
        let mut tallies = self.tallies.lock();
        let Some(tally) = tallies.get_mut(usage_path) else {
            return;
        };
        let old = tally.files.remove(file_path).unwrap_or(0);
        tally.total = tally.total.saturating_sub(old);
        tally.shrunk = tally.shrunk.saturating_add(old);
        tally.generation += 1;
    }

    /// Count a folder removed with what it held, all of it in storage: its
    /// bytes are not known, so the count stays until the volume is read again,
    /// which begins at once.
    pub fn record_folder_removed(
        self: &Arc<Self>,
        provider: &Arc<dyn StorageProvider>,
        customer: &TenantId,
        usage_path: &str,
        folder: &str,
    ) {
        let mut tallies = self.tallies.lock();
        let Some(tally) = tallies.get_mut(usage_path) else {
            return;
        };
        tally.files.retain(|path, _| !is_within(path, folder));
        tally.generation += 1;
        tally.folders_removed += 1;
        tally.count_from = Some(tally.grown);
        self.count_again(tally, provider, customer, usage_path);
    }

    /// Count `from` moved over `to`, each with its size before (0 when there
    /// was none, `None` for a folder), and the reading the count was from
    /// before the move ([`Self::reading`]). A folder that moves changes no
    /// total.
    pub fn record_rename(
        &self,
        usage_path: &str,
        (from, from_size): (&str, Option<u64>),
        (to, to_size): (&str, Option<u64>),
        reading: Option<u64>,
    ) {
        let mut tallies = self.tallies.lock();
        let Some(tally) = tallies.get_mut(usage_path) else {
            self.changed_unseen(usage_path);
            return;
        };
        tally.generation += 1;
        let (Some(from_size), Some(_)) = (from_size, to_size) else {
            if Some(tally.reading) != reading {
                // Read during the move, perhaps without the folder.
                tallies.remove(usage_path);
                return;
            }
            let moved = |path: &str| is_within(path, from) || is_within(path, to);
            tally.files.retain(|path, _| !moved(path));
            tally.folders_moved += 1;
            return;
        };
        let replaced = tally.files.remove(to).unwrap_or(0);
        tally.total = tally.total.saturating_sub(replaced);
        let moved = tally.files.remove(from).unwrap_or_else(|| {
            // Read since, perhaps without the file.
            tally.total = tally.total.saturating_add(from_size);
            from_size
        });
        tally.files.insert(to.to_string(), moved);
        tally.grown = tally.grown.saturating_add(moved);
        tally.shrunk = tally.shrunk.saturating_add(moved.saturating_add(replaced));
    }

    /// Drop the volume's count; the next write seeds it again.
    pub fn forget(&self, usage_path: &str) {
        self.tallies.lock().remove(usage_path);
    }

    fn change(
        &self,
        usage_path: &str,
        file_path: &str,
        before: Option<u64>,
        after: impl FnOnce(u64) -> u64,
    ) {
        let Some(before) = before else {
            if after(0) > 0 {
                // How many of its bytes are new is not known.
                self.forget(usage_path);
                self.changed_unseen(usage_path);
            }
            return;
        };
        let mut tallies = self.tallies.lock();
        let Some(tally) = tallies.get_mut(usage_path) else {
            if after(before) > before {
                self.changed_unseen(usage_path);
            }
            return;
        };
        let kept = tally.files.get(file_path).copied();
        let was = kept.unwrap_or(before);
        let new = after(was);
        // A size kept no more: the volume was read since, perhaps with the
        // change in it, so only bytes added count.
        let old = if kept.is_some() { was } else { was.min(new) };
        tally.files.insert(file_path.to_string(), new);
        tally.total = tally.total.saturating_sub(old).saturating_add(new);
        tally.grown = tally.grown.saturating_add(new.saturating_sub(old));
        tally.shrunk = tally.shrunk.saturating_add(was.saturating_sub(new));
        tally.generation += 1;
    }
}

/// Whether `path` is `folder` or under it.
fn is_within(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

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
//!   reconcile interval. A reading that raced a change to the volume is not
//!   used (the change may or may not be in it); one that did not replaces the
//!   count, and a difference is logged as drift corrected. Writes the FSAL
//!   does not see (another node's, the filer's own) reach the count here.
//!
//! Where a change cannot be counted exactly (a directory deleted or renamed
//! whole, a size that could not be read), the volume's count is dropped and
//! the next write seeds it again.
//!
//! # Architecture
//!
//! - **Layer:** Domain
//! - **Purpose:** The volume usage the FSAL's quota check reads (ADR-036)

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tracing::{debug, warn};

use crate::domain::storage::{FileType, StorageError, StorageProvider};

/// How old a volume's count may grow before a full reading reconciles it.
pub const DEFAULT_RECONCILE_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// How long a volume's count is kept with no write to the volume.
pub const DEFAULT_IDLE_EVICTION: Duration = Duration::from_secs(60 * 60);

/// The running count of one volume.
#[derive(Debug)]
struct VolumeTally {
    /// Bytes the volume holds.
    total: u64,
    /// Sizes of the files the ledger has learned, by full storage path.
    files: HashMap<String, u64>,
    /// Bumped by every change counted, so a reconcile can tell whether its
    /// reading raced one.
    generation: u64,
    last_reconciled: Instant,
    last_used: Instant,
    reconciling: bool,
}

/// The running usage count of every volume the FSAL writes, by the volume's
/// usage path.
pub struct VolumeUsageLedger {
    tallies: Mutex<HashMap<String, VolumeTally>>,
    /// Held while a volume is seeded, so two first writes do not both seed it
    /// and no change is counted against a count not yet in place.
    seeding: tokio::sync::Mutex<()>,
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
        Self {
            tallies: Mutex::new(HashMap::new()),
            seeding: tokio::sync::Mutex::new(()),
            reconcile_interval,
            idle_eviction,
        }
    }

    /// The bytes the volume at `usage_path` holds: the running count, seeded
    /// by one full reading when there is none. A count due for reconciling
    /// is reconciled in the background.
    pub async fn usage(
        self: &Arc<Self>,
        provider: &Arc<dyn StorageProvider>,
        usage_path: &str,
    ) -> Result<u64, StorageError> {
        if let Some(total) = self.counted(provider, usage_path) {
            return Ok(total);
        }

        let _seeding = self.seeding.lock().await;
        if let Some(total) = self.counted(provider, usage_path) {
            return Ok(total);
        }
        let walked = provider.get_usage(usage_path).await?;
        let now = Instant::now();
        let mut tallies = self.tallies.lock();
        tallies.retain(|_, t| now.duration_since(t.last_used) < self.idle_eviction);
        tallies.insert(
            usage_path.to_string(),
            VolumeTally {
                total: walked,
                files: HashMap::new(),
                generation: 0,
                last_reconciled: now,
                last_used: now,
                reconciling: false,
            },
        );
        debug!(
            usage_path,
            bytes = walked,
            "seeded the volume's usage count"
        );
        Ok(walked)
    }

    /// The running count, if there is one, starting a reconcile when due.
    fn counted(
        self: &Arc<Self>,
        provider: &Arc<dyn StorageProvider>,
        usage_path: &str,
    ) -> Option<u64> {
        let mut tallies = self.tallies.lock();
        let tally = tallies.get_mut(usage_path)?;
        let now = Instant::now();
        tally.last_used = now;
        if !tally.reconciling
            && now.duration_since(tally.last_reconciled) >= self.reconcile_interval
        {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                tally.reconciling = true;
                let ledger = Arc::clone(self);
                let provider = Arc::clone(provider);
                let path = usage_path.to_string();
                runtime.spawn(async move {
                    ledger.reconcile(&provider, &path).await;
                });
            }
        }
        Some(tally.total)
    }

    /// Read the volume's usage in full and, when no change raced the
    /// reading, put it in place of the count, logging any drift corrected.
    /// Returns the drift corrected (reading minus count), or `None` when
    /// nothing was replaced.
    pub async fn reconcile(
        &self,
        provider: &Arc<dyn StorageProvider>,
        usage_path: &str,
    ) -> Option<i128> {
        let generation = self.tallies.lock().get(usage_path)?.generation;
        let walked = provider.get_usage(usage_path).await;

        let mut tallies = self.tallies.lock();
        let tally = tallies.get_mut(usage_path)?;
        tally.reconciling = false;
        let walked = match walked {
            Ok(walked) => walked,
            Err(error) => {
                warn!(usage_path, %error, "the volume's usage could not be read to reconcile its count");
                tally.last_reconciled = Instant::now();
                return None;
            }
        };
        if tally.generation != generation {
            // Tried again a full interval from now, not on the next change:
            // under steady writes every reading races one, and reading again
            // at once walked the whole volume end to end for as long as the
            // writes lasted.
            tally.last_reconciled = Instant::now();
            debug!(
                usage_path,
                "a change raced the reconcile reading; it is tried again after the interval"
            );
            return None;
        }
        let drift = walked as i128 - tally.total as i128;
        if drift != 0 {
            warn!(
                usage_path,
                counted = tally.total,
                read = walked,
                drift,
                "corrected drift in the volume's usage count"
            );
        }
        tally.total = walked;
        tally.files.clear();
        tally.last_reconciled = Instant::now();
        Some(drift)
    }

    /// The size the file at `file_path` holds now, for counting a change to
    /// it: the size the ledger keeps, else read by `stat` (a missing file
    /// holds 0). `None` when the volume has no count, or the size cannot be
    /// counted (a directory, an unreadable size), in which case the count is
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
            Ok(attrs) if attrs.file_type == FileType::Directory => {
                self.forget(usage_path);
                None
            }
            Ok(attrs) => Some(attrs.size),
            Err(StorageError::FileNotFound(_)) => Some(0),
            Err(error) => {
                warn!(usage_path, file_path, %error, "a file's size could not be read; the volume's usage count is read again");
                self.forget(usage_path);
                None
            }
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

    /// Count a file removed.
    pub fn record_removed(&self, usage_path: &str, file_path: &str, before: Option<u64>) {
        let (Some(before), mut tallies) = (before, self.tallies.lock()) else {
            return;
        };
        let Some(tally) = tallies.get_mut(usage_path) else {
            return;
        };
        let old = tally.files.remove(file_path).unwrap_or(before);
        tally.total = tally.total.saturating_sub(old);
        tally.generation += 1;
    }

    /// Count a file of `from_size` bytes moved over a file of `to_size`
    /// bytes (0 when there was none).
    pub fn record_rename(
        &self,
        usage_path: &str,
        from: &str,
        from_size: Option<u64>,
        to: &str,
        to_size: Option<u64>,
    ) {
        let (Some(from_size), Some(to_size)) = (from_size, to_size) else {
            self.forget(usage_path);
            return;
        };
        let mut tallies = self.tallies.lock();
        let Some(tally) = tallies.get_mut(usage_path) else {
            return;
        };
        let moved = tally.files.remove(from).unwrap_or(from_size);
        let replaced = tally.files.remove(to).unwrap_or(to_size);
        tally.total = tally.total.saturating_sub(replaced);
        tally.files.insert(to.to_string(), moved);
        tally.generation += 1;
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
            return;
        };
        let mut tallies = self.tallies.lock();
        let Some(tally) = tallies.get_mut(usage_path) else {
            return;
        };
        let old = *tally.files.entry(file_path.to_string()).or_insert(before);
        let new = after(old);
        tally.files.insert(file_path.to_string(), new);
        tally.total = tally.total.saturating_sub(old).saturating_add(new);
        tally.generation += 1;
    }
}

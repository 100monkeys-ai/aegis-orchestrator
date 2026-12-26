// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Room for the paths that mounts know
//!
//! A mount gives each file and directory in use a number and keeps its path
//! by it: the FUSE daemon for each of its mounts, the NFS server for each
//! volume. The room those paths take has a limit for one mount and one for all
//! mounts of the process. A mount past either gets an error, and the others go
//! on: a part of its room is sure for every mount, whatever the others hold.
//!
//! - **Layer:** Infrastructure Layer

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const MIB: usize = 1024 * 1024;

/// What an entry takes beside its path: the handle, the numbers and the maps'
/// own share, rounded up.
const ENTRY_BYTES: usize = 256;

/// The room that the entry of `path` takes, in bytes.
pub(crate) fn weight(path: &str) -> usize {
    ENTRY_BYTES + path.len()
}

/// How much room there is, in bytes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// The most that one mount takes.
    pub(crate) one: usize,
    /// The part of it that every mount has, whatever the others hold.
    pub(crate) sure: usize,
    /// The most that all mounts take together beyond their sure parts.
    pub(crate) shared: usize,
}

impl Default for Limits {
    /// With paths of 100 bytes, about 750,000 files in use in one mount, 47,000
    /// of them sure, and 3 million in all mounts beyond the sure ones.
    fn default() -> Self {
        Self {
            one: 256 * MIB,
            sure: 16 * MIB,
            shared: 1024 * MIB,
        }
    }
}

/// A mount has no room for another path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("this mount has too many files in use at once")]
pub(crate) struct NoRoom;

/// The room that the mounts of one process share.
#[derive(Debug)]
pub(crate) struct SharedRoom {
    limits: Limits,
    used: AtomicUsize,
}

impl SharedRoom {
    pub(crate) fn new(limits: Limits) -> Arc<Self> {
        Arc::new(Self {
            limits,
            used: AtomicUsize::new(0),
        })
    }

    fn take(&self, bytes: usize) -> Result<(), NoRoom> {
        if bytes == 0 {
            return Ok(());
        }
        self.used
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes)
                    .filter(|used| *used <= self.limits.shared)
            })
            .map(|_| ())
            .map_err(|_| NoRoom)
    }
}

/// The room one mount holds, given back when it ends.
#[derive(Debug)]
pub(crate) struct Room {
    shared: Arc<SharedRoom>,
    held: usize,
}

impl Room {
    pub(crate) fn new(shared: Arc<SharedRoom>) -> Self {
        Self { shared, held: 0 }
    }

    /// How much of `held` is beyond the sure part.
    fn beyond_sure(&self, held: usize) -> usize {
        held.saturating_sub(self.shared.limits.sure)
    }

    pub(crate) fn grow(&mut self, bytes: usize) -> Result<(), NoRoom> {
        let held = self.held.saturating_add(bytes);
        if held > self.shared.limits.one {
            return Err(NoRoom);
        }
        self.shared
            .take(self.beyond_sure(held) - self.beyond_sure(self.held))?;
        self.held = held;
        Ok(())
    }

    /// Grow past a limit too, for what has already happened in storage.
    pub(crate) fn grow_anyway(&mut self, bytes: usize) {
        let held = self.held.saturating_add(bytes);
        let more = self.beyond_sure(held) - self.beyond_sure(self.held);
        self.shared.used.fetch_add(more, Ordering::Relaxed);
        self.held = held;
    }

    pub(crate) fn shrink(&mut self, bytes: usize) {
        let held = self.held.saturating_sub(bytes);
        let less = self.beyond_sure(self.held) - self.beyond_sure(held);
        self.shared.used.fetch_sub(less, Ordering::Relaxed);
        self.held = held;
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        self.shrink(self.held);
    }
}

#[cfg(test)]
#[path = "path_room_tests.rs"]
mod tests;

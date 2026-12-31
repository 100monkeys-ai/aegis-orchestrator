// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The listings a FUSE mount keeps for its open directories
//!
//! The kernel reads a directory in pieces: each READDIR names the place where
//! the one before it stopped. A mount lists the directory once, when a reader
//! starts at its beginning, keeps that list for the open directory and answers
//! every piece from it until the directory is closed. A place so names the
//! same entry throughout one pass, whatever is made or removed meanwhile, as
//! POSIX asks of `readdir`: a program that removes each piece's files before
//! it asks for the next piece is still named every file. A reader that starts
//! again from the beginning (`rewinddir`) is given a new list.
//!
//! What the kept lists take has a limit for one mount and one for all mounts
//! of the process ([`LISTING_LIMITS`]). A mount past either gets an error,
//! and the others go on.
//!
//! - **Layer:** Infrastructure Layer

use crate::infrastructure::path_room::{Limits, NoRoom, Room, SharedRoom};
use fuser::FileType as FuseFileType;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;

const MIB: usize = 1024 * 1024;

/// One listed entry: the inode named for it, its kind and its name.
pub(crate) type Listed = (u64, FuseFileType, String);

/// What a listed entry takes beside its name: the entry itself and the
/// name's own allocation, rounded up.
const ENTRY_BYTES: usize = 64;

/// The room for kept listings, in bytes.
///
/// - `one`, 32 MiB: storage lists no directory of more than 100,000 entries,
///   and a name made through a mount has at most 255 bytes, so the longest
///   listing weighs just under 32 MB. Every directory that can be listed can
///   so be read through a mount; of directories with 100,000 names of 20
///   letters, a mount reads about four at once.
/// - `sure`, 2 MiB: about 25,000 names of 20 letters that every mount can
///   keep, whatever the others hold.
/// - `shared`, 256 MiB: what all mounts keep together beyond their sure
///   parts, which is eight mounts at their own limit at once. It is a quarter
///   of what the paths in use may take ([`Limits::default`]), on servers
///   whose smallest have about 7 GB.
pub(crate) const LISTING_LIMITS: Limits = Limits {
    one: 32 * MIB,
    sure: 2 * MIB,
    shared: 256 * MIB,
};

/// The room that keeping `entries` takes, in bytes.
pub(crate) fn weight(entries: &[Listed]) -> usize {
    entries
        .iter()
        .map(|(_, _, name)| ENTRY_BYTES + name.len())
        .sum()
}

/// The list each open directory of one mount is read from, by the handle its
/// OPENDIR answered.
pub(crate) struct DirListings {
    open: Mutex<Open>,
}

struct Open {
    /// The next handle. Starts at 1: files are opened with the handle 0.
    next_handle: u64,
    kept: HashMap<u64, Arc<[Listed]>>,
    room: Room,
}

impl DirListings {
    /// No open directories, with room for their lists taken from `shared`.
    pub(crate) fn within(shared: Arc<SharedRoom>) -> Self {
        Self {
            open: Mutex::new(Open {
                next_handle: 1,
                kept: HashMap::new(),
                room: Room::new(shared),
            }),
        }
    }

    /// No open directories, with room of their own.
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::within(SharedRoom::new(LISTING_LIMITS))
    }

    /// A handle for a directory that is opened. Nothing is kept for it until
    /// it is read: many directories are opened and never listed.
    pub(crate) fn open(&self) -> u64 {
        let open = &mut *self.open.lock();
        let handle = open.next_handle;
        open.next_handle += 1;
        handle
    }

    /// The list kept for `handle`, if it has been read.
    pub(crate) fn kept(&self, handle: u64) -> Option<Arc<[Listed]>> {
        self.open.lock().kept.get(&handle).cloned()
    }

    /// Keep `entries` as the list of `handle`, in place of the one it had.
    /// A mount with no room for it keeps none for this handle.
    pub(crate) fn keep(&self, handle: u64, entries: Vec<Listed>) -> Result<Arc<[Listed]>, NoRoom> {
        let open = &mut *self.open.lock();
        if let Some(before) = open.kept.remove(&handle) {
            open.room.shrink(weight(&before));
        }
        open.room.grow(weight(&entries))?;
        let entries: Arc<[Listed]> = entries.into();
        open.kept.insert(handle, entries.clone());
        Ok(entries)
    }

    /// The directory of `handle` is closed: its list goes.
    pub(crate) fn close(&self, handle: u64) {
        let open = &mut *self.open.lock();
        if let Some(kept) = open.kept.remove(&handle) {
            open.room.shrink(weight(&kept));
        }
    }
}

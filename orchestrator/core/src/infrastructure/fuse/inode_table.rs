// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Inode Table — bidirectional mapping between FUSE inodes and AegisFileHandles
//!
//! FUSE uses 64-bit inode numbers to identify files and directories. This table
//! provides a thread-safe bidirectional mapping between inode numbers and the
//! FSAL's `AegisFileHandle` + canonical path pairs.
//!
//! It holds the inodes the kernel holds: each reply that hands the kernel an
//! inode counts one lookup, and the inode goes when the kernel has given all
//! of them back, or when its file is removed. A limit bounds what it takes
//! (`path_room`).
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure Layer
//! - **Purpose:** Inode ↔ AegisFileHandle mapping for FUSE transport

use crate::domain::fsal::AegisFileHandle;
use crate::infrastructure::path_room::{weight, NoRoom, Room, SharedRoom};
use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::Arc;
use tracing::debug;

/// Root inode number (FUSE convention: inode 1 is the root directory).
pub const ROOT_INODE: u64 = 1;

/// Thread-safe bidirectional mapping between FUSE inodes (u64) and AegisFileHandles.
///
/// Mirrors the `FileHandleTable` pattern used by the NFS server, adapted for
/// FUSE's inode-based addressing.
pub struct InodeTable {
    known: RwLock<Known>,
}

struct Known {
    /// The next inode number. Starts at 2 because inode 1 is reserved for root.
    next_inode: u64,
    by_inode: HashMap<u64, Entry>,
    /// path_hash → inode (for consistent lookup by handle identity)
    by_path: HashMap<u64, u64>,
    room: Room,
}

struct Entry {
    handle: AegisFileHandle,
    path: String,
    /// How often the kernel was handed this inode and has not given it back.
    lookups: u64,
}

impl InodeTable {
    /// An empty inode table whose paths take their room from `shared`.
    pub(crate) fn within(shared: Arc<SharedRoom>) -> Self {
        Self {
            known: RwLock::new(Known {
                next_inode: 2,
                by_inode: HashMap::new(),
                by_path: HashMap::new(),
                room: Room::new(shared),
            }),
        }
    }

    /// An empty inode table with room of its own.
    #[cfg(test)]
    pub fn new() -> Self {
        Self::within(SharedRoom::new(Default::default()))
    }

    /// The inode for the given handle and path, handed to the kernel once
    /// more: a new one, or the one this handle (identified by `path_hash`)
    /// already has.
    pub(crate) fn allocate(&self, handle: AegisFileHandle, path: String) -> Result<u64, NoRoom> {
        let known = &mut *self.known.write();
        if let Some(&inode) = known.by_path.get(&handle.path_hash) {
            if let Some(entry) = known.by_inode.get_mut(&inode) {
                entry.lookups += 1;
                return Ok(inode);
            }
        }
        known.room.grow(weight(&path))?;

        let inode = known.next_inode;
        known.next_inode += 1;
        debug!(inode = inode, path = %path, "Allocated FUSE inode");
        known.by_path.insert(handle.path_hash, inode);
        known.by_inode.insert(
            inode,
            Entry {
                handle,
                path,
                lookups: 1,
            },
        );
        Ok(inode)
    }

    /// The kernel gives `lookups` of `inode` back. Answers whether the inode
    /// is gone: these were all of them, or its file was removed before.
    pub fn give_back(&self, inode: u64, lookups: u64) -> bool {
        let known = &mut *self.known.write();
        let Some(entry) = known.by_inode.get_mut(&inode) else {
            return true;
        };
        entry.lookups = entry.lookups.saturating_sub(lookups);
        if entry.lookups > 0 {
            return false;
        }
        if let Some(entry) = known.by_inode.remove(&inode) {
            known.by_path.remove(&entry.handle.path_hash);
            known.room.shrink(weight(&entry.path));
            debug!(inode = inode, path = %entry.path, "The kernel let go of a FUSE inode");
        }
        true
    }

    /// Look up the AegisFileHandle and canonical path for an inode.
    pub fn lookup(&self, inode: u64) -> Option<(AegisFileHandle, String)> {
        let known = self.known.read();
        let entry = known.by_inode.get(&inode)?;
        Some((entry.handle.clone(), entry.path.clone()))
    }

    /// Take the room that moving `from` to `to` needs, before the file system
    /// moves it: the paths under a directory grow with its name. Answers how
    /// much was taken, to be returned with [`Self::return_room`].
    pub(crate) fn room_to_rename(&self, from: &str, to: &str) -> Result<usize, NoRoom> {
        let longer = to.len().saturating_sub(from.len());
        if longer == 0 {
            return Ok(0);
        }
        let known = &mut *self.known.write();
        let moved = known
            .by_inode
            .values()
            .filter(|entry| moved_path(&entry.path, from, to).is_some())
            .count();
        let room = moved.saturating_mul(longer);
        known.room.grow(room)?;
        Ok(room)
    }

    /// Return what [`Self::room_to_rename`] took: [`Self::rename`] counts the
    /// new paths themselves.
    pub fn return_room(&self, room: usize) {
        self.known.write().room.shrink(room);
    }

    /// Re-key the inodes of `from`, and of every path under it, to the same
    /// place under `to`, after the file system has moved `from` there.
    ///
    /// The kernel keeps a moved entry's inode under its new name, so the
    /// inode must name the new path from then on: git writes `config.lock`
    /// and renames it over `config`, then reads `config` through the inode
    /// `config.lock` was created with. An inode `to` held before is
    /// forgotten, as the file the move replaced. `handle_for` gives the
    /// handle a path is allocated with.
    pub fn rename(&self, from: &str, to: &str, handle_for: impl Fn(&str) -> AegisFileHandle) {
        self.forget(to);

        let known = &mut *self.known.write();
        for (inode, entry) in known.by_inode.iter_mut() {
            let Some(moved) = moved_path(&entry.path, from, to) else {
                continue;
            };
            known.by_path.remove(&entry.handle.path_hash);
            entry.handle = handle_for(&moved);
            known.by_path.insert(entry.handle.path_hash, *inode);
            debug!(inode = *inode, from = %entry.path, to = %moved, "Re-keyed FUSE inode");
            known.room.shrink(weight(&entry.path));
            known.room.grow_anyway(weight(&moved));
            entry.path = moved;
        }
    }

    /// Forget the inodes of `path` and of every path under it, after the file
    /// system has removed it: a file made there again is a new file, with an
    /// inode of its own.
    pub fn forget(&self, path: &str) {
        let known = &mut *self.known.write();
        let (by_path, room) = (&mut known.by_path, &mut known.room);
        known.by_inode.retain(|inode, entry| {
            if moved_path(&entry.path, path, path).is_none() {
                return true;
            }
            by_path.remove(&entry.handle.path_hash);
            room.shrink(weight(&entry.path));
            debug!(inode = *inode, path = %entry.path, "Forgot FUSE inode");
            false
        });
    }

    /// Reverse lookup: find the inode for a given path hash, if previously registered.
    pub fn find_by_path_hash(&self, path_hash: u64) -> Option<u64> {
        self.known.read().by_path.get(&path_hash).copied()
    }

    /// How many inodes the kernel holds.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.known.read().by_inode.len()
    }
}

/// Where `path` is once `from` is moved to `to`: `to` for `from` itself, the
/// same place under `to` for a path under `from`, and `None` for any other.
fn moved_path(path: &str, from: &str, to: &str) -> Option<String> {
    if path == from {
        return Some(to.to_string());
    }
    let rest = path.strip_prefix(from.trim_end_matches('/'))?;
    rest.starts_with('/')
        .then(|| format!("{}{rest}", to.trim_end_matches('/')))
}

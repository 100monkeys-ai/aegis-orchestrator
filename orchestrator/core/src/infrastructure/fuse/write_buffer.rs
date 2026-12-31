// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Per-file write buffering for a FUSE mount
//!
//! The kernel hands a FUSE mount a file's bytes in writes of a few KiB to
//! 128 KiB, and each write the mount passes on is a round trip to the
//! orchestrator and the storage behind it (`storage-faults`, 2026-12-12: a
//! checkout wrote a 12.4 MB file in 759 writes of 16 KiB at 0.3–0.47 s each).
//! A mount gathers each file's contiguous writes here and passes them on
//! as one write when:
//!
//! - the file is flushed: on `fsync`, and on every close (`flush`, `release`);
//! - its gathered bytes reach [`WRITE_BUFFER_FLUSH_AT`];
//! - a write does not continue them (it is at another offset): the
//!   gathered bytes are passed on first, so every write lands in order;
//! - anything else reads or sets the file through the mount (a read, a
//!   truncate), or renames entries;
//! - the mount is unmounted.
//!
//! What `fsync` and `close` promise is unchanged: when either answers, every
//! byte written before it is in storage, or the call answers the error. A
//! process that dies before closing a file loses only that file's bytes not
//! yet passed on, as it would with a kernel's page cache.
//!
//! - **Layer:** Infrastructure Layer

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// How many gathered bytes of one file are passed on at once, without
/// waiting for the file to be flushed: 2 MiB. A write passed on is at most
/// this plus one kernel write (128 KiB), inside the 4 MiB a gRPC message to
/// the orchestrator may carry.
pub const WRITE_BUFFER_FLUSH_AT: usize = 2 * 1024 * 1024;

/// One file's gathered bytes: `data` belongs at `offset`.
#[derive(Debug, Default)]
struct Pending {
    offset: u64,
    data: Vec<u8>,
    /// The file's last `fsync` failed, and no close has answered so yet.
    fsync_failed: bool,
}

impl Pending {
    fn end(&self) -> u64 {
        self.offset + self.data.len() as u64
    }
}

/// Every file's gathered bytes, by inode. Each file has a lock of its own,
/// held while its bytes are passed on, so two writes of one file never
/// land out of order.
#[derive(Debug)]
pub(crate) struct WriteBuffers {
    files: Mutex<HashMap<u64, Arc<Mutex<Pending>>>>,
    flush_at: usize,
}

impl WriteBuffers {
    pub(crate) fn new(flush_at: usize) -> Self {
        Self {
            files: Mutex::new(HashMap::new()),
            flush_at,
        }
    }

    fn file(&self, ino: u64) -> Arc<Mutex<Pending>> {
        self.files
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(ino)
            .or_default()
            .clone()
    }

    fn existing(&self, ino: u64) -> Option<Arc<Mutex<Pending>>> {
        self.files
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&ino)
            .cloned()
    }

    /// Pass on `pending`'s bytes with `pass_on`, and empty it, whether
    /// `pass_on` succeeded or not: bytes refused once are not offered again,
    /// and the refusal is answered to whoever flushed.
    fn pass_on<E>(
        pending: &mut Pending,
        pass_on: &mut impl FnMut(u64, &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        if pending.data.is_empty() {
            return Ok(());
        }
        let data = std::mem::take(&mut pending.data);
        pass_on(pending.offset, &data)
    }

    /// Gather `data`, written at `offset` into the file `ino`. Bytes it does
    /// not continue are passed on first; gathered bytes reaching the
    /// threshold are passed on. Answers the error of a passing on.
    pub(crate) fn write<E>(
        &self,
        ino: u64,
        offset: u64,
        data: &[u8],
        mut pass_on: impl FnMut(u64, &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let file = self.file(ino);
        let mut pending = file.lock().unwrap_or_else(|p| p.into_inner());
        if !pending.data.is_empty() && offset != pending.end() {
            Self::pass_on(&mut pending, &mut pass_on)?;
        }
        if pending.data.is_empty() {
            pending.offset = offset;
        }
        pending.data.extend_from_slice(data);
        if pending.data.len() >= self.flush_at {
            Self::pass_on(&mut pending, &mut pass_on)?;
        }
        Ok(())
    }

    /// Pass on the file `ino`'s gathered bytes.
    pub(crate) fn flush<E>(
        &self,
        ino: u64,
        mut pass_on: impl FnMut(u64, &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let Some(file) = self.existing(ino) else {
            return Ok(());
        };
        let mut pending = file.lock().unwrap_or_else(|p| p.into_inner());
        Self::pass_on(&mut pending, &mut pass_on)
    }

    /// Pass on every file's gathered bytes, each with `pass_on(ino, offset,
    /// bytes)`. Answers the first error, after trying every file.
    pub(crate) fn flush_all<E>(
        &self,
        mut pass_on: impl FnMut(u64, u64, &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let files: Vec<(u64, Arc<Mutex<Pending>>)> = self
            .files
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(ino, file)| (*ino, file.clone()))
            .collect();
        let mut first_error = None;
        for (ino, file) in files {
            let mut pending = file.lock().unwrap_or_else(|p| p.into_inner());
            if let Err(e) = Self::pass_on(&mut pending, &mut |offset, data: &[u8]| {
                pass_on(ino, offset, data)
            }) {
                first_error.get_or_insert(e);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// An `fsync` of the file `ino` has ended: whether it failed is kept for
    /// the file's next close.
    pub(crate) fn fsynced(&self, ino: u64, failed: bool) {
        let file = if failed {
            Some(self.file(ino))
        } else {
            self.existing(ino)
        };
        if let Some(file) = file {
            file.lock().unwrap_or_else(|p| p.into_inner()).fsync_failed = failed;
        }
    }

    /// Whether the file `ino`'s last `fsync` failed. It is answered once.
    pub(crate) fn take_fsync_failed(&self, ino: u64) -> bool {
        self.existing(ino).is_some_and(|file| {
            let mut pending = file.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut pending.fsync_failed)
        })
    }

    /// Drop the file `ino`'s gathered bytes: the file is gone.
    pub(crate) fn discard(&self, ino: u64) {
        self.files
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&ino);
    }

    /// Where the file `ino`'s gathered bytes end, when it has any: the
    /// file's length is at least this.
    pub(crate) fn pending_end(&self, ino: u64) -> Option<u64> {
        let file = self.existing(ino)?;
        let pending = file.lock().unwrap_or_else(|p| p.into_inner());
        (!pending.data.is_empty()).then(|| pending.end())
    }
}

#[cfg(test)]
mod tests {
    use super::WriteBuffers;

    /// A file in memory, written as the buffers pass bytes on.
    #[derive(Default)]
    struct Stored {
        bytes: Vec<u8>,
        writes: Vec<(u64, usize)>,
    }

    impl Stored {
        fn put(&mut self, offset: u64, data: &[u8]) -> Result<(), String> {
            let end = offset as usize + data.len();
            if self.bytes.len() < end {
                self.bytes.resize(end, 0);
            }
            self.bytes[offset as usize..end].copy_from_slice(data);
            self.writes.push((offset, data.len()));
            Ok(())
        }
    }

    #[test]
    fn contiguous_writes_are_passed_on_as_one_at_a_flush() {
        let buffers = WriteBuffers::new(1 << 20);
        let mut stored = Stored::default();
        for i in 0..64u64 {
            buffers
                .write(7, i * 16, &[i as u8; 16], |o, d| stored.put(o, d))
                .unwrap();
        }
        assert!(
            stored.writes.is_empty(),
            "bytes were passed on before a flush"
        );
        assert_eq!(buffers.pending_end(7), Some(64 * 16));
        buffers.flush(7, |o, d| stored.put(o, d)).unwrap();
        assert_eq!(stored.writes, vec![(0, 64 * 16)]);
        assert_eq!(buffers.pending_end(7), None);
    }

    #[test]
    fn gathered_bytes_at_the_threshold_are_passed_on() {
        let buffers = WriteBuffers::new(64);
        let mut stored = Stored::default();
        for i in 0..10u64 {
            buffers
                .write(1, i * 16, &[1; 16], |o, d| stored.put(o, d))
                .unwrap();
        }
        assert_eq!(stored.writes, vec![(0, 64), (64, 64)]);
        assert_eq!(buffers.pending_end(1), Some(160));
    }

    #[test]
    fn a_write_elsewhere_passes_on_what_was_gathered_first() {
        let buffers = WriteBuffers::new(1 << 20);
        let mut stored = Stored::default();
        buffers
            .write(1, 0, b"aaaa", |o, d| stored.put(o, d))
            .unwrap();
        buffers.write(1, 2, b"bb", |o, d| stored.put(o, d)).unwrap();
        buffers.flush(1, |o, d| stored.put(o, d)).unwrap();
        assert_eq!(stored.bytes, b"aabb");
        assert_eq!(stored.writes, vec![(0, 4), (2, 2)]);
    }

    #[test]
    fn a_refused_passing_on_is_answered_and_not_offered_again() {
        let buffers = WriteBuffers::new(1 << 20);
        buffers
            .write(1, 0, b"abc", |_, _| Ok::<_, String>(()))
            .unwrap();
        let refused = buffers.flush(1, |_, _| Err("no space".to_string()));
        assert_eq!(refused, Err("no space".to_string()));
        let mut offered = 0;
        buffers
            .flush(1, |_, _| {
                offered += 1;
                Ok::<_, String>(())
            })
            .unwrap();
        assert_eq!(offered, 0);
    }

    #[test]
    fn a_discarded_files_bytes_are_never_passed_on() {
        let buffers = WriteBuffers::new(1 << 20);
        buffers
            .write(3, 0, b"gone", |_, _| Ok::<_, String>(()))
            .unwrap();
        buffers.discard(3);
        buffers
            .flush_all(|_, _, _| Err::<(), _>("passed on".to_string()))
            .unwrap();
    }

    #[test]
    fn every_files_bytes_are_passed_on_at_unmount() {
        let buffers = WriteBuffers::new(1 << 20);
        buffers
            .write(1, 0, b"one", |_, _| Ok::<_, String>(()))
            .unwrap();
        buffers
            .write(2, 5, b"two", |_, _| Ok::<_, String>(()))
            .unwrap();
        let mut passed = Vec::new();
        buffers
            .flush_all(|ino, offset, data| {
                passed.push((ino, offset, data.to_vec()));
                Ok::<_, String>(())
            })
            .unwrap();
        passed.sort();
        assert_eq!(
            passed,
            vec![(1, 0, b"one".to_vec()), (2, 5, b"two".to_vec())]
        );
    }
}

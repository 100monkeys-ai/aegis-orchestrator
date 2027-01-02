// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0

//! Directories of this node's own that hold large files for a moment: a step's
//! cache and artifacts, and an image build's source.
//!
//! Each is removed when its guard is dropped. A process that is killed drops
//! nothing, and what it held may be gigabytes, so each directory has a file
//! beside it that its process holds locked. The kernel lets go of the lock with
//! the process, however that ended, and [`remove_left`] removes the directories
//! whose lock nobody holds. The temporary directory may be shared with other
//! processes that run now: theirs are locked.

use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

/// What the name of every such directory begins with.
const OURS: &str = "aegis-";

/// What the name of a directory's lock file adds to the directory's own.
const HELD: &str = ".aegis-held";

/// A directory removed, with everything in it, when this is dropped.
pub(crate) struct WorkDir {
    path: PathBuf,
    /// Locked as long as this is.
    _held: File,
}

impl WorkDir {
    /// A new directory of this node's own. Its name begins with `prefix`, which
    /// begins with `aegis-`.
    pub(crate) fn new(prefix: &str) -> Result<Self, String> {
        Self::new_in(&std::env::temp_dir(), prefix)
    }

    fn new_in(root: &Path, prefix: &str) -> Result<Self, String> {
        debug_assert!(prefix.starts_with(OURS), "{prefix}");
        let path = root.join(format!("{prefix}{}", uuid::Uuid::new_v4()));
        let not_made = |e: std::io::Error| format!("a working directory could not be made: {e}");
        // Locked before the directory is there, so that none is ever seen
        // without its lock.
        let held = File::create_new(lock_of(&path)).map_err(not_made)?;
        let made = held.lock().and_then(|()| std::fs::create_dir_all(&path));
        if let Err(e) = made {
            let _ = std::fs::remove_file(lock_of(&path));
            return Err(not_made(e));
        }
        Ok(Self { path, _held: held })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        remove(&self.path);
    }
}

/// The lock file of the directory `path`.
fn lock_of(path: &Path) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(HELD);
    PathBuf::from(name)
}

/// Remove the directory `path`, then its lock file: whether both are gone. A
/// directory that stays keeps its lock file, by which it is found again.
fn remove(path: &Path) -> bool {
    if let Err(e) = std::fs::remove_dir_all(path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            warn!(path = %path.display(), error = %e, "a working directory was not removed");
            return false;
        }
    }
    std::fs::remove_file(lock_of(path)).is_ok()
}

/// Remove the working directories under `root` whose process has died, and
/// answer how many there were.
pub(crate) fn remove_left(root: &Path) -> usize {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) => {
            warn!(path = %root.display(), error = %e, "left working directories could not be looked for");
            return 0;
        }
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str().and_then(|name| name.strip_suffix(HELD)) else {
            continue;
        };
        if !name.starts_with(OURS) {
            continue;
        }
        let Ok(lock) = File::open(entry.path()) else {
            continue;
        };
        if lock.try_lock().is_err() {
            continue;
        }
        if remove(&root.join(name)) {
            info!(name = %name, "removed a working directory whose process died");
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(root: &Path) -> usize {
        std::fs::read_dir(root).unwrap().count()
    }

    #[test]
    fn a_working_directory_goes_with_its_guard() {
        let root = tempfile::tempdir().unwrap();
        let work = WorkDir::new_in(root.path(), "aegis-test-").unwrap();
        std::fs::write(work.path().join("0.tar"), b"kept").unwrap();
        drop(work);
        assert_eq!(entries(root.path()), 0);
    }

    /// ITEM-748: a killed process drops nothing. Its lock goes with it, and by
    /// that its directory is told from one that is in use.
    #[test]
    fn only_the_directory_of_a_dead_process_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let in_use = WorkDir::new_in(root.path(), "aegis-test-").unwrap();
        std::fs::write(in_use.path().join("0.tar"), b"in use").unwrap();
        // As a killed process leaves it: both are there, and no lock is held.
        let left = root.path().join("aegis-test-left");
        std::fs::create_dir(&left).unwrap();
        std::fs::write(left.join("0.tar"), b"left").unwrap();
        std::fs::write(lock_of(&left), b"").unwrap();
        // Not ours, whatever they are called.
        let other = root.path().join("other");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(lock_of(&other), b"").unwrap();
        std::fs::write(root.path().join(HELD), b"").unwrap();

        assert_eq!(remove_left(root.path()), 1);

        assert!(!left.exists() && !lock_of(&left).exists());
        assert!(in_use.path().join("0.tar").exists());
        assert!(other.exists());
        assert_eq!(remove_left(root.path()), 0);
    }
}

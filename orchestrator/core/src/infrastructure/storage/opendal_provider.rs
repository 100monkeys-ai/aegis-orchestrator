// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! OpenDAL Storage Provider
//!
//! Provides a unified StorageProvider implementation using Apache OpenDAL.
//! This allows Agent volumes to be backed by S3, GCS, Azure, WebDAV, etc.,
//! as proposed in ADR-047.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure Layer
//! - **Purpose:** Implements internal responsibilities for opendal

use crate::domain::storage::{
    check_plain_storage_path, volume_file_mode, DirEntry, FileAttributes, FileHandle, FileType,
    OpenMode, StorageError, StorageProvider, EXECUTABLE_FILE_MODE, REGULAR_FILE_MODE,
};
use async_trait::async_trait;
use futures::TryStreamExt;
use opendal::Operator;

/// The user metadata key an object keeps its mode under, one of git's two in
/// octal: OpenDAL's side record of a POSIX mode (ADR-036 Update
/// `file-modes-2026-12-22`, M2).
const MODE_KEY: &str = "aegis-mode";

pub struct OpenDalStorageProvider {
    operator: Operator,
}

impl OpenDalStorageProvider {
    /// Create a new OpenDalStorageProvider using an existing Operator
    pub fn new(operator: Operator) -> Self {
        Self { operator }
    }

    /// Write `content` as the whole object at `path`, keeping `mode`, as one
    /// of git's two, in its user metadata. A service that keeps no user
    /// metadata writes a regular file as before and refuses an executable
    /// one rather than drop its mode (ADR-036 Update
    /// `file-modes-2026-12-22`, M2).
    async fn write_whole(
        &self,
        path: &str,
        content: Vec<u8>,
        mode: u32,
    ) -> Result<(), StorageError> {
        let mode = volume_file_mode(mode);
        if self.operator.info().capability().write_with_user_metadata {
            self.operator
                .write_with(path, content)
                .user_metadata([(MODE_KEY.to_string(), format!("{mode:o}"))])
                .await?;
            return Ok(());
        }
        if mode == EXECUTABLE_FILE_MODE {
            return Err(StorageError::PermissionDenied(format!(
                "{path} cannot be kept executable: this storage keeps no user metadata"
            )));
        }
        self.operator.write(path, content).await?;
        Ok(())
    }

    /// The mode the object at `path` keeps now; 0644 for one there is none
    /// of yet.
    async fn stored_mode(&self, path: &str) -> u32 {
        match self.operator.stat(path).await {
            Ok(meta) => kept_mode(&meta),
            Err(_) => REGULAR_FILE_MODE,
        }
    }

    /// Whether anything is listed under `dir`, a path as OpenDAL reads it
    /// that ends in a slash. Some services list the directory itself too.
    async fn holds_anything(&self, dir: &str) -> Result<bool, StorageError> {
        let entries = self.operator.list(dir).await?;
        Ok(entries.iter().any(|entry| entry.path() != dir))
    }
}

/// Refuse a path that OpenDAL would read as another one. Beside what no
/// provider takes ([`check_plain_storage_path`]), that is a path with
/// whitespace at either end: `opendal::raw::normalize_path` trims it, so
/// `v/a ` would be the object `v/a`, and `v/ ` the whole of `v/`. Every
/// operation that takes a path asks this first; a [`FileHandle`] holds a
/// path that passed it.
fn check_object_path(path: &str) -> Result<(), StorageError> {
    check_plain_storage_path(path)?;
    if path.trim() != path {
        return Err(StorageError::InvalidPath(format!(
            "{path:?} begins or ends with whitespace, which this storage does not keep in a name"
        )));
    }
    Ok(())
}

/// The mode an object's user metadata keeps, as one of git's two; 0644 when
/// it keeps none (an object written before, or by a service that keeps no
/// user metadata).
fn kept_mode(meta: &opendal::Metadata) -> u32 {
    let kept = meta.user_metadata().and_then(|m| m.get(MODE_KEY));
    match kept.and_then(|mode| u32::from_str_radix(mode, 8).ok()) {
        Some(mode) => volume_file_mode(mode),
        None => REGULAR_FILE_MODE,
    }
}

// Convert OpenDAL Error to our internal StorageError
impl From<opendal::Error> for StorageError {
    fn from(err: opendal::Error) -> Self {
        match err.kind() {
            opendal::ErrorKind::NotFound => StorageError::NotFound(err.to_string()),
            opendal::ErrorKind::PermissionDenied => StorageError::PermissionDenied(err.to_string()),
            opendal::ErrorKind::AlreadyExists => StorageError::AlreadyExists(err.to_string()),
            opendal::ErrorKind::RateLimited => StorageError::Network(err.to_string()),
            _ => StorageError::Unknown(err.to_string()),
        }
    }
}

#[async_trait]
impl StorageProvider for OpenDalStorageProvider {
    async fn create_directory(&self, path: &str) -> Result<(), StorageError> {
        check_object_path(path)?;
        let path = if !path.ends_with('/') {
            format!("{path}/")
        } else {
            path.to_string()
        };
        self.operator.create_dir(&path).await.map_err(Into::into)
    }

    /// Remove `path` and everything beneath it.
    ///
    /// A path that does not exist is **not** an error here: OpenDAL treats a
    /// delete of an absent path as a no-op. That differs from
    /// [`LocalHostStorageProvider`](super::LocalHostStorageProvider), which
    /// returns [`StorageError::NotFound`]. Both behaviours are pinned by tests
    /// in this module and in `super`.
    ///
    /// [`Operator::remove_all`] is deprecated in favour of this exact call —
    /// upstream defines it as `delete_with(path).recursive(true)` — and the
    /// deprecation is an error under CI's `-D warnings`.
    ///
    /// The operator's own root is not a directory to delete: a path OpenDAL
    /// reads as it (`/`, an empty path, slashes only) is refused with
    /// [`StorageError::InvalidPath`], as the other providers refuse theirs.
    async fn delete_directory(&self, path: &str) -> Result<(), StorageError> {
        check_object_path(path)?;
        // The root holds every volume. OpenDAL's own reading of the path is
        // asked, since it also drops repeated slashes.
        if opendal::raw::normalize_path(path) == "/" {
            return Err(StorageError::InvalidPath(
                "The storage root is not deleted".to_string(),
            ));
        }
        self.operator
            .delete_with(path)
            .recursive(true)
            .await
            .map_err(Into::into)
    }

    /// OpenDAL has no delete that every service refuses for a directory with
    /// content, so it is listed first. What is deleted then is the directory's
    /// own entry and nothing under it: a file written in between stays, and
    /// so does the directory, which an object store shows for as long as an
    /// object lies under it. As with [`Self::delete_directory`], a directory
    /// that is not there is no error.
    async fn delete_empty_directory(&self, path: &str) -> Result<(), StorageError> {
        check_object_path(path)?;
        let mut dir = opendal::raw::normalize_path(path);
        if dir == "/" {
            return Err(StorageError::InvalidPath(
                "The storage root is not deleted".to_string(),
            ));
        }
        if !dir.ends_with('/') {
            dir.push('/');
        }
        if self.holds_anything(&dir).await? {
            return Err(StorageError::NotEmpty(path.to_string()));
        }
        let Err(error) = self.operator.delete(&dir).await else {
            return Ok(());
        };
        // A file system refuses a directory that was written to since.
        if self.holds_anything(&dir).await.unwrap_or(false) {
            return Err(StorageError::NotEmpty(path.to_string()));
        }
        Err(error.into())
    }

    async fn set_quota(&self, _path: &str, _bytes: u64) -> Result<(), StorageError> {
        // External APIs manage quota, typically not through standard FS interfaces.
        Ok(())
    }

    /// The sizes of every file listed under the directory. A service whose
    /// listing gives no size is asked for each file's. As OpenDAL lists a
    /// directory that is not there as empty, it holds nothing.
    async fn get_usage(&self, path: &str) -> Result<u64, StorageError> {
        check_object_path(path)?;
        // Without the slash, `v` would also list what is under `v2`.
        let mut dir = opendal::raw::normalize_path(path);
        if !dir.ends_with('/') {
            dir.push('/');
        }
        let unreadable = |e: opendal::Error| StorageError::UsageUnreadable(e.to_string());

        let mut listed = self
            .operator
            .lister_with(&dir)
            .recursive(true)
            .await
            .map_err(unreadable)?;
        let mut total: u64 = 0;
        while let Some(entry) = listed.try_next().await.map_err(unreadable)? {
            if entry.metadata().is_dir() {
                continue;
            }
            let mut size = entry.metadata().content_length();
            if size == 0 {
                size = match self.operator.stat(entry.path()).await {
                    Ok(metadata) => metadata.content_length(),
                    // It went since it was listed.
                    Err(e) if e.kind() == opendal::ErrorKind::NotFound => 0,
                    Err(e) => return Err(unreadable(e)),
                };
            }
            total = total.saturating_add(size);
        }
        Ok(total)
    }

    async fn health_check(&self) -> Result<(), StorageError> {
        self.operator.check().await.map_err(Into::into)
    }

    // --- POSIX File Operations (ADR-036) ---

    async fn open_file(&self, path: &str, _mode: OpenMode) -> Result<FileHandle, StorageError> {
        check_object_path(path)?;
        // OpenDAL doesn't keep a persistent remote file session open across all APIs.
        // We encode the path into the FileHandle.
        let path_bytes = path.as_bytes().to_vec();
        Ok(FileHandle(path_bytes))
    }

    async fn read_at(
        &self,
        handle: &FileHandle,
        offset: u64,
        length: usize,
    ) -> Result<Vec<u8>, StorageError> {
        let path = String::from_utf8(handle.0.clone())
            .map_err(|_| StorageError::InvalidPath("Invalid handle".into()))?;

        // A directory is not read as a file. Every other outcome of the stat
        // (a missing path among them) is the read's to answer, as before.
        if let Ok(metadata) = self.operator.stat(&path).await {
            if metadata.is_dir() {
                return Err(StorageError::IsDirectory(path));
            }
        }

        let data = self
            .operator
            .read_with(&path)
            .range(offset..offset + length as u64)
            .await?;
        Ok(data.to_vec())
    }

    async fn write_at(
        &self,
        handle: &FileHandle,
        _offset: u64, // Note: standard OpenDAL operator lacks random write for arbitrary cloud backends without specialized config. Append/overwrite is preferred.
        data: &[u8],
    ) -> Result<usize, StorageError> {
        let path = String::from_utf8(handle.0.clone())
            .map_err(|_| StorageError::InvalidPath("Invalid handle".into()))?;

        // The object is written whole, with the mode it keeps.
        let mode = self.stored_mode(&path).await;
        self.write_whole(&path, data.to_vec(), mode).await?;
        Ok(data.len())
    }

    async fn close_file(&self, _handle: &FileHandle) -> Result<(), StorageError> {
        Ok(())
    }

    async fn stat(&self, path: &str) -> Result<FileAttributes, StorageError> {
        check_object_path(path)?;
        let meta = self.operator.stat(path).await?;

        let file_type = match meta.mode() {
            opendal::EntryMode::FILE => FileType::File,
            opendal::EntryMode::DIR => FileType::Directory,
            _ => FileType::File,
        };

        let size = meta.content_length();
        let mtime = meta
            .last_modified()
            .and_then(|t| {
                let system_time: std::time::SystemTime = t.into();
                system_time
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()
                    .map(|duration| duration.as_secs() as i64)
            })
            .unwrap_or(0);

        Ok(FileAttributes {
            file_type,
            size,
            mtime,
            atime: mtime,
            ctime: mtime,
            mode: if file_type == FileType::Directory {
                0o755
            } else {
                kept_mode(&meta)
            },
            uid: 1000,
            gid: 1000,
            nlink: 1,
        })
    }

    async fn readdir(&self, path: &str) -> Result<Vec<DirEntry>, StorageError> {
        check_object_path(path)?;
        let entries = self.operator.list(path).await?;
        let mut result = Vec::new();
        for entry in entries {
            let meta = entry.metadata();
            let file_type = match meta.mode() {
                opendal::EntryMode::DIR => FileType::Directory,
                _ => FileType::File,
            };
            result.push(DirEntry {
                name: entry.name().to_string(),
                file_type,
            });
        }
        Ok(result)
    }

    async fn create_file(&self, path: &str, mode: u32) -> Result<FileHandle, StorageError> {
        check_object_path(path)?;
        self.write_whole(path, Vec::new(), mode).await?;
        let path_bytes = path.as_bytes().to_vec();
        Ok(FileHandle(path_bytes))
    }

    /// An object is written whole.
    async fn write_new_file(
        &self,
        path: &str,
        mode: u32,
        bytes: bytes::Bytes,
    ) -> Result<(), StorageError> {
        check_object_path(path)?;
        self.write_whole(path, bytes.to_vec(), mode).await
    }

    async fn delete_file(&self, path: &str) -> Result<(), StorageError> {
        check_object_path(path)?;
        self.operator.delete(path).await.map_err(Into::into)
    }

    async fn rename(&self, from: &str, to: &str) -> Result<(), StorageError> {
        check_object_path(from)?;
        check_object_path(to)?;
        self.operator.rename(from, to).await.map_err(Into::into)
    }

    async fn truncate(&self, path: &str, size: u64) -> Result<(), StorageError> {
        check_object_path(path)?;
        // An object is written whole: read it, cut or zero-extend it, and
        // write it back.
        let mut content = self.operator.read(path).await?.to_vec();
        if content.len() as u64 == size {
            return Ok(());
        }
        content.resize(size as usize, 0);
        let mode = self.stored_mode(path).await;
        self.write_whole(path, content, mode).await
    }

    async fn set_mode(&self, path: &str, mode: u32) -> Result<(), StorageError> {
        check_object_path(path)?;
        // An object's user metadata is written with it: the object is
        // written again whole, its bytes as they were, with the new mode.
        let meta = self.operator.stat(path).await?;
        if meta.is_dir() {
            return Err(StorageError::IsDirectory(path.to_string()));
        }
        if kept_mode(&meta) == volume_file_mode(mode) {
            return Ok(());
        }
        let content = self.operator.read(path).await?.to_vec();
        self.write_whole(path, content, mode).await
    }
}

#[cfg(test)]
mod tests {
    //! Real-backend tests for [`OpenDalStorageProvider`].
    //!
    //! These run against OpenDAL's **`fs` service under a scratch root**, not
    //! against a mock. Everything else in this repository that exercises
    //! `delete_directory` does so through a hand-written stub that returns
    //! `NotFound` for a missing path — which is not what the OpenDAL provider
    //! does — so a behaviour difference in this file was previously invisible
    //! to the whole suite.
    //!
    //! Two rules the tests here keep, deliberately:
    //!
    //! 1. **The provider is built through the product's own factory**,
    //!    [`create_storage_provider`], so the tests are callers of the real
    //!    seam rather than a parallel assembly of it.
    //! 2. **Every assertion reads the scratch root back with `std::fs`**, never
    //!    with `Operator::list`. A check whose two arms both travel through the
    //!    thing under test agrees with itself for as long as the defect lives.
    //!
    //! `services-fs` is a dev-only feature (see `Cargo.toml`); the shipped
    //! binary still registers only `memory`.

    use super::*;
    use crate::infrastructure::storage::{create_storage_provider, StorageBackend};
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::Arc;
    use tempfile::TempDir;

    /// A provider rooted at a scratch directory this test owns exclusively.
    fn fs_provider(root: &Path) -> Arc<dyn StorageProvider> {
        let mut options = HashMap::new();
        options.insert("root".to_string(), root.display().to_string());
        create_storage_provider(StorageBackend::OpenDal {
            provider: "fs".to_string(),
            options,
        })
        .expect("the fs scheme is registered in test builds via the services-fs dev-feature")
    }

    fn scratch() -> (TempDir, Arc<dyn StorageProvider>) {
        let tmp = TempDir::new().expect("scratch root");
        let provider = fs_provider(tmp.path());
        (tmp, provider)
    }

    /// Write a file directly with `std::fs`, creating parents. Used to arrange
    /// state without going through the code under test.
    fn place(root: &Path, rel: &str, contents: &str) {
        let full = root.join(rel);
        std::fs::create_dir_all(full.parent().expect("a parent")).expect("mkdir -p");
        std::fs::write(&full, contents).expect("write fixture file");
    }

    /// ITEM-1516: a `..` segment in any spelling, or a backslash, is refused
    /// before OpenDAL is asked, so nothing outside the provider's root is
    /// read or removed.
    #[tokio::test]
    async fn a_path_out_of_the_root_is_refused() {
        let tmp = TempDir::new().expect("scratch root");
        place(tmp.path(), "secret.txt", "other tenant");
        let root = tmp.path().join("volume");
        std::fs::create_dir_all(&root).expect("volume root");
        let provider = fs_provider(&root);

        for path in [
            "/../secret.txt",
            "/dir/../../secret.txt",
            "/..\\secret.txt",
            "/%2e%2e/secret.txt",
        ] {
            let stat = provider.stat(path).await;
            assert!(
                matches!(stat, Err(StorageError::InvalidPath(_))),
                "stat of {path:?}: {stat:?}"
            );
            let deleted = provider.delete_file(path).await;
            assert!(
                matches!(deleted, Err(StorageError::InvalidPath(_))),
                "delete of {path:?}: {deleted:?}"
            );
        }
        assert!(
            tmp.path().join("secret.txt").exists(),
            "a file outside the root was removed"
        );
    }

    #[tokio::test]
    async fn delete_directory_removes_the_directory_and_everything_under_it() {
        let (tmp, provider) = scratch();
        let root = tmp.path();

        place(root, "a/b/c.txt", "one");
        place(root, "a/b/d/e.txt", "two");
        place(root, "a/keep.txt", "sibling that must survive");

        provider
            .delete_directory("/a/b")
            .await
            .expect("delete_directory should remove the subtree");

        assert!(
            !root.join("a/b").exists(),
            "the directory itself must be gone, not just its contents"
        );
        assert!(
            !root.join("a/b/d/e.txt").exists(),
            "a nested file must be gone"
        );
        assert!(
            root.join("a/keep.txt").exists(),
            "a sibling outside the deleted subtree must survive"
        );
        assert!(root.join("a").exists(), "the parent must survive");
    }

    /// Pins a divergence between the three `StorageProvider` implementations.
    /// OpenDAL treats a delete of an absent path as a no-op and returns `Ok`;
    /// `LocalHostStorageProvider` and the in-repo test double both return
    /// `StorageError::NotFound`. This test asserts what OpenDAL does today; the
    /// matching assertions for the other two live in `super`'s test module.
    /// Reconciling the three is a behaviour change and is not made here.
    #[tokio::test]
    async fn delete_directory_on_a_missing_path_returns_ok_unlike_the_other_providers() {
        let (tmp, provider) = scratch();
        assert!(
            !tmp.path().join("never-existed").exists(),
            "precondition: the path is genuinely absent"
        );

        let result = provider.delete_directory("/never-existed").await;

        assert!(
            result.is_ok(),
            "OpenDAL's delete is a no-op on an absent path; got {result:?}"
        );
    }

    #[tokio::test]
    async fn delete_directory_on_a_file_deletes_the_file() {
        let (tmp, provider) = scratch();
        let root = tmp.path();
        place(root, "lonely.txt", "not a directory");

        provider
            .delete_directory("/lonely.txt")
            .await
            .expect("deleting a file through delete_directory should succeed");

        assert!(!root.join("lonely.txt").exists(), "the file must be gone");
    }

    /// The provider's own root is not a directory to delete: every spelling
    /// OpenDAL reads as it is refused, whitespace around the path included,
    /// and what lies under the root stays (aegis-architecture ITEM-658).
    /// Asked of the `fs` service, read back with `std::fs`, and of `memory`,
    /// the service the shipped binary registers.
    #[tokio::test]
    async fn delete_directory_of_the_root_is_refused() {
        let (tmp, on_disk) = scratch();
        let root = tmp.path();
        place(root, "aegis/volumes/tenant/volume/kept.txt", "kept");
        place(root, "kept.txt", "kept");

        let in_memory = create_storage_provider(StorageBackend::OpenDal {
            provider: "memory".to_string(),
            options: HashMap::new(),
        })
        .expect("the memory scheme is registered");
        in_memory
            .write_new_file(
                "/volume/kept.txt",
                0o644,
                bytes::Bytes::from_static(b"kept"),
            )
            .await
            .expect("fixture");

        for path in ["/", "", "//", " ", "/ ", " / ", "// "] {
            for (service, provider) in [("fs", &on_disk), ("memory", &in_memory)] {
                let answer = provider.delete_directory(path).await;
                assert!(
                    matches!(answer, Err(StorageError::InvalidPath(_))),
                    "{service}: delete of {path:?}: {answer:?}"
                );
            }
        }
        assert!(
            root.join("kept.txt").exists(),
            "a file under the root was removed"
        );
        assert!(
            root.join("aegis/volumes/tenant/volume/kept.txt").exists(),
            "a volume's file under the root was removed"
        );
        in_memory
            .stat("/volume/kept.txt")
            .await
            .expect("the file in memory is still there");
    }

    /// ITEM-646: a folder that holds a file or a folder is refused and keeps
    /// it; an empty one goes, and the root is refused. Asked of the `fs`
    /// service and of `memory`, the service the shipped binary registers.
    #[tokio::test]
    async fn delete_empty_directory_takes_only_an_empty_one() {
        let (_tmp, on_disk) = scratch();
        let in_memory = create_storage_provider(StorageBackend::OpenDal {
            provider: "memory".to_string(),
            options: HashMap::new(),
        })
        .expect("the memory scheme is registered");

        for (service, provider) in [("fs", &on_disk), ("memory", &in_memory)] {
            provider.create_directory("/v/d").await.expect("mkdir");
            provider
                .write_new_file("/v/d/f", 0o644, bytes::Bytes::from_static(b"kept"))
                .await
                .expect("fixture");

            for path in ["/v/d", "/v/d/", "/v"] {
                let answer = provider.delete_empty_directory(path).await;
                assert!(
                    matches!(answer, Err(StorageError::NotEmpty(_))),
                    "{service}: {path}: {answer:?}"
                );
            }
            let kept = provider.stat("/v/d/f").await.expect("the file is there");
            assert_eq!(kept.size, 4, "{service}");

            provider.delete_file("/v/d/f").await.expect("unlink");
            provider
                .delete_empty_directory("/v/d")
                .await
                .unwrap_or_else(|e| panic!("{service}: an empty folder: {e}"));
            let gone = provider.stat("/v/d/").await;
            assert!(gone.is_err(), "{service}: still there: {gone:?}");

            for path in ["/", "", "//"] {
                let answer = provider.delete_empty_directory(path).await;
                assert!(
                    matches!(answer, Err(StorageError::InvalidPath(_))),
                    "{service}: {path:?}: {answer:?}"
                );
            }
        }
    }

    /// ITEM-733: a directory's usage is the bytes of every file under it, and
    /// of nothing whose path only begins like it. One that is not there holds
    /// nothing. Asked of the `fs` service, whose listing gives the sizes, and
    /// of `memory`, whose listing does not.
    #[tokio::test]
    async fn usage_is_the_bytes_of_every_file_under_the_directory() {
        let (_tmp, on_disk) = scratch();
        let in_memory = create_storage_provider(StorageBackend::OpenDal {
            provider: "memory".to_string(),
            options: HashMap::new(),
        })
        .expect("the memory scheme is registered");

        for (service, provider) in [("fs", &on_disk), ("memory", &in_memory)] {
            for (path, size) in [
                ("/t/v/top.bin", 300),
                ("/t/v/a/b/deep", 45),
                ("/t/v/a/nothing", 0),
                ("/t/v2/other", 1000),
            ] {
                provider
                    .write_new_file(path, 0o644, bytes::Bytes::from(vec![7u8; size]))
                    .await
                    .expect("fixture");
            }

            for path in ["/t/v", "/t/v/"] {
                let usage = provider.get_usage(path).await;
                assert_eq!(usage, Ok(345), "{service}: {path}");
            }
            let usage = provider.get_usage("/t/none").await;
            assert_eq!(usage, Ok(0), "{service}: a directory that is not there");
            let usage = provider.get_usage("/t/v ").await;
            assert!(
                matches!(usage, Err(StorageError::InvalidPath(_))),
                "{service}: {usage:?}"
            );
        }
    }

    /// OpenDAL trims whitespace at both ends of a path, so such a path would
    /// name another object than the one asked for: every operation refuses
    /// it, and the object it would have reached stays as it was
    /// (aegis-architecture ITEM-664).
    #[tokio::test]
    async fn a_path_with_whitespace_at_its_ends_is_refused() {
        fn refused<T: std::fmt::Debug>(what: &str, path: &str, answer: Result<T, StorageError>) {
            assert!(
                matches!(answer, Err(StorageError::InvalidPath(_))),
                "{what} of {path:?}: {answer:?}"
            );
        }

        let (tmp, provider) = scratch();
        let root = tmp.path();
        place(root, "v/a", "kept");

        // A no-break space and an ideographic space are trimmed like a space.
        for path in ["/v/a ", " /v/a", " v/a", "/v/a\u{a0}", "/v/a\u{3000}"] {
            let bytes = bytes::Bytes::from_static(b"other");
            refused(
                "write_new_file",
                path,
                provider.write_new_file(path, 0o644, bytes).await,
            );
            refused(
                "create_file",
                path,
                provider.create_file(path, 0o644).await.map(|_| ()),
            );
            refused(
                "open_file",
                path,
                provider
                    .open_file(path, OpenMode::ReadOnly)
                    .await
                    .map(|_| ()),
            );
            refused("stat", path, provider.stat(path).await.map(|_| ()));
            refused("readdir", path, provider.readdir(path).await.map(|_| ()));
            refused("truncate", path, provider.truncate(path, 0).await);
            refused("set_mode", path, provider.set_mode(path, 0o755).await);
            refused("rename from", path, provider.rename(path, "/v/b").await);
            refused("rename to", path, provider.rename("/v/a", path).await);
            refused("delete_file", path, provider.delete_file(path).await);
            refused(
                "create_directory",
                path,
                provider.create_directory(path).await,
            );
            refused(
                "delete_directory",
                path,
                provider.delete_directory(path).await,
            );
        }
        // A folder named with one space is not the folder it lies in.
        refused(
            "delete_directory",
            "/v/ ",
            provider.delete_directory("/v/ ").await,
        );

        assert_eq!(
            std::fs::read(root.join("v/a")).expect("/v/a is still there"),
            b"kept"
        );
        assert!(!root.join("v/b").exists(), "nothing was renamed");
    }

    /// Whitespace elsewhere in a path is part of a name and is kept.
    #[tokio::test]
    async fn whitespace_inside_a_path_is_kept() {
        let (tmp, provider) = scratch();
        let root = tmp.path();

        for path in ["/v/a b", "/v/ c", "/v/d /e"] {
            provider
                .write_new_file(path, 0o644, bytes::Bytes::from_static(b"x"))
                .await
                .unwrap_or_else(|e| panic!("write_new_file({path:?}) failed: {e}"));
            assert!(
                root.join(path.trim_start_matches('/')).is_file(),
                "{path:?} must be on disk under its own name"
            );
        }
    }

    /// `create_directory` appends a trailing slash and `delete_directory` does
    /// not. Nothing asserted that the two agree, so this pins the round trip
    /// from both spellings.
    #[tokio::test]
    async fn create_then_delete_round_trip_with_and_without_a_trailing_slash() {
        let (tmp, provider) = scratch();
        let root = tmp.path();

        for spelling in ["/dir-a", "/dir-b/"] {
            provider
                .create_directory(spelling)
                .await
                .unwrap_or_else(|e| panic!("create_directory({spelling}) failed: {e}"));

            let on_disk = root.join(spelling.trim_matches('/'));
            assert!(
                on_disk.is_dir(),
                "create_directory({spelling}) must produce a real directory at {}",
                on_disk.display()
            );

            provider
                .delete_directory(spelling.trim_end_matches('/'))
                .await
                .unwrap_or_else(|e| panic!("delete_directory({spelling}) failed: {e}"));

            assert!(
                !on_disk.exists(),
                "delete_directory({spelling}) must remove {}",
                on_disk.display()
            );
        }
    }

    #[tokio::test]
    async fn create_write_stat_readdir_delete_file_rename_round_trip() {
        let (tmp, provider) = scratch();
        let root = tmp.path();
        let payload = b"hello aegis";

        // create_file + write_at
        let handle = provider
            .create_file("/data/note.txt", 0o644)
            .await
            .expect("create_file");
        let written = provider
            .write_at(&handle, 0, payload)
            .await
            .expect("write_at");
        assert_eq!(written, payload.len(), "write_at reports bytes written");
        assert_eq!(
            std::fs::read(root.join("data/note.txt")).expect("read back with std::fs"),
            payload,
            "the bytes on disk must be the bytes written"
        );

        // stat
        let attrs = provider.stat("/data/note.txt").await.expect("stat");
        assert_eq!(attrs.file_type, FileType::File, "stat reports a file");
        assert_eq!(
            attrs.size,
            payload.len() as u64,
            "stat reports the real size"
        );

        // open_file + read_at
        let handle = provider
            .open_file("/data/note.txt", OpenMode::ReadOnly)
            .await
            .expect("open_file");
        let read = provider
            .read_at(&handle, 0, payload.len())
            .await
            .expect("read_at");
        assert_eq!(read, payload, "read_at returns what was written");
        provider.close_file(&handle).await.expect("close_file");

        // readdir
        let entries = provider.readdir("/data/").await.expect("readdir");
        assert!(
            entries.iter().any(|e| e.name == "note.txt"),
            "readdir must list the file it contains; got {entries:?}"
        );

        // rename
        provider
            .rename("/data/note.txt", "/data/renamed.txt")
            .await
            .expect("rename");
        assert!(
            !root.join("data/note.txt").exists(),
            "the old name must be gone from disk"
        );
        assert!(
            root.join("data/renamed.txt").exists(),
            "the new name must be present on disk"
        );

        // delete_file
        provider
            .delete_file("/data/renamed.txt")
            .await
            .expect("delete_file");
        assert!(
            !root.join("data/renamed.txt").exists(),
            "delete_file must remove the file from disk"
        );
    }

    #[tokio::test]
    async fn health_check_succeeds_against_a_real_root() {
        let (_tmp, provider) = scratch();
        provider
            .health_check()
            .await
            .expect("health_check against an existing scratch root should succeed");
    }

    /// `truncate` cuts an object below its length and extends it with zero
    /// bytes beyond it, as an `O_TRUNC` open through a mount asks.
    #[tokio::test]
    async fn truncate_cuts_and_extends_an_object() {
        let (tmp, provider) = scratch();
        let root = tmp.path();
        place(root, "v/f", "0123456789");

        provider.truncate("v/f", 3).await.expect("truncate to 3");
        assert_eq!(std::fs::read(root.join("v/f")).unwrap(), b"012");

        provider.truncate("v/f", 5).await.expect("truncate to 5");
        assert_eq!(std::fs::read(root.join("v/f")).unwrap(), b"012\0\0");
    }

    /// ITEM-1418: an object keeps its mode in its user metadata,
    /// `aegis-mode` (ADR-036 Update `file-modes-2026-12-22`, M2, M3 and
    /// M5): created 0755 it reads back 0755, a write and a truncate keep it,
    /// and `set_mode` changes it.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_objects_mode_is_kept_in_its_user_metadata() {
        let (_tmp, provider) = scratch();
        let path = "/bin/run.sh";
        let handle = provider
            .create_file(path, 0o100755)
            .await
            .expect("create_file");
        assert_eq!(provider.stat(path).await.unwrap().mode, 0o755);

        provider
            .write_at(&handle, 0, b"#!/bin/sh\n")
            .await
            .expect("write_at");
        provider.truncate(path, 4).await.expect("truncate");
        assert_eq!(provider.stat(path).await.unwrap().mode, 0o755);

        provider.set_mode(path, 0o644).await.expect("chmod");
        assert_eq!(provider.stat(path).await.unwrap().mode, 0o644);
        provider.set_mode(path, 0o755).await.expect("chmod");
        assert_eq!(provider.stat(path).await.unwrap().mode, 0o755);
    }

    /// ITEM-1418: a service that keeps no user metadata (`memory`) refuses
    /// to keep a file executable rather than drop its mode, and writes a
    /// regular file as before (ADR-036 Update `file-modes-2026-12-22`, M2).
    #[tokio::test]
    async fn a_service_without_user_metadata_refuses_an_executable_file() {
        let provider = create_storage_provider(StorageBackend::OpenDal {
            provider: "memory".to_string(),
            options: HashMap::new(),
        })
        .expect("the memory scheme is registered");

        let refused = provider.create_file("/run.sh", 0o755).await;
        assert!(
            matches!(refused, Err(StorageError::PermissionDenied(_))),
            "got {refused:?}"
        );
        provider
            .create_file("/README", 0o644)
            .await
            .expect("a regular file");
        assert_eq!(provider.stat("/README").await.unwrap().mode, 0o644);
        let refused = provider.set_mode("/README", 0o755).await;
        assert!(
            matches!(refused, Err(StorageError::PermissionDenied(_))),
            "got {refused:?}"
        );
    }
}

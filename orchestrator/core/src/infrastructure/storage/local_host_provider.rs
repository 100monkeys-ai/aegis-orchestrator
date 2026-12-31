// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Local Host Storage Provider
//!
//! Provides direct access to local host paths on the orchestrator via std::fs.
//! Uses PathSanitizer within AegisFSAL to restrict agents to their assigned
//! volume roots, per ADR-047.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure Layer
//! - **Purpose:** Implements internal responsibilities for local_host

use crate::domain::storage::{
    volume_file_mode, DirEntry, FileAttributes, FileHandle, FileType, OpenMode, StorageError,
    StorageProvider,
};
use async_trait::async_trait;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

pub struct LocalHostStorageProvider {
    /// The root path on the local host to mount
    mount_point: PathBuf,
}

impl LocalHostStorageProvider {
    pub fn new(mount_point: impl Into<PathBuf>) -> Result<Self, StorageError> {
        let path = mount_point.into();
        if !path.exists() {
            std::fs::create_dir_all(&path).map_err(|e| {
                StorageError::IoError(format!(
                    "Failed to create mount point {}: {}",
                    path.display(),
                    e
                ))
            })?;
        }
        Ok(Self { mount_point: path })
    }

    /// The host path of `path` under the mount point: refused when `path` is
    /// not plain names (a dot segment in any spelling, a backslash, a control
    /// character) or, joined, does not lie under the mount point (ITEM-1516).
    fn resolve_path(&self, path: &str) -> Result<PathBuf, StorageError> {
        crate::domain::storage::check_plain_storage_path(path)?;
        let relative = path.strip_prefix('/').unwrap_or(path);
        let resolved = self.mount_point.join(relative);
        if !resolved.starts_with(&self.mount_point) {
            return Err(StorageError::InvalidPath(format!(
                "{} is outside the mount point",
                path.escape_debug()
            )));
        }
        Ok(resolved)
    }
}

#[async_trait]
impl StorageProvider for LocalHostStorageProvider {
    async fn create_directory(&self, path: &str) -> Result<(), StorageError> {
        let fs_path = self.resolve_path(path)?;
        if fs_path.exists() {
            return Err(StorageError::AlreadyExists(path.to_string()));
        }
        std::fs::create_dir_all(&fs_path)
            .map_err(|e| StorageError::IoError(format!("Create dir failed: {e}")))?;
        Ok(())
    }

    async fn delete_directory(&self, path: &str) -> Result<(), StorageError> {
        let fs_path = self.resolve_path(path)?;
        // `/` and an empty path name the root itself, which holds every
        // volume: it is not a directory to delete.
        if fs_path == self.mount_point {
            return Err(StorageError::InvalidPath(
                "The storage root is not deleted".to_string(),
            ));
        }
        let is_there = |p: &std::path::Path| {
            p.try_exists()
                .map_err(|e| StorageError::IoError(format!("Delete dir failed: {e}")))
        };
        if !is_there(&fs_path)? {
            let volumes = self.mount_point.join("aegis/volumes");
            let root = if fs_path.starts_with(&volumes) {
                &volumes
            } else {
                &self.mount_point
            };
            if !is_there(root)? {
                return Err(StorageError::IoError(format!(
                    "Delete dir failed: the storage root {} is not there",
                    root.display()
                )));
            }
            return Err(StorageError::NotFound(path.to_string()));
        }
        std::fs::remove_dir_all(&fs_path)
            .map_err(|e| StorageError::IoError(format!("Delete dir failed: {e}")))?;
        Ok(())
    }

    async fn set_quota(&self, _path: &str, _bytes: u64) -> Result<(), StorageError> {
        // Handled by AegisFSAL
        Ok(())
    }

    async fn get_usage(&self, _path: &str) -> Result<u64, StorageError> {
        // Usage tracking is handled by AegisFSAL.
        Ok(0)
    }

    async fn health_check(&self) -> Result<(), StorageError> {
        if self.mount_point.exists() {
            Ok(())
        } else {
            Err(StorageError::IoError("Mount point missing".to_string()))
        }
    }

    // --- POSIX File Operations (ADR-036) ---

    async fn open_file(&self, path: &str, mode: OpenMode) -> Result<FileHandle, StorageError> {
        let fs_path = self.resolve_path(path)?;
        match mode {
            OpenMode::ReadOnly => {
                let metadata = std::fs::metadata(&fs_path)
                    .map_err(|e| StorageError::FileNotFound(format!("{path}: {e}")))?;
                if metadata.is_dir() {
                    return Err(StorageError::IsDirectory(path.to_string()));
                }
            }
            OpenMode::WriteOnly => {
                File::options()
                    .write(true)
                    .open(&fs_path)
                    .map_err(|e| StorageError::FileNotFound(format!("{path}: {e}")))?;
            }
            OpenMode::ReadWrite => {
                File::options()
                    .read(true)
                    .write(true)
                    .open(&fs_path)
                    .map_err(|e| StorageError::FileNotFound(format!("{path}: {e}")))?;
            }
            OpenMode::Create => {
                File::create(&fs_path)
                    .map_err(|e| StorageError::IoError(format!("Create failed {path}: {e}")))?;
            }
        };

        Ok(FileHandle(path.as_bytes().to_vec()))
    }

    async fn read_at(
        &self,
        handle: &FileHandle,
        offset: u64,
        length: usize,
    ) -> Result<Vec<u8>, StorageError> {
        let path = String::from_utf8(handle.0.clone())
            .map_err(|_| StorageError::InvalidPath("Invalid handle".into()))?;
        let fs_path = self.resolve_path(&path)?;

        let mut file =
            File::open(&fs_path).map_err(|e| StorageError::FileNotFound(e.to_string()))?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| StorageError::IoError(e.to_string()))?;

        let mut buffer = vec![0u8; length];
        let bytes_read = file
            .read(&mut buffer)
            .map_err(|e| StorageError::IoError(e.to_string()))?;
        buffer.truncate(bytes_read);
        Ok(buffer)
    }

    async fn write_at(
        &self,
        handle: &FileHandle,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, StorageError> {
        let path = String::from_utf8(handle.0.clone())
            .map_err(|_| StorageError::InvalidPath("Invalid handle".into()))?;
        let fs_path = self.resolve_path(&path)?;

        let mut file = File::options()
            .write(true)
            .open(&fs_path)
            .map_err(|e| StorageError::FileNotFound(e.to_string()))?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| StorageError::IoError(e.to_string()))?;
        file.write_all(data)
            .map_err(|e| StorageError::IoError(e.to_string()))?;
        Ok(data.len())
    }

    async fn close_file(&self, _handle: &FileHandle) -> Result<(), StorageError> {
        Ok(())
    }

    async fn stat(&self, path: &str) -> Result<FileAttributes, StorageError> {
        let fs_path = self.resolve_path(path)?;
        let metadata =
            std::fs::metadata(&fs_path).map_err(|e| StorageError::FileNotFound(e.to_string()))?;

        let file_type = if metadata.is_dir() {
            FileType::Directory
        } else {
            FileType::File
        };

        #[cfg(unix)]
        let (uid, gid, mode, nlink) = (
            metadata.uid(),
            metadata.gid(),
            metadata.mode(),
            metadata.nlink() as u32,
        );
        #[cfg(not(unix))]
        let (uid, gid, mode, nlink) = (
            1000,
            1000,
            if file_type == FileType::Directory {
                0o755
            } else {
                0o644
            },
            1,
        );

        // A file's mode is one of git's two and a directory's 0755, whatever
        // the host holds (ADR-036 Update `file-modes-2026-12-22`, M3).
        let mode = match file_type {
            FileType::Directory => 0o755,
            _ => volume_file_mode(mode),
        };

        let mtime = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        Ok(FileAttributes {
            file_type,
            size: metadata.len(),
            mtime,
            atime: mtime,
            ctime: mtime,
            mode,
            uid,
            gid,
            nlink,
        })
    }

    async fn readdir(&self, path: &str) -> Result<Vec<DirEntry>, StorageError> {
        let fs_path = self.resolve_path(path)?;
        let mut entries = Vec::new();

        let read_dir = std::fs::read_dir(&fs_path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => StorageError::NotFound(path.to_string()),
            _ => StorageError::IoError("readdir failed".into()),
        })?;
        for entry in read_dir {
            let entry = entry.map_err(|_| StorageError::IoError("entry read failed".into()))?;
            let metadata = entry
                .metadata()
                .map_err(|_| StorageError::IoError("meta failed".into()))?;
            entries.push(DirEntry {
                name: entry.file_name().to_string_lossy().to_string(),
                file_type: if metadata.is_dir() {
                    FileType::Directory
                } else {
                    FileType::File
                },
            });
        }
        Ok(entries)
    }

    async fn create_file(&self, path: &str, mode: u32) -> Result<FileHandle, StorageError> {
        let fs_path = self.resolve_path(path)?;
        if let Some(p) = fs_path.parent() {
            std::fs::create_dir_all(p).map_err(|e| StorageError::IoError(e.to_string()))?;
        }
        File::create(&fs_path).map_err(|e| StorageError::IoError(e.to_string()))?;
        // The file keeps the mode it is created with, as one of git's two,
        // whatever the host's umask (ADR-036 Update `file-modes-2026-12-22`).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let permissions = std::fs::Permissions::from_mode(volume_file_mode(mode));
            std::fs::set_permissions(&fs_path, permissions)
                .map_err(|e| StorageError::IoError(e.to_string()))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        Ok(FileHandle(path.as_bytes().to_vec()))
    }

    /// Written beside its place under a name of its own and moved there once
    /// it is whole.
    async fn write_new_file(
        &self,
        path: &str,
        mode: u32,
        bytes: bytes::Bytes,
    ) -> Result<(), StorageError> {
        let fs_path = self.resolve_path(path)?;
        let Some(dir) = fs_path.parent() else {
            return Err(StorageError::InvalidPath(path.to_string()));
        };
        let part = dir.join(format!(".{}.part", uuid::Uuid::new_v4()));
        let write = || -> std::io::Result<()> {
            std::fs::create_dir_all(dir)?;
            std::fs::write(&part, &bytes)?;
            // The mode as `create_file` keeps it.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let permissions = std::fs::Permissions::from_mode(volume_file_mode(mode));
                std::fs::set_permissions(&part, permissions)?;
            }
            #[cfg(not(unix))]
            let _ = mode;
            std::fs::rename(&part, &fs_path)
        };
        write().map_err(|e| {
            let _ = std::fs::remove_file(&part);
            StorageError::IoError(e.to_string())
        })
    }

    async fn delete_file(&self, path: &str) -> Result<(), StorageError> {
        let fs_path = self.resolve_path(path)?;
        std::fs::remove_file(&fs_path).map_err(|e| StorageError::IoError(e.to_string()))
    }

    async fn rename(&self, from: &str, to: &str) -> Result<(), StorageError> {
        let from_path = self.resolve_path(from)?;
        let to_path = self.resolve_path(to)?;
        std::fs::rename(from_path, to_path).map_err(|e| StorageError::IoError(e.to_string()))
    }

    async fn truncate(&self, path: &str, size: u64) -> Result<(), StorageError> {
        let fs_path = self.resolve_path(path)?;
        let file = File::options()
            .write(true)
            .open(&fs_path)
            .map_err(|e| StorageError::FileNotFound(e.to_string()))?;
        file.set_len(size)
            .map_err(|e| StorageError::IoError(e.to_string()))
    }

    async fn set_mode(&self, path: &str, mode: u32) -> Result<(), StorageError> {
        let fs_path = self.resolve_path(path)?;
        let metadata =
            std::fs::metadata(&fs_path).map_err(|e| StorageError::FileNotFound(e.to_string()))?;
        if metadata.is_dir() {
            return Err(StorageError::IsDirectory(path.to_string()));
        }
        // The file keeps its new mode as one of git's two (ADR-036 Update
        // `file-modes-2026-12-22`, M5).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let permissions = std::fs::Permissions::from_mode(volume_file_mode(mode));
            std::fs::set_permissions(&fs_path, permissions)
                .map_err(|e| StorageError::IoError(e.to_string()))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `truncate` cuts a file below its length and extends it with zero
    /// bytes beyond it, as an `O_TRUNC` open or `truncate(2)` through a
    /// mount of a host-path volume asks.
    #[tokio::test]
    async fn truncate_cuts_and_extends_a_file_on_the_host() {
        let root = tempfile::tempdir().expect("scratch root");
        std::fs::write(root.path().join("f"), b"0123456789").expect("fixture");
        let provider = LocalHostStorageProvider::new(root.path()).expect("provider");

        provider.truncate("/f", 3).await.expect("truncate to 3");
        assert_eq!(std::fs::read(root.path().join("f")).unwrap(), b"012");

        provider.truncate("/f", 5).await.expect("truncate to 5");
        assert_eq!(std::fs::read(root.path().join("f")).unwrap(), b"012\0\0");
    }

    /// `delete_directory` answers `NotFound` for a directory that is not
    /// under the volumes' root, and an I/O error while there is no root.
    #[tokio::test]
    async fn delete_directory_answers_by_the_volumes_root() {
        let scratch = tempfile::tempdir().expect("scratch root");
        let provider = LocalHostStorageProvider::new(scratch.path()).expect("provider");
        let path = "/aegis/volumes/tenant/volume";
        provider.create_directory(path).await.expect("create");
        let (root, away) = (scratch.path().join("aegis"), scratch.path().join("away"));

        std::fs::rename(&root, &away).unwrap();
        let answer = provider.delete_directory(path).await;
        assert!(
            matches!(answer, Err(StorageError::IoError(_))),
            "without the root: {answer:?}"
        );

        std::fs::rename(&away, &root).unwrap();
        provider.delete_directory(path).await.expect("delete");
        let answer = provider.delete_directory(path).await;
        assert!(
            matches!(answer, Err(StorageError::NotFound(_))),
            "once it is deleted: {answer:?}"
        );
    }

    /// The provider's own root is not a directory to delete: `/` and an
    /// empty path are refused, and what lies under the root stays
    /// (aegis-architecture ITEM-623).
    #[tokio::test]
    async fn delete_directory_of_the_root_is_refused() {
        let scratch = tempfile::tempdir().expect("scratch root");
        let provider = LocalHostStorageProvider::new(scratch.path()).expect("provider");
        let volume = scratch.path().join("aegis/volumes/tenant/volume");
        std::fs::create_dir_all(&volume).expect("fixture");
        std::fs::write(scratch.path().join("kept.txt"), b"kept").expect("fixture");

        for path in ["/", ""] {
            let answer = provider.delete_directory(path).await;
            assert!(
                matches!(answer, Err(StorageError::InvalidPath(_))),
                "delete of {path:?}: {answer:?}"
            );
        }
        assert!(
            scratch.path().join("kept.txt").exists(),
            "a file under the root was removed"
        );
        assert!(volume.is_dir(), "a directory under the root was removed");
    }

    /// ITEM-1516: a path that would leave the provider's root, by a `..`
    /// segment in any spelling or a backslash, is refused, and nothing
    /// outside the root is read or removed.
    #[tokio::test]
    async fn a_path_out_of_the_root_is_refused() {
        let scratch = tempfile::tempdir().expect("scratch");
        std::fs::write(scratch.path().join("secret.txt"), b"other tenant").expect("fixture");
        let provider =
            LocalHostStorageProvider::new(scratch.path().join("volume")).expect("provider");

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
            scratch.path().join("secret.txt").exists(),
            "a file outside the root was removed"
        );
    }

    /// ITEM-1418: a file is created on the host with the mode it is created
    /// with, held to git's two, and `stat` reports a file's mode as one of
    /// the two and a directory's as 0755, whatever the host holds (ADR-036
    /// Update `file-modes-2026-12-22`, M2 and M3).
    #[cfg(unix)]
    #[tokio::test]
    async fn create_file_keeps_its_mode_and_stat_reports_it() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().expect("scratch root");
        let provider = LocalHostStorageProvider::new(root.path()).expect("provider");

        provider
            .create_file("/run.sh", 0o100755)
            .await
            .expect("create run.sh");
        provider
            .create_file("/README", 0o644)
            .await
            .expect("create README");
        let host_mode = |name: &str| {
            std::fs::metadata(root.path().join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        assert_eq!((host_mode("run.sh"), host_mode("README")), (0o755, 0o644));
        assert_eq!(provider.stat("/run.sh").await.unwrap().mode, 0o755);
        assert_eq!(provider.stat("/README").await.unwrap().mode, 0o644);

        std::fs::set_permissions(
            root.path().join("README"),
            std::fs::Permissions::from_mode(0o664),
        )
        .unwrap();
        assert_eq!(provider.stat("/README").await.unwrap().mode, 0o644);
        assert_eq!(provider.stat("/").await.unwrap().mode, 0o755);
    }

    /// zaru ITEM-1781: a new file is on the host whole, with its mode and its
    /// parent directories, or not at all.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_new_file_is_there_whole_or_not_at_all() {
        let root = tempfile::tempdir().expect("scratch root");
        let provider = LocalHostStorageProvider::new(root.path()).expect("provider");
        let echo = bytes::Bytes::from_static(b"echo hi\n");

        provider
            .write_new_file("/bin/run.sh", 0o100755, echo.clone())
            .await
            .expect("write run.sh");
        assert_eq!(
            std::fs::read(root.path().join("bin/run.sh")).unwrap(),
            b"echo hi\n"
        );
        assert_eq!(provider.stat("/bin/run.sh").await.unwrap().mode, 0o755);

        // A directory stands where the file would go: it is refused, and
        // nothing of it is left beside.
        std::fs::create_dir_all(root.path().join("taken/inside")).unwrap();
        provider
            .write_new_file("/taken", 0o644, echo)
            .await
            .expect_err("a file over a directory");
        let mut left: Vec<String> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["bin", "taken"]);
    }

    /// ITEM-1418: `set_mode` keeps a file's new mode on the host, held to
    /// git's two, and `stat` reports it (ADR-036 Update
    /// `file-modes-2026-12-22`, M5).
    #[cfg(unix)]
    #[tokio::test]
    async fn set_mode_keeps_the_files_new_mode() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().expect("scratch root");
        let provider = LocalHostStorageProvider::new(root.path()).expect("provider");
        let path = "/run.sh";
        provider.create_file(path, 0o644).await.expect("create");

        provider.set_mode(path, 0o755).await.expect("chmod");
        let host_mode = std::fs::metadata(root.path().join("run.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(host_mode, 0o755);
        assert_eq!(provider.stat(path).await.unwrap().mode, 0o755);

        provider.set_mode(path, 0o644).await.expect("chmod");
        assert_eq!(provider.stat(path).await.unwrap().mode, 0o644);
    }
}

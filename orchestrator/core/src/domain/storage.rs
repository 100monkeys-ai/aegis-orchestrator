// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Storage Provider Trait - Anti-Corruption Layer for SeaweedFS
//!
//! Provides abstraction over storage backend (SeaweedFS) to isolate
//! domain from external technology choices. Enables testing with mocks
//! and potential future migration to different storage systems.
//!
//! Follows DDD Anti-Corruption Layer pattern from AGENTS.md.
//!
//! Extended with POSIX file operations per ADR-036 for NFS Server Gateway.
//!
//! # Architecture
//!
//! - **Layer:** Domain Layer
//! - **Purpose:** Implements internal responsibilities for storage

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::domain::write_back::UploadedChunk;

/// Opaque file handle for POSIX operations
///
/// Represents an open file. The internal structure is provider-specific.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct FileHandle(pub Vec<u8>);

/// File open mode
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum OpenMode {
    /// Read-only access
    ReadOnly,
    /// Write-only access
    WriteOnly,
    /// Read-write access
    ReadWrite,
    /// Create new file (with write access)
    Create,
}

/// File type for directory entries and attributes
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum FileType {
    /// Regular file
    File,
    /// Directory
    Directory,
    /// Symbolic link
    Symlink,
}

/// Refuse a storage path any `/`-separated segment of which a backend could
/// read as other than a plain name: `.` or `..` in any spelling (`%2e` for a
/// dot, which a URL parser reads as one), a backslash (a separator in an http
/// URL and on Windows), or a control character. Every storage provider checks
/// the path it is handed with this before the path reaches its backend, so no
/// path climbs out of the volume it was routed under (ITEM-1516).
pub fn check_plain_storage_path(path: &str) -> Result<(), StorageError> {
    if path.contains('\\')
        || path.chars().any(char::is_control)
        || path
            .split('/')
            .any(crate::domain::path_sanitizer::is_dot_segment)
    {
        return Err(StorageError::InvalidPath(format!(
            "{} is not a plain storage path",
            path.escape_debug()
        )));
    }
    Ok(())
}

/// POSIX file attributes
///
/// Represents file metadata returned by stat() operations.
/// Used by NFS server to provide file information to clients.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileAttributes {
    /// File type (file, directory, symlink)
    pub file_type: FileType,
    /// File size in bytes
    pub size: u64,
    /// Last modification time (Unix timestamp)
    pub mtime: i64,
    /// Last access time (Unix timestamp)
    pub atime: i64,
    /// Creation time (Unix timestamp)
    pub ctime: i64,
    /// POSIX permissions: a file's is one of git's two (see
    /// [`volume_file_mode`]), a directory's 0o755
    /// Note: Overridden by UID/GID squashing in NFS gateway
    pub mode: u32,
    /// User ID (overridden by container UID in NFS gateway)
    pub uid: u32,
    /// Group ID (overridden by container GID in NFS gateway)
    pub gid: u32,
    /// Hard link count
    pub nlink: u32,
}

/// A volume file its owner may execute: git's 100755 (ADR-036 Update
/// `file-modes-2026-12-22`, M1).
pub const EXECUTABLE_FILE_MODE: u32 = 0o755;

/// Every other volume file: git's 100644 (ADR-036 Update
/// `file-modes-2026-12-22`, M1).
pub const REGULAR_FILE_MODE: u32 = 0o644;

/// The one of git's two file modes that `mode` stands for, as a volume file
/// keeps it: [`EXECUTABLE_FILE_MODE`] when `mode` lets the owner execute,
/// else [`REGULAR_FILE_MODE`]. No other bit is ever kept: no setuid, setgid
/// or sticky bit, no type bits, and nothing group or other may write. A
/// create's mode and a stored one both read through this (ADR-036 Update
/// `file-modes-2026-12-22`, M1 to M3).
pub fn volume_file_mode(mode: u32) -> u32 {
    if mode & 0o100 != 0 {
        EXECUTABLE_FILE_MODE
    } else {
        REGULAR_FILE_MODE
    }
}

/// The mode a `chmod` of a volume file may set: [`EXECUTABLE_FILE_MODE`] or
/// [`REGULAR_FILE_MODE`] exactly, its file type bits aside. Any other mode is
/// `None`, and the change is refused, never answered with success and left
/// undone (ADR-036 Update `file-modes-2026-12-22`, M5).
pub fn settable_file_mode(mode: u32) -> Option<u32> {
    match mode & 0o7777 {
        EXECUTABLE_FILE_MODE => Some(EXECUTABLE_FILE_MODE),
        REGULAR_FILE_MODE => Some(REGULAR_FILE_MODE),
        _ => None,
    }
}

/// Directory entry
///
/// Represents a single entry in directory listing (readdir).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirEntry {
    /// File/directory name (not including path)
    pub name: String,
    /// File type
    pub file_type: FileType,
}

/// Storage provider trait abstracting SeaweedFS operations
///
/// This trait defines the interface for interacting with the distributed
/// storage backend (SeaweedFS). Implementations handle:
/// - Directory creation/deletion
/// - Quota enforcement
/// - Usage tracking
/// - Health monitoring
///
/// The trait isolates the domain layer from SeaweedFS-specific details,
/// allowing for easier testing and potential backend changes.
#[async_trait]
pub trait StorageProvider: Send + Sync {
    /// Create a directory in the storage backend
    ///
    /// # Arguments
    /// * `path` - Remote path (e.g., "/aegis/volumes/tenant-id/volume-id")
    ///
    /// # Returns
    /// * `Ok(())` if directory was created successfully
    /// * `Err(StorageError)` if creation failed
    async fn create_directory(&self, path: &str) -> Result<(), StorageError>;

    /// Delete a directory and all its contents
    ///
    /// # Arguments
    /// * `path` - Remote path to delete
    ///
    /// # Returns
    /// * `Ok(())` if directory was deleted successfully
    /// * `Err(StorageError)` if deletion failed
    async fn delete_directory(&self, path: &str) -> Result<(), StorageError>;

    /// Delete a directory only when it is empty (`rmdir`)
    ///
    /// The backend itself refuses a directory that holds anything, so a file
    /// written a moment before is never deleted with it. A backend that cannot
    /// refuse in the same act deletes nothing but the directory's own entry.
    ///
    /// # Arguments
    /// * `path` - Remote directory path
    ///
    /// # Returns
    /// * `Ok(())` if the directory was empty and is deleted
    /// * `Err(StorageError::NotEmpty)` if it holds anything, which stays
    /// * `Err(StorageError)` if deletion failed
    async fn delete_empty_directory(&self, path: &str) -> Result<(), StorageError> {
        let _ = path;
        Err(StorageError::Unknown(
            "deleting only an empty directory is not supported by this storage backend".to_string(),
        ))
    }

    /// Set storage quota for a directory
    ///
    /// # Arguments
    /// * `path` - Remote path
    /// * `bytes` - Maximum size in bytes
    ///
    /// # Returns
    /// * `Ok(())` if quota was set successfully
    /// * `Err(StorageError)` if quota setting failed
    async fn set_quota(&self, path: &str, bytes: u64) -> Result<(), StorageError>;

    /// Get current storage usage for a directory
    ///
    /// # Arguments
    /// * `path` - Remote path
    ///
    /// # Returns
    /// * `Ok(u64)` - Current usage in bytes
    /// * `Err(StorageError)` if it could not be measured, which is never
    ///   answered as 0 ([`StorageError::UsageUnreadable`])
    async fn get_usage(&self, path: &str) -> Result<u64, StorageError>;

    /// Check health of storage backend
    ///
    /// # Returns
    /// * `Ok(())` if storage backend is healthy
    /// * `Err(StorageError)` if health check failed
    async fn health_check(&self) -> Result<(), StorageError>;

    /// List directories under a path (optional, for debugging)
    ///
    /// # Arguments
    /// * `path` - Remote path to list
    ///
    /// # Returns
    /// * `Ok(Vec<String>)` - List of directory names
    /// * `Err(StorageError)` if listing failed
    async fn list_directories(&self, path: &str) -> Result<Vec<String>, StorageError> {
        // Default implementation returns empty list
        // Concrete implementations can override
        let _ = path; // Suppress unused warning
        Ok(Vec::new())
    }

    // --- POSIX File Operations (ADR-036) ---

    /// Open a file and return a handle
    ///
    /// # Arguments
    /// * `path` - Remote file path
    /// * `mode` - Open mode (ReadOnly, WriteOnly, ReadWrite, Create)
    ///
    /// # Returns
    /// * `Ok(FileHandle)` - Opaque file handle for subsequent operations
    /// * `Err(StorageError)` if open failed
    async fn open_file(&self, path: &str, mode: OpenMode) -> Result<FileHandle, StorageError>;

    /// Read data from file at specific offset
    ///
    /// # Arguments
    /// * `handle` - File handle from open_file
    /// * `offset` - Byte offset to start reading
    /// * `length` - Number of bytes to read
    ///
    /// # Returns
    /// * `Ok(Vec<u8>)` - Data read (may be shorter than length at EOF)
    /// * `Err(StorageError)` if read failed
    async fn read_at(
        &self,
        handle: &FileHandle,
        offset: u64,
        length: usize,
    ) -> Result<Vec<u8>, StorageError>;

    /// Write data to file at specific offset
    ///
    /// # Arguments
    /// * `handle` - File handle from open_file
    /// * `offset` - Byte offset to start writing
    /// * `data` - Data to write
    ///
    /// # Returns
    /// * `Ok(usize)` - Number of bytes written
    /// * `Err(StorageError)` if write failed
    async fn write_at(
        &self,
        handle: &FileHandle,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, StorageError>;

    /// Close file handle
    ///
    /// # Arguments
    /// * `handle` - File handle to close
    ///
    /// # Returns
    /// * `Ok(())` if closed successfully
    /// * `Err(StorageError)` if close failed
    async fn close_file(&self, handle: &FileHandle) -> Result<(), StorageError>;

    /// Get file attributes (stat)
    ///
    /// # Arguments
    /// * `path` - Remote file path
    ///
    /// # Returns
    /// * `Ok(FileAttributes)` - File metadata
    /// * `Err(StorageError)` if stat failed
    async fn stat(&self, path: &str) -> Result<FileAttributes, StorageError>;

    /// List directory contents (readdir)
    ///
    /// # Arguments
    /// * `path` - Remote directory path
    ///
    /// # Returns
    /// * `Ok(Vec<DirEntry>)` - All of the directory's entries, never a part
    /// * `Err(StorageError)` if readdir failed, or the directory is too long to
    ///   be listed whole ([`StorageError::TooManyEntries`])
    async fn readdir(&self, path: &str) -> Result<Vec<DirEntry>, StorageError>;

    /// Create a new file
    ///
    /// # Arguments
    /// * `path` - Remote file path
    /// * `mode` - The mode asked for. The file keeps it as one of git's two
    ///   ([`volume_file_mode`]) and `stat` reports it (ADR-036 Update
    ///   `file-modes-2026-12-22`, M2)
    ///
    /// # Returns
    /// * `Ok(FileHandle)` - Handle to newly created file
    /// * `Err(StorageError)` if create failed
    async fn create_file(&self, path: &str, mode: u32) -> Result<FileHandle, StorageError>;

    /// Write a file that is new, whole, with its mode, making its parent
    /// directories
    ///
    /// A file is at `path` only with all of `bytes`: a write that fails
    /// leaves none there. A backend that can do it in one call does.
    ///
    /// # Arguments
    /// * `path` - Remote file path
    /// * `mode` - The mode asked for, kept as [`Self::create_file`] keeps it
    /// * `bytes` - The file's whole content
    ///
    /// # Returns
    /// * `Ok(())` if the file holds all of `bytes`
    /// * `Err(StorageError)` if it could not be written
    async fn write_new_file(
        &self,
        path: &str,
        mode: u32,
        bytes: bytes::Bytes,
    ) -> Result<(), StorageError> {
        if let Some((parent, _)) = path.rsplit_once('/') {
            // A directory that already exists is answered as an error by some
            // providers; the file's creation says whether the path is usable.
            let _ = self.create_directory(parent).await;
        }
        let handle = self.create_file(path, mode).await?;
        let written = self.write_at(&handle, 0, &bytes).await;
        let _ = self.close_file(&handle).await;
        let whole = match written {
            Ok(written) if written == bytes.len() => Ok(()),
            Ok(written) => Err(StorageError::IoError(format!(
                "{written} of {} bytes were written",
                bytes.len()
            ))),
            Err(error) => Err(error),
        };
        if whole.is_err() {
            let _ = self.delete_file(path).await;
        }
        whole
    }

    /// Delete a file
    ///
    /// # Arguments
    /// * `path` - Remote file path
    ///
    /// # Returns
    /// * `Ok(())` if deleted successfully
    /// * `Err(StorageError)` if delete failed
    async fn delete_file(&self, path: &str) -> Result<(), StorageError>;

    /// Rename/move a file or directory
    ///
    /// # Arguments
    /// * `from` - Source path
    /// * `to` - Destination path
    ///
    /// # Returns
    /// * `Ok(())` if renamed successfully
    /// * `Err(StorageError)` if rename failed
    async fn rename(&self, from: &str, to: &str) -> Result<(), StorageError>;

    /// Set a file's length (truncate)
    ///
    /// A `size` below the file's length cuts it there; a `size` beyond it
    /// extends the file with zero bytes; a `size` equal to it leaves it as
    /// it is. POSIX `truncate(2)`, as a FUSE `setattr` with a size asks.
    ///
    /// # Arguments
    /// * `path` - Remote file path
    /// * `size` - The file's new length in bytes
    ///
    /// # Returns
    /// * `Ok(())` if the file now holds `size` bytes
    /// * `Err(StorageError)` if the backend cannot set the length
    async fn truncate(&self, path: &str, size: u64) -> Result<(), StorageError> {
        let _ = (path, size);
        Err(StorageError::Unknown(
            "truncate is not supported by this storage backend".to_string(),
        ))
    }

    /// Set a file's mode (`chmod`)
    ///
    /// The file keeps `mode` as one of git's two ([`volume_file_mode`]), and
    /// `stat` reports it after. AegisFSAL asks only for 0755 or 0644
    /// ([`settable_file_mode`]; ADR-036 Update `file-modes-2026-12-22`, M5).
    ///
    /// # Arguments
    /// * `path` - Remote file path
    /// * `mode` - The file's new mode
    ///
    /// # Returns
    /// * `Ok(())` if the file now keeps `mode`
    /// * `Err(StorageError)` if the backend cannot keep it
    async fn set_mode(&self, path: &str, mode: u32) -> Result<(), StorageError> {
        let _ = (path, mode);
        Err(StorageError::Unknown(
            "setting a file's mode is not supported by this storage backend".to_string(),
        ))
    }

    /// The folder on this host that holds the directory at `path`, for work
    /// that needs the files themselves (git in process)
    ///
    /// # Arguments
    /// * `path` - Remote directory path
    ///
    /// # Returns
    /// * `Ok(PathBuf)` if the directory is there
    /// * `Err(StorageError)` if it is not, or the backend keeps no directory
    ///   as a folder on this host
    async fn host_folder(&self, path: &str) -> Result<std::path::PathBuf, StorageError> {
        let _ = path;
        Err(StorageError::Unknown(
            "this storage backend keeps no folder on the host".to_string(),
        ))
    }

    /// Whether a new file at `path` can be stored in pieces, side by side,
    /// and made of them with one write ([`Self::store_piece`],
    /// [`Self::make_of_pieces`]).
    fn takes_pieces(&self, path: &str) -> bool {
        let _ = path;
        false
    }

    /// Store `data`, the bytes at `offset` of a file that is to be made at
    /// `path`. No file holds them yet.
    async fn store_piece(
        &self,
        path: &str,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<UploadedChunk, StorageError> {
        let _ = (path, offset, data);
        Err(StorageError::Unknown(
            "storing a file in pieces is not supported by this storage backend".to_string(),
        ))
    }

    /// Make the file at `path`, with `mode`, of `pieces`: whole, or not at
    /// all.
    async fn make_of_pieces(
        &self,
        path: &str,
        mode: u32,
        pieces: Vec<UploadedChunk>,
    ) -> Result<(), StorageError> {
        let _ = (path, mode, pieces);
        Err(StorageError::Unknown(
            "storing a file in pieces is not supported by this storage backend".to_string(),
        ))
    }
}

/// Storage errors
#[derive(Debug, Error, PartialEq)]
pub enum StorageError {
    #[error("Directory not found: {0}")]
    NotFound(String),

    #[error("Directory already exists: {0}")]
    AlreadyExists(String),

    /// A directory that only goes when it is empty holds something.
    #[error("Directory not empty: {0}")]
    NotEmpty(String),

    #[error("Quota exceeded: path={path}, limit={limit_bytes}, actual={actual_bytes}")]
    QuotaExceeded {
        path: String,
        limit_bytes: u64,
        actual_bytes: u64,
    },

    #[error("Permission denied: {0}")]
    PermissionDenied(String),

    #[error("Network error: {0}")]
    Network(String),

    #[error("Timeout while communicating with storage backend")]
    Timeout,

    #[error("Backend unavailable: {0}")]
    Unavailable(String),

    #[error("Invalid path: {0}")]
    InvalidPath(String),

    #[error("File not found: {0}")]
    FileNotFound(String),

    /// A path opened for reading as a file is a directory.
    #[error("Is a directory: {0}")]
    IsDirectory(String),

    /// A directory holds more entries than one listing may, the number it
    /// carries. It is refused, never listed in part.
    #[error("Directory too long to list: it holds more than {0} entries; keep them in several directories")]
    TooManyEntries(usize),

    #[error("IO error: {0}")]
    IoError(String),

    #[error("Serialization error: {0}")]
    Serialization(String),

    #[error("Unknown storage error: {0}")]
    Unknown(String),

    /// A directory's usage could not be read from the backend (a backend
    /// error, a page that could not be read, a bound of the walk reached).
    /// Never read as zero: the caller reports the usage as unknown, and a
    /// write held to the quota is refused with this sentence. The cause is
    /// carried for the server's log, not the sentence.
    #[error("{}", USAGE_UNREADABLE)]
    UsageUnreadable(String),
}

/// The sentence a write held to its volume's quota is refused with when the
/// volume's usage could not be read.
pub const USAGE_UNREADABLE: &str = "The volume's usage could not be read; try again.";

impl From<reqwest::Error> for StorageError {
    fn from(err: reqwest::Error) -> Self {
        if err.is_timeout() {
            StorageError::Timeout
        } else if err.is_connect() {
            StorageError::Network(err.to_string())
        } else {
            StorageError::Unknown(err.to_string())
        }
    }
}

impl From<serde_json::Error> for StorageError {
    fn from(err: serde_json::Error) -> Self {
        StorageError::Serialization(err.to_string())
    }
}

impl From<std::io::Error> for StorageError {
    fn from(err: std::io::Error) -> Self {
        StorageError::IoError(err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Test storage provider for exercising trait behavior.
    pub struct TestStorageProvider {
        pub directories: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, u64>>>,
        pub quotas: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, u64>>>,
    }

    impl TestStorageProvider {
        pub fn new() -> Self {
            Self {
                directories: std::sync::Arc::new(std::sync::Mutex::new(
                    std::collections::HashMap::new(),
                )),
                quotas: std::sync::Arc::new(
                    std::sync::Mutex::new(std::collections::HashMap::new()),
                ),
            }
        }
    }

    #[async_trait]
    impl StorageProvider for TestStorageProvider {
        async fn create_directory(&self, path: &str) -> Result<(), StorageError> {
            let mut dirs = self.directories.lock().unwrap();
            if dirs.contains_key(path) {
                return Err(StorageError::AlreadyExists(path.to_string()));
            }
            dirs.insert(path.to_string(), 0);
            Ok(())
        }

        async fn delete_directory(&self, path: &str) -> Result<(), StorageError> {
            let mut dirs = self.directories.lock().unwrap();
            if !dirs.contains_key(path) {
                return Err(StorageError::NotFound(path.to_string()));
            }
            dirs.remove(path);
            let mut quotas = self.quotas.lock().unwrap();
            quotas.remove(path);
            Ok(())
        }

        async fn set_quota(&self, path: &str, bytes: u64) -> Result<(), StorageError> {
            let dirs = self.directories.lock().unwrap();
            if !dirs.contains_key(path) {
                return Err(StorageError::NotFound(path.to_string()));
            }
            let mut quotas = self.quotas.lock().unwrap();
            quotas.insert(path.to_string(), bytes);
            Ok(())
        }

        async fn rename(&self, _from_path: &str, _to_path: &str) -> Result<(), StorageError> {
            Ok(())
        }

        async fn get_usage(&self, path: &str) -> Result<u64, StorageError> {
            let dirs = self.directories.lock().unwrap();
            dirs.get(path)
                .copied()
                .ok_or_else(|| StorageError::NotFound(path.to_string()))
        }

        async fn health_check(&self) -> Result<(), StorageError> {
            Ok(())
        }

        async fn list_directories(&self, _path: &str) -> Result<Vec<String>, StorageError> {
            let dirs = self.directories.lock().unwrap();
            Ok(dirs.keys().cloned().collect())
        }

        // POSIX file operations (ADR-036)
        async fn open_file(
            &self,
            _path: &str,
            _mode: OpenMode,
        ) -> Result<FileHandle, StorageError> {
            Ok(FileHandle(b"test-handle".to_vec()))
        }

        async fn read_at(
            &self,
            _handle: &FileHandle,
            _offset: u64,
            length: usize,
        ) -> Result<Vec<u8>, StorageError> {
            Ok(vec![0u8; length])
        }

        async fn write_at(
            &self,
            _handle: &FileHandle,
            _offset: u64,
            data: &[u8],
        ) -> Result<usize, StorageError> {
            Ok(data.len())
        }

        async fn close_file(&self, _handle: &FileHandle) -> Result<(), StorageError> {
            Ok(())
        }

        async fn stat(&self, _path: &str) -> Result<FileAttributes, StorageError> {
            Ok(FileAttributes {
                file_type: FileType::File,
                size: 0,
                mode: 0o644,
                uid: 1000,
                gid: 1000,
                atime: 0,
                mtime: 0,
                ctime: 0,
                nlink: 1,
            })
        }

        async fn readdir(&self, _path: &str) -> Result<Vec<DirEntry>, StorageError> {
            Ok(vec![])
        }

        async fn create_file(&self, path: &str, _mode: u32) -> Result<FileHandle, StorageError> {
            Ok(FileHandle(format!("test-handle-{path}").into_bytes()))
        }

        async fn delete_file(&self, _path: &str) -> Result<(), StorageError> {
            Ok(())
        }
    }

    /// ITEM-1418: a volume file keeps exactly git's two modes (ADR-036
    /// Update `file-modes-2026-12-22`, M1): one its owner may execute is
    /// 0755, any other 0644, with no setuid, setgid or sticky bit, no type
    /// bits, and nothing group or other may write.
    #[test]
    fn a_volume_files_mode_is_one_of_gits_two() {
        for (asked, kept) in [
            (0o755, 0o755),
            (0o644, 0o644),
            (0o100755, 0o755),
            (0o100644, 0o644),
            (0o777, 0o755),
            (0o775, 0o755),
            (0o700, 0o755),
            (0o4755, 0o755),
            (0o666, 0o644),
            (0o660, 0o644),
            (0o600, 0o644),
            (0o1644, 0o644),
            (0, 0o644),
        ] {
            assert_eq!(volume_file_mode(asked), kept, "mode {asked:o}");
        }
        assert_eq!((EXECUTABLE_FILE_MODE, REGULAR_FILE_MODE), (0o755, 0o644));
    }

    /// ITEM-1418: a `chmod` of a volume file sets 0755 or 0644 exactly, its
    /// file type bits aside, and no other mode (ADR-036 Update
    /// `file-modes-2026-12-22`, M5).
    #[test]
    fn only_gits_two_modes_may_be_set() {
        for (asked, set) in [
            (0o755, Some(0o755)),
            (0o644, Some(0o644)),
            (0o100755, Some(0o755)),
            (0o100644, Some(0o644)),
            (0o700, None),
            (0o777, None),
            (0o775, None),
            (0o600, None),
            (0o664, None),
            (0o4755, None),
            (0o1644, None),
            (0, None),
        ] {
            assert_eq!(settable_file_mode(asked), set, "mode {asked:o}");
        }
    }

    #[tokio::test]
    async fn test_storage_provider() {
        let provider = TestStorageProvider::new();

        // Create directory
        provider.create_directory("/test/path").await.unwrap();

        // Verify it exists
        let usage = provider.get_usage("/test/path").await.unwrap();
        assert_eq!(usage, 0);

        // Set quota
        provider.set_quota("/test/path", 1000).await.unwrap();

        // List directories
        let dirs = provider.list_directories("/test").await.unwrap();
        assert!(dirs.contains(&"/test/path".to_string()));

        // Delete directory
        provider.delete_directory("/test/path").await.unwrap();

        // Verify it's gone
        assert!(provider.get_usage("/test/path").await.is_err());
    }

    #[tokio::test]
    async fn test_storage_provider_errors() {
        let provider = TestStorageProvider::new();

        // Try to delete non-existent directory
        let result = provider.delete_directory("/nonexistent").await;
        assert!(matches!(result, Err(StorageError::NotFound(_))));

        // Try to set quota on non-existent directory
        let result = provider.set_quota("/nonexistent", 1000).await;
        assert!(matches!(result, Err(StorageError::NotFound(_))));

        // Create directory
        provider.create_directory("/test/path").await.unwrap();

        // Try to create duplicate
        let result = provider.create_directory("/test/path").await;
        assert!(matches!(result, Err(StorageError::AlreadyExists(_))));
    }
}

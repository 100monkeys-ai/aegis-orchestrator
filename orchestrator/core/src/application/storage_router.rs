// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Storage Router
//!
//! Provides a composite `StorageProvider` that dispatches POSIX file operations
//! to the appropriate underlying backend based on the Volume configuration.
//!
//! By default, paths are expected to be formatted by `AegisFSAL` such that
//! the backend can determine the necessary context.
//! For example, SeaweedFS receives: `/aegis/volumes/{tenant_id}/{volume_id}/path/to/file`
//!
//! # Architecture
//!
//! - **Layer:** Application Layer
//! - **Purpose:** Implements internal responsibilities for dynamic multi-backend volume routing

use crate::domain::storage::{
    DirEntry, FileAttributes, FileHandle, OpenMode, StorageError, StorageProvider,
};
use crate::domain::write_back::UploadedChunk;
use crate::infrastructure::storage::{LocalHostStorageProvider, SealStorageProvider};
use async_trait::async_trait;
use std::sync::Arc;

pub struct StorageRouter {
    local_provider: Arc<LocalHostStorageProvider>,
    #[allow(dead_code)]
    seal_provider: Arc<SealStorageProvider>,
    default_provider: Arc<dyn StorageProvider>,
}

impl StorageRouter {
    pub fn new(
        default_provider: Arc<dyn StorageProvider>,
        local_provider: Arc<LocalHostStorageProvider>,
        seal_provider: Arc<SealStorageProvider>,
    ) -> Self {
        Self {
            default_provider,
            local_provider,
            seal_provider,
        }
    }

    fn provider_for_path(&self, path: &str) -> Result<Arc<dyn StorageProvider>, StorageError> {
        if path.starts_with("/aegis/seal/") || path.starts_with("aegis/seal/") {
            return Ok(self.seal_provider.clone());
        }
        if path.starts_with("/aegis/opendal/") || path.starts_with("aegis/opendal/") {
            return Ok(self.default_provider.clone());
        }
        if path.starts_with("/aegis/volumes/") || path.starts_with("aegis/volumes/") {
            return Ok(self.default_provider.clone());
        }
        if path.starts_with('/') {
            return Ok(self.local_provider.clone());
        }

        Err(StorageError::InvalidPath(format!(
            "storage router could not determine provider for path: {path}"
        )))
    }
}

#[async_trait]
impl StorageProvider for StorageRouter {
    async fn create_directory(&self, path: &str) -> Result<(), StorageError> {
        self.provider_for_path(path)?.create_directory(path).await
    }

    async fn delete_directory(&self, path: &str) -> Result<(), StorageError> {
        self.provider_for_path(path)?.delete_directory(path).await
    }

    async fn delete_empty_directory(&self, path: &str) -> Result<(), StorageError> {
        self.provider_for_path(path)?
            .delete_empty_directory(path)
            .await
    }

    async fn set_quota(&self, path: &str, bytes: u64) -> Result<(), StorageError> {
        self.provider_for_path(path)?.set_quota(path, bytes).await
    }

    async fn get_usage(&self, path: &str) -> Result<u64, StorageError> {
        self.provider_for_path(path)?.get_usage(path).await
    }

    async fn health_check(&self) -> Result<(), StorageError> {
        // Check default provider health.
        self.default_provider.health_check().await
    }

    async fn open_file(&self, path: &str, mode: OpenMode) -> Result<FileHandle, StorageError> {
        self.provider_for_path(path)?.open_file(path, mode).await
    }

    async fn read_at(
        &self,
        handle: &FileHandle,
        offset: u64,
        length: usize,
    ) -> Result<Vec<u8>, StorageError> {
        // Handle decoding gives the path back, so we resolve provider from that path
        let path = String::from_utf8(handle.0.clone())
            .map_err(|_| StorageError::InvalidPath("Invalid handle".into()))?;
        self.provider_for_path(&path)?
            .read_at(handle, offset, length)
            .await
    }

    async fn write_at(
        &self,
        handle: &FileHandle,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, StorageError> {
        let path = String::from_utf8(handle.0.clone())
            .map_err(|_| StorageError::InvalidPath("Invalid handle".into()))?;
        self.provider_for_path(&path)?
            .write_at(handle, offset, data)
            .await
    }

    async fn close_file(&self, handle: &FileHandle) -> Result<(), StorageError> {
        let path = String::from_utf8(handle.0.clone())
            .map_err(|_| StorageError::InvalidPath("Invalid handle".into()))?;
        self.provider_for_path(&path)?.close_file(handle).await
    }

    async fn stat(&self, path: &str) -> Result<FileAttributes, StorageError> {
        self.provider_for_path(path)?.stat(path).await
    }

    async fn readdir(&self, path: &str) -> Result<Vec<DirEntry>, StorageError> {
        self.provider_for_path(path)?.readdir(path).await
    }

    async fn create_file(&self, path: &str, mode: u32) -> Result<FileHandle, StorageError> {
        self.provider_for_path(path)?.create_file(path, mode).await
    }

    async fn write_new_file(
        &self,
        path: &str,
        mode: u32,
        bytes: bytes::Bytes,
    ) -> Result<(), StorageError> {
        self.provider_for_path(path)?
            .write_new_file(path, mode, bytes)
            .await
    }

    async fn truncate(&self, path: &str, size: u64) -> Result<(), StorageError> {
        self.provider_for_path(path)?.truncate(path, size).await
    }

    async fn set_mode(&self, path: &str, mode: u32) -> Result<(), StorageError> {
        self.provider_for_path(path)?.set_mode(path, mode).await
    }

    async fn host_folder(&self, path: &str) -> Result<std::path::PathBuf, StorageError> {
        self.provider_for_path(path)?.host_folder(path).await
    }

    fn takes_pieces(&self, path: &str) -> bool {
        self.provider_for_path(path)
            .is_ok_and(|provider| provider.takes_pieces(path))
    }

    async fn store_piece(
        &self,
        path: &str,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<UploadedChunk, StorageError> {
        self.provider_for_path(path)?
            .store_piece(path, offset, data)
            .await
    }

    async fn make_of_pieces(
        &self,
        path: &str,
        mode: u32,
        pieces: Vec<UploadedChunk>,
    ) -> Result<(), StorageError> {
        self.provider_for_path(path)?
            .make_of_pieces(path, mode, pieces)
            .await
    }

    async fn delete_file(&self, path: &str) -> Result<(), StorageError> {
        self.provider_for_path(path)?.delete_file(path).await
    }

    async fn rename(&self, from: &str, to: &str) -> Result<(), StorageError> {
        // Note: Renaming across different providers is highly discouraged and generally unsupported in standard POSIX.
        // We defer to the provider that owns the 'from' path which usually fails across filesystems.
        self.provider_for_path(from)?.rename(from, to).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::storage::TestStorageProvider;
    use std::sync::Arc;

    #[tokio::test]
    async fn test_storage_router_routing() {
        let default_provider = Arc::new(TestStorageProvider::new());
        // Since LocalHostStorageProvider relies on actual local path access, we bypass initializing failing path
        let local_provider = Arc::new(LocalHostStorageProvider::new("/tmp").unwrap());
        let seal_provider = Arc::new(SealStorageProvider::new());

        let router = StorageRouter::new(
            default_provider.clone(),
            local_provider.clone(),
            seal_provider.clone(),
        );

        // Default routing for standard AEGIS prefix
        assert!(Arc::ptr_eq(
            &router
                .provider_for_path("/aegis/volumes/my_tenant/my_vol/file.txt")
                .unwrap(),
            &(default_provider.clone() as Arc<dyn StorageProvider>)
        ));
        assert!(Arc::ptr_eq(
            &router
                .provider_for_path("aegis/volumes/my_tenant/my_vol/file.txt")
                .unwrap(),
            &(default_provider.clone() as Arc<dyn StorageProvider>)
        ));
        assert!(Arc::ptr_eq(
            &router
                .provider_for_path("/aegis/seal/node-1/vol-1/file.txt")
                .unwrap(),
            &(seal_provider.clone() as Arc<dyn StorageProvider>)
        ));

        // Path should route to local
        assert!(Arc::ptr_eq(
            &router.provider_for_path("/opt/data/some/path.txt").unwrap(),
            &(local_provider.clone() as Arc<dyn StorageProvider>)
        ));
    }

    /// zaru ITEM-1781: a new file reaches the provider that holds the path as
    /// that provider's own one write.
    #[tokio::test]
    async fn a_new_file_reaches_its_provider_as_one_write() {
        let path = "/aegis/volumes/tenant/volume/README.md";
        let mut filer = mockito::Server::new_async().await;
        let written = filer
            .mock("PUT", path)
            .match_query(mockito::Matcher::Exact("mode=644".into()))
            .match_body(mockito::Matcher::Exact("read me".into()))
            .with_status(201)
            .expect(1)
            .create_async()
            .await;
        let router = StorageRouter::new(
            Arc::new(crate::infrastructure::storage::SeaweedFSAdapter::new(
                filer.url(),
            )),
            Arc::new(LocalHostStorageProvider::new("/tmp").unwrap()),
            Arc::new(SealStorageProvider::new()),
        );

        router
            .write_new_file(path, 0o644, bytes::Bytes::from_static(b"read me"))
            .await
            .expect("write README.md");
        written.assert_async().await;
    }

    /// ITEM-567: a file is stored in pieces where the provider that holds its
    /// path takes them.
    #[tokio::test]
    async fn pieces_go_to_the_provider_that_holds_the_path() {
        let filer = crate::infrastructure::storage::SeaweedFSAdapter::new("http://filer:8888");
        let router = StorageRouter::new(
            Arc::new(filer),
            Arc::new(LocalHostStorageProvider::new("/tmp").unwrap()),
            Arc::new(SealStorageProvider::new()),
        );
        assert!(router.takes_pieces("/aegis/volumes/t/v/0.tar"));
        assert!(!router.takes_pieces("/opt/data/0.tar"));
    }

    /// ITEM-646: the removal of an empty folder reaches the provider that
    /// holds the path, and its refusal comes back.
    #[tokio::test]
    async fn an_empty_folders_removal_reaches_the_provider_that_holds_it() {
        let root = tempfile::tempdir().expect("scratch root");
        let router = StorageRouter::new(
            Arc::new(TestStorageProvider::new()),
            Arc::new(LocalHostStorageProvider::new(root.path()).unwrap()),
            Arc::new(SealStorageProvider::new()),
        );
        router.create_file("/d/f", 0o644).await.unwrap();

        let answer = router.delete_empty_directory("/d").await;
        assert_eq!(answer, Err(StorageError::NotEmpty("/d".to_string())));
        router.delete_file("/d/f").await.unwrap();
        router.delete_empty_directory("/d").await.unwrap();
        assert!(!root.path().join("d").exists());
    }

    /// ITEM-1418: a `chmod` reaches the provider that holds the path
    /// (ADR-036 Update `file-modes-2026-12-22`, M5).
    #[cfg(unix)]
    #[tokio::test]
    async fn set_mode_reaches_the_provider_that_holds_the_path() {
        let root = tempfile::tempdir().expect("scratch root");
        let router = StorageRouter::new(
            Arc::new(TestStorageProvider::new()),
            Arc::new(LocalHostStorageProvider::new(root.path()).unwrap()),
            Arc::new(SealStorageProvider::new()),
        );
        router.create_file("/run.sh", 0o644).await.unwrap();

        router.set_mode("/run.sh", 0o755).await.unwrap();
        assert_eq!(router.stat("/run.sh").await.unwrap().mode, 0o755);
    }
}

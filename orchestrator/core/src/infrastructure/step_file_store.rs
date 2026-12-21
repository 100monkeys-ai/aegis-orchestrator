// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0

//! Where a step's cache entries and run artifacts are kept: a tenant's
//! persistent AEGIS volume, `ci-cache` or `run-artifacts`, made through the
//! volume service on first use and written through the node's storage
//! provider (AEGIS ADR-050, Update of 2026-12-21, E7 item 6, E8 item 3).

use crate::application::step_files::{StepFileStore, ARTIFACTS_VOLUME, CACHE_VOLUME};
use crate::application::volume_manager::VolumeService;
use crate::domain::storage::{OpenMode, StorageProvider};
use crate::domain::tenant::TenantId;
use crate::domain::volume::{StorageClass, Volume, VolumeBackend, VolumeId, VolumeOwnership};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The owner every step-file volume is made under.
pub const STEP_FILES_OWNER: &str = "aegis:ci";

/// How much is written or read at a time.
const CHUNK: usize = 4 * 1024 * 1024;

/// [`StepFileStore`] over the volume service and the storage provider.
pub struct VolumeStepFileStore {
    volumes: Arc<dyn VolumeService>,
    storage: Arc<dyn StorageProvider>,
    cache_limit_mb: u64,
    artifacts_limit_mb: u64,
    /// Each tenant's volumes, found or made once, so two steps never make
    /// two volumes of one name.
    known: tokio::sync::Mutex<HashMap<(String, &'static str), VolumeId>>,
}

impl VolumeStepFileStore {
    pub fn new(
        volumes: Arc<dyn VolumeService>,
        storage: Arc<dyn StorageProvider>,
        cache_limit_bytes: u64,
    ) -> Self {
        Self {
            volumes,
            storage,
            // Eviction runs after a save, so the volume holds the limit and
            // one more save.
            cache_limit_mb: (cache_limit_bytes / (1024 * 1024)).max(1) * 2,
            artifacts_limit_mb: 50 * 1024,
            known: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    fn volume_name(volume: &str) -> Result<&'static str, String> {
        match volume {
            CACHE_VOLUME => Ok(CACHE_VOLUME),
            ARTIFACTS_VOLUME => Ok(ARTIFACTS_VOLUME),
            other => Err(format!("'{other}' is not a step-file volume")),
        }
    }

    async fn volume(&self, tenant: &TenantId, volume: &str) -> Result<Volume, String> {
        let name = Self::volume_name(volume)?;
        let mut known = self.known.lock().await;
        let slot = (tenant.as_str().to_string(), name);
        if let Some(id) = known.get(&slot) {
            return self
                .volumes
                .get_volume(*id)
                .await
                .map_err(|e| e.to_string());
        }
        let owned = self
            .volumes
            .list_volumes_by_tenant(tenant.clone())
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|v| {
                v.name == name
                    && matches!(&v.ownership, VolumeOwnership::Persistent { owner } if owner == STEP_FILES_OWNER)
            });
        let volume = match owned {
            Some(volume) => volume,
            None => {
                let limit = if name == CACHE_VOLUME {
                    self.cache_limit_mb
                } else {
                    self.artifacts_limit_mb
                };
                let id = self
                    .volumes
                    .create_volume(
                        name.to_string(),
                        tenant.clone(),
                        StorageClass::Persistent,
                        limit,
                        VolumeOwnership::Persistent {
                            owner: STEP_FILES_OWNER.to_string(),
                        },
                    )
                    .await
                    .map_err(|e| format!("the tenant's {name} volume could not be made: {e}"))?;
                self.volumes
                    .get_volume(id)
                    .await
                    .map_err(|e| e.to_string())?
            }
        };
        known.insert(slot, volume.id);
        Ok(volume)
    }

    /// `rel`'s path in the storage provider, as the file service writes it.
    fn path_in(volume: &Volume, rel: &str) -> Result<String, String> {
        if rel
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..")
        {
            return Err(format!("'{rel}' is not a path in a volume"));
        }
        match &volume.backend {
            VolumeBackend::HostPath { path } => Ok(path.join(rel).to_string_lossy().to_string()),
            VolumeBackend::SeaweedFS { remote_path, .. } => Ok(format!("{remote_path}/{rel}")),
            VolumeBackend::OpenDal { .. } => Ok(format!(
                "/aegis/opendal/volumes/{}/{}/{rel}",
                volume.tenant_id, volume.id
            )),
            VolumeBackend::Seal { .. } => {
                Err("a step's cache and artifacts need the node's own storage".to_string())
            }
        }
    }

    async fn make_parents(&self, path: &str) {
        let mut so_far = String::new();
        let parts: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
        for part in &parts[..parts.len().saturating_sub(1)] {
            so_far.push('/');
            so_far.push_str(part);
            // Already there is not a failure; a real one shows at create_file.
            let _ = self.storage.create_directory(&so_far).await;
        }
    }
}

#[async_trait::async_trait]
impl StepFileStore for VolumeStepFileStore {
    async fn put(
        &self,
        tenant: &TenantId,
        volume: &str,
        rel: &str,
        local: &Path,
    ) -> Result<u64, String> {
        let volume = self.volume(tenant, volume).await?;
        let path = Self::path_in(&volume, rel)?;
        self.make_parents(&path).await;
        let handle = self
            .storage
            .create_file(&path, 0o644)
            .await
            .map_err(|e| e.to_string())?;
        let mut file = tokio::fs::File::open(local)
            .await
            .map_err(|e| e.to_string());
        let mut offset = 0u64;
        let mut buffer = vec![0u8; CHUNK];
        let written: Result<(), String> = async {
            let file = file.as_mut().map_err(|e| e.clone())?;
            loop {
                let read = file.read(&mut buffer).await.map_err(|e| e.to_string())?;
                if read == 0 {
                    return Ok(());
                }
                let mut done = 0;
                while done < read {
                    let n = self
                        .storage
                        .write_at(&handle, offset, &buffer[done..read])
                        .await
                        .map_err(|e| e.to_string())?;
                    if n == 0 {
                        return Err("the store took no bytes".to_string());
                    }
                    done += n;
                    offset += n as u64;
                }
            }
        }
        .await;
        let _ = self.storage.close_file(&handle).await;
        written?;
        Ok(offset)
    }

    async fn get(
        &self,
        tenant: &TenantId,
        volume: &str,
        rel: &str,
        local: &Path,
    ) -> Result<(), String> {
        let volume = self.volume(tenant, volume).await?;
        let path = Self::path_in(&volume, rel)?;
        let handle = self
            .storage
            .open_file(&path, OpenMode::ReadOnly)
            .await
            .map_err(|e| e.to_string())?;
        let read: Result<(), String> = async {
            let mut out = tokio::fs::File::create(local)
                .await
                .map_err(|e| e.to_string())?;
            let mut offset = 0u64;
            loop {
                let data = self
                    .storage
                    .read_at(&handle, offset, CHUNK)
                    .await
                    .map_err(|e| e.to_string())?;
                if data.is_empty() {
                    break;
                }
                out.write_all(&data).await.map_err(|e| e.to_string())?;
                offset += data.len() as u64;
            }
            out.flush().await.map_err(|e| e.to_string())
        }
        .await;
        let _ = self.storage.close_file(&handle).await;
        read
    }

    async fn remove(&self, tenant: &TenantId, volume: &str, rel: &str) -> Result<(), String> {
        let volume = self.volume(tenant, volume).await?;
        let path = Self::path_in(&volume, rel)?;
        // A kept directory holds archives only, never directories.
        if let Ok(entries) = self.storage.readdir(&path).await {
            for entry in entries {
                if entry.name == "." || entry.name == ".." {
                    continue;
                }
                self.storage
                    .delete_file(&format!("{path}/{}", entry.name))
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        match self.storage.delete_directory(&path).await {
            Ok(()) => Ok(()),
            Err(crate::domain::storage::StorageError::NotFound(_)) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_outside_its_volume_is_refused() {
        let volume = Volume::new(
            CACHE_VOLUME.to_string(),
            TenantId::new("u-alice").unwrap(),
            StorageClass::Persistent,
            VolumeBackend::SeaweedFS {
                filer_endpoint: crate::domain::volume::FilerEndpoint::new("http://filer").unwrap(),
                remote_path: "/aegis/volumes/u-alice/v".into(),
            },
            1024,
            VolumeOwnership::Persistent {
                owner: STEP_FILES_OWNER.to_string(),
            },
        )
        .unwrap();
        assert_eq!(
            VolumeStepFileStore::path_in(&volume, "entries/x/0.tar").unwrap(),
            "/aegis/volumes/u-alice/v/entries/x/0.tar"
        );
        for rel in ["../x", "entries//x", "/x", "entries/./x"] {
            assert!(VolumeStepFileStore::path_in(&volume, rel).is_err(), "{rel}");
        }
    }
}

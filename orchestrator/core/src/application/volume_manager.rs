// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Volume Manager Application Service (BC-7, ADR-032)
//!
//! Orchestrates the full lifecycle of `Volume` aggregates: creation, mounting,
//! detachment, deletion, and periodic garbage-collection of expired ephemeral
//! volumes.
//!
//! ## Orchestrator Proxy Pattern
//!
//! The volume manager follows the same Orchestrator Proxy Pattern established
//! for MCP tool routing (ADR-033). Agent containers **never** access storage
//! directly — all I/O flows through the NFS Server Gateway, which in turn calls
//! the `StorageProvider` abstraction over SeaweedFS (ADR-032).
//!
//! ## Storage Classes
//!
//! | Class | Lifecycle | NFS mount |
//! |-------|-----------|---------------------|
//! | `Ephemeral` | TTL-based; GC runs on schedule | Unmounted on execution end |
//! | `Persistent` | Manual deletion only | Re-mounted by name |
//!
//! ## Usage
//!
//! Inject `Arc<dyn VolumeService>` wherever volumes need to be provisioned.
//! The concrete implementation is `VolumeServiceImpl` below.
//!
//! See ADR-032 (Unified Storage via SeaweedFS), ADR-036 (NFS Gateway),
//! AGENTS.md §BC-7 Storage Gateway.

use crate::domain::agent::{TenantHostPaths, VolumeSpec};
use crate::domain::events::VolumeEvent;
use crate::domain::execution::{ExecutionError, ExecutionId};
use crate::domain::iam::ZaruTier;
use crate::domain::repository::VolumeRepository;
use crate::domain::runtime::InstanceId;
use crate::domain::storage::{StorageError, StorageProvider};
use crate::domain::volume::{
    AccessMode, FilerEndpoint, StorageClass, TenantId, Volume, VolumeBackend, VolumeId,
    VolumeMount, VolumeOwnership,
};
use crate::domain::volume_mount::{DeleteStart, VolumeHeld, VolumeMountRepository};
use crate::infrastructure::event_bus::EventBus;
use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::Utc;
use std::path::PathBuf;
use std::sync::Arc;
use tracing::{debug, error, info, warn};

// ============================================================================
// Commands
// ============================================================================

/// Command to create a user-owned persistent volume (Gap 079-2)
pub struct CreateUserVolumeCommand {
    pub tenant_id: TenantId,
    pub owner_user_id: String,
    pub label: String,
    pub size_limit_bytes: u64,
    pub zaru_tier: ZaruTier,
}

// ============================================================================
// Service Trait
// ============================================================================

/// What became of a volume that was asked to be deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeDeletion {
    /// Its files are removed.
    Deleted,
    /// Its files are not removed yet: it stays in `VolumeStatus::Deleting`,
    /// and [`VolumeService::cleanup_expired_volumes`] finishes it.
    Owed,
}

impl VolumeDeletion {
    /// The body the REST route and the tool answer a delete with.
    pub fn answer(self) -> serde_json::Value {
        match self {
            Self::Deleted => serde_json::json!({"success": true}),
            Self::Owed => serde_json::json!({
                "success": true,
                "status": "deleting",
                "message": "The volume is being deleted.",
            }),
        }
    }
}

/// Application service trait for volume lifecycle management (BC-7, ADR-032).
///
/// All volume operations are mediated by the orchestrator. Agent containers
/// access volumes exclusively via the NFS Server Gateway; direct bind mounts
/// are an anti-pattern (see AGENTS.md Anti-Patterns §Bypassing Storage Gateway).
#[async_trait]
pub trait VolumeService: Send + Sync {
    /// Create a new volume with the specified storage class and size.
    ///
    /// Publishes a [`crate::domain::events::VolumeEvent::VolumeCreated`] event.
    ///
    /// # Errors
    ///
    /// Returns an error if the SeaweedFS backend is unavailable or the
    /// `size_limit_mb` exceeds per-tenant quota.
    async fn create_volume(
        &self,
        name: String,
        tenant_id: TenantId,
        storage_class: StorageClass,
        size_limit_mb: u64,
        ownership: VolumeOwnership,
    ) -> Result<VolumeId>;

    /// [`Self::create_volume`], answered with the volume it stored.
    ///
    /// A service that stores the volume itself answers it without reading it
    /// back: a read that failed would report as not made a volume that is
    /// there, counts against its person's quota and holds its name.
    async fn create_volume_and_answer_it(
        &self,
        name: String,
        tenant_id: TenantId,
        storage_class: StorageClass,
        size_limit_mb: u64,
        ownership: VolumeOwnership,
    ) -> Result<Volume> {
        let id = self
            .create_volume(name, tenant_id, storage_class, size_limit_mb, ownership)
            .await?;
        self.get_volume(id).await
    }

    /// The volume `id`, made as [`Self::create_volume`] makes one when there
    /// is none. Callers that ask for one id at once, on one node or several,
    /// have one volume.
    ///
    /// # Errors
    ///
    /// `create_volume`'s, and one from a service that lets nobody choose an id.
    async fn volume_with_id(
        &self,
        id: VolumeId,
        _name: String,
        _tenant_id: TenantId,
        _storage_class: StorageClass,
        _size_limit_mb: u64,
        _ownership: VolumeOwnership,
    ) -> Result<Volume> {
        anyhow::bail!("this volume service does not make volume {id} under a chosen id")
    }

    /// Retrieve volume metadata by ID.
    ///
    /// # Errors
    ///
    /// Returns `Err` if no volume with `id` exists or the repository is unavailable.
    async fn get_volume(&self, id: VolumeId) -> Result<Volume>;

    /// List all volumes belonging to `tenant_id`.
    async fn list_volumes_by_tenant(&self, tenant_id: TenantId) -> Result<Vec<Volume>>;

    /// List volumes filtered by their ownership record.
    ///
    /// Use `VolumeOwnership::Execution(id)` to find all volumes mounted in a
    /// specific execution.
    async fn list_volumes_by_ownership(&self, ownership: &VolumeOwnership) -> Result<Vec<Volume>>;

    /// Attach a volume to a running instance, mounting it at `mount_point`.
    ///
    /// For `StorageClass::Persistent` with `AccessMode::ReadWrite`, this call
    /// reserves the volume exclusively (only one execution at a time, Phase 1
    /// NFS `nolock` constraint).
    ///
    /// Publishes [`crate::domain::events::VolumeEvent::VolumeAttached`].
    ///
    /// # Errors
    ///
    /// - Volume not found.
    /// - Volume already exclusively mounted (persistent ReadWrite).
    /// - NFS mount failed.
    async fn attach_volume(
        &self,
        volume_id: VolumeId,
        instance_id: InstanceId,
        mount_point: PathBuf,
        access_mode: AccessMode,
    ) -> Result<VolumeMount>;

    /// Detach a volume from an instance.
    ///
    /// Publishes [`crate::domain::events::VolumeEvent::VolumeDetached`].
    async fn detach_volume(&self, volume_id: VolumeId, instance_id: InstanceId) -> Result<()>;

    /// Delete a volume and its files.
    ///
    /// Publishes [`crate::domain::events::VolumeEvent::VolumeDeleted`] once the
    /// storage has removed the files.
    ///
    /// # Errors
    ///
    /// Returns [`VolumeHeld`], and changes nothing, while running work mounts
    /// the volume (AEGIS ADR-032, Update of 2026-12-23).
    ///
    /// Returns an error if the volume is being deleted or is deleted already,
    /// and if the storage did not remove the files. The volume then stays in
    /// `Deleting`, and [`Self::cleanup_expired_volumes`] finishes it.
    async fn delete_volume(&self, volume_id: VolumeId) -> Result<()>;

    /// [`Self::delete_volume`] for a caller to whom a deletion that is still
    /// owed is no failure: the volume's stored status, not the error, says
    /// whether it is.
    ///
    /// # Errors
    ///
    /// Returns `delete_volume`'s error if the volume is not in deletion after
    /// it.
    async fn delete_volume_or_owe(&self, volume_id: VolumeId) -> Result<VolumeDeletion> {
        use crate::domain::volume::VolumeStatus;

        let Err(e) = self.delete_volume(volume_id).await else {
            return Ok(VolumeDeletion::Deleted);
        };
        match self.get_volume(volume_id).await.map(|v| v.status) {
            Ok(VolumeStatus::Deleting) => {
                warn!("Volume {} is still being deleted: {:#}", volume_id, e);
                Ok(VolumeDeletion::Owed)
            }
            // The clean-up finished it meanwhile.
            Ok(VolumeStatus::Deleted) => Ok(VolumeDeletion::Deleted),
            _ => Err(e),
        }
    }

    /// Remove the files of a volume already in `VolumeStatus::Deleting` now,
    /// rather than at the next clean-up, and say whether they are removed or
    /// still owed.
    async fn finish_volume_deletion(&self, volume_id: VolumeId) -> Result<VolumeDeletion> {
        self.delete_volume_or_owe(volume_id).await
    }

    /// Return the current used-bytes count for `volume_id`.
    ///
    /// # Errors
    ///
    /// Returns an error, never 0, when the volume cannot be measured: the
    /// storage cannot be read, or the volume's files are not in the node's
    /// storage (a host path that a manifest named, another node's volume).
    async fn get_volume_usage(&self, volume_id: VolumeId) -> Result<u64>;

    /// Delete expired ephemeral volumes (`StorageClass::Ephemeral`), and finish
    /// every delete that was started and not finished (`VolumeStatus::Deleting`).
    ///
    /// Should be called on a scheduled interval. Volumes whose TTL has elapsed
    /// are deleted; their NFS exports are removed. One that running work still
    /// mounts is left, with its files, for a later pass, and so is one whose
    /// owner is a workflow run that has not ended
    /// ([`crate::domain::repository::VolumeRepository::find_expired`]).
    ///
    /// Returns the number of volumes purged.
    async fn cleanup_expired_volumes(&self) -> Result<usize>;

    /// Provision volumes declared in an agent manifest for a new execution.
    ///
    /// Parses the `spec.volumes` field, creates each volume according to its
    /// spec, and returns the full `Volume` list with resolved host paths.
    ///
    /// # Arguments
    ///
    /// * `execution_id` — The execution that will own the volumes.
    async fn create_volumes_for_execution(
        &self,
        execution_id: ExecutionId,
        tenant_id: TenantId,
        volume_specs: &[VolumeSpec],
        storage_mode: &str,
    ) -> Result<Vec<Volume>>;

    /// Persist a pre-provisioned volume record to the database without
    /// touching any storage backend.
    ///
    /// Used when a volume has already been provisioned externally (e.g. by the
    /// workflow orchestrator via Temporal) and only needs to be recorded in the
    /// DB so that `AegisFSAL::authorize_inner` can find it on any replica
    /// (HA correctness).
    ///
    /// The `remote_path` is the storage-relative path (e.g.
    /// `/aegis/volumes/{tenant_id}/{volume_id}`). The concrete `VolumeBackend`
    /// is constructed from the service's own storage configuration.
    async fn persist_external_volume(
        &self,
        volume_id: VolumeId,
        name: String,
        tenant_id: TenantId,
        remote_path: String,
        size_limit_bytes: u64,
        ownership: VolumeOwnership,
    ) -> Result<()>;
}

// ============================================================================
// Standard Implementation
// ============================================================================

pub struct StandardVolumeService {
    repository: Arc<dyn VolumeRepository>,
    storage_provider: Arc<dyn StorageProvider>,
    event_bus: Arc<EventBus>,
    filer_endpoint: FilerEndpoint,
    storage_mode: String,
    /// The host paths a tenant's hostPath volume may name on this node:
    /// none unless a local single-tenant node allows some (zaru ITEM-1721).
    tenant_host_paths: TenantHostPaths,
    volume_mounts: Option<Arc<dyn VolumeMountRepository>>,
}

impl StandardVolumeService {
    pub fn new(
        repository: Arc<dyn VolumeRepository>,
        storage_provider: Arc<dyn StorageProvider>,
        event_bus: Arc<EventBus>,
        filer_url: String,
        storage_mode: impl Into<String>,
    ) -> Result<Self> {
        let filer_endpoint = FilerEndpoint::new(filer_url).context("Invalid filer URL")?;

        Ok(Self {
            repository,
            storage_provider,
            event_bus,
            filer_endpoint,
            storage_mode: storage_mode.into(),
            tenant_host_paths: TenantHostPaths::default(),
            volume_mounts: None,
        })
    }

    /// Wire the record of what mounts a volume: one that running work mounts
    /// is not deleted.
    pub fn with_volume_mounts(mut self, mounts: Arc<dyn VolumeMountRepository>) -> Self {
        self.volume_mounts = Some(mounts);
        self
    }

    /// Wire the node's allowance of tenant host paths (zaru ITEM-1721); the
    /// same one the node's agent lifecycle holds.
    pub fn with_tenant_host_paths(mut self, tenant_host_paths: TenantHostPaths) -> Self {
        self.tenant_host_paths = tenant_host_paths;
        self
    }

    /// Make the volume `volume_id`: its directory, then its row. Made twice,
    /// it is one directory and one row. Answers the volume as it was stored.
    async fn make_volume(
        &self,
        volume_id: VolumeId,
        name: String,
        tenant_id: TenantId,
        storage_class: StorageClass,
        size_limit_mb: u64,
        ownership: VolumeOwnership,
    ) -> Result<Volume> {
        info!(
            "Creating volume '{}' for tenant {} (storage_class: {:?}, size_limit: {}MB)",
            name, tenant_id, storage_class, size_limit_mb
        );

        // Construct storage-relative path: /aegis/volumes/{tenant_id}/{volume_id}
        let remote_path = format!("/aegis/volumes/{tenant_id}/{volume_id}");
        let backend = match self.storage_mode.as_str() {
            "seaweedfs" => VolumeBackend::SeaweedFS {
                filer_endpoint: self.filer_endpoint.clone(),
                remote_path: remote_path.clone(),
            },
            // local_host still uses storage-relative paths; the provider maps
            // them into the configured host mount point.
            "local_host" => VolumeBackend::HostPath {
                path: PathBuf::from(remote_path.clone()),
            },
            "opendal_memory" | "opendal" => VolumeBackend::OpenDal {
                provider: "memory".to_string(),
                config: None,
                cache_path: None,
            },
            other => {
                return Err(anyhow::anyhow!(
                    "Unsupported storage mode for standard volume creation: {other}"
                ));
            }
        };

        // Create volume aggregate
        let size_limit_bytes = size_limit_mb * 1024 * 1024;
        let mut volume = Volume {
            id: volume_id,
            name: name.clone(),
            tenant_id: tenant_id.clone(),
            storage_class: storage_class.clone(),
            backend,
            size_limit_bytes,
            status: crate::domain::volume::VolumeStatus::Creating,
            ownership: ownership.clone(),
            created_at: Utc::now(),
            attached_at: None,
            detached_at: None,
            expires_at: storage_class.calculate_expiry(Utc::now()),
            host_node_id: None,
        };

        // Provision directory on the selected storage backend. The path holds
        // the volume's id, so one that is there is this volume's.
        match self.storage_provider.create_directory(&remote_path).await {
            Ok(()) | Err(StorageError::AlreadyExists(_)) => {}
            Err(e) => {
                return Err(anyhow::Error::new(e)
                    .context("Failed to create volume directory on storage backend"))
            }
        }

        // Set backend quota (no-op for providers that do not enforce quotas).
        self.storage_provider
            .set_quota(&remote_path, size_limit_bytes)
            .await
            .context("Failed to set volume quota on storage backend")?;

        // Transition volume from Creating → Available now that storage is provisioned
        volume
            .mark_available()
            .context("Failed to mark volume as available")?;

        // Persist to database
        self.repository.save(&volume).await.map_err(|e| {
            error!(
                volume_id = %volume_id,
                volume_name = %name,
                tenant_id = %tenant_id,
                storage_mode = %self.storage_mode,
                error = %e,
                "Failed to save volume to repository"
            );
            anyhow::Error::new(e).context("Failed to save volume to repository")
        })?;

        // Publish domain event
        self.event_bus
            .publish_volume_event(VolumeEvent::VolumeCreated {
                volume_id,
                execution_id: match &ownership {
                    VolumeOwnership::Execution { execution_id } => Some(*execution_id),
                    VolumeOwnership::WorkflowExecution {
                        workflow_execution_id: _,
                    } => None,
                    VolumeOwnership::Persistent { owner: _ } => None,
                },
                storage_class: storage_class.clone(),
                remote_path: remote_path.clone(),
                size_limit_bytes,
                created_at: Utc::now(),
            });

        info!(
            "Volume '{}' created successfully (id: {}, remote_path: {})",
            name, volume_id, remote_path
        );

        Ok(volume)
    }
}

#[async_trait]
impl VolumeService for StandardVolumeService {
    async fn create_volume(
        &self,
        name: String,
        tenant_id: TenantId,
        storage_class: StorageClass,
        size_limit_mb: u64,
        ownership: VolumeOwnership,
    ) -> Result<VolumeId> {
        self.create_volume_and_answer_it(name, tenant_id, storage_class, size_limit_mb, ownership)
            .await
            .map(|volume| volume.id)
    }

    async fn create_volume_and_answer_it(
        &self,
        name: String,
        tenant_id: TenantId,
        storage_class: StorageClass,
        size_limit_mb: u64,
        ownership: VolumeOwnership,
    ) -> Result<Volume> {
        self.make_volume(
            VolumeId::new(),
            name,
            tenant_id,
            storage_class,
            size_limit_mb,
            ownership,
        )
        .await
    }

    async fn volume_with_id(
        &self,
        id: VolumeId,
        name: String,
        tenant_id: TenantId,
        storage_class: StorageClass,
        size_limit_mb: u64,
        ownership: VolumeOwnership,
    ) -> Result<Volume> {
        if let Some(volume) = self.repository.find_by_id(id).await? {
            return Ok(volume);
        }
        self.make_volume(id, name, tenant_id, storage_class, size_limit_mb, ownership)
            .await?;
        self.get_volume(id).await
    }

    async fn get_volume(&self, id: VolumeId) -> Result<Volume> {
        debug!("Fetching volume {}", id);
        self.repository
            .find_by_id(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Volume {id} not found"))
    }

    async fn list_volumes_by_tenant(&self, tenant_id: TenantId) -> Result<Vec<Volume>> {
        debug!("Listing volumes for tenant {}", tenant_id);
        self.repository
            .find_by_tenant(tenant_id)
            .await
            .context("Failed to list volumes by tenant")
    }

    async fn list_volumes_by_ownership(&self, ownership: &VolumeOwnership) -> Result<Vec<Volume>> {
        debug!("Listing volumes for ownership: {:?}", ownership);
        self.repository
            .find_by_ownership(ownership)
            .await
            .context("Failed to list volumes by ownership")
    }

    async fn attach_volume(
        &self,
        volume_id: VolumeId,
        instance_id: InstanceId,
        mount_point: PathBuf,
        access_mode: AccessMode,
    ) -> Result<VolumeMount> {
        info!(
            "Attaching volume {} to instance {:?} at {:?} (mode: {:?})",
            volume_id, instance_id, mount_point, access_mode
        );

        // Load volume aggregate
        let mut volume = self.get_volume(volume_id).await?;

        // Check if volume can be attached (domain invariant)
        if !volume.can_attach() {
            return Err(anyhow::anyhow!(
                "Volume {} cannot be attached in current state: {:?}",
                volume_id,
                volume.status
            ));
        }

        // Mark volume as attached (state transition)
        volume.mark_attached()?;

        // Persist state change
        self.repository
            .save(&volume)
            .await
            .context("Failed to save volume after attach")?;

        // Create VolumeMount value object
        let volume_mount = volume.to_mount(mount_point.clone(), access_mode);

        // Publish domain event
        self.event_bus
            .publish_volume_event(VolumeEvent::VolumeAttached {
                volume_id,
                instance_id: instance_id.clone(),
                mount_point: mount_point.to_string_lossy().to_string(),
                access_mode: format!("{access_mode:?}"),
                attached_at: Utc::now(),
            });

        info!(
            "Volume {} attached to instance {:?} successfully",
            volume_id, instance_id
        );

        Ok(volume_mount)
    }

    async fn detach_volume(&self, volume_id: VolumeId, instance_id: InstanceId) -> Result<()> {
        info!(
            "Detaching volume {} from instance {:?}",
            volume_id, instance_id
        );

        // Load volume aggregate
        let mut volume = self.get_volume(volume_id).await?;

        // Check if volume can be detached (domain invariant)
        if !volume.can_detach() {
            return Err(anyhow::anyhow!(
                "Volume {} cannot be detached in current state: {:?}",
                volume_id,
                volume.status
            ));
        }

        // Mark volume as detached (state transition)
        volume.mark_detached()?;

        // Persist state change
        self.repository
            .save(&volume)
            .await
            .context("Failed to save volume after detach")?;

        // Publish domain event
        self.event_bus
            .publish_volume_event(VolumeEvent::VolumeDetached {
                volume_id,
                instance_id: instance_id.clone(),
                detached_at: Utc::now(),
            });

        info!(
            "Volume {} detached from instance {:?} successfully",
            volume_id, instance_id
        );

        Ok(())
    }

    async fn delete_volume(&self, volume_id: VolumeId) -> Result<()> {
        info!("Deleting volume {}", volume_id);
        let volume = self.start_delete(volume_id).await?;
        // A removal the storage refuses leaves the volume in `Deleting`: the
        // clean-up duty tries it again until the storage confirms.
        self.remove_and_record(volume).await.with_context(|| {
            format!("Volume {volume_id} is still being deleted and will be tried again")
        })?;
        info!("Volume {} deleted successfully", volume_id);
        Ok(())
    }

    async fn finish_volume_deletion(&self, volume_id: VolumeId) -> Result<VolumeDeletion> {
        use crate::domain::volume::VolumeStatus;

        let volume = self.get_volume(volume_id).await?;
        match volume.status {
            VolumeStatus::Deleted => Ok(VolumeDeletion::Deleted),
            VolumeStatus::Deleting => match self.finish_delete(volume).await {
                Ok(()) => Ok(VolumeDeletion::Deleted),
                Err(e) => {
                    warn!("Volume {} is still being deleted: {:#}", volume_id, e);
                    Ok(VolumeDeletion::Owed)
                }
            },
            _ => self.delete_volume_or_owe(volume_id).await,
        }
    }

    async fn get_volume_usage(&self, volume_id: VolumeId) -> Result<u64> {
        debug!("Getting storage usage for volume {}", volume_id);

        // Load volume aggregate
        let volume = self.get_volume(volume_id).await?;

        // Where the volume's files lie in the node's storage, as
        // `remove_files` finds them. One whose files lie elsewhere is not
        // measured here, which is an error and never 0.
        let files = match &volume.backend {
            VolumeBackend::SeaweedFS { remote_path, .. } => remote_path.clone(),
            VolumeBackend::HostPath { path } => {
                let own = volume.node_files_root();
                if path.as_path() != std::path::Path::new(&own) {
                    anyhow::bail!(
                        "Volume {volume_id} names a host path of its own, which is not measured"
                    );
                }
                own
            }
            VolumeBackend::OpenDal { .. } => volume.opendal_files_root(),
            VolumeBackend::Seal { node_id, .. } => {
                anyhow::bail!("Volume {volume_id} is on node {node_id}, which does not measure it")
            }
        };

        // Query backend for actual usage
        let usage_bytes = self
            .storage_provider
            .get_usage(&files)
            .await
            .context("Failed to get volume usage from storage backend")?;

        // Check if quota exceeded
        if usage_bytes > volume.size_limit_bytes {
            warn!(
                "Volume {} quota exceeded: {} bytes used, {} bytes limit",
                volume_id, usage_bytes, volume.size_limit_bytes
            );

            // Publish quota exceeded event
            self.event_bus
                .publish_volume_event(VolumeEvent::VolumeQuotaExceeded {
                    volume_id,
                    size_limit_bytes: volume.size_limit_bytes,
                    actual_bytes: usage_bytes,
                    exceeded_at: Utc::now(),
                });
        }

        Ok(usage_bytes)
    }

    async fn cleanup_expired_volumes(&self) -> Result<usize> {
        info!("Starting cleanup of expired ephemeral volumes");

        // The mounts whose work has ended or whose time has passed.
        if let Some(mounts) = &self.volume_mounts {
            match mounts.sweep().await {
                Ok(lapsed) => {
                    super::volume_mounts::publish_unmounted(&self.event_bus, &lapsed);
                }
                Err(e) => error!("The mounts that lapsed could not be removed: {}", e),
            }
        }

        // Query for expired volumes. A pass that cannot read them still
        // finishes the deletes that were started.
        let expired_volumes = self.repository.find_expired().await.unwrap_or_else(|e| {
            error!("The expired volumes could not be read: {}", e);
            Vec::new()
        });

        let count = expired_volumes.len();
        info!("Found {} expired volumes to clean up", count);

        // Delete each expired volume
        let mut deleted_count = 0usize;
        for volume in expired_volumes {
            let volume_id = volume.id;

            let volume = match self.start_delete(volume_id).await {
                Ok(volume) => volume,
                Err(e) if e.is::<VolumeHeld>() => {
                    info!(
                        "Expired volume {} is left for a later pass: {}",
                        volume_id, e
                    );
                    continue;
                }
                Err(e) => {
                    error!("Failed to clean up expired volume {}: {:#}", volume_id, e);
                    // Continue with other volumes even if one fails
                    continue;
                }
            };

            // Publish expiration event
            self.event_bus
                .publish_volume_event(VolumeEvent::VolumeExpired {
                    volume_id,
                    expired_at: Utc::now(),
                });

            // Its files; one that keeps them stays in `Deleting`.
            match self.remove_and_record(volume).await {
                Ok(()) => {
                    info!("Expired volume {} cleaned up successfully", volume_id);
                    deleted_count += 1;
                }
                Err(e) => {
                    error!("Failed to clean up expired volume {}: {:#}", volume_id, e);
                }
            }
        }

        info!(
            "Cleanup completed: {}/{} expired volumes deleted",
            deleted_count, count
        );

        // Then the deletes that were started and not finished.
        deleted_count += self.finish_deletes().await;
        Ok(deleted_count)
    }

    async fn create_volumes_for_execution(
        &self,
        execution_id: ExecutionId,
        tenant_id: TenantId,
        volume_specs: &[VolumeSpec],
        storage_mode: &str,
    ) -> Result<Vec<Volume>> {
        if volume_specs.is_empty() {
            return Ok(Vec::new());
        }

        info!(
            "Creating {} volumes for execution {} (storage_mode: {})",
            volume_specs.len(),
            execution_id,
            storage_mode
        );

        let mut volumes = Vec::new();

        for spec in volume_specs {
            // Parse size limit from string (e.g., "1Gi", "500Mi")
            let size_limit_bytes =
                parse_size_string(&spec.size_limit).context(ExecutionError::Refused(format!(
                    "Invalid size_limit '{}' in volume spec '{}'",
                    spec.size_limit, spec.name
                )))?;

            // Parse storage class
            let storage_class = match spec.storage_class.as_str() {
                "ephemeral" => {
                    let ttl_hours = spec.ttl_hours.unwrap_or(24) as i64;
                    StorageClass::ephemeral_hours(ttl_hours)
                }
                "persistent" => StorageClass::persistent(),
                other => {
                    return Err(ExecutionError::Refused(format!(
                        "Invalid storage_class '{}' in volume spec '{}'. Expected 'ephemeral' or 'persistent'",
                        other,
                        spec.name
                    ))
                    .into());
                }
            };

            // Create volume ownership tied to execution
            let ownership = VolumeOwnership::execution(execution_id);

            // Attempt to create volume
            let volume_id = match spec.volume_type.as_str() {
                "seaweedfs" | "local_host" | "opendal_memory" => {
                    // Handle SeaweedFS / Local / Default standard workflow.
                    match self
                        .create_volume(
                            spec.name.clone(),
                            tenant_id.clone(),
                            storage_class.clone(),
                            size_limit_bytes / (1024 * 1024), // Convert bytes to MB
                            ownership.clone(),
                        )
                        .await
                    {
                        Ok(id) => id,
                        Err(e) => {
                            return Err(anyhow::anyhow!(
                                "Volume creation failed for '{}' (storage_mode='{}'): {}",
                                spec.name,
                                storage_mode,
                                e
                            ));
                        }
                    }
                }
                "opendal" | "hostPath" | "seal" => {
                    // zaru ITEM-1521, ITEM-1721: the predicate the deploy
                    // asked (AgentManifest::validate_for_tenant), asked again
                    // for an agent stored before it or on a node whose
                    // allowance has changed since.
                    spec.admission(&tenant_id, &self.tenant_host_paths)
                        .map_err(|refusal| ExecutionError::Refused(refusal.to_string()))?;
                    // Custom non-standard volume types.
                    // Construct backend directly and persist without the standard SeaweedFS routine.
                    let backend = match spec.volume_type.as_str() {
                        "opendal" => VolumeBackend::OpenDal {
                            provider: spec.provider.clone().unwrap_or_else(|| "s3".to_string()),
                            config: spec.config.clone(),
                            cache_path: None,
                        },
                        "hostPath" => {
                            let path = spec
                                .config
                                .as_ref()
                                .and_then(|c| c.get("path"))
                                .and_then(|v| v.as_str())
                                .map(std::borrow::ToOwned::to_owned)
                                .unwrap_or_else(|| {
                                    std::env::temp_dir()
                                        .join("aegis")
                                        .to_string_lossy()
                                        .into_owned()
                                });
                            VolumeBackend::HostPath {
                                path: PathBuf::from(path),
                            }
                        }
                        "seal" => VolumeBackend::Seal {
                            node_id: spec
                                .config
                                .as_ref()
                                .and_then(|c| c.get("node_id"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("unknown")
                                .to_string(),
                            remote_volume_id: spec
                                .config
                                .as_ref()
                                .and_then(|c| c.get("volume_id"))
                                .and_then(|v| v.as_str())
                                .and_then(|v| VolumeId::from_string(v).ok())
                                .unwrap_or_else(VolumeId::new),
                        },
                        _ => {
                            return Err(anyhow::anyhow!(
                                "Invalid custom volume type '{}'",
                                spec.volume_type
                            ));
                        }
                    };

                    let volume_id = VolumeId::new();
                    let volume = Volume {
                        id: volume_id,
                        name: spec.name.clone(),
                        tenant_id: tenant_id.clone(),
                        storage_class: storage_class.clone(),
                        backend,
                        size_limit_bytes,
                        status: crate::domain::volume::VolumeStatus::Available,
                        ownership: ownership.clone(),
                        created_at: Utc::now(),
                        attached_at: None,
                        detached_at: None,
                        expires_at: storage_class.calculate_expiry(Utc::now()),
                        host_node_id: None,
                    };

                    self.repository
                        .save(&volume)
                        .await
                        .context("Failed to save custom volume to repository")?;

                    volume_id
                }
                other => {
                    return Err(anyhow::anyhow!(
                        "Invalid volume_type '{other}'. Expected 'seaweedfs', 'opendal', 'hostPath', 'seal'"
                    ));
                }
            };

            // Fetch created volume
            let volume = self.get_volume(volume_id).await?;
            volumes.push(volume);

            info!(
                "Volume '{}' created successfully (id: {}, size: {} bytes)",
                spec.name, volume_id, size_limit_bytes
            );
        }

        info!(
            "Successfully created {} volumes for execution {}",
            volumes.len(),
            execution_id
        );

        Ok(volumes)
    }

    async fn persist_external_volume(
        &self,
        volume_id: VolumeId,
        name: String,
        tenant_id: TenantId,
        remote_path: String,
        size_limit_bytes: u64,
        ownership: VolumeOwnership,
    ) -> Result<()> {
        // Idempotency guard: in multi-state workflows the same workspace volume
        // is passed to every state transition.  The first state persists it; all
        // subsequent states must skip the insert to avoid a unique-constraint
        // violation (the volume_id is identical but the name includes the
        // per-state execution_id, so it differs across states).
        if let Ok(Some(_)) = self.repository.find_by_id(volume_id).await {
            debug!(
                %volume_id,
                %name,
                "Workspace volume already persisted — skipping duplicate insert"
            );
            return Ok(());
        }

        info!(
            %volume_id,
            %name,
            %tenant_id,
            %remote_path,
            "Persisting pre-provisioned external volume to DB"
        );

        let storage_class = StorageClass::ephemeral_hours(1);

        // Ensure the directory exists on the storage backend (idempotent — SeaweedFS
        // returns 409 Conflict for existing directories, which create_directory treats
        // as success).
        self.storage_provider
            .create_directory(&remote_path)
            .await
            .context("Failed to create volume directory on storage backend")?;

        let backend = match self.storage_mode.as_str() {
            "seaweedfs" => VolumeBackend::SeaweedFS {
                filer_endpoint: self.filer_endpoint.clone(),
                remote_path,
            },
            _ => VolumeBackend::HostPath {
                path: std::path::PathBuf::from(remote_path),
            },
        };

        let volume = Volume {
            id: volume_id,
            name,
            tenant_id,
            storage_class: storage_class.clone(),
            backend,
            size_limit_bytes,
            status: crate::domain::volume::VolumeStatus::Available,
            ownership,
            created_at: Utc::now(),
            attached_at: Some(Utc::now()),
            detached_at: None,
            expires_at: storage_class.calculate_expiry(Utc::now()),
            host_node_id: None,
        };

        self.repository
            .save(&volume)
            .await
            .map_err(|e| anyhow::Error::new(e).context("Failed to persist external volume"))
    }
}

/// The most unfinished deletes one clean-up pass takes up.
const FINISH_DELETES_PER_PASS: i64 = 500;

impl StandardVolumeService {
    /// Remove the volume's directory and everything in it from the storage. A
    /// directory that is not there is removed already.
    ///
    /// Only a path the volume's own record gives is removed.
    ///
    /// - A `HostPath` volume of the local storage mode lies under
    ///   [`Volume::node_files_root`], which holds its tenant and id. Any
    ///   other host path is one a manifest named: it is not the node's to
    ///   remove, and the storage would read it as a path under its own root,
    ///   so nothing is removed for it.
    /// - An `OpenDal` volume has its files in the node's storage, under
    ///   [`Volume::opendal_files_root`], whether or not its record names a
    ///   store of its own (a manifest's `config`): nothing connects to such a
    ///   store, so nothing is removed in one.
    /// - Another node's volume is not this node's to remove.
    async fn remove_files(&self, volume: &Volume) -> Result<(), StorageError> {
        let path = match &volume.backend {
            VolumeBackend::SeaweedFS { remote_path, .. } => remote_path.clone(),
            VolumeBackend::HostPath { path } => {
                let own = volume.node_files_root();
                if path.as_path() != std::path::Path::new(&own) {
                    debug!(
                        "Volume {} names a host path of its own: its directory stays",
                        volume.id
                    );
                    return Ok(());
                }
                own
            }
            VolumeBackend::OpenDal { .. } => volume.opendal_files_root(),
            // Not this node's to remove.
            VolumeBackend::Seal { .. } => return Ok(()),
        };
        match self.storage_provider.delete_directory(&path).await {
            Ok(()) | Err(StorageError::NotFound(_)) => {
                debug!("Volume directory {} removed from the storage", path);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Take up every volume left in `Deleting`, by a storage that refused or
    /// a process that stopped, and answer how many are deleted now.
    async fn finish_deletes(&self) -> usize {
        let unfinished = match self.repository.find_deleting(FINISH_DELETES_PER_PASS).await {
            Ok(volumes) => volumes,
            Err(e) => {
                error!("The unfinished volume deletes could not be read: {}", e);
                return 0;
            }
        };
        let mut finished = 0;
        for volume in unfinished {
            let volume_id = volume.id;
            match self.finish_delete(volume).await {
                Ok(()) => finished += 1,
                Err(e) => warn!(
                    "Volume {} stays in deletion, to be tried again: {:#}",
                    volume_id, e
                ),
            }
        }
        finished
    }

    /// Mark the volume as being deleted, unless running work mounts it
    /// ([`VolumeHeld`]). It is stored before its files go, so that a process
    /// that stops in between leaves a delete to finish.
    async fn start_delete(&self, volume_id: VolumeId) -> Result<Volume> {
        let mut volume = self.get_volume(volume_id).await?;
        volume.mark_deleting()?;
        let Some(mounts) = &self.volume_mounts else {
            self.repository
                .save(&volume)
                .await
                .context("Failed to mark volume as deleting")?;
            return Ok(volume);
        };
        let started = mounts
            .start_delete(volume_id)
            .await
            .context("Failed to mark volume as deleting")?;
        match started {
            DeleteStart::Started => Ok(volume),
            DeleteStart::Held(held) => Err(held.into()),
            DeleteStart::Gone => {
                anyhow::bail!("Volume {volume_id} is deleted or being deleted already")
            }
        }
    }

    /// Finish the delete of a volume in `Deleting`, unless running work still
    /// mounts it: its files then stay for a later pass.
    async fn finish_delete(&self, volume: Volume) -> Result<()> {
        if let Some(mounts) = &self.volume_mounts {
            let held = mounts
                .held(volume.id)
                .await
                .context("what mounts it could not be read")?;
            if let Some(held) = held {
                return Err(held.into());
            }
        }
        self.remove_and_record(volume).await
    }

    /// Remove the files of a volume in `Deleting`, and record and publish
    /// that it is deleted.
    async fn remove_and_record(&self, mut volume: Volume) -> Result<()> {
        self.remove_files(&volume)
            .await
            .context("its files are not removed yet")?;
        volume.mark_deleted()?;
        self.repository
            .save(&volume)
            .await
            .context("Failed to mark volume as deleted")?;
        self.event_bus
            .publish_volume_event(VolumeEvent::VolumeDeleted {
                volume_id: volume.id,
                deleted_at: Utc::now(),
            });
        Ok(())
    }
}

/// Parse size string like "1Gi", "500Mi", "100Ki" to bytes
fn parse_size_string(size: &str) -> Result<u64> {
    let size = size.trim();

    // Find where digits end and unit begins
    let (number_part, unit_part) =
        size.split_at(size.find(|c: char| c.is_alphabetic()).unwrap_or(size.len()));

    let number: u64 = number_part
        .trim()
        .parse()
        .context(format!("Invalid number in size '{size}'"))?;

    let multiplier: u64 = match unit_part.trim().to_lowercase().as_str() {
        "ki" => 1024,
        "mi" => 1024 * 1024,
        "gi" => 1024 * 1024 * 1024,
        "ti" => 1024 * 1024 * 1024 * 1024,
        "k" => 1000,
        "m" => 1000 * 1000,
        "g" => 1000 * 1000 * 1000,
        "t" => 1000 * 1000 * 1000 * 1000,
        "" => 1, // No unit = bytes
        unknown => {
            return Err(anyhow::anyhow!(
                "Unknown size unit '{unknown}'. Supported: Ki, Mi, Gi, Ti (binary) or K, M, G, T (decimal)"
            ));
        }
    };

    Ok(number * multiplier)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::execution::ExecutionId;
    use crate::domain::repository::RepositoryError;
    use crate::domain::volume::VolumeStatus;
    use crate::infrastructure::storage::LocalHostStorageProvider;
    use crate::infrastructure::storage::TestStorageProvider;
    use chrono::Duration;
    use std::collections::HashMap;
    use tempfile::TempDir;
    use tokio::sync::Mutex;

    // Test repository for volume persistence behavior.
    struct TestVolumeRepository {
        volumes: Arc<Mutex<HashMap<VolumeId, Volume>>>,
        /// While set, the expired volumes cannot be read.
        refuse_find_expired: std::sync::atomic::AtomicBool,
        /// While set, no volume can be read by its id.
        refuse_find_by_id: std::sync::atomic::AtomicBool,
    }

    impl TestVolumeRepository {
        fn new() -> Self {
            Self {
                volumes: Arc::new(Mutex::new(HashMap::new())),
                refuse_find_expired: std::sync::atomic::AtomicBool::new(false),
                refuse_find_by_id: std::sync::atomic::AtomicBool::new(false),
            }
        }
    }

    #[async_trait]
    impl VolumeRepository for TestVolumeRepository {
        async fn save(&self, volume: &Volume) -> Result<(), RepositoryError> {
            let mut volumes = self.volumes.lock().await;
            if volumes
                .get(&volume.id)
                .is_some_and(|stored| !stored.status.may_be_saved_as(volume.status))
            {
                return Err(RepositoryError::NotFound(volume.id.to_string()));
            }
            volumes.insert(volume.id, volume.clone());
            Ok(())
        }

        async fn find_by_id(&self, id: VolumeId) -> Result<Option<Volume>, RepositoryError> {
            if self
                .refuse_find_by_id
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(RepositoryError::Database("not readable".to_string()));
            }
            let volumes = self.volumes.lock().await;
            Ok(volumes.get(&id).cloned())
        }

        async fn find_by_tenant(
            &self,
            tenant_id: TenantId,
        ) -> Result<Vec<Volume>, RepositoryError> {
            let volumes = self.volumes.lock().await;
            Ok(volumes
                .values()
                .filter(|v| v.tenant_id == tenant_id)
                .cloned()
                .collect())
        }

        async fn find_expired(&self) -> Result<Vec<Volume>, RepositoryError> {
            if self
                .refuse_find_expired
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(RepositoryError::Database("not readable".to_string()));
            }
            let volumes = self.volumes.lock().await;
            Ok(volumes
                .values()
                .filter(|v| v.is_expired())
                .cloned()
                .collect())
        }

        async fn find_owned_by_people(&self) -> Result<Vec<Volume>, RepositoryError> {
            Ok(Vec::new())
        }

        async fn find_deleting(&self, _limit: i64) -> Result<Vec<Volume>, RepositoryError> {
            let volumes = self.volumes.lock().await;
            Ok(volumes
                .values()
                .filter(|v| v.status == VolumeStatus::Deleting)
                .cloned()
                .collect())
        }

        async fn find_by_ownership(
            &self,
            ownership: &VolumeOwnership,
        ) -> Result<Vec<Volume>, RepositoryError> {
            let volumes = self.volumes.lock().await;
            Ok(volumes
                .values()
                .filter(|v| &v.ownership == ownership)
                .cloned()
                .collect())
        }

        async fn delete(&self, id: VolumeId) -> Result<(), RepositoryError> {
            let mut volumes = self.volumes.lock().await;
            volumes.remove(&id);
            Ok(())
        }

        async fn find_by_owner(
            &self,
            tenant_id: &TenantId,
            owner_user_id: &str,
        ) -> Result<Vec<Volume>, RepositoryError> {
            let volumes = self.volumes.lock().await;
            Ok(volumes
                .values()
                .filter(|v| {
                    v.tenant_id == *tenant_id
                        && v.status != crate::domain::volume::VolumeStatus::Deleted
                        && matches!(&v.ownership, VolumeOwnership::Persistent { owner } if owner == owner_user_id)
                })
                .cloned()
                .collect())
        }

        async fn count_by_owner(
            &self,
            tenant_id: &TenantId,
            owner_user_id: &str,
        ) -> Result<u32, RepositoryError> {
            let volumes = self.find_by_owner(tenant_id, owner_user_id).await?;
            Ok(volumes.len() as u32)
        }

        async fn sum_allocated_size_by_owner(
            &self,
            tenant_id: &TenantId,
            owner_user_id: &str,
        ) -> Result<u64, RepositoryError> {
            let volumes = self.find_by_owner(tenant_id, owner_user_id).await?;
            Ok(volumes.iter().map(|v| v.size_limit_bytes).sum())
        }
    }

    struct FailingVolumeRepository;

    #[async_trait]
    impl VolumeRepository for FailingVolumeRepository {
        async fn save(&self, _volume: &Volume) -> Result<(), RepositoryError> {
            Err(RepositoryError::Database(
                "synthetic repository failure".to_string(),
            ))
        }

        async fn find_by_id(&self, _id: VolumeId) -> Result<Option<Volume>, RepositoryError> {
            Ok(None)
        }

        async fn find_by_tenant(
            &self,
            _tenant_id: TenantId,
        ) -> Result<Vec<Volume>, RepositoryError> {
            Ok(Vec::new())
        }

        async fn find_expired(&self) -> Result<Vec<Volume>, RepositoryError> {
            Ok(Vec::new())
        }

        async fn find_owned_by_people(&self) -> Result<Vec<Volume>, RepositoryError> {
            Ok(Vec::new())
        }

        async fn find_by_ownership(
            &self,
            _ownership: &VolumeOwnership,
        ) -> Result<Vec<Volume>, RepositoryError> {
            Ok(Vec::new())
        }

        async fn delete(&self, _id: VolumeId) -> Result<(), RepositoryError> {
            Ok(())
        }

        async fn find_by_owner(
            &self,
            _tenant_id: &TenantId,
            _owner_user_id: &str,
        ) -> Result<Vec<Volume>, RepositoryError> {
            Ok(Vec::new())
        }

        async fn count_by_owner(
            &self,
            _tenant_id: &TenantId,
            _owner_user_id: &str,
        ) -> Result<u32, RepositoryError> {
            Ok(0)
        }

        async fn sum_allocated_size_by_owner(
            &self,
            _tenant_id: &TenantId,
            _owner_user_id: &str,
        ) -> Result<u64, RepositoryError> {
            Ok(0)
        }
    }

    fn create_test_service() -> (
        StandardVolumeService,
        Arc<TestVolumeRepository>,
        Arc<TestStorageProvider>,
    ) {
        let repository = Arc::new(TestVolumeRepository::new());
        let storage_provider = Arc::new(TestStorageProvider::new());
        let event_bus = Arc::new(EventBus::with_default_capacity());

        let service = StandardVolumeService::new(
            repository.clone(),
            storage_provider.clone(),
            event_bus,
            "http://localhost:8888".to_string(),
            "seaweedfs",
        )
        .expect("Failed to create test service");

        (service, repository, storage_provider)
    }

    fn create_local_host_test_service(
    ) -> (StandardVolumeService, Arc<TestVolumeRepository>, TempDir) {
        let repository = Arc::new(TestVolumeRepository::new());
        let tempdir = TempDir::new().expect("Failed to create tempdir");
        let storage_provider = Arc::new(
            LocalHostStorageProvider::new(tempdir.path())
                .expect("Failed to create local_host storage provider"),
        );
        let event_bus = Arc::new(EventBus::with_default_capacity());

        let service = StandardVolumeService::new(
            repository.clone(),
            storage_provider,
            event_bus,
            "http://localhost:8888".to_string(),
            "local_host",
        )
        .expect("Failed to create local_host test service");

        (service, repository, tempdir)
    }

    #[tokio::test]
    async fn test_create_volume_success() {
        let (service, repository, storage_provider) = create_test_service();

        let tenant_id = TenantId::default();
        let volume_id = service
            .create_volume(
                "test-volume".to_string(),
                tenant_id.clone(),
                StorageClass::ephemeral_hours(6),
                100,
                VolumeOwnership::Execution {
                    execution_id: ExecutionId::new(),
                },
            )
            .await
            .expect("Failed to create volume");

        // Verify volume saved to repository
        let volume = repository
            .find_by_id(volume_id)
            .await
            .expect("Repository error")
            .expect("Volume not found");

        assert_eq!(volume.name, "test-volume");
        assert_eq!(volume.tenant_id, tenant_id);
        assert_eq!(volume.size_limit_bytes, 100 * 1024 * 1024);

        // Verify storage provider calls
        let directories = storage_provider.directories.lock().await;
        let remote_path = format!("/aegis/volumes/{tenant_id}/{volume_id}");
        assert!(directories.contains_key(&remote_path));
    }

    /// A person's volume that was made is answered, though the store cannot be
    /// read right after: refused, it would stay without its person knowing of
    /// it, count against their quota and hold its name.
    #[tokio::test]
    async fn a_persons_volume_is_answered_without_reading_it_back() {
        use crate::application::user_volume_service::UserVolumeService;
        use crate::domain::volume::StorageTierLimits;
        use std::sync::atomic::Ordering;

        let (service, repository, _storage_provider) = create_test_service();
        let people = UserVolumeService::new(
            repository.clone(),
            Arc::new(service),
            Arc::new(EventBus::with_default_capacity()),
            StorageTierLimits::default(),
        );

        repository.refuse_find_by_id.store(true, Ordering::SeqCst);
        let made = people
            .create_volume(CreateUserVolumeCommand {
                tenant_id: TenantId::consumer(),
                owner_user_id: "person".to_string(),
                label: "project".to_string(),
                size_limit_bytes: 1024 * 1024,
                zaru_tier: ZaruTier::Free,
            })
            .await
            .expect("the volume was made");

        repository.refuse_find_by_id.store(false, Ordering::SeqCst);
        let stored = repository
            .find_by_id(made.id)
            .await
            .expect("Repository error")
            .expect("the volume answered is the one stored");
        assert_eq!(made.name, "project");
        assert_eq!(made.name, stored.name);
        assert_eq!(made.status, stored.status);
        assert_eq!(made.size_limit_bytes, stored.size_limit_bytes);
        assert_eq!(made.ownership, stored.ownership);
    }

    #[tokio::test]
    async fn test_attach_detach_volume() {
        let (service, _repository, _storage_provider) = create_test_service();

        // Create volume
        let volume_id = service
            .create_volume(
                "test-volume".to_string(),
                TenantId::default(),
                StorageClass::persistent(),
                100,
                VolumeOwnership::Persistent {
                    owner: "test-owner".to_string(),
                },
            )
            .await
            .expect("Failed to create volume");

        // Attach volume
        let instance_id = InstanceId::new("test-instance-001".to_string());
        let mount_point = PathBuf::from("/workspace");
        let volume_mount = service
            .attach_volume(
                volume_id,
                instance_id.clone(),
                mount_point.clone(),
                AccessMode::ReadWrite,
            )
            .await
            .expect("Failed to attach volume");

        assert_eq!(volume_mount.volume_id, volume_id);
        assert_eq!(volume_mount.mount_point, mount_point);
        assert_eq!(volume_mount.access_mode, AccessMode::ReadWrite);

        // Detach volume
        service
            .detach_volume(volume_id, instance_id)
            .await
            .expect("Failed to detach volume");

        // Verify volume state
        let volume = service
            .get_volume(volume_id)
            .await
            .expect("Volume not found");
        assert!(
            volume.can_attach(),
            "Volume should be attachable after detach"
        );
    }

    #[tokio::test]
    async fn test_delete_volume() {
        let (service, repository, storage_provider) = create_test_service();

        // Create volume
        let volume_id = service
            .create_volume(
                "test-volume".to_string(),
                TenantId::default(),
                StorageClass::persistent(),
                100,
                VolumeOwnership::Persistent {
                    owner: "test-owner".to_string(),
                },
            )
            .await
            .expect("Failed to create volume");

        let remote_path = format!("/aegis/volumes/{}/{}", TenantId::default(), volume_id);

        // Delete volume
        service
            .delete_volume(volume_id)
            .await
            .expect("Failed to delete volume");

        // Verify volume marked as deleted
        let volume = repository
            .find_by_id(volume_id)
            .await
            .expect("Repository error")
            .expect("Volume not found");

        // Volume should be in Deleted state
        assert!(
            !volume.can_attach(),
            "Deleted volume should not be attachable"
        );

        // Verify storage provider deleted directory
        let directories = storage_provider.directories.lock().await;
        assert!(
            !directories.contains_key(&remote_path),
            "Directory should be deleted"
        );
    }

    /// A volume whose files the storage did not remove was saved as deleted,
    /// and nothing tried again (aegis-architecture ITEM-372).
    #[tokio::test]
    async fn a_refused_removal_leaves_the_volume_in_deletion_and_the_next_pass_finishes_it() {
        use std::sync::atomic::Ordering;
        let (service, repository, storage_provider) = create_test_service();
        let volume_id = service
            .create_volume(
                "kept-volume".to_string(),
                TenantId::default(),
                StorageClass::persistent(),
                100,
                VolumeOwnership::Persistent {
                    owner: "test-owner".to_string(),
                },
            )
            .await
            .expect("Failed to create volume");
        let remote_path = format!("/aegis/volumes/{}/{}", TenantId::default(), volume_id);
        let status = || async {
            repository
                .find_by_id(volume_id)
                .await
                .expect("Repository error")
                .expect("Volume not found")
                .status
        };

        storage_provider
            .refuse_deletes
            .store(true, Ordering::SeqCst);
        service
            .delete_volume(volume_id)
            .await
            .expect_err("a delete whose files stay is not answered as done");
        assert_eq!(status().await, VolumeStatus::Deleting);
        assert_eq!(service.cleanup_expired_volumes().await.unwrap(), 0);
        assert_eq!(status().await, VolumeStatus::Deleting);
        assert!(storage_provider
            .directories
            .lock()
            .await
            .contains_key(&remote_path));

        storage_provider
            .refuse_deletes
            .store(false, Ordering::SeqCst);
        assert_eq!(service.cleanup_expired_volumes().await.unwrap(), 1);
        assert_eq!(status().await, VolumeStatus::Deleted);
        assert!(!storage_provider
            .directories
            .lock()
            .await
            .contains_key(&remote_path));
        assert_eq!(service.cleanup_expired_volumes().await.unwrap(), 0);
    }

    /// A volume may be set to `Deleting` without `delete_volume`, by a change
    /// that removes what uses it: the clean-up pass owes it the same.
    #[tokio::test]
    async fn a_volume_set_to_deleting_elsewhere_is_finished_by_the_clean_up() {
        use std::sync::atomic::Ordering;
        let (service, repository, storage_provider) = create_test_service();
        let volume_id = service
            .create_volume(
                "set-elsewhere".to_string(),
                TenantId::default(),
                StorageClass::persistent(),
                100,
                VolumeOwnership::Persistent {
                    owner: "test-owner".to_string(),
                },
            )
            .await
            .expect("Failed to create volume");
        let remote_path = format!("/aegis/volumes/{}/{}", TenantId::default(), volume_id);
        let mut volume = repository.find_by_id(volume_id).await.unwrap().unwrap();
        volume.mark_deleting().unwrap();
        repository.save(&volume).await.unwrap();

        storage_provider
            .refuse_deletes
            .store(true, Ordering::SeqCst);
        assert_eq!(service.cleanup_expired_volumes().await.unwrap(), 0);
        let volume = repository.find_by_id(volume_id).await.unwrap().unwrap();
        assert_eq!(volume.status, VolumeStatus::Deleting);

        storage_provider
            .refuse_deletes
            .store(false, Ordering::SeqCst);
        assert_eq!(service.cleanup_expired_volumes().await.unwrap(), 1);
        let volume = repository.find_by_id(volume_id).await.unwrap().unwrap();
        assert_eq!(volume.status, VolumeStatus::Deleted);
        assert!(!storage_provider
            .directories
            .lock()
            .await
            .contains_key(&remote_path));
    }

    /// Files that are not there are removed: the delete is finished.
    #[tokio::test]
    async fn a_volume_whose_directory_is_gone_is_deleted() {
        let (service, repository, storage_provider) = create_test_service();
        let volume_id = service
            .create_volume(
                "gone-volume".to_string(),
                TenantId::default(),
                StorageClass::persistent(),
                100,
                VolumeOwnership::Persistent {
                    owner: "test-owner".to_string(),
                },
            )
            .await
            .expect("Failed to create volume");
        storage_provider.directories.lock().await.clear();

        service.delete_volume(volume_id).await.unwrap();

        let volume = repository.find_by_id(volume_id).await.unwrap().unwrap();
        assert_eq!(volume.status, VolumeStatus::Deleted);
    }

    /// A pass that cannot read the expired volumes finishes the deletes that
    /// were started all the same.
    #[tokio::test]
    async fn a_pass_finishes_deletes_also_without_the_expired_volumes() {
        let (service, repository, _storage_provider) = create_test_service();
        let volume_id = service
            .create_volume(
                "started".to_string(),
                TenantId::default(),
                StorageClass::persistent(),
                100,
                VolumeOwnership::persistent("test-owner"),
            )
            .await
            .unwrap();
        let mut volume = repository.find_by_id(volume_id).await.unwrap().unwrap();
        volume.mark_deleting().unwrap();
        repository.save(&volume).await.unwrap();
        repository
            .refuse_find_expired
            .store(true, std::sync::atomic::Ordering::SeqCst);

        assert_eq!(service.cleanup_expired_volumes().await.unwrap(), 1);
        let volume = repository.find_by_id(volume_id).await.unwrap().unwrap();
        assert_eq!(volume.status, crate::domain::volume::VolumeStatus::Deleted);
    }

    /// On the local storage, a delete is finished once the files are gone
    /// from the root the volumes lie under.
    #[tokio::test]
    async fn a_pass_finishes_a_delete_on_the_local_storage() {
        use crate::domain::volume::VolumeStatus;

        let (service, repository, tempdir) = create_local_host_test_service();
        let volume_id = service
            .create_volume(
                "local".to_string(),
                TenantId::default(),
                StorageClass::persistent(),
                100,
                VolumeOwnership::persistent("test-owner"),
            )
            .await
            .unwrap();
        let mut volume = repository.find_by_id(volume_id).await.unwrap().unwrap();
        volume.mark_deleting().unwrap();
        repository.save(&volume).await.unwrap();

        let (root, away) = (tempdir.path().join("aegis"), tempdir.path().join("away"));
        std::fs::rename(&root, &away).unwrap();
        assert_eq!(service.cleanup_expired_volumes().await.unwrap(), 0);
        let volume = repository.find_by_id(volume_id).await.unwrap().unwrap();
        assert_eq!(volume.status, VolumeStatus::Deleting);

        std::fs::rename(&away, &root).unwrap();
        assert_eq!(service.cleanup_expired_volumes().await.unwrap(), 1);
        let volume = repository.find_by_id(volume_id).await.unwrap().unwrap();
        assert_eq!(volume.status, VolumeStatus::Deleted);
    }

    /// The volume service over the node's default local storage, started as
    /// a node starts it: with the ids of volumes' roots that `marks` keeps.
    async fn started_local_host_service(
        mount_point: &std::path::Path,
        marks: &crate::infrastructure::storage::root_mark::TestStorageRootMarks,
        repository: Arc<TestVolumeRepository>,
    ) -> StandardVolumeService {
        let storage = crate::infrastructure::storage::root_mark::default_local_storage(
            mount_point.to_str().expect("a UTF-8 scratch path"),
            "node-1",
            marks,
        )
        .await
        .expect("the node's local storage starts");
        StandardVolumeService::new(
            repository,
            Arc::new(storage),
            Arc::new(EventBus::with_default_capacity()),
            "http://localhost:8888".to_string(),
            "local_host",
        )
        .expect("Failed to create local_host test service")
    }

    async fn make_persistent_volume(
        service: &StandardVolumeService,
        name: &str,
    ) -> Result<VolumeId> {
        service
            .create_volume(
                name.to_string(),
                TenantId::default(),
                StorageClass::persistent(),
                100,
                VolumeOwnership::persistent("test-owner"),
            )
            .await
    }

    /// A volume made on the node's first start and then left in `Deleting`,
    /// with its directory on the host.
    async fn a_volume_left_in_deleting(
        mount_point: &std::path::Path,
        marks: &crate::infrastructure::storage::root_mark::TestStorageRootMarks,
        repository: &Arc<TestVolumeRepository>,
    ) -> (VolumeId, PathBuf) {
        let first = started_local_host_service(mount_point, marks, repository.clone()).await;
        let volume_id = make_persistent_volume(&first, "kept")
            .await
            .expect("a volume on the first start");
        let directory = mount_point.join(format!(
            "aegis/volumes/{}/{}",
            TenantId::default(),
            volume_id
        ));
        assert!(directory.is_dir(), "the volume's directory was not made");
        let mut volume = repository.find_by_id(volume_id).await.unwrap().unwrap();
        volume.mark_deleting().unwrap();
        repository.save(&volume).await.unwrap();
        (volume_id, directory)
    }

    /// ADR-047, Update of 2026-12-31: a node that has started on its local
    /// storage before makes the volumes' root no more. While the root is
    /// away a new volume is refused, with the command that takes a root as
    /// it is, and a delete stays to be finished; once the root is back the
    /// delete is finished and the directory is gone.
    #[tokio::test]
    async fn without_its_root_the_local_storage_makes_no_volume_and_finishes_no_delete() {
        let tempdir = TempDir::new().expect("Failed to create tempdir");
        let marks = crate::infrastructure::storage::root_mark::TestStorageRootMarks::default();
        let repository = Arc::new(TestVolumeRepository::new());
        let (volume_id, directory) =
            a_volume_left_in_deleting(tempdir.path(), &marks, &repository).await;
        let status = || async {
            repository
                .find_by_id(volume_id)
                .await
                .unwrap()
                .unwrap()
                .status
        };

        // The root goes away, and the node starts again.
        let (root, away) = (tempdir.path().join("aegis"), tempdir.path().join("away"));
        std::fs::rename(&root, &away).unwrap();
        let service =
            started_local_host_service(tempdir.path(), &marks, repository.clone()).await;
        let refused = make_persistent_volume(&service, "beside")
            .await
            .expect_err("a volume was made without the root");
        assert!(
            format!("{refused:#}").contains("aegis node take-storage-root"),
            "the refusal does not name the command: {refused:#}"
        );
        assert!(!root.exists(), "the root was made again");
        assert_eq!(service.cleanup_expired_volumes().await.unwrap(), 0);
        assert_eq!(status().await, VolumeStatus::Deleting);

        // The root is back.
        std::fs::rename(&away, &root).unwrap();
        assert_eq!(service.cleanup_expired_volumes().await.unwrap(), 1);
        assert_eq!(status().await, VolumeStatus::Deleted);
        assert!(!directory.exists(), "the volume's directory is still there");
    }

    /// ADR-047, Update of 2026-12-31: under a root that holds another id, or
    /// none, no delete is finished and no volume is made.
    #[tokio::test]
    async fn a_root_with_another_id_finishes_no_delete() {
        let tempdir = TempDir::new().expect("Failed to create tempdir");
        let marks = crate::infrastructure::storage::root_mark::TestStorageRootMarks::default();
        let repository = Arc::new(TestVolumeRepository::new());
        let (volume_id, _directory) =
            a_volume_left_in_deleting(tempdir.path(), &marks, &repository).await;
        let status = || async {
            repository
                .find_by_id(volume_id)
                .await
                .unwrap()
                .unwrap()
                .status
        };

        // Another root stands in its place, with an id of its own.
        let (root, away) = (tempdir.path().join("aegis"), tempdir.path().join("away"));
        std::fs::rename(&root, &away).unwrap();
        let other = root.join("volumes");
        std::fs::create_dir_all(&other).unwrap();
        let mark = other.join(".aegis-root-id");
        std::fs::write(&mark, uuid::Uuid::new_v4().to_string()).unwrap();

        let service =
            started_local_host_service(tempdir.path(), &marks, repository.clone()).await;
        assert_eq!(service.cleanup_expired_volumes().await.unwrap(), 0);
        assert_eq!(status().await, VolumeStatus::Deleting);
        make_persistent_volume(&service, "beside")
            .await
            .expect_err("a volume was made under a root with another id");

        // A root with no id at all.
        std::fs::remove_file(&mark).unwrap();
        assert_eq!(service.cleanup_expired_volumes().await.unwrap(), 0);
        assert_eq!(status().await, VolumeStatus::Deleting);
        make_persistent_volume(&service, "beside")
            .await
            .expect_err("a volume was made under a root with no id");
        let kept = away.join(format!("volumes/{}/{}", TenantId::default(), volume_id));
        assert!(kept.is_dir(), "the volume's own directory was removed");
    }

    /// ADR-047, Update of 2026-12-31: a new installation starts on a mount
    /// point that is not there yet, makes volumes, and keeps on record the
    /// id its root holds; its next start makes and deletes volumes too.
    #[tokio::test]
    async fn a_new_installation_starts_on_its_local_storage_and_makes_volumes() {
        use crate::infrastructure::storage::root_mark::StorageRootMarks;

        let tempdir = TempDir::new().expect("Failed to create tempdir");
        let mount_point = tempdir.path().join("not-made-yet");
        let marks = crate::infrastructure::storage::root_mark::TestStorageRootMarks::default();
        let repository = Arc::new(TestVolumeRepository::new());

        let service = started_local_host_service(&mount_point, &marks, repository.clone()).await;
        let volume_id = make_persistent_volume(&service, "first")
            .await
            .expect("a volume on a new installation");
        let directory = mount_point.join(format!(
            "aegis/volumes/{}/{}",
            TenantId::default(),
            volume_id
        ));
        assert!(directory.is_dir(), "the volume's directory was not made");

        let on_the_root =
            std::fs::read_to_string(mount_point.join("aegis/volumes/.aegis-root-id"))
                .expect("the root holds its id");
        let on_record = marks
            .recorded("node-1", mount_point.to_str().unwrap())
            .await
            .unwrap()
            .expect("the id is on record");
        assert_eq!(on_the_root.trim(), on_record.to_string());

        let again = started_local_host_service(&mount_point, &marks, repository.clone()).await;
        make_persistent_volume(&again, "second")
            .await
            .expect("a volume on the second start");
        again
            .delete_volume(volume_id)
            .await
            .expect("Failed to delete volume");
        let volume = repository.find_by_id(volume_id).await.unwrap().unwrap();
        assert_eq!(volume.status, VolumeStatus::Deleted);
        assert!(!directory.exists(), "the volume's directory is still there");
    }

    /// ADR-047, Update of 2026-12-31: the first start of a node with no id
    /// on record takes the root that is there, volumes and all, and refuses
    /// nothing.
    #[tokio::test]
    async fn the_first_start_takes_the_root_that_is_there() {
        let tempdir = TempDir::new().expect("Failed to create tempdir");
        let from_before = tempdir.path().join("aegis/volumes/some-tenant/some-volume");
        std::fs::create_dir_all(&from_before).unwrap();
        let marks = crate::infrastructure::storage::root_mark::TestStorageRootMarks::default();
        let repository = Arc::new(TestVolumeRepository::new());

        let service =
            started_local_host_service(tempdir.path(), &marks, repository.clone()).await;
        make_persistent_volume(&service, "first")
            .await
            .expect("a volume on the first start");
        assert!(from_before.is_dir(), "a directory from before was removed");
        assert!(tempdir
            .path()
            .join("aegis/volumes/.aegis-root-id")
            .is_file());
    }

    /// ADR-047, Update of 2026-12-31: `aegis node take-storage-root` takes
    /// the root as it is now, made if it is absent, and its id goes on
    /// record; the node's next start makes volumes there. A root that holds
    /// an id keeps it.
    #[tokio::test]
    async fn taking_the_root_as_it_is_now_lets_the_next_start_make_volumes() {
        use crate::infrastructure::storage::root_mark::{take_root, StorageRootMarks};

        let tempdir = TempDir::new().expect("Failed to create tempdir");
        let mount_point = tempdir.path().to_str().unwrap();
        let marks = crate::infrastructure::storage::root_mark::TestStorageRootMarks::default();
        let repository = Arc::new(TestVolumeRepository::new());
        a_volume_left_in_deleting(tempdir.path(), &marks, &repository).await;

        // The root is replaced by nothing at all.
        std::fs::rename(tempdir.path().join("aegis"), tempdir.path().join("away")).unwrap();
        let service =
            started_local_host_service(tempdir.path(), &marks, repository.clone()).await;
        make_persistent_volume(&service, "beside")
            .await
            .expect_err("a volume was made without the root");

        let before = marks.recorded("node-1", mount_point).await.unwrap();
        let taken = take_root(tempdir.path()).expect("the root is taken as it is");
        assert_ne!(Some(taken), before, "the new root took the old root's id");
        marks.record("node-1", mount_point, taken).await.unwrap();
        assert_eq!(take_root(tempdir.path()).unwrap(), taken);

        let service =
            started_local_host_service(tempdir.path(), &marks, repository.clone()).await;
        make_persistent_volume(&service, "on the new root")
            .await
            .expect("a volume after the root was taken");
    }

    #[tokio::test]
    async fn test_cleanup_expired_volumes() {
        let (service, _repository, _storage_provider) = create_test_service();

        // Create ephemeral volume with 1 second TTL
        let volume_id = service
            .create_volume(
                "ephemeral-volume".to_string(),
                TenantId::default(),
                StorageClass::Ephemeral {
                    ttl: Duration::seconds(1),
                },
                100,
                VolumeOwnership::Execution {
                    execution_id: ExecutionId::new(),
                },
            )
            .await
            .expect("Failed to create volume");

        // Wait for TTL to expire
        tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;

        // Run cleanup
        let count = service
            .cleanup_expired_volumes()
            .await
            .expect("Cleanup failed");

        assert_eq!(count, 1, "Should have cleaned up 1 expired volume");

        // Verify volume deleted
        let volume = service
            .get_volume(volume_id)
            .await
            .expect("Volume not found");
        assert!(!volume.can_attach(), "Expired volume should be deleted");
    }

    #[tokio::test]
    async fn test_create_volumes_for_execution_local_host_with_local_tenant() {
        let (service, repository, tempdir) = create_local_host_test_service();
        let execution_id = ExecutionId::new();
        let tenant_id = TenantId::consumer();
        let volume_specs = vec![VolumeSpec {
            name: "workspace".to_string(),
            storage_class: "ephemeral".to_string(),
            volume_type: "local_host".to_string(),
            provider: None,
            config: None,
            mount_path: "/workspace".to_string(),
            access_mode: "read-write".to_string(),
            size_limit: "1Gi".to_string(),
            ttl_hours: Some(1),
        }];

        let volumes = service
            .create_volumes_for_execution(
                execution_id,
                tenant_id.clone(),
                &volume_specs,
                "local_host",
            )
            .await
            .expect("Failed to create local_host volumes");

        assert_eq!(volumes.len(), 1);
        assert_eq!(volumes[0].tenant_id, tenant_id);

        let volume = repository
            .find_by_id(volumes[0].id)
            .await
            .expect("Repository error")
            .expect("Volume not found");

        assert_eq!(volume.name, "workspace");
        assert_eq!(volume.tenant_id, TenantId::consumer());

        let expected_dir = tempdir.path().join(format!(
            "aegis/volumes/{}/{}",
            TenantId::consumer(),
            volume.id
        ));
        assert!(
            expected_dir.is_dir(),
            "Expected local_host directory to exist at {}",
            expected_dir.display()
        );
    }

    fn custom_volume_spec(volume_type: &str, config: serde_json::Value) -> VolumeSpec {
        VolumeSpec {
            name: "data".to_string(),
            storage_class: "persistent".to_string(),
            volume_type: volume_type.to_string(),
            provider: None,
            config: Some(config),
            mount_path: "/data".to_string(),
            access_mode: "read-write".to_string(),
            size_limit: "1Gi".to_string(),
            ttl_hours: None,
        }
    }

    /// zaru ITEM-1521: a tenant's agent manifest never names a storage path
    /// or another node's volume. A hostPath or seal volume is refused for
    /// every tenant but the platform's own, and no volume is recorded.
    #[tokio::test]
    async fn a_tenants_host_path_or_seal_volume_is_refused() {
        let (service, repository, _tempdir) = create_local_host_test_service();
        for tenant_id in [
            TenantId::consumer(),
            TenantId::for_consumer_user("item-1521").unwrap(),
        ] {
            for spec in [
                custom_volume_spec("hostPath", serde_json::json!({ "path": "/aegis/volumes" })),
                custom_volume_spec(
                    "seal",
                    serde_json::json!({
                        "node_id": "another-node",
                        "volume_id": VolumeId::new().to_string(),
                    }),
                ),
            ] {
                let refused = service
                    .create_volumes_for_execution(
                        ExecutionId::new(),
                        tenant_id.clone(),
                        std::slice::from_ref(&spec),
                        "local_host",
                    )
                    .await
                    .expect_err("a tenant's hostPath or seal volume is refused");
                assert!(
                    refused
                        .to_string()
                        .contains("only the platform's own agents"),
                    "{tenant_id} {}: {refused}",
                    spec.volume_type
                );
            }
        }
        assert!(
            repository.volumes.lock().await.is_empty(),
            "a volume was recorded"
        );
    }

    /// The platform's own agents keep hostPath volumes, at a plain storage
    /// path only (zaru ITEM-1521).
    #[tokio::test]
    async fn a_platform_host_path_volume_takes_only_a_plain_path() {
        let (service, _repository, _tempdir) = create_local_host_test_service();
        let climbing =
            custom_volume_spec("hostPath", serde_json::json!({ "path": "/aegis/../etc" }));
        let refused = service
            .create_volumes_for_execution(
                ExecutionId::new(),
                TenantId::system(),
                std::slice::from_ref(&climbing),
                "local_host",
            )
            .await
            .expect_err("a dot segment is refused");
        assert!(refused.to_string().contains("not a plain"), "{refused}");

        let plain = custom_volume_spec("hostPath", serde_json::json!({ "path": "/platform/data" }));
        let volumes = service
            .create_volumes_for_execution(
                ExecutionId::new(),
                TenantId::system(),
                std::slice::from_ref(&plain),
                "local_host",
            )
            .await
            .expect("a plain path is taken");
        assert_eq!(
            volumes[0].backend,
            VolumeBackend::HostPath {
                path: PathBuf::from("/platform/data")
            }
        );
    }

    /// zaru ITEM-1721: on a local single-tenant node that allows a host
    /// path prefix, the tenant's hostPath volume under it is created, and
    /// one outside it is refused by the same predicate deploy asks.
    #[tokio::test]
    async fn a_local_nodes_allowed_host_path_is_created_for_its_tenant() {
        let (service, _repository, _tempdir) = create_local_host_test_service();
        let service =
            service.with_tenant_host_paths(crate::domain::agent::TenantHostPaths::allowed_under(
                vec!["/home/owner/projects".to_string()],
                Vec::new(),
            ));
        let inside = custom_volume_spec(
            "hostPath",
            serde_json::json!({ "path": "/home/owner/projects/app" }),
        );
        let volumes = service
            .create_volumes_for_execution(
                ExecutionId::new(),
                TenantId::consumer(),
                std::slice::from_ref(&inside),
                "local_host",
            )
            .await
            .expect("an allowed host path is created");
        assert_eq!(
            volumes[0].backend,
            VolumeBackend::HostPath {
                path: PathBuf::from("/home/owner/projects/app")
            }
        );

        let outside =
            custom_volume_spec("hostPath", serde_json::json!({ "path": "/aegis/volumes" }));
        let refused = service
            .create_volumes_for_execution(
                ExecutionId::new(),
                TenantId::consumer(),
                std::slice::from_ref(&outside),
                "local_host",
            )
            .await
            .expect_err("a host path outside the allowed prefixes is refused");
        assert!(
            refused
                .to_string()
                .contains("only the platform's own agents"),
            "{refused}"
        );
    }

    #[tokio::test]
    async fn test_create_volume_surfaces_repository_failure_details() {
        let repository = Arc::new(FailingVolumeRepository);
        let storage_provider = Arc::new(TestStorageProvider::new());
        let event_bus = Arc::new(EventBus::with_default_capacity());

        let service = StandardVolumeService::new(
            repository,
            storage_provider,
            event_bus,
            "http://localhost:8888".to_string(),
            "local_host",
        )
        .expect("Failed to create test service");

        let err = service
            .create_volume(
                "workspace".to_string(),
                TenantId::consumer(),
                StorageClass::ephemeral_hours(1),
                100,
                VolumeOwnership::Execution {
                    execution_id: ExecutionId::new(),
                },
            )
            .await
            .expect_err("repository save should fail");

        let err_text = err.to_string();
        assert!(err_text.contains("Failed to save volume to repository"));
        assert!(err
            .chain()
            .any(|cause| cause.to_string().contains("synthetic repository failure")));
    }

    #[tokio::test]
    async fn test_persist_external_volume_creates_directory() {
        let (service, _repository, storage_provider) = create_test_service();

        let volume_id = VolumeId::new();
        let tenant_id = TenantId::default();
        let remote_path = format!("/aegis/volumes/{tenant_id}/{volume_id}");

        service
            .persist_external_volume(
                volume_id,
                "workspace".to_string(),
                tenant_id.clone(),
                remote_path.clone(),
                512 * 1024 * 1024,
                VolumeOwnership::Execution {
                    execution_id: ExecutionId::new(),
                },
            )
            .await
            .expect("persist_external_volume should succeed");

        let directories = storage_provider.directories.lock().await;
        assert!(
            directories.contains_key(&remote_path),
            "storage provider must have created the directory at {remote_path}"
        );
    }

    #[tokio::test]
    async fn test_persist_external_volume_idempotent_on_existing_directory() {
        let (service, _repository, storage_provider) = create_test_service();

        let volume_id = VolumeId::new();
        let tenant_id = TenantId::default();
        let remote_path = format!("/aegis/volumes/{tenant_id}/{volume_id}");

        // Pre-create the directory to simulate it already existing.
        storage_provider
            .create_directory(&remote_path)
            .await
            .expect("pre-create should succeed");

        // persist_external_volume must succeed even when the directory already exists.
        // The SeaweedFS provider treats a 409 conflict as success; the TestStorageProvider
        // returns AlreadyExists, so we ignore that specific error to mirror production
        // behaviour.
        let result = service
            .persist_external_volume(
                volume_id,
                "workspace".to_string(),
                tenant_id.clone(),
                remote_path.clone(),
                512 * 1024 * 1024,
                VolumeOwnership::Execution {
                    execution_id: ExecutionId::new(),
                },
            )
            .await;

        // The only acceptable errors are those originating from AlreadyExists —
        // any other error is a regression.
        if let Err(ref e) = result {
            let is_already_exists = e
                .chain()
                .any(|cause| cause.to_string().contains("already exists"));
            assert!(
                is_already_exists,
                "unexpected error from persist_external_volume on existing dir: {e}"
            );
        }
    }

    #[tokio::test]
    async fn test_persist_external_volume_saves_to_db() {
        let (service, repository, _storage_provider) = create_test_service();

        let volume_id = VolumeId::new();
        let tenant_id = TenantId::default();
        let remote_path = format!("/aegis/volumes/{tenant_id}/{volume_id}");
        let execution_id = ExecutionId::new();

        service
            .persist_external_volume(
                volume_id,
                "workspace".to_string(),
                tenant_id.clone(),
                remote_path.clone(),
                512 * 1024 * 1024,
                VolumeOwnership::Execution { execution_id },
            )
            .await
            .expect("persist_external_volume should succeed");

        let volume = repository
            .find_by_id(volume_id)
            .await
            .expect("repository error")
            .expect("volume not found in repository");

        assert_eq!(volume.id, volume_id);
        assert_eq!(volume.tenant_id, tenant_id);
        assert_eq!(
            volume.status,
            crate::domain::volume::VolumeStatus::Available
        );

        // Verify the backend carries the correct remote_path.
        match &volume.backend {
            VolumeBackend::SeaweedFS {
                remote_path: stored_path,
                ..
            } => assert_eq!(stored_path, &remote_path),
            other => panic!("unexpected backend variant: {other:?}"),
        }
    }

    /// Regression: calling persist_external_volume twice with the same volume_id
    /// but a different name (as happens in multi-state workflows where each state
    /// gets its own execution_id appended to the name) must succeed without error.
    /// Before the fix, the second call hit a unique-constraint violation.
    #[tokio::test]
    async fn test_persist_external_volume_idempotent_across_states() {
        let (service, repository, _storage_provider) = create_test_service();

        let volume_id = VolumeId::new();
        let tenant_id = TenantId::default();
        let remote_path = format!("/aegis/volumes/{tenant_id}/{volume_id}");

        let exec_id_1 = ExecutionId::new();
        let exec_id_2 = ExecutionId::new();

        // First state transition — persists the volume.
        service
            .persist_external_volume(
                volume_id,
                format!("workspace-{exec_id_1}"),
                tenant_id.clone(),
                remote_path.clone(),
                256 * 1024 * 1024,
                VolumeOwnership::Execution {
                    execution_id: exec_id_1,
                },
            )
            .await
            .expect("first persist should succeed");

        // Second state transition — same volume_id, different name & ownership.
        service
            .persist_external_volume(
                volume_id,
                format!("workspace-{exec_id_2}"),
                tenant_id.clone(),
                remote_path.clone(),
                256 * 1024 * 1024,
                VolumeOwnership::Execution {
                    execution_id: exec_id_2,
                },
            )
            .await
            .expect("second persist with same volume_id must not fail");

        // The original record should still be intact (idempotency — first write wins).
        let volume = repository
            .find_by_id(volume_id)
            .await
            .expect("repository error")
            .expect("volume should exist");

        assert_eq!(volume.id, volume_id);
        // Name should be from the first persist (skip, not overwrite).
        assert!(
            volume.name.contains(&exec_id_1.to_string()),
            "volume name should retain the first execution's name, got: {}",
            volume.name
        );
    }

    /// The service on the `opendal` storage mode, over `storage`.
    fn create_opendal_test_service(
        storage: Arc<dyn StorageProvider>,
    ) -> (StandardVolumeService, Arc<TestVolumeRepository>) {
        let repository = Arc::new(TestVolumeRepository::new());
        let service = StandardVolumeService::new(
            repository.clone(),
            storage,
            Arc::new(EventBus::with_default_capacity()),
            "http://localhost:8888".to_string(),
            "opendal",
        )
        .expect("Failed to create opendal test service");
        (service, repository)
    }

    /// On the `opendal` storage mode the file gateway keeps a volume's files
    /// under `/aegis/opendal/volumes/<tenant>/<volume>`: a delete of the
    /// volume removes them (aegis-architecture ITEM-622).
    #[tokio::test]
    async fn a_deleted_volume_on_the_opendal_mode_has_no_files_left() {
        use crate::domain::events::StorageEvent;
        use crate::domain::fsal::{AegisFSAL, EventPublisher};
        use crate::infrastructure::storage::{create_storage_provider, StorageBackend};

        struct NoEvents;

        #[async_trait]
        impl EventPublisher for NoEvents {
            async fn publish_storage_event(&self, _event: StorageEvent) {}
        }

        let storage = create_storage_provider(StorageBackend::OpenDal {
            provider: "memory".to_string(),
            options: HashMap::new(),
        })
        .expect("the memory scheme is registered");
        let (service, repository) = create_opendal_test_service(storage.clone());
        let tenant_id = TenantId::default();
        let volume_id = service
            .create_volume(
                "notes".to_string(),
                tenant_id.clone(),
                StorageClass::persistent(),
                100,
                VolumeOwnership::persistent("alice"),
            )
            .await
            .expect("Failed to create volume");

        // A file, written as a person writes one: through the file gateway.
        let fsal = AegisFSAL::new(
            storage.clone(),
            repository.clone(),
            Arc::new(parking_lot::RwLock::new(HashMap::new())),
            Arc::new(NoEvents),
        );
        let volume = fsal
            .authorize_for_user(&tenant_id, "alice", &volume_id)
            .await
            .expect("the owner reaches the volume");
        let file = format!("/aegis/opendal/volumes/{tenant_id}/{volume_id}/notes/a.txt");
        let admission = fsal
            .admit_user_write(&volume, &file, 5)
            .await
            .expect("the write is within the quota");
        fsal.write_for_user(&volume, "alice", "/notes/a.txt", b"hello", &admission)
            .await
            .expect("the file is written");
        storage
            .stat(&file)
            .await
            .expect("the file lies under the volume's directory");

        service
            .delete_volume(volume_id)
            .await
            .expect("Failed to delete volume");

        let volume = repository.find_by_id(volume_id).await.unwrap().unwrap();
        assert_eq!(volume.status, VolumeStatus::Deleted);
        let left = storage.stat(&file).await;
        assert!(
            matches!(left, Err(StorageError::NotFound(_))),
            "the file is still in the storage: {left:?}"
        );
    }

    /// On the `opendal` storage mode too, a storage that refuses the removal
    /// leaves the volume in `Deleting`, and the next clean-up pass finishes
    /// it (aegis-architecture ITEM-622, as ITEM-372 for the other backends).
    #[tokio::test]
    async fn a_refused_removal_on_the_opendal_mode_is_finished_by_the_next_pass() {
        use std::sync::atomic::Ordering;

        let storage = Arc::new(TestStorageProvider::new());
        let (service, repository) = create_opendal_test_service(storage.clone());
        let volume_id = service
            .create_volume(
                "kept-volume".to_string(),
                TenantId::default(),
                StorageClass::persistent(),
                100,
                VolumeOwnership::persistent("test-owner"),
            )
            .await
            .expect("Failed to create volume");
        let files = format!(
            "/aegis/opendal/volumes/{}/{}",
            TenantId::default(),
            volume_id
        );
        storage.create_directory(&files).await.unwrap();
        let status = || async {
            repository
                .find_by_id(volume_id)
                .await
                .expect("Repository error")
                .expect("Volume not found")
                .status
        };

        storage.refuse_deletes.store(true, Ordering::SeqCst);
        service
            .delete_volume(volume_id)
            .await
            .expect_err("a delete whose files stay is not answered as done");
        assert_eq!(status().await, VolumeStatus::Deleting);
        assert_eq!(service.cleanup_expired_volumes().await.unwrap(), 0);
        assert_eq!(status().await, VolumeStatus::Deleting);
        assert!(storage.directories.lock().await.contains_key(&files));

        storage.refuse_deletes.store(false, Ordering::SeqCst);
        assert_eq!(service.cleanup_expired_volumes().await.unwrap(), 1);
        assert_eq!(status().await, VolumeStatus::Deleted);
        assert!(!storage.directories.lock().await.contains_key(&files));
        assert_eq!(service.cleanup_expired_volumes().await.unwrap(), 0);
    }

    /// An `OpenDal` volume whose record names a store of its own (a
    /// manifest's `config`) has its files in the node's storage all the
    /// same, under the volume's own tenant and id: its delete removes them
    /// (aegis-architecture ITEM-622, event 8).
    #[tokio::test]
    async fn a_delete_removes_the_nodes_files_of_a_volume_that_names_a_store_of_its_own() {
        let storage = Arc::new(TestStorageProvider::new());
        let (service, repository) = create_opendal_test_service(storage.clone());
        let mut volume = Volume::new(
            "own-store".to_string(),
            TenantId::default(),
            StorageClass::persistent(),
            VolumeBackend::OpenDal {
                provider: "s3".to_string(),
                config: Some(serde_json::json!({ "bucket": "a-bucket" })),
                cache_path: None,
            },
            1024 * 1024,
            VolumeOwnership::persistent("test-owner"),
        )
        .unwrap();
        volume.mark_available().unwrap();
        repository.save(&volume).await.unwrap();
        let files = format!("/aegis/opendal/volumes/{}/{}", volume.tenant_id, volume.id);
        storage.create_directory(&files).await.unwrap();

        service.delete_volume(volume.id).await.unwrap();

        let deleted = repository.find_by_id(volume.id).await.unwrap().unwrap();
        assert_eq!(deleted.status, VolumeStatus::Deleted);
        assert!(!storage.directories.lock().await.contains_key(&files));
    }

    /// ITEM-733: on host-folder storage a person's volume is listed with the
    /// bytes it holds. One of a host path that a manifest named, and one on
    /// another node, are not measured by this node's storage: they are listed
    /// as not read, never as 0.
    #[tokio::test]
    async fn a_persons_volumes_are_listed_with_what_they_hold_or_as_not_read() {
        use crate::application::user_volume_service::UserVolumeService;
        use crate::domain::volume::StorageTierLimits;

        let (service, repository, tempdir) = create_local_host_test_service();
        let tenant_id = TenantId::default();
        let held = service
            .create_volume(
                "held".to_string(),
                tenant_id.clone(),
                StorageClass::persistent(),
                100,
                VolumeOwnership::persistent("alice"),
            )
            .await
            .expect("Failed to create volume");
        let folder = tempdir
            .path()
            .join(format!("aegis/volumes/{tenant_id}/{held}/notes"));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("a.txt"), [7u8; 345]).unwrap();

        let mut not_read = Vec::new();
        for (name, backend) in [
            (
                "named",
                VolumeBackend::HostPath {
                    path: PathBuf::from("/srv/named"),
                },
            ),
            (
                "elsewhere",
                VolumeBackend::Seal {
                    node_id: "node-2".to_string(),
                    remote_volume_id: VolumeId::new(),
                },
            ),
        ] {
            let mut volume = Volume::new(
                name.to_string(),
                tenant_id.clone(),
                StorageClass::persistent(),
                backend,
                1024 * 1024,
                VolumeOwnership::persistent("alice"),
            )
            .unwrap();
            volume.mark_available().unwrap();
            repository.save(&volume).await.unwrap();
            not_read.push(volume.id);
        }

        assert_eq!(service.get_volume_usage(held).await.unwrap(), 345);
        for id in &not_read {
            let usage = service.get_volume_usage(*id).await;
            assert!(usage.is_err(), "{usage:?}");
        }

        let people = UserVolumeService::new(
            repository.clone(),
            Arc::new(service),
            Arc::new(EventBus::with_default_capacity()),
            StorageTierLimits::default(),
        );
        let listed = people
            .list_volumes_with_usage(&tenant_id, "alice")
            .await
            .expect("the person's volumes");
        assert_eq!(listed.len(), 3);
        for entry in listed {
            let is_read = entry.volume.id == held;
            assert_eq!(
                entry.used_bytes,
                is_read.then_some(345),
                "{}",
                entry.volume.name
            );
            assert_eq!(entry.usage_incomplete(), !is_read, "{}", entry.volume.name);
        }
    }

    /// ITEM-733: on the `opendal` storage mode a volume's used bytes are
    /// those under the directory the file gateway writes its files to.
    #[tokio::test]
    async fn a_volumes_used_bytes_on_the_opendal_mode_are_what_it_holds() {
        use crate::infrastructure::storage::{create_storage_provider, StorageBackend};

        let storage = create_storage_provider(StorageBackend::OpenDal {
            provider: "memory".to_string(),
            options: HashMap::new(),
        })
        .expect("the memory scheme is registered");
        let (service, _repository) = create_opendal_test_service(storage.clone());
        let tenant_id = TenantId::default();
        let volume_id = service
            .create_volume(
                "notes".to_string(),
                tenant_id.clone(),
                StorageClass::persistent(),
                100,
                VolumeOwnership::persistent("alice"),
            )
            .await
            .expect("Failed to create volume");
        assert_eq!(service.get_volume_usage(volume_id).await.unwrap(), 0);

        storage
            .write_new_file(
                &format!("/aegis/opendal/volumes/{tenant_id}/{volume_id}/notes/a.txt"),
                0o644,
                bytes::Bytes::from_static(b"hello"),
            )
            .await
            .expect("the file is written");
        assert_eq!(service.get_volume_usage(volume_id).await.unwrap(), 5);
    }

    /// A volume of a host path that a manifest named: its delete ends the
    /// record and removes nothing, neither at the named place nor at the same
    /// path under the storage's root (aegis-architecture ITEM-623).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_delete_keeps_the_directory_a_manifest_named() {
        let (service, repository, tempdir) = create_local_host_test_service();
        let named = tempfile::Builder::new()
            .prefix("named")
            .tempdir()
            .expect("the named place");
        std::fs::write(named.path().join("kept.txt"), b"kept").unwrap();
        // The same path once more, under the storage's root.
        let under_root = tempdir.path().join(
            named
                .path()
                .strip_prefix("/")
                .expect("the named place is an absolute path"),
        );
        std::fs::create_dir_all(&under_root).unwrap();
        std::fs::write(under_root.join("kept.txt"), b"kept").unwrap();

        let mut volume = Volume::new(
            "named".to_string(),
            TenantId::system(),
            StorageClass::persistent(),
            VolumeBackend::HostPath {
                path: named.path().to_path_buf(),
            },
            1024 * 1024,
            VolumeOwnership::persistent("test-owner"),
        )
        .unwrap();
        volume.mark_available().unwrap();
        repository.save(&volume).await.unwrap();

        service.delete_volume(volume.id).await.unwrap();

        let deleted = repository.find_by_id(volume.id).await.unwrap().unwrap();
        assert_eq!(deleted.status, VolumeStatus::Deleted);
        assert!(
            named.path().join("kept.txt").exists(),
            "the named place lost a file"
        );
        assert!(
            under_root.join("kept.txt").exists(),
            "the same path under the storage's root lost a file"
        );
    }

    /// On the local storage mode a volume's own directory, which its record
    /// gives by the volume's tenant and id, is removed by its delete.
    #[tokio::test]
    async fn a_delete_on_the_local_storage_removes_the_volumes_own_directory() {
        let (service, repository, tempdir) = create_local_host_test_service();
        let volume_id = service
            .create_volume(
                "local".to_string(),
                TenantId::default(),
                StorageClass::persistent(),
                100,
                VolumeOwnership::persistent("test-owner"),
            )
            .await
            .expect("Failed to create volume");
        let directory = tempdir.path().join(format!(
            "aegis/volumes/{}/{}",
            TenantId::default(),
            volume_id
        ));
        std::fs::write(directory.join("a.txt"), b"hello").expect("a file in the volume");

        service
            .delete_volume(volume_id)
            .await
            .expect("Failed to delete volume");

        let deleted = repository.find_by_id(volume_id).await.unwrap().unwrap();
        assert_eq!(deleted.status, VolumeStatus::Deleted);
        assert!(!directory.exists(), "the volume's directory is still there");
    }
}

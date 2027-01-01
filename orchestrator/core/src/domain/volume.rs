// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Volume Domain Aggregate (BC-7, ADR-032/036)
//!
//! Defines the `Volume` aggregate root and its associated value objects for
//! the Storage Gateway bounded context.
//!
//! ## Storage Classes
//!
//! | Class | Lifecycle | Notes |
//! |-------|-----------|-------|
//! | `Ephemeral` | TTL-based; GC on schedule | Created and destroyed per execution |
//! | `Persistent` | Manual deletion only | Survives execution; referenced by name |
//!
//! ## Volume Ownership
//!
//! `VolumeOwnership` tracks whether a volume belongs to a specific `Execution`
//! (ephemeral) or is a named persistent volume. Used by `VolumeService` to
//! resolve volumes during execution provisioning.
//!
//! ## NFS Integration
//!
//! Volumes are mounted into agent containers via the NFS Server Gateway
//! (ADR-036). The `Volume.remote_path` field is the NFS export path;
//! `VolumeMount.mount_point` is the path inside the container.
//!
//! See ADR-032 (Unified Storage via SeaweedFS), ADR-036 (NFS Server Gateway),
//! AGENTS.md §Volume, AGENTS.md §StorageClass.

pub use crate::domain::shared_kernel::{TenantId, VolumeId};

use crate::domain::cluster::NodeId;
use crate::domain::iam::ZaruTier;
use crate::domain::shared_kernel::ExecutionId;
use crate::domain::tenancy::{TenantQuotas, TenantTier};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use thiserror::Error;
use uuid::Uuid;

/// Storage classification for volume lifecycle management
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum StorageClass {
    /// Ephemeral storage with automatic TTL-based cleanup
    Ephemeral {
        /// Time-to-live duration for auto-cleanup
        #[serde(with = "duration_serialization")]
        ttl: Duration,
    },
    /// Persistent storage with no expiration
    Persistent,
}

impl StorageClass {
    /// Create ephemeral storage class with specified TTL
    pub fn ephemeral(ttl: Duration) -> Self {
        Self::Ephemeral { ttl }
    }

    /// Create ephemeral storage class with TTL in hours
    pub fn ephemeral_hours(hours: i64) -> Self {
        Self::Ephemeral {
            ttl: Duration::hours(hours),
        }
    }

    /// Create persistent storage class
    pub fn persistent() -> Self {
        Self::Persistent
    }

    /// Check if storage class is ephemeral
    pub fn is_ephemeral(&self) -> bool {
        matches!(self, Self::Ephemeral { .. })
    }

    /// Get TTL if ephemeral, None otherwise
    pub fn ttl(&self) -> Option<Duration> {
        match self {
            Self::Ephemeral { ttl } => Some(*ttl),
            Self::Persistent => None,
        }
    }

    /// Calculate expiration timestamp from creation time; `None` for a TTL
    /// that ends past the last date there is
    pub fn calculate_expiry(&self, created_at: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match self {
            Self::Ephemeral { ttl } => created_at.checked_add_signed(*ttl),
            Self::Persistent => None,
        }
    }
}

impl Default for StorageClass {
    fn default() -> Self {
        Self::ephemeral_hours(24) // Default: 24 hour TTL
    }
}

/// Duration serialization module for chrono::Duration
mod duration_serialization {
    use chrono::Duration;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(duration: &Duration, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        // Serialize as ISO 8601 duration string (e.g., "PT24H")
        let hours = duration.num_hours();
        let remaining_minutes = duration.num_minutes() % 60;
        let duration_str = if remaining_minutes == 0 {
            format!("PT{hours}H")
        } else {
            format!("PT{hours}H{remaining_minutes}M")
        };
        serializer.serialize_str(&duration_str)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Duration, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        parse_iso8601_duration(&s).map_err(serde::de::Error::custom)
    }

    /// What a text that is no duration is told. No part of the text is in it:
    /// the refusal of a manifest is kept in records and logs.
    const NO_DURATION: &str = "a duration such as PT24H or PT1H30M belongs here";

    fn parse_iso8601_duration(s: &str) -> Result<Duration, &'static str> {
        // Simple ISO 8601 duration parser (supports PTnHnM format)
        if !s.starts_with("PT") {
            return Err(NO_DURATION);
        }

        let rest = &s[2..];
        let mut hours = 0i64;
        let mut minutes = 0i64;

        let parts: Vec<&str> = rest.split('H').collect();
        if parts.len() == 2 {
            hours = parts[0].parse().map_err(|_| NO_DURATION)?;
            if !parts[1].is_empty() {
                let min_part = parts[1].trim_end_matches('M');
                if !min_part.is_empty() {
                    minutes = min_part.parse().map_err(|_| NO_DURATION)?;
                }
            }
        } else if rest.ends_with('H') {
            hours = rest
                .trim_end_matches('H')
                .parse()
                .map_err(|_| NO_DURATION)?;
        } else if rest.ends_with('M') {
            minutes = rest
                .trim_end_matches('M')
                .parse()
                .map_err(|_| NO_DURATION)?;
        } else {
            return Err(NO_DURATION);
        }

        let hours = Duration::try_hours(hours).ok_or(NO_DURATION)?;
        let minutes = Duration::try_minutes(minutes).ok_or(NO_DURATION)?;
        hours.checked_add(&minutes).ok_or(NO_DURATION)
    }
}

/// Volume access mode
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum AccessMode {
    /// Read-only access
    ReadOnly,
    /// Read-write access
    #[default]
    ReadWrite,
}

impl AccessMode {
    pub fn is_writable(&self) -> bool {
        matches!(self, Self::ReadWrite)
    }
}

/// SeaweedFS filer endpoint
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilerEndpoint {
    /// Filer URL (e.g., "http://localhost:8888")
    pub url: String,
}

impl FilerEndpoint {
    /// Create new filer endpoint with validation
    pub fn new(url: impl Into<String>) -> Result<Self, VolumeError> {
        let url = url.into();

        // Basic URL validation
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err(VolumeError::InvalidFilerEndpoint(
                "Filer URL must start with http:// or https://".to_string(),
            ));
        }

        Ok(Self { url })
    }

    /// Get the filer host (hostname:port)
    pub fn host(&self) -> Result<String, VolumeError> {
        let parsed = reqwest::Url::parse(&self.url)
            .map_err(|e| VolumeError::InvalidFilerEndpoint(e.to_string()))?;

        let host = parsed
            .host_str()
            .ok_or_else(|| VolumeError::InvalidFilerEndpoint("No host in URL".to_string()))?;

        let port = parsed.port().unwrap_or(8888);

        Ok(format!("{host}:{port}"))
    }
}

impl std::fmt::Display for FilerEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.url)
    }
}

/// Volume mount specification
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeMount {
    /// Volume ID to mount
    pub volume_id: VolumeId,

    /// Mount point path inside container/VM
    pub mount_point: PathBuf,

    /// Access mode (read-only or read-write)
    pub access_mode: AccessMode,

    /// Filer endpoint for NFS mounting
    pub filer_endpoint: FilerEndpoint,

    /// Remote path on SeaweedFS filer
    pub remote_path: String,

    /// The volume this is a mount of, where `volume_id` is an id of the
    /// mount's own (a judge's mount of its worker's volume).
    pub stands_for: Option<VolumeId>,
}

impl VolumeMount {
    /// Create a new volume mount
    pub fn new(
        volume_id: VolumeId,
        mount_point: PathBuf,
        access_mode: AccessMode,
        filer_endpoint: FilerEndpoint,
        remote_path: String,
    ) -> Self {
        Self {
            volume_id,
            mount_point,
            access_mode,
            filer_endpoint,
            remote_path,
            stands_for: None,
        }
    }

    /// The mount, whose `volume_id` is its own, as one of `volume`.
    pub fn standing_for(mut self, volume: VolumeId) -> Self {
        self.stands_for = Some(volume);
        self
    }

    /// The volume on record that this is a mount of.
    pub fn stored_volume_id(&self) -> VolumeId {
        self.stands_for.unwrap_or(self.volume_id)
    }
}

/// The storage `tier` is sold, in bytes: [`TenantQuotas::max_storage_gb`],
/// the one place the plans' storage is written down.
fn storage_sold_bytes(tier: TenantTier) -> u64 {
    const BYTES_PER_GB: f64 = 1024.0 * 1024.0 * 1024.0;
    (TenantQuotas::for_tier(&tier).max_storage_gb * BYTES_PER_GB) as u64
}

/// Per-tier storage quota limits
#[derive(Debug, Clone, PartialEq)]
pub struct TierStorageLimit {
    pub max_volumes: u32,
    pub total_storage_bytes: u64,
    pub max_file_size_bytes: u64,
}

/// Storage limits indexed by ZaruTier
#[derive(Debug, Clone)]
pub struct StorageTierLimits {
    pub limits: std::collections::HashMap<ZaruTier, TierStorageLimit>,
}

impl Default for StorageTierLimits {
    fn default() -> Self {
        let mut limits = std::collections::HashMap::new();
        limits.insert(
            ZaruTier::Free,
            TierStorageLimit {
                max_volumes: 2,
                total_storage_bytes: storage_sold_bytes(TenantTier::Free),
                max_file_size_bytes: 50 * 1024 * 1024,
            },
        );
        limits.insert(
            ZaruTier::Pro,
            TierStorageLimit {
                max_volumes: 10,
                total_storage_bytes: storage_sold_bytes(TenantTier::Pro),
                max_file_size_bytes: 500 * 1024 * 1024,
            },
        );
        limits.insert(
            ZaruTier::Business,
            TierStorageLimit {
                max_volumes: 50,
                // More than is sold: the sold number would lower this one, and
                // a person may already hold more than it (ITEM-387).
                total_storage_bytes: 100 * 1024 * 1024 * 1024,
                max_file_size_bytes: 2 * 1024 * 1024 * 1024,
            },
        );
        limits.insert(
            ZaruTier::Enterprise,
            TierStorageLimit {
                max_volumes: u32::MAX,
                // More than is sold, as for Business (ITEM-387).
                total_storage_bytes: u64::MAX,
                max_file_size_bytes: u64::MAX,
            },
        );
        Self { limits }
    }
}

/// Current quota consumption for a user within a tenant
#[derive(Debug, Clone)]
pub struct QuotaUsage {
    pub volume_count: u32,
    pub total_bytes_used: u64,
    pub tier_limit: TierStorageLimit,
}

impl QuotaUsage {
    pub fn is_at_limit(&self) -> bool {
        self.volume_count >= self.tier_limit.max_volumes
            || self.total_bytes_used >= self.tier_limit.total_storage_bytes
    }
}

/// Volume ownership model
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum VolumeOwnership {
    /// Owned by a single agent execution (auto-cleanup on execution end)
    Execution { execution_id: ExecutionId },
    /// Shared across workflow execution (auto-cleanup on workflow end)
    WorkflowExecution { workflow_execution_id: Uuid },
    /// User-owned persistent volume (manual cleanup only)
    Persistent { owner: String },
}

impl VolumeOwnership {
    /// Create execution-scoped ownership
    pub fn execution(execution_id: ExecutionId) -> Self {
        Self::Execution { execution_id }
    }

    /// Create workflow-scoped ownership
    pub fn workflow(workflow_execution_id: Uuid) -> Self {
        Self::WorkflowExecution {
            workflow_execution_id,
        }
    }

    /// Create persistent user-owned volume
    pub fn persistent(owner: impl Into<String>) -> Self {
        Self::Persistent {
            owner: owner.into(),
        }
    }

    /// Get execution ID if execution-scoped
    pub fn execution_id(&self) -> Option<ExecutionId> {
        match self {
            Self::Execution { execution_id } => Some(*execution_id),
            _ => None,
        }
    }

    /// Get workflow execution ID if workflow-scoped
    pub fn workflow_execution_id(&self) -> Option<Uuid> {
        match self {
            Self::WorkflowExecution {
                workflow_execution_id,
            } => Some(*workflow_execution_id),
            _ => None,
        }
    }
}

/// The storage backend hosting the volume
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum VolumeBackend {
    /// Standard SeaweedFS volume (ADR-032)
    SeaweedFS {
        filer_endpoint: FilerEndpoint,
        remote_path: String,
    },
    /// Local Host path (ADR-047)
    HostPath { path: PathBuf },
    /// Cloud APIs via OpenDAL (ADR-047)
    OpenDal {
        provider: String,
        config: Option<serde_json::Value>,
        /// Optional internal caching path
        cache_path: Option<String>,
    },
    /// Remote Orchestrator Node via SEAL (ADR-047)
    Seal {
        node_id: String,
        remote_volume_id: VolumeId,
    },
}

impl VolumeBackend {
    pub fn seaweedfs(filer_endpoint: FilerEndpoint, remote_path: String) -> Self {
        Self::SeaweedFS {
            filer_endpoint,
            remote_path,
        }
    }
}

/// Volume status lifecycle
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VolumeStatus {
    /// Volume is being created
    Creating,
    /// Volume is available for mounting
    Available,
    /// Volume is currently attached to an instance
    Attached,
    /// Volume is detached but still exists
    Detached,
    /// Volume is being deleted
    Deleting,
    /// Volume has been deleted
    Deleted,
    /// Volume creation or operation failed
    Failed,
}

impl VolumeStatus {
    pub fn can_attach(&self) -> bool {
        matches!(self, Self::Available | Self::Detached)
    }

    pub fn can_detach(&self) -> bool {
        matches!(self, Self::Attached)
    }

    pub fn can_delete(&self) -> bool {
        !matches!(self, Self::Deleting | Self::Deleted)
    }

    /// Whether a volume stored in this status may be saved in `next`: a
    /// deletion only moves on, to `Deleted`, and that is final. Every
    /// `VolumeRepository` holds a save to it.
    pub fn may_be_saved_as(&self, next: Self) -> bool {
        match self {
            Self::Deleting => matches!(next, Self::Deleting | Self::Deleted),
            Self::Deleted => next == Self::Deleted,
            _ => true,
        }
    }
}

// ============================================================================
// Aggregate Root: Volume
// ============================================================================

/// Volume aggregate root
///
/// Represents an isolated storage context with lifecycle independent of agent execution.
/// Follows DDD pattern from AGENTS.md.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Volume {
    /// Unique volume identifier
    pub id: VolumeId,

    /// Human-readable volume name
    pub name: String,

    /// Tenant identifier for multi-tenant isolation
    pub tenant_id: TenantId,

    /// Storage classification (ephemeral or persistent)
    pub storage_class: StorageClass,

    /// Concrete backend handling this volume
    pub backend: VolumeBackend,

    /// Size limit in bytes (enforced by backend quota or FSAL)
    pub size_limit_bytes: u64,

    /// Current volume status
    pub status: VolumeStatus,

    /// Ownership model
    pub ownership: VolumeOwnership,

    /// Creation timestamp
    pub created_at: DateTime<Utc>,

    /// Last attached timestamp
    pub attached_at: Option<DateTime<Utc>>,

    /// Last detached timestamp
    pub detached_at: Option<DateTime<Utc>>,

    /// Expiration timestamp (for ephemeral volumes)
    pub expires_at: Option<DateTime<Utc>>,

    /// Authoritative host node for this volume (ADR-064).
    /// The node that executes final FSAL operations against the storage backend.
    /// None for volumes hosted on the local node.
    pub host_node_id: Option<NodeId>,
}

impl Volume {
    /// Create a new volume (aggregate factory method)
    pub fn new(
        name: String,
        tenant_id: TenantId,
        storage_class: StorageClass,
        backend: VolumeBackend,
        size_limit_bytes: u64,
        ownership: VolumeOwnership,
    ) -> Result<Self, VolumeError> {
        // Invariant: size_limit must be positive
        if size_limit_bytes == 0 {
            return Err(VolumeError::InvalidSizeLimit(
                "Size limit must be greater than zero".to_string(),
            ));
        }

        // Invariant: name must not be empty
        if name.trim().is_empty() {
            return Err(VolumeError::InvalidName(
                "Volume name cannot be empty".to_string(),
            ));
        }

        let id = VolumeId::new();
        let created_at = Utc::now();
        let expires_at = storage_class.calculate_expiry(created_at);

        Ok(Self {
            id,
            name,
            tenant_id,
            storage_class,
            backend,
            size_limit_bytes,
            status: VolumeStatus::Creating,
            ownership,
            created_at,
            attached_at: None,
            detached_at: None,
            expires_at,
            host_node_id: None,
        })
    }

    // ========================================================================
    // Aggregate Commands (State Mutations)
    // ========================================================================

    /// Mark volume as available after successful creation
    pub fn mark_available(&mut self) -> Result<(), VolumeError> {
        if self.status != VolumeStatus::Creating {
            return Err(VolumeError::InvalidStateTransition {
                from: self.status,
                to: VolumeStatus::Available,
            });
        }
        self.status = VolumeStatus::Available;
        Ok(())
    }

    /// Mark volume as attached to an instance
    pub fn mark_attached(&mut self) -> Result<(), VolumeError> {
        if !self.status.can_attach() {
            return Err(VolumeError::CannotAttach(format!(
                "Volume {} cannot be attached in state {:?}",
                self.id, self.status
            )));
        }
        self.status = VolumeStatus::Attached;
        self.attached_at = Some(Utc::now());
        Ok(())
    }

    /// Mark volume as detached from an instance
    pub fn mark_detached(&mut self) -> Result<(), VolumeError> {
        if !self.status.can_detach() {
            return Err(VolumeError::CannotDetach(format!(
                "Volume {} cannot be detached in state {:?}",
                self.id, self.status
            )));
        }
        self.status = VolumeStatus::Detached;
        self.detached_at = Some(Utc::now());
        Ok(())
    }

    /// Mark volume as failed
    pub fn mark_failed(&mut self) {
        self.status = VolumeStatus::Failed;
    }

    /// Mark volume as deleting
    pub fn mark_deleting(&mut self) -> Result<(), VolumeError> {
        if !self.status.can_delete() {
            return Err(VolumeError::CannotDelete(format!(
                "Volume {} cannot be deleted in state {:?}",
                self.id, self.status
            )));
        }
        self.status = VolumeStatus::Deleting;
        Ok(())
    }

    /// Mark volume as deleted
    pub fn mark_deleted(&mut self) -> Result<(), VolumeError> {
        if self.status != VolumeStatus::Deleting {
            return Err(VolumeError::InvalidStateTransition {
                from: self.status,
                to: VolumeStatus::Deleted,
            });
        }
        self.status = VolumeStatus::Deleted;
        Ok(())
    }

    // ========================================================================
    // Aggregate Queries (State Inspection)
    // ========================================================================

    /// Check if volume can be attached
    pub fn can_attach(&self) -> bool {
        self.status.can_attach()
    }

    /// Check if volume can be detached
    pub fn can_detach(&self) -> bool {
        self.status.can_detach()
    }

    /// Check if volume can be deleted
    pub fn can_delete(&self) -> bool {
        self.status.can_delete()
    }

    /// Check if volume is expired (ephemeral only)
    pub fn is_expired(&self) -> bool {
        if let Some(expires_at) = self.expires_at {
            Utc::now() > expires_at
        } else {
            false
        }
    }

    /// Whether a person's volume counts against their storage quota
    /// (ADR-079): one that is removed after a time does not (ADR-106).
    pub fn counts_against_quota(&self) -> bool {
        !self.storage_class.is_ephemeral()
    }

    /// Get age of volume
    pub fn age(&self) -> Duration {
        Utc::now() - self.created_at
    }

    /// The directory a volume made by the node's storage mode has in the
    /// node's storage: `/aegis/volumes/<tenant>/<volume>`. The path holds the
    /// volume's tenant and id, so what lies there is this volume's.
    pub fn node_files_root(&self) -> String {
        format!("/aegis/volumes/{}/{}", self.tenant_id, self.id)
    }

    /// The directory the files of a [`VolumeBackend::OpenDal`] volume lie
    /// under in the node's storage: where the file gateway writes them and
    /// what a delete of the volume removes. The path holds the volume's
    /// tenant and id, so what lies there is this volume's.
    pub fn opendal_files_root(&self) -> String {
        format!("/aegis/opendal/volumes/{}/{}", self.tenant_id, self.id)
    }

    /// Create volume mount specification
    pub fn to_mount(&self, mount_point: PathBuf, access_mode: AccessMode) -> VolumeMount {
        // Fallback for Phase 1 code expecting SeaweedFS
        let (filer_endpoint, remote_path) = match &self.backend {
            VolumeBackend::SeaweedFS {
                filer_endpoint,
                remote_path,
            } => (filer_endpoint.clone(), remote_path.clone()),
            _ => {
                // Return fallback values for non-NFS backends (routed via StorageRouter).
                (
                    FilerEndpoint::new("http://localhost:8888").unwrap(),
                    format!("/aegis/volumes/{}/{}", self.tenant_id, self.id),
                )
            }
        };

        VolumeMount::new(
            self.id,
            mount_point,
            access_mode,
            filer_endpoint,
            remote_path,
        )
    }
}

// ============================================================================
// Domain Errors
// ============================================================================

#[derive(Debug, Error)]
pub enum VolumeError {
    #[error("Invalid volume name: {0}")]
    InvalidName(String),

    #[error("Invalid size limit: {0}")]
    InvalidSizeLimit(String),

    #[error("Invalid filer endpoint: {0}")]
    InvalidFilerEndpoint(String),

    #[error("Cannot attach volume: {0}")]
    CannotAttach(String),

    #[error("Cannot detach volume: {0}")]
    CannotDetach(String),

    #[error("Cannot delete volume: {0}")]
    CannotDelete(String),

    #[error("Invalid state transition from {from:?} to {to:?}")]
    InvalidStateTransition {
        from: VolumeStatus,
        to: VolumeStatus,
    },

    #[error("Volume not found: {0}")]
    NotFound(VolumeId),

    #[error("Volume quota exceeded: {0}")]
    QuotaExceeded(String),
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_volume_id_creation() {
        let id1 = VolumeId::new();
        let id2 = VolumeId::new();
        assert_ne!(id1, id2);
    }

    #[test]
    fn test_volume_id_from_string() {
        let uuid_str = "123e4567-e89b-12d3-a456-426614174000";
        let id = VolumeId::from_string(uuid_str).unwrap();
        assert_eq!(id.0.to_string(), uuid_str);
    }

    #[test]
    fn test_tenant_id_default() {
        let tenant = TenantId::default();
        assert_eq!(tenant.as_str(), crate::domain::tenant::CONSUMER_SLUG);
    }

    #[test]
    fn test_storage_class_ephemeral() {
        let storage = StorageClass::ephemeral_hours(24);
        assert!(storage.is_ephemeral());
        assert_eq!(storage.ttl(), Some(Duration::hours(24)));
    }

    /// A time to live that is no duration is refused in one sentence, which
    /// repeats no part of it.
    #[test]
    fn a_ttl_that_is_no_duration_is_refused_without_a_part_of_it() {
        for ttl in [
            "cornerstone",
            "PTcornerstone",
            "PT1Hcornerstone",
            "PTcornerstoneH",
            "PTcornerstoneH5M",
            "PTcornerstoneM",
        ] {
            let class = serde_json::json!({ "type": "ephemeral", "ttl": ttl });
            let why = serde_json::from_value::<StorageClass>(class)
                .expect_err("no duration")
                .to_string();
            assert!(
                why.contains("a duration such as PT24H or PT1H30M belongs here"),
                "{ttl}: {why}"
            );
            assert!(!why.contains("cornerstone"), "{ttl}: {why}");
        }
        let class = serde_json::json!({ "type": "ephemeral", "ttl": "PT1H30M" });
        let read: StorageClass = serde_json::from_value(class).expect("a duration");
        assert_eq!(read.ttl(), Some(Duration::minutes(90)));
    }

    #[test]
    fn test_storage_class_persistent() {
        let storage = StorageClass::persistent();
        assert!(!storage.is_ephemeral());
        assert_eq!(storage.ttl(), None);
    }

    #[test]
    fn test_storage_class_expiry_calculation() {
        let storage = StorageClass::ephemeral_hours(24);
        let created_at = Utc::now();
        let expires_at = storage.calculate_expiry(created_at).unwrap();
        assert_eq!(expires_at, created_at + Duration::hours(24));
    }

    /// The longest time to live a manifest can write ends past the last date
    /// there is, so the volume has none at which it expires.
    #[test]
    fn a_ttl_past_the_last_date_gives_no_expiry() {
        let storage = StorageClass::ephemeral_hours(i64::from(u32::MAX));
        assert_eq!(storage.calculate_expiry(Utc::now()), None);
    }

    /// A time to live of more hours or minutes than can be counted with is
    /// refused as a text that is no duration is.
    #[test]
    fn a_ttl_too_long_to_count_with_is_refused() {
        for ttl in [
            "PT9223372036854775807H",
            "PT9223372036854775807M",
            "PT1H9223372036854775807M",
            "PT-9223372036854775808H",
            "PT2562047788015H9223372036854M",
        ] {
            let class = serde_json::json!({ "type": "ephemeral", "ttl": ttl });
            let why = serde_json::from_value::<StorageClass>(class)
                .expect_err("too long")
                .to_string();
            assert!(
                why.contains("a duration such as PT24H or PT1H30M belongs here"),
                "{ttl}: {why}"
            );
        }
    }

    #[test]
    fn test_filer_endpoint_validation() {
        assert!(FilerEndpoint::new("http://localhost:8888").is_ok());
        assert!(FilerEndpoint::new("https://filer.example.com").is_ok());
        assert!(FilerEndpoint::new("invalid-url").is_err());
    }

    #[test]
    fn test_filer_endpoint_host() {
        let endpoint = FilerEndpoint::new("http://localhost:8888").unwrap();
        assert_eq!(endpoint.host().unwrap(), "localhost:8888");
    }

    #[test]
    fn test_volume_creation() {
        let volume = Volume::new(
            "test-volume".to_string(),
            TenantId::default(),
            StorageClass::ephemeral_hours(24),
            VolumeBackend::SeaweedFS {
                filer_endpoint: FilerEndpoint::new("http://localhost:8888").unwrap(),
                remote_path: "/volume-path".to_string(),
            },
            1_000_000_000, // 1GB
            VolumeOwnership::persistent("user-123"),
        )
        .unwrap();

        assert_eq!(volume.name, "test-volume");
        assert_eq!(volume.status, VolumeStatus::Creating);
        assert!(volume.expires_at.is_some());
        // We bypass the direct remote_path check for standard properties since we are mocking
    }

    #[test]
    fn test_volume_creation_invalid_size() {
        let result = Volume::new(
            "test-volume".to_string(),
            TenantId::default(),
            StorageClass::persistent(),
            VolumeBackend::SeaweedFS {
                filer_endpoint: FilerEndpoint::new("http://localhost:8888").unwrap(),
                remote_path: "/volume-path".to_string(),
            },
            0, // Invalid: zero size
            VolumeOwnership::persistent("user-123"),
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_volume_creation_empty_name() {
        let result = Volume::new(
            "".to_string(), // Invalid: empty name
            TenantId::default(),
            StorageClass::persistent(),
            VolumeBackend::SeaweedFS {
                filer_endpoint: FilerEndpoint::new("http://localhost:8888").unwrap(),
                remote_path: "/volume-path".to_string(),
            },
            1_000_000_000,
            VolumeOwnership::persistent("user-123"),
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_volume_state_transitions() {
        let mut volume = Volume::new(
            "test-volume".to_string(),
            TenantId::default(),
            StorageClass::persistent(),
            VolumeBackend::SeaweedFS {
                filer_endpoint: FilerEndpoint::new("http://localhost:8888").unwrap(),
                remote_path: "/volume-path".to_string(),
            },
            1_000_000_000,
            VolumeOwnership::persistent("user-123"),
        )
        .unwrap();

        // Creating -> Available
        assert!(volume.mark_available().is_ok());
        assert_eq!(volume.status, VolumeStatus::Available);

        // Available -> Attached
        assert!(volume.mark_attached().is_ok());
        assert_eq!(volume.status, VolumeStatus::Attached);
        assert!(volume.attached_at.is_some());

        // Attached -> Detached
        assert!(volume.mark_detached().is_ok());
        assert_eq!(volume.status, VolumeStatus::Detached);
        assert!(volume.detached_at.is_some());

        // Detached -> Deleting
        assert!(volume.mark_deleting().is_ok());
        assert_eq!(volume.status, VolumeStatus::Deleting);

        // Deleting -> Deleted
        assert!(volume.mark_deleted().is_ok());
        assert_eq!(volume.status, VolumeStatus::Deleted);
    }

    #[test]
    fn test_volume_invalid_state_transition() {
        let mut volume = Volume::new(
            "test-volume".to_string(),
            TenantId::default(),
            StorageClass::persistent(),
            VolumeBackend::SeaweedFS {
                filer_endpoint: FilerEndpoint::new("http://localhost:8888").unwrap(),
                remote_path: "/volume-path".to_string(),
            },
            1_000_000_000,
            VolumeOwnership::persistent("user-123"),
        )
        .unwrap();

        // Cannot attach while Creating
        assert!(volume.mark_attached().is_err());

        // Transition to Available
        volume.mark_available().unwrap();

        // Cannot mark as deleted without going through Deleting
        assert!(volume.mark_deleted().is_err());
    }

    #[test]
    fn test_volume_expiry_check() {
        let storage = StorageClass::ephemeral(Duration::seconds(1)); // 1 second TTL
        let mut volume = Volume::new(
            "test-volume".to_string(),
            TenantId::default(),
            storage,
            VolumeBackend::SeaweedFS {
                filer_endpoint: FilerEndpoint::new("http://localhost:8888").unwrap(),
                remote_path: "/volume-path".to_string(),
            },
            1_000_000_000,
            VolumeOwnership::persistent("user-123"),
        )
        .unwrap();

        // Should not be expired immediately
        assert!(!volume.is_expired());

        // Manually set expires_at to past
        volume.expires_at = Some(Utc::now() - Duration::hours(1));
        assert!(volume.is_expired());
    }

    #[test]
    fn test_volume_mount_creation() {
        let volume = Volume::new(
            "test-volume".to_string(),
            TenantId::default(),
            StorageClass::persistent(),
            VolumeBackend::SeaweedFS {
                filer_endpoint: FilerEndpoint::new("http://localhost:8888").unwrap(),
                remote_path: "/volume-path".to_string(),
            },
            1_000_000_000,
            VolumeOwnership::persistent("user-123"),
        )
        .unwrap();

        let mount = volume.to_mount(PathBuf::from("/workspace"), AccessMode::ReadWrite);
        assert_eq!(mount.volume_id, volume.id);
        assert_eq!(mount.mount_point, PathBuf::from("/workspace"));
        assert_eq!(mount.access_mode, AccessMode::ReadWrite);
    }

    /// The pricing page sells Free 1 GB and Pro 25 GB (ITEM-387). Business
    /// and Enterprise store at least what they were sold.
    #[test]
    fn free_and_pro_store_what_the_pricing_page_sells() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let limits = StorageTierLimits::default();
        for (tier, sold) in [(ZaruTier::Free, 1), (ZaruTier::Pro, 25)] {
            assert_eq!(
                limits.limits[&tier].total_storage_bytes,
                sold * GIB,
                "{tier:?}"
            );
        }
        for (tier, sold) in [(ZaruTier::Business, 50), (ZaruTier::Enterprise, 100)] {
            assert!(
                limits.limits[&tier].total_storage_bytes >= sold * GIB,
                "{tier:?}"
            );
        }
    }

    #[test]
    fn test_volume_ownership_patterns() {
        let exec_id = ExecutionId::new();
        let workflow_id = Uuid::new_v4();

        let exec_ownership = VolumeOwnership::execution(exec_id);
        assert_eq!(exec_ownership.execution_id(), Some(exec_id));
        assert!(exec_ownership.workflow_execution_id().is_none());

        let workflow_ownership = VolumeOwnership::workflow(workflow_id);
        assert!(workflow_ownership.execution_id().is_none());
        assert_eq!(
            workflow_ownership.workflow_execution_id(),
            Some(workflow_id)
        );

        let persistent_ownership = VolumeOwnership::persistent("user-123");
        assert!(persistent_ownership.execution_id().is_none());
        assert!(persistent_ownership.workflow_execution_id().is_none());
    }
}

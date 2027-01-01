// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! AegisFSAL - Transport-Agnostic File System Abstraction Layer
//!
//! Core security boundary for all file operations per ADR-036.
//! Acts as the orchestrator's semipermeable membrane for storage access.
//!
//! This entity enforces:
//! - Per-operation authorization (execution owns volume)
//! - Path canonicalization (prevent traversal attacks)
//! - Filesystem policy enforcement (read/write allowlists)
//! - File-level audit trail (StorageEvent publishing)
//! - UID/GID permission squashing (eliminate kernel checks)
//!
//! Used by:
//! - NFS Server Gateway (Phase 1, Docker)
//! - virtio-fs Gateway (Phase 2+, Firecracker)
//!
//! # Architecture
//!
//! - **Layer:** Domain Layer
//! - **Purpose:** Implements internal responsibilities for fsal

use crate::domain::{
    cluster::NodeId,
    events::{StorageEvent, TransportType},
    execution::ExecutionId,
    path_sanitizer::{PathSanitizer, PathSanitizerError},
    policy::FilesystemPolicy,
    repository::VolumeRepository,
    storage::{DirEntry, FileAttributes, OpenMode, StorageError, StorageProvider},
    volume::{Volume, VolumeId, VolumeStatus},
    volume_usage::VolumeUsageLedger,
    write_back::{Gate, WriteBack},
};

/// Transport-agnostic access policy for FSAL operations.
///
/// This is the FSAL's local representation of filesystem access constraints,
/// forming an Anti-Corruption Layer between BC-7 (Storage Gateway) and
/// BC-4 (Security Policy). The application layer converts
/// [`crate::domain::policy::FilesystemPolicy`] into this type before
/// passing it to FSAL methods.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsalAccessPolicy {
    /// Path patterns the agent may **read** from mounted volumes.
    pub read: Vec<String>,
    /// Path patterns the agent may **write** to mounted volumes.
    pub write: Vec<String>,
}

impl Default for FsalAccessPolicy {
    fn default() -> Self {
        Self {
            read: vec!["/workspace/**".to_string()],
            write: vec!["/workspace/**".to_string()],
        }
    }
}

impl From<FilesystemPolicy> for FsalAccessPolicy {
    fn from(policy: FilesystemPolicy) -> Self {
        Self {
            read: policy.read,
            write: policy.write,
        }
    }
}

impl FsalAccessPolicy {
    /// The policy a person's operation on their own volume is held to (AEGIS
    /// ADR-079 SD2; aegis-architecture ITEM-177): the owner reads and writes
    /// the whole volume. `AegisFSAL::authorize_for_user` has already held the
    /// volume to its owner, so this narrows nothing; it is named so a
    /// person's operations pass the same policy check an execution's do.
    pub fn volume_owner() -> Self {
        Self {
            read: vec!["/**".to_string()],
            write: vec!["/**".to_string()],
        }
    }

    /// The policy a container step's declared volume is registered and
    /// mounted with (ADR-050 Security Model item 3; DEC-50 CLAUSE-563 and
    /// CLAUSE-1028; aegis-architecture ITEM-10). A step has no agent
    /// manifest and no per-path allowlist: what it reaches is the volumes
    /// its state declares under `volumes:`, each the whole volume, and a
    /// volume declared `read_only` takes no write. A volume it does not
    /// declare is neither registered to it nor mounted. This replaces the
    /// literal `/*` policy (Jeshua's answer to Q-34, 2026-12-22).
    pub fn for_step_volume(read_only: bool) -> Self {
        Self {
            read: vec!["/**".to_string()],
            write: if read_only {
                Vec::new()
            } else {
                vec!["/**".to_string()]
            },
        }
    }

    /// The policy an agent's volume mounted at `mount_point` is registered
    /// with (ADR-036): the paths the agent's manifest declares in
    /// `spec.security.filesystem` that fall in that volume, made
    /// volume-local, since the FSAL checks a path from the volume's root.
    /// A manifest with no filesystem section, or one that declares no path,
    /// gets no filesystem access (Jeshua's answer to Q-34, 2026-12-22:
    /// Deny), and `read_only` drops every write path.
    pub fn from_manifest(
        filesystem: Option<&crate::domain::agent::FilesystemPolicy>,
        mount_point: &std::path::Path,
    ) -> Self {
        let Some(filesystem) = filesystem else {
            return Self {
                read: Vec::new(),
                write: Vec::new(),
            };
        };
        let mount = mount_point.to_string_lossy();
        let mount = mount.trim_end_matches('/');
        let local = |patterns: &[String]| -> Vec<String> {
            let mut out: Vec<String> = patterns
                .iter()
                .filter_map(|pattern| volume_local_pattern(pattern, mount))
                .collect();
            out.sort();
            out.dedup();
            out
        };
        Self {
            read: local(filesystem.read.as_slice()),
            write: if filesystem.read_only {
                Vec::new()
            } else {
                local(filesystem.write.as_slice())
            },
        }
    }
}

/// `pattern`, a container path as a manifest declares it, as the pattern
/// the FSAL checks inside a volume mounted at `mount` (no trailing `/`), or
/// `None` when it names nothing in that volume. `/a/**` and `/a/*` keep their
/// glob; a bare `/a` names `/a` and everything under it, as a security
/// context's path allowlist does (`PathBuf::starts_with`). A relative path,
/// or one with a `.` or `..` segment, names nothing.
/// Whether one filesystem-policy pattern admits a volume-local path.
/// `/a/**` admits `/a` and every path below it. `/a/*` admits only a direct
/// child of `/a`: `*` is one path segment and never crosses `/`. Any other
/// pattern admits only itself. The FSAL's read and write checks both use it.
fn policy_pattern_admits(pattern: &str, path: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix("/**") {
        path == prefix
            || path
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    } else if let Some(prefix) = pattern.strip_suffix("/*") {
        path.strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix('/'))
            .is_some_and(|name| !name.contains('/'))
    } else {
        path == pattern
    }
}

fn volume_local_pattern(pattern: &str, mount: &str) -> Option<String> {
    if !pattern.starts_with('/') || pattern.split('/').any(|seg| seg == "." || seg == "..") {
        return None;
    }
    let (base, glob) = if let Some(base) = pattern.strip_suffix("/**") {
        (base, "/**")
    } else if let Some(base) = pattern.strip_suffix("/*") {
        (base, "/*")
    } else {
        (pattern.trim_end_matches('/'), "/**")
    };
    if base == mount {
        return Some(glob.to_string());
    }
    if glob == "/**" && (base.is_empty() || mount.starts_with(&format!("{base}/"))) {
        return Some("/**".to_string());
    }
    base.strip_prefix(mount)
        .filter(|rest| rest.starts_with('/'))
        .map(|rest| format!("{rest}{glob}"))
}
use async_trait::async_trait;
use chrono::Utc;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use thiserror::Error;

pub mod left_uploads;

/// AegisFSAL errors
#[derive(Debug, Error)]
pub enum FsalError {
    #[error(
        "Unauthorized volume access: execution {execution_id} does not own volume {volume_id}"
    )]
    UnauthorizedAccess {
        execution_id: ExecutionId,
        volume_id: VolumeId,
    },

    #[error("Volume not found: {0}")]
    VolumeNotFound(VolumeId),

    #[error("Volume not attached: {0}")]
    VolumeNotAttached(VolumeId),

    #[error("Path sanitization error: {0}")]
    PathSanitization(#[from] PathSanitizerError),

    #[error("Storage error: {0}")]
    Storage(#[from] StorageError),

    #[error("Filesystem policy violation: {0}")]
    PolicyViolation(String),

    #[error("Invalid file handle")]
    InvalidFileHandle,

    #[error("File handle deserialization error: {0}")]
    HandleDeserialization(String),

    #[error(
        "Volume quota exceeded: requested {requested_bytes} bytes, available {available_bytes} bytes"
    )]
    QuotaExceeded {
        requested_bytes: u64,
        available_bytes: u64,
    },
}

/// Compact execution context for NFSv3 file handles.
///
/// Serialized as: 1 byte tag + 16 bytes UUID = 17 bytes, compared to the previous
/// two `Option<Uuid>` fields which serialized to 18–34 bytes and pushed the total
/// handle size over the 64-byte NFSv3 hard limit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum HandleExecutionContext {
    /// Agent execution context.
    Agent(ExecutionId),
    /// Workflow execution context (ContainerStep FUSE path).
    Workflow(uuid::Uuid),
}

impl HandleExecutionContext {
    /// Returns the agent `ExecutionId` if this is an `Agent` context.
    pub fn execution_id(&self) -> Option<&ExecutionId> {
        match self {
            Self::Agent(id) => Some(id),
            Self::Workflow(_) => None,
        }
    }

    /// Returns the workflow execution UUID if this is a `Workflow` context.
    pub fn workflow_execution_id(&self) -> Option<uuid::Uuid> {
        match self {
            Self::Agent(_) => None,
            Self::Workflow(id) => Some(*id),
        }
    }
}

/// Aegis File Handle - encodes execution and volume ownership
///
/// Serialized with bincode to fit within NFSv3's 64-byte limit.
/// Uses a compact [`HandleExecutionContext`] enum (1-byte tag + 16-byte UUID = 17 bytes)
/// rather than two separate `Option<Uuid>` fields, which exceeded the 64-byte limit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct AegisFileHandle {
    /// Execution context that owns this file handle.
    pub execution_context: HandleExecutionContext,
    /// Volume containing this file
    pub volume_id: VolumeId,
    /// Hash of file path (for integrity check)
    pub path_hash: u64,
}

impl AegisFileHandle {
    /// Create a new file handle for an agent execution.
    pub fn new(execution_id: ExecutionId, volume_id: VolumeId, path: &str) -> Self {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut hasher = DefaultHasher::new();
        execution_id.0.hash(&mut hasher);
        volume_id.0.hash(&mut hasher);
        path.hash(&mut hasher);
        let path_hash = hasher.finish();

        Self {
            execution_context: HandleExecutionContext::Agent(execution_id),
            volume_id,
            path_hash,
        }
    }

    /// Create a new file handle for a workflow execution (ContainerStep FUSE path).
    pub fn new_for_workflow(
        workflow_execution_id: uuid::Uuid,
        volume_id: VolumeId,
        path: &str,
    ) -> Self {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut hasher = DefaultHasher::new();
        workflow_execution_id.hash(&mut hasher);
        volume_id.0.hash(&mut hasher);
        path.hash(&mut hasher);
        let path_hash = hasher.finish();

        Self {
            execution_context: HandleExecutionContext::Workflow(workflow_execution_id),
            volume_id,
            path_hash,
        }
    }

    /// Returns the agent `ExecutionId` if this handle belongs to an agent execution.
    pub fn execution_id(&self) -> Option<&ExecutionId> {
        self.execution_context.execution_id()
    }

    /// Returns the workflow execution UUID if this handle belongs to a workflow execution.
    pub fn workflow_execution_id(&self) -> Option<uuid::Uuid> {
        self.execution_context.workflow_execution_id()
    }

    /// Serialize to bytes (for NFS file handle)
    pub fn to_bytes(&self) -> Result<Vec<u8>, FsalError> {
        bincode::serialize(self).map_err(|e| FsalError::HandleDeserialization(e.to_string()))
    }

    /// Deserialize from bytes
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, FsalError> {
        bincode::deserialize(bytes).map_err(|e| FsalError::HandleDeserialization(e.to_string()))
    }

    /// Validate handle size fits in NFSv3 limit (64 bytes)
    pub fn validate_size(&self) -> Result<(), FsalError> {
        let bytes = self.to_bytes()?;
        if bytes.len() > 64 {
            return Err(FsalError::HandleDeserialization(format!(
                "FileHandle too large: {} bytes (max 64)",
                bytes.len()
            )));
        }
        Ok(())
    }
}

/// Parameters for [`AegisFSAL::rename`].
///
/// Groups the provenance metadata and path parameters to keep the function
/// signature within Clippy's function-argument-count limit.
pub struct RenameFsalRequest<'a> {
    pub execution_id: ExecutionId,
    pub volume_id: VolumeId,
    pub from_path: &'a str,
    pub to_path: &'a str,
    pub policy: &'a FsalAccessPolicy,
    pub caller_node_id: Option<NodeId>,
    pub host_node_id: Option<NodeId>,
    pub workflow_execution_id: Option<uuid::Uuid>,
}

/// Parameters for [`AegisFSAL::create_file`].
///
/// Groups the provenance metadata and creation options to keep the function
/// signature within Clippy's function-argument-count limit.
pub struct CreateFsalFileRequest<'a> {
    pub execution_id: ExecutionId,
    pub volume_id: VolumeId,
    pub path: &'a str,
    /// The mode the file is created with, kept as one of git's two
    /// ([`crate::domain::storage::volume_file_mode`]; ADR-036 Update
    /// `file-modes-2026-12-22`, M4).
    pub mode: u32,
    pub policy: &'a FsalAccessPolicy,
    pub emit_event: bool,
    pub caller_node_id: Option<NodeId>,
    pub host_node_id: Option<NodeId>,
    pub workflow_execution_id: Option<uuid::Uuid>,
}

/// Provenance context for a filesystem policy violation event.
///
/// Groups the metadata required by [`AegisFSAL::emit_policy_violation`] to
/// keep that private helper within Clippy's function-argument-count limit.
struct PolicyViolationContext {
    execution_id: Option<ExecutionId>,
    workflow_execution_id: Option<uuid::Uuid>,
    volume_id: VolumeId,
    operation: &'static str,
    caller_node_id: Option<NodeId>,
    host_node_id: Option<NodeId>,
}

/// AegisFSAL - File System Abstraction Layer
///
/// Domain entity that enforces security policies and provides audit trail
/// for all file operations. Transport-agnostic: works with NFS, virtio-fs, etc.
pub struct AegisFSAL {
    /// Storage backend (SeaweedFS, Local, etc.)
    storage_provider: Arc<dyn StorageProvider>,
    /// Volume repository for ownership validation
    volume_repository: Arc<dyn VolumeRepository>,
    /// Read-only borrowed volume aliases keyed by the alias volume ID.
    borrowed_volumes: Arc<RwLock<HashMap<VolumeId, BorrowedVolumeAccess>>>,
    /// Path sanitizer for traversal prevention
    path_sanitizer: PathSanitizer,
    /// Event publisher (injected, not owned)
    event_publisher: Arc<dyn EventPublisher>,
    /// Optional volume registry: the executions that hold a registration of a
    /// volume, which `grant` admits to a workflow run's or a person's volume.
    volume_context_lookup: Option<Arc<dyn VolumeContextLookup>>,
    /// How long a volume's row, read to authorize an operation of a held
    /// registration, answers later operations of that registration.
    authorization_ttl: std::time::Duration,
    /// The volume rows read to authorize operations of held registrations,
    /// by volume and execution, each with the registration's sequence and
    /// when it was read. Only an allow fills it.
    authorized: Arc<RwLock<HashMap<(VolumeId, ExecutionId), AuthorizedVolume>>>,
    /// The running usage count of every volume this FSAL writes, which the
    /// quota check reads (`volume_usage`).
    usage: Arc<VolumeUsageLedger>,
    /// This host's write-back queues, once it holds volume leases (ADR-036
    /// Updates, storage step 4): a SeaweedFS volume's new files go there
    /// while this host holds the volume's lease.
    write_back: Arc<std::sync::OnceLock<Arc<WriteBack>>>,
    /// The transport frontend this view of the FSAL serves, recorded on
    /// every [`StorageEvent`] it publishes (AEGIS ADR-107 D8); `None` for
    /// the FSAL itself, which tools and a person's own operations use.
    transport: Option<TransportType>,
}

/// Event publisher trait (abstraction for event bus)
#[async_trait]
pub trait EventPublisher: Send + Sync {
    async fn publish_storage_event(&self, event: StorageEvent);
}

/// Domain-layer abstraction for querying the NFS volume registry.
///
/// Used by `AegisFSAL::grant` to resolve `VolumeOwnership::WorkflowExecution`
/// and `VolumeOwnership::Persistent` without the domain layer depending on the
/// application layer (`NfsVolumeRegistry`). The application layer provides the
/// concrete implementation.
pub trait VolumeContextLookup: Send + Sync {
    /// Whether the execution holds a registration of the given volume; several
    /// executions may hold one at once.
    fn holds_registration(&self, volume_id: VolumeId, execution_id: ExecutionId) -> bool;

    /// The path rules the execution's registration of the volume was made
    /// with. `None` when it holds none, or when the lookup keeps no rules.
    fn registered_policy(
        &self,
        _volume_id: VolumeId,
        _execution_id: ExecutionId,
    ) -> Option<FsalAccessPolicy> {
        None
    }

    /// Returns the storage path registered for the given volume, if any: the
    /// root a mount of the volume shows, which for a repository volume is its
    /// `repo` directory below the volume's own root. A lookup that keeps no
    /// such path answers `None`, and the volume's own root is used.
    fn lookup_remote_path(&self, _volume_id: VolumeId) -> Option<String> {
        None
    }

    /// The sequence the registry gave the execution's registration of the
    /// volume, unique to that registration: a re-registration is given a new
    /// one. `None` when the execution holds none, or when the lookup does
    /// not identify registrations, and then no authorization is cached.
    fn registration_sequence(
        &self,
        _volume_id: VolumeId,
        _execution_id: ExecutionId,
    ) -> Option<u64> {
        None
    }
}

/// How long a volume's row, read to authorize an operation of a held
/// registration, answers that registration's later operations.
///
/// The registration is checked live on every operation, so removing it
/// refuses the next one at once. The TTL bounds a change to the row itself
/// that reaches this process by no hook: a delete, a status change or an
/// ownership change made on another host, or by the API on this one, is
/// written to the shared database and announced to no other core. Five
/// seconds keeps a stale allow that short while a checkout, about 20
/// operations per file, reads the row once per five seconds instead of
/// about nine times a second.
pub const AUTHORIZED_VOLUME_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// A volume row read to authorize an operation of one registration.
#[derive(Clone)]
struct AuthorizedVolume {
    registration: u64,
    read_at: std::time::Instant,
    volume: Volume,
}

/// A person's write the FSAL admitted against its volume's quota
/// ([`AegisFSAL::admit_user_write`]), to be counted once its bytes are
/// written ([`AegisFSAL::record_user_write`]).
#[derive(Debug, Clone)]
pub struct UserWriteAdmission {
    usage_path: String,
    file_path: String,
    size_before: Option<u64>,
}

/// Borrowed read-only access to an existing volume, exposed under a distinct alias volume ID.
#[derive(Debug, Clone)]
pub struct BorrowedVolumeAccess {
    pub execution_id: ExecutionId,
    pub source_volume: Volume,
}

impl AegisFSAL {
    /// Create a new FSAL instance
    pub fn new(
        storage_provider: Arc<dyn StorageProvider>,
        volume_repository: Arc<dyn VolumeRepository>,
        borrowed_volumes: Arc<RwLock<HashMap<VolumeId, BorrowedVolumeAccess>>>,
        event_publisher: Arc<dyn EventPublisher>,
    ) -> Self {
        Self {
            storage_provider,
            volume_repository,
            borrowed_volumes,
            path_sanitizer: PathSanitizer::new(),
            event_publisher,
            volume_context_lookup: None,
            authorization_ttl: AUTHORIZED_VOLUME_TTL,
            authorized: Arc::new(RwLock::new(HashMap::new())),
            usage: Arc::new(VolumeUsageLedger::default()),
            write_back: Arc::new(std::sync::OnceLock::new()),
            transport: None,
        }
    }

    /// This FSAL as one transport frontend sees it: the same storage,
    /// registrations, authorizations, usage counts and write-back queues,
    /// with every [`StorageEvent`] of an operation through the view
    /// recording `transport` (AEGIS ADR-107 D8; DEC-107 CLAUSE-883).
    /// Authorization and policy are the same on every view. A frontend
    /// takes its view once the FSAL is fully built.
    pub fn for_transport(&self, transport: TransportType) -> Self {
        Self {
            storage_provider: self.storage_provider.clone(),
            volume_repository: self.volume_repository.clone(),
            borrowed_volumes: self.borrowed_volumes.clone(),
            path_sanitizer: PathSanitizer::new(),
            event_publisher: self.event_publisher.clone(),
            volume_context_lookup: self.volume_context_lookup.clone(),
            authorization_ttl: self.authorization_ttl,
            authorized: self.authorized.clone(),
            usage: self.usage.clone(),
            write_back: self.write_back.clone(),
            transport: Some(transport),
        }
    }

    /// Queue a leased SeaweedFS volume's new files in `write_back` from now
    /// on. Called once, when the node has joined a cluster.
    pub fn write_back_with(&self, write_back: Arc<WriteBack>) {
        let _ = self.write_back.set(write_back);
    }

    /// The write-back queue of `volume` while this host writes it back:
    /// `None` for every other volume, whose operations go to storage as
    /// before (after the queue drained, if the lease just stopped covering
    /// it).
    async fn write_back_gate(&self, volume: &Volume) -> Result<Option<Gate<'_>>, FsalError> {
        let Some(write_back) = self.write_back.get() else {
            return Ok(None);
        };
        if !matches!(
            volume.backend,
            crate::domain::volume::VolumeBackend::SeaweedFS { .. }
        ) {
            return Ok(None);
        }
        let gate = write_back.gate(volume.id).await?;
        if gate.writes_back() {
            return Ok(Some(gate));
        }
        drop(gate);
        // Another host may hold the volume with changes queued: they reach
        // storage before this host reads or writes it.
        write_back.clear_to_read(volume.id).await?;
        Ok(None)
    }

    /// Make the names of `parent` known to `gate` by one listing, so a
    /// create in it needs no lookup. A parent storage cannot list is left
    /// unknown, and is not listed again at every create in it.
    async fn learn_directory(&self, gate: &mut Gate<'_>, parent: &str) {
        if !gate.wants_listing(parent) {
            return;
        }
        match self.storage_provider.readdir(parent).await {
            Ok(entries) => gate.listed(parent, &entries),
            // The create that asked makes it.
            Err(StorageError::NotFound(_) | StorageError::FileNotFound(_)) => {}
            Err(error) => {
                tracing::warn!(%parent, %error, "directory not listed: files made in it are written straight to storage");
                gate.not_listed(parent);
            }
        }
    }

    /// Send what `volume`'s write-back queue holds and wait for it: fsync.
    pub async fn sync(
        &self,
        execution_id: ExecutionId,
        volume_id: VolumeId,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<(), FsalError> {
        let volume = self
            .authorize_inner(Some(execution_id), workflow_execution_id, volume_id)
            .await?;
        if let Some(write_back) = self.write_back.get() {
            if matches!(
                volume.backend,
                crate::domain::volume::VolumeBackend::SeaweedFS { .. }
            ) {
                write_back.sync(volume.id).await?;
            }
        }
        Ok(())
    }

    /// Use `ttl` for the volume rows cached to authorize a registration's
    /// operations (a test's short or long bound).
    pub fn with_authorization_ttl(mut self, ttl: std::time::Duration) -> Self {
        self.authorization_ttl = ttl;
        self
    }

    /// Use `ledger` for the volumes' usage counts (a test's reconcile
    /// interval).
    pub fn with_usage_ledger(mut self, ledger: Arc<VolumeUsageLedger>) -> Self {
        self.usage = ledger;
        self
    }

    /// Set the volume registry `grant` and `policy_for` ask.
    pub fn with_volume_context_lookup(mut self, lookup: Arc<dyn VolumeContextLookup>) -> Self {
        self.volume_context_lookup = Some(lookup);
        self
    }

    /// The path rules a request of `execution_id` on the volume is held to:
    /// those of its registration, for a request that names its own. A mount
    /// may leave out reading or writing altogether, as a read-only one does,
    /// and names nothing wider. An execution that holds no registration (the
    /// volume's owner) is held to the rules asked.
    pub fn policy_for(
        &self,
        volume_id: VolumeId,
        execution_id: ExecutionId,
        asked: FsalAccessPolicy,
    ) -> FsalAccessPolicy {
        let registered = self
            .volume_context_lookup
            .as_ref()
            .and_then(|lookup| lookup.registered_policy(volume_id, execution_id));
        let Some(mut held) = registered else {
            return asked;
        };
        if asked.read.is_empty() {
            held.read.clear();
        }
        if asked.write.is_empty() {
            held.write.clear();
        }
        held
    }

    /// Expose storage provider for direct use by application services (e.g. FileOperationsService)
    pub fn storage_provider(&self) -> &Arc<dyn crate::domain::storage::StorageProvider> {
        &self.storage_provider
    }

    /// Exposes the volume repository for callers that need to look up volumes
    /// by ownership (e.g., finding the workspace volume for a completed execution).
    pub fn volume_repository(&self) -> &Arc<dyn VolumeRepository> {
        &self.volume_repository
    }

    fn routed_storage_path(&self, volume: &Volume, path: &str) -> String {
        match &volume.backend {
            crate::domain::volume::VolumeBackend::HostPath { path: host_path } => host_path
                .join(path.trim_start_matches('/'))
                .to_string_lossy()
                .to_string(),
            crate::domain::volume::VolumeBackend::SeaweedFS { remote_path, .. } => format!(
                "{}/{}",
                self.registered_root(volume.id, remote_path),
                path.trim_start_matches('/')
            ),
            crate::domain::volume::VolumeBackend::OpenDal { .. } => format!(
                "{}/{}",
                volume.opendal_files_root(),
                path.trim_start_matches('/')
            ),
            crate::domain::volume::VolumeBackend::Seal {
                node_id,
                remote_volume_id,
            } => format!(
                "/aegis/seal/{}/{}/{}",
                node_id,
                remote_volume_id,
                path.trim_start_matches('/')
            ),
        }
    }

    /// The root a SeaweedFS volume's paths resolve under: the path registered
    /// for the volume when it lies under the volume's own root (a
    /// repository volume registers its `repo` directory, so a mount shows the
    /// working tree at its root), else the volume's own root as it is
    /// recorded, which a registration of the root itself also gives. The lookup is
    /// keyed by the volume record's id, so a judge's read-only alias of a
    /// volume resolves as the volume's own registration does.
    fn registered_root(&self, volume_id: VolumeId, own_root: &str) -> String {
        let own = own_root.trim_end_matches('/');
        self.volume_context_lookup
            .as_ref()
            .and_then(|lookup| lookup.lookup_remote_path(volume_id))
            .map(|registered| registered.trim_end_matches('/').to_string())
            .filter(|registered| {
                registered
                    .strip_prefix(own)
                    .is_some_and(|rest| rest.starts_with('/'))
            })
            .unwrap_or_else(|| own_root.to_string())
    }

    fn routed_usage_path(&self, volume: &Volume) -> String {
        match &volume.backend {
            crate::domain::volume::VolumeBackend::HostPath { path } => {
                path.to_string_lossy().to_string()
            }
            crate::domain::volume::VolumeBackend::SeaweedFS { remote_path, .. } => {
                remote_path.clone()
            }
            crate::domain::volume::VolumeBackend::OpenDal { .. } => volume.opendal_files_root(),
            crate::domain::volume::VolumeBackend::Seal {
                node_id,
                remote_volume_id,
            } => format!("/aegis/seal/{}/{}", node_id, remote_volume_id),
        }
    }

    /// Validate that a file handle's owner has access to the volume.
    ///
    /// Delegates to `authorize_inner` with the execution context extracted from
    /// the handle's `execution_id` / `workflow_execution_id` fields.
    async fn authorize_handle(&self, handle: &AegisFileHandle) -> Result<Volume, FsalError> {
        self.authorize_inner(
            handle.execution_id().copied(),
            handle.workflow_execution_id(),
            handle.volume_id,
        )
        .await
    }

    /// Core volume authorization: the execution, or the workflow execution,
    /// owns the volume or holds a registration of it.
    async fn authorize_inner(
        &self,
        execution_id: Option<ExecutionId>,
        workflow_execution_id: Option<uuid::Uuid>,
        volume_id: VolumeId,
    ) -> Result<Volume, FsalError> {
        let borrowed = { self.borrowed_volumes.read().get(&volume_id).cloned() };
        if let Some(borrowed) = borrowed {
            let is_owner = execution_id
                .map(|eid| borrowed.execution_id == eid)
                .unwrap_or(false);
            if !is_owner {
                self.event_publisher
                    .publish_storage_event(StorageEvent::UnauthorizedVolumeAccess {
                        execution_id,
                        workflow_execution_id,
                        volume_id,
                        attempted_at: Utc::now(),
                        caller_node_id: None,
                        host_node_id: None,
                        transport: self.transport,
                    })
                    .await;

                return Err(FsalError::UnauthorizedAccess {
                    execution_id: execution_id.unwrap_or_default(),
                    volume_id,
                });
            }

            let is_usable = matches!(
                borrowed.source_volume.status,
                VolumeStatus::Available | VolumeStatus::Attached
            );
            if !is_usable {
                return Err(FsalError::VolumeNotAttached(volume_id));
            }

            return Ok(borrowed.source_volume);
        }

        // The registration the caller holds, by its sequence: the key of a
        // cached row. A caller that holds none reads the row every time.
        let held = execution_id
            .zip(self.volume_context_lookup.as_ref())
            .and_then(|(eid, lookup)| {
                lookup
                    .registration_sequence(volume_id, eid)
                    .map(|registration| (eid, registration))
            });
        let cached = held.and_then(|(eid, registration)| {
            self.authorized
                .read()
                .get(&(volume_id, eid))
                .filter(|entry| {
                    entry.registration == registration
                        && entry.read_at.elapsed() < self.authorization_ttl
                })
                .map(|entry| entry.volume.clone())
        });
        let from_cache = cached.is_some();
        let volume = match cached {
            Some(volume) => volume,
            None => self
                .volume_repository
                .find_by_id(volume_id)
                .await
                .map_err(|_| FsalError::VolumeNotFound(volume_id))?
                .ok_or(FsalError::VolumeNotFound(volume_id))?,
        };

        // Every check below runs on every operation, on a cached row as on
        // a fresh one; only an allow is cached.
        let granted = self
            .grant(volume, execution_id, workflow_execution_id, volume_id)
            .await?;
        if let (false, Some((eid, registration))) = (from_cache, held) {
            let mut authorized = self.authorized.write();
            let ttl = self.authorization_ttl;
            authorized.retain(|_, entry| entry.read_at.elapsed() < ttl);
            authorized.insert(
                (volume_id, eid),
                AuthorizedVolume {
                    registration,
                    read_at: std::time::Instant::now(),
                    volume: granted.clone(),
                },
            );
        }
        Ok(granted)
    }

    /// Whether `volume`'s row admits the caller: the volume is usable and
    /// the caller is its owner, or holds a registration of it now.
    async fn grant(
        &self,
        volume: Volume,
        execution_id: Option<ExecutionId>,
        workflow_execution_id: Option<uuid::Uuid>,
        volume_id: VolumeId,
    ) -> Result<Volume, FsalError> {
        // Check volume is in a usable state.
        // Volumes created for an execution start as Available and are never individually
        // transitioned to Attached (that state is used for explicit attach_volume calls).
        // Real access control is the execution ownership check below.
        let is_usable = matches!(
            volume.status,
            VolumeStatus::Available | VolumeStatus::Attached
        );
        if !is_usable {
            return Err(FsalError::VolumeNotAttached(volume_id));
        }

        let registered = || {
            execution_id
                .zip(self.volume_context_lookup.as_ref())
                .is_some_and(|(eid, lookup)| lookup.holds_registration(volume_id, eid))
        };

        // Check execution owns volume
        let is_owner = match &volume.ownership {
            crate::domain::volume::VolumeOwnership::Execution {
                execution_id: exec_id,
            } => execution_id.map(|eid| *exec_id == eid).unwrap_or(false),
            crate::domain::volume::VolumeOwnership::WorkflowExecution {
                workflow_execution_id: wf_id,
            } => {
                if let Some(wf_exec_id) = workflow_execution_id {
                    // Direct match when the handle carries a workflow_execution_id
                    if wf_exec_id == *wf_id {
                        return Ok(volume);
                    }
                }
                // A step or an agent of the run is named by its execution:
                // admitted while it holds its own registration.
                registered()
            }
            // A person's persistent volume is open to every execution the
            // orchestrator registered for it (a git clone step, a run that
            // mounts the binding, a judge child beside the agent it judges),
            // each only while its own registration holds.
            crate::domain::volume::VolumeOwnership::Persistent { .. } => registered(),
        };

        if !is_owner {
            self.event_publisher
                .publish_storage_event(StorageEvent::UnauthorizedVolumeAccess {
                    execution_id,
                    workflow_execution_id,
                    volume_id,
                    attempted_at: Utc::now(),
                    caller_node_id: None,
                    host_node_id: None,
                    transport: self.transport,
                })
                .await;

            return Err(FsalError::UnauthorizedAccess {
                execution_id: execution_id.unwrap_or_default(),
                volume_id,
            });
        }

        Ok(volume)
    }

    /// Authorize a user (not an execution) to access a volume they own.
    ///
    /// Authorisation is keyed on the full `(tenant_id, user_id, volume_id)`
    /// triple. Granting access on `(user_id, volume_id)` alone is unsound
    /// because a Keycloak `sub` is not guaranteed to be globally unique
    /// across realms, and matched a tenant-A `sub` to a tenant-B volume.
    /// See security audit 002 §4.19.
    pub async fn authorize_for_user(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        user_id: &str,
        volume_id: &VolumeId,
    ) -> Result<Volume, FsalError> {
        let volume = self
            .volume_repository
            .find_by_id(*volume_id)
            .await
            .map_err(|_| FsalError::VolumeNotFound(*volume_id))?
            .ok_or(FsalError::VolumeNotFound(*volume_id))?;

        // Tenant isolation MUST precede ownership matching: an attacker's
        // tenant-B `sub` must never collide with a tenant-A volume's
        // `Persistent { owner }` value.
        if &volume.tenant_id != tenant_id {
            return Err(FsalError::UnauthorizedAccess {
                execution_id: ExecutionId::new(),
                volume_id: *volume_id,
            });
        }

        // The owner before the status, which is the owner's to know.
        match &volume.ownership {
            crate::domain::volume::VolumeOwnership::Persistent { owner } if owner == user_id => {}
            _ => {
                return Err(FsalError::UnauthorizedAccess {
                    execution_id: ExecutionId::new(),
                    volume_id: *volume_id,
                })
            }
        }

        match &volume.status {
            VolumeStatus::Available | VolumeStatus::Attached => {}
            _ => return Err(FsalError::VolumeNotAttached(*volume_id)),
        }

        Ok(volume)
    }

    /// Hold a person's write of the file at `file_path` (a full storage path
    /// in `volume`, which `authorize_for_user` answered) to `size` bytes to
    /// the volume's quota, as [`Self::write`] holds an execution's (AEGIS
    /// ADR-079 SD2 and clause 8; aegis-architecture ITEM-87): the volume's
    /// usage is read from the running count, and a usage that cannot be read
    /// refuses the write ([`StorageError::UsageUnreadable`], never read as
    /// zero); a write that adds bytes past the quota is refused with
    /// [`FsalError::QuotaExceeded`] and its event. A write that adds no bytes
    /// is never refused. Called before anything is written; the admission is
    /// passed to [`Self::record_user_write`] once the file is written.
    pub async fn admit_user_write(
        &self,
        volume: &Volume,
        file_path: &str,
        size: u64,
    ) -> Result<UserWriteAdmission, FsalError> {
        let usage_path = self.routed_usage_path(volume);
        let current_usage = self
            .usage
            .usage(&self.storage_provider, &volume.tenant_id, &usage_path)
            .await?;
        let size_before = self
            .usage
            .size_before(&self.storage_provider, &usage_path, file_path)
            .await;
        let requested_bytes = match size_before {
            Some(before) => size.saturating_sub(before),
            None => size,
        };
        let projected_usage = current_usage.saturating_add(requested_bytes);
        if requested_bytes > 0 && projected_usage > volume.size_limit_bytes {
            let available_bytes = volume.size_limit_bytes.saturating_sub(current_usage);
            self.event_publisher
                .publish_storage_event(StorageEvent::QuotaExceeded {
                    execution_id: None,
                    workflow_execution_id: None,
                    // A person's write: the event names the volume's owner, the
                    // person `authorize_for_user` held it to (migration 111).
                    user_id: match &volume.ownership {
                        crate::domain::volume::VolumeOwnership::Persistent { owner } => {
                            Some(owner.clone())
                        }
                        _ => None,
                    },
                    volume_id: volume.id,
                    requested_bytes,
                    available_bytes,
                    exceeded_at: Utc::now(),
                    caller_node_id: None,
                    host_node_id: None,
                    transport: self.transport,
                })
                .await;
            return Err(FsalError::QuotaExceeded {
                requested_bytes,
                available_bytes,
            });
        }
        Ok(UserWriteAdmission {
            usage_path,
            file_path: file_path.to_string(),
            size_before,
        })
    }

    /// Count an admitted write ([`Self::admit_user_write`]) whose file now
    /// holds `size` bytes.
    pub fn record_user_write(&self, admission: &UserWriteAdmission, size: u64) {
        self.usage.record_size(
            &admission.usage_path,
            &admission.file_path,
            admission.size_before,
            size,
        );
    }

    /// A person's write failed, and what `volume` holds of it is not known:
    /// its count is dropped, so the next write reads the volume's usage again
    /// in full.
    pub fn forget_user_usage(&self, volume: &Volume) {
        self.usage.forget(&self.routed_usage_path(volume));
    }

    /// Delete the folder at `full_path` from storage with what it holds, and
    /// have `volume` counted again when it held anything. The write-back queue
    /// holds nothing of the volume.
    async fn delete_folder(&self, volume: &Volume, full_path: &str) -> Result<(), FsalError> {
        let entries = self.storage_provider.readdir(full_path).await;
        let empty = entries.is_ok_and(|entries| entries.is_empty());
        self.storage_provider.delete_directory(full_path).await?;
        if !empty {
            let usage_path = self.routed_usage_path(volume);
            self.usage.record_folder_removed(
                &self.storage_provider,
                &volume.tenant_id,
                &usage_path,
                full_path,
            );
        }
        Ok(())
    }

    /// Move `from` to `to` in storage, and count it for `volume`.
    async fn rename_counted(
        &self,
        volume: &Volume,
        from: &str,
        to: &str,
    ) -> Result<(), StorageError> {
        let (provider, usage_path) = (&self.storage_provider, self.routed_usage_path(volume));
        let reading = self.usage.reading(&usage_path);
        let from_size = self.usage.size_before(provider, &usage_path, from).await;
        let to_size = self.usage.size_before(provider, &usage_path, to).await;
        provider.rename(from, to).await?;
        self.usage
            .record_rename(&usage_path, (from, from_size), (to, to_size), reading);
        Ok(())
    }

    // ── A person's operations on their own volume (AEGIS ADR-079 SD2) ──────
    //
    // `FileOperationsService` performs every file operation through the FSAL
    // (DEC-79 CLAUSE-722; aegis-architecture ITEM-177). A person's request
    // carries neither an execution nor a manifest policy, so these take the
    // volume `authorize_for_user` answered and the person's user id: the path
    // is sanitized as an execution's is, held to the owner policy over the
    // whole volume, routed under the volume's own root, served from the
    // write-back queue where the volume has one, and each emits the storage
    // event an execution's operation emits, naming the person in `user_id`
    // with neither execution id set.

    /// A person's path in their own volume: sanitized from the volume's root
    /// and held to [`FsalAccessPolicy::volume_owner`].
    fn user_path(&self, path: &str, write: bool) -> Result<String, FsalError> {
        let canonical = self.path_sanitizer.canonicalize(path, Some("/"))?;
        let path = canonical.to_string_lossy().replace('\\', "/");
        let policy = FsalAccessPolicy::volume_owner();
        if write {
            self.enforce_write_policy(&policy, &path)?;
        } else {
            self.enforce_read_policy(&policy, &path)?;
        }
        Ok(path)
    }

    /// `path` in `volume` under the volume's own root. A person's volume is
    /// addressed from its root whatever an execution registered it with.
    fn routed_own_path(&self, volume: &Volume, path: &str) -> String {
        match &volume.backend {
            crate::domain::volume::VolumeBackend::SeaweedFS { remote_path, .. } => {
                format!("{}/{}", remote_path, path.trim_start_matches('/'))
            }
            _ => self.routed_storage_path(volume, path),
        }
    }

    /// Read `length` bytes at `offset` of the file at `path` in `volume`, a
    /// person's own volume as [`Self::authorize_for_user`] answered it, as
    /// [`Self::read`] reads an execution's. Emits `FileRead` naming `user_id`.
    pub async fn read_for_user(
        &self,
        volume: &Volume,
        user_id: &str,
        path: &str,
        offset: u64,
        length: usize,
    ) -> Result<Vec<u8>, FsalError> {
        let start = std::time::Instant::now();
        let path = self.user_path(path, false)?;
        let full_path = self.routed_own_path(volume, &path);

        let queued = match self.write_back_gate(volume).await? {
            Some(mut gate) => gate.read(&full_path, offset, length),
            None => None,
        };
        let data = match queued {
            Some(data) => data,
            None => {
                let storage_handle = self
                    .storage_provider
                    .open_file(&full_path, OpenMode::ReadOnly)
                    .await?;
                let read = self
                    .storage_provider
                    .read_at(&storage_handle, offset, length)
                    .await;
                let _ = self.storage_provider.close_file(&storage_handle).await;
                read?
            }
        };

        self.event_publisher
            .publish_storage_event(StorageEvent::FileRead {
                execution_id: None,
                workflow_execution_id: None,
                user_id: Some(user_id.to_string()),
                volume_id: volume.id,
                path,
                offset,
                bytes_read: data.len() as u64,
                duration_ms: start.elapsed().as_millis() as u64,
                read_at: Utc::now(),
                caller_node_id: None,
                host_node_id: None,
                transport: self.transport,
            })
            .await;

        Ok(data)
    }

    /// The attributes of `path` in a person's own `volume`, as
    /// [`Self::getattr`] reads an execution's, with storage's own owner (no
    /// container to squash to). Emits no event, as `getattr` emits none.
    pub async fn getattr_for_user(
        &self,
        volume: &Volume,
        path: &str,
    ) -> Result<FileAttributes, FsalError> {
        let path = self.user_path(path, false)?;
        let full_path = self.routed_own_path(volume, &path);
        let queued = match self.write_back_gate(volume).await? {
            Some(mut gate) => gate.stat(&full_path),
            None => None,
        };
        match queued {
            Some(attrs) => Ok(attrs?),
            None => Ok(self.storage_provider.stat(&full_path).await?),
        }
    }

    /// List `path` in a person's own `volume`, as [`Self::readdir`] lists an
    /// execution's. Emits `DirectoryListed` naming `user_id`.
    pub async fn readdir_for_user(
        &self,
        volume: &Volume,
        user_id: &str,
        path: &str,
    ) -> Result<Vec<DirEntry>, FsalError> {
        let path = self.user_path(path, false)?;
        let full_path = self.routed_own_path(volume, &path);

        let entries = match self.write_back_gate(volume).await? {
            Some(mut gate) => match gate.readdir(&full_path) {
                Some(entries) => entries,
                None => {
                    let entries = self.storage_provider.readdir(&full_path).await?;
                    gate.listed(&full_path, &entries);
                    entries
                }
            },
            None => self.storage_provider.readdir(&full_path).await?,
        };

        self.event_publisher
            .publish_storage_event(StorageEvent::DirectoryListed {
                execution_id: None,
                workflow_execution_id: None,
                user_id: Some(user_id.to_string()),
                volume_id: volume.id,
                path,
                entry_count: entries.len(),
                listed_at: Utc::now(),
                caller_node_id: None,
                host_node_id: None,
                transport: self.transport,
            })
            .await;

        Ok(entries)
    }

    /// Create the directory `path` in a person's own `volume`, as
    /// [`Self::create_directory`] creates an execution's, through the
    /// write-back queue where the volume has one. Emits `FileCreated` naming
    /// `user_id`.
    pub async fn create_directory_for_user(
        &self,
        volume: &Volume,
        user_id: &str,
        path: &str,
    ) -> Result<(), FsalError> {
        let path = self.user_path(path, true)?;
        let full_path = self.routed_own_path(volume, &path);

        let mut gate = self.write_back_gate(volume).await?;
        let queued = match gate.as_mut() {
            Some(gate) => {
                if let Some((parent, _)) = full_path.rsplit_once('/') {
                    if !parent.is_empty() {
                        self.learn_directory(gate, parent).await;
                    }
                }
                gate.try_create_directory(&full_path)
            }
            None => false,
        };
        if !queued {
            if let Some(gate) = gate.as_mut() {
                gate.barrier().await?;
            }
            self.storage_provider.create_directory(&full_path).await?;
            if let Some(gate) = gate.as_mut() {
                gate.created(&full_path, crate::domain::storage::FileType::Directory);
            }
        }
        drop(gate);

        self.event_publisher
            .publish_storage_event(StorageEvent::FileCreated {
                execution_id: None,
                workflow_execution_id: None,
                user_id: Some(user_id.to_string()),
                volume_id: volume.id,
                path,
                created_at: Utc::now(),
                caller_node_id: None,
                host_node_id: None,
                transport: self.transport,
            })
            .await;

        Ok(())
    }

    /// Write `data` as the whole of the file at `path` in a person's own
    /// `volume`: the file is created, or emptied, and written from offset 0,
    /// as [`Self::create_file`] and [`Self::write`] write an execution's,
    /// after what the volume's write-back queue holds. `admission` is the
    /// write [`Self::admit_user_write`] held to the volume's quota for the
    /// same file and size; the bytes are counted once written, and a write
    /// that fails once the file exists drops the volume's count so it is
    /// read again in full. Emits `FileWritten` naming `user_id`.
    pub async fn write_for_user(
        &self,
        volume: &Volume,
        user_id: &str,
        path: &str,
        data: &[u8],
        admission: &UserWriteAdmission,
    ) -> Result<(), FsalError> {
        self.write_at_for_user(volume, user_id, path, 0, data, admission)
            .await
    }

    /// Lay `data` at `offset` of the file at `path` in a person's own
    /// `volume`, as [`Self::write_for_user`] writes a whole one: at 0 the
    /// file is created, or emptied; further on it is one that is there and
    /// holds `offset` bytes, so with `data` it is `offset` and `data` long.
    /// `admission` holds the file the write is part of.
    pub async fn write_at_for_user(
        &self,
        volume: &Volume,
        user_id: &str,
        path: &str,
        offset: u64,
        data: &[u8],
        admission: &UserWriteAdmission,
    ) -> Result<(), FsalError> {
        let start = std::time::Instant::now();
        let path = self.user_path(path, true)?;
        let full_path = self.routed_own_path(volume, &path);

        let mut gate = self.write_back_gate(volume).await?;
        if let Some(gate) = gate.as_mut() {
            gate.barrier().await?;
        }
        let handle = if offset == 0 {
            self.storage_provider.create_file(&full_path, 0o644).await?
        } else {
            self.storage_provider
                .open_file(&full_path, OpenMode::WriteOnly)
                .await?
        };
        let written = self.storage_provider.write_at(&handle, offset, data).await;
        let _ = self.storage_provider.close_file(&handle).await;
        if let Some(gate) = gate.as_mut() {
            gate.created(&full_path, crate::domain::storage::FileType::File);
        }
        drop(gate);
        let bytes_written = match written {
            Ok(bytes_written) => bytes_written,
            Err(e) => {
                self.forget_user_usage(volume);
                return Err(e.into());
            }
        };
        self.record_user_write(admission, offset + data.len() as u64);

        self.event_publisher
            .publish_storage_event(StorageEvent::FileWritten {
                execution_id: None,
                workflow_execution_id: None,
                user_id: Some(user_id.to_string()),
                volume_id: volume.id,
                path,
                offset,
                bytes_written: bytes_written as u64,
                duration_ms: start.elapsed().as_millis() as u64,
                written_at: Utc::now(),
                caller_node_id: None,
                host_node_id: None,
                transport: self.transport,
            })
            .await;

        Ok(())
    }

    /// Delete the file or the directory at `path` in a person's own
    /// `volume`, as [`Self::delete_file`] and [`Self::delete_directory`]
    /// delete an execution's: from the write-back queue when it holds it,
    /// otherwise from storage after what the queue holds, as the
    /// directory storage says it is, with everything in it, or as a file and,
    /// when there is no such file, as a directory. After a directory that held
    /// anything, the volume is counted again in the background. Emits
    /// `FileDeleted` naming `user_id`.
    pub async fn delete_for_user(
        &self,
        volume: &Volume,
        user_id: &str,
        path: &str,
    ) -> Result<(), FsalError> {
        let path = self.user_path(path, true)?;
        let full_path = self.routed_own_path(volume, &path);

        // The ledger keeps the file's size for `record_removed`.
        let usage_path = self.routed_usage_path(volume);
        self.usage
            .size_before(&self.storage_provider, &usage_path, &full_path)
            .await;
        let mut gate = self.write_back_gate(volume).await?;
        let queued = match gate.as_mut() {
            Some(gate) => {
                gate.try_delete_file(&full_path).is_some() || gate.try_delete_directory(&full_path)
            }
            None => false,
        };
        if !queued {
            if let Some(gate) = gate.as_mut() {
                gate.barrier().await?;
            }
            let is_directory = matches!(
                self.storage_provider.stat(&full_path).await,
                Ok(attrs) if attrs.file_type == crate::domain::storage::FileType::Directory
            );
            if is_directory {
                self.delete_folder(volume, &full_path).await?;
            } else {
                match self.storage_provider.delete_file(&full_path).await {
                    Err(StorageError::FileNotFound(_)) | Err(StorageError::NotFound(_)) => {
                        self.delete_folder(volume, &full_path).await?
                    }
                    other => other?,
                }
            }
            if let Some(gate) = gate.as_mut() {
                gate.removed(&full_path);
            }
        }
        drop(gate);
        self.usage.record_removed(&usage_path, &full_path);

        self.event_publisher
            .publish_storage_event(StorageEvent::FileDeleted {
                execution_id: None,
                workflow_execution_id: None,
                user_id: Some(user_id.to_string()),
                volume_id: volume.id,
                path,
                deleted_at: Utc::now(),
                caller_node_id: None,
                host_node_id: None,
                transport: self.transport,
            })
            .await;

        Ok(())
    }

    /// Move `from` to `to` in a person's own `volume`, as [`Self::rename`]
    /// moves an execution's: in storage, after what the write-back queue
    /// holds. The volume's count is read again in full. Emits `FileCreated`
    /// at `to` naming `user_id`, as `rename` records a move.
    pub async fn rename_for_user(
        &self,
        volume: &Volume,
        user_id: &str,
        from: &str,
        to: &str,
    ) -> Result<(), FsalError> {
        self.move_for_user(volume, user_id, from, to, true).await
    }

    /// Move `from` to `to` as [`Self::rename_for_user`] does, over a file at
    /// `to` only when the caller says `replace`: otherwise, and always for a
    /// folder or `from` itself at `to`, nothing moves and the answer is
    /// `StorageError::AlreadyExists(to)`. Storage's own move replaces without
    /// a word, so `to` is looked up right before it, under the volume's
    /// write-back gate where it has one.
    pub async fn move_for_user(
        &self,
        volume: &Volume,
        user_id: &str,
        from: &str,
        to: &str,
        replace: bool,
    ) -> Result<(), FsalError> {
        let from = self.user_path(from, true)?;
        let to = self.user_path(to, true)?;
        let from_full = self.routed_own_path(volume, &from);
        let to_full = self.routed_own_path(volume, &to);

        let mut gate = self.write_back_gate(volume).await?;
        if let Some(gate) = gate.as_mut() {
            gate.barrier().await?;
        }
        match self.storage_provider.stat(&to_full).await {
            Ok(there)
                if !replace
                    || from == to
                    || there.file_type == crate::domain::storage::FileType::Directory =>
            {
                return Err(StorageError::AlreadyExists(to).into());
            }
            Ok(_) | Err(StorageError::FileNotFound(_) | StorageError::NotFound(_)) => {}
            Err(e) => return Err(e.into()),
        }
        self.rename_counted(volume, &from_full, &to_full).await?;
        if let Some(gate) = gate.as_mut() {
            gate.renamed(&from_full, &to_full);
        }
        drop(gate);

        self.event_publisher
            .publish_storage_event(StorageEvent::FileCreated {
                execution_id: None,
                workflow_execution_id: None,
                user_id: Some(user_id.to_string()),
                volume_id: volume.id,
                path: to,
                created_at: Utc::now(),
                caller_node_id: None,
                host_node_id: None,
                transport: self.transport,
            })
            .await;

        Ok(())
    }

    /// Enforce filesystem policy for read operation
    fn enforce_read_policy(&self, policy: &FsalAccessPolicy, path: &str) -> Result<(), FsalError> {
        // Check if path matches any read allowlist pattern
        let allowed = policy
            .read
            .iter()
            .any(|pattern| policy_pattern_admits(pattern, path));

        if !allowed {
            return Err(FsalError::PolicyViolation(format!(
                "Read not allowed for path: {path}"
            )));
        }

        Ok(())
    }

    /// Enforce filesystem policy for write operation
    fn enforce_write_policy(&self, policy: &FsalAccessPolicy, path: &str) -> Result<(), FsalError> {
        // Check if path matches any write allowlist pattern
        let allowed = policy
            .write
            .iter()
            .any(|pattern| policy_pattern_admits(pattern, path));

        if !allowed {
            return Err(FsalError::PolicyViolation(format!(
                "Write not allowed for path: {path}"
            )));
        }

        Ok(())
    }

    /// Emit a `FilesystemPolicyViolation` storage event.
    ///
    /// Called by FSAL methods when `enforce_read_policy` or
    /// `enforce_write_policy` fails, providing a forensic audit trail
    /// for misconfigured or malicious access attempts.
    async fn emit_policy_violation(
        &self,
        ctx: PolicyViolationContext,
        path: &str,
        error: &FsalError,
    ) {
        self.event_publisher
            .publish_storage_event(StorageEvent::FilesystemPolicyViolation {
                execution_id: ctx.execution_id,
                workflow_execution_id: ctx.workflow_execution_id,
                volume_id: ctx.volume_id,
                operation: ctx.operation.to_string(),
                path: path.to_string(),
                policy_rule: error.to_string(),
                violated_at: Utc::now(),
                caller_node_id: ctx.caller_node_id,
                host_node_id: ctx.host_node_id,
                transport: self.transport,
            })
            .await;
    }

    /// Lookup a file/directory (NFS LOOKUP operation)
    pub async fn lookup(
        &self,
        handle: &AegisFileHandle,
        parent_path: &str,
        name: &str,
    ) -> Result<AegisFileHandle, FsalError> {
        // 1. Authorize
        let _volume = self.authorize_handle(handle).await?;

        // 2. Build child path
        let child_path = if parent_path == "/" || parent_path.is_empty() {
            format!("/{name}")
        } else {
            format!("{}/{}", parent_path.trim_end_matches('/'), name)
        };

        // 3. Sanitize path
        let canonical = self
            .path_sanitizer
            .canonicalize(&child_path, Some(parent_path))?;

        let canonical_str = canonical.to_str().unwrap().replace("\\", "/");

        // 4. Create new handle — propagate the same execution context as the parent
        let new_handle = match &handle.execution_context {
            HandleExecutionContext::Agent(exec_id) => {
                AegisFileHandle::new(*exec_id, handle.volume_id, &canonical_str)
            }
            HandleExecutionContext::Workflow(wf_id) => {
                AegisFileHandle::new_for_workflow(*wf_id, handle.volume_id, &canonical_str)
            }
        };

        Ok(new_handle)
    }

    /// Read from file at offset
    pub async fn read(
        &self,
        handle: &AegisFileHandle,
        path: &str,
        policy: &FsalAccessPolicy,
        offset: u64,
        length: usize,
    ) -> Result<Vec<u8>, FsalError> {
        let start = std::time::Instant::now();

        // 1. Authorize
        let volume = self.authorize_handle(handle).await?;

        // 2. Sanitize path — NFS paths are volume-local (root = "/")
        let canonical = self.path_sanitizer.canonicalize(path, Some("/"))?;
        let path_string = canonical.to_str().unwrap().replace("\\", "/");
        let path_str = path_string.as_str();
        if let Err(e) = self.enforce_read_policy(policy, path_str) {
            self.emit_policy_violation(
                PolicyViolationContext {
                    execution_id: handle.execution_id().copied(),
                    workflow_execution_id: handle.workflow_execution_id(),
                    volume_id: handle.volume_id,
                    operation: "read",
                    caller_node_id: None,
                    host_node_id: None,
                },
                path_str,
                &e,
            )
            .await;
            return Err(e);
        }
        let full_path = self.routed_storage_path(&volume, path_str);

        // 3. Read from the write-back queue, else via storage provider
        let queued = match self.write_back_gate(&volume).await? {
            Some(mut gate) => gate.read(&full_path, offset, length),
            None => None,
        };
        let data = match queued {
            Some(data) => data,
            None => {
                let storage_handle = self
                    .storage_provider
                    .open_file(&full_path, OpenMode::ReadOnly)
                    .await?;
                let data = self
                    .storage_provider
                    .read_at(&storage_handle, offset, length)
                    .await?;
                let _ = self.storage_provider.close_file(&storage_handle).await;
                data
            }
        };

        // 4. Publish event
        let duration_ms = start.elapsed().as_millis() as u64;
        self.event_publisher
            .publish_storage_event(StorageEvent::FileRead {
                execution_id: handle.execution_id().copied(),
                workflow_execution_id: handle.workflow_execution_id(),
                user_id: None,
                volume_id: handle.volume_id,
                path: path_str.to_string(),
                offset,
                bytes_read: data.len() as u64,
                duration_ms,
                read_at: Utc::now(),
                caller_node_id: None,
                host_node_id: None,
                transport: self.transport,
            })
            .await;

        Ok(data)
    }

    /// Write to file at offset
    pub async fn write(
        &self,
        handle: &AegisFileHandle,
        path: &str,
        policy: &FsalAccessPolicy,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, FsalError> {
        let start = std::time::Instant::now();

        // 1. Authorize and get volume for quota checking
        let volume = self.authorize_handle(handle).await?;

        // 2. Sanitize path — NFS paths are volume-local (root = "/")
        let canonical = self.path_sanitizer.canonicalize(path, Some("/"))?;
        let path_string = canonical.to_str().unwrap().replace("\\", "/");
        let path_str = path_string.as_str();
        if let Err(e) = self.enforce_write_policy(policy, path_str) {
            self.emit_policy_violation(
                PolicyViolationContext {
                    execution_id: handle.execution_id().copied(),
                    workflow_execution_id: handle.workflow_execution_id(),
                    volume_id: handle.volume_id,
                    operation: "write",
                    caller_node_id: None,
                    host_node_id: None,
                },
                path_str,
                &e,
            )
            .await;
            return Err(e);
        }
        let full_path = self.routed_storage_path(&volume, path_str);
        let usage_path = self.routed_usage_path(&volume);

        // 3. Proactive quota enforcement (ADR-036), from the volume's
        // running usage count: a write is held to the quota by the bytes it
        // adds past the file's end.
        let current_usage = self
            .usage
            .usage(&self.storage_provider, &volume.tenant_id, &usage_path)
            .await?;
        let size_before = self
            .usage
            .size_before(&self.storage_provider, &usage_path, &full_path)
            .await;
        let end = offset.saturating_add(data.len() as u64);
        let requested_bytes = match size_before {
            Some(size) => end.saturating_sub(size),
            None => data.len() as u64,
        };
        let projected_usage = current_usage.saturating_add(requested_bytes);

        // A write that adds no bytes (an overwrite inside the file) is never
        // refused, even on a volume already over its quota.
        if requested_bytes > 0 && projected_usage > volume.size_limit_bytes {
            let available_bytes = volume.size_limit_bytes.saturating_sub(current_usage);

            // Publish quota exceeded event
            self.event_publisher
                .publish_storage_event(StorageEvent::QuotaExceeded {
                    execution_id: handle.execution_id().copied(),
                    workflow_execution_id: handle.workflow_execution_id(),
                    user_id: None,
                    volume_id: handle.volume_id,
                    requested_bytes,
                    available_bytes,
                    exceeded_at: Utc::now(),
                    caller_node_id: None,
                    host_node_id: None,
                    transport: self.transport,
                })
                .await;

            return Err(FsalError::QuotaExceeded {
                requested_bytes,
                available_bytes,
            });
        }

        // 4. Write via storage provider
        // Into the write-back queue when it holds the file; otherwise what
        // it holds goes first, and the write goes to storage after it.
        let mut gate = self.write_back_gate(&volume).await?;
        let queued = gate
            .as_mut()
            .and_then(|gate| gate.try_write(&full_path, offset, data));
        let bytes_written = if queued.is_some() {
            data.len()
        } else {
            if let Some(gate) = gate.as_mut() {
                gate.barrier().await?;
            }
            let storage_handle = self
                .storage_provider
                .open_file(&full_path, OpenMode::WriteOnly)
                .await?;
            let bytes_written = self
                .storage_provider
                .write_at(&storage_handle, offset, data)
                .await?;
            let _ = self.storage_provider.close_file(&storage_handle).await;
            bytes_written
        };
        drop(gate);
        self.usage.record_write(
            &usage_path,
            &full_path,
            size_before,
            offset.saturating_add(bytes_written as u64),
        );

        // 5. Publish event
        let duration_ms = start.elapsed().as_millis() as u64;
        self.event_publisher
            .publish_storage_event(StorageEvent::FileWritten {
                execution_id: handle.execution_id().copied(),
                workflow_execution_id: handle.workflow_execution_id(),
                user_id: None,
                volume_id: handle.volume_id,
                path: path_str.to_string(),
                offset,
                bytes_written: bytes_written as u64,
                duration_ms,
                written_at: Utc::now(),
                caller_node_id: None,
                host_node_id: None,
                transport: self.transport,
            })
            .await;

        Ok(bytes_written)
    }

    /// The length of the file at `full_path` as the write-back queue or
    /// storage holds it.
    async fn current_size(
        &self,
        gate: &mut Option<Gate<'_>>,
        full_path: &str,
    ) -> Result<u64, FsalError> {
        match gate.as_mut().and_then(|gate| gate.stat(full_path)) {
            Some(attrs) => Ok(attrs?.size),
            None => Ok(self.storage_provider.stat(full_path).await?.size),
        }
    }

    /// Set a file's length (truncate): a `size` below the length cuts the
    /// file there, and one beyond it extends the file with zero bytes. It is
    /// a write, under the write policy as `write` is, and a growth past the
    /// volume's quota is refused as a write's would be.
    pub async fn truncate(
        &self,
        handle: &AegisFileHandle,
        path: &str,
        policy: &FsalAccessPolicy,
        size: u64,
    ) -> Result<(), FsalError> {
        // 1. Authorize and get volume for quota checking
        let volume = self.authorize_handle(handle).await?;

        // 2. Sanitize path and enforce the write policy
        let canonical = self.path_sanitizer.canonicalize(path, Some("/"))?;
        let path_string = canonical.to_str().unwrap().replace("\\", "/");
        let path_str = path_string.as_str();
        if let Err(e) = self.enforce_write_policy(policy, path_str) {
            self.emit_policy_violation(
                PolicyViolationContext {
                    execution_id: handle.execution_id().copied(),
                    workflow_execution_id: handle.workflow_execution_id(),
                    volume_id: handle.volume_id,
                    operation: "write",
                    caller_node_id: None,
                    host_node_id: None,
                },
                path_str,
                &e,
            )
            .await;
            return Err(e);
        }
        let full_path = self.routed_storage_path(&volume, path_str);
        let usage_path = self.routed_usage_path(&volume);

        // 3. A truncate that grows the file is held to the quota by its
        // growth. It waits for the volume's count without the write-back
        // queue: a first count can take long, and the host's leases wait for
        // the queue. The file may have changed by then.
        let mut gate = self.write_back_gate(&volume).await?;
        let mut current_size = self.current_size(&mut gate, &full_path).await?;
        if size > current_size {
            drop(gate);
            let current_usage = self
                .usage
                .usage(&self.storage_provider, &volume.tenant_id, &usage_path)
                .await?;
            gate = self.write_back_gate(&volume).await?;
            current_size = self.current_size(&mut gate, &full_path).await?;
            let requested_bytes = size.saturating_sub(current_size);
            let projected_usage = current_usage.saturating_add(requested_bytes);
            if requested_bytes > 0 && projected_usage > volume.size_limit_bytes {
                let available_bytes = volume.size_limit_bytes.saturating_sub(current_usage);
                self.event_publisher
                    .publish_storage_event(StorageEvent::QuotaExceeded {
                        execution_id: handle.execution_id().copied(),
                        workflow_execution_id: handle.workflow_execution_id(),
                        user_id: None,
                        volume_id: handle.volume_id,
                        requested_bytes,
                        available_bytes,
                        exceeded_at: Utc::now(),
                        caller_node_id: None,
                        host_node_id: None,
                        transport: self.transport,
                    })
                    .await;
                return Err(FsalError::QuotaExceeded {
                    requested_bytes,
                    available_bytes,
                });
            }
        }

        // 4. Set the length via the storage provider
        self.usage.keep_size(&usage_path, &full_path, current_size);
        let queued = gate
            .as_mut()
            .and_then(|gate| gate.try_truncate(&full_path, size));
        if queued.is_none() {
            if let Some(gate) = gate.as_mut() {
                gate.barrier().await?;
            }
            self.storage_provider.truncate(&full_path, size).await?;
        }
        drop(gate);
        self.usage
            .record_size(&usage_path, &full_path, Some(current_size), size);
        Ok(())
    }

    /// Set a file's mode (`chmod`) to 0755 or 0644, the two modes a volume
    /// file keeps. Any other mode is refused, never answered with success
    /// and left undone; a directory keeps 0755. It is a write, under the
    /// write policy as `truncate` is (ADR-036 Update
    /// `file-modes-2026-12-22`, M5).
    pub async fn set_mode(
        &self,
        handle: &AegisFileHandle,
        path: &str,
        policy: &FsalAccessPolicy,
        mode: u32,
    ) -> Result<(), FsalError> {
        use crate::domain::storage::{settable_file_mode, FileType};

        // 1. Authorize
        let volume = self.authorize_handle(handle).await?;

        // 2. Sanitize path and enforce the write policy
        let canonical = self.path_sanitizer.canonicalize(path, Some("/"))?;
        let path_string = canonical.to_str().unwrap().replace("\\", "/");
        let path_str = path_string.as_str();
        if let Err(e) = self.enforce_write_policy(policy, path_str) {
            self.emit_policy_violation(
                PolicyViolationContext {
                    execution_id: handle.execution_id().copied(),
                    workflow_execution_id: handle.workflow_execution_id(),
                    volume_id: handle.volume_id,
                    operation: "write",
                    caller_node_id: None,
                    host_node_id: None,
                },
                path_str,
                &e,
            )
            .await;
            return Err(e);
        }
        let full_path = self.routed_storage_path(&volume, path_str);

        // 3. The file as the write-back queue or storage holds it
        let mut gate = self.write_back_gate(&volume).await?;
        let attrs = match gate.as_mut().and_then(|gate| gate.stat(&full_path)) {
            Some(attrs) => attrs?,
            None => self.storage_provider.stat(&full_path).await?,
        };

        // 4. Only git's two modes are set, and a directory keeps 0755
        let directory = attrs.file_type == FileType::Directory;
        let settable = settable_file_mode(mode).filter(|m| !directory || *m == 0o755);
        let Some(mode) = settable else {
            return Err(FsalError::Storage(StorageError::PermissionDenied(format!(
                "mode {:o} of {path_str} refused: a file keeps 0755 or 0644",
                mode & 0o7777
            ))));
        };
        if attrs.mode == mode {
            return Ok(());
        }

        // 5. Set it in the queue when the queue holds the file, else in storage
        let queued = gate
            .as_mut()
            .is_some_and(|gate| gate.try_set_mode(&full_path, mode));
        if !queued {
            if let Some(gate) = gate.as_mut() {
                gate.barrier().await?;
            }
            self.storage_provider.set_mode(&full_path, mode).await?;
        }
        Ok(())
    }

    /// Create a file
    pub async fn create_file(
        &self,
        req: CreateFsalFileRequest<'_>,
    ) -> Result<AegisFileHandle, FsalError> {
        let CreateFsalFileRequest {
            execution_id,
            volume_id,
            path,
            mode,
            policy,
            emit_event,
            caller_node_id,
            host_node_id,
            workflow_execution_id,
        } = req;
        let mode = crate::domain::storage::volume_file_mode(mode);

        // 1. Authorize
        let volume = self
            .authorize_inner(Some(execution_id), workflow_execution_id, volume_id)
            .await?;

        // 2. Sanitize path — NFS paths are volume-local (root = "/")
        let canonical = self.path_sanitizer.canonicalize(path, Some("/"))?;
        let path_string = canonical.to_str().unwrap().replace("\\", "/");
        let path_str = path_string.as_str();

        // 3. Enforce write policy
        if let Err(e) = self.enforce_write_policy(policy, path_str) {
            self.emit_policy_violation(
                PolicyViolationContext {
                    execution_id: if workflow_execution_id.is_some() {
                        None
                    } else {
                        Some(execution_id)
                    },
                    workflow_execution_id,
                    volume_id,
                    operation: "write",
                    caller_node_id,
                    host_node_id,
                },
                path_str,
                &e,
            )
            .await;
            return Err(e);
        }

        // 4. Build full remote path
        let full_path = self.routed_storage_path(&volume, path_str);

        let usage_path = self.routed_usage_path(&volume);
        let parent = std::path::Path::new(&full_path)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .filter(|p| !p.is_empty() && p != "/");

        // 5. Into the write-back queue when the parent's names are known
        // (learned by one listing per directory), with no lookup at all.
        let mut gate = self.write_back_gate(&volume).await?;
        let mut queued = false;
        if let (Some(gate), Some(parent)) = (gate.as_mut(), parent.as_deref()) {
            self.learn_directory(gate, parent).await;
            let size_before = match gate.stat(&full_path) {
                Some(Ok(attrs)) => Some(attrs.size),
                Some(Err(_)) => Some(0),
                None => None,
            };
            if let Some(size) = size_before {
                self.usage.keep_size(&usage_path, &full_path, size);
            }
            queued = size_before.is_some() && gate.try_create_file(&full_path, mode);
            if queued {
                self.usage
                    .record_size(&usage_path, &full_path, size_before, 0);
            } else {
                gate.barrier().await?;
            }
        }
        if queued {
            drop(gate);
            return self
                .created_file(CreateFsalFileRequest {
                    execution_id,
                    volume_id,
                    path: path_str,
                    mode,
                    policy,
                    emit_event,
                    caller_node_id,
                    host_node_id,
                    workflow_execution_id,
                })
                .await;
        }

        // 6. Ensure the parent directory exists (SeaweedFS does not create
        // parent directories). One that is already there is no error: the
        // local provider answers `AlreadyExists` for it (ITEM-558).
        if let Some(parent) = parent.as_deref() {
            match self.storage_provider.create_directory(parent).await {
                Ok(()) | Err(StorageError::AlreadyExists(_)) => {}
                Err(e) => return Err(FsalError::Storage(e)),
            }
        }

        // 7. Create file via storage provider, with the mode it keeps (ADR-036
        // Update `file-modes-2026-12-22`, M4), which leaves it empty
        let size_before = self
            .usage
            .size_before(&self.storage_provider, &usage_path, &full_path)
            .await;
        let handle = self.storage_provider.create_file(&full_path, mode).await?;
        let _ = self.storage_provider.close_file(&handle).await; // Close immediately
        if let Some(gate) = gate.as_mut() {
            if let Some(parent) = parent.as_deref() {
                gate.created(parent, crate::domain::storage::FileType::Directory);
            }
            gate.created(&full_path, crate::domain::storage::FileType::File);
        }
        drop(gate);
        self.usage
            .record_size(&usage_path, &full_path, size_before, 0);

        self.created_file(CreateFsalFileRequest {
            execution_id,
            volume_id,
            path: path_str,
            mode,
            policy,
            emit_event,
            caller_node_id,
            host_node_id,
            workflow_execution_id,
        })
        .await
    }

    /// The handle and event of a file `create_file` made.
    async fn created_file(
        &self,
        req: CreateFsalFileRequest<'_>,
    ) -> Result<AegisFileHandle, FsalError> {
        let CreateFsalFileRequest {
            execution_id,
            volume_id,
            path: path_str,
            emit_event,
            caller_node_id,
            host_node_id,
            workflow_execution_id,
            ..
        } = req;
        // 7. Create Aegis file handle
        let aegis_handle = AegisFileHandle::new(execution_id, volume_id, path_str);
        aegis_handle.validate_size()?;

        // 8. Publish event only when the caller confirms the overall write will not follow
        if emit_event {
            self.event_publisher
                .publish_storage_event(StorageEvent::FileCreated {
                    execution_id: if workflow_execution_id.is_some() {
                        None
                    } else {
                        Some(execution_id)
                    },
                    workflow_execution_id,
                    user_id: None,
                    volume_id,
                    path: path_str.to_string(),
                    created_at: Utc::now(),
                    caller_node_id,
                    host_node_id,
                    transport: self.transport,
                })
                .await;
        }

        Ok(aegis_handle)
    }

    /// Get file attributes (stat)
    pub async fn getattr(
        &self,
        execution_id: ExecutionId,
        volume_id: VolumeId,
        path: &str,
        container_uid: u32,
        container_gid: u32,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<FileAttributes, FsalError> {
        // 1. Authorize
        let volume = self
            .authorize_inner(Some(execution_id), workflow_execution_id, volume_id)
            .await?;

        // 2. Sanitize path — NFS paths are volume-local (root = "/")
        let canonical = self.path_sanitizer.canonicalize(path, Some("/"))?;
        let path_str = canonical.to_str().unwrap();

        // 4. Build full remote path
        let full_path = self.routed_storage_path(&volume, path_str);

        // 5. Get attributes from the write-back queue, else storage provider
        let queued = match self.write_back_gate(&volume).await? {
            Some(mut gate) => gate.stat(&full_path),
            None => None,
        };
        let mut attrs = match queued {
            Some(attrs) => attrs?,
            None => self.storage_provider.stat(&full_path).await?,
        };

        // 6. Override UID/GID (permission squashing per ADR-036)
        attrs.uid = container_uid;
        attrs.gid = container_gid;

        Ok(attrs)
    }

    /// List directory contents (readdir)
    #[allow(clippy::too_many_arguments)]
    pub async fn readdir(
        &self,
        execution_id: ExecutionId,
        volume_id: VolumeId,
        path: &str,
        policy: &FsalAccessPolicy,
        caller_node_id: Option<NodeId>,
        host_node_id: Option<NodeId>,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<Vec<DirEntry>, FsalError> {
        // 1. Authorize
        let volume = self
            .authorize_inner(Some(execution_id), workflow_execution_id, volume_id)
            .await?;

        // 2. Sanitize path — NFS paths are volume-local (root = "/")
        let canonical = self.path_sanitizer.canonicalize(path, Some("/"))?;
        let path_str = canonical.to_str().unwrap();

        // 3. Enforce read policy
        if let Err(e) = self.enforce_read_policy(policy, path_str) {
            self.emit_policy_violation(
                PolicyViolationContext {
                    execution_id: if workflow_execution_id.is_some() {
                        None
                    } else {
                        Some(execution_id)
                    },
                    workflow_execution_id,
                    volume_id,
                    operation: "read",
                    caller_node_id,
                    host_node_id,
                },
                path_str,
                &e,
            )
            .await;
            return Err(e);
        }

        // 4. Build full remote path
        let full_path = self.routed_storage_path(&volume, path_str);

        // 5. List directory via storage provider
        // A directory the write-back queue knows whole is answered from it;
        // any other listing is learned, the queue held so no change of the
        // volume races it.
        let entries = match self.write_back_gate(&volume).await? {
            Some(mut gate) => match gate.readdir(&full_path) {
                Some(entries) => entries,
                None => {
                    let entries = self.storage_provider.readdir(&full_path).await?;
                    gate.listed(&full_path, &entries);
                    entries
                }
            },
            None => self.storage_provider.readdir(&full_path).await?,
        };

        // 6. Publish event
        self.event_publisher
            .publish_storage_event(StorageEvent::DirectoryListed {
                execution_id: if workflow_execution_id.is_some() {
                    None
                } else {
                    Some(execution_id)
                },
                workflow_execution_id,
                user_id: None,
                volume_id,
                path: path_str.to_string(),
                entry_count: entries.len(),
                listed_at: Utc::now(),
                caller_node_id,
                host_node_id,
                transport: self.transport,
            })
            .await;

        Ok(entries)
    }

    /// Create a directory
    #[allow(clippy::too_many_arguments)]
    pub async fn create_directory(
        &self,
        execution_id: ExecutionId,
        volume_id: VolumeId,
        path: &str,
        policy: &FsalAccessPolicy,
        caller_node_id: Option<NodeId>,
        host_node_id: Option<NodeId>,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<(), FsalError> {
        // 1. Authorize
        let volume = self
            .authorize_inner(Some(execution_id), workflow_execution_id, volume_id)
            .await?;

        // 2. Sanitize path — NFS paths are volume-local (root = "/")
        let canonical = self.path_sanitizer.canonicalize(path, Some("/"))?;
        let path_str = canonical.to_str().unwrap();

        // 3. Enforce write policy (directory creation is a write operation)
        if let Err(e) = self.enforce_write_policy(policy, path_str) {
            self.emit_policy_violation(
                PolicyViolationContext {
                    execution_id: if workflow_execution_id.is_some() {
                        None
                    } else {
                        Some(execution_id)
                    },
                    workflow_execution_id,
                    volume_id,
                    operation: "write",
                    caller_node_id,
                    host_node_id,
                },
                path_str,
                &e,
            )
            .await;
            return Err(e);
        }

        // 4. Build full remote path
        let full_path = self.routed_storage_path(&volume, path_str);

        // 5. Create directory via storage provider
        let mut gate = self.write_back_gate(&volume).await?;
        let queued = match gate.as_mut() {
            Some(gate) => {
                if let Some((parent, _)) = full_path.rsplit_once('/') {
                    if !parent.is_empty() {
                        self.learn_directory(gate, parent).await;
                    }
                }
                gate.try_create_directory(&full_path)
            }
            None => false,
        };
        if !queued {
            if let Some(gate) = gate.as_mut() {
                gate.barrier().await?;
            }
            self.storage_provider.create_directory(&full_path).await?;
            if let Some(gate) = gate.as_mut() {
                gate.created(&full_path, crate::domain::storage::FileType::Directory);
            }
        }
        drop(gate);

        // 6. Publish event
        self.event_publisher
            .publish_storage_event(StorageEvent::FileCreated {
                execution_id: if workflow_execution_id.is_some() {
                    None
                } else {
                    Some(execution_id)
                },
                workflow_execution_id,
                user_id: None,
                volume_id,
                path: path_str.to_string(),
                created_at: Utc::now(),
                caller_node_id,
                host_node_id,
                transport: self.transport,
            })
            .await;

        Ok(())
    }

    /// Delete a file
    #[allow(clippy::too_many_arguments)]
    pub async fn delete_file(
        &self,
        execution_id: ExecutionId,
        volume_id: VolumeId,
        path: &str,
        policy: &FsalAccessPolicy,
        caller_node_id: Option<NodeId>,
        host_node_id: Option<NodeId>,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<(), FsalError> {
        // 1. Authorize
        let volume = self
            .authorize_inner(Some(execution_id), workflow_execution_id, volume_id)
            .await?;

        // 2. Sanitize path — NFS paths are volume-local (root = "/")
        let canonical = self.path_sanitizer.canonicalize(path, Some("/"))?;
        let path_str = canonical.to_str().unwrap();

        // 3. Enforce write policy
        if let Err(e) = self.enforce_write_policy(policy, path_str) {
            self.emit_policy_violation(
                PolicyViolationContext {
                    execution_id: if workflow_execution_id.is_some() {
                        None
                    } else {
                        Some(execution_id)
                    },
                    workflow_execution_id,
                    volume_id,
                    operation: "delete",
                    caller_node_id,
                    host_node_id,
                },
                path_str,
                &e,
            )
            .await;
            return Err(e);
        }

        // 4. Build full remote path
        let full_path = self.routed_storage_path(&volume, path_str);

        // 5. Delete file via storage provider; the ledger keeps its size for
        // `record_removed`
        let usage_path = self.routed_usage_path(&volume);
        self.usage
            .size_before(&self.storage_provider, &usage_path, &full_path)
            .await;
        let mut gate = self.write_back_gate(&volume).await?;
        let queued = gate
            .as_mut()
            .and_then(|gate| gate.try_delete_file(&full_path));
        if queued.is_none() {
            if let Some(gate) = gate.as_mut() {
                gate.barrier().await?;
            }
            self.storage_provider.delete_file(&full_path).await?;
            if let Some(gate) = gate.as_mut() {
                gate.removed(&full_path);
            }
        }
        drop(gate);
        self.usage.record_removed(&usage_path, &full_path);

        // 6. Publish event
        self.event_publisher
            .publish_storage_event(StorageEvent::FileDeleted {
                execution_id: if workflow_execution_id.is_some() {
                    None
                } else {
                    Some(execution_id)
                },
                workflow_execution_id,
                user_id: None,
                volume_id,
                path: path_str.to_string(),
                deleted_at: Utc::now(),
                caller_node_id,
                host_node_id,
                transport: self.transport,
            })
            .await;

        Ok(())
    }

    /// Delete a directory with everything in it: the file tools' delete.
    #[allow(clippy::too_many_arguments)]
    pub async fn delete_directory(
        &self,
        execution_id: ExecutionId,
        volume_id: VolumeId,
        path: &str,
        policy: &FsalAccessPolicy,
        caller_node_id: Option<NodeId>,
        host_node_id: Option<NodeId>,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<(), FsalError> {
        self.remove_directory(
            execution_id,
            volume_id,
            path,
            policy,
            caller_node_id,
            host_node_id,
            workflow_execution_id,
            true,
        )
        .await
    }

    /// Delete a directory only when it is empty: a mount's `rmdir`. One that
    /// holds anything is refused by the storage itself
    /// ([`StorageError::NotEmpty`]), so what another container writes into it
    /// meanwhile is not deleted.
    #[allow(clippy::too_many_arguments)]
    pub async fn delete_empty_directory(
        &self,
        execution_id: ExecutionId,
        volume_id: VolumeId,
        path: &str,
        policy: &FsalAccessPolicy,
        caller_node_id: Option<NodeId>,
        host_node_id: Option<NodeId>,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<(), FsalError> {
        self.remove_directory(
            execution_id,
            volume_id,
            path,
            policy,
            caller_node_id,
            host_node_id,
            workflow_execution_id,
            false,
        )
        .await
    }

    /// Delete a directory, with what it holds only when `with_content`.
    #[allow(clippy::too_many_arguments)]
    async fn remove_directory(
        &self,
        execution_id: ExecutionId,
        volume_id: VolumeId,
        path: &str,
        policy: &FsalAccessPolicy,
        caller_node_id: Option<NodeId>,
        host_node_id: Option<NodeId>,
        workflow_execution_id: Option<uuid::Uuid>,
        with_content: bool,
    ) -> Result<(), FsalError> {
        // 1. Authorize
        let volume = self
            .authorize_inner(Some(execution_id), workflow_execution_id, volume_id)
            .await?;

        // 2. Sanitize path
        let canonical = self.path_sanitizer.canonicalize(path, Some("/"))?;
        let path_str = canonical.to_str().unwrap();

        // 3. Enforce write policy
        if let Err(e) = self.enforce_write_policy(policy, path_str) {
            self.emit_policy_violation(
                PolicyViolationContext {
                    execution_id: if workflow_execution_id.is_some() {
                        None
                    } else {
                        Some(execution_id)
                    },
                    workflow_execution_id,
                    volume_id,
                    operation: "delete",
                    caller_node_id,
                    host_node_id,
                },
                path_str,
                &e,
            )
            .await;
            return Err(e);
        }

        // 4. Build full remote path
        let full_path = self.routed_storage_path(&volume, path_str);

        // 5. Delete directory via storage provider
        let mut gate = self.write_back_gate(&volume).await?;
        let queued = gate
            .as_mut()
            .is_some_and(|gate| gate.try_delete_directory(&full_path));
        if !queued {
            if let Some(gate) = gate.as_mut() {
                gate.barrier().await?;
            }
            if with_content {
                self.delete_folder(&volume, &full_path).await?;
            } else {
                self.storage_provider
                    .delete_empty_directory(&full_path)
                    .await?;
            }
            if let Some(gate) = gate.as_mut() {
                gate.removed(&full_path);
            }
        }
        drop(gate);

        // 6. Publish event
        self.event_publisher
            .publish_storage_event(StorageEvent::FileDeleted {
                execution_id: if workflow_execution_id.is_some() {
                    None
                } else {
                    Some(execution_id)
                },
                workflow_execution_id,
                user_id: None,
                volume_id,
                path: path_str.to_string(),
                deleted_at: Utc::now(),
                caller_node_id,
                host_node_id,
                transport: self.transport,
            })
            .await;

        Ok(())
    }

    /// Rename a file or directory
    pub async fn rename(&self, req: RenameFsalRequest<'_>) -> Result<(), FsalError> {
        let RenameFsalRequest {
            execution_id,
            volume_id,
            from_path,
            to_path,
            policy,
            caller_node_id,
            host_node_id,
            workflow_execution_id,
        } = req;

        // 1. Authorize
        let volume = self
            .authorize_inner(Some(execution_id), workflow_execution_id, volume_id)
            .await?;

        // 2. Sanitize both paths
        let from_canonical = self.path_sanitizer.canonicalize(from_path, Some("/"))?;
        let to_canonical = self.path_sanitizer.canonicalize(to_path, Some("/"))?;
        let from_str = from_canonical.to_str().unwrap();
        let to_str = to_canonical.to_str().unwrap();

        // 3. Enforce write policy for both paths
        if let Err(e) = self.enforce_write_policy(policy, from_str) {
            self.emit_policy_violation(
                PolicyViolationContext {
                    execution_id: if workflow_execution_id.is_some() {
                        None
                    } else {
                        Some(execution_id)
                    },
                    workflow_execution_id,
                    volume_id,
                    operation: "write",
                    caller_node_id,
                    host_node_id,
                },
                from_str,
                &e,
            )
            .await;
            return Err(e);
        }
        if let Err(e) = self.enforce_write_policy(policy, to_str) {
            self.emit_policy_violation(
                PolicyViolationContext {
                    execution_id: if workflow_execution_id.is_some() {
                        None
                    } else {
                        Some(execution_id)
                    },
                    workflow_execution_id,
                    volume_id,
                    operation: "write",
                    caller_node_id,
                    host_node_id,
                },
                to_str,
                &e,
            )
            .await;
            return Err(e);
        }

        // 4. Build full remote paths
        let from_full = self.routed_storage_path(&volume, from_str);
        let to_full = self.routed_storage_path(&volume, to_str);

        // 5. Rename via storage provider, after what the write-back queue
        // holds
        let mut gate = self.write_back_gate(&volume).await?;
        if let Some(gate) = gate.as_mut() {
            gate.barrier().await?;
        }
        self.rename_counted(&volume, &from_full, &to_full).await?;
        if let Some(gate) = gate.as_mut() {
            gate.renamed(&from_full, &to_full);
        }
        drop(gate);

        // 6. Publish event (reuse FileCreated for rename target)
        self.event_publisher
            .publish_storage_event(StorageEvent::FileCreated {
                execution_id: if workflow_execution_id.is_some() {
                    None
                } else {
                    Some(execution_id)
                },
                workflow_execution_id,
                user_id: None,
                volume_id,
                path: to_str.to_string(),
                created_at: Utc::now(),
                caller_node_id,
                host_node_id,
                transport: self.transport,
            })
            .await;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression test: `uuid::Uuid`'s serde impl serializes as a 16-element u8 sequence;
    /// bincode adds an 8-byte length prefix per sequence. With `created_at` removed, the
    /// layout is: enum tag (4B) + UUID length+data (8+16=24B) + volume_id length+data (8+16=24B)
    /// + path_hash u64 (8B) = 60 bytes, well within the NFSv3 64-byte limit.
    #[test]
    fn test_aegis_file_handle_serializes_to_60_bytes() {
        let handle = AegisFileHandle::new(
            ExecutionId::new(),
            VolumeId::new(),
            "/workspace/test/file.txt",
        );

        let bytes = handle.to_bytes().unwrap();
        assert_eq!(
            bytes.len(),
            60,
            "AegisFileHandle must serialize to exactly 60 bytes; got {} bytes",
            bytes.len()
        );
    }

    #[test]
    fn test_aegis_file_handle_size() {
        let handle = AegisFileHandle::new(
            ExecutionId::new(),
            VolumeId::new(),
            "/workspace/test/file.txt",
        );

        let bytes = handle.to_bytes().unwrap();
        // Verify NFSv3 64-byte limit per ADR-036
        assert!(
            bytes.len() <= 64,
            "FileHandle size {} bytes exceeds NFSv3 64-byte limit",
            bytes.len()
        );
    }

    #[test]
    fn test_aegis_file_handle_roundtrip() {
        let original =
            AegisFileHandle::new(ExecutionId::new(), VolumeId::new(), "/workspace/test.txt");

        let bytes = original.to_bytes().unwrap();
        let decoded = AegisFileHandle::from_bytes(&bytes).unwrap();

        assert_eq!(original, decoded);
    }

    #[test]
    fn test_aegis_file_handle_workflow_size() {
        // Workflow execution handles must also fit within the NFSv3 64-byte limit
        let handle = AegisFileHandle::new_for_workflow(
            uuid::Uuid::new_v4(),
            VolumeId::new(),
            "/workspace/test/file.txt",
        );

        let bytes = handle.to_bytes().unwrap();
        assert!(
            bytes.len() <= 64,
            "Workflow FileHandle size {} bytes exceeds NFSv3 64-byte limit",
            bytes.len()
        );
    }

    #[test]
    fn test_aegis_file_handle_workflow_roundtrip() {
        let original = AegisFileHandle::new_for_workflow(
            uuid::Uuid::new_v4(),
            VolumeId::new(),
            "/workspace/test.txt",
        );

        let bytes = original.to_bytes().unwrap();
        let decoded = AegisFileHandle::from_bytes(&bytes).unwrap();

        assert_eq!(original, decoded);
    }

    // ── authorize_for_user tests ───────────────────────────────────────────

    use crate::domain::events::StorageEvent;
    use crate::domain::storage::{
        DirEntry as SDirEntry, FileAttributes, FileHandle, OpenMode, StorageError, StorageProvider,
    };
    use crate::infrastructure::repositories::InMemoryVolumeRepository;
    use std::sync::Arc;

    pub(super) struct NoopStorage;

    #[async_trait::async_trait]
    impl StorageProvider for NoopStorage {
        async fn create_directory(&self, _: &str) -> Result<(), StorageError> {
            Ok(())
        }
        async fn delete_directory(&self, _: &str) -> Result<(), StorageError> {
            Ok(())
        }
        async fn set_quota(&self, _: &str, _: u64) -> Result<(), StorageError> {
            Ok(())
        }
        async fn get_usage(&self, _: &str) -> Result<u64, StorageError> {
            Ok(0)
        }
        async fn health_check(&self) -> Result<(), StorageError> {
            Ok(())
        }
        async fn open_file(&self, _: &str, _: OpenMode) -> Result<FileHandle, StorageError> {
            Ok(FileHandle(vec![]))
        }
        async fn read_at(&self, _: &FileHandle, _: u64, _: usize) -> Result<Vec<u8>, StorageError> {
            Ok(vec![])
        }
        async fn write_at(
            &self,
            _: &FileHandle,
            _: u64,
            data: &[u8],
        ) -> Result<usize, StorageError> {
            Ok(data.len())
        }
        async fn close_file(&self, _: &FileHandle) -> Result<(), StorageError> {
            Ok(())
        }
        async fn stat(&self, path: &str) -> Result<FileAttributes, StorageError> {
            Err(StorageError::FileNotFound(path.to_string()))
        }
        async fn readdir(&self, _: &str) -> Result<Vec<SDirEntry>, StorageError> {
            Ok(vec![])
        }
        async fn create_file(&self, _: &str, _: u32) -> Result<FileHandle, StorageError> {
            Ok(FileHandle(vec![]))
        }
        async fn delete_file(&self, _: &str) -> Result<(), StorageError> {
            Ok(())
        }
        async fn rename(&self, _: &str, _: &str) -> Result<(), StorageError> {
            Ok(())
        }
    }

    struct NoopPublisher;

    #[async_trait::async_trait]
    impl EventPublisher for NoopPublisher {
        async fn publish_storage_event(&self, _: StorageEvent) {}
    }

    pub(super) fn make_available_persistent_volume(owner: &str) -> crate::domain::volume::Volume {
        use crate::domain::volume::{FilerEndpoint, StorageClass, VolumeBackend, VolumeOwnership};
        use chrono::Utc;
        crate::domain::volume::Volume {
            id: VolumeId::new(),
            name: "test-vol".to_string(),
            tenant_id: crate::domain::volume::TenantId::consumer(),
            storage_class: StorageClass::persistent(),
            backend: VolumeBackend::SeaweedFS {
                filer_endpoint: FilerEndpoint::new("http://localhost:8888").unwrap(),
                remote_path: "/aegis/volumes/test/v1".to_string(),
            },
            size_limit_bytes: 1_000_000,
            status: VolumeStatus::Available,
            ownership: VolumeOwnership::persistent(owner),
            created_at: Utc::now(),
            attached_at: None,
            detached_at: None,
            expires_at: None,
            host_node_id: None,
        }
    }

    async fn make_fsal_with_volume(vol: &crate::domain::volume::Volume) -> AegisFSAL {
        use parking_lot::RwLock;
        use std::collections::HashMap;

        let repo = Arc::new(InMemoryVolumeRepository::new());
        repo.save(vol).await.unwrap();

        AegisFSAL::new(
            Arc::new(NoopStorage),
            repo as Arc<dyn crate::domain::repository::VolumeRepository>,
            Arc::new(RwLock::new(HashMap::new())),
            Arc::new(NoopPublisher),
        )
    }

    #[tokio::test]
    async fn authorize_for_user_correct_owner_passes() {
        let vol = make_available_persistent_volume("alice");
        let tenant = vol.tenant_id.clone();
        let fsal = make_fsal_with_volume(&vol).await;
        let result = fsal.authorize_for_user(&tenant, "alice", &vol.id).await;
        assert!(result.is_ok(), "correct owner should pass: {:?}", result);
    }

    #[tokio::test]
    async fn authorize_for_user_wrong_owner_fails() {
        let vol = make_available_persistent_volume("alice");
        let tenant = vol.tenant_id.clone();
        let fsal = make_fsal_with_volume(&vol).await;
        let result = fsal.authorize_for_user(&tenant, "bob", &vol.id).await;
        assert!(
            matches!(result, Err(FsalError::UnauthorizedAccess { .. })),
            "wrong owner should fail: {:?}",
            result
        );
    }

    /// Regression for security audit 002 §4.19. Volume belongs to tenant-A;
    /// caller from tenant-B presents the same `user_id` (`sub` collision).
    /// Authorisation MUST be denied based on tenant mismatch — never granted
    /// on `(user_id, volume_id)` alone.
    #[tokio::test]
    async fn authorize_for_user_cross_tenant_sub_collision_rejected() {
        use crate::domain::tenant::TenantId;
        let vol = make_available_persistent_volume("alice");
        // Sanity: the helper assigns `TenantId::consumer()`; build a distinct
        // tenant for the attacker.
        let attacker_tenant = TenantId::system();
        assert_ne!(
            vol.tenant_id, attacker_tenant,
            "test setup requires distinct tenants"
        );
        let fsal = make_fsal_with_volume(&vol).await;
        // Attacker's `sub` is "alice" — same as the volume owner — but the
        // tenant differs. Pre-fix, this would have been admitted.
        let result = fsal
            .authorize_for_user(&attacker_tenant, "alice", &vol.id)
            .await;
        assert!(
            matches!(result, Err(FsalError::UnauthorizedAccess { .. })),
            "cross-tenant access with matching sub MUST be rejected: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn authorize_for_user_workflow_ownership_fails() {
        use crate::domain::volume::{FilerEndpoint, StorageClass, VolumeBackend, VolumeOwnership};
        use chrono::Utc;
        use parking_lot::RwLock;
        use std::collections::HashMap;
        use uuid::Uuid;

        let vol = crate::domain::volume::Volume {
            id: VolumeId::new(),
            name: "wf-vol".to_string(),
            tenant_id: crate::domain::volume::TenantId::consumer(),
            storage_class: StorageClass::persistent(),
            backend: VolumeBackend::SeaweedFS {
                filer_endpoint: FilerEndpoint::new("http://localhost:8888").unwrap(),
                remote_path: "/aegis/volumes/test/wfv".to_string(),
            },
            size_limit_bytes: 1_000_000,
            status: VolumeStatus::Available,
            ownership: VolumeOwnership::WorkflowExecution {
                workflow_execution_id: Uuid::new_v4(),
            },
            created_at: Utc::now(),
            attached_at: None,
            detached_at: None,
            expires_at: None,
            host_node_id: None,
        };

        let repo = Arc::new(InMemoryVolumeRepository::new());
        repo.save(&vol).await.unwrap();

        let fsal = AegisFSAL::new(
            Arc::new(NoopStorage),
            repo as Arc<dyn crate::domain::repository::VolumeRepository>,
            Arc::new(RwLock::new(HashMap::new())),
            Arc::new(NoopPublisher),
        );

        let tenant = vol.tenant_id.clone();
        let result = fsal.authorize_for_user(&tenant, "alice", &vol.id).await;
        assert!(
            matches!(result, Err(FsalError::UnauthorizedAccess { .. })),
            "workflow ownership should fail user auth: {:?}",
            result
        );
    }

    // ── VolumeOwnership::Persistent: every execution holding a registration ──

    /// A person's repository volume registered for the Forge's CODE child and
    /// then for its judge child is open to both while both registrations
    /// hold, and stays closed to an execution that holds none.
    #[tokio::test]
    async fn every_execution_holding_a_registration_of_a_persistent_volume_is_admitted() {
        use crate::application::nfs_gateway::{NfsVolumeRegistry, VolumeRegistration};

        let vol = make_available_persistent_volume("alice");
        let registry = NfsVolumeRegistry::new();
        let coder = ExecutionId::new();
        let judge = ExecutionId::new();
        for execution_id in [coder, judge] {
            registry.register(VolumeRegistration {
                volume_id: vol.id,
                execution_id,
                workflow_execution_id: None,
                run_repository: None,
                container_uid: 1000,
                container_gid: 1000,
                policy: FsalAccessPolicy::default(),
                mount_point: std::path::PathBuf::from("/workspace/aegis-examples"),
                remote_path: String::new(),
            });
        }
        let fsal = make_fsal_with_volume(&vol)
            .await
            .with_volume_context_lookup(Arc::new(registry));

        for (name, execution_id) in [("coder", coder), ("judge", judge)] {
            let result = fsal.authorize_inner(Some(execution_id), None, vol.id).await;
            assert!(
                result.is_ok(),
                "the {name}, holding a registration of the persistent volume, was refused: {result:?}"
            );
        }
        let result = fsal
            .authorize_inner(Some(ExecutionId::new()), None, vol.id)
            .await;
        assert!(
            matches!(result, Err(FsalError::UnauthorizedAccess { .. })),
            "an execution holding no registration of the persistent volume was admitted: {result:?}"
        );
    }

    // ── VolumeOwnership::WorkflowExecution authorize tests ────────────────

    /// Stub implementation of VolumeContextLookup in which one execution
    /// holds a registration of any volume.
    struct StubVolumeContextLookup {
        holder: ExecutionId,
    }

    impl VolumeContextLookup for StubVolumeContextLookup {
        fn holds_registration(&self, _volume_id: VolumeId, execution_id: ExecutionId) -> bool {
            execution_id == self.holder
        }
    }

    fn make_workflow_volume(wf_id: uuid::Uuid) -> crate::domain::volume::Volume {
        use crate::domain::volume::{FilerEndpoint, StorageClass, VolumeBackend, VolumeOwnership};
        use chrono::Utc;
        crate::domain::volume::Volume {
            id: VolumeId::new(),
            name: "wf-workspace".to_string(),
            tenant_id: crate::domain::volume::TenantId::consumer(),
            storage_class: StorageClass::persistent(),
            backend: VolumeBackend::SeaweedFS {
                filer_endpoint: FilerEndpoint::new("http://localhost:8888").unwrap(),
                remote_path: "/aegis/volumes/test/wf".to_string(),
            },
            size_limit_bytes: 1_000_000,
            status: VolumeStatus::Available,
            ownership: VolumeOwnership::WorkflowExecution {
                workflow_execution_id: wf_id,
            },
            created_at: Utc::now(),
            attached_at: None,
            detached_at: None,
            expires_at: None,
            host_node_id: None,
        }
    }

    /// Regression: FSAL must authorize an execution accessing a volume with
    /// WorkflowExecution ownership while it holds a registration of it.
    #[tokio::test]
    async fn test_fsal_authorizes_workflow_execution_ownership() {
        use parking_lot::RwLock;
        use std::collections::HashMap;

        let wf_id = uuid::Uuid::new_v4();
        let vol = make_workflow_volume(wf_id);
        let vol_id = vol.id;

        let repo = Arc::new(InMemoryVolumeRepository::new());
        repo.save(&vol).await.unwrap();

        let exec_id = ExecutionId::new();
        let lookup = Arc::new(StubVolumeContextLookup { holder: exec_id });
        let fsal = AegisFSAL::new(
            Arc::new(NoopStorage),
            repo as Arc<dyn crate::domain::repository::VolumeRepository>,
            Arc::new(RwLock::new(HashMap::new())),
            Arc::new(NoopPublisher),
        )
        .with_volume_context_lookup(lookup);

        let result = fsal.authorize_inner(Some(exec_id), None, vol_id).await;
        assert!(
            result.is_ok(),
            "execution should be authorized for WorkflowExecution volume \
             while it holds a registration: {:?}",
            result
        );
    }

    /// Regression: FSAL must deny an execution accessing a volume with
    /// WorkflowExecution ownership when only another execution holds a
    /// registration of it.
    #[tokio::test]
    async fn test_fsal_denies_an_execution_not_registered_for_the_runs_volume() {
        use parking_lot::RwLock;
        use std::collections::HashMap;

        let wf_id = uuid::Uuid::new_v4();
        let vol = make_workflow_volume(wf_id);
        let vol_id = vol.id;

        let repo = Arc::new(InMemoryVolumeRepository::new());
        repo.save(&vol).await.unwrap();

        let lookup = Arc::new(StubVolumeContextLookup {
            holder: ExecutionId::new(),
        });
        let fsal = AegisFSAL::new(
            Arc::new(NoopStorage),
            repo as Arc<dyn crate::domain::repository::VolumeRepository>,
            Arc::new(RwLock::new(HashMap::new())),
            Arc::new(NoopPublisher),
        )
        .with_volume_context_lookup(lookup);

        let exec_id = ExecutionId::new();
        let result = fsal.authorize_inner(Some(exec_id), None, vol_id).await;
        assert!(
            matches!(result, Err(FsalError::UnauthorizedAccess { .. })),
            "an execution without a registration should be denied: {:?}",
            result
        );
    }

    /// Regression: FSAL must deny when no volume context lookup is configured
    /// and the volume has WorkflowExecution ownership (the old behavior was
    /// `_ => false` which denied all workflow volumes).
    #[tokio::test]
    async fn test_fsal_denies_workflow_execution_without_lookup() {
        use parking_lot::RwLock;
        use std::collections::HashMap;

        let wf_id = uuid::Uuid::new_v4();
        let vol = make_workflow_volume(wf_id);
        let vol_id = vol.id;

        let repo = Arc::new(InMemoryVolumeRepository::new());
        repo.save(&vol).await.unwrap();

        // No volume context lookup configured
        let fsal = AegisFSAL::new(
            Arc::new(NoopStorage),
            repo as Arc<dyn crate::domain::repository::VolumeRepository>,
            Arc::new(RwLock::new(HashMap::new())),
            Arc::new(NoopPublisher),
        );

        let exec_id = ExecutionId::new();
        let result = fsal.authorize_inner(Some(exec_id), None, vol_id).await;
        assert!(
            matches!(result, Err(FsalError::UnauthorizedAccess { .. })),
            "should deny without volume context lookup: {:?}",
            result
        );
    }

    /// Regression: getattr with workflow_execution_id set should authorize
    /// against a WorkflowExecution-owned volume: it passes the workflow
    /// execution on to authorize_inner, never None.
    /// This was the root cause of the FUSE daemon failing to access
    /// workflow-owned volumes through the FsalService gRPC RPCs.
    #[tokio::test]
    async fn test_getattr_with_workflow_execution_id_authorizes_workflow_volume() {
        use parking_lot::RwLock;
        use std::collections::HashMap;

        let wf_id = uuid::Uuid::new_v4();
        let vol = make_workflow_volume(wf_id);
        let vol_id = vol.id;

        let repo = Arc::new(InMemoryVolumeRepository::new());
        repo.save(&vol).await.unwrap();

        // No VolumeContextLookup needed — the workflow_execution_id is passed
        // directly through the getattr call, so authorize_inner gets it
        // without needing the NFS registry fallback.
        let fsal = AegisFSAL::new(
            Arc::new(NoopStorage),
            repo as Arc<dyn crate::domain::repository::VolumeRepository>,
            Arc::new(RwLock::new(HashMap::new())),
            Arc::new(NoopPublisher),
        );

        // Without workflow_execution_id, this should fail (agent path).
        let exec_id = ExecutionId::new();
        let result = fsal.getattr(exec_id, vol_id, "/", 1000, 1000, None).await;
        assert!(
            matches!(result, Err(FsalError::UnauthorizedAccess { .. })),
            "getattr without workflow_execution_id should deny: {:?}",
            result
        );

        // With the correct workflow_execution_id, this should succeed.
        let result = fsal
            .getattr(exec_id, vol_id, "/", 1000, 1000, Some(wf_id))
            .await;
        // NoopStorage returns FileNotFound for stat, but we get past authorization.
        // The error proves authorize_inner succeeded — it's a Storage error, not Unauthorized.
        assert!(
            matches!(result, Err(FsalError::Storage(_))),
            "getattr with correct workflow_execution_id should pass authorization \
             (Storage error expected from NoopStorage stat): {:?}",
            result
        );
    }

    // ── The registered remote path ────────────────────────────────────────

    /// Storage holding files by their full storage path.
    struct FilesAt(HashMap<String, Vec<u8>>);

    #[async_trait::async_trait]
    impl StorageProvider for FilesAt {
        async fn create_directory(&self, _: &str) -> Result<(), StorageError> {
            Ok(())
        }
        async fn delete_directory(&self, _: &str) -> Result<(), StorageError> {
            Ok(())
        }
        async fn set_quota(&self, _: &str, _: u64) -> Result<(), StorageError> {
            Ok(())
        }
        async fn get_usage(&self, _: &str) -> Result<u64, StorageError> {
            Ok(0)
        }
        async fn health_check(&self) -> Result<(), StorageError> {
            Ok(())
        }
        async fn open_file(&self, path: &str, _: OpenMode) -> Result<FileHandle, StorageError> {
            if self.0.contains_key(path) {
                Ok(FileHandle(path.as_bytes().to_vec()))
            } else {
                Err(StorageError::FileNotFound(path.to_string()))
            }
        }
        async fn read_at(
            &self,
            handle: &FileHandle,
            offset: u64,
            length: usize,
        ) -> Result<Vec<u8>, StorageError> {
            let path = String::from_utf8_lossy(&handle.0).to_string();
            let data = self.0.get(&path).ok_or(StorageError::FileNotFound(path))?;
            let start = (offset as usize).min(data.len());
            let end = start.saturating_add(length).min(data.len());
            Ok(data[start..end].to_vec())
        }
        async fn write_at(
            &self,
            _: &FileHandle,
            _: u64,
            data: &[u8],
        ) -> Result<usize, StorageError> {
            Ok(data.len())
        }
        async fn close_file(&self, _: &FileHandle) -> Result<(), StorageError> {
            Ok(())
        }
        async fn stat(&self, path: &str) -> Result<FileAttributes, StorageError> {
            Err(StorageError::FileNotFound(path.to_string()))
        }
        async fn readdir(&self, _: &str) -> Result<Vec<SDirEntry>, StorageError> {
            Ok(vec![])
        }
        async fn create_file(&self, _: &str, _: u32) -> Result<FileHandle, StorageError> {
            Ok(FileHandle(vec![]))
        }
        async fn delete_file(&self, _: &str) -> Result<(), StorageError> {
            Ok(())
        }
        async fn rename(&self, _: &str, _: &str) -> Result<(), StorageError> {
            Ok(())
        }
    }

    /// The registry's answer for one volume: the execution it is open to and
    /// the storage path its mounts show.
    struct Registered {
        execution_id: ExecutionId,
        remote_path: Option<String>,
    }

    impl VolumeContextLookup for Registered {
        fn holds_registration(&self, _volume_id: VolumeId, execution_id: ExecutionId) -> bool {
            execution_id == self.execution_id
        }

        fn lookup_remote_path(&self, _volume_id: VolumeId) -> Option<String> {
            self.remote_path.clone()
        }
    }

    /// Read `/README.md` through the FSAL from a person's volume rooted at
    /// `/aegis/volumes/test/v1`, holding `files`, registered with
    /// `registered_remote_path`.
    async fn read_readme(
        files: &[(&str, &str)],
        registered_remote_path: Option<&str>,
    ) -> Result<Vec<u8>, FsalError> {
        use parking_lot::RwLock;

        let vol = make_available_persistent_volume("alice");
        let repo = Arc::new(InMemoryVolumeRepository::new());
        repo.save(&vol).await.unwrap();
        let execution_id = ExecutionId::new();
        let fsal = AegisFSAL::new(
            Arc::new(FilesAt(
                files
                    .iter()
                    .map(|(path, text)| (path.to_string(), text.as_bytes().to_vec()))
                    .collect(),
            )),
            repo as Arc<dyn crate::domain::repository::VolumeRepository>,
            Arc::new(RwLock::new(HashMap::new())),
            Arc::new(NoopPublisher),
        )
        .with_volume_context_lookup(Arc::new(Registered {
            execution_id,
            remote_path: registered_remote_path.map(str::to_string),
        }));
        let policy = FsalAccessPolicy {
            read: vec!["/*".to_string()],
            write: Vec::new(),
        };
        fsal.read(
            &AegisFileHandle::new(execution_id, vol.id, "/README.md"),
            "/README.md",
            &policy,
            0,
            1024,
        )
        .await
    }

    /// The Forge run `7a237b3a` (2026-10-13): its repository volume was
    /// registered with `<root>/repo`, the clone's directory, and the test
    /// step's `test -s README.md` ran one directory above it. A mount of a
    /// volume registered with a path below its root shows that path's
    /// contents at its root.
    #[tokio::test]
    async fn a_volume_registered_with_a_path_below_its_root_resolves_under_that_path() {
        let read = read_readme(
            &[("/aegis/volumes/test/v1/repo/README.md", "the tree's readme")],
            Some("/aegis/volumes/test/v1/repo"),
        )
        .await;
        assert_eq!(
            read.map(|bytes| String::from_utf8_lossy(&bytes).to_string())
                .map_err(|e| e.to_string()),
            Ok("the tree's readme".to_string()),
            "/README.md of a volume registered with <root>/repo was not read from <root>/repo/README.md"
        );
    }

    /// A volume with no path registered, or registered with its own root,
    /// resolves from its own root, as before.
    #[tokio::test]
    async fn a_volume_with_no_registered_path_resolves_from_its_own_root() {
        for registered in [
            None,
            Some("/aegis/volumes/test/v1"),
            Some("/aegis/volumes/test/v1/"),
        ] {
            let read = read_readme(
                &[("/aegis/volumes/test/v1/README.md", "the root's readme")],
                registered,
            )
            .await;
            assert_eq!(
                read.map(|bytes| String::from_utf8_lossy(&bytes).to_string())
                    .map_err(|e| e.to_string()),
                Ok("the root's readme".to_string()),
                "registered path {registered:?}"
            );
        }
    }

    /// A registered path outside the volume's own root is never used: the
    /// volume resolves from its own root.
    #[tokio::test]
    async fn a_registered_path_outside_the_volumes_root_is_not_used() {
        for outside in ["/aegis/volumes/test/other", "/aegis/volumes/test/v10", "/"] {
            let read = read_readme(
                &[
                    ("/aegis/volumes/test/v1/README.md", "the root's readme"),
                    (
                        "/aegis/volumes/test/other/README.md",
                        "another volume's readme",
                    ),
                    (
                        "/aegis/volumes/test/v10/README.md",
                        "another volume's readme",
                    ),
                    ("/README.md", "another volume's readme"),
                ],
                Some(outside),
            )
            .await;
            assert_eq!(
                read.map(|bytes| String::from_utf8_lossy(&bytes).to_string())
                    .map_err(|e| e.to_string()),
                Ok("the root's readme".to_string()),
                "registered path {outside}"
            );
        }
    }

    // ── The volume's running usage count (`storage-faults` (d)) ─────────────

    /// Storage holding real bytes by full storage path, counting the full
    /// usage readings asked of it.
    #[derive(Default)]
    struct CountedFiles {
        files: parking_lot::Mutex<HashMap<String, Vec<u8>>>,
        /// The mode each file was created with, as storage was asked to
        /// keep it.
        modes: parking_lot::Mutex<HashMap<String, u32>>,
        usage_readings: std::sync::atomic::AtomicUsize,
        /// How long a full usage reading takes, so a change can race it.
        reading_millis: std::sync::atomic::AtomicU64,
        /// A usage reading under this path does not end while a test runs.
        stuck_under: parking_lot::Mutex<Option<String>>,
        /// Every usage reading fails.
        unreadable: std::sync::atomic::AtomicBool,
        /// Folders that hold nothing; one with a file in it needs no entry.
        folders: parking_lot::Mutex<std::collections::HashSet<String>>,
        /// The next usage reading passes over what is under this path, as one
        /// does that was past the place a folder moved to.
        unseen_once: parking_lot::Mutex<Option<String>>,
        /// Usage readings answer what was held when they began.
        reads_at_start: std::sync::atomic::AtomicBool,
        /// Usage readings panic.
        panics: std::sync::atomic::AtomicBool,
        /// What every listing is refused with, and how many were asked for.
        listing_refused: parking_lot::Mutex<Option<fn() -> StorageError>>,
        listings: std::sync::atomic::AtomicUsize,
        /// A file that is not there is answered as `NotFound`, as OpenDAL
        /// does, and not as `FileNotFound`.
        missing_as_not_found: std::sync::atomic::AtomicBool,
    }

    impl CountedFiles {
        fn readings(&self) -> usize {
            self.usage_readings
                .load(std::sync::atomic::Ordering::SeqCst)
        }
        fn held_under(&self, root: &str) -> u64 {
            self.files
                .lock()
                .iter()
                .filter(|(p, _)| p.starts_with(&format!("{root}/")))
                .map(|(_, b)| b.len() as u64)
                .sum()
        }
    }

    #[async_trait::async_trait]
    impl StorageProvider for CountedFiles {
        async fn create_directory(&self, _: &str) -> Result<(), StorageError> {
            Ok(())
        }
        async fn delete_directory(&self, path: &str) -> Result<(), StorageError> {
            self.files
                .lock()
                .retain(|p, _| !p.starts_with(&format!("{path}/")));
            self.folders.lock().remove(path);
            Ok(())
        }
        async fn set_quota(&self, _: &str, _: u64) -> Result<(), StorageError> {
            Ok(())
        }
        async fn get_usage(&self, root: &str) -> Result<u64, StorageError> {
            self.usage_readings
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.panics.load(std::sync::atomic::Ordering::SeqCst) {
                panic!("a usage reading broke off");
            }
            let at_start = self.held_under(root);
            let millis = self
                .reading_millis
                .load(std::sync::atomic::Ordering::SeqCst);
            if millis > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(millis)).await;
            }
            if self
                .reads_at_start
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Ok(at_start);
            }
            if let Some(unseen) = self.unseen_once.lock().take() {
                return Ok(self.held_under(root) - self.held_under(&unseen));
            }
            let stuck = self.stuck_under.lock().clone();
            if stuck.is_some_and(|under| root.starts_with(&under)) {
                std::future::pending::<()>().await;
            }
            if self.unreadable.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(StorageError::UsageUnreadable("too many entries".into()));
            }
            Ok(self.held_under(root))
        }
        async fn health_check(&self) -> Result<(), StorageError> {
            Ok(())
        }
        async fn open_file(&self, path: &str, _: OpenMode) -> Result<FileHandle, StorageError> {
            Ok(FileHandle(path.as_bytes().to_vec()))
        }
        async fn read_at(&self, _: &FileHandle, _: u64, _: usize) -> Result<Vec<u8>, StorageError> {
            Ok(vec![])
        }
        async fn write_at(
            &self,
            handle: &FileHandle,
            offset: u64,
            data: &[u8],
        ) -> Result<usize, StorageError> {
            let path = String::from_utf8_lossy(&handle.0).to_string();
            let mut files = self.files.lock();
            let file = files.entry(path).or_default();
            let end = offset as usize + data.len();
            if file.len() < end {
                file.resize(end, 0);
            }
            file[offset as usize..end].copy_from_slice(data);
            Ok(data.len())
        }
        async fn close_file(&self, _: &FileHandle) -> Result<(), StorageError> {
            Ok(())
        }
        async fn stat(&self, path: &str) -> Result<FileAttributes, StorageError> {
            use crate::domain::storage::FileType;
            let under = format!("{path}/");
            let is_folder = self.folders.lock().contains(path)
                || self.files.lock().keys().any(|p| p.starts_with(&under));
            let (file_type, size) = match self.files.lock().get(path) {
                Some(bytes) => (FileType::File, bytes.len() as u64),
                None if is_folder => (FileType::Directory, 4096),
                None if self
                    .missing_as_not_found
                    .load(std::sync::atomic::Ordering::SeqCst) =>
                {
                    return Err(StorageError::NotFound(path.to_string()));
                }
                None => return Err(StorageError::FileNotFound(path.to_string())),
            };
            Ok(FileAttributes {
                file_type,
                size,
                mtime: 0,
                atime: 0,
                ctime: 0,
                mode: self.modes.lock().get(path).copied().unwrap_or(0o644),
                uid: 0,
                gid: 0,
                nlink: 1,
            })
        }
        async fn readdir(&self, path: &str) -> Result<Vec<SDirEntry>, StorageError> {
            self.listings
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(refusal) = *self.listing_refused.lock() {
                return Err(refusal());
            }
            let under = format!("{path}/");
            let files = self.files.lock();
            let names = files.keys().filter_map(|p| p.strip_prefix(&under));
            Ok(names
                .map(|name| SDirEntry {
                    name: name.to_string(),
                    file_type: crate::domain::storage::FileType::File,
                })
                .collect())
        }
        async fn create_file(&self, path: &str, mode: u32) -> Result<FileHandle, StorageError> {
            self.files.lock().insert(path.to_string(), Vec::new());
            self.modes.lock().insert(path.to_string(), mode);
            Ok(FileHandle(path.as_bytes().to_vec()))
        }
        async fn delete_file(&self, path: &str) -> Result<(), StorageError> {
            self.files
                .lock()
                .remove(path)
                .map(|_| ())
                .ok_or_else(|| StorageError::FileNotFound(path.to_string()))
        }
        async fn rename(&self, from: &str, to: &str) -> Result<(), StorageError> {
            let mut files = self.files.lock();
            if let Some(moved) = files.remove(from) {
                files.insert(to.to_string(), moved);
                return Ok(());
            }
            let under = format!("{from}/");
            let inside: Vec<String> = files.keys().cloned().collect();
            let inside: Vec<String> = inside
                .into_iter()
                .filter(|p| p.starts_with(&under))
                .collect();
            if inside.is_empty() && !self.folders.lock().remove(from) {
                return Err(StorageError::FileNotFound(from.to_string()));
            }
            for path in inside {
                let bytes = files.remove(&path).unwrap();
                files.insert(format!("{to}/{}", &path[under.len()..]), bytes);
            }
            Ok(())
        }
        async fn truncate(&self, path: &str, size: u64) -> Result<(), StorageError> {
            self.files
                .lock()
                .get_mut(path)
                .ok_or_else(|| StorageError::FileNotFound(path.to_string()))?
                .resize(size as usize, 0);
            Ok(())
        }
        async fn set_mode(&self, path: &str, mode: u32) -> Result<(), StorageError> {
            if !self.files.lock().contains_key(path) {
                return Err(StorageError::FileNotFound(path.to_string()));
            }
            self.modes.lock().insert(path.to_string(), mode);
            Ok(())
        }
    }

    const VOLUME_ROOT: &str = "/aegis/volumes/test/v1";

    struct Counted {
        fsal: AegisFSAL,
        storage: Arc<CountedFiles>,
        execution_id: ExecutionId,
        volume: crate::domain::volume::Volume,
        policy: FsalAccessPolicy,
    }

    impl Counted {
        async fn new(size_limit_bytes: u64, ledger: VolumeUsageLedger) -> Self {
            use parking_lot::RwLock;
            let mut volume = make_available_persistent_volume("alice");
            volume.size_limit_bytes = size_limit_bytes;
            let repo = Arc::new(InMemoryVolumeRepository::new());
            repo.save(&volume).await.unwrap();
            let execution_id = ExecutionId::new();
            let storage = Arc::new(CountedFiles::default());
            let fsal = AegisFSAL::new(
                storage.clone(),
                repo as Arc<dyn crate::domain::repository::VolumeRepository>,
                Arc::new(RwLock::new(HashMap::new())),
                Arc::new(NoopPublisher),
            )
            .with_volume_context_lookup(Arc::new(Registered {
                execution_id,
                remote_path: None,
            }))
            .with_usage_ledger(Arc::new(ledger));
            Self {
                fsal,
                storage,
                execution_id,
                volume,
                policy: FsalAccessPolicy {
                    read: vec!["/**".to_string()],
                    write: vec!["/**".to_string()],
                },
            }
        }

        async fn write(&self, path: &str, offset: u64, data: &[u8]) -> Result<usize, FsalError> {
            self.fsal
                .write(
                    &AegisFileHandle::new(self.execution_id, self.volume.id, path),
                    path,
                    &self.policy,
                    offset,
                    data,
                )
                .await
        }

        async fn create(&self, path: &str) {
            self.create_with_mode(path, 0o644).await;
        }

        async fn create_with_mode(&self, path: &str, mode: u32) {
            self.fsal
                .create_file(CreateFsalFileRequest {
                    execution_id: self.execution_id,
                    volume_id: self.volume.id,
                    path,
                    mode,
                    policy: &self.policy,
                    emit_event: false,
                    caller_node_id: None,
                    host_node_id: None,
                    workflow_execution_id: None,
                })
                .await
                .expect("create");
        }

        async fn set_mode(&self, path: &str, mode: u32) -> Result<(), FsalError> {
            self.fsal
                .set_mode(
                    &AegisFileHandle::new(self.execution_id, self.volume.id, path),
                    path,
                    &self.policy,
                    mode,
                )
                .await
        }

        async fn rename(&self, from: &str, to: &str) {
            self.fsal
                .rename(RenameFsalRequest {
                    execution_id: self.execution_id,
                    volume_id: self.volume.id,
                    from_path: from,
                    to_path: to,
                    policy: &self.policy,
                    caller_node_id: None,
                    host_node_id: None,
                    workflow_execution_id: None,
                })
                .await
                .expect("rename");
        }

        async fn counted(&self) -> u64 {
            self.fsal
                .usage
                .usage(
                    &self.fsal.storage_provider,
                    &self.volume.tenant_id,
                    VOLUME_ROOT,
                )
                .await
                .unwrap()
        }

        /// The first count of another volume, `root`, for `customer`.
        async fn count_of(&self, customer: &str, root: &str) -> Result<u64, StorageError> {
            let customer = crate::domain::volume::TenantId::new(customer).unwrap();
            let ledger = &self.fsal.usage;
            ledger
                .usage(&self.fsal.storage_provider, &customer, root)
                .await
        }

        async fn remove_folder(&self, path: &str) {
            self.fsal
                .delete_directory(
                    self.execution_id,
                    self.volume.id,
                    path,
                    &self.policy,
                    None,
                    None,
                    None,
                )
                .await
                .expect("remove a folder");
        }

        /// Wait until the count is `bytes`; it is never below what the
        /// volume holds.
        async fn comes_to(&self, bytes: u64) {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let count = self.counted().await;
                let held = self.storage.held_under(VOLUME_ROOT);
                assert!(count >= held, "{count} counted, {held} held");
                if count == bytes {
                    return;
                }
                let now = tokio::time::Instant::now();
                assert!(now < deadline, "{count} counted, not {bytes}");
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }
    }

    /// A clone of n files read the whole volume's usage n times over: every
    /// write chunk listed the volume. The count is read once, and kept.
    #[tokio::test]
    async fn many_writes_read_the_volumes_usage_once() {
        let counted = Counted::new(10_000_000, VolumeUsageLedger::default()).await;
        for i in 0..50u64 {
            let path = format!("/objects/{i}");
            counted.create(&path).await;
            for chunk in 0..4u64 {
                counted
                    .write(&path, chunk * 100, &[7u8; 100])
                    .await
                    .unwrap();
            }
        }

        assert_eq!(
            counted.storage.readings(),
            1,
            "the volume's usage was read more than once"
        );
    }

    /// ITEM-733: a storage that answers a new file's `stat` with `NotFound`
    /// does not lose the volume's count, which each new file would otherwise
    /// have read again in full.
    #[tokio::test]
    async fn new_files_keep_the_count_whichever_way_a_missing_file_is_answered() {
        let counted = Counted::new(10_000_000, VolumeUsageLedger::default()).await;
        counted
            .storage
            .missing_as_not_found
            .store(true, std::sync::atomic::Ordering::SeqCst);
        for i in 0..5u64 {
            let path = format!("/objects/{i}");
            counted.create(&path).await;
            counted.write(&path, 0, &[7u8; 100]).await.unwrap();
        }

        assert_eq!(counted.counted().await, 500);
        assert_eq!(counted.storage.readings(), 1);
    }

    /// aegis-architecture ITEM-10 (e): a container step's policy is its
    /// declared volumes (DEC-50 CLAUSE-563, CLAUSE-1028), with no literal
    /// `/*` (Jeshua's answer to Q-34, 2026-12-22). The step reaches the
    /// whole of a volume it declares, nothing outside that volume, and no
    /// volume it did not declare; a volume it declares `read_only` refuses
    /// every write.
    #[tokio::test]
    async fn a_container_step_reaches_only_its_declared_volumes_and_read_only_refuses_writes() {
        use crate::application::nfs_gateway::{NfsVolumeRegistry, VolumeRegistration};
        use parking_lot::RwLock;

        assert_eq!(
            FsalAccessPolicy::for_step_volume(false),
            FsalAccessPolicy {
                read: vec!["/**".to_string()],
                write: vec!["/**".to_string()],
            }
        );
        assert_eq!(
            FsalAccessPolicy::for_step_volume(true),
            FsalAccessPolicy {
                read: vec!["/**".to_string()],
                write: Vec::new(),
            }
        );

        let declared = make_available_persistent_volume("alice");
        let undeclared = make_available_persistent_volume("alice");
        let repo = Arc::new(InMemoryVolumeRepository::new());
        repo.save(&declared).await.unwrap();
        repo.save(&undeclared).await.unwrap();
        let step = ExecutionId::new();
        let registry = NfsVolumeRegistry::new();
        registry.register(VolumeRegistration {
            volume_id: declared.id,
            execution_id: step,
            workflow_execution_id: None,
            run_repository: None,
            container_uid: 1000,
            container_gid: 1000,
            policy: FsalAccessPolicy::for_step_volume(false),
            mount_point: std::path::PathBuf::from("/workspace"),
            remote_path: String::new(),
        });
        let fsal = AegisFSAL::new(
            Arc::new(CountedFiles::default()),
            repo as Arc<dyn crate::domain::repository::VolumeRepository>,
            Arc::new(RwLock::new(HashMap::new())),
            Arc::new(NoopPublisher),
        )
        .with_volume_context_lookup(Arc::new(registry))
        .with_usage_ledger(Arc::new(VolumeUsageLedger::default()));

        let writable = FsalAccessPolicy::for_step_volume(false);
        let read_only = FsalAccessPolicy::for_step_volume(true);
        let create = |volume_id: VolumeId, path: &'static str| CreateFsalFileRequest {
            execution_id: step,
            volume_id,
            path,
            mode: 0o644,
            policy: &writable,
            emit_event: false,
            caller_node_id: None,
            host_node_id: None,
            workflow_execution_id: None,
        };

        // The whole declared volume, at any depth, is the step's.
        fsal.create_file(create(declared.id, "/out/deep/result.txt"))
            .await
            .expect("a writable declared volume refused a create");
        let handle = AegisFileHandle::new(step, declared.id, "/out/deep/result.txt");
        fsal.write(&handle, "/out/deep/result.txt", &writable, 0, b"ok")
            .await
            .expect("a writable declared volume refused a write");

        // Declared `read_only`: every write is refused by the policy.
        let refused = fsal
            .write(&handle, "/out/deep/result.txt", &read_only, 0, b"no")
            .await;
        assert!(
            matches!(refused, Err(FsalError::PolicyViolation(_))),
            "a read_only declared volume took a write: {refused:?}"
        );

        // Nothing outside the declared volume: a traversal is refused.
        let escape = AegisFileHandle::new(step, declared.id, "/../../etc/passwd");
        let refused = fsal
            .write(&escape, "/../../etc/passwd", &writable, 0, b"no")
            .await;
        assert!(refused.is_err(), "a traversal out of the volume was taken");

        // A volume the step did not declare is not registered to it.
        let refused = fsal.create_file(create(undeclared.id, "/x")).await;
        assert!(
            matches!(refused, Err(FsalError::UnauthorizedAccess { .. })),
            "a volume the step did not declare was open to it: {refused:?}"
        );
    }

    /// A policy pattern `/a/*` admits only a direct child of `/a`: `*` is
    /// one path segment and never crosses `/`, and `/a/**` is the recursive
    /// form (the matcher's own contract in `enforce_read_policy` and
    /// `enforce_write_policy`; ADR-036 §4 allowlist; manifest spec §4.3
    /// globs; deny-by-default). Before this, the single-level branch checked
    /// only the `/` after the prefix, so `/data/*` admitted every depth.
    #[tokio::test]
    async fn a_single_star_pattern_admits_one_segment_and_double_star_every_depth() {
        use crate::application::nfs_gateway::{NfsVolumeRegistry, VolumeRegistration};
        use parking_lot::RwLock;

        fn refused_by_policy<T>(result: &Result<T, FsalError>) -> bool {
            matches!(result, Err(FsalError::PolicyViolation(_)))
        }

        let volume = make_available_persistent_volume("alice");
        let repo = Arc::new(InMemoryVolumeRepository::new());
        repo.save(&volume).await.unwrap();
        let execution = ExecutionId::new();
        let single = FsalAccessPolicy {
            read: vec!["/data/*".to_string()],
            write: vec!["/data/*".to_string()],
        };
        let recursive = FsalAccessPolicy {
            read: vec!["/data/**".to_string()],
            write: vec!["/data/**".to_string()],
        };
        let registry = NfsVolumeRegistry::new();
        registry.register(VolumeRegistration {
            volume_id: volume.id,
            execution_id: execution,
            workflow_execution_id: None,
            run_repository: None,
            container_uid: 1000,
            container_gid: 1000,
            policy: single.clone(),
            mount_point: std::path::PathBuf::from("/workspace"),
            remote_path: String::new(),
        });
        let fsal = AegisFSAL::new(
            Arc::new(CountedFiles::default()),
            repo as Arc<dyn crate::domain::repository::VolumeRepository>,
            Arc::new(RwLock::new(HashMap::new())),
            Arc::new(NoopPublisher),
        )
        .with_volume_context_lookup(Arc::new(registry))
        .with_usage_ledger(Arc::new(VolumeUsageLedger::default()));

        // A direct child of /data: admitted by `/data/*`.
        let top = AegisFileHandle::new(execution, volume.id, "/data/top.txt");
        let read = fsal.read(&top, "/data/top.txt", &single, 0, 16).await;
        assert!(
            !refused_by_policy(&read),
            "/data/* refused /data/top.txt: {read:?}"
        );
        let write = fsal.write(&top, "/data/top.txt", &single, 0, b"ok").await;
        assert!(
            !refused_by_policy(&write),
            "/data/* refused a write to /data/top.txt: {write:?}"
        );

        // Two segments below /data: refused by `/data/*`.
        let deep = AegisFileHandle::new(execution, volume.id, "/data/sub/deep.txt");
        let read = fsal.read(&deep, "/data/sub/deep.txt", &single, 0, 16).await;
        assert!(
            refused_by_policy(&read),
            "/data/* admitted a read of /data/sub/deep.txt: {read:?}"
        );
        let write = fsal
            .write(&deep, "/data/sub/deep.txt", &single, 0, b"no")
            .await;
        assert!(
            refused_by_policy(&write),
            "/data/* admitted a write to /data/sub/deep.txt: {write:?}"
        );

        // `/data/**` admits every depth.
        let read = fsal
            .read(&deep, "/data/sub/deep.txt", &recursive, 0, 16)
            .await;
        assert!(
            !refused_by_policy(&read),
            "/data/** refused /data/sub/deep.txt: {read:?}"
        );
        let write = fsal
            .write(&deep, "/data/sub/deep.txt", &recursive, 0, b"ok")
            .await;
        assert!(
            !refused_by_policy(&write),
            "/data/** refused a write to /data/sub/deep.txt: {write:?}"
        );
    }

    /// ITEM-1418: a file AegisFSAL creates is stored with the mode it is
    /// created with, held to git's two, and `getattr` answers that mode
    /// (ADR-036 Update `file-modes-2026-12-22`, M4).
    #[tokio::test]
    async fn a_file_is_created_with_its_mode_and_getattr_answers_it() {
        let counted = Counted::new(10_000_000, VolumeUsageLedger::default()).await;
        for (path, asked, kept) in [("/run.sh", 0o100755, 0o755), ("/README", 0o664, 0o644)] {
            counted.create_with_mode(path, asked).await;
            let stored = counted
                .storage
                .modes
                .lock()
                .get(&format!("{VOLUME_ROOT}{path}"))
                .copied();
            assert_eq!(stored, Some(kept), "{path} as storage keeps it");
            let attrs = counted
                .fsal
                .getattr(counted.execution_id, counted.volume.id, path, 1, 1, None)
                .await
                .unwrap();
            assert_eq!(attrs.mode, kept, "{path} as getattr answers it");
        }
    }

    /// ITEM-1418: a `chmod` through AegisFSAL sets 0755 or 0644 in storage,
    /// and `getattr` answers it; any other mode is refused, and the file
    /// keeps its own (ADR-036 Update `file-modes-2026-12-22`, M5).
    #[tokio::test]
    async fn a_files_mode_is_set_to_one_of_gits_two_and_any_other_refused() {
        let counted = Counted::new(10_000_000, VolumeUsageLedger::default()).await;
        let path = "/run.sh";
        counted.create(path).await;
        let stored = || {
            counted
                .storage
                .modes
                .lock()
                .get(&format!("{VOLUME_ROOT}{path}"))
                .copied()
        };

        counted.set_mode(path, 0o755).await.unwrap();
        assert_eq!(stored(), Some(0o755));
        let attrs = counted
            .fsal
            .getattr(counted.execution_id, counted.volume.id, path, 1, 1, None)
            .await
            .unwrap();
        assert_eq!(attrs.mode, 0o755);

        for refused in [0o700, 0o777, 0o600, 0o4755] {
            let answer = counted.set_mode(path, refused).await;
            assert!(
                matches!(
                    answer,
                    Err(FsalError::Storage(StorageError::PermissionDenied(_)))
                ),
                "mode {refused:o}: {answer:?}"
            );
        }
        assert_eq!(stored(), Some(0o755), "a refused chmod changed the file");

        counted.set_mode(path, 0o100644).await.unwrap();
        assert_eq!(stored(), Some(0o644));
    }

    /// The count is the truth after writes, overwrites, writes past the
    /// end, truncates, renames over a file and deletes.
    #[tokio::test]
    async fn the_count_follows_every_change_the_fsal_makes() {
        let counted = Counted::new(10_000_000, VolumeUsageLedger::default()).await;
        counted.create("/a").await;
        counted.write("/a", 0, &[1; 300]).await.unwrap();
        counted.write("/a", 100, &[2; 100]).await.unwrap(); // overwrite, no growth
        counted.write("/a", 500, &[3; 10]).await.unwrap(); // past the end, a hole
        counted.create("/b").await;
        counted.write("/b", 0, &[4; 1000]).await.unwrap();
        counted
            .fsal
            .truncate(
                &AegisFileHandle::new(counted.execution_id, counted.volume.id, "/b"),
                "/b",
                &counted.policy,
                250,
            )
            .await
            .unwrap();
        counted.create("/lock").await;
        counted.write("/lock", 0, &[5; 40]).await.unwrap();
        counted.rename("/lock", "/a").await; // over a file of 510 bytes
        counted.create("/c").await;
        counted.write("/c", 0, &[6; 70]).await.unwrap();
        counted
            .fsal
            .delete_file(
                counted.execution_id,
                counted.volume.id,
                "/c",
                &counted.policy,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        let truth = counted.storage.held_under(VOLUME_ROOT);
        assert_eq!(truth, 40 + 250);
        assert_eq!(counted.counted().await, truth);
        assert_eq!(counted.storage.readings(), 1);
    }

    /// The quota check reads the count: a write past the quota is refused
    /// with the bytes the volume has left, and an overwrite inside a file
    /// is not held to growth it does not make.
    #[tokio::test]
    async fn the_quota_is_held_against_the_count() {
        let counted = Counted::new(1000, VolumeUsageLedger::default()).await;
        counted.create("/f").await;
        counted.write("/f", 0, &[1; 900]).await.unwrap();
        counted
            .write("/f", 0, &[2; 900])
            .await
            .expect("an overwrite adds nothing");

        let refused = counted.write("/f", 900, &[3; 101]).await;
        assert!(
            matches!(
                refused,
                Err(FsalError::QuotaExceeded {
                    requested_bytes: 101,
                    available_bytes: 100
                })
            ),
            "{refused:?}"
        );
        assert_eq!(counted.write("/f", 900, &[3; 100]).await.unwrap(), 100);

        // Over the quota (written behind the FSAL's back, then reconciled),
        // a write inside the file adds nothing and is not refused.
        counted
            .storage
            .files
            .lock()
            .insert(format!("{VOLUME_ROOT}/elsewhere"), vec![0; 500]);
        counted
            .fsal
            .usage
            .reconcile(
                &counted.fsal.storage_provider,
                &counted.volume.tenant_id,
                VOLUME_ROOT,
            )
            .await;
        assert_eq!(counted.write("/f", 10, &[4; 50]).await.unwrap(), 50);
        assert!(counted.write("/f", 1000, &[4; 1]).await.is_err());
    }

    /// Bytes written behind the FSAL's back (another node, the filer
    /// itself) are found by the reconcile, which corrects the count and
    /// reports the drift.
    #[tokio::test]
    async fn a_reconcile_corrects_drift_from_writes_the_fsal_did_not_make() {
        let counted = Counted::new(10_000_000, VolumeUsageLedger::default()).await;
        counted.create("/f").await;
        counted.write("/f", 0, &[1; 10]).await.unwrap();
        counted
            .storage
            .files
            .lock()
            .insert(format!("{VOLUME_ROOT}/elsewhere"), vec![0; 64]);

        let drift = counted
            .fsal
            .usage
            .reconcile(
                &counted.fsal.storage_provider,
                &counted.volume.tenant_id,
                VOLUME_ROOT,
            )
            .await;

        assert_eq!(drift, Some(64));
        assert_eq!(counted.counted().await, 74);
    }

    /// A count older than the reconcile interval is reconciled on the next
    /// write, in the background.
    #[tokio::test]
    async fn a_count_past_the_reconcile_interval_is_read_again() {
        let counted = Counted::new(
            10_000_000,
            VolumeUsageLedger::new(
                std::time::Duration::ZERO,
                std::time::Duration::from_secs(3600),
            ),
        )
        .await;
        counted.create("/f").await;
        counted.write("/f", 0, &[1; 10]).await.unwrap(); // seeds the count
        counted.write("/f", 10, &[1; 10]).await.unwrap(); // finds it due
        for _ in 0..50 {
            if counted.storage.readings() >= 2 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the count was never reconciled");
    }

    /// A reconcile that a change raced is tried again a full interval
    /// later, not on the next write: under a steady stream of writes every
    /// reading races one, and reading the whole volume again at once, write
    /// after write, walked it end to end without pause for as long as the
    /// writes lasted (`storage-faults`, 2026-12-13, binding `07676368`).
    #[tokio::test]
    async fn a_raced_reconcile_waits_a_full_interval_before_reading_again() {
        let interval = std::time::Duration::from_millis(400);
        let counted = Counted::new(
            10_000_000,
            VolumeUsageLedger::new(interval, std::time::Duration::from_secs(3600)),
        )
        .await;
        counted
            .storage
            .reading_millis
            .store(100, std::sync::atomic::Ordering::SeqCst);
        counted.create("/f").await;
        counted.write("/f", 0, &[1; 10]).await.unwrap(); // seeds the count: reading 1
        assert_eq!(counted.storage.readings(), 1);

        tokio::time::sleep(interval).await;
        counted.write("/f", 10, &[1; 10]).await.unwrap(); // due: reading 2 starts
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        counted.write("/f", 20, &[1; 10]).await.unwrap(); // races reading 2
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert_eq!(counted.storage.readings(), 2, "reading 2 ran");

        // Reading 2 ended raced. Writes now, well inside the interval, read
        // nothing again.
        for offset in [30, 40, 50] {
            counted.write("/f", offset, &[1; 10]).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            counted.storage.readings(),
            2,
            "a raced reconcile was read again before its interval"
        );
        assert_eq!(counted.counted().await, 60, "the running count holds");
    }

    #[tokio::test]
    async fn a_volumes_first_write_waits_for_no_other_volumes_count() {
        let counted = Counted::new(10_000_000, VolumeUsageLedger::default()).await;
        *counted.storage.stuck_under.lock() = Some(VOLUME_ROOT.to_string());
        let another = async {
            while counted.storage.readings() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            counted.count_of("another", "/aegis/volumes/test/v2").await
        };
        let another = tokio::time::timeout(std::time::Duration::from_secs(10), another);
        tokio::select! {
            first = counted.write("/f", 0, &[1; 10]) => panic!("it was not counted: {first:?}"),
            another = another => assert_eq!(another.expect("it waited"), Ok(0)),
        }
    }

    #[tokio::test]
    async fn writes_to_a_volume_that_cannot_be_counted_start_one_reading() {
        use std::sync::atomic::Ordering;
        let counted = Counted::new(10_000_000, VolumeUsageLedger::default()).await;
        counted.storage.unreadable.store(true, Ordering::SeqCst);
        counted.storage.reading_millis.store(50, Ordering::SeqCst);
        let writes = (0..10).map(|_| counted.write("/f", 0, &[1; 10]));
        let mut answers = futures::future::join_all(writes).await;
        answers.push(counted.write("/f", 0, &[1; 10]).await);
        for answer in answers {
            assert!(
                matches!(
                    answer,
                    Err(FsalError::Storage(StorageError::UsageUnreadable(_)))
                ),
                "{answer:?}"
            );
        }
        assert_eq!(counted.storage.readings(), 1);
    }

    #[tokio::test]
    async fn one_customers_readings_leave_places_for_others() {
        use crate::domain::volume_usage::ReadingLimits;
        let ledger = VolumeUsageLedger::default().with_limits(ReadingLimits {
            at_once: 3,
            per_customer: 2,
            ..ReadingLimits::default()
        });
        let counted = Counted::new(10_000_000, ledger).await;
        *counted.storage.stuck_under.lock() = Some("/one/".to_string());
        let roots: Vec<String> = (0..5).map(|n| format!("/one/{n}")).collect();
        let one = roots.iter().map(|root| counted.count_of("one", root));
        let another = async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            assert_eq!(counted.storage.readings(), 2);
            counted.count_of("another", "/another/1").await
        };
        let another = tokio::time::timeout(std::time::Duration::from_secs(10), another);
        tokio::select! {
            _ = futures::future::join_all(one) => panic!("they were counted"),
            another = another => assert_eq!(another.expect("it waited"), Ok(0)),
        }
    }

    #[tokio::test]
    async fn a_reading_that_takes_too_long_ends_and_the_write_is_refused() {
        use crate::domain::volume_usage::ReadingLimits;
        let ledger = VolumeUsageLedger::default().with_limits(ReadingLimits {
            within: std::time::Duration::from_millis(50),
            ..ReadingLimits::default()
        });
        let counted = Counted::new(10_000_000, ledger).await;
        *counted.storage.stuck_under.lock() = Some(VOLUME_ROOT.to_string());
        let write = counted.write("/f", 0, &[1; 10]);
        let answer = tokio::time::timeout(std::time::Duration::from_secs(10), write).await;
        let answer = answer.expect("it still reads");
        assert!(
            matches!(
                answer,
                Err(FsalError::Storage(StorageError::UsageUnreadable(_)))
            ),
            "{answer:?}"
        );
    }

    /// 20,000 folders at 32 ms a request, one after the other. The writer
    /// that asked first does not wait for them all.
    #[tokio::test(start_paused = true)]
    async fn a_volume_of_many_folders_is_counted_though_its_first_writer_gives_up() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        let counted = Counted::new(10_000_000, VolumeUsageLedger::default()).await;
        counted.create("/f").await;
        let old = format!("{VOLUME_ROOT}/old");
        counted.storage.files.lock().insert(old, vec![1; 500]);
        let millis = &counted.storage.reading_millis;
        millis.store(20_000 * 32, Ordering::SeqCst);
        let began = tokio::time::Instant::now();

        let first = counted.write("/f", 0, &[1; 10]);
        let first = tokio::time::timeout(Duration::from_secs(60), first).await;
        assert!(first.is_err(), "it was counted already: {first:?}");

        millis.store(0, Ordering::SeqCst);
        let another = counted.count_of("another", "/aegis/volumes/test/v2");
        assert_eq!(another.await, Ok(0));
        assert!(began.elapsed() < Duration::from_secs(61), "it was held up");

        counted.write("/f", 0, &[1; 10]).await.expect("counted");
        assert!(began.elapsed() < Duration::from_secs(641));
        assert_eq!(counted.counted().await, 510);
        assert_eq!(counted.storage.readings(), 2, "one for each volume");
    }

    #[tokio::test]
    async fn an_empty_folder_removed_and_a_folder_renamed_leave_the_count() {
        let counted = Counted::new(10_000_000, VolumeUsageLedger::default()).await;
        counted.create("/a/f").await;
        counted.write("/a/f", 0, &[1; 300]).await.unwrap();
        let empty = format!("{VOLUME_ROOT}/empty");
        counted.storage.folders.lock().insert(empty);

        counted.remove_folder("/empty").await;
        counted.rename("/a", "/b").await;
        counted.write("/b/f", 300, &[2; 50]).await.unwrap();
        counted.create("/a/f").await;
        counted.write("/a/f", 0, &[3; 7]).await.unwrap();

        assert_eq!(counted.storage.held_under(VOLUME_ROOT), 357);
        assert_eq!(counted.counted().await, 357);
        assert_eq!(counted.storage.readings(), 1);
    }

    #[tokio::test]
    async fn a_volume_is_counted_again_at_once_after_a_full_folder_is_removed() {
        use std::sync::atomic::Ordering;
        let counted = Counted::new(1000, VolumeUsageLedger::default()).await;
        for (path, bytes) in [("/big/f", 600), ("/g", 100)] {
            counted.create(path).await;
            counted.write(path, 0, &vec![1; bytes]).await.unwrap();
        }
        counted.storage.reading_millis.store(100, Ordering::SeqCst);

        counted.remove_folder("/big").await;
        assert_eq!(counted.counted().await, 700, "not known yet what it held");
        counted.comes_to(100).await;
        assert_eq!(counted.storage.readings(), 2);

        // A second one, with a write while it is counted: the write may be
        // counted twice until the next reading, never not at all.
        counted.create("/big/f").await;
        counted.write("/big/f", 0, &[1; 600]).await.unwrap();
        counted.storage.reading_millis.store(500, Ordering::SeqCst);
        counted.remove_folder("/big").await;
        counted.write("/g", 100, &[2; 50]).await.unwrap();
        counted.comes_to(200).await;
        assert_eq!(counted.storage.held_under(VOLUME_ROOT), 150);
    }

    /// A folder that moves while the volume is read for the first time can be
    /// passed over. It is counted soon after, though small writes go on.
    #[tokio::test]
    async fn a_folder_moved_during_the_first_reading_is_counted() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        let counted = Counted::new(10_000_000, VolumeUsageLedger::default()).await;
        counted.create("/f").await;
        let old = format!("{VOLUME_ROOT}/old/g");
        counted.storage.files.lock().insert(old, vec![1; 500]);
        *counted.storage.unseen_once.lock() = Some(format!("{VOLUME_ROOT}/new"));
        counted.storage.reading_millis.store(100, Ordering::SeqCst);

        let moving = async {
            while counted.storage.readings() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            counted.rename("/old", "/new").await;
        };
        let (first, ()) = tokio::join!(counted.write("/f", 0, &[1; 10]), moving);
        first.unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut offset = 10;
        while counted.counted().await < counted.storage.held_under(VOLUME_ROOT) {
            let now = tokio::time::Instant::now();
            assert!(now < deadline, "the folder is still not counted");
            counted.write("/f", offset, &[1; 1]).await.unwrap();
            offset += 1;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn a_count_too_low_is_raised_by_a_reading_that_a_write_raced() {
        use std::sync::atomic::Ordering;
        let counted = Counted::new(10_000_000, VolumeUsageLedger::default()).await;
        counted.create("/f").await;
        counted.write("/f", 0, &[1; 10]).await.unwrap();
        let elsewhere = format!("{VOLUME_ROOT}/elsewhere");
        counted.storage.files.lock().insert(elsewhere, vec![0; 64]);
        counted.storage.reading_millis.store(200, Ordering::SeqCst);

        let (ledger, provider) = (&counted.fsal.usage, &counted.fsal.storage_provider);
        let reading = ledger.reconcile(provider, &counted.volume.tenant_id, VOLUME_ROOT);
        let write = async {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            counted.write("/f", 10, &[1; 10]).await.unwrap();
        };
        let (drift, ()) = tokio::join!(reading, write);
        assert_eq!(drift, Some(64));
        assert_eq!(counted.counted().await, 84);
    }

    /// What was read may still have a file in it that was removed meanwhile.
    #[tokio::test]
    async fn a_file_removed_during_a_reading_is_not_counted_again() {
        use std::sync::atomic::Ordering;
        let counted = Counted::new(10_000_000, VolumeUsageLedger::default()).await;
        for path in ["/f", "/g"] {
            counted.create(path).await;
            counted.write(path, 0, &[1; 100]).await.unwrap();
        }
        counted.storage.reads_at_start.store(true, Ordering::SeqCst);
        counted.storage.reading_millis.store(200, Ordering::SeqCst);

        let (ledger, provider) = (&counted.fsal.usage, &counted.fsal.storage_provider);
        let reading = ledger.reconcile(provider, &counted.volume.tenant_id, VOLUME_ROOT);
        let removal = async {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            let path = format!("{VOLUME_ROOT}/g");
            let size = ledger.size_before(provider, VOLUME_ROOT, &path).await;
            assert_eq!(size, Some(100));
            counted.storage.files.lock().remove(&path);
            ledger.record_removed(VOLUME_ROOT, &path);
        };
        let (drift, ()) = tokio::join!(reading, removal);
        assert_eq!(drift, None);
        assert_eq!(counted.counted().await, 100);
    }

    /// Folders that go on moving do not have the volume read without a pause.
    #[tokio::test]
    async fn a_volume_whose_folders_go_on_moving_is_read_a_few_times_at_once() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        let interval = Duration::from_secs(1);
        let ledger = VolumeUsageLedger::new(interval, Duration::from_secs(3600));
        let counted = Counted::new(10_000_000, ledger).await;
        counted.create("/a/f").await;
        counted.write("/a/f", 0, &[1; 10]).await.unwrap(); // reading 1
        counted.storage.reading_millis.store(50, Ordering::SeqCst);
        tokio::time::sleep(interval).await;
        counted.counted().await; // due

        let mut names = ("/a", "/b");
        let deadline = tokio::time::Instant::now() + Duration::from_millis(600);
        while tokio::time::Instant::now() < deadline {
            counted.rename(names.0, names.1).await;
            names = (names.1, names.0);
            counted.counted().await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(counted.storage.readings(), 4, "three, then a pause");
        assert_eq!(counted.counted().await, 10);
    }

    #[tokio::test]
    async fn a_volume_is_read_again_after_a_reading_that_broke_off() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        let ledger = VolumeUsageLedger::new(Duration::ZERO, Duration::from_secs(3600));
        let counted = Counted::new(10_000_000, ledger).await;
        counted.create("/f").await;
        counted.write("/f", 0, &[1; 10]).await.unwrap(); // reading 1
        counted.storage.panics.store(true, Ordering::SeqCst);
        counted.counted().await; // due: reading 2 breaks off
        tokio::time::sleep(Duration::from_millis(100)).await;
        counted.storage.panics.store(false, Ordering::SeqCst);
        let broken_off = counted.storage.readings();
        assert!(broken_off >= 2);

        counted.counted().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(counted.storage.readings() > broken_off, "not read again");
    }

    /// A change made before a reading and told after it is not counted
    /// where the count would fall below what the volume holds.
    #[tokio::test]
    async fn a_removal_told_after_a_reading_is_not_taken_off_twice() {
        let counted = Counted::new(10_000_000, VolumeUsageLedger::default()).await;
        for path in ["/f", "/g"] {
            counted.create(path).await;
            counted.write(path, 0, &[1; 100]).await.unwrap();
        }
        let (provider, ledger) = (&counted.fsal.storage_provider, &counted.fsal.usage);
        let path = format!("{VOLUME_ROOT}/f");
        let size = ledger.size_before(provider, VOLUME_ROOT, &path).await;
        assert_eq!(size, Some(100));
        counted.storage.files.lock().remove(&path);
        let customer = &counted.volume.tenant_id;
        ledger.reconcile(provider, customer, VOLUME_ROOT).await;
        ledger.record_removed(VOLUME_ROOT, &path);
        assert_eq!(counted.counted().await, 100);
    }

    /// A volume repository that counts its `find_by_id` reads.
    struct CountedVolumes {
        inner: InMemoryVolumeRepository,
        reads: std::sync::atomic::AtomicUsize,
    }

    impl CountedVolumes {
        fn reads(&self) -> usize {
            self.reads.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl crate::domain::repository::VolumeRepository for CountedVolumes {
        async fn save(
            &self,
            volume: &Volume,
        ) -> Result<(), crate::domain::repository::RepositoryError> {
            self.inner.save(volume).await
        }
        async fn find_by_id(
            &self,
            id: VolumeId,
        ) -> Result<Option<Volume>, crate::domain::repository::RepositoryError> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.find_by_id(id).await
        }
        async fn find_by_tenant(
            &self,
            tenant_id: crate::domain::volume::TenantId,
        ) -> Result<Vec<Volume>, crate::domain::repository::RepositoryError> {
            self.inner.find_by_tenant(tenant_id).await
        }
        async fn find_expired(
            &self,
        ) -> Result<Vec<Volume>, crate::domain::repository::RepositoryError> {
            self.inner.find_expired().await
        }
        async fn find_owned_by_people(
            &self,
        ) -> Result<Vec<Volume>, crate::domain::repository::RepositoryError> {
            self.inner.find_owned_by_people().await
        }
        async fn find_by_ownership(
            &self,
            ownership: &crate::domain::volume::VolumeOwnership,
        ) -> Result<Vec<Volume>, crate::domain::repository::RepositoryError> {
            self.inner.find_by_ownership(ownership).await
        }
        async fn delete(
            &self,
            id: VolumeId,
        ) -> Result<(), crate::domain::repository::RepositoryError> {
            self.inner.delete(id).await
        }
        async fn find_by_owner(
            &self,
            tenant_id: &crate::domain::volume::TenantId,
            owner_user_id: &str,
        ) -> Result<Vec<Volume>, crate::domain::repository::RepositoryError> {
            self.inner.find_by_owner(tenant_id, owner_user_id).await
        }
        async fn count_by_owner(
            &self,
            tenant_id: &crate::domain::volume::TenantId,
            owner_user_id: &str,
        ) -> Result<u32, crate::domain::repository::RepositoryError> {
            self.inner.count_by_owner(tenant_id, owner_user_id).await
        }
        async fn sum_allocated_size_by_owner(
            &self,
            tenant_id: &crate::domain::volume::TenantId,
            owner_user_id: &str,
        ) -> Result<u64, crate::domain::repository::RepositoryError> {
            self.inner
                .sum_allocated_size_by_owner(tenant_id, owner_user_id)
                .await
        }
    }

    /// Registrations as the registry holds them: each with the sequence it
    /// was given, a re-registration a new one.
    #[derive(Default)]
    struct Registrations {
        held: parking_lot::Mutex<HashMap<(VolumeId, ExecutionId), u64>>,
        next: std::sync::atomic::AtomicU64,
    }

    impl Registrations {
        fn register(&self, volume_id: VolumeId, execution_id: ExecutionId) {
            let sequence = self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.held.lock().insert((volume_id, execution_id), sequence);
        }
        fn deregister(&self, volume_id: VolumeId, execution_id: ExecutionId) {
            self.held.lock().remove(&(volume_id, execution_id));
        }
    }

    impl VolumeContextLookup for Registrations {
        fn holds_registration(&self, volume_id: VolumeId, execution_id: ExecutionId) -> bool {
            self.held.lock().contains_key(&(volume_id, execution_id))
        }
        fn registration_sequence(
            &self,
            volume_id: VolumeId,
            execution_id: ExecutionId,
        ) -> Option<u64> {
            self.held.lock().get(&(volume_id, execution_id)).copied()
        }
    }

    /// A person's volume in a counted repository, an FSAL over it with
    /// `ttl` for its authorizations, and the registrations it consults.
    async fn authorizing(
        ttl: std::time::Duration,
    ) -> (AegisFSAL, Arc<CountedVolumes>, Arc<Registrations>, Volume) {
        let volume = make_available_persistent_volume("alice");
        let volumes = Arc::new(CountedVolumes {
            inner: InMemoryVolumeRepository::new(),
            reads: Default::default(),
        });
        volumes.save(&volume).await.unwrap();
        let registrations = Arc::new(Registrations::default());
        let fsal = AegisFSAL::new(
            Arc::new(NoopStorage),
            volumes.clone() as Arc<dyn crate::domain::repository::VolumeRepository>,
            Arc::new(parking_lot::RwLock::new(HashMap::new())),
            Arc::new(NoopPublisher),
        )
        .with_volume_context_lookup(registrations.clone())
        .with_authorization_ttl(ttl);
        (fsal, volumes, registrations, volume)
    }

    /// An operation that only authorizes: LOOKUP builds the child's handle
    /// after the volume is authorized, and touches no storage.
    async fn look_up(
        fsal: &AegisFSAL,
        execution_id: ExecutionId,
        volume: &Volume,
    ) -> Result<AegisFileHandle, FsalError> {
        fsal.lookup(
            &AegisFileHandle::new(execution_id, volume.id, "/"),
            "/",
            "README.md",
        )
        .await
    }

    const LONG: std::time::Duration = std::time::Duration::from_secs(60);

    /// The 2026-12-13 Refresh: every LOOKUP and GETATTR read the volume's row
    /// from PlanetScale before any storage work, about 20 reads per file
    /// written. Within one registration and the TTL, the row is read once.
    #[tokio::test]
    async fn operations_of_a_held_registration_read_the_volume_once_within_the_ttl() {
        let (fsal, volumes, registrations, volume) = authorizing(LONG).await;
        let execution_id = ExecutionId::new();
        registrations.register(volume.id, execution_id);
        for _ in 0..20 {
            look_up(&fsal, execution_id, &volume).await.unwrap();
        }
        assert_eq!(
            volumes.reads(),
            1,
            "the volume's row was read per operation"
        );
    }

    /// Revocation takes effect at once: once the registration is removed,
    /// the next operation is refused, however fresh the cached row is.
    #[tokio::test]
    async fn removing_the_registration_refuses_the_next_operation_at_once() {
        let (fsal, _volumes, registrations, volume) = authorizing(LONG).await;
        let execution_id = ExecutionId::new();
        registrations.register(volume.id, execution_id);
        look_up(&fsal, execution_id, &volume).await.unwrap();

        registrations.deregister(volume.id, execution_id);
        let refused = look_up(&fsal, execution_id, &volume).await;
        assert!(
            matches!(refused, Err(FsalError::UnauthorizedAccess { .. })),
            "an operation after the registration's removal was not refused: {refused:?}"
        );
    }

    /// The cache is keyed on the registration itself: an execution that
    /// registers the volume again reads the row again.
    #[tokio::test]
    async fn a_new_registration_reads_the_volume_again() {
        let (fsal, volumes, registrations, volume) = authorizing(LONG).await;
        let execution_id = ExecutionId::new();
        registrations.register(volume.id, execution_id);
        look_up(&fsal, execution_id, &volume).await.unwrap();
        registrations.register(volume.id, execution_id);
        look_up(&fsal, execution_id, &volume).await.unwrap();
        assert_eq!(
            volumes.reads(),
            2,
            "a new registration was answered from the old one's row"
        );
    }

    /// A change to the volume's row that no hook reaches (another host's
    /// delete, a status change) is seen once the TTL has passed: the TTL
    /// bounds how long a stale allow can last.
    #[tokio::test]
    async fn a_change_to_the_volume_is_seen_once_the_ttl_has_passed() {
        let ttl = std::time::Duration::from_millis(50);
        for change in ["status", "delete"] {
            let (fsal, volumes, registrations, volume) = authorizing(ttl).await;
            let execution_id = ExecutionId::new();
            registrations.register(volume.id, execution_id);
            look_up(&fsal, execution_id, &volume).await.unwrap();
            if change == "status" {
                let mut deleting = volume.clone();
                deleting.status = VolumeStatus::Deleting;
                volumes.save(&deleting).await.unwrap();
            } else {
                volumes.delete(volume.id).await.unwrap();
            }
            tokio::time::sleep(ttl + std::time::Duration::from_millis(20)).await;
            let refused = look_up(&fsal, execution_id, &volume).await;
            assert!(
                matches!(
                    refused,
                    Err(FsalError::VolumeNotAttached(_)) | Err(FsalError::VolumeNotFound(_))
                ),
                "after a {change} and the TTL, an operation was still allowed: {refused:?}"
            );
        }
    }

    /// A refusal is never cached: an operation refused for want of a
    /// registration is allowed as soon as the registration is made, and
    /// every refused operation reads the row again.
    #[tokio::test]
    async fn a_refusal_is_never_cached() {
        let (fsal, volumes, registrations, volume) = authorizing(LONG).await;
        let execution_id = ExecutionId::new();
        for _ in 0..3 {
            assert!(look_up(&fsal, execution_id, &volume).await.is_err());
        }
        assert_eq!(
            volumes.reads(),
            3,
            "a refusal was answered without reading the row"
        );
        registrations.register(volume.id, execution_id);
        look_up(&fsal, execution_id, &volume)
            .await
            .expect("a registration made after a refusal was not honoured at once");
    }

    /// Another execution's registration of the same volume authorizes only
    /// that execution: the cached row is never an allow for a caller that
    /// holds no registration.
    #[tokio::test]
    async fn a_cached_volume_is_no_allow_for_an_execution_without_a_registration() {
        let (fsal, _volumes, registrations, volume) = authorizing(LONG).await;
        let holder = ExecutionId::new();
        registrations.register(volume.id, holder);
        look_up(&fsal, holder, &volume).await.unwrap();
        let stranger = look_up(&fsal, ExecutionId::new(), &volume).await;
        assert!(
            matches!(stranger, Err(FsalError::UnauthorizedAccess { .. })),
            "an execution without a registration was allowed: {stranger:?}"
        );
    }

    // ── The write-back queue under the FSAL (ADR-036 step 4) ───────────────

    mod write_back {
        use super::*;
        use crate::domain::volume_lease::{Fence, LeaseEpoch, WriteBackLease, WriteMode};
        use crate::domain::write_back::{
            Applied, Content, FilerBatchPort, Mutation, UploadedChunk,
        };

        struct Lease(
            parking_lot::Mutex<WriteMode>,
            std::sync::atomic::AtomicUsize,
        );

        #[async_trait::async_trait]
        impl WriteBackLease for Lease {
            fn mode(&self, _: VolumeId) -> WriteMode {
                *self.0.lock()
            }
            async fn fence(&self, _: VolumeId, _: LeaseEpoch) -> Fence {
                Fence::Held {
                    until: std::time::Instant::now() + std::time::Duration::from_secs(20),
                }
            }
            fn set_drained(&self, _: VolumeId, _: bool) {}
            async fn clear_to_read(&self, _: VolumeId) -> anyhow::Result<()> {
                self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        }

        /// The filer, writing each batch into the counted storage.
        struct Filer(Arc<CountedFiles>, std::sync::atomic::AtomicUsize);

        #[async_trait::async_trait]
        impl FilerBatchPort for Filer {
            async fn upload(
                &self,
                _: &str,
                offset: u64,
                data: Vec<u8>,
                _: std::time::Instant,
            ) -> Result<UploadedChunk, StorageError> {
                Ok(UploadedChunk {
                    offset,
                    size: data.len() as u64,
                    stored: data,
                })
            }
            async fn apply(
                &self,
                _: LeaseEpoch,
                batch: Vec<Mutation>,
                _: std::time::Instant,
            ) -> Result<Vec<Applied>, StorageError> {
                self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut files = self.0.files.lock();
                for m in &batch {
                    if let Mutation::File {
                        path,
                        content,
                        mode,
                        ..
                    } = m
                    {
                        self.0.modes.lock().insert(path.clone(), *mode);
                        let data = match content {
                            Content::Inline(d) => d.clone(),
                            Content::Chunks { chunks, .. } => {
                                chunks.iter().flat_map(|c| c.stored.clone()).collect()
                            }
                        };
                        files.insert(path.clone(), data);
                    }
                }
                Ok(vec![Applied::Done; batch.len()])
            }
        }

        async fn leased(epoch: Option<i64>) -> (Counted, Arc<Lease>, Arc<Filer>) {
            let counted = Counted::new(10_000_000, VolumeUsageLedger::default()).await;
            let mode = epoch.map_or(WriteMode::WriteThrough, |e| {
                WriteMode::WriteBack(LeaseEpoch(e))
            });
            let lease = Arc::new(Lease(parking_lot::Mutex::new(mode), Default::default()));
            let filer = Arc::new(Filer(counted.storage.clone(), Default::default()));
            counted
                .fsal
                .write_back_with(Arc::new(WriteBack::new(lease.clone(), filer.clone())));
            (counted, lease, filer)
        }

        fn stored(counted: &Counted, path: &str) -> Option<Vec<u8>> {
            counted
                .storage
                .files
                .lock()
                .get(&format!("{VOLUME_ROOT}{path}"))
                .cloned()
        }

        async fn read(counted: &Counted, path: &str) -> Vec<u8> {
            counted
                .fsal
                .read(
                    &AegisFileHandle::new(counted.execution_id, counted.volume.id, path),
                    path,
                    &counted.policy,
                    0,
                    1 << 20,
                )
                .await
                .unwrap()
        }

        async fn sync(counted: &Counted) {
            counted
                .fsal
                .sync(counted.execution_id, counted.volume.id, None)
                .await
                .unwrap();
        }

        #[tokio::test]
        async fn a_leased_volumes_new_files_are_queued_and_answered_until_the_drain() {
            let (counted, _lease, filer) = leased(Some(1)).await;
            counted.create("/src/a.rs").await;
            counted
                .write("/src/a.rs", 0, b"fn main() {}")
                .await
                .unwrap();
            assert_eq!(
                stored(&counted, "/src/a.rs"),
                None,
                "queued, not in storage"
            );

            let attrs = counted
                .fsal
                .getattr(
                    counted.execution_id,
                    counted.volume.id,
                    "/src/a.rs",
                    1,
                    1,
                    None,
                )
                .await
                .unwrap();
            assert_eq!(attrs.size, 12);
            assert_eq!(read(&counted, "/src/a.rs").await, b"fn main() {}");
            assert!(matches!(
                counted
                    .fsal
                    .getattr(
                        counted.execution_id,
                        counted.volume.id,
                        "/src/nope",
                        1,
                        1,
                        None
                    )
                    .await,
                Err(FsalError::Storage(StorageError::FileNotFound(_)))
            ));

            sync(&counted).await;
            assert_eq!(filer.1.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(stored(&counted, "/src/a.rs").unwrap(), b"fn main() {}");
        }

        /// A directory that storage refuses to list is not listed again for
        /// each file made in it, and every file made in it is stored
        /// (ITEM-481). One that is not there yet is asked for again.
        #[tokio::test]
        async fn a_directory_that_cannot_be_listed_is_not_listed_at_every_create() {
            let refused: fn() -> StorageError = || StorageError::Unknown("refused".into());
            let absent: fn() -> StorageError = || StorageError::NotFound("/src".into());
            for (refusal, listings) in [(refused, 1), (absent, 3)] {
                let (counted, _lease, filer) = leased(Some(1)).await;
                *counted.storage.listing_refused.lock() = Some(refusal);

                for path in ["/src/a.rs", "/src/b.rs", "/src/c.rs"] {
                    counted.create(path).await;
                    assert_eq!(stored(&counted, path), Some(vec![]), "{path} is stored");
                }

                let asked = &counted.storage.listings;
                assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), listings);
                assert_eq!(filer.1.load(std::sync::atomic::Ordering::SeqCst), 0);
            }
        }

        /// ITEM-1418: a file queued under the lease keeps the mode it was
        /// created with, in the queue's answer and in storage after the
        /// drain (ADR-036 Update `file-modes-2026-12-22`, M4).
        #[tokio::test]
        async fn a_queued_file_keeps_its_mode() {
            let (counted, _lease, _filer) = leased(Some(1)).await;
            counted.create_with_mode("/bin/run.sh", 0o100755).await;
            assert_eq!(stored(&counted, "/bin/run.sh"), None, "queued");
            let attrs = counted
                .fsal
                .getattr(
                    counted.execution_id,
                    counted.volume.id,
                    "/bin/run.sh",
                    1,
                    1,
                    None,
                )
                .await
                .unwrap();
            assert_eq!(attrs.mode, 0o755, "the queue's answer");

            sync(&counted).await;
            let kept = counted
                .storage
                .modes
                .lock()
                .get(&format!("{VOLUME_ROOT}/bin/run.sh"))
                .copied();
            assert_eq!(kept, Some(0o755), "in storage after the drain");
        }

        /// ITEM-1418: a `chmod` of a file the queue holds sets its mode in
        /// the queue, and storage keeps that mode after the drain (ADR-036
        /// Update `file-modes-2026-12-22`, M5).
        #[tokio::test]
        async fn a_queued_files_mode_is_set_in_the_queue() {
            let (counted, _lease, _filer) = leased(Some(1)).await;
            let path = "/bin/run.sh";
            counted.create(path).await;
            counted.set_mode(path, 0o755).await.unwrap();
            assert_eq!(stored(&counted, path), None, "still queued");
            let attrs = counted
                .fsal
                .getattr(counted.execution_id, counted.volume.id, path, 1, 1, None)
                .await
                .unwrap();
            assert_eq!(attrs.mode, 0o755, "the queue's answer");

            sync(&counted).await;
            let kept = counted
                .storage
                .modes
                .lock()
                .get(&format!("{VOLUME_ROOT}{path}"))
                .copied();
            assert_eq!(kept, Some(0o755), "in storage after the drain");
        }

        #[tokio::test]
        async fn a_volume_not_leased_here_goes_to_storage_as_before() {
            let (counted, lease, filer) = leased(None).await;
            counted.create("/a").await;
            counted.write("/a", 0, b"x").await.unwrap();
            assert_eq!(stored(&counted, "/a").unwrap(), b"x");
            assert!(
                lease.1.load(std::sync::atomic::Ordering::SeqCst) >= 2,
                "each waited for the holder's drain"
            );
            sync(&counted).await;
            assert_eq!(filer.1.load(std::sync::atomic::Ordering::SeqCst), 0);
        }

        #[tokio::test]
        async fn a_change_the_queue_does_not_hold_goes_after_everything_queued() {
            let (counted, _lease, _filer) = leased(Some(1)).await;
            counted
                .storage
                .files
                .lock()
                .insert(format!("{VOLUME_ROOT}/old.log"), b"old".to_vec());
            counted.create("/new").await;
            counted.write("/new", 0, b"queued").await.unwrap();
            // A write to a file storage already holds: a barrier.
            counted.write("/old.log", 3, b"+").await.unwrap();
            assert_eq!(
                stored(&counted, "/new").unwrap(),
                b"queued",
                "drained first"
            );
            assert_eq!(stored(&counted, "/old.log").unwrap(), b"old+");

            counted.create("/tmp1").await;
            counted.write("/tmp1", 0, b"t").await.unwrap();
            counted.rename("/tmp1", "/final").await;
            assert_eq!(
                stored(&counted, "/final").unwrap(),
                b"t",
                "a rename drains first"
            );
        }

        /// The first count of a volume can take long, and others wait for the
        /// volume's queue. A file that is only cut needs no count.
        #[tokio::test]
        async fn a_growing_file_waits_for_the_count_without_holding_the_queue() {
            use std::time::Duration;
            let (counted, _lease, _filer) = leased(Some(1)).await;
            let old = format!("{VOLUME_ROOT}/old");
            counted
                .storage
                .files
                .lock()
                .insert(old, b"0123456789".to_vec());
            counted.create("/f").await;
            *counted.storage.stuck_under.lock() = Some(VOLUME_ROOT.to_string());
            let set_length = |path: &'static str, size: u64| {
                let handle = AegisFileHandle::new(counted.execution_id, counted.volume.id, path);
                let (fsal, policy) = (&counted.fsal, &counted.policy);
                async move { fsal.truncate(&handle, path, policy, size).await }
            };
            let meanwhile = async {
                while counted.storage.readings() == 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let (run, volume) = (counted.execution_id, counted.volume.id);
                let looked = counted.fsal.getattr(run, volume, "/f", 1, 1, None).await;
                assert_eq!(looked.unwrap().size, 0);
                set_length("/old", 4).await.unwrap();
            };
            tokio::select! {
                grown = set_length("/f", 100) => panic!("it was not counted: {grown:?}"),
                done = tokio::time::timeout(Duration::from_secs(10), meanwhile) => {
                    done.expect("the queue was held");
                }
            }
            assert_eq!(stored(&counted, "/old").unwrap(), b"0123");
        }

        #[tokio::test]
        async fn when_the_lease_stops_covering_the_volume_the_queue_drains_first() {
            let (counted, lease, _filer) = leased(Some(1)).await;
            counted.create("/a").await;
            *lease.0.lock() = WriteMode::WriteThrough;
            counted.create("/b").await;
            assert!(stored(&counted, "/a").is_some(), "drained");
            assert!(
                stored(&counted, "/b").is_some(),
                "and the next goes through"
            );
        }
    }
}

/// The policy a volume is registered with comes from the agent manifest's
/// declared filesystem paths (aegis-architecture ITEM-6; Jeshua's answer to
/// Q-34, 2026-12-22: a manifest with no filesystem section gets no
/// filesystem access, and the literal `/*` policy goes away).
#[cfg(test)]
mod manifest_policy_tests {
    use super::FsalAccessPolicy;
    use crate::domain::agent::FilesystemPolicy;
    use std::path::Path;

    fn declared(read: &[&str], write: &[&str], read_only: bool) -> FilesystemPolicy {
        FilesystemPolicy {
            read: read.iter().map(|p| p.to_string()).collect(),
            write: write.iter().map(|p| p.to_string()).collect(),
            read_only,
        }
    }

    fn strings(patterns: &[&str]) -> Vec<String> {
        patterns.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn no_filesystem_section_means_no_access() {
        let none = FsalAccessPolicy::from_manifest(None, Path::new("/workspace"));
        assert!(none.read.is_empty() && none.write.is_empty(), "{none:?}");
        let empty = FilesystemPolicy::default();
        let empty = FsalAccessPolicy::from_manifest(Some(&empty), Path::new("/workspace"));
        assert!(empty.read.is_empty() && empty.write.is_empty(), "{empty:?}");
    }

    #[test]
    fn declared_paths_mean_only_those_paths() {
        let fs = declared(&["/workspace/**"], &["/workspace/out/**"], false);
        let at_root = FsalAccessPolicy::from_manifest(Some(&fs), Path::new("/workspace"));
        assert_eq!(at_root.read, strings(&["/**"]));
        assert_eq!(at_root.write, strings(&["/out/**"]));
        let nested = FsalAccessPolicy::from_manifest(Some(&fs), Path::new("/workspace/data"));
        assert_eq!(nested.read, strings(&["/**"]));
        assert!(nested.write.is_empty(), "{nested:?}");
        let lookalike = declared(&["/workspacefoo/**"], &["/etc/**"], false);
        let other = FsalAccessPolicy::from_manifest(Some(&lookalike), Path::new("/workspace"));
        assert!(other.read.is_empty() && other.write.is_empty(), "{other:?}");
    }

    /// A bare directory names it and everything under it, as a security
    /// context's path allowlist does (`PathBuf::starts_with`); `read_only`
    /// drops every write path.
    #[test]
    fn a_bare_directory_names_its_subtree_and_read_only_drops_writes() {
        let fs = declared(&["/workspace"], &["/workspace"], false);
        let p = FsalAccessPolicy::from_manifest(Some(&fs), Path::new("/workspace"));
        assert_eq!((p.read, p.write), (strings(&["/**"]), strings(&["/**"])));
        let fs = declared(&["/workspace"], &["/workspace"], true);
        let p = FsalAccessPolicy::from_manifest(Some(&fs), Path::new("/workspace"));
        assert_eq!((p.read, p.write), (strings(&["/**"]), Vec::new()));
    }

    #[test]
    fn a_dot_segment_names_nothing() {
        let fs = declared(&["/workspace/../etc/**"], &["/workspace/./x/**"], false);
        let p = FsalAccessPolicy::from_manifest(Some(&fs), Path::new("/workspace"));
        assert!(p.read.is_empty() && p.write.is_empty(), "{p:?}");
    }

    /// No volume registration in the execution service grants a literal
    /// wildcard write any more.
    #[test]
    fn the_execution_service_registers_no_wildcard_write_policy() {
        let source = include_str!("../application/execution.rs");
        let needle = concat!("write: vec![\"/", "*\".to_string()]");
        let lines: Vec<usize> = source
            .lines()
            .enumerate()
            .filter(|(_, line)| line.contains(needle))
            .map(|(number, _)| number + 1)
            .collect();
        assert!(
            lines.is_empty(),
            "execution.rs registers a `/*` write policy at lines {lines:?}"
        );
    }

    /// No container step's volume is registered or mounted with a literal
    /// `/*` policy any more (aegis-architecture ITEM-10 (e)): its policy is
    /// `FsalAccessPolicy::for_step_volume`, built from its declared volume.
    #[test]
    fn the_container_step_runner_sends_no_wildcard_policy() {
        let source = include_str!("../infrastructure/container_step_runner.rs");
        let needle = concat!("vec![\"/", "*\".to_string()]");
        let lines: Vec<usize> = source
            .lines()
            .enumerate()
            .filter(|(_, line)| line.contains(needle))
            .map(|(number, _)| number + 1)
            .collect();
        assert!(
            lines.is_empty(),
            "container_step_runner.rs builds a `/*` policy at lines {lines:?}"
        );
    }

    /// The application-layer step use case registers a step's run volumes,
    /// attachments and run repositories with the same declared-volume
    /// policy, never a literal `/*` (aegis-architecture ITEM-10 (e);
    /// DEC-50 CLAUSE-563, CLAUSE-1028).
    #[test]
    fn the_run_container_step_use_case_registers_no_wildcard_policy() {
        let source = include_str!("../application/run_container_step.rs");
        let needle = concat!("vec![\"/", "*\".to_string()]");
        let lines: Vec<usize> = source
            .lines()
            .enumerate()
            .filter(|(_, line)| line.contains(needle))
            .map(|(number, _)| number + 1)
            .collect();
        assert!(
            lines.is_empty(),
            "run_container_step.rs registers a `/*` policy at lines {lines:?}"
        );
    }
}

/// An execution's operations on a volume it owns.
#[cfg(test)]
mod execution_volume_tests {
    use super::tests::{make_available_persistent_volume, NoopStorage};
    use super::*;
    use crate::domain::volume::VolumeOwnership;
    use crate::infrastructure::repositories::InMemoryVolumeRepository;

    /// Every storage event the FSAL publishes, in order.
    #[derive(Default)]
    struct CapturingPublisher(parking_lot::Mutex<Vec<StorageEvent>>);

    #[async_trait]
    impl EventPublisher for CapturingPublisher {
        async fn publish_storage_event(&self, event: StorageEvent) {
            self.0.lock().push(event);
        }
    }

    /// A volume the execution owns, and the FSAL that serves it.
    async fn owned_by(
        execution_id: ExecutionId,
        publisher: Arc<CapturingPublisher>,
    ) -> (VolumeId, AegisFSAL) {
        let mut volume = make_available_persistent_volume("alice");
        volume.ownership = VolumeOwnership::Execution { execution_id };
        let repo = Arc::new(InMemoryVolumeRepository::new());
        repo.save(&volume).await.unwrap();
        let fsal = AegisFSAL::new(
            Arc::new(NoopStorage),
            repo,
            Arc::new(RwLock::new(HashMap::new())),
            publisher,
        );
        (volume.id, fsal)
    }

    /// A path that climbs out of the volume is refused by the path
    /// sanitizer, and no directory is recorded as made (Gap 059-1).
    #[tokio::test]
    async fn an_executions_traversal_is_refused() {
        let execution_id = ExecutionId::new();
        let publisher = Arc::new(CapturingPublisher::default());
        let (volume_id, fsal) = owned_by(execution_id, publisher.clone()).await;

        let refused = fsal
            .create_directory(
                execution_id,
                volume_id,
                "/../../../etc/passwd",
                &FsalAccessPolicy::default(),
                None,
                None,
                None,
            )
            .await;
        assert!(
            matches!(refused, Err(FsalError::PathSanitization(_))),
            "{refused:?}"
        );
        assert!(publisher.0.lock().is_empty());
    }

    /// A directory an execution makes is recorded once, and names no node:
    /// the operation is local (Gap 059-3).
    #[tokio::test]
    async fn an_executions_mkdir_is_recorded_as_a_local_operation() {
        let execution_id = ExecutionId::new();
        let publisher = Arc::new(CapturingPublisher::default());
        let (volume_id, fsal) = owned_by(execution_id, publisher.clone()).await;

        fsal.create_directory(
            execution_id,
            volume_id,
            "/workspace/testdir",
            &FsalAccessPolicy::default(),
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let events = publisher.0.lock().clone();
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(
            matches!(
                &events[0],
                StorageEvent::FileCreated {
                    caller_node_id: None,
                    host_node_id: None,
                    ..
                }
            ),
            "{events:?}"
        );
    }

    /// A read outside the execution's policy is refused, and the refusal is
    /// recorded with its operation and path.
    #[tokio::test]
    async fn a_read_outside_the_policy_is_refused_and_recorded() {
        let execution_id = ExecutionId::new();
        let publisher = Arc::new(CapturingPublisher::default());
        let (volume_id, fsal) = owned_by(execution_id, publisher.clone()).await;
        let policy = FsalAccessPolicy {
            read: vec!["/allowed/**".to_string()],
            write: vec!["/allowed/**".to_string()],
        };

        let handle = AegisFileHandle::new(execution_id, volume_id, "/forbidden/secret.txt");
        let refused = fsal
            .read(&handle, "/forbidden/secret.txt", &policy, 0, 64)
            .await;
        assert!(
            matches!(refused, Err(FsalError::PolicyViolation(_))),
            "{refused:?}"
        );

        let events = publisher.0.lock().clone();
        assert!(
            events.iter().any(|event| matches!(
                event,
                StorageEvent::FilesystemPolicyViolation { operation, path, .. }
                    if operation == "read" && path == "/forbidden/secret.txt"
            )),
            "{events:?}"
        );
    }
}

/// A person's operations on their own volume (ITEM-177).
#[cfg(test)]
mod person_volume_tests {
    use super::tests::{make_available_persistent_volume, NoopStorage};
    use super::*;
    use crate::domain::events::StorageEvent;
    use crate::infrastructure::repositories::InMemoryVolumeRepository;
    use std::sync::Arc;

    /// Every storage event the FSAL publishes, in order.
    #[derive(Default)]
    struct CapturingPublisher(parking_lot::Mutex<Vec<StorageEvent>>);

    #[async_trait::async_trait]
    impl EventPublisher for CapturingPublisher {
        async fn publish_storage_event(&self, event: StorageEvent) {
            self.0.lock().push(event);
        }
    }

    async fn make_fsal_for_person(
        vol: &crate::domain::volume::Volume,
        publisher: Arc<CapturingPublisher>,
    ) -> AegisFSAL {
        use parking_lot::RwLock;
        use std::collections::HashMap;

        let repo = Arc::new(InMemoryVolumeRepository::new());
        repo.save(vol).await.unwrap();

        AegisFSAL::new(
            Arc::new(NoopStorage),
            repo as Arc<dyn crate::domain::repository::VolumeRepository>,
            Arc::new(RwLock::new(HashMap::new())),
            publisher,
        )
    }

    /// AEGIS ADR-079 SD2 (DEC-79 CLAUSE-722): a person's read, listing and
    /// mkdir on their own volume go through the FSAL, and each emits the
    /// storage event an execution's emits, naming the person in `user_id`
    /// with neither execution id set.
    #[tokio::test]
    async fn a_persons_read_listing_and_mkdir_emit_events_naming_the_person() {
        let vol = make_available_persistent_volume("alice");
        let publisher = Arc::new(CapturingPublisher::default());
        let fsal = make_fsal_for_person(&vol, publisher.clone()).await;
        let volume = fsal
            .authorize_for_user(&vol.tenant_id, "alice", &vol.id)
            .await
            .unwrap();

        fsal.read_for_user(&volume, "alice", "/notes/a.txt", 0, 16)
            .await
            .unwrap();
        fsal.readdir_for_user(&volume, "alice", "/notes")
            .await
            .unwrap();
        fsal.create_directory_for_user(&volume, "alice", "/notes/new")
            .await
            .unwrap();

        let events = publisher.0.lock().clone();
        assert_eq!(events.len(), 3, "{events:?}");
        for event in &events {
            let (execution_id, workflow_execution_id, user_id, volume_id) = match event {
                StorageEvent::FileRead {
                    execution_id,
                    workflow_execution_id,
                    user_id,
                    volume_id,
                    ..
                }
                | StorageEvent::DirectoryListed {
                    execution_id,
                    workflow_execution_id,
                    user_id,
                    volume_id,
                    ..
                }
                | StorageEvent::FileCreated {
                    execution_id,
                    workflow_execution_id,
                    user_id,
                    volume_id,
                    ..
                } => (execution_id, workflow_execution_id, user_id, volume_id),
                other => panic!("a person's operation emitted {other:?}"),
            };
            assert_eq!(user_id.as_deref(), Some("alice"), "{event:?}");
            assert!(
                execution_id.is_none() && workflow_execution_id.is_none(),
                "{event:?}"
            );
            assert_eq!(*volume_id, vol.id);
        }
        assert!(
            matches!(&events[0], StorageEvent::FileRead { path, .. } if path == "/notes/a.txt"),
            "{events:?}"
        );
        assert!(
            matches!(&events[1], StorageEvent::DirectoryListed { path, .. } if path == "/notes"),
            "{events:?}"
        );
        assert!(
            matches!(&events[2], StorageEvent::FileCreated { path, .. } if path == "/notes/new"),
            "{events:?}"
        );
    }

    /// A person's path is sanitized as an execution's is: a traversal is
    /// refused before storage is reached, and nothing is recorded as read.
    #[tokio::test]
    async fn a_persons_traversal_is_refused_and_emits_no_read() {
        let vol = make_available_persistent_volume("alice");
        let publisher = Arc::new(CapturingPublisher::default());
        let fsal = make_fsal_for_person(&vol, publisher.clone()).await;
        let volume = fsal
            .authorize_for_user(&vol.tenant_id, "alice", &vol.id)
            .await
            .unwrap();

        let refused = fsal
            .read_for_user(&volume, "alice", "../etc/passwd", 0, 16)
            .await;
        assert!(
            matches!(refused, Err(FsalError::PathSanitization(_))),
            "{refused:?}"
        );
        assert!(publisher.0.lock().is_empty());
    }

    /// ITEM-97: a folder is deleted with what it holds. Storage refuses to
    /// delete a folder as a file, the filer only when it is not empty, so
    /// trying the file first answered an error for every folder in use.
    #[tokio::test]
    async fn a_person_deletes_a_folder_with_what_it_holds() {
        use crate::infrastructure::storage::LocalHostStorageProvider;
        use std::collections::HashMap;

        let vol = make_available_persistent_volume("alice");
        let dir = tempfile::tempdir().unwrap();
        let repo = Arc::new(InMemoryVolumeRepository::new());
        repo.save(&vol).await.unwrap();
        let fsal = AegisFSAL::new(
            Arc::new(LocalHostStorageProvider::new(dir.path()).unwrap()),
            repo as Arc<dyn crate::domain::repository::VolumeRepository>,
            Arc::new(parking_lot::RwLock::new(HashMap::new())),
            Arc::new(CapturingPublisher::default()),
        );
        let volume = fsal
            .authorize_for_user(&vol.tenant_id, "alice", &vol.id)
            .await
            .unwrap();
        let routed = fsal.routed_own_path(&volume, "/letters");
        let letters = dir.path().join(routed.trim_start_matches('/'));
        std::fs::create_dir_all(letters.join("old")).unwrap();
        std::fs::write(letters.join("old/a.txt"), b"a").unwrap();
        std::fs::write(letters.join("b.txt"), b"b").unwrap();

        fsal.delete_for_user(&volume, "alice", "/letters/b.txt")
            .await
            .expect("a file is deleted");
        assert!(letters.join("old/a.txt").exists());
        fsal.delete_for_user(&volume, "alice", "/letters")
            .await
            .expect("a folder is deleted");
        assert!(!letters.exists());
    }

    /// AEGIS ADR-079 SD2 (DEC-79 CLAUSE-722): a person's write, move and
    /// delete on their own volume go through the FSAL as their reads do
    /// (ITEM-177), and each emits the storage event an execution's emits,
    /// naming the person in `user_id` with neither execution id set. A move
    /// is recorded at its target, as `rename` records an execution's.
    #[tokio::test]
    async fn a_persons_write_move_and_delete_emit_events_naming_the_person() {
        let vol = make_available_persistent_volume("alice");
        let publisher = Arc::new(CapturingPublisher::default());
        let fsal = make_fsal_for_person(&vol, publisher.clone()).await;
        let volume = fsal
            .authorize_for_user(&vol.tenant_id, "alice", &vol.id)
            .await
            .unwrap();

        let data = b"hello";
        let admission = fsal
            .admit_user_write(
                &volume,
                &fsal.routed_own_path(&volume, "/notes/a.txt"),
                data.len() as u64,
            )
            .await
            .unwrap();
        fsal.write_for_user(&volume, "alice", "/notes/a.txt", data, &admission)
            .await
            .unwrap();
        fsal.rename_for_user(&volume, "alice", "/notes/a.txt", "/notes/b.txt")
            .await
            .unwrap();
        fsal.delete_for_user(&volume, "alice", "/notes/b.txt")
            .await
            .unwrap();

        let events = publisher.0.lock().clone();
        assert_eq!(events.len(), 3, "{events:?}");
        for event in &events {
            let (execution_id, workflow_execution_id, user_id, volume_id) = match event {
                StorageEvent::FileWritten {
                    execution_id,
                    workflow_execution_id,
                    user_id,
                    volume_id,
                    ..
                }
                | StorageEvent::FileCreated {
                    execution_id,
                    workflow_execution_id,
                    user_id,
                    volume_id,
                    ..
                }
                | StorageEvent::FileDeleted {
                    execution_id,
                    workflow_execution_id,
                    user_id,
                    volume_id,
                    ..
                } => (execution_id, workflow_execution_id, user_id, volume_id),
                other => panic!("a person's operation emitted {other:?}"),
            };
            assert_eq!(user_id.as_deref(), Some("alice"), "{event:?}");
            assert!(
                execution_id.is_none() && workflow_execution_id.is_none(),
                "{event:?}"
            );
            assert_eq!(*volume_id, vol.id);
        }
        assert!(
            matches!(
                &events[0],
                StorageEvent::FileWritten { path, bytes_written: 5, .. } if path == "/notes/a.txt"
            ),
            "{events:?}"
        );
        assert!(
            matches!(&events[1], StorageEvent::FileCreated { path, .. } if path == "/notes/b.txt"),
            "{events:?}"
        );
        assert!(
            matches!(&events[2], StorageEvent::FileDeleted { path, .. } if path == "/notes/b.txt"),
            "{events:?}"
        );
    }

    /// A person's write past their volume's quota is refused (ITEM-87), and
    /// the `QuotaExceeded` it records names the person: the event has an
    /// owner, so the storage-event store (migration 111: exactly one owner)
    /// keeps it rather than refusing it.
    #[tokio::test]
    async fn a_persons_write_past_the_quota_is_refused_naming_the_person() {
        let vol = make_available_persistent_volume("alice");
        let publisher = Arc::new(CapturingPublisher::default());
        let fsal = make_fsal_for_person(&vol, publisher.clone()).await;
        let volume = fsal
            .authorize_for_user(&vol.tenant_id, "alice", &vol.id)
            .await
            .unwrap();

        let refused = fsal
            .admit_user_write(
                &volume,
                &fsal.routed_own_path(&volume, "/big.bin"),
                vol.size_limit_bytes + 1,
            )
            .await;
        assert!(
            matches!(refused, Err(FsalError::QuotaExceeded { .. })),
            "{refused:?}"
        );

        let events = publisher.0.lock().clone();
        assert_eq!(events.len(), 1, "{events:?}");
        match &events[0] {
            StorageEvent::QuotaExceeded {
                execution_id,
                workflow_execution_id,
                user_id,
                volume_id,
                ..
            } => {
                assert_eq!(user_id.as_deref(), Some("alice"));
                assert!(execution_id.is_none() && workflow_execution_id.is_none());
                assert_eq!(*volume_id, vol.id);
            }
            other => panic!("a refused write emitted {other:?}"),
        }
    }
}

/// Storage events record the transport an operation arrived over (AEGIS
/// ADR-107 D8 and Implementation Layer 1; DEC-107 CLAUSE-883;
/// aegis-architecture ITEM-10).
#[cfg(test)]
mod transport_tests {
    use super::tests::{make_available_persistent_volume, NoopStorage};
    use super::*;
    use crate::domain::events::{StorageEvent, TransportType};
    use crate::infrastructure::repositories::InMemoryVolumeRepository;
    use std::sync::Arc;

    /// Every storage event the FSAL publishes, in order.
    #[derive(Default)]
    struct CapturingPublisher(parking_lot::Mutex<Vec<StorageEvent>>);

    #[async_trait::async_trait]
    impl EventPublisher for CapturingPublisher {
        async fn publish_storage_event(&self, event: StorageEvent) {
            self.0.lock().push(event);
        }
    }

    /// A frontend's view of the FSAL names its transport on every event of
    /// an operation that arrived through it, taken or refused. The FSAL
    /// itself, which tools and a person's own operations use, names none.
    /// The policy and its refusals are the same on every view.
    #[tokio::test]
    async fn an_operation_is_audited_with_the_transport_it_arrived_over() {
        use crate::application::nfs_gateway::{NfsVolumeRegistry, VolumeRegistration};
        use parking_lot::RwLock;
        use std::collections::HashMap;

        let volume = make_available_persistent_volume("alice");
        let repo = Arc::new(InMemoryVolumeRepository::new());
        repo.save(&volume).await.unwrap();
        let execution = ExecutionId::new();
        let policy = FsalAccessPolicy {
            read: vec!["/data/**".to_string()],
            write: Vec::new(),
        };
        let registry = NfsVolumeRegistry::new();
        registry.register(VolumeRegistration {
            volume_id: volume.id,
            execution_id: execution,
            workflow_execution_id: None,
            run_repository: None,
            container_uid: 1000,
            container_gid: 1000,
            policy: policy.clone(),
            mount_point: std::path::PathBuf::from("/workspace"),
            remote_path: String::new(),
        });
        let publisher = Arc::new(CapturingPublisher::default());
        let fsal = AegisFSAL::new(
            Arc::new(NoopStorage),
            repo as Arc<dyn crate::domain::repository::VolumeRepository>,
            Arc::new(RwLock::new(HashMap::new())),
            publisher.clone(),
        )
        .with_volume_context_lookup(Arc::new(registry));
        let fuse = fsal.for_transport(TransportType::Fuse);
        let nfs = fsal.for_transport(TransportType::Nfs);

        let inside = AegisFileHandle::new(execution, volume.id, "/data/a.txt");
        let outside = AegisFileHandle::new(execution, volume.id, "/secret/b.txt");
        let escape = AegisFileHandle::new(execution, volume.id, "/../../etc/passwd");

        // Over FUSE: a read inside the policy is taken; a read outside it, a
        // write the policy names no path for, and a traversal are refused.
        fuse.read(&inside, "/data/a.txt", &policy, 0, 16)
            .await
            .expect("a read inside the policy was refused over FUSE");
        let refused = fuse.read(&outside, "/secret/b.txt", &policy, 0, 16).await;
        assert!(
            matches!(refused, Err(FsalError::PolicyViolation(_))),
            "a read outside the policy was taken over FUSE: {refused:?}"
        );
        let refused = fuse.write(&inside, "/data/a.txt", &policy, 0, b"no").await;
        assert!(
            matches!(refused, Err(FsalError::PolicyViolation(_))),
            "a write the policy names no path for was taken over FUSE: {refused:?}"
        );
        let refused = fuse
            .read(&escape, "/../../etc/passwd", &policy, 0, 16)
            .await;
        assert!(refused.is_err(), "a traversal was taken over FUSE");

        // The same read over NFS, and through the FSAL with no transport.
        nfs.read(&inside, "/data/a.txt", &policy, 0, 16)
            .await
            .expect("a read inside the policy was refused over NFS");
        fsal.read(&inside, "/data/a.txt", &policy, 0, 16)
            .await
            .expect("a read inside the policy was refused");

        let events = publisher.0.lock().clone();
        let seen: Vec<(&str, Option<TransportType>)> = events
            .iter()
            .map(|event| {
                let kind = match event {
                    StorageEvent::FileRead { .. } => "read",
                    StorageEvent::FilesystemPolicyViolation { .. } => "refused",
                    _ => "other",
                };
                (kind, event.transport())
            })
            .collect();
        assert_eq!(
            seen,
            vec![
                ("read", Some(TransportType::Fuse)),
                ("refused", Some(TransportType::Fuse)),
                ("refused", Some(TransportType::Fuse)),
                ("read", Some(TransportType::Nfs)),
                ("read", None),
            ],
            "{events:?}"
        );
        assert!(
            matches!(
                &events[1],
                StorageEvent::FilesystemPolicyViolation {
                    operation,
                    path,
                    transport: Some(TransportType::Fuse),
                    ..
                } if operation == "read" && path == "/secret/b.txt"
            ),
            "{events:?}"
        );
        assert!(
            matches!(
                &events[2],
                StorageEvent::FilesystemPolicyViolation { operation, .. } if operation == "write"
            ),
            "{events:?}"
        );
    }

    /// The transport is part of the serialized event, and an event written
    /// before the field existed reads back with none.
    #[test]
    fn the_transport_is_serialized_with_the_event_and_optional_in_it() {
        let event = StorageEvent::FileClosed {
            execution_id: Some(ExecutionId::new()),
            workflow_execution_id: None,
            volume_id: VolumeId::new(),
            path: "/data/a.txt".to_string(),
            closed_at: chrono::Utc::now(),
            caller_node_id: None,
            host_node_id: None,
            transport: Some(TransportType::Fuse),
        };
        let mut json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["FileClosed"]["transport"], "fuse", "{json}");
        let read: StorageEvent = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(read.transport(), Some(TransportType::Fuse));

        json["FileClosed"]
            .as_object_mut()
            .unwrap()
            .remove("transport");
        let older: StorageEvent = serde_json::from_value(json).unwrap();
        assert_eq!(older.transport(), None);

        assert_eq!(serde_json::to_value(TransportType::Nfs).unwrap(), "nfs");
        assert_eq!(
            serde_json::to_value(TransportType::VirtioFs).unwrap(),
            "virtio_fs"
        );
    }
}

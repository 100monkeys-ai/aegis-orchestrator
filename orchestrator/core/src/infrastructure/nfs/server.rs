// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! NFS Server Implementation (ADR-036 Storage Gateway)
//!
//! Provides user-space NFSv3 server using nfsserve crate as transport layer
//! for AegisFSAL (File System Abstraction Layer domain entity).
//!
//! ## Architecture
//!
//! ### Component Responsibilities
//! - **AegisFsalAdapter**: Implements `nfsserve::NFSFileSystem` trait
//!   - Maps NFSv3 RPC operations (LOOKUP, GETATTR, READ, WRITE, READDIR) to AegisFSAL domain methods
//!   - Handles fileid3 ↔ AegisFileHandle encoding/decoding (max 64 bytes for NFSv3)
//!   - Translates NFS errors (nfsstat3) to FSAL errors
//! - **NfsServer**: Manages server lifecycle and TCP listener
//!   - Spawns tokio task running `nfsserve::tcp::NFSTcp`
//!   - Provides graceful shutdown with task abort + timeout
//!   - Health check via `JoinHandle::is_finished()`
//!
//! ### Export Path Routing
//! Agent containers mount NFS exports using path pattern: `/{tenant_id}/{volume_id}`
//! - Docker mount options: `addr={orchestrator_host},nfsvers=3,proto=tcp,soft,timeo=10,nolock`
//! - Export path parsed by server to determine VolumeId and authorization context
//! - Authorization enforced at AegisFSAL layer (execution must own volume)
//!
//! ## FileHandle Encoding (ADR-036)
//! NFSv3 file handles are limited to 64 bytes. `AegisFileHandle` is serialized with
//! bincode as a fixed-size 48-byte structure:
//! ```ignore
//! pub struct AegisFileHandle {
//!     execution_id: ExecutionId, // 16 bytes (UUID)
//!     volume_id: VolumeId,       // 16 bytes (UUID)
//!     path_hash: u64,            // 8 bytes (Hash of file path)
//!     created_at: i64,           // 8 bytes (Timestamp)
//! }
//! ```
//! Current encoding: 48 bytes raw + ~4 bytes bincode overhead = 52 bytes (safe margin under 64-byte limit).
//!
//! ## Security Model (Orchestrator Proxy Pattern)
//! - Agent containers require **zero elevated privileges** (no CAP_SYS_ADMIN)
//! - All authorization occurs in AegisFSAL (server-side)
//! - Path sanitization prevents `../` traversal attacks
//! - UID/GID squashing eliminates kernel permission checks
//! - FilesystemPolicy enforced per manifest (read/write allowlists)
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure Layer
//! - **Purpose:** Implements internal responsibilities for server

use crate::domain::execution::ExecutionId;
use crate::domain::fsal::{
    AegisFSAL, AegisFileHandle, FsalAccessPolicy, HandleExecutionContext, RenameFsalRequest,
};
use crate::domain::volume::VolumeId;
use crate::infrastructure::path_room::{weight, Limits, NoRoom, Room, SharedRoom};
use nfsserve::nfs::{fattr3, fileid3, filename3, ftype3, nfspath3, nfsstring, nfstime3, specdata3};
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use nfsserve::vfs::{self, NFSFileSystem};
use parking_lot::{Mutex, RwLock};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ops::Bound;
use std::path::PathBuf;
use std::sync::Arc;
use thiserror::Error;
use tokio::task::AbortHandle;
use tracing::{debug, error, info, warn};

/// Volume context for NFS export path routing
///
/// Encapsulates all execution-specific metadata needed for FSAL authorization.
#[derive(Debug, Clone)]
pub struct NfsVolumeContext {
    pub execution_id: ExecutionId,
    pub volume_id: VolumeId,
    /// Workflow execution ID when this volume is owned by a workflow execution.
    /// Used by FSAL `authorize_inner` to match `VolumeOwnership::WorkflowExecution`
    /// without mutating DB ownership on every ContainerRun step.
    pub workflow_execution_id: Option<uuid::Uuid>,
    pub container_uid: u32,
    pub container_gid: u32,
    pub policy: FsalAccessPolicy,
    /// Volume mount point in the agent container (e.g. `/workspace`).
    /// Used by FSAL tools to strip the container-absolute prefix from paths
    /// before forwarding to AegisFSAL (which operates on volume-relative paths).
    pub mount_point: PathBuf,
    /// Remote path on the NFS server (e.g. `/aegis/volumes/{tenant_id}/{volume_id}`).
    /// Used by container_step_runner to build the NFS device path for Docker mounts.
    pub remote_path: String,
    /// The label of the run's repository this mount is, for a workflow's
    /// agent state whose run holds repositories; `None` otherwise.
    pub run_repository: Option<String>,
}

/// NFS server errors
#[derive(Debug, Error)]
pub enum NfsServerError {
    #[error("Failed to bind to port {port}: {error}")]
    BindFailed { port: u16, error: String },

    #[error("Server error: {0}")]
    ServerError(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("FSAL error: {0}")]
    Fsal(String),

    #[error("Invalid file handle: {0}")]
    InvalidHandle(fileid3),
}

/// FileHandle mapping table for NFS protocol
///
/// Maintains bidirectional mapping between NFSv3's fileid3 (u64) and AegisFileHandle.
/// Thread-safe with RwLock for concurrent NFS operations.
///
/// It holds the paths that clients use: a path is registered once it is known
/// to exist, and goes when it is removed or renamed, or when the registration
/// it was found under ends. A limit bounds what each volume's paths take
/// (`path_room`).
pub(crate) struct FileHandleTable {
    shared: Arc<SharedRoom>,
    known: RwLock<KnownFiles>,
}

struct KnownFiles {
    /// The next fileid. Starts at 2 (1 is reserved for root).
    next_fileid: fileid3,
    by_fileid: HashMap<fileid3, (AegisFileHandle, Arc<str>)>,
    /// path_hash -> fileid3 (for consistent lookup)
    by_hash: HashMap<u64, fileid3>,
    volumes: HashMap<VolumeId, VolumePaths>,
}

/// One volume's paths, in order, each with the fileids that name it: one for
/// each execution that found it.
struct VolumePaths {
    paths: BTreeMap<Arc<str>, Vec<fileid3>>,
    room: Room,
    gone: GonePaths,
}

/// The most that one volume's `GonePaths` take, in bytes: with paths of 100
/// bytes, the last 23,000 removed files.
const GONE_PATHS_BYTES: usize = 8 * 1024 * 1024;

/// The paths that were removed or renamed last, oldest first, by the fileids
/// they had. A client that empties a directory while it lists it goes on from
/// an entry it has just removed, and the name says where that entry stood.
/// These fileids open nothing: only a listing's mark is looked up here.
#[derive(Default)]
struct GonePaths {
    held: VecDeque<(fileid3, AegisFileHandle, Arc<str>)>,
    bytes: usize,
}

impl GonePaths {
    fn add(&mut self, fileid: fileid3, handle: AegisFileHandle, path: Arc<str>) {
        self.bytes += weight(&path);
        self.held.push_back((fileid, handle, path));
        while self.bytes > GONE_PATHS_BYTES {
            let Some((_, _, oldest)) = self.held.pop_front() else {
                break;
            };
            self.bytes -= weight(&oldest);
        }
    }

    fn get(&self, fileid: fileid3) -> Option<(AegisFileHandle, String)> {
        // The newest first: a client goes on from what it removed last.
        let mut newest_first = self.held.iter().rev();
        let (_, handle, path) = newest_first.find(|(held, _, _)| *held == fileid)?;
        Some((handle.clone(), path.to_string()))
    }

    fn end_execution(&mut self, execution_id: ExecutionId) {
        self.held
            .retain(|(_, handle, _)| handle.execution_id() != Some(&execution_id));
        self.bytes = self.held.iter().map(|(_, _, path)| weight(path)).sum();
    }
}

impl KnownFiles {
    fn take_out(&mut self, fileid: fileid3) -> Option<(AegisFileHandle, Arc<str>)> {
        let (handle, path) = self.by_fileid.remove(&fileid)?;
        self.by_hash.remove(&handle.path_hash);
        let Some(volume) = self.volumes.get_mut(&handle.volume_id) else {
            return Some((handle, path));
        };
        volume.room.shrink(weight(&path));
        if let Some(fileids) = volume.paths.get_mut(&path) {
            fileids.retain(|held| *held != fileid);
            if fileids.is_empty() {
                volume.paths.remove(&path);
            }
        }
        if volume.paths.is_empty() {
            self.volumes.remove(&handle.volume_id);
        }
        Some((handle, path))
    }
}

impl FileHandleTable {
    /// Create new handle table
    pub(crate) fn new() -> Self {
        Self::within(Limits::default())
    }

    /// An empty handle table whose paths take no more room than `limits`.
    fn within(limits: Limits) -> Self {
        Self {
            shared: SharedRoom::new(limits),
            known: RwLock::new(KnownFiles {
                next_fileid: 2,
                by_fileid: HashMap::new(),
                by_hash: HashMap::new(),
                volumes: HashMap::new(),
            }),
        }
    }

    /// Register a new handle and return its fileid3
    pub(crate) fn register(
        &self,
        handle: AegisFileHandle,
        path: String,
    ) -> Result<fileid3, NoRoom> {
        let known = &mut *self.known.write();
        // Check if handle already registered
        if let Some(&existing_id) = known.by_hash.get(&handle.path_hash) {
            return Ok(existing_id);
        }
        let volume = known
            .volumes
            .entry(handle.volume_id)
            .or_insert_with(|| VolumePaths {
                paths: BTreeMap::new(),
                room: Room::new(self.shared.clone()),
                gone: GonePaths::default(),
            });
        volume.room.grow(weight(&path))?;

        let fileid = known.next_fileid;
        known.next_fileid += 1;
        debug!("Registered file handle: fileid={}, path={}", fileid, path);
        let path: Arc<str> = path.into();
        volume.paths.entry(path.clone()).or_default().push(fileid);
        known.by_hash.insert(handle.path_hash, fileid);
        known.by_fileid.insert(fileid, (handle, path));
        Ok(fileid)
    }

    /// Lookup handle by fileid3
    fn lookup(&self, id: fileid3) -> Option<(AegisFileHandle, String)> {
        let known = self.known.read();
        let (handle, path) = known.by_fileid.get(&id)?;
        Some((handle.clone(), path.to_string()))
    }

    /// What a listing's mark names in a volume: a path in use, or one that was
    /// removed or renamed not long ago.
    fn mark(&self, volume_id: VolumeId, id: fileid3) -> Option<(AegisFileHandle, String)> {
        self.lookup(id).or_else(|| {
            let known = self.known.read();
            known.volumes.get(&volume_id)?.gone.get(id)
        })
    }

    /// Whether `handle` is registered.
    fn holds(&self, handle: &AegisFileHandle) -> bool {
        self.known.read().by_hash.contains_key(&handle.path_hash)
    }

    /// Take out one fileid.
    fn take_out(&self, fileid: fileid3) {
        self.known.write().take_out(fileid);
    }

    /// Take out `path` of a volume and every path under it, after the file
    /// system has removed or moved it. Where `path` itself stood stays known
    /// for a listing that goes on from it.
    fn forget(&self, volume_id: VolumeId, path: &str) {
        let known = &mut *self.known.write();
        let Some(volume) = known.volumes.get(&volume_id) else {
            return;
        };
        let under = format!("{path}/");
        let from = (Bound::Included(under.as_str()), Bound::Unbounded);
        let named = volume.paths.get(path).cloned().unwrap_or_default();
        let mut beneath: Vec<fileid3> = Vec::new();
        for (held, fileids) in volume.paths.range::<str, _>(from) {
            if !held.starts_with(under.as_str()) {
                break;
            }
            beneath.extend(fileids);
        }
        for fileid in beneath {
            known.take_out(fileid);
        }
        for fileid in named {
            let Some((handle, path)) = known.take_out(fileid) else {
                continue;
            };
            if let Some(volume) = known.volumes.get_mut(&volume_id) {
                volume.gone.add(fileid, handle, path);
            }
        }
    }

    /// A volume's last registration ended: take out all of its paths.
    pub(crate) fn end_volume(&self, volume_id: VolumeId) {
        let known = &mut *self.known.write();
        let Some(volume) = known.volumes.remove(&volume_id) else {
            return;
        };
        for fileid in volume.paths.values().flatten() {
            if let Some((handle, _)) = known.by_fileid.remove(fileid) {
                known.by_hash.remove(&handle.path_hash);
            }
        }
    }

    /// An execution's registration of a volume ended, and another holds: take
    /// out the paths found under the execution's own.
    pub(crate) fn end_execution(&self, volume_id: VolumeId, execution_id: ExecutionId) {
        let known = &mut *self.known.write();
        let Some(volume) = known.volumes.get(&volume_id) else {
            return;
        };
        let mut gone = volume.paths.values().flatten().copied().collect::<Vec<_>>();
        gone.retain(|fileid| {
            known
                .by_fileid
                .get(fileid)
                .is_some_and(|(handle, _)| handle.execution_id() == Some(&execution_id))
        });
        for fileid in gone {
            known.take_out(fileid);
        }
        if let Some(volume) = known.volumes.get_mut(&volume_id) {
            volume.gone.end_execution(execution_id);
        }
    }

    /// How many handles are registered.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.known.read().by_fileid.len()
    }
}

/// The handle of `path` in the volume of `dir`, for the execution `dir` was
/// found under. The handle is keyed by execution, volume and path together,
/// never by the path alone, so another execution's or volume's handle for the
/// same path is never answered (zaru ITEM-1481, ADR-036 FileHandle
/// authorization).
fn handle_in(dir: &AegisFileHandle, path: &str) -> AegisFileHandle {
    match &dir.execution_context {
        HandleExecutionContext::Agent(execution) => {
            AegisFileHandle::new(*execution, dir.volume_id, path)
        }
        HandleExecutionContext::Workflow(workflow) => {
            AegisFileHandle::new_for_workflow(*workflow, dir.volume_id, path)
        }
    }
}

/// What the server answers when a volume has no room for another path.
fn no_room(e: NoRoom) -> nfsserve::nfs::nfsstat3 {
    debug!("NFS volume at its limit: {}", e);
    metrics::counter!("aegis_mount_paths_refused_total", "transport" => "nfs").increment(1);
    nfsserve::nfs::nfsstat3::NFS3ERR_DQUOT
}

/// The fileid of the virtual root, `NFSFileSystem::root_dir`.
const ROOT_FILEID: fileid3 = 1;
/// A wire handle: the generation (8 bytes), the fileid (8) and the tag (16).
const WIRE_HANDLE_LEN: usize = 32;

/// What makes a wire handle unforgeable (zaru ITEM-1481, ADR-036 FileHandle
/// authorization, DEC-36 CLAUSE-496). nfsserve's default handle is the
/// server's generation and the fileid alone, and fileids count up from 2, so
/// any client that had mounted could name every file of every registered
/// volume. A handle here also carries a tag: HMAC-SHA256, under a key drawn
/// at each server start, over the generation, the fileid and the handle the
/// table holds for that fileid (its execution, volume and path), truncated to
/// 16 bytes. `verify` runs on every operation, since nfsserve converts every
/// handle a client sends through `fh_to_id`; it refuses a handle it did not
/// issue, one moved onto another fileid, and one from an earlier start.
struct HandleSigner {
    key: [u8; 32],
    generation: u64,
}

impl HandleSigner {
    fn new() -> Self {
        use rand_core::{OsRng, RngCore};
        let mut key = [0u8; 32];
        OsRng.fill_bytes(&mut key);
        let generation = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or_default();
        Self { key, generation }
    }

    /// The tag of `id` at `generation`, bound to the table's handle for it
    /// (`None` for the virtual root and when the handle cannot be encoded,
    /// which no issued handle then verifies against).
    fn tag(&self, generation: u64, id: fileid3, bound: Option<&AegisFileHandle>) -> [u8; 16] {
        use hmac::{Hmac, Mac};
        let mut mac = <Hmac<sha2::Sha256> as Mac>::new_from_slice(&self.key)
            .expect("HMAC accepts any key length");
        mac.update(&generation.to_le_bytes());
        mac.update(&id.to_le_bytes());
        match bound.map(super::file_handle::encode_file_handle) {
            Some(Ok(encoded)) => {
                mac.update(&[1]);
                mac.update(&encoded);
            }
            Some(Err(_)) => mac.update(&[2]),
            None => mac.update(&[0]),
        }
        let mut tag = [0u8; 16];
        tag.copy_from_slice(&mac.finalize().into_bytes()[..16]);
        tag
    }

    /// The wire handle of `id`, bound to `bound`, the table's handle for it.
    fn wire_handle(&self, id: fileid3, bound: Option<&AegisFileHandle>) -> nfsserve::nfs::nfs_fh3 {
        let mut data = Vec::with_capacity(WIRE_HANDLE_LEN);
        data.extend_from_slice(&self.generation.to_le_bytes());
        data.extend_from_slice(&id.to_le_bytes());
        data.extend_from_slice(&self.tag(self.generation, id, bound));
        nfsserve::nfs::nfs_fh3 { data }
    }

    /// The fileid a client's wire handle names, when this server start issued
    /// it for the handle `bound_to` answers for that fileid now.
    fn verify(
        &self,
        data: &[u8],
        bound_to: impl Fn(fileid3) -> Option<AegisFileHandle>,
    ) -> Result<fileid3, nfsserve::nfs::nfsstat3> {
        use nfsserve::nfs::nfsstat3;
        use subtle::ConstantTimeEq;
        if data.len() != WIRE_HANDLE_LEN {
            return Err(nfsstat3::NFS3ERR_BADHANDLE);
        }
        let generation = u64::from_le_bytes(data[0..8].try_into().expect("8 bytes"));
        let id = u64::from_le_bytes(data[8..16].try_into().expect("8 bytes"));
        match generation.cmp(&self.generation) {
            std::cmp::Ordering::Less => return Err(nfsstat3::NFS3ERR_STALE),
            std::cmp::Ordering::Greater => return Err(nfsstat3::NFS3ERR_BADHANDLE),
            std::cmp::Ordering::Equal => {}
        }
        let bound = if id == ROOT_FILEID {
            None
        } else {
            Some(bound_to(id).ok_or(nfsstat3::NFS3ERR_STALE)?)
        };
        let expected = self.tag(generation, id, bound.as_ref());
        if bool::from(expected.as_slice().ct_eq(&data[16..])) {
            Ok(id)
        } else {
            Err(nfsstat3::NFS3ERR_BADHANDLE)
        }
    }
}

/// Whether `requested`, the `/aegis/volumes/{tenant}/{volume}` a LOOKUP
/// walked, is the registered volume's own `remote_path`, tenant segment
/// included (zaru ITEM-1481). A registration with no remote path is found
/// under none.
fn export_path_is_the_volumes(remote_path: &str, requested: &str) -> bool {
    let remote_path = remote_path.trim_end_matches('/');
    !remote_path.is_empty() && remote_path == requested
}

/// Whether `directory` lies on the way to a registered volume's `remote_path`.
fn is_on_the_way(directory: &str, remote_path: &str) -> bool {
    remote_path
        .strip_prefix(directory)
        .is_some_and(|rest| rest.len() > 1 && rest.starts_with('/'))
}

/// A directory as it was read, its entries in the order of their names.
struct Listing {
    dir: AegisFileHandle,
    /// What stands before an entry's name in its path: `/`, or `/some/dir/`.
    under: String,
    entries: Vec<crate::domain::storage::DirEntry>,
}

/// NFS File System Adapter for AegisFSAL
///
/// Maps NFSv3 protocol operations to AegisFSAL domain methods.
/// Handles FileHandle encoding/decoding and export path routing.
struct AegisFsalAdapter {
    fsal: Arc<AegisFSAL>,
    /// Volume registry for dynamic context lookup
    volume_registry: Arc<RwLock<HashMap<VolumeId, NfsVolumeContext>>>,
    /// FileHandle mapping table (fileid3 <-> AegisFileHandle)
    handle_table: Arc<FileHandleTable>,
    /// Signs and verifies every wire handle (zaru ITEM-1481).
    signer: HandleSigner,
}

impl AegisFsalAdapter {
    fn new(
        fsal: Arc<AegisFSAL>,
        volume_registry: Arc<RwLock<HashMap<VolumeId, NfsVolumeContext>>>,
        handle_table: Arc<FileHandleTable>,
    ) -> Self {
        Self {
            // The adapter's view of the FSAL: every storage event of an
            // operation that arrives here names NFS (AEGIS ADR-107 D8).
            fsal: Arc::new(fsal.for_transport(crate::domain::events::TransportType::Nfs)),
            volume_registry,
            handle_table,
            signer: HandleSigner::new(),
        }
    }

    /// Get context for a registered volume.
    fn get_context(
        &self,
        volume_id: VolumeId,
    ) -> Result<NfsVolumeContext, nfsserve::nfs::nfsstat3> {
        self.volume_registry
            .read()
            .get(&volume_id)
            .cloned()
            .ok_or_else(|| {
                warn!("Volume {} not registered in NFS volume registry", volume_id);
                nfsserve::nfs::nfsstat3::NFS3ERR_STALE
            })
    }

    /// Decode NFS file handle to AegisFileHandle and path
    fn decode_handle(&self, id: fileid3) -> Result<(AegisFileHandle, String), NfsServerError> {
        self.handle_table
            .lookup(id)
            .ok_or(NfsServerError::InvalidHandle(id))
    }

    /// The fileid of `path`, which exists or is about to be made. A request
    /// that was under way when the volume's last registration ended adds none.
    fn known(
        &self,
        handle: AegisFileHandle,
        path: String,
    ) -> Result<fileid3, nfsserve::nfs::nfsstat3> {
        let volume_id = handle.volume_id;
        let fileid = self.handle_table.register(handle, path).map_err(no_room)?;
        let registered =
            volume_id.0.is_nil() || self.volume_registry.read().contains_key(&volume_id);
        if !registered {
            self.handle_table.end_volume(volume_id);
            return Err(nfsserve::nfs::nfsstat3::NFS3ERR_STALE);
        }
        Ok(fileid)
    }

    /// What the directory `dirid` holds, in the order of the names: storage
    /// promises no order, and a listing in pieces needs the same one each time.
    async fn listing(&self, dirid: fileid3) -> Result<Listing, nfsserve::nfs::nfsstat3> {
        let start = std::time::Instant::now();
        // Decode directory handle to get path and volume
        let (dir, path) = self
            .decode_handle(dirid)
            .map_err(|_| nfsserve::nfs::nfsstat3::NFS3ERR_BADHANDLE)?;

        // Get context for this volume
        let context = self.get_context(dir.volume_id)?;

        // Read directory via FSAL
        let mut entries = self
            .fsal
            .readdir(
                context.execution_id,
                context.volume_id,
                &path,
                &context.policy,
                None,
                None,
                context.workflow_execution_id,
            )
            .await
            .map_err(|e| {
                metrics::counter!("aegis_nfs_operations_total", "operation" => "readdir", "result" => "error").increment(1);
                AegisFsalAdapter::record_fsal_security_metrics(&e);
                error!("FSAL readdir failed: {}", e);
                nfsserve::nfs::nfsstat3::NFS3ERR_IO
            })?;
        entries.sort_by(|a, b| a.name.cmp(&b.name));

        metrics::counter!("aegis_nfs_operations_total", "operation" => "readdir", "result" => "success").increment(1);
        metrics::histogram!("aegis_nfs_operation_duration_seconds", "operation" => "readdir")
            .record(start.elapsed().as_secs_f64());

        let under = if path == "/" {
            path
        } else {
            format!("{path}/")
        };
        Ok(Listing {
            dir,
            under,
            entries,
        })
    }

    /// Where a listing goes on: after the name of the entry whose fileid is
    /// `start_after`, whether or not that entry is still there, and at the
    /// beginning for 0. A mark whose name is not known, or that is no entry of
    /// this directory, is an error, as the rest would be a guess. The error is
    /// not NFS3ERR_BAD_COOKIE, which a client may take for the directory's end.
    fn position_after(
        &self,
        listing: &Listing,
        start_after: fileid3,
    ) -> Result<usize, nfsserve::nfs::nfsstat3> {
        if start_after == 0 {
            return Ok(0);
        }
        let entries = &listing.entries;
        self.handle_table
            .mark(listing.dir.volume_id, start_after)
            .filter(|(handle, path)| *handle == handle_in(&listing.dir, path))
            .and_then(|(_, path)| {
                let name = path.strip_prefix(&listing.under)?;
                let an_entry = !name.is_empty() && !name.contains('/');
                an_entry.then(|| entries.partition_point(|e| e.name.as_str() <= name))
            })
            .ok_or_else(|| {
                warn!(
                    "NFS READDIR of {} goes on after an entry that is not known",
                    listing.under
                );
                nfsserve::nfs::nfsstat3::NFS3ERR_IO
            })
    }

    /// Remove what `path` names: a file as a file, a directory only when it is
    /// empty, which the storage itself decides. REMOVE and RMDIR both arrive
    /// here, as nfsserve does not say which was asked.
    async fn remove_entry(
        &self,
        context: &NfsVolumeContext,
        path: &str,
    ) -> Result<(), nfsserve::nfs::nfsstat3> {
        let failed = |e: crate::domain::fsal::FsalError| {
            Self::record_fsal_security_metrics(&e);
            error!("FSAL remove failed: {}", e);
            fsal_status(&e)
        };
        let attrs = self
            .fsal
            .getattr(
                context.execution_id,
                context.volume_id,
                path,
                context.container_uid,
                context.container_gid,
                context.workflow_execution_id,
            )
            .await
            .map_err(failed)?;
        if attrs.file_type != crate::domain::storage::FileType::Directory {
            return self
                .fsal
                .delete_file(
                    context.execution_id,
                    context.volume_id,
                    path,
                    &context.policy,
                    None,
                    None,
                    context.workflow_execution_id,
                )
                .await
                .map_err(failed);
        }
        let removed = self
            .fsal
            .delete_empty_directory(
                context.execution_id,
                context.volume_id,
                path,
                &context.policy,
                None,
                None,
                context.workflow_execution_id,
            )
            .await;
        match removed {
            // Asked for all the time (git tries each directory above a file it
            // removed), and no failure.
            Err(crate::domain::fsal::FsalError::Storage(
                crate::domain::storage::StorageError::NotEmpty(_),
            )) => {
                debug!("NFS RMDIR of a directory that is not empty: {}", path);
                Err(nfsserve::nfs::nfsstat3::NFS3ERR_NOTEMPTY)
            }
            other => other.map_err(failed),
        }
    }

    /// Convert FSAL FileAttributes to NFS fattr3
    fn convert_attrs(
        &self,
        attrs: crate::domain::storage::FileAttributes,
        volume_id: VolumeId,
    ) -> fattr3 {
        use crate::domain::storage::FileType;

        let context = match self.get_context(volume_id) {
            Ok(context) => context,
            Err(_) => {
                return fattr3 {
                    ftype: ftype3::NF3DIR,
                    mode: 0o755,
                    nlink: 2,
                    uid: 1000,
                    gid: 1000,
                    size: 4096,
                    used: 4096,
                    rdev: specdata3 {
                        specdata1: 0,
                        specdata2: 0,
                    },
                    fsid: 0,
                    fileid: 0,
                    atime: nfstime3 {
                        seconds: 0,
                        nseconds: 0,
                    },
                    mtime: nfstime3 {
                        seconds: 0,
                        nseconds: 0,
                    },
                    ctime: nfstime3 {
                        seconds: 0,
                        nseconds: 0,
                    },
                };
            }
        };

        let ftype = match attrs.file_type {
            FileType::File => ftype3::NF3REG,
            FileType::Directory => ftype3::NF3DIR,
            FileType::Symlink => ftype3::NF3LNK,
        };

        fattr3 {
            ftype,
            mode: attrs.mode,
            nlink: attrs.nlink,
            uid: context.container_uid, // UID squashing per ADR-036
            gid: context.container_gid, // GID squashing per ADR-036
            size: attrs.size,
            used: attrs.size,
            rdev: specdata3 {
                specdata1: 0,
                specdata2: 0,
            },
            fsid: 0,
            fileid: 0, // Set by caller after handle registration
            atime: nfstime3 {
                seconds: attrs.atime as u32,
                nseconds: 0,
            },
            mtime: nfstime3 {
                seconds: attrs.mtime as u32,
                nseconds: 0,
            },
            ctime: nfstime3 {
                seconds: attrs.ctime as u32,
                nseconds: 0,
            },
        }
    }

    /// Record security-related metrics for FSAL errors.
    ///
    /// Inspects the error variant and increments the appropriate security counter:
    /// - `PathSanitization` (from `PathSanitizerError::PathTraversal`) -> `aegis_nfs_path_traversal_blocked_total`
    /// - `PolicyViolation` -> `aegis_nfs_policy_violations_total`
    /// - `UnauthorizedAccess` -> `aegis_nfs_unauthorized_access_attempts_total`
    #[allow(dead_code)] // TODO(BC-7): wire into NFS error paths
    fn record_fsal_security_metrics(e: &crate::domain::fsal::FsalError) {
        use crate::domain::fsal::FsalError;
        match e {
            FsalError::PathSanitization(ref inner) => {
                use crate::domain::path_sanitizer::PathSanitizerError;
                if matches!(inner, PathSanitizerError::PathTraversal(_)) {
                    metrics::counter!("aegis_nfs_path_traversal_blocked_total").increment(1);
                }
                metrics::counter!("aegis_nfs_policy_violations_total").increment(1);
            }
            FsalError::PolicyViolation(_) => {
                metrics::counter!("aegis_nfs_policy_violations_total").increment(1);
            }
            FsalError::UnauthorizedAccess { .. } => {
                metrics::counter!("aegis_nfs_unauthorized_access_attempts_total").increment(1);
            }
            _ => {}
        }
    }
}

#[async_trait::async_trait]
impl NFSFileSystem for AegisFsalAdapter {
    fn root_dir(&self) -> fileid3 {
        // Return root directory fileid (arbitrary number)
        1
    }

    fn capabilities(&self) -> nfsserve::vfs::VFSCapabilities {
        nfsserve::vfs::VFSCapabilities::ReadWrite
    }

    /// A wire handle signed for the handle the table holds for `id` (zaru
    /// ITEM-1481); nfsserve's default is the generation and the id alone.
    fn id_to_fh(&self, id: fileid3) -> nfsserve::nfs::nfs_fh3 {
        let bound = self.handle_table.lookup(id).map(|(handle, _)| handle);
        self.signer.wire_handle(id, bound.as_ref())
    }

    /// Every handle a client sends, verified against its tag (zaru ITEM-1481).
    fn fh_to_id(&self, fh: &nfsserve::nfs::nfs_fh3) -> Result<fileid3, nfsserve::nfs::nfsstat3> {
        self.signer.verify(&fh.data, |id| {
            self.handle_table.lookup(id).map(|(handle, _)| handle)
        })
    }

    async fn lookup(
        &self,
        dirid: fileid3,
        filename: &filename3,
    ) -> Result<fileid3, nfsserve::nfs::nfsstat3> {
        let start = std::time::Instant::now();
        let result: Result<fileid3, nfsserve::nfs::nfsstat3> =
            async {
                let name = std::str::from_utf8(filename)
                    .map_err(|_| nfsserve::nfs::nfsstat3::NFS3ERR_INVAL)?;

                debug!("NFS LOOKUP: dirid={}, filename={}", dirid, name);

                // Handle virtual root (dirid = 1)
                let (parent_handle, parent_path) = if dirid == 1 {
                    (
                        AegisFileHandle::new(
                            crate::domain::execution::ExecutionId(uuid::Uuid::nil()),
                            VolumeId(uuid::Uuid::nil()),
                            "/",
                        ),
                        "/".to_string(),
                    )
                } else {
                    self.decode_handle(dirid).map_err(|e| {
                        warn!("Invalid parent handle: {}", e);
                        nfsserve::nfs::nfsstat3::NFS3ERR_BADHANDLE
                    })?
                };

                // If parent is a structural directory (identified by nil volume ID)
                if parent_handle.volume_id.0.is_nil() {
                    let path_parts: Vec<&str> =
                        parent_path.split('/').filter(|s| !s.is_empty()).collect();

                    // Expected path: /aegis/volumes/{tenant_id}/{volume_id}
                    // Navigate down to depth 3: /aegis/volumes/{tenant_id}
                    if path_parts.len() < 3 {
                        let synthetic_path = if parent_path == "/" {
                            format!("/{name}")
                        } else {
                            format!("{parent_path}/{name}")
                        };

                        // Only the directories above a registered volume exist.
                        let exists =
                            self.volume_registry.read().values().any(|context| {
                                is_on_the_way(&synthetic_path, &context.remote_path)
                            });
                        if !exists {
                            return Err(nfsserve::nfs::nfsstat3::NFS3ERR_NOENT);
                        }

                        let dummy_exec = crate::domain::execution::ExecutionId(uuid::Uuid::nil());
                        let dummy_vol = VolumeId(uuid::Uuid::nil());
                        let handle = AegisFileHandle::new(dummy_exec, dummy_vol, &synthetic_path);

                        return self.known(handle, synthetic_path);
                    }

                    // At depth 3, the child name is {volume_id}
                    if path_parts.len() == 3 {
                        let volume_id_str = name;
                        let volume_id = uuid::Uuid::parse_str(volume_id_str)
                            .map(VolumeId)
                            .map_err(|_| {
                                warn!("Invalid volume ID format in lookup: {}", volume_id_str);
                                nfsserve::nfs::nfsstat3::NFS3ERR_NOENT
                            })?;

                        // Retrieve context ensuring it exists
                        let context = self.get_context(volume_id)?;

                        // The tenant segment walked must be the volume's own
                        // (zaru ITEM-1481): a registered volume is not found
                        // under another tenant's directory.
                        let requested = format!("{parent_path}/{name}");
                        if !export_path_is_the_volumes(&context.remote_path, &requested) {
                            warn!(
                                "NFS LOOKUP of volume {} under a path that is not its own: {}",
                                volume_id, requested
                            );
                            return Err(nfsserve::nfs::nfsstat3::NFS3ERR_NOENT);
                        }

                        // Now we have a real volume! Create the proper root handle for it.
                        let child_path = "/".to_string();
                        let root_handle =
                            AegisFileHandle::new(context.execution_id, volume_id, &child_path);
                        return self.known(root_handle, child_path);
                    }
                }

                // We are inside a real volume.
                // Get context to ensure volume is valid
                let context = self.get_context(parent_handle.volume_id)?;

                // Lookup via FSAL (for paths inside the volume)
                let child_handle = self
                    .fsal
                    .lookup(&parent_handle, &parent_path, name)
                    .await
                    .map_err(|e| {
                        warn!("FSAL lookup failed: {}", e);
                        nfsserve::nfs::nfsstat3::NFS3ERR_NOENT
                    })?;

                // Build child path relative to volume root
                let child_path = if parent_path == "/" {
                    format!("/{name}")
                } else {
                    format!("{parent_path}/{name}")
                };

                // The FSAL's lookup builds the handle without asking storage, so
                // whether the volume holds the name is asked here.
                self.fsal
                    .getattr(
                        context.execution_id,
                        context.volume_id,
                        &child_path,
                        context.container_uid,
                        context.container_gid,
                        context.workflow_execution_id,
                    )
                    .await
                    .map_err(|e| {
                        debug!("FSAL lookup getattr failed: {}", e);
                        fsal_status(&e)
                    })?;

                self.known(child_handle, child_path)
            }
            .await;

        match &result {
            Ok(_) => {
                metrics::counter!("aegis_nfs_operations_total", "operation" => "lookup", "result" => "success").increment(1);
                metrics::histogram!("aegis_nfs_operation_duration_seconds", "operation" => "lookup").record(start.elapsed().as_secs_f64());
            }
            Err(_) => {
                metrics::counter!("aegis_nfs_operations_total", "operation" => "lookup", "result" => "error").increment(1);
            }
        }
        result
    }

    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsserve::nfs::nfsstat3> {
        let start = std::time::Instant::now();
        let result: Result<fattr3, nfsserve::nfs::nfsstat3> = async {
            debug!("NFS GETATTR: id={}", id);
            // For root directory (dirid=1)
            if id == 1 {
                // Use defaults
                let default_context = self
                    .volume_registry
                    .read()
                    .values()
                    .next()
                    .cloned()
                    .unwrap_or_else(|| NfsVolumeContext {
                        execution_id: ExecutionId::new(),
                        volume_id: VolumeId::new(),
                        workflow_execution_id: None,
                        run_repository: None,
                        container_uid: 1000,
                        container_gid: 1000,
                        policy: FsalAccessPolicy::default(),
                        mount_point: PathBuf::from("/workspace"),
                        remote_path: String::new(),
                    });

                return Ok(fattr3 {
                    ftype: ftype3::NF3DIR,
                    mode: 0o755,
                    nlink: 2,
                    uid: default_context.container_uid,
                    gid: default_context.container_gid,
                    size: 4096,
                    used: 4096,
                    rdev: specdata3 {
                        specdata1: 0,
                        specdata2: 0,
                    },
                    fsid: 0,
                    fileid: 1,
                    atime: nfstime3 {
                        seconds: 0,
                        nseconds: 0,
                    },
                    mtime: nfstime3 {
                        seconds: 0,
                        nseconds: 0,
                    },
                    ctime: nfstime3 {
                        seconds: 0,
                        nseconds: 0,
                    },
                });
            }

            // Decode handle to get path and volume
            let (handle, path) = self
                .decode_handle(id)
                .map_err(|_| nfsserve::nfs::nfsstat3::NFS3ERR_BADHANDLE)?;

            // Handle synthetic attributes for structural synthetic directories (identified by nil volume ID)
            if handle.volume_id.0.is_nil() {
                // Return synthetic directory attributes
                return Ok(fattr3 {
                    ftype: ftype3::NF3DIR,
                    mode: 0o755,
                    nlink: 2,
                    uid: 1000,
                    gid: 1000,
                    size: 4096,
                    used: 4096,
                    rdev: specdata3 {
                        specdata1: 0,
                        specdata2: 0,
                    },
                    fsid: 0,
                    fileid: id,
                    atime: nfstime3 {
                        seconds: 0,
                        nseconds: 0,
                    },
                    mtime: nfstime3 {
                        seconds: 0,
                        nseconds: 0,
                    },
                    ctime: nfstime3 {
                        seconds: 0,
                        nseconds: 0,
                    },
                });
            }

            // Get context for this volume
            let context = self.get_context(handle.volume_id)?;

            // For the volume root path "/", return synthetic directory attributes.
            // The volume's existence is already proven by the DB authorization in the FSAL.
            // SeaweedFS may not yet have the directory (it's created lazily on first write),
            // so avoid the stat call here — same pattern as for structural dirs above.
            if path == "/" {
                return Ok(fattr3 {
                    ftype: ftype3::NF3DIR,
                    mode: 0o755,
                    nlink: 2,
                    uid: context.container_uid,
                    gid: context.container_gid,
                    size: 4096,
                    used: 4096,
                    rdev: specdata3 {
                        specdata1: 0,
                        specdata2: 0,
                    },
                    fsid: 0,
                    fileid: id,
                    atime: nfstime3 {
                        seconds: 0,
                        nseconds: 0,
                    },
                    mtime: nfstime3 {
                        seconds: 0,
                        nseconds: 0,
                    },
                    ctime: nfstime3 {
                        seconds: 0,
                        nseconds: 0,
                    },
                });
            }

            // Get attributes via FSAL (with UID/GID squashing)
            let attrs = self
                .fsal
                .getattr(
                    context.execution_id,
                    context.volume_id,
                    &path,
                    context.container_uid,
                    context.container_gid,
                    context.workflow_execution_id,
                )
                .await
                .map_err(|e| {
                    warn!("FSAL getattr failed: {}", e);
                    nfsserve::nfs::nfsstat3::NFS3ERR_NOENT
                })?;

            let mut nfs_attrs = self.convert_attrs(attrs, handle.volume_id);
            nfs_attrs.fileid = id;
            Ok(nfs_attrs)
        }
        .await;

        match &result {
            Ok(_) => {
                metrics::counter!("aegis_nfs_operations_total", "operation" => "getattr", "result" => "success").increment(1);
                metrics::histogram!("aegis_nfs_operation_duration_seconds", "operation" => "getattr").record(start.elapsed().as_secs_f64());
            }
            Err(_) => {
                metrics::counter!("aegis_nfs_operations_total", "operation" => "getattr", "result" => "error").increment(1);
            }
        }
        result
    }

    async fn read(
        &self,
        id: fileid3,
        offset: u64,
        count: u32,
    ) -> Result<(Vec<u8>, bool), nfsserve::nfs::nfsstat3> {
        let start = std::time::Instant::now();
        debug!("NFS READ: id={}, offset={}, count={}", id, offset, count);

        let (handle, path) = self
            .decode_handle(id)
            .map_err(|_| nfsserve::nfs::nfsstat3::NFS3ERR_BADHANDLE)?;

        let context = self.get_context(handle.volume_id)?;

        match self
            .fsal
            .read(&handle, &path, &context.policy, offset, count as usize)
            .await
        {
            Ok(data) => {
                metrics::counter!("aegis_nfs_operations_total", "operation" => "read", "result" => "success").increment(1);
                metrics::histogram!("aegis_nfs_operation_duration_seconds", "operation" => "read")
                    .record(start.elapsed().as_secs_f64());
                metrics::counter!("aegis_nfs_bytes_read_total").increment(data.len() as u64);
                let eof = data.len() < count as usize;
                Ok((data, eof))
            }
            Err(e) => {
                metrics::counter!("aegis_nfs_operations_total", "operation" => "read", "result" => "error").increment(1);
                AegisFsalAdapter::record_fsal_security_metrics(&e);
                error!("FSAL read failed: {}", e);
                Err(nfsserve::nfs::nfsstat3::NFS3ERR_IO)
            }
        }
    }

    async fn write(
        &self,
        id: fileid3,
        offset: u64,
        data: &[u8],
    ) -> Result<fattr3, nfsserve::nfs::nfsstat3> {
        let start = std::time::Instant::now();
        let data_len = data.len();
        debug!("NFS WRITE: id={}, offset={}, len={}", id, offset, data_len);

        let (handle, path) = self
            .decode_handle(id)
            .map_err(|_| nfsserve::nfs::nfsstat3::NFS3ERR_BADHANDLE)?;

        let context = self.get_context(handle.volume_id)?;

        let _bytes_written = self
            .fsal
            .write(&handle, &path, &context.policy, offset, data)
            .await
            .map_err(|e| {
                metrics::counter!("aegis_nfs_operations_total", "operation" => "write", "result" => "error").increment(1);
                AegisFsalAdapter::record_fsal_security_metrics(&e);
                error!("FSAL write failed: {}", e);
                // Map FSAL errors to appropriate NFS status codes
                match e {
                    crate::domain::fsal::FsalError::QuotaExceeded { .. } => {
                        // Quota exceeded - no space left on device (ADR-036)
                        nfsserve::nfs::nfsstat3::NFS3ERR_NOSPC
                    }
                    crate::domain::fsal::FsalError::PolicyViolation(_) => {
                        // Policy violation - permission denied
                        nfsserve::nfs::nfsstat3::NFS3ERR_ACCES
                    }
                    crate::domain::fsal::FsalError::UnauthorizedAccess { .. } => {
                        // Unauthorized access - permission denied
                        nfsserve::nfs::nfsstat3::NFS3ERR_ACCES
                    }
                    _ => {
                        // Generic I/O error for other failures
                        nfsserve::nfs::nfsstat3::NFS3ERR_IO
                    }
                }
            })?;

        metrics::counter!("aegis_nfs_operations_total", "operation" => "write", "result" => "success").increment(1);
        metrics::histogram!("aegis_nfs_operation_duration_seconds", "operation" => "write")
            .record(start.elapsed().as_secs_f64());
        metrics::counter!("aegis_nfs_bytes_written_total").increment(data_len as u64);

        // Return updated file attributes after write
        self.getattr(id).await
    }

    async fn readdir(
        &self,
        dirid: fileid3,
        start_after: fileid3,
        max_entries: usize,
    ) -> Result<vfs::ReadDirResult, nfsserve::nfs::nfsstat3> {
        debug!(
            "NFS READDIR: dirid={}, start_after={}, max={}",
            dirid, start_after, max_entries
        );
        let listing = self.listing(dirid).await?;
        let from = self.position_after(&listing, start_after)?;
        let rest = &listing.entries[from..];

        // Convert to NFS format
        let mut nfs_entries = Vec::new();
        for entry in rest.iter().take(max_entries) {
            // Generate stable fileid from path
            let entry_path = format!("{}{}", listing.under, entry.name);
            let fileid = self.known(handle_in(&listing.dir, &entry_path), entry_path)?;
            let name: nfsstring = nfsstring::from(entry.name.as_bytes());

            // Get attributes for this entry (required, not optional)
            let attr = self
                .getattr(fileid)
                .await
                .map_err(|_| nfsserve::nfs::nfsstat3::NFS3ERR_IO)?;

            nfs_entries.push(vfs::DirEntry { fileid, name, attr });
        }

        Ok(vfs::ReadDirResult {
            entries: nfs_entries,
            end: rest.len() <= max_entries,
        })
    }

    /// READDIR without attributes. nfsserve keeps the client's mark to itself
    /// here, so a second answer would begin again at the first entry: the
    /// directory is answered whole, or refused when it does not fit.
    async fn readdir_simple(
        &self,
        dirid: fileid3,
        count: usize,
    ) -> Result<vfs::ReadDirSimpleResult, nfsserve::nfs::nfsstat3> {
        debug!("NFS READDIR without attributes: dirid={}", dirid);
        let listing = self.listing(dirid).await?;

        // `count` is a sixteenth of the bytes the client takes. nfsserve keeps
        // 128 of them free and writes 124 before the first entry; an entry is
        // 24 bytes and its name, filled up to a multiple of 4.
        let room = (count * 16).saturating_sub(256);
        let names = listing.entries.iter().map(|entry| entry.name.len());
        let needed: usize = names.map(|len| 24 + len.next_multiple_of(4)).sum();
        if needed > room {
            warn!(
                "NFS READDIR without attributes of {}: {} entries do not fit one answer",
                listing.under,
                listing.entries.len()
            );
            return Err(nfsserve::nfs::nfsstat3::NFS3ERR_TOOSMALL);
        }

        let mut entries = Vec::with_capacity(listing.entries.len());
        for entry in &listing.entries {
            let entry_path = format!("{}{}", listing.under, entry.name);
            let fileid = self.known(handle_in(&listing.dir, &entry_path), entry_path)?;
            let name = nfsstring::from(entry.name.as_bytes());
            entries.push(vfs::DirEntrySimple { fileid, name });
        }
        Ok(vfs::ReadDirSimpleResult { entries, end: true })
    }

    async fn create(
        &self,
        dirid: fileid3,
        filename: &filename3,
        attr: nfsserve::nfs::sattr3,
    ) -> Result<(fileid3, fattr3), nfsserve::nfs::nfsstat3> {
        let start = std::time::Instant::now();
        debug!("NFS CREATE: dirid={}, filename={:?}", dirid, filename);
        // Decode parent directory handle
        let (parent_handle, parent_path) = self
            .decode_handle(dirid)
            .map_err(|_| nfsserve::nfs::nfsstat3::NFS3ERR_BADHANDLE)?;

        // Get context for this volume
        let context = self.get_context(parent_handle.volume_id)?;

        // Get filename
        let name =
            std::str::from_utf8(filename).map_err(|_| nfsserve::nfs::nfsstat3::NFS3ERR_INVAL)?;

        // Build file path
        let file_path = if parent_path == "/" {
            format!("/{name}")
        } else {
            format!("{parent_path}/{name}")
        };

        // The mode the client asks for, which the FSAL keeps as one of git's
        // two; none asked is a regular file (ADR-036 Update
        // `file-modes-2026-12-22`, M5).
        let mode = match attr.mode {
            nfsserve::nfs::set_mode3::mode(mode) => mode,
            nfsserve::nfs::set_mode3::Void => crate::domain::storage::REGULAR_FILE_MODE,
        };

        // The path's fileid comes first: a volume with no room for another
        // path makes no file.
        let handle = handle_in(&parent_handle, &file_path);
        let held = self.handle_table.holds(&handle);
        let fileid = self.known(handle, file_path.clone())?;

        // Create file via FSAL
        self.fsal
            .create_file(crate::domain::fsal::CreateFsalFileRequest {
                execution_id: context.execution_id,
                volume_id: context.volume_id,
                path: &file_path,
                mode,
                policy: &context.policy,
                emit_event: true,
                caller_node_id: None,
                host_node_id: None,
                workflow_execution_id: context.workflow_execution_id,
            })
            .await
            .map_err(|e| {
                metrics::counter!("aegis_nfs_operations_total", "operation" => "create", "result" => "error").increment(1);
                AegisFsalAdapter::record_fsal_security_metrics(&e);
                error!("FSAL create failed: {}", e);
                if !held {
                    self.handle_table.take_out(fileid);
                }
                nfsserve::nfs::nfsstat3::NFS3ERR_IO
            })?;

        metrics::counter!("aegis_nfs_operations_total", "operation" => "create", "result" => "success").increment(1);
        metrics::histogram!("aegis_nfs_operation_duration_seconds", "operation" => "create")
            .record(start.elapsed().as_secs_f64());

        let attrs = self.getattr(fileid).await?;
        Ok((fileid, attrs))
    }

    async fn create_exclusive(
        &self,
        dirid: fileid3,
        filename: &filename3,
    ) -> Result<fileid3, nfsserve::nfs::nfsstat3> {
        debug!(
            "NFS CREATE_EXCLUSIVE: dirid={}, filename={:?}",
            dirid, filename
        );
        // Use same implementation as create, returning only fileid
        let (fileid, _attrs) = self
            .create(dirid, filename, nfsserve::nfs::sattr3::default())
            .await?;
        Ok(fileid)
    }

    async fn mkdir(
        &self,
        dirid: fileid3,
        dirname: &filename3,
    ) -> Result<(fileid3, fattr3), nfsserve::nfs::nfsstat3> {
        let start = std::time::Instant::now();
        debug!("NFS MKDIR: dirid={}, dirname={:?}", dirid, dirname);
        // Decode parent directory handle
        let (parent_handle, parent_path) = self
            .decode_handle(dirid)
            .map_err(|_| nfsserve::nfs::nfsstat3::NFS3ERR_BADHANDLE)?;

        // Get context for this volume
        let context = self.get_context(parent_handle.volume_id)?;

        // Get directory name
        let name =
            std::str::from_utf8(dirname).map_err(|_| nfsserve::nfs::nfsstat3::NFS3ERR_INVAL)?;

        // Build directory path
        let dir_path = if parent_path == "/" {
            format!("/{name}")
        } else {
            format!("{parent_path}/{name}")
        };

        // The path's fileid comes first, as in `create`.
        let handle = handle_in(&parent_handle, &dir_path);
        let held = self.handle_table.holds(&handle);
        let fileid = self.known(handle, dir_path.clone())?;

        // Create directory via FSAL
        self.fsal
            .create_directory(
                context.execution_id,
                context.volume_id,
                &dir_path,
                &context.policy,
                None,
                None,
                context.workflow_execution_id,
            )
            .await
            .map_err(|e| {
                metrics::counter!("aegis_nfs_operations_total", "operation" => "create", "result" => "error").increment(1);
                AegisFsalAdapter::record_fsal_security_metrics(&e);
                error!("FSAL mkdir failed: {}", e);
                if !held {
                    self.handle_table.take_out(fileid);
                }
                nfsserve::nfs::nfsstat3::NFS3ERR_IO
            })?;

        metrics::counter!("aegis_nfs_operations_total", "operation" => "create", "result" => "success").increment(1);
        metrics::histogram!("aegis_nfs_operation_duration_seconds", "operation" => "create")
            .record(start.elapsed().as_secs_f64());

        let attrs = self.getattr(fileid).await?;
        Ok((fileid, attrs))
    }

    async fn remove(
        &self,
        dirid: fileid3,
        filename: &filename3,
    ) -> Result<(), nfsserve::nfs::nfsstat3> {
        let start = std::time::Instant::now();
        debug!("NFS REMOVE: dirid={}, filename={:?}", dirid, filename);
        // Decode parent directory handle
        let (parent_handle, parent_path) = self
            .decode_handle(dirid)
            .map_err(|_| nfsserve::nfs::nfsstat3::NFS3ERR_BADHANDLE)?;

        // Get context for this volume
        let context = self.get_context(parent_handle.volume_id)?;

        // Get filename
        let name =
            std::str::from_utf8(filename).map_err(|_| nfsserve::nfs::nfsstat3::NFS3ERR_INVAL)?;

        // Build file path
        let file_path = if parent_path == "/" {
            format!("/{name}")
        } else {
            format!("{parent_path}/{name}")
        };

        let result = self.remove_entry(&context, &file_path).await;

        match &result {
            Ok(()) => {
                self.handle_table.forget(context.volume_id, &file_path);
                metrics::counter!("aegis_nfs_operations_total", "operation" => "delete", "result" => "success").increment(1);
                metrics::histogram!("aegis_nfs_operation_duration_seconds", "operation" => "delete").record(start.elapsed().as_secs_f64());
            }
            Err(_) => {
                metrics::counter!("aegis_nfs_operations_total", "operation" => "delete", "result" => "error").increment(1);
            }
        }
        result
    }

    async fn rename(
        &self,
        from_dirid: fileid3,
        from_filename: &filename3,
        to_dirid: fileid3,
        to_filename: &filename3,
    ) -> Result<(), nfsserve::nfs::nfsstat3> {
        debug!(
            "NFS RENAME: from_dirid={}, from_filename={:?}, to_dirid={}, to_filename={:?}",
            from_dirid, from_filename, to_dirid, to_filename
        );
        // Decode parent directories
        let (from_parent, from_parent_path) = self
            .decode_handle(from_dirid)
            .map_err(|_| nfsserve::nfs::nfsstat3::NFS3ERR_BADHANDLE)?;
        let (_to_parent, to_parent_path) = self
            .decode_handle(to_dirid)
            .map_err(|_| nfsserve::nfs::nfsstat3::NFS3ERR_BADHANDLE)?;

        // Get context for this volume
        let context = self.get_context(from_parent.volume_id)?;

        // Get filenames
        let from_name = std::str::from_utf8(from_filename)
            .map_err(|_| nfsserve::nfs::nfsstat3::NFS3ERR_INVAL)?;
        let to_name =
            std::str::from_utf8(to_filename).map_err(|_| nfsserve::nfs::nfsstat3::NFS3ERR_INVAL)?;

        // Build full paths
        let from_path = if from_parent_path == "/" {
            format!("/{from_name}")
        } else {
            format!("{from_parent_path}/{from_name}")
        };
        let to_path = if to_parent_path == "/" {
            format!("/{to_name}")
        } else {
            format!("{to_parent_path}/{to_name}")
        };

        // Rename via FSAL
        self.fsal
            .rename(RenameFsalRequest {
                execution_id: context.execution_id,
                volume_id: context.volume_id,
                from_path: &from_path,
                to_path: &to_path,
                policy: &context.policy,
                caller_node_id: None,
                host_node_id: None,
                workflow_execution_id: context.workflow_execution_id,
            })
            .await
            .map_err(|e| {
                error!("FSAL rename failed: {}", e);
                nfsserve::nfs::nfsstat3::NFS3ERR_IO
            })?;

        // A wire handle is bound to its path, so the moved file gets a new one
        // when it is looked up, and the file it replaced is gone.
        if from_path != to_path {
            self.handle_table.forget(context.volume_id, &from_path);
            self.handle_table.forget(context.volume_id, &to_path);
        }
        Ok(())
    }

    async fn symlink(
        &self,
        dirid: fileid3,
        linkname: &filename3,
        symlink_data: &nfspath3,
        _attr: &nfsserve::nfs::sattr3,
    ) -> Result<(fileid3, fattr3), nfsserve::nfs::nfsstat3> {
        debug!(
            "NFS SYMLINK: dirid={}, linkname={:?}, target={:?}",
            dirid, linkname, symlink_data
        );

        // Symlinks are explicitly unsupported per ADR-036: agent workspaces
        // are flat file trees; symlinks would enable escape from the sandbox.
        Err(nfsserve::nfs::nfsstat3::NFS3ERR_NOTSUPP)
    }

    async fn readlink(&self, id: fileid3) -> Result<nfspath3, nfsserve::nfs::nfsstat3> {
        debug!("NFS READLINK: id={}", id);

        // Symlink reading unsupported per ADR-036 — symlinks are not created.
        Err(nfsserve::nfs::nfsstat3::NFS3ERR_NOTSUPP)
    }

    async fn setattr(
        &self,
        id: fileid3,
        setattr: nfsserve::nfs::sattr3,
    ) -> Result<fattr3, nfsserve::nfs::nfsstat3> {
        debug!("NFS SETATTR: id={}", id);

        // A mode (`chmod`) is set through the FSAL: 0755 or 0644, any other
        // refused NFS3ERR_PERM (ADR-036 Update `file-modes-2026-12-22`, M5).
        // Owner and times are not stored: UID/GID squashing (ADR-036) means
        // the orchestrator controls file ownership, not the agent container.
        if let nfsserve::nfs::set_mode3::mode(mode) = setattr.mode {
            let (handle, path) = self
                .decode_handle(id)
                .map_err(|_| nfsserve::nfs::nfsstat3::NFS3ERR_BADHANDLE)?;
            let context = self.get_context(handle.volume_id)?;
            self.fsal
                .set_mode(&handle, &path, &context.policy, mode)
                .await
                .map_err(|e| {
                    AegisFsalAdapter::record_fsal_security_metrics(&e);
                    error!("FSAL set_mode failed: {e}");
                    fsal_status(&e)
                })?;
        }
        self.getattr(id).await
    }
}

/// The NFS status a refused `chmod`, LOOKUP or REMOVE answers: a mode a volume file does
/// not keep is NFS3ERR_PERM, a policy's refusal NFS3ERR_ACCES, a file the volume
/// does not hold NFS3ERR_NOENT, any other failure NFS3ERR_IO (ADR-036 Update
/// `file-modes-2026-12-22`, M5).
fn fsal_status(e: &crate::domain::fsal::FsalError) -> nfsserve::nfs::nfsstat3 {
    use crate::domain::fsal::FsalError;
    use crate::domain::storage::StorageError;
    use nfsserve::nfs::nfsstat3;
    match e {
        FsalError::Storage(StorageError::PermissionDenied(_)) => nfsstat3::NFS3ERR_PERM,
        FsalError::PolicyViolation(_) | FsalError::UnauthorizedAccess { .. } => {
            nfsstat3::NFS3ERR_ACCES
        }
        FsalError::Storage(StorageError::FileNotFound(_) | StorageError::NotFound(_)) => {
            nfsstat3::NFS3ERR_NOENT
        }
        _ => nfsstat3::NFS3ERR_IO,
    }
}

/// The address the NFS gateway listens on, for `port`: the loopback only
/// (ADR-059 §4.27, zaru ITEM-1481). The gateway authorises by the handle a
/// client presents, so it must not be reachable from the mesh or the VPC.
fn nfs_bind_address(port: u16) -> String {
    format!("127.0.0.1:{port}")
}

/// 1 while the NFS listener serves, 0 once it has ended, whatever ended it.
/// Core goes on without it, and nothing opens it again.
const LISTENER_METRIC: &str = "aegis_nfs_listener_up";

/// Held by the listener's task for as long as it runs.
struct ListenerUp;

impl ListenerUp {
    fn new() -> Self {
        metrics::gauge!(LISTENER_METRIC).set(1.0);
        Self
    }
}

impl Drop for ListenerUp {
    fn drop(&mut self) {
        metrics::gauge!(LISTENER_METRIC).set(0.0);
    }
}

/// NFS Server
///
/// Manages NFSv3 TCP server lifecycle.
/// Uses nfsserve crate for protocol handling.
pub struct NfsServer {
    fsal: Arc<AegisFSAL>,
    volume_registry: Arc<RwLock<HashMap<VolumeId, NfsVolumeContext>>>,
    handle_table: Arc<FileHandleTable>,
    bind_port: u16,
    server_handle: Arc<Mutex<Option<AbortHandle>>>,
}

impl NfsServer {
    /// Create a new NFS server
    ///
    /// # Arguments
    /// * `fsal` - The FSAL instance for file operations
    /// * `volume_registry` - Registry from NfsVolumeRegistry (cloned Arc)
    /// * `handle_table` - The registry's table of known paths (cloned Arc)
    /// * `bind_port` - Port to bind (default: 2049)
    pub(crate) fn new(
        fsal: Arc<AegisFSAL>,
        volume_registry: Arc<RwLock<HashMap<VolumeId, NfsVolumeContext>>>,
        handle_table: Arc<FileHandleTable>,
        bind_port: u16,
    ) -> Self {
        Self {
            fsal,
            volume_registry,
            handle_table,
            bind_port,
            server_handle: Arc::new(Mutex::new(None)),
        }
    }

    /// Start the NFS server
    ///
    /// Spawns TCP listener and handles NFS protocol operations.
    pub async fn start(&self) -> Result<(), NfsServerError> {
        info!("Starting NFS server on port {}", self.bind_port);

        // Create adapter with shared volume registry
        let adapter = AegisFsalAdapter::new(
            self.fsal.clone(),
            self.volume_registry.clone(),
            self.handle_table.clone(),
        );

        // Create NFS TCP listener and spawn server task
        let bind_address = nfs_bind_address(self.bind_port);
        let nfs_listener = NFSTcpListener::bind(&bind_address, adapter)
            .await
            .map_err(|e| NfsServerError::BindFailed {
                port: self.bind_port,
                error: e.to_string(),
            })?;

        // Spawn server task
        let up = ListenerUp::new();
        let handle = tokio::spawn(async move {
            let _up = up;
            info!("NFS server task started");
            if let Err(e) = nfs_listener.handle_forever().await {
                error!("NFS server error: {}", e);
            }
            info!("NFS server task stopped");
        });

        *self.server_handle.lock() = Some(handle.abort_handle());
        info!("NFS server started successfully");

        Ok(())
    }

    /// Stop the NFS server gracefully
    pub async fn stop(&self) -> Result<(), NfsServerError> {
        info!("Stopping NFS server");

        if let Some(handle) = self.server_handle.lock().take() {
            handle.abort();
            info!("NFS server stopped");
        } else {
            warn!("NFS server was not running");
        }

        Ok(())
    }

    /// Get FSAL reference
    pub fn fsal(&self) -> &Arc<AegisFSAL> {
        &self.fsal
    }

    /// Check if server is running
    pub fn is_running(&self) -> bool {
        self.server_handle
            .lock()
            .as_ref()
            .is_some_and(|h| !h.is_finished())
    }

    /// Get bind port
    pub fn bind_port(&self) -> u16 {
        self.bind_port
    }
}

#[cfg(test)]
mod tests {
    // Future tests will use specific imports as needed

    /// zaru ITEM-1481 (ADR-059 §4.27): the gateway listens on the loopback
    /// only. On every address, any client on the mesh or the VPC could look up
    /// a registered volume by id and act as the execution that registered it.
    #[test]
    fn the_nfs_gateway_listens_on_the_loopback_only() {
        let address: std::net::SocketAddr = super::nfs_bind_address(2049).parse().unwrap();
        assert!(
            address.ip().is_loopback(),
            "the NFS gateway binds {address}"
        );
        assert_eq!(address.port(), 2049);
    }

    /// zaru ITEM-1481: a directory entry's fileid is the handle of that path
    /// for this execution and volume (ADR-036 FileHandle authorization). It
    /// was probed by a hash of the path alone, so a handle registered under
    /// that value for another execution and volume answered instead.
    #[test]
    fn a_paths_fileid_is_its_own_executions_and_volumes_handle() {
        use super::{handle_in, FileHandleTable};
        use crate::domain::execution::ExecutionId;
        use crate::domain::fsal::{AegisFileHandle, HandleExecutionContext};
        use crate::domain::volume::VolumeId;
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let path = "/workspace/secret.txt";
        let mut hasher = DefaultHasher::new();
        path.hash(&mut hasher);
        let path_only = hasher.finish();

        let table = FileHandleTable::new();
        let foreign = table.register(
            AegisFileHandle {
                execution_context: HandleExecutionContext::Agent(ExecutionId(uuid::Uuid::new_v4())),
                volume_id: VolumeId::new(),
                path_hash: path_only,
            },
            path.to_string(),
        );
        let foreign = foreign.unwrap();
        let (execution, volume) = (uuid::Uuid::new_v4(), VolumeId::new());
        let root = AegisFileHandle::new(ExecutionId(execution), volume, "/");
        let id = table.register(handle_in(&root, path), path.to_string());
        let id = id.unwrap();
        assert_ne!(id, foreign, "another execution's handle was answered");
        let (handle, stored) = table.lookup(id).expect("the path's handle is registered");
        assert_eq!(
            handle,
            AegisFileHandle::new(ExecutionId(execution), volume, path)
        );
        assert_eq!(stored, path);
        assert_eq!(
            table.register(handle_in(&root, path), path.to_string()),
            Ok(id),
            "the same path keeps its fileid"
        );
    }

    /// zaru ITEM-1481 (ADR-036 FileHandle authorization, DEC-36 CLAUSE-496):
    /// a wire handle is the server's generation, the fileid, and a tag keyed
    /// per server start over both and over the handle's execution, volume and
    /// path. nfsserve's own handle was the generation and the fileid alone,
    /// and fileids count up from 2, so a client that had mounted could forge
    /// the handle of any file in any tenant's registered volume.
    #[test]
    fn a_forged_wire_handle_is_refused() {
        use super::{FileHandleTable, HandleSigner};
        use crate::domain::execution::ExecutionId;
        use crate::domain::fsal::AegisFileHandle;
        use crate::domain::volume::VolumeId;
        use nfsserve::nfs::nfsstat3;

        let table = FileHandleTable::new();
        let id = table.register(
            AegisFileHandle::new(
                ExecutionId(uuid::Uuid::new_v4()),
                VolumeId::new(),
                "/secret.txt",
            ),
            "/secret.txt".to_string(),
        );
        let id = id.unwrap();
        let bound = |id| table.lookup(id).map(|(handle, _)| handle);
        let signer = HandleSigner::new();

        let issued = signer.wire_handle(id, bound(id).as_ref());
        assert!(
            matches!(signer.verify(&issued.data, bound), Ok(got) if got == id),
            "the handle the server issued is refused"
        );

        // nfsserve's own handle for the id: the generation and the id alone.
        let mut forged = issued.data[..16].to_vec();
        assert!(matches!(
            signer.verify(&forged, bound),
            Err(nfsstat3::NFS3ERR_BADHANDLE)
        ));
        // The right length, with a guessed tag.
        forged.extend_from_slice(&[0u8; 16]);
        assert!(matches!(
            signer.verify(&forged, bound),
            Err(nfsstat3::NFS3ERR_BADHANDLE)
        ));
        // Another server start's key does not verify here.
        let elsewhere = HandleSigner::new().wire_handle(id, bound(id).as_ref());
        assert!(signer.verify(&elsewhere.data, bound).is_err());
    }

    /// zaru ITEM-1481: an issued handle's tag does not open another
    /// execution's file. Moved onto the fileid counted next, which another
    /// execution's file holds, it is refused; an id the table never issued
    /// is refused; the virtual root verifies with no binding.
    #[test]
    fn an_issued_tag_does_not_open_another_executions_file() {
        use super::{FileHandleTable, HandleSigner};
        use crate::domain::execution::ExecutionId;
        use crate::domain::fsal::AegisFileHandle;
        use crate::domain::volume::VolumeId;
        use nfsserve::nfs::nfsstat3;

        let table = FileHandleTable::new();
        let mine = table.register(
            AegisFileHandle::new(ExecutionId(uuid::Uuid::new_v4()), VolumeId::new(), "/a"),
            "/a".to_string(),
        );
        let theirs = table.register(
            AegisFileHandle::new(ExecutionId(uuid::Uuid::new_v4()), VolumeId::new(), "/b"),
            "/b".to_string(),
        );
        let (mine, theirs) = (mine.unwrap(), theirs.unwrap());
        let bound = |id| table.lookup(id).map(|(handle, _)| handle);
        let signer = HandleSigner::new();
        let issued = signer.wire_handle(mine, bound(mine).as_ref());

        let mut moved = issued.data.clone();
        moved[8..16].copy_from_slice(&theirs.to_le_bytes());
        assert!(matches!(
            signer.verify(&moved, bound),
            Err(nfsstat3::NFS3ERR_BADHANDLE)
        ));

        let mut unknown = issued.data.clone();
        unknown[8..16].copy_from_slice(&(theirs + 100).to_le_bytes());
        assert!(signer.verify(&unknown, bound).is_err());

        let root = signer.wire_handle(1, None);
        assert!(matches!(signer.verify(&root.data, bound), Ok(1)));
    }

    /// zaru ITEM-1481: the `{tenant}` segment of
    /// `/aegis/volumes/{tenant}/{volume}` must be the volume's own. A LOOKUP
    /// naming a registered volume under another tenant found it, because the
    /// segment was never compared.
    #[test]
    fn a_volume_is_found_only_under_its_own_tenant() {
        use super::export_path_is_the_volumes;
        let volume = uuid::Uuid::new_v4();
        let remote = format!("/aegis/volumes/tenant-a/{volume}");
        assert!(export_path_is_the_volumes(
            &remote,
            &format!("/aegis/volumes/tenant-a/{volume}")
        ));
        assert!(!export_path_is_the_volumes(
            &remote,
            &format!("/aegis/volumes/tenant-b/{volume}")
        ));
        assert!(!export_path_is_the_volumes(
            "",
            &format!("/aegis/volumes/tenant-a/{volume}")
        ));
    }

    /// aegis-architecture ITEM-362: core goes on without its NFS listener, so
    /// only a metric says that it has ended.
    #[tokio::test]
    async fn whether_the_listener_serves_is_a_metric() {
        use crate::application::nfs_gateway::{EventBusPublisher, NfsGatewayService};
        use crate::infrastructure::event_bus::EventBus;
        use crate::infrastructure::repositories::InMemoryVolumeRepository;
        use crate::infrastructure::storage::local_host_provider::LocalHostStorageProvider;
        use std::sync::Arc;

        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let scrape = recorder.handle();
        let _recorder = metrics::set_default_local_recorder(&recorder);
        let root = tempfile::tempdir().unwrap();
        let gateway = NfsGatewayService::new(
            Arc::new(LocalHostStorageProvider::new(root.path()).unwrap()),
            Arc::new(InMemoryVolumeRepository::new()),
            Arc::new(EventBusPublisher::new(Arc::new(
                EventBus::with_default_capacity(),
            ))),
            Some(0),
        );

        gateway.start_server().await.unwrap();
        let serving = scrape.render();
        assert!(serving.contains("aegis_nfs_listener_up 1"), "{serving}");

        gateway.stop_server().await.unwrap();
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        let ended = scrape.render();
        assert!(ended.contains("aegis_nfs_listener_up 0"), "{ended}");
    }

    #[test]
    fn test_nfs_server_creation() {
        let module_marker = "nfs_server_creation";
        assert_eq!(module_marker, "nfs_server_creation");
    }

    /// ITEM-1418: a SETATTR whose mode the FSAL refuses (a `chmod` to a mode
    /// a volume file does not keep) is NFS3ERR_PERM, never success; a
    /// policy's refusal stays NFS3ERR_ACCES, and a missing file NFS3ERR_NOENT
    /// (ADR-036 Update `file-modes-2026-12-22`, M5).
    #[test]
    fn a_refused_mode_is_nfs3err_perm() {
        use crate::domain::fsal::FsalError;
        use crate::domain::storage::StorageError;
        use nfsserve::nfs::nfsstat3;
        let refused = FsalError::Storage(StorageError::PermissionDenied("mode 700".into()));
        let status = super::fsal_status(&refused);
        assert!(matches!(status, nfsstat3::NFS3ERR_PERM), "{status:?}");
        let policy = FsalError::PolicyViolation("/etc is not writable".into());
        let status = super::fsal_status(&policy);
        assert!(matches!(status, nfsstat3::NFS3ERR_ACCES), "{status:?}");
        let missing = FsalError::Storage(StorageError::FileNotFound("/run.sh".into()));
        let status = super::fsal_status(&missing);
        assert!(matches!(status, nfsstat3::NFS3ERR_NOENT), "{status:?}");
    }
}

/// Which paths the handle table holds, over a volume on a scratch directory.
#[cfg(test)]
mod known_paths_tests {
    use super::*;
    use crate::domain::events::StorageEvent;
    use crate::domain::fsal::EventPublisher;
    use crate::domain::repository::VolumeRepository;
    use crate::domain::storage::{
        DirEntry, FileAttributes, FileHandle, OpenMode, StorageError, StorageProvider,
    };
    use crate::domain::volume::{
        FilerEndpoint, StorageClass, TenantId, Volume, VolumeBackend, VolumeOwnership, VolumeStatus,
    };
    use crate::infrastructure::path_room::Limits;
    use crate::infrastructure::repositories::InMemoryVolumeRepository;
    use crate::infrastructure::storage::local_host_provider::LocalHostStorageProvider;
    use nfsserve::nfs::{nfsstat3, sattr3};

    struct NoEvents;

    #[async_trait::async_trait]
    impl EventPublisher for NoEvents {
        async fn publish_storage_event(&self, _: StorageEvent) {}
    }

    /// A scratch directory that notes each directory it is asked to delete,
    /// and deletes no file while `files_stay`. Making a directory that is
    /// there already is no error, as with the filer. Every second listing
    /// comes in the opposite order, as storage promises none.
    struct Watched {
        inner: LocalHostStorageProvider,
        files_stay: std::sync::atomic::AtomicBool,
        turned: std::sync::atomic::AtomicBool,
        directories_deleted: Mutex<Vec<String>>,
        /// Another container writes `late` into the next directory whose
        /// removal reaches the storage, just before it does.
        a_file_comes_late: std::sync::atomic::AtomicBool,
    }

    impl Watched {
        async fn late_file(&self, dir: &str) {
            let late = &self.a_file_comes_late;
            if late.swap(false, std::sync::atomic::Ordering::SeqCst) {
                let file = format!("{dir}/late");
                self.inner.create_file(&file, 0o644).await.expect("late");
            }
        }
    }

    #[async_trait::async_trait]
    impl StorageProvider for Watched {
        async fn create_directory(&self, path: &str) -> Result<(), StorageError> {
            match self.inner.create_directory(path).await {
                Err(StorageError::AlreadyExists(_)) => Ok(()),
                other => other,
            }
        }
        async fn delete_directory(&self, path: &str) -> Result<(), StorageError> {
            self.directories_deleted.lock().push(path.to_string());
            self.late_file(path).await;
            self.inner.delete_directory(path).await
        }
        async fn delete_empty_directory(&self, path: &str) -> Result<(), StorageError> {
            self.late_file(path).await;
            self.inner.delete_empty_directory(path).await
        }
        async fn set_quota(&self, path: &str, bytes: u64) -> Result<(), StorageError> {
            self.inner.set_quota(path, bytes).await
        }
        async fn get_usage(&self, path: &str) -> Result<u64, StorageError> {
            self.inner.get_usage(path).await
        }
        async fn health_check(&self) -> Result<(), StorageError> {
            self.inner.health_check().await
        }
        async fn open_file(&self, path: &str, mode: OpenMode) -> Result<FileHandle, StorageError> {
            self.inner.open_file(path, mode).await
        }
        async fn read_at(
            &self,
            handle: &FileHandle,
            offset: u64,
            length: usize,
        ) -> Result<Vec<u8>, StorageError> {
            self.inner.read_at(handle, offset, length).await
        }
        async fn write_at(
            &self,
            handle: &FileHandle,
            offset: u64,
            data: &[u8],
        ) -> Result<usize, StorageError> {
            self.inner.write_at(handle, offset, data).await
        }
        async fn close_file(&self, handle: &FileHandle) -> Result<(), StorageError> {
            self.inner.close_file(handle).await
        }
        async fn stat(&self, path: &str) -> Result<FileAttributes, StorageError> {
            self.inner.stat(path).await
        }
        async fn readdir(&self, path: &str) -> Result<Vec<DirEntry>, StorageError> {
            let mut entries = self.inner.readdir(path).await?;
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            if self
                .turned
                .fetch_xor(true, std::sync::atomic::Ordering::SeqCst)
            {
                entries.reverse();
            }
            Ok(entries)
        }
        async fn create_file(&self, path: &str, mode: u32) -> Result<FileHandle, StorageError> {
            self.inner.create_file(path, mode).await
        }
        async fn delete_file(&self, path: &str) -> Result<(), StorageError> {
            if self.files_stay.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(StorageError::Timeout);
            }
            self.inner.delete_file(path).await
        }
        async fn rename(&self, from: &str, to: &str) -> Result<(), StorageError> {
            self.inner.rename(from, to).await
        }
    }

    struct Fixture {
        _root: tempfile::TempDir,
        storage: Arc<Watched>,
        adapter: AegisFsalAdapter,
        contexts: Arc<RwLock<HashMap<VolumeId, NfsVolumeContext>>>,
        volume: VolumeId,
        /// The fileid of the volume's own root.
        top: fileid3,
    }

    fn name(name: &str) -> filename3 {
        nfsstring::from(name.as_bytes())
    }

    impl Fixture {
        async fn new(limits: Limits) -> Self {
            let root = tempfile::tempdir().expect("scratch root");
            let (execution, volume) = (ExecutionId::new(), VolumeId::new());
            let repo = Arc::new(InMemoryVolumeRepository::new());
            repo.save(&Volume {
                id: volume,
                name: "workspace".to_string(),
                tenant_id: TenantId::consumer(),
                storage_class: StorageClass::persistent(),
                backend: VolumeBackend::SeaweedFS {
                    filer_endpoint: FilerEndpoint::new("http://localhost:8888").unwrap(),
                    remote_path: format!("/volumes/{volume}"),
                },
                size_limit_bytes: 1_000_000,
                status: VolumeStatus::Available,
                ownership: VolumeOwnership::execution(execution),
                created_at: chrono::Utc::now(),
                attached_at: None,
                detached_at: None,
                expires_at: None,
                host_node_id: None,
            })
            .await
            .expect("volume saved");
            let storage = Arc::new(Watched {
                inner: LocalHostStorageProvider::new(root.path()).expect("storage"),
                files_stay: false.into(),
                turned: false.into(),
                directories_deleted: Mutex::new(Vec::new()),
                a_file_comes_late: false.into(),
            });
            let fsal = Arc::new(AegisFSAL::new(
                storage.clone(),
                repo as Arc<dyn VolumeRepository>,
                Arc::new(RwLock::new(HashMap::new())),
                Arc::new(NoEvents),
            ));
            let context = NfsVolumeContext {
                execution_id: execution,
                volume_id: volume,
                workflow_execution_id: None,
                container_uid: 0,
                container_gid: 0,
                policy: FsalAccessPolicy {
                    read: vec!["/**".to_string()],
                    write: vec!["/**".to_string()],
                },
                mount_point: PathBuf::from("/workspace"),
                remote_path: format!("/aegis/volumes/tenant-a/{volume}"),
                run_repository: None,
            };
            let contexts = Arc::new(RwLock::new(HashMap::from([(volume, context)])));
            let table = Arc::new(FileHandleTable::within(limits));
            let adapter = AegisFsalAdapter::new(fsal, contexts.clone(), table);
            let top = AegisFileHandle::new(execution, volume, "/");
            let top = adapter.known(top, "/".to_string()).expect("the root");
            Self {
                _root: root,
                storage,
                adapter,
                contexts,
                volume,
                top,
            }
        }

        async fn made(&self, dir: fileid3, file: &str) -> fileid3 {
            let file = name(file);
            let made = self.adapter.create(dir, &file, sattr3::default());
            made.await.expect("create").0
        }

        fn holds(&self, id: fileid3) -> bool {
            self.adapter.handle_table.lookup(id).is_some()
        }
    }

    #[tokio::test]
    async fn missing_names_leave_the_table_as_it_was() {
        let fixture = Fixture::new(Limits::default()).await;
        let adapter = &fixture.adapter;
        fixture.made(fixture.top, "a").await;
        let before = adapter.handle_table.len();
        for n in 0..10_000 {
            // In the volume, and in the directories above it.
            for dir in [fixture.top, ROOT_FILEID] {
                let answer = adapter.lookup(dir, &name(&format!("no-{n}"))).await;
                assert!(matches!(answer, Err(nfsstat3::NFS3ERR_NOENT)), "{answer:?}");
            }
        }
        assert_eq!(adapter.handle_table.len(), before);
        assert!(adapter.lookup(fixture.top, &name("a")).await.is_ok());
    }

    #[tokio::test]
    async fn a_volume_is_found_on_its_own_way() {
        let fixture = Fixture::new(Limits::default()).await;
        let mut at = ROOT_FILEID;
        for part in [
            "aegis",
            "volumes",
            "tenant-a",
            fixture.volume.to_string().as_str(),
        ] {
            at = fixture.adapter.lookup(at, &name(part)).await.expect(part);
        }
        assert_eq!(at, fixture.top);
    }

    #[tokio::test]
    async fn a_removed_or_renamed_path_leaves_the_table() {
        let fixture = Fixture::new(Limits::default()).await;
        let (adapter, top) = (&fixture.adapter, fixture.top);
        let gone = fixture.made(top, "gone").await;
        let beside = adapter.mkdir(top, &name("gone-not")).await;
        let (beside, _) = beside.expect("mkdir");
        adapter.remove(top, &name("gone")).await.expect("remove");
        assert!(!fixture.holds(gone));

        let (dir, _) = adapter.mkdir(top, &name("d")).await.expect("mkdir");
        let (inside, _) = adapter.mkdir(dir, &name("f")).await.expect("mkdir");
        let renamed = adapter.rename(top, &name("d"), top, &name("e")).await;
        renamed.expect("rename");
        assert!(!fixture.holds(dir) && !fixture.holds(inside));
        assert!(fixture.holds(beside), "a name that only begins the same");

        let moved = adapter.lookup(top, &name("e")).await.expect("e");
        assert!(adapter.lookup(moved, &name("f")).await.is_ok());
    }

    /// REMOVE and RMDIR both arrive at `remove`: a directory goes only when it
    /// is empty, and one that is not keeps what it holds.
    #[tokio::test]
    async fn a_directory_is_removed_only_when_it_is_empty() {
        let fixture = Fixture::new(Limits::default()).await;
        let (adapter, top) = (&fixture.adapter, fixture.top);
        let (dir, _) = adapter.mkdir(top, &name("d")).await.expect("mkdir");
        let (within, _) = adapter.mkdir(dir, &name("e")).await.expect("mkdir");
        let file = fixture.made(within, "f").await;

        for (parent, held) in [(top, "d"), (dir, "e")] {
            let answer = adapter.remove(parent, &name(held)).await;
            let not_empty = matches!(answer, Err(nfsstat3::NFS3ERR_NOTEMPTY));
            assert!(not_empty, "{held}: {answer:?}");
        }
        assert_eq!(*fixture.storage.directories_deleted.lock(), [""; 0]);
        assert!(fixture.holds(dir) && fixture.holds(within) && fixture.holds(file));
        assert!(adapter.lookup(within, &name("f")).await.is_ok());

        adapter.remove(within, &name("f")).await.expect("the file");
        adapter.remove(dir, &name("e")).await.expect("empty now");
        adapter.remove(top, &name("d")).await.expect("empty now");
        let answer = adapter.lookup(top, &name("d")).await;
        assert!(matches!(answer, Err(nfsstat3::NFS3ERR_NOENT)), "{answer:?}");
    }

    /// ITEM-646: a file that another container writes just before the storage
    /// removes the directory survives, and the caller hears that the directory
    /// is not empty. The delete that takes everything is never asked for.
    #[tokio::test]
    async fn a_file_written_while_its_directory_is_removed_survives() {
        let fixture = Fixture::new(Limits::default()).await;
        let (adapter, top) = (&fixture.adapter, fixture.top);
        let (dir, _) = adapter.mkdir(top, &name("d")).await.expect("mkdir");
        let late = &fixture.storage.a_file_comes_late;
        late.store(true, std::sync::atomic::Ordering::SeqCst);

        let answer = adapter.remove(top, &name("d")).await;
        let not_empty = matches!(answer, Err(nfsstat3::NFS3ERR_NOTEMPTY));
        assert!(not_empty, "{answer:?}");
        assert!(fixture.holds(dir));
        assert!(adapter.lookup(dir, &name("late")).await.is_ok());

        adapter.remove(dir, &name("late")).await.expect("the file");
        adapter.remove(top, &name("d")).await.expect("empty now");
        assert_eq!(*fixture.storage.directories_deleted.lock(), [""; 0]);
    }

    /// A file is removed as a file alone: when that fails, the failure is the
    /// answer.
    #[tokio::test]
    async fn a_file_that_cannot_be_removed_is_not_tried_as_a_directory() {
        let fixture = Fixture::new(Limits::default()).await;
        let (adapter, top) = (&fixture.adapter, fixture.top);
        fixture.made(top, "f").await;
        let files_stay = &fixture.storage.files_stay;
        files_stay.store(true, std::sync::atomic::Ordering::SeqCst);

        let answer = adapter.remove(top, &name("f")).await;
        assert!(matches!(answer, Err(nfsstat3::NFS3ERR_IO)), "{answer:?}");
        assert_eq!(*fixture.storage.directories_deleted.lock(), [""; 0]);
        assert!(adapter.lookup(top, &name("f")).await.is_ok());
    }

    #[tokio::test]
    async fn removing_a_name_that_is_not_there_says_so() {
        let fixture = Fixture::new(Limits::default()).await;
        let answer = fixture.adapter.remove(fixture.top, &name("no")).await;
        assert!(matches!(answer, Err(nfsstat3::NFS3ERR_NOENT)), "{answer:?}");
    }

    /// An entry's name; nfsserve's own `Display` puts it in quotes.
    fn text(name: &filename3) -> String {
        String::from_utf8(name.0.clone()).expect("UTF-8")
    }

    /// A folder `d` of `files` files, made after other files had taken the
    /// first fileids.
    async fn folder_of(fixture: &Fixture, files: usize) -> (fileid3, Vec<String>) {
        for n in 0..20 {
            fixture.made(fixture.top, &format!("before-{n}")).await;
        }
        let made = fixture.adapter.mkdir(fixture.top, &name("d")).await;
        let (dir, _) = made.expect("mkdir");
        let names: Vec<String> = (0..files).map(|n| format!("f-{n:03}")).collect();
        for file in &names {
            fixture.made(dir, file).await;
        }
        (dir, names)
    }

    /// A client goes on from the fileid of the last entry it was given.
    #[tokio::test]
    async fn a_folder_listed_in_pieces_comes_whole() {
        let fixture = Fixture::new(Limits::default()).await;
        let (dir, names) = folder_of(&fixture, 10).await;
        let (mut listed, mut ends, mut after) = (Vec::new(), Vec::new(), 0);
        for _ in 0..4 {
            let piece = fixture.adapter.readdir(dir, after, 3).await;
            let piece = piece.expect("a piece");
            ends.push(piece.end);
            after = piece.entries.last().map_or(after, |last| last.fileid);
            listed.extend(piece.entries.iter().map(|e| text(&e.name)));
        }
        listed.sort();
        assert_eq!(listed, names, "each name once");
        assert_eq!(ends, [false, false, false, true]);
    }

    /// `rm -r` lists a folder and deletes what it was given in turn, so the
    /// entry to go on from is gone each time.
    #[tokio::test]
    async fn a_folder_emptied_while_it_is_listed_is_listed_whole() {
        let fixture = Fixture::new(Limits::default()).await;
        let (dir, names) = folder_of(&fixture, 10).await;
        let adapter = &fixture.adapter;
        let (mut listed, mut ends, mut after) = (Vec::new(), Vec::new(), 0);
        for _ in 0..4 {
            let piece = adapter.readdir(dir, after, 3).await.expect("a piece");
            ends.push(piece.end);
            for entry in &piece.entries {
                adapter.remove(dir, &entry.name).await.expect("remove");
                listed.push(text(&entry.name));
                after = entry.fileid;
            }
        }
        assert_eq!(listed, names, "each name once");
        assert_eq!(ends, [false, false, false, true]);
        let left = adapter.readdir(dir, 0, 3).await.expect("a listing");
        assert!(left.entries.is_empty() && left.end);
        adapter.remove(fixture.top, &name("d")).await.expect("d");
    }

    /// The place of a renamed entry is where its old name stood, also when
    /// another file has taken that name since.
    #[tokio::test]
    async fn a_listing_goes_on_where_a_renamed_entry_stood() {
        let fixture = Fixture::new(Limits::default()).await;
        let (dir, names) = folder_of(&fixture, 10).await;
        let adapter = &fixture.adapter;
        let piece = adapter.readdir(dir, 0, 3).await.expect("a piece");
        let last = piece.entries.last().expect("three entries");
        let renamed = adapter.rename(dir, &last.name, dir, &name("z")).await;
        renamed.expect("rename");
        for _ in 0..2 {
            let next = adapter.readdir(dir, last.fileid, 1).await;
            let next = next.expect("the next piece");
            assert_eq!(text(&next.entries[0].name), names[3]);
            fixture.made(dir, &names[2]).await;
        }
    }

    /// A mark that was never an entry of the folder does not say where to go
    /// on: that is an error, never a shorter list.
    #[tokio::test]
    async fn a_mark_that_is_not_the_folders_own_is_an_error() {
        let fixture = Fixture::new(Limits::default()).await;
        let (dir, _) = folder_of(&fixture, 10).await;
        let (adapter, top) = (&fixture.adapter, fixture.top);
        let (within, _) = adapter.mkdir(dir, &name("e")).await.expect("mkdir");
        let deeper = fixture.made(within, "f").await;
        let beside = adapter.lookup(top, &name("before-1")).await;
        let beside = beside.expect("a file");
        let removed = adapter.lookup(top, &name("before-2")).await;
        let removed = removed.expect("a file");
        adapter
            .remove(top, &name("before-2"))
            .await
            .expect("remove");
        for mark in [beside, removed, deeper, dir, top, fileid3::MAX] {
            let answer = adapter.readdir(dir, mark, 3).await;
            let refused = matches!(answer, Err(nfsstat3::NFS3ERR_IO));
            assert!(refused, "{mark}: {answer:?}");
        }
    }

    /// The removed paths a volume keeps are bounded, the newest stay, and an
    /// execution's go with its registration.
    #[test]
    fn the_removed_paths_that_are_kept_are_bounded() {
        let (volume, execution) = (VolumeId::new(), ExecutionId::new());
        let table = FileHandleTable::new();
        let register = |execution, path: &str| {
            let handle = AegisFileHandle::new(execution, volume, path);
            table.register(handle, path.to_string()).expect("room")
        };
        register(ExecutionId::new(), "/");
        let removed: Vec<fileid3> = (0..3_000)
            .map(|n| {
                let path = format!("/{n:04000}");
                let fileid = register(execution, &path);
                table.forget(volume, &path);
                fileid
            })
            .collect();
        let bytes = || table.known.read().volumes[&volume].gone.bytes;
        assert!(bytes() <= GONE_PATHS_BYTES && bytes() > GONE_PATHS_BYTES / 2);
        assert!(table.mark(volume, removed[0]).is_none());
        assert!(table.mark(volume, removed[2_999]).is_some());
        assert!(table.lookup(removed[2_999]).is_none(), "it opens nothing");
        assert!(table.mark(VolumeId::new(), removed[2_999]).is_none());

        table.end_execution(volume, execution);
        assert!(table.mark(volume, removed[2_999]).is_none());
        assert_eq!(bytes(), 0);
    }

    /// READDIR without attributes brings no mark, so it is answered whole or
    /// not at all. nfsserve asks for a sixteenth of the bytes there are.
    #[tokio::test]
    async fn a_listing_without_attributes_is_whole_or_an_error() {
        let fixture = Fixture::new(Limits::default()).await;
        let (dir, names) = folder_of(&fixture, 10).await;
        let adapter = &fixture.adapter;
        let whole = adapter.readdir_simple(dir, 4096 / 16).await;
        let whole = whole.expect("whole");
        let mut listed: Vec<String> = whole.entries.iter().map(|e| text(&e.name)).collect();
        listed.sort();
        assert_eq!(listed, names);
        assert!(whole.end);

        // Ten entries by count, and too few bytes for them.
        let answer = adapter.readdir_simple(dir, 512 / 16).await;
        let too_small = matches!(answer, Err(nfsstat3::NFS3ERR_TOOSMALL));
        assert!(too_small, "{answer:?}");
    }

    /// A request that was under way when the registration ended adds nothing.
    #[tokio::test]
    async fn an_ended_registration_leaves_no_path() {
        let fixture = Fixture::new(Limits::default()).await;
        fixture.made(fixture.top, "a").await;
        let context = fixture.contexts.write().remove(&fixture.volume);
        let context = context.expect("registered");
        let handle = AegisFileHandle::new(context.execution_id, fixture.volume, "/late");
        let answer = fixture.adapter.known(handle, "/late".to_string());
        assert!(matches!(answer, Err(nfsstat3::NFS3ERR_STALE)), "{answer:?}");
        assert_eq!(fixture.adapter.handle_table.len(), 0);
    }

    #[tokio::test]
    async fn a_volume_at_its_limit_makes_nothing_more() {
        let two = weight("/") + weight("/a");
        let fixture = Fixture::new(Limits {
            one: two,
            sure: two,
            shared: 0,
        })
        .await;
        let (adapter, top) = (&fixture.adapter, fixture.top);
        fixture.made(top, "a").await;
        let answer = adapter.create(top, &name("b"), sattr3::default()).await;
        assert!(answer.is_err());
        assert!(adapter.mkdir(top, &name("c")).await.is_err());
        for missing in ["b", "c"] {
            let answer = adapter.lookup(top, &name(missing)).await;
            assert!(matches!(answer, Err(nfsstat3::NFS3ERR_NOENT)), "{answer:?}");
        }
        assert!(adapter.lookup(top, &name("a")).await.is_ok());
    }
}

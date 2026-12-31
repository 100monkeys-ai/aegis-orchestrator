// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! FUSE Daemon — maps POSIX filesystem operations to AegisFSAL calls (ADR-107)
//!
//! Implements `fuser::Filesystem` to present a FUSE mountpoint that delegates
//! all I/O to the shared `AegisFSAL` domain entity. Each mount corresponds to
//! a single (execution_id, volume_id) pair with its own access policy.
//!
//! ## Async Bridging
//! FSAL methods are async but `fuser::Filesystem` callbacks are synchronous.
//! We use `tokio::runtime::Handle::current().block_on()` to bridge, which is
//! safe because FUSE callbacks run on dedicated `fuser` threads — not on the
//! tokio executor.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure Layer
//! - **Purpose:** FUSE transport frontend for the FSAL domain entity

use crate::domain::execution::ExecutionId;
use crate::domain::fsal::{AegisFSAL, AegisFileHandle, FsalAccessPolicy};
use crate::domain::storage::FileType;
use crate::domain::volume::VolumeId;
use crate::infrastructure::path_room::{Limits, NoRoom, SharedRoom};

use super::fsal_backend::{DirectFsalBackend, FsalBackend};

use super::dir_listings::{DirListings, Listed, LISTING_LIMITS};
use super::inode_table::{InodeTable, ROOT_INODE};
use super::write_buffer::{WriteBuffers, WRITE_BUFFER_FLUSH_AT};

use fuser::{
    AccessFlags, BsdFileFlags, Config as FuseConfig, Errno, FileAttr, FileHandle,
    FileType as FuseFileType, Filesystem, FopenFlags, Generation, INodeNo, LockOwner, OpenFlags,
    RenameFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEntry, ReplyWrite, Request, SessionACL,
    WriteFlags,
};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use thiserror::Error;
use tokio::sync::RwLock;
use tracing::{debug, error, warn};

/// TTL for FUSE attribute/entry caches.
/// Short TTL ensures agents see fresh data from the storage backend.
const FUSE_TTL: Duration = Duration::from_secs(1);

/// The inode a listing names for an entry the kernel holds no inode of, as
/// libfuse does. The kernel looks the entry up by name before it uses it.
const UNKNOWN_INODE: u64 = 0xffff_ffff;

/// Threshold past which a single FUSE mount with in-flight ops that haven't
/// completed is considered degraded and starts returning EIO immediately.
/// Belt-and-suspenders against backend wedges that pin kernel callback threads.
const STUCK_OP_THRESHOLD_MS: u64 = 30_000;

/// Cadence at which the per-mount supervisor task checks for stuck ops.
const SUPERVISOR_TICK_SECS: u64 = 5;

/// Why a mount was marked degraded. Surfaced by the daemon's `Health` RPC.
#[derive(Debug, Clone)]
pub struct DegradedReason {
    pub reason: String,
    pub since: SystemTime,
}

/// Daemon-wide registry of currently-degraded mounts. Keyed by
/// `"{execution_id}/{volume_id}"`, mirroring the gRPC `MountHandleMap` keys
/// used by the host-side daemon. The supervisor task per mount inserts an
/// entry on transition; entries are removed on unmount.
pub type DegradedMountRegistry = Arc<RwLock<HashMap<String, DegradedReason>>>;

/// Build a fresh, empty degraded-mount registry.
pub fn new_degraded_mount_registry() -> DegradedMountRegistry {
    Arc::new(RwLock::new(HashMap::new()))
}

/// Returns the canonical mount key used by both the gRPC `MountHandleMap` and
/// the [`DegradedMountRegistry`].
pub fn mount_key(execution_id: &str, volume_id: &str) -> String {
    format!("{execution_id}/{volume_id}")
}

/// The host path of an execution's mount of a volume when its request names
/// none. Two executions, and two steps of one run, that mount one volume at
/// once each have their own mount, so the path names both. It is directly
/// under `prefix`, where the orphan reaper looks.
pub fn default_mountpoint(prefix: &str, execution_id: &str, volume_id: &str) -> String {
    format!("{prefix}/{execution_id}.{volume_id}")
}

/// FUSE daemon errors
#[derive(Debug, Error)]
pub enum FuseDaemonError {
    #[error("Failed to create mountpoint directory {path}: {error}")]
    MountpointCreation { path: String, error: String },

    #[error("FUSE mount failed at {path}: {error}")]
    MountFailed { path: String, error: String },

    #[error("FUSE session error: {0}")]
    SessionError(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

/// When the root of every volume was last modified, as each mount reports it,
/// empty or not. It tells a mounted volume from a folder of the node: a step
/// is refused when the container engine does not see it (`step_volumes`).
pub const VOLUME_ROOT_MTIME: SystemTime = UNIX_EPOCH;

/// Volume context for a FUSE mount — analogous to `NfsVolumeContext`.
#[derive(Debug, Clone)]
pub struct FuseVolumeContext {
    pub execution_id: ExecutionId,
    pub volume_id: VolumeId,
    pub workflow_execution_id: Option<uuid::Uuid>,
    /// The identity the container's process has inside its own namespace,
    /// as the mount request names it. The mount reports it on the host as
    /// [`MountOwner::for_container`] translates it.
    pub container_uid: u32,
    pub container_gid: u32,
    pub policy: FsalAccessPolicy,
}

/// The owner a FUSE mount reports on every inode (ADR-107 D8, "UID/GID
/// squashing"): the identity the container's process has on the host.
///
/// The kernel reads a FUSE daemon's attributes in the daemon's own user
/// namespace, and with `default_permissions` it checks every access against
/// them, so the owner must be the host identity of the process that uses the
/// mount. A mount request names that process's identity inside its container.
/// A container's root is the user that runs the container engine: under
/// rootless Podman, the unprivileged user that runs both Podman and this
/// daemon (ADR-107 D11; `aegis` in production); under a rootful engine, root,
/// as this daemon then is (and root passes the check in any case). In both it
/// is this daemon's own identity, so root is reported as that. Any other
/// identity is reported as the request names it: under a rootful engine that
/// is its host identity; under rootless Podman it maps to a subordinate id the
/// daemon cannot see, as before.
///
/// The storage layer's policy (the request's read and write paths) stays the
/// authority on what may be written: every write is still proxied to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MountOwner {
    pub uid: u32,
    pub gid: u32,
}

impl MountOwner {
    /// The owner reported for a container process `container_uid:container_gid`
    /// by a daemon running as `daemon_uid:daemon_gid`.
    pub fn for_container(
        container_uid: u32,
        container_gid: u32,
        daemon_uid: u32,
        daemon_gid: u32,
    ) -> Self {
        Self {
            uid: if container_uid == 0 {
                daemon_uid
            } else {
                container_uid
            },
            gid: if container_gid == 0 {
                daemon_gid
            } else {
                container_gid
            },
        }
    }

    /// The owner reported for `context` by this process.
    fn for_context(context: &FuseVolumeContext) -> Self {
        // SAFETY: geteuid and getegid have no preconditions and cannot fail.
        let (daemon_uid, daemon_gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        Self::for_container(
            context.container_uid,
            context.container_gid,
            daemon_uid,
            daemon_gid,
        )
    }
}

/// Wrapper to make `fuser::BackgroundSession` `Send + Sync`.
///
/// # Safety
///
/// `fuser::BackgroundSession` is not `Send + Sync` upstream because it
/// stores a raw `*mut c_void` pointer to the libfuse session handle. The
/// audit (002 finding 4.37.17) flagged this as a manually-asserted invariant
/// rather than a compile-checked one; this comment block documents WHY the
/// assertion is sound so a future maintainer cannot silently invalidate it.
///
/// **Why the invariant holds:**
///
/// 1. **Exclusive ownership.** The wrapped `BackgroundSession` is owned by a
///    single [`FuseMountHandle`] and is never cloned, never aliased, never
///    handed to another task. The handle moves through:
///    create → store in `MountHandleMap` (behind an `Arc<Mutex<…>>`) → drop.
/// 2. **No concurrent access to the inner pointer.** The only operation
///    performed on the session after creation is `Drop`, which calls into
///    libfuse's `fuse_session_destroy` / unmount path. Tokio cannot spuriously
///    move a `BackgroundSession` between threads while a method is in flight
///    because there are no methods called on it after construction —
///    everything else operates on `mountpoint` / `mount_key` / metadata.
/// 3. **libfuse mount/unmount thread-safety.** Per `libfuse` documentation,
///    `fuse_session_destroy` is safe to call from a thread other than the
///    one that created the session, provided no other thread is concurrently
///    using the session — which point (1) guarantees.
///
/// **Why we do not wrap in `Mutex<…>` instead.** A `Mutex` would make the
/// type `Send + Sync` via the type system but adds a runtime lock around a
/// drop-only resource. The lock would never be contended (there is no
/// concurrent reader), so the cost is pure ceremony for a value whose only
/// use is RAII unmount. The `unsafe impl` is the more honest expression of
/// the actual invariant.
///
/// **Invariants a future maintainer MUST preserve:**
///
/// - Do not add methods that mutate the inner `BackgroundSession` from
///   shared references.
/// - Do not clone or duplicate `SendSyncSession`.
/// - Do not expose `&BackgroundSession` across an `await` point in a
///   multi-threaded runtime without re-validating thread-safety.
#[expect(dead_code, reason = "held for RAII drop — unmounts on drop")]
struct SendSyncSession(fuser::BackgroundSession);

// SAFETY: see `SendSyncSession` doc comment above. The inner
// `BackgroundSession` is exclusively owned, never aliased, never accessed
// concurrently, and only touched by `Drop`. libfuse `fuse_session_destroy`
// is documented as thread-safe under exclusive-ownership conditions.
unsafe impl Send for SendSyncSession {}
// SAFETY: same justification as `Send` above. There are no shared-reference
// methods on `SendSyncSession`, so `&Self` carries no concurrent-access
// hazard — `Sync` is vacuous in practice for this type.
unsafe impl Sync for SendSyncSession {}

/// Handle to an active FUSE mount. Dropping this handle unmounts the filesystem.
pub struct FuseMountHandle {
    /// The `fuser::BackgroundSession` keeps the FUSE filesystem mounted.
    /// Dropping it triggers unmount.
    _session: SendSyncSession,
    mountpoint: String,
    /// Mount-key (`"{execution_id}/{volume_id}"`) for cross-referencing the
    /// daemon-wide degraded registry from the gRPC `Health` handler.
    mount_key: String,
    /// Wall-clock instant the mount was created. Surfaced by the
    /// `Health` / heartbeat RPC as `oldest_mount_age_secs`.
    created_at: Instant,
    /// Shutdown signal for the per-mount supervisor task. Triggered on Drop
    /// so the supervisor doesn't keep ticking against a freed mount.
    supervisor_shutdown: Option<tokio::sync::watch::Sender<bool>>,
    /// Daemon-wide degraded registry — entry is removed on Drop so a fresh
    /// re-mount of the same key starts clean.
    degraded_registry: DegradedMountRegistry,
}

impl FuseMountHandle {
    /// Returns the host path where the FUSE filesystem is mounted.
    pub fn mountpoint(&self) -> &str {
        &self.mountpoint
    }

    /// Returns the canonical mount key (`"{execution_id}/{volume_id}"`).
    pub fn mount_key(&self) -> &str {
        &self.mount_key
    }

    /// Returns the [`Instant`] this mount was created. Used by the daemon's
    /// `Health` RPC and periodic heartbeat to compute `oldest_mount_age_secs`.
    pub fn created_at(&self) -> Instant {
        self.created_at
    }
}

impl Drop for FuseMountHandle {
    fn drop(&mut self) {
        debug!(mountpoint = %self.mountpoint, "FUSE mount handle dropped — flushing and unmounting");
        // Signal the per-mount supervisor task to shut down so it doesn't
        // keep ticking against a freed FuseFsal.
        if let Some(tx) = self.supervisor_shutdown.take() {
            let _ = tx.send(true);
        }
        // Drop any degraded-registry entry so a fresh re-mount starts clean.
        let registry = self.degraded_registry.clone();
        let key = self.mount_key.clone();
        // Best-effort fire-and-forget; we're in Drop so we can't .await.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                registry.write().await.remove(&key);
            });
        }
        // Flush kernel page cache before BackgroundSession::drop() unmounts.
        if let Ok(fd) = std::fs::File::open(&self.mountpoint) {
            use std::os::unix::io::AsRawFd;
            // SAFETY: fd is a valid open file descriptor.
            let _ = unsafe { libc::syncfs(fd.as_raw_fd()) };
        }
        // BackgroundSession::drop() sends FUSE_DESTROY and unmounts automatically.
    }
}

/// FUSE-based FSAL transport daemon.
///
/// Creates per-volume FUSE mountpoints on the host that agent containers can
/// access via bind mounts. The daemon delegates all FSAL operations through the
/// `FsalBackend` trait, enabling both in-process (direct) and out-of-process
/// (gRPC) operation.
pub struct FuseFsalDaemon {
    backend: Arc<dyn FsalBackend>,
    /// Daemon-wide registry of degraded mounts. Shared with each `FuseFsal`'s
    /// per-mount supervisor task and exposed to the gRPC `Health` handler.
    degraded_registry: DegradedMountRegistry,
    /// The room that the paths of all mounts share.
    path_room: Arc<SharedRoom>,
    /// The room that the kept directory listings of all mounts share.
    listing_room: Arc<SharedRoom>,
}

impl FuseFsalDaemon {
    /// Create a new FUSE daemon backed by the given FSAL instance (in-process).
    pub fn new(fsal: Arc<AegisFSAL>) -> Self {
        Self {
            // The daemon's view of the FSAL: every storage event of an
            // operation that arrives here names FUSE (AEGIS ADR-107 D8).
            backend: Arc::new(DirectFsalBackend(Arc::new(
                fsal.for_transport(crate::domain::events::TransportType::Fuse),
            ))),
            degraded_registry: new_degraded_mount_registry(),
            path_room: SharedRoom::new(Limits::default()),
            listing_room: SharedRoom::new(LISTING_LIMITS),
        }
    }

    /// Create a new FUSE daemon backed by a `FsalBackend` trait object.
    ///
    /// Use this constructor for the host-side daemon with a `GrpcFsalBackend`,
    /// or any other backend implementation.
    pub fn with_backend(backend: Arc<dyn FsalBackend>) -> Self {
        Self {
            backend,
            degraded_registry: new_degraded_mount_registry(),
            path_room: SharedRoom::new(Limits::default()),
            listing_room: SharedRoom::new(LISTING_LIMITS),
        }
    }

    /// Returns the daemon-wide degraded-mount registry. Used by the gRPC
    /// `Health` handler to report `degraded_mount_count` and by tests.
    pub fn degraded_registry(&self) -> DegradedMountRegistry {
        self.degraded_registry.clone()
    }

    /// Mount a FUSE filesystem at the given host path for a specific volume.
    ///
    /// The returned `FuseMountHandle` keeps the mount alive. Dropping the handle
    /// triggers an automatic unmount. The mountpoint directory is created if it
    /// does not exist.
    pub fn mount(
        &self,
        mountpoint: &Path,
        context: FuseVolumeContext,
    ) -> Result<FuseMountHandle, FuseDaemonError> {
        // Ensure the mountpoint directory exists, private to this daemon's
        // user (ITEM-10): every directory created for it is 0700.
        create_private_dir_all(mountpoint).map_err(|e| FuseDaemonError::MountpointCreation {
            path: mountpoint.display().to_string(),
            error: e.to_string(),
        })?;

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let last_completed_op_at = Arc::new(AtomicU64::new(now_ms));
        let in_flight_ops = Arc::new(AtomicU32::new(0));
        let degraded = Arc::new(AtomicBool::new(false));
        let key = mount_key(
            &context.execution_id.0.to_string(),
            &context.volume_id.0.to_string(),
        );

        let fs = FuseFsal {
            backend: self.backend.clone(),
            context: context.clone(),
            inode_table: Arc::new(InodeTable::within(self.path_room.clone())),
            runtime: tokio::runtime::Handle::current(),
            last_completed_op_at: last_completed_op_at.clone(),
            in_flight_ops: in_flight_ops.clone(),
            degraded: degraded.clone(),
            buffers: WriteBuffers::new(WRITE_BUFFER_FLUSH_AT),
            listings: DirListings::within(self.listing_room.clone()),
        };

        // Spawn per-mount supervisor task. Detects stuck ops and marks the
        // mount degraded so subsequent FUSE callbacks return EIO immediately
        // — preventing the kernel-callback pile-up that pinned the orphan PID
        // in the incident this commit fixes.
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let supervisor_key = key.clone();
        let supervisor_registry = self.degraded_registry.clone();
        let supervisor_last = last_completed_op_at.clone();
        let supervisor_in_flight = in_flight_ops.clone();
        let supervisor_degraded = degraded.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(SUPERVISOR_TICK_SECS));
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        if supervisor_degraded.load(Ordering::SeqCst) {
                            continue;
                        }
                        let in_flight = supervisor_in_flight.load(Ordering::SeqCst);
                        if in_flight == 0 {
                            continue;
                        }
                        let now = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(0);
                        let last = supervisor_last.load(Ordering::SeqCst);
                        let age_ms = now.saturating_sub(last);
                        if age_ms > STUCK_OP_THRESHOLD_MS {
                            supervisor_degraded.store(true, Ordering::SeqCst);
                            supervisor_registry.write().await.insert(
                                supervisor_key.clone(),
                                DegradedReason {
                                    reason: format!(
                                        "stuck FUSE op: in_flight={in_flight} age_ms={age_ms}"
                                    ),
                                    since: SystemTime::now(),
                                },
                            );
                            warn!(
                                target: "fuse_health",
                                mount_key = %supervisor_key,
                                in_flight = in_flight,
                                age_ms = age_ms,
                                "FUSE mount degraded; subsequent ops will return EIO"
                            );
                        }
                    }
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
            }
        });

        // Mount options:
        // - allow_other: let the container user access the mount (requires /etc/fuse.conf)
        // - default_permissions: let the kernel enforce basic permission checks,
        //   against the owner `MountOwner` reports (the container's process on
        //   the host); writes are then still refused by the FSAL's policy
        // - fsname: identifies this mount in /proc/mounts
        let mut config = FuseConfig::default();
        config.mount_options = vec![
            fuser::MountOption::FSName(format!("aegis-fsal-{}", context.volume_id)),
            fuser::MountOption::DefaultPermissions,
            fuser::MountOption::RW,
        ];
        config.acl = SessionACL::All; // allow_other: let the container user access the mount

        let session = fuser::spawn_mount2(fs, mountpoint, &config).map_err(|e| {
            FuseDaemonError::MountFailed {
                path: mountpoint.display().to_string(),
                error: e.to_string(),
            }
        })?;

        let mountpoint_str = mountpoint.display().to_string();
        tracing::info!(
            mountpoint = %mountpoint_str,
            volume_id = %context.volume_id,
            execution_id = %context.execution_id,
            "FUSE filesystem mounted"
        );

        Ok(FuseMountHandle {
            _session: SendSyncSession(session),
            mountpoint: mountpoint_str,
            mount_key: key,
            created_at: Instant::now(),
            supervisor_shutdown: Some(shutdown_tx),
            degraded_registry: self.degraded_registry.clone(),
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// fuser::Filesystem implementation
// ─────────────────────────────────────────────────────────────────────────────

/// Internal FUSE filesystem implementation that delegates to `FsalBackend`.
///
/// Each instance is bound to a single (execution_id, volume_id) pair —
/// unlike the NFS server which multiplexes all volumes on a single port.
struct FuseFsal {
    backend: Arc<dyn FsalBackend>,
    context: FuseVolumeContext,
    inode_table: Arc<InodeTable>,
    /// Tokio runtime handle captured before `fuser::spawn_mount2()` is called.
    ///
    /// FUSE callbacks run on OS threads spawned by `fuser` that have no Tokio
    /// runtime context. `Handle::current()` would panic in those threads, so the
    /// handle is captured in the Tokio context and stored here for use by
    /// `block_on`.
    runtime: tokio::runtime::Handle,
    /// Unix-millis timestamp of the most recently completed FUSE callback.
    /// The per-mount supervisor task uses this to detect stuck callbacks.
    last_completed_op_at: Arc<AtomicU64>,
    /// Number of FUSE callbacks currently executing (incremented at entry,
    /// decremented at exit via [`OpGuard`]).
    in_flight_ops: Arc<AtomicU32>,
    /// Once `true`, every callback short-circuits to EIO. Set by the supervisor
    /// task when ops have been stuck longer than [`STUCK_OP_THRESHOLD_MS`].
    degraded: Arc<AtomicBool>,
    /// Each file's written bytes not yet passed on to the backend
    /// (`write_buffer`).
    buffers: WriteBuffers,
    /// The list each open directory is read from (`dir_listings`).
    listings: DirListings,
}

/// RAII guard that increments `in_flight_ops` on construction and updates
/// `last_completed_op_at` + decrements `in_flight_ops` on Drop. Used to wrap
/// every FUSE callback so the per-mount supervisor task always sees accurate
/// counters even on early returns.
struct OpGuard {
    in_flight_ops: Arc<AtomicU32>,
    last_completed_op_at: Arc<AtomicU64>,
}

impl OpGuard {
    fn enter(fs: &FuseFsal) -> Self {
        fs.in_flight_ops.fetch_add(1, Ordering::SeqCst);
        Self {
            in_flight_ops: fs.in_flight_ops.clone(),
            last_completed_op_at: fs.last_completed_op_at.clone(),
        }
    }
}

impl Drop for OpGuard {
    fn drop(&mut self) {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        self.last_completed_op_at.store(now_ms, Ordering::SeqCst);
        self.in_flight_ops.fetch_sub(1, Ordering::SeqCst);
    }
}

impl FuseFsal {
    /// Returns `true` if the mount is degraded — callbacks should short-circuit
    /// to EIO without enqueuing additional work behind a wedged backend.
    fn is_degraded(&self) -> bool {
        self.degraded.load(Ordering::SeqCst)
    }
}

impl FuseFsal {
    /// Get or create the root file handle for this volume.
    fn root_handle(&self) -> AegisFileHandle {
        self.handle_for("/")
    }

    /// The FSAL handle this mount allocates for `path`: it names the
    /// execution the mount serves, as the handle `AegisFSAL::create_file`
    /// returns does.
    ///
    /// The FSAL authorises a handle by the one execution context it carries.
    /// An execution-named handle is authorised on a volume its execution owns
    /// and, through the registered volume context, on a workflow's workspace
    /// the execution was registered for; a workflow-named one only on a volume
    /// the workflow owns. A workflow's Agent state mounts its own volume, owned
    /// by its execution, with the workflow's id in the context, so a
    /// workflow-named handle was refused and every LOOKUP of a file the mount
    /// did not create answered ENOENT (`clerk-fs-write-not-visible-to-cmd-run`).
    /// The workflow's id still travels with every call that takes one.
    fn handle_for(&self, path: &str) -> AegisFileHandle {
        AegisFileHandle::new(self.context.execution_id, self.context.volume_id, path)
    }

    /// Resolve an inode to its (AegisFileHandle, path) pair.
    /// Returns `None` for unknown inodes except ROOT_INODE which is synthesized.
    fn resolve_inode(&self, ino: u64) -> Option<(AegisFileHandle, String)> {
        if ino == ROOT_INODE {
            Some((self.root_handle(), "/".to_string()))
        } else {
            self.inode_table.lookup(ino)
        }
    }

    /// The inode of `path`, handed to the kernel once more. A mount with no
    /// room for another path answers ENOMEM.
    fn known_inode(&self, handle: AegisFileHandle, path: String) -> Result<u64, Errno> {
        self.inode_table.allocate(handle, path).map_err(no_room)
    }

    /// FORGET of `lookups` of the inode `ino`. The kernel gives the last ones
    /// back when nothing uses the inode any more, no open file either.
    fn forget_inode(&self, ino: u64, lookups: u64) {
        debug!(ino = ino, lookups = lookups, "FUSE FORGET");
        // Closing the file passed its bytes on. Any still here go by the
        // inode's path, so before it goes; a degraded mount passes none on.
        if !self.is_degraded() {
            if let Err(errno) = self.flush_file(ino) {
                error!(errno = ?errno, ino = ino, "FUSE forget could not pass bytes on");
            }
        }
        if self.inode_table.give_back(ino, lookups) {
            self.buffers.discard(ino);
        }
    }

    /// The owner this mount reports on every inode.
    fn owner(&self) -> MountOwner {
        MountOwner::for_context(&self.context)
    }

    /// Convert FSAL `FileAttributes` to `fuser::FileAttr`, applying UID/GID squashing.
    fn convert_attrs(&self, attrs: &crate::domain::storage::FileAttributes, ino: u64) -> FileAttr {
        let kind = match attrs.file_type {
            FileType::File => FuseFileType::RegularFile,
            FileType::Directory => FuseFileType::Directory,
            FileType::Symlink => FuseFileType::Symlink,
        };
        let owner = self.owner();

        FileAttr {
            ino: INodeNo(ino),
            size: attrs.size,
            blocks: attrs.size.div_ceil(512),
            atime: UNIX_EPOCH + Duration::from_secs(attrs.atime.max(0) as u64),
            mtime: UNIX_EPOCH + Duration::from_secs(attrs.mtime.max(0) as u64),
            ctime: UNIX_EPOCH + Duration::from_secs(attrs.ctime.max(0) as u64),
            crtime: UNIX_EPOCH, // creation time not tracked
            kind,
            perm: attrs.mode as u16,
            nlink: attrs.nlink,
            uid: owner.uid, // UID squashing per ADR-036
            gid: owner.gid, // GID squashing per ADR-036
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    /// Synthesize directory attributes for the volume root.
    fn root_attr(&self) -> FileAttr {
        let owner = self.owner();
        FileAttr {
            ino: INodeNo(ROOT_INODE),
            size: 4096,
            blocks: 8,
            atime: UNIX_EPOCH,
            mtime: VOLUME_ROOT_MTIME,
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            kind: FuseFileType::Directory,
            perm: 0o755,
            nlink: 2,
            uid: owner.uid,
            gid: owner.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    /// Build a child path from a parent path and child name.
    fn child_path(parent_path: &str, name: &str) -> String {
        if parent_path == "/" || parent_path.is_empty() {
            format!("/{name}")
        } else {
            format!("{}/{}", parent_path.trim_end_matches('/'), name)
        }
    }

    /// Bridge async FSAL calls into the synchronous FUSE callback context.
    ///
    /// Uses the Tokio runtime handle captured before `fuser::spawn_mount2()` was
    /// called. FUSE callbacks run on OS threads that have no Tokio runtime
    /// context, so `Handle::current()` would panic — the stored handle avoids
    /// that. `block_on` is safe here because FUSE callbacks never run on the
    /// Tokio executor threads themselves.
    fn block_on<F: std::future::Future>(&self, f: F) -> F::Output {
        self.runtime.block_on(f)
    }

    /// LOOKUP of `name` under the inode `parent`: the child's attributes are
    /// read, and an inode is allocated for one that exists, with the handle
    /// the FSAL returns.
    fn lookup_entry(&self, parent: u64, name: &str) -> Result<FileAttr, Errno> {
        debug!(parent = parent, name = %name, "FUSE LOOKUP");

        let (parent_handle, parent_path) = self.resolve_inode(parent).ok_or(Errno::ENOENT)?;

        let child_path = Self::child_path(&parent_path, name);

        // Perform FSAL lookup to get a child handle
        let child_handle = self
            .block_on(self.backend.lookup(&parent_handle, &parent_path, name))
            .map_err(|e| lookup_failed(&child_path, &e))?;

        // Get attributes for the child
        match self.block_on(self.backend.getattr(
            self.context.execution_id,
            self.context.volume_id,
            &child_path,
            self.context.container_uid,
            self.context.container_gid,
            self.context.workflow_execution_id,
        )) {
            Ok(attrs) => {
                let child_ino = self.known_inode(child_handle, child_path.clone())?;
                metrics::counter!("aegis_fuse_operations_total", "operation" => "lookup", "result" => "success").increment(1);
                Ok(self.with_pending_length(child_ino, self.convert_attrs(&attrs, child_ino)))
            }
            Err(e) => {
                // The FSAL's LOOKUP builds the child's handle without touching
                // storage, so a name the volume does not hold surfaces here, as
                // ENOENT; a stat that failed is EIO.
                metrics::counter!("aegis_fuse_operations_total", "operation" => "lookup", "result" => "error").increment(1);
                Err(lookup_failed(&child_path, &e))
            }
        }
    }

    /// MKDIR of `name` under the inode `parent`: the directory's inode is
    /// allocated with this mount's handle for its path, before the directory
    /// is made, so a mount with no room for it makes none.
    fn make_directory(&self, parent: u64, name: &str) -> Result<FileAttr, Errno> {
        debug!(parent = parent, name = %name, "FUSE MKDIR");

        let (_parent_handle, parent_path) = self.resolve_inode(parent).ok_or(Errno::ENOENT)?;

        let dir_path = Self::child_path(&parent_path, name);
        let child_ino = self.known_inode(self.handle_for(&dir_path), dir_path.clone())?;

        match self.block_on(self.backend.create_directory(
            self.context.execution_id,
            self.context.volume_id,
            &dir_path,
            &self.context.policy,
            self.context.workflow_execution_id,
        )) {
            Ok(()) => {
                let attr = FileAttr {
                    ino: INodeNo(child_ino),
                    size: 4096,
                    blocks: 8,
                    atime: SystemTime::now(),
                    mtime: SystemTime::now(),
                    ctime: SystemTime::now(),
                    crtime: SystemTime::now(),
                    kind: FuseFileType::Directory,
                    perm: 0o755,
                    nlink: 2,
                    uid: self.owner().uid,
                    gid: self.owner().gid,
                    rdev: 0,
                    blksize: 4096,
                    flags: 0,
                };
                metrics::counter!("aegis_fuse_operations_total", "operation" => "mkdir", "result" => "success").increment(1);
                Ok(attr)
            }
            Err(e) => {
                self.inode_table.give_back(child_ino, 1);
                error!(error = %e, "FUSE mkdir failed");
                metrics::counter!("aegis_fuse_operations_total", "operation" => "mkdir", "result" => "error").increment(1);
                Err(fsal_error_to_errno(&e))
            }
        }
    }

    /// READ of `size` bytes at `offset` from the inode `ino`, by the handle
    /// the inode was allocated with.
    fn read_data(&self, ino: u64, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
        debug!(ino = ino, offset = offset, size = size, "FUSE READ");

        self.flush_file(ino)?;
        let (handle, path) = self.resolve_inode(ino).ok_or(Errno::ENOENT)?;

        match self.block_on(self.backend.read(
            &handle,
            &path,
            &self.context.policy,
            offset,
            size as usize,
        )) {
            Ok(data) => {
                metrics::counter!("aegis_fuse_operations_total", "operation" => "read", "result" => "success").increment(1);
                metrics::counter!("aegis_fuse_bytes_read_total").increment(data.len() as u64);
                Ok(data)
            }
            Err(e) => {
                error!(error = %e, ino = ino, path = %path, "FUSE read failed");
                metrics::counter!("aegis_fuse_operations_total", "operation" => "read", "result" => "error").increment(1);
                Err(fsal_error_to_errno(&e))
            }
        }
    }

    /// READDIR of the inode `ino`: ".", "..", then each entry with the inode
    /// the kernel holds for it, or [`UNKNOWN_INODE`]. It gives none a new one:
    /// the kernel counts no lookup for a listed name, and gives none back.
    fn list_directory(&self, ino: u64) -> Result<Vec<(u64, FuseFileType, String)>, Errno> {
        debug!(ino = ino, "FUSE READDIR");

        let (_handle, dir_path) = self.resolve_inode(ino).ok_or(Errno::ENOENT)?;

        let entries = match self.block_on(self.backend.readdir(
            self.context.execution_id,
            self.context.volume_id,
            &dir_path,
            &self.context.policy,
            self.context.workflow_execution_id,
        )) {
            Ok(e) => e,
            Err(e) => {
                error!(error = %e, ino = ino, "FUSE readdir failed");
                metrics::counter!("aegis_fuse_operations_total", "operation" => "readdir", "result" => "error").increment(1);
                return Err(fsal_error_to_errno(&e));
            }
        };

        metrics::counter!("aegis_fuse_operations_total", "operation" => "readdir", "result" => "success").increment(1);

        // Build the full entry list: ".", "..", then directory contents
        let mut full_entries: Vec<(u64, FuseFileType, String)> =
            Vec::with_capacity(entries.len() + 2);
        full_entries.push((ino, FuseFileType::Directory, ".".to_string()));
        // Parent is self for root, otherwise we'd need parent tracking.
        // Using ino for ".." is a safe approximation — the kernel handles it.
        full_entries.push((ino, FuseFileType::Directory, "..".to_string()));

        for entry in &entries {
            let entry_path = Self::child_path(&dir_path, &entry.name);
            let child_ino = self
                .inode_table
                .find_by_path_hash(self.handle_for(&entry_path).path_hash)
                .unwrap_or(UNKNOWN_INODE);
            let kind = match entry.file_type {
                FileType::File => FuseFileType::RegularFile,
                FileType::Directory => FuseFileType::Directory,
                FileType::Symlink => FuseFileType::Symlink,
            };
            full_entries.push((child_ino, kind, entry.name.clone()));
        }

        Ok(full_entries)
    }

    /// OPENDIR: each open directory has a handle of its own, by which the
    /// mount keeps the list its reader is given.
    fn open_directory(&self) -> u64 {
        self.listings.open()
    }

    /// The list that a READDIR at `offset` of the open directory `fh` is
    /// answered from. A reader at the beginning is given the directory as it
    /// is now, and that list is kept: further on, a place names the entry it
    /// named when the pass began, whatever was made or removed since. A mount
    /// with no room to keep the list answers ENOMEM.
    fn directory_from(&self, ino: u64, fh: u64, offset: u64) -> Result<Arc<[Listed]>, Errno> {
        match self.listings.kept(fh) {
            Some(kept) if offset != 0 => Ok(kept),
            _ => {
                let listed = self.list_directory(ino)?;
                self.listings.keep(fh, listed).map_err(no_room_to_list)
            }
        }
    }

    /// RELEASEDIR: the list kept for the open directory `fh` goes.
    fn close_directory(&self, fh: u64) {
        self.listings.close(fh);
    }

    /// GETATTR of the inode `ino`: the volume root's synthetic attributes, or
    /// the attributes of the path the inode names.
    fn attributes(&self, ino: u64) -> Result<FileAttr, Errno> {
        debug!(ino = ino, "FUSE GETATTR");

        if ino == ROOT_INODE {
            // For the volume root, return synthetic attributes (same as NFS server pattern).
            // SeaweedFS may not have the directory yet (created lazily on first write).
            return Ok(self.root_attr());
        }

        let (_handle, path) = self.resolve_inode(ino).ok_or(Errno::ENOENT)?;

        match self.block_on(self.backend.getattr(
            self.context.execution_id,
            self.context.volume_id,
            &path,
            self.context.container_uid,
            self.context.container_gid,
            self.context.workflow_execution_id,
        )) {
            Ok(attrs) => {
                metrics::counter!("aegis_fuse_operations_total", "operation" => "getattr", "result" => "success").increment(1);
                Ok(self.with_pending_length(ino, self.convert_attrs(&attrs, ino)))
            }
            Err(e) => {
                warn!(error = %e, ino = ino, path = %path, "FUSE getattr failed");
                metrics::counter!("aegis_fuse_operations_total", "operation" => "getattr", "result" => "error").increment(1);
                Err(fsal_error_to_errno(&e))
            }
        }
    }

    /// WRITE of `data` at `offset` into the inode `ino`, by the handle the
    /// inode was allocated with.
    fn write_data(&self, ino: u64, offset: u64, data: &[u8]) -> Result<u32, Errno> {
        debug!(ino = ino, offset = offset, len = data.len(), "FUSE WRITE");

        self.resolve_inode(ino).ok_or(Errno::ENOENT)?;
        self.buffers
            .write(ino, offset, data, |at, bytes| self.pass_on(ino, at, bytes))?;
        metrics::counter!("aegis_fuse_bytes_written_total").increment(data.len() as u64);
        Ok(data.len() as u32)
    }

    /// Pass `data`, gathered for the inode `ino`, on to the backend at
    /// `offset`, by the path the inode names now.
    fn pass_on(&self, ino: u64, offset: u64, data: &[u8]) -> Result<(), Errno> {
        let (handle, path) = self.resolve_inode(ino).ok_or(Errno::ENOENT)?;
        match self.block_on(
            self.backend
                .write(&handle, &path, &self.context.policy, offset, data),
        ) {
            Ok(written) if written == data.len() => {
                metrics::counter!("aegis_fuse_operations_total", "operation" => "write", "result" => "success").increment(1);
                Ok(())
            }
            Ok(written) => {
                error!(
                    ino = ino,
                    written = written,
                    len = data.len(),
                    "FUSE write passed on short"
                );
                metrics::counter!("aegis_fuse_operations_total", "operation" => "write", "result" => "error").increment(1);
                Err(Errno::EIO)
            }
            Err(e) => {
                error!(error = %e, ino = ino, "FUSE write failed");
                metrics::counter!("aegis_fuse_operations_total", "operation" => "write", "result" => "error").increment(1);
                Err(fsal_error_to_errno(&e))
            }
        }
    }

    /// Pass the inode `ino`'s gathered bytes on: on `fsync`, on close, and
    /// before anything else reads or sets the file.
    fn flush_file(&self, ino: u64) -> Result<(), Errno> {
        self.buffers
            .flush(ino, |offset, data| self.pass_on(ino, offset, data))
    }

    /// Everything the volume's write-back queue holds on the serving host is
    /// in storage: fsync (ADR-036 Updates, storage step 4).
    fn sync_volume(&self) -> Result<(), Errno> {
        match self.block_on(self.backend.sync(
            self.context.execution_id,
            self.context.volume_id,
            self.context.workflow_execution_id,
        )) {
            Ok(()) => {
                metrics::counter!("aegis_fuse_operations_total", "operation" => "fsync", "result" => "success").increment(1);
                Ok(())
            }
            Err(e) => {
                error!(error = %e, "FUSE fsync failed");
                metrics::counter!("aegis_fuse_operations_total", "operation" => "fsync", "result" => "error").increment(1);
                Err(fsal_error_to_errno(&e))
            }
        }
    }

    /// `fsync` of the inode `ino`. One that fails is answered again by the
    /// file's next close (ADR-036 Updates, storage step 4).
    fn fsync_file(&self, ino: u64) -> Result<(), Errno> {
        let synced = self.flush_file(ino).and_then(|()| self.sync_volume());
        self.buffers.fsynced(ino, synced.is_err());
        synced
    }

    /// A close of the inode `ino`: its gathered bytes are passed on, and an
    /// `fsync` that failed since the last close is answered again.
    fn close_file(&self, ino: u64) -> Result<(), Errno> {
        let fsync_failed = self.buffers.take_fsync_failed(ino);
        self.flush_file(ino)?;
        if fsync_failed {
            return Err(Errno::EIO);
        }
        Ok(())
    }

    /// Pass every file's gathered bytes on: before a rename, and at unmount.
    fn flush_all_files(&self) -> Result<(), Errno> {
        self.buffers
            .flush_all(|ino, offset, data| self.pass_on(ino, offset, data))
    }

    /// `attr` of the inode `ino`, its length including its gathered bytes.
    fn with_pending_length(&self, ino: u64, mut attr: FileAttr) -> FileAttr {
        if let Some(end) = self.buffers.pending_end(ino) {
            attr.size = attr.size.max(end);
            attr.blocks = attr.size.div_ceil(512);
        }
        attr
    }

    /// SETATTR of the inode `ino`: a `mode` (`chmod`) is set through the
    /// FSAL, 0755 or 0644 and any other refused EPERM (ADR-036 Update
    /// `file-modes-2026-12-22`, M5); a `size` sets the file's length through
    /// the FSAL's truncate (an `O_TRUNC` open and `truncate(2)` arrive here
    /// as a size); then the attributes are read back. Owner and times are
    /// not stored: UID/GID squashing makes chown a no-op.
    fn set_attributes(
        &self,
        ino: u64,
        mode: Option<u32>,
        size: Option<u64>,
    ) -> Result<FileAttr, Errno> {
        debug!(ino = ino, mode = ?mode, size = ?size, "FUSE SETATTR");

        if ino == ROOT_INODE {
            return if size.is_some() {
                Err(Errno::EISDIR)
            } else if mode.is_some_and(|mode| mode & 0o7777 != 0o755) {
                Err(Errno::EPERM)
            } else {
                Ok(self.root_attr())
            };
        }

        let (handle, path) = self.resolve_inode(ino).ok_or(Errno::ENOENT)?;
        self.flush_file(ino)?;

        if let Some(mode) = mode {
            if let Err(e) =
                self.block_on(
                    self.backend
                        .set_mode(&handle, &path, &self.context.policy, mode),
                )
            {
                error!(error = %e, ino = ino, mode = mode, "FUSE chmod failed");
                metrics::counter!("aegis_fuse_operations_total", "operation" => "chmod", "result" => "error").increment(1);
                return Err(fsal_error_to_errno(&e));
            }
            metrics::counter!("aegis_fuse_operations_total", "operation" => "chmod", "result" => "success").increment(1);
        }

        if let Some(size) = size {
            if let Err(e) =
                self.block_on(
                    self.backend
                        .truncate(&handle, &path, &self.context.policy, size),
                )
            {
                error!(error = %e, ino = ino, size = size, "FUSE truncate failed");
                metrics::counter!("aegis_fuse_operations_total", "operation" => "truncate", "result" => "error").increment(1);
                return Err(fsal_error_to_errno(&e));
            }
            metrics::counter!("aegis_fuse_operations_total", "operation" => "truncate", "result" => "success").increment(1);
        }

        match self.block_on(self.backend.getattr(
            self.context.execution_id,
            self.context.volume_id,
            &path,
            self.context.container_uid,
            self.context.container_gid,
            self.context.workflow_execution_id,
        )) {
            Ok(attrs) => Ok(self.convert_attrs(&attrs, ino)),
            Err(e) => Err(fsal_error_to_errno(&e)),
        }
    }

    /// CREATE of the file `name` under the inode `parent`, with the `mode`
    /// it asks for after the umask, which the FSAL keeps as one of git's two
    /// (ADR-036 Update `file-modes-2026-12-22`, M5): the file's inode is
    /// allocated with this mount's handle for its path, before the file is
    /// made, so a mount with no room for it makes none; then its attributes
    /// are read.
    fn create_entry(&self, parent: u64, name: &str, mode: u32) -> Result<FileAttr, Errno> {
        debug!(parent = parent, name = %name, mode = mode, "FUSE CREATE");

        let (_parent_handle, parent_path) = self.resolve_inode(parent).ok_or(Errno::ENOENT)?;

        let file_path = Self::child_path(&parent_path, name);
        let child_ino = self.known_inode(self.handle_for(&file_path), file_path.clone())?;

        if let Err(e) = self.block_on(self.backend.create_file(
            self.context.execution_id,
            self.context.volume_id,
            &file_path,
            mode,
            &self.context.policy,
            self.context.workflow_execution_id,
        )) {
            self.inode_table.give_back(child_ino, 1);
            error!(error = %e, "FUSE create failed");
            metrics::counter!("aegis_fuse_operations_total", "operation" => "create", "result" => "error").increment(1);
            return Err(fsal_error_to_errno(&e));
        }

        // Get attrs for the newly created file
        let attr = match self.block_on(self.backend.getattr(
            self.context.execution_id,
            self.context.volume_id,
            &file_path,
            self.context.container_uid,
            self.context.container_gid,
            self.context.workflow_execution_id,
        )) {
            Ok(attrs) => self.convert_attrs(&attrs, child_ino),
            Err(e) => {
                // File was created but stat failed — unlikely but handle gracefully.
                // Return a synthetic file attr rather than failing.
                warn!(error = %e, path = %file_path, "FUSE create getattr failed — using synthetic attrs");
                FileAttr {
                    ino: INodeNo(child_ino),
                    size: 0,
                    blocks: 0,
                    atime: SystemTime::now(),
                    mtime: SystemTime::now(),
                    ctime: SystemTime::now(),
                    crtime: SystemTime::now(),
                    kind: FuseFileType::RegularFile,
                    perm: 0o644,
                    nlink: 1,
                    uid: self.owner().uid,
                    gid: self.owner().gid,
                    rdev: 0,
                    blksize: 4096,
                    flags: 0,
                }
            }
        };
        metrics::counter!("aegis_fuse_operations_total", "operation" => "create", "result" => "success").increment(1);
        Ok(attr)
    }

    /// UNLINK of the file `name` under the inode `parent`.
    fn remove_file(&self, parent: u64, name: &str) -> Result<(), Errno> {
        debug!(parent = parent, name = %name, "FUSE UNLINK");

        let (_parent_handle, parent_path) = self.resolve_inode(parent).ok_or(Errno::ENOENT)?;

        let file_path = Self::child_path(&parent_path, name);

        match self.block_on(self.backend.delete_file(
            self.context.execution_id,
            self.context.volume_id,
            &file_path,
            &self.context.policy,
            self.context.workflow_execution_id,
        )) {
            Ok(()) => {
                if let Some(ino) = self
                    .inode_table
                    .find_by_path_hash(self.handle_for(&file_path).path_hash)
                {
                    self.buffers.discard(ino);
                }
                self.inode_table.forget(&file_path);
                metrics::counter!("aegis_fuse_operations_total", "operation" => "unlink", "result" => "success").increment(1);
                Ok(())
            }
            Err(e) => {
                error!(error = %e, "FUSE unlink failed");
                metrics::counter!("aegis_fuse_operations_total", "operation" => "unlink", "result" => "error").increment(1);
                Err(fsal_error_to_errno(&e))
            }
        }
    }

    /// RMDIR of the directory `name` under the inode `parent`.
    fn remove_directory(&self, parent: u64, name: &str) -> Result<(), Errno> {
        debug!(parent = parent, name = %name, "FUSE RMDIR");

        let (_parent_handle, parent_path) = self.resolve_inode(parent).ok_or(Errno::ENOENT)?;

        let dir_path = Self::child_path(&parent_path, name);

        // RMDIR removes only an empty directory. git counts on ENOTEMPTY: it
        // removes a file, then tries `rmdir` of each directory above it. The
        // storage refuses one that holds anything, also what was written since
        // this look. The look stays because this daemon is installed apart
        // from the orchestrator that answers it, and one from before that
        // refusal deletes a directory with everything in it.
        match self.block_on(self.backend.readdir(
            self.context.execution_id,
            self.context.volume_id,
            &dir_path,
            &self.context.policy,
            self.context.workflow_execution_id,
        )) {
            Ok(entries) if !entries.is_empty() => {
                debug!(path = %dir_path, entries = entries.len(), "FUSE RMDIR of a directory that is not empty");
                metrics::counter!("aegis_fuse_operations_total", "operation" => "rmdir", "result" => "error").increment(1);
                return Err(Errno::ENOTEMPTY);
            }
            Ok(_) => {}
            Err(e) => {
                error!(error = %e, "FUSE rmdir failed");
                metrics::counter!("aegis_fuse_operations_total", "operation" => "rmdir", "result" => "error").increment(1);
                return Err(fsal_error_to_errno(&e));
            }
        }

        match self.block_on(self.backend.delete_directory(
            self.context.execution_id,
            self.context.volume_id,
            &dir_path,
            &self.context.policy,
            self.context.workflow_execution_id,
        )) {
            Ok(()) => {
                self.inode_table.forget(&dir_path);
                metrics::counter!("aegis_fuse_operations_total", "operation" => "rmdir", "result" => "success").increment(1);
                Ok(())
            }
            Err(e) => {
                error!(error = %e, "FUSE rmdir failed");
                metrics::counter!("aegis_fuse_operations_total", "operation" => "rmdir", "result" => "error").increment(1);
                Err(fsal_error_to_errno(&e))
            }
        }
    }

    /// RENAME of `name` under the inode `parent` to `newname` under the
    /// inode `newparent`.
    fn rename_entry(
        &self,
        parent: u64,
        name: &str,
        newparent: u64,
        newname: &str,
    ) -> Result<(), Errno> {
        debug!(
            parent = parent,
            name = %name,
            newparent = newparent,
            newname = %newname,
            "FUSE RENAME"
        );

        let (_from_handle, from_parent_path) = self.resolve_inode(parent).ok_or(Errno::ENOENT)?;
        let (_to_handle, to_parent_path) = self.resolve_inode(newparent).ok_or(Errno::ENOENT)?;

        let from_path = Self::child_path(&from_parent_path, name);
        let to_path = Self::child_path(&to_parent_path, newname);

        // The storage moves what it holds: every file's gathered bytes are
        // there first, the moved file's and those of any file under a moved
        // directory.
        self.flush_all_files()?;

        let room = self
            .inode_table
            .room_to_rename(&from_path, &to_path)
            .map_err(no_room)?;
        let renamed = self.block_on(self.backend.rename(
            self.context.execution_id,
            self.context.volume_id,
            &from_path,
            &to_path,
            &self.context.policy,
            self.context.workflow_execution_id,
        ));
        self.inode_table.return_room(room);
        match renamed {
            Ok(()) => {
                // The kernel keeps the moved entry's inode under its new
                // name: the inode names the new path from now on.
                self.inode_table
                    .rename(&from_path, &to_path, |path| self.handle_for(path));
                metrics::counter!("aegis_fuse_operations_total", "operation" => "rename", "result" => "success").increment(1);
                Ok(())
            }
            Err(e) => {
                error!(error = %e, "FUSE rename failed");
                metrics::counter!("aegis_fuse_operations_total", "operation" => "rename", "result" => "error").increment(1);
                Err(fsal_error_to_errno(&e))
            }
        }
    }
}

impl Filesystem for FuseFsal {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        if self.is_degraded() {
            reply.error(Errno::EIO);
            return;
        }
        let _guard = OpGuard::enter(self);
        let name_str = match name.to_str() {
            Some(n) => n,
            None => {
                reply.error(Errno::EINVAL);
                return;
            }
        };

        match self.lookup_entry(parent.into(), name_str) {
            Ok(fuse_attr) => reply.entry(&FUSE_TTL, &fuse_attr, Generation(0)),
            Err(errno) => reply.error(errno),
        }
    }

    /// Answered to nobody, and so handled on a degraded mount as well.
    /// `batch_forget` calls this for each inode.
    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        let _guard = OpGuard::enter(self);
        self.forget_inode(ino.into(), nlookup);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        if self.is_degraded() {
            reply.error(Errno::EIO);
            return;
        }
        let _guard = OpGuard::enter(self);
        match self.attributes(ino.into()) {
            Ok(attr) => reply.attr(&FUSE_TTL, &attr),
            Err(errno) => reply.error(errno),
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        if self.is_degraded() {
            reply.error(Errno::EIO);
            return;
        }
        let _guard = OpGuard::enter(self);
        match self.read_data(ino.into(), offset, size) {
            Ok(data) => reply.data(&data),
            Err(errno) => reply.error(errno),
        }
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        if self.is_degraded() {
            reply.error(Errno::EIO);
            return;
        }
        let _guard = OpGuard::enter(self);
        match self.write_data(ino.into(), offset, data) {
            Ok(written) => reply.written(written),
            Err(errno) => reply.error(errno),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        if self.is_degraded() {
            reply.error(Errno::EIO);
            return;
        }
        let _guard = OpGuard::enter(self);
        let entries = match self.directory_from(ino.into(), fh.0, offset) {
            Ok(entries) => entries,
            Err(errno) => {
                reply.error(errno);
                return;
            }
        };

        // Skip entries before offset and add remaining
        for (i, (child_ino, kind, name)) in entries.iter().enumerate().skip(offset as usize) {
            // reply.add returns true when the buffer is full
            if reply.add(INodeNo(*child_ino), (i + 1) as u64, *kind, name) {
                break;
            }
        }

        reply.ok();
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _flags: i32,
        reply: fuser::ReplyCreate,
    ) {
        if self.is_degraded() {
            reply.error(Errno::EIO);
            return;
        }
        let _guard = OpGuard::enter(self);
        let name_str = match name.to_str() {
            Some(n) => n,
            None => {
                reply.error(Errno::EINVAL);
                return;
            }
        };

        match self.create_entry(parent.into(), name_str, mode & !umask) {
            Ok(attr) => reply.created(
                &FUSE_TTL,
                &attr,
                Generation(0),
                FileHandle(0),
                FopenFlags::empty(),
            ),
            Err(errno) => reply.error(errno),
        }
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        if self.is_degraded() {
            reply.error(Errno::EIO);
            return;
        }
        let _guard = OpGuard::enter(self);
        let name_str = match name.to_str() {
            Some(n) => n,
            None => {
                reply.error(Errno::EINVAL);
                return;
            }
        };

        match self.make_directory(parent.into(), name_str) {
            Ok(attr) => reply.entry(&FUSE_TTL, &attr, Generation(0)),
            Err(errno) => reply.error(errno),
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: fuser::ReplyEmpty) {
        if self.is_degraded() {
            reply.error(Errno::EIO);
            return;
        }
        let _guard = OpGuard::enter(self);
        let name_str = match name.to_str() {
            Some(n) => n,
            None => {
                reply.error(Errno::EINVAL);
                return;
            }
        };

        match self.remove_file(parent.into(), name_str) {
            Ok(()) => reply.ok(),
            Err(errno) => reply.error(errno),
        }
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: fuser::ReplyEmpty) {
        if self.is_degraded() {
            reply.error(Errno::EIO);
            return;
        }
        let _guard = OpGuard::enter(self);
        let name_str = match name.to_str() {
            Some(n) => n,
            None => {
                reply.error(Errno::EINVAL);
                return;
            }
        };

        match self.remove_directory(parent.into(), name_str) {
            Ok(()) => reply.ok(),
            Err(errno) => reply.error(errno),
        }
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        _flags: RenameFlags,
        reply: fuser::ReplyEmpty,
    ) {
        if self.is_degraded() {
            reply.error(Errno::EIO);
            return;
        }
        let _guard = OpGuard::enter(self);
        let name_str = match name.to_str() {
            Some(n) => n,
            None => {
                reply.error(Errno::EINVAL);
                return;
            }
        };
        let newname_str = match newname.to_str() {
            Some(n) => n,
            None => {
                reply.error(Errno::EINVAL);
                return;
            }
        };

        match self.rename_entry(parent.into(), name_str, newparent.into(), newname_str) {
            Ok(()) => reply.ok(),
            Err(errno) => reply.error(errno),
        }
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<fuser::TimeOrNow>,
        _mtime: Option<fuser::TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        if self.is_degraded() {
            reply.error(Errno::EIO);
            return;
        }
        let _guard = OpGuard::enter(self);
        match self.set_attributes(ino.into(), mode, size) {
            Ok(attr) => reply.attr(&FUSE_TTL, &attr),
            Err(errno) => reply.error(errno),
        }
    }

    fn open(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: fuser::ReplyOpen) {
        // Stateless open — all I/O goes through read/write with inode lookup.
        // Return fh=0, no special flags.
        let ino: u64 = ino.into();
        debug!(ino = ino, "FUSE OPEN (stateless)");
        reply.opened(FileHandle(0), FopenFlags::empty());
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: fuser::ReplyOpen) {
        let ino: u64 = ino.into();
        let fh = self.open_directory();
        debug!(ino = ino, fh = fh, "FUSE OPENDIR");
        reply.opened(FileHandle(fh), FopenFlags::empty());
    }

    /// Answered on a degraded mount as well: the kept list goes either way.
    fn releasedir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        reply: fuser::ReplyEmpty,
    ) {
        self.close_directory(fh.0);
        reply.ok();
    }

    fn flush(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        reply: fuser::ReplyEmpty,
    ) {
        // Every close of a file descriptor: the file's gathered bytes are
        // passed on, and an error doing so is the error `close(2)` answers.
        let ino: u64 = ino.into();
        debug!(ino = ino, "FUSE FLUSH");
        let _guard = OpGuard::enter(self);
        match self.close_file(ino) {
            Ok(()) => {
                metrics::counter!("aegis_fuse_operations_total", "operation" => "flush", "result" => "success").increment(1);
                reply.ok();
            }
            Err(errno) => {
                metrics::counter!("aegis_fuse_operations_total", "operation" => "flush", "result" => "error").increment(1);
                reply.error(errno);
            }
        }
    }

    fn fsync(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: fuser::ReplyEmpty,
    ) {
        let ino: u64 = ino.into();
        debug!(ino = ino, "FUSE FSYNC");
        let _guard = OpGuard::enter(self);
        match self.fsync_file(ino) {
            Ok(()) => reply.ok(),
            Err(errno) => reply.error(errno),
        }
    }

    fn fsyncdir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: fuser::ReplyEmpty,
    ) {
        debug!("FUSE FSYNCDIR");
        let _guard = OpGuard::enter(self);
        match self.sync_volume() {
            Ok(()) => reply.ok(),
            Err(errno) => reply.error(errno),
        }
    }

    fn release(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: fuser::ReplyEmpty,
    ) {
        // The last close of the file: `flush` has passed its bytes on; any
        // written since, through a descriptor shared by `mmap` or `fork`,
        // are passed on here.
        let _guard = OpGuard::enter(self);
        match self.flush_file(ino.into()) {
            Ok(()) => reply.ok(),
            Err(errno) => reply.error(errno),
        }
    }

    fn destroy(&mut self) {
        // The mount is going away: every file's gathered bytes are passed on.
        if let Err(errno) = self.flush_all_files() {
            error!(errno = ?errno, "FUSE unmount could not pass written bytes on");
        }
    }

    fn access(&self, _req: &Request, _ino: INodeNo, _mask: AccessFlags, reply: fuser::ReplyEmpty) {
        // All access control is handled by FSAL policy enforcement.
        // DefaultPermissions mount option handles basic kernel checks.
        reply.ok();
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Error mapping
// ─────────────────────────────────────────────────────────────────────────────

/// Create `path` and each missing parent with mode 0700 (less the umask), so
/// no other host user can list or reach into a volume's mount
/// (aegis-architecture ITEM-10; ADR-107 D8). A directory that already exists
/// is left as it is: it may be a live mount, whose mode the FSAL owns.
fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

/// What a mount answers when it has no room for another path.
fn no_room(e: NoRoom) -> Errno {
    debug!(error = %e, "FUSE mount at its limit");
    metrics::counter!("aegis_mount_paths_refused_total", "transport" => "fuse").increment(1);
    Errno::ENOMEM
}

/// What a mount answers when it has no room to keep another listing.
fn no_room_to_list(_: NoRoom) -> Errno {
    debug!("FUSE mount at its limit for kept listings");
    metrics::counter!("aegis_mount_listings_refused_total", "transport" => "fuse").increment(1);
    Errno::ENOMEM
}

/// The errno a LOOKUP that failed is answered with, said in the log. A name
/// the volume does not hold is looked up all the time (git probes for many),
/// and is said at debug. Any other failure reaches the step as an error of a
/// file that may well be there, so it is said with the path and the
/// backend's own answer (ITEM-566: a `cp` got "Input/output error" from a
/// stat, and the mount's log had no line for it).
fn lookup_failed(path: &str, e: &crate::domain::fsal::FsalError) -> Errno {
    use crate::domain::fsal::FsalError;
    use crate::domain::storage::StorageError;
    match e {
        FsalError::VolumeNotFound(_)
        | FsalError::VolumeNotAttached(_)
        | FsalError::Storage(StorageError::FileNotFound(_) | StorageError::NotFound(_)) => {
            debug!(error = %e, path = %path, "FUSE lookup: the name is not there");
        }
        _ => error!(error = %e, path = %path, "FUSE lookup failed"),
    }
    fsal_error_to_errno(e)
}

/// Map FSAL errors to fuser `Errno` values for FUSE responses.
///
/// A name the volume does not hold is ENOENT; a storage read that failed is
/// EIO, never ENOENT, since git acts on "no such file" (it writes the file
/// afresh, or treats a ref as absent).
fn fsal_error_to_errno(e: &crate::domain::fsal::FsalError) -> Errno {
    use crate::domain::fsal::FsalError;
    use crate::domain::storage::StorageError;
    match e {
        FsalError::UnauthorizedAccess { .. } => Errno::EACCES,
        FsalError::VolumeNotFound(_) => Errno::ENOENT,
        FsalError::VolumeNotAttached(_) => Errno::ENOENT,
        FsalError::PathSanitization(_) => Errno::EINVAL,
        FsalError::Storage(StorageError::FileNotFound(_) | StorageError::NotFound(_)) => {
            Errno::ENOENT
        }
        // A mode a volume file does not keep (`chmod`; ADR-036 Update
        // `file-modes-2026-12-22`, M5).
        FsalError::Storage(StorageError::PermissionDenied(_)) => Errno::EPERM,
        FsalError::Storage(StorageError::NotEmpty(_)) => Errno::ENOTEMPTY,
        FsalError::Storage(_) => Errno::EIO,
        FsalError::PolicyViolation(_) => Errno::EACCES,
        FsalError::InvalidFileHandle => Errno::ESTALE,
        FsalError::HandleDeserialization(_) => Errno::EIO,
        FsalError::QuotaExceeded { .. } => Errno::ENOSPC,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::execution::ExecutionId;
    use crate::domain::fsal::{AegisFileHandle, FsalAccessPolicy, FsalError};
    use crate::domain::storage::{DirEntry, FileAttributes};
    use crate::domain::volume::VolumeId;
    use async_trait::async_trait;

    // ── Stub backend ──────────────────────────────────────────────────────────

    /// Minimal no-op `FsalBackend` used only to construct `FuseFsal` in tests.
    struct StubBackend;

    #[async_trait]
    impl FsalBackend for StubBackend {
        async fn sync(
            &self,
            _: ExecutionId,
            _: VolumeId,
            _: Option<uuid::Uuid>,
        ) -> Result<(), FsalError> {
            Ok(())
        }

        async fn getattr(
            &self,
            _: ExecutionId,
            _: VolumeId,
            _: &str,
            _: u32,
            _: u32,
            _: Option<uuid::Uuid>,
        ) -> Result<FileAttributes, FsalError> {
            unimplemented!("stub")
        }

        async fn lookup(
            &self,
            _: &AegisFileHandle,
            _: &str,
            _: &str,
        ) -> Result<AegisFileHandle, FsalError> {
            unimplemented!("stub")
        }

        async fn readdir(
            &self,
            _: ExecutionId,
            _: VolumeId,
            _: &str,
            _: &FsalAccessPolicy,
            _: Option<uuid::Uuid>,
        ) -> Result<Vec<DirEntry>, FsalError> {
            unimplemented!("stub")
        }

        async fn read(
            &self,
            _: &AegisFileHandle,
            _: &str,
            _: &FsalAccessPolicy,
            _: u64,
            _: usize,
        ) -> Result<Vec<u8>, FsalError> {
            unimplemented!("stub")
        }

        async fn write(
            &self,
            _: &AegisFileHandle,
            _: &str,
            _: &FsalAccessPolicy,
            _: u64,
            _: &[u8],
        ) -> Result<usize, FsalError> {
            unimplemented!("stub")
        }

        async fn truncate(
            &self,
            _: &AegisFileHandle,
            _: &str,
            _: &FsalAccessPolicy,
            _: u64,
        ) -> Result<(), FsalError> {
            unimplemented!("stub")
        }

        async fn create_file(
            &self,
            _: ExecutionId,
            _: VolumeId,
            _: &str,
            _: u32,
            _: &FsalAccessPolicy,
            _: Option<uuid::Uuid>,
        ) -> Result<AegisFileHandle, FsalError> {
            unimplemented!("stub")
        }

        async fn set_mode(
            &self,
            _: &AegisFileHandle,
            _: &str,
            _: &FsalAccessPolicy,
            _: u32,
        ) -> Result<(), FsalError> {
            unimplemented!("stub")
        }

        async fn create_directory(
            &self,
            _: ExecutionId,
            _: VolumeId,
            _: &str,
            _: &FsalAccessPolicy,
            _: Option<uuid::Uuid>,
        ) -> Result<(), FsalError> {
            unimplemented!("stub")
        }

        async fn delete_file(
            &self,
            _: ExecutionId,
            _: VolumeId,
            _: &str,
            _: &FsalAccessPolicy,
            _: Option<uuid::Uuid>,
        ) -> Result<(), FsalError> {
            unimplemented!("stub")
        }

        async fn delete_directory(
            &self,
            _: ExecutionId,
            _: VolumeId,
            _: &str,
            _: &FsalAccessPolicy,
            _: Option<uuid::Uuid>,
        ) -> Result<(), FsalError> {
            unimplemented!("stub")
        }

        async fn rename(
            &self,
            _: ExecutionId,
            _: VolumeId,
            _: &str,
            _: &str,
            _: &FsalAccessPolicy,
            _: Option<uuid::Uuid>,
        ) -> Result<(), FsalError> {
            unimplemented!("stub")
        }
    }

    // ── Helper ────────────────────────────────────────────────────────────────

    /// Build a `FuseFsal` with the given runtime handle and a stub backend.
    fn make_fuse_fsal(runtime: tokio::runtime::Handle) -> FuseFsal {
        make_fuse_fsal_for(runtime, 1000, 1000)
    }

    /// Build a `FuseFsal` for a mount request naming `container_uid:container_gid`.
    fn make_fuse_fsal_for(
        runtime: tokio::runtime::Handle,
        container_uid: u32,
        container_gid: u32,
    ) -> FuseFsal {
        FuseFsal {
            backend: Arc::new(StubBackend),
            context: FuseVolumeContext {
                execution_id: ExecutionId::new(),
                volume_id: VolumeId::new(),
                workflow_execution_id: None,
                container_uid,
                container_gid,
                policy: FsalAccessPolicy::default(),
            },
            inode_table: Arc::new(InodeTable::new()),
            runtime,
            last_completed_op_at: Arc::new(AtomicU64::new(0)),
            in_flight_ops: Arc::new(AtomicU32::new(0)),
            degraded: Arc::new(AtomicBool::new(false)),
            buffers: WriteBuffers::new(WRITE_BUFFER_FLUSH_AT),
            listings: DirListings::new(),
        }
    }

    // ── Regression test ───────────────────────────────────────────────────────

    /// Regression: `FuseFsal::block_on` must work on OS threads that have no
    /// Tokio runtime context (as is the case for threads spawned by
    /// `fuser::spawn_mount2`).
    ///
    /// Before the fix, `block_on` called `Handle::current()` which panics on
    /// any thread without a Tokio runtime. After the fix, the handle is captured
    /// before mounting and stored in `FuseFsal::runtime`, so FUSE callback
    /// threads can safely use it.
    #[test]
    fn block_on_works_from_non_tokio_thread() {
        // Build a multi-thread Tokio runtime to act as the "outer" runtime that
        // would normally be running the orchestrator (i.e. the runtime context
        // that exists *before* spawn_mount2 is called).
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .expect("failed to build tokio runtime");

        // Capture the handle while we're inside the runtime context — this
        // mirrors exactly what `FuseFsalDaemon::mount()` now does.
        let handle = rt.handle().clone();

        // Construct FuseFsal with the captured handle (simulates post-fix code).
        let fsal = make_fuse_fsal(handle);

        // Spawn a plain OS thread (no Tokio context) — this simulates a FUSE
        // callback thread created by fuser::spawn_mount2.
        let result = std::thread::spawn(move || {
            // This would panic with "there is no reactor running" before the fix.
            fsal.block_on(async { 42_u32 })
        })
        .join()
        .expect("thread panicked — block_on failed on non-Tokio thread");

        assert_eq!(result, 42, "block_on must return the future's output");

        rt.shutdown_background();
    }

    /// Regression: `OpGuard::enter` must increment `in_flight_ops` on
    /// construction and `Drop` must update `last_completed_op_at` and
    /// decrement `in_flight_ops` even on early returns. This is what allows
    /// the per-mount supervisor task to reliably detect stuck callbacks
    /// without missing decrements on error paths.
    #[test]
    fn op_guard_increments_and_drops_correctly() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("rt");
        let fs = make_fuse_fsal(rt.handle().clone());
        assert_eq!(fs.in_flight_ops.load(Ordering::SeqCst), 0);
        let before = fs.last_completed_op_at.load(Ordering::SeqCst);

        {
            let _g = OpGuard::enter(&fs);
            assert_eq!(fs.in_flight_ops.load(Ordering::SeqCst), 1);
        }

        assert_eq!(fs.in_flight_ops.load(Ordering::SeqCst), 0);
        let after = fs.last_completed_op_at.load(Ordering::SeqCst);
        assert!(
            after >= before,
            "Drop must update last_completed_op_at (before={before}, after={after})"
        );
    }

    /// Regression: when `degraded` is true, `is_degraded()` must return true
    /// so callbacks can short-circuit to EIO instead of enqueuing more work
    /// behind a wedged backend. The supervisor task drives this transition;
    /// here we set it synthetically to test the readback path that every
    /// FUSE callback uses.
    #[test]
    fn degraded_flag_is_observable_by_callbacks() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("rt");
        let fs = make_fuse_fsal(rt.handle().clone());
        assert!(!fs.is_degraded(), "fresh mount must not be degraded");
        fs.degraded.store(true, Ordering::SeqCst);
        assert!(
            fs.is_degraded(),
            "callbacks must see the degraded flag and short-circuit to EIO"
        );
    }

    /// Regression (eval-long-doc-agent, execution ff93baf9): a mount whose
    /// request names the container's root reports every inode as owned by the
    /// identity that root has on the host, this daemon's own, so the kernel's
    /// `default_permissions` check lets the container's root write a
    /// read-write volume. Before the fix the mount reported the request's
    /// identity unchanged, an owner the container's root is not on the host.
    #[test]
    fn a_root_containers_mount_is_owned_by_the_daemons_own_identity() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("rt");
        let fs = make_fuse_fsal_for(rt.handle().clone(), 0, 0);
        // SAFETY: geteuid and getegid have no preconditions and cannot fail.
        let (daemon_uid, daemon_gid) = unsafe { (libc::geteuid(), libc::getegid()) };

        let root = fs.root_attr();
        assert_eq!(
            (root.uid, root.gid, root.perm),
            (daemon_uid, daemon_gid, 0o755),
            "the volume root is owned by the daemon's identity, mode 0755"
        );

        let file = fs.convert_attrs(
            &FileAttributes {
                file_type: FileType::File,
                size: 4,
                mtime: 0,
                atime: 0,
                ctime: 0,
                mode: 0o644,
                uid: 1000,
                gid: 1000,
                nlink: 1,
            },
            7,
        );
        assert_eq!(
            (file.uid, file.gid, file.perm),
            (daemon_uid, daemon_gid, 0o644),
            "a file is owned by the daemon's identity and keeps the storage layer's mode"
        );
    }

    /// The rule for a rootless and a rootful runtime. Under rootless Podman
    /// the daemon runs as the unprivileged user that runs Podman (production:
    /// `aegis`, uid 1003), and the container's root is that user on the host;
    /// under a rootful runtime the daemon and the container's root are both
    /// root. A non-root identity is reported as the request names it.
    #[test]
    fn mount_owner_follows_the_container_root_under_rootless_and_rootful_runtimes() {
        // Rootless Podman: the agent path's request names root, 0:0.
        assert_eq!(
            MountOwner::for_container(0, 0, 1003, 1003),
            MountOwner {
                uid: 1003,
                gid: 1003
            }
        );
        // Rootful runtime: the daemon runs as root.
        assert_eq!(
            MountOwner::for_container(0, 0, 0, 0),
            MountOwner { uid: 0, gid: 0 }
        );
        // A container process with its own non-root identity, either runtime.
        assert_eq!(
            MountOwner::for_container(65534, 65534, 1003, 1003),
            MountOwner {
                uid: 65534,
                gid: 65534
            }
        );
        assert_eq!(
            MountOwner::for_container(1000, 0, 0, 0),
            MountOwner { uid: 1000, gid: 0 }
        );
    }

    /// A request naming a non-root identity is reported as it names it.
    #[test]
    fn a_non_root_identity_is_reported_as_the_request_names_it() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("rt");
        let fs = make_fuse_fsal_for(rt.handle().clone(), 65534, 65534);
        let root = fs.root_attr();
        assert_eq!((root.uid, root.gid), (65534, 65534));
    }

    /// Regression: the supervisor task must mark a mount degraded when ops
    /// have been in-flight longer than `STUCK_OP_THRESHOLD_MS`. We simulate
    /// this directly against the registry rather than spawning the real
    /// supervisor (which would require coordinating with the FUSE session
    /// lifecycle).
    #[tokio::test]
    async fn degraded_registry_records_stuck_mount() {
        let registry = new_degraded_mount_registry();
        let key = mount_key("exec-stuck", "vol-stuck");
        assert_eq!(registry.read().await.len(), 0);

        registry.write().await.insert(
            key.clone(),
            DegradedReason {
                reason: "test stuck".into(),
                since: SystemTime::now(),
            },
        );

        assert_eq!(registry.read().await.len(), 1);
        assert!(registry.read().await.contains_key(&key));
    }

    /// Regression (clone-work-tree-io-error): on a SeaweedFS volume the
    /// LOOKUP of a directory the shell made (`git clone` making `.git`)
    /// answered a regular file, because the filer's `stat` reported every
    /// path as one; the kernel then failed git's next `mkdir` under it with
    /// EIO. The fake filer answers as SeaweedFS does: MKDIR as its own mkdir
    /// (`POST <dir>/`), a HEAD of the directory with 200, and its metadata
    /// with `os.ModeDir` in `Mode`.
    #[test]
    fn a_directory_made_through_the_mount_looks_up_as_a_directory_on_seaweedfs() {
        use crate::domain::events::StorageEvent;
        use crate::domain::fsal::EventPublisher;
        use crate::domain::repository::VolumeRepository;
        use crate::domain::volume::{
            FilerEndpoint, StorageClass, TenantId, Volume, VolumeBackend, VolumeOwnership,
            VolumeStatus,
        };
        use crate::infrastructure::repositories::InMemoryVolumeRepository;
        use crate::infrastructure::storage::seaweedfs::SeaweedFSAdapter;

        struct NoEvents;

        #[async_trait]
        impl EventPublisher for NoEvents {
            async fn publish_storage_event(&self, _: StorageEvent) {}
        }

        let volume_id = VolumeId::new();
        let remote_path = format!("/volumes/{volume_id}");
        let git_dir = format!("{remote_path}/.git");

        let mut filer = mockito::Server::new();
        filer
            .mock("POST", format!("{git_dir}/").as_str())
            .with_status(201)
            .with_body(r#"{"name":".git"}"#)
            .create();
        filer
            .mock("HEAD", git_dir.as_str())
            .with_status(200)
            .create();
        filer
            .mock("GET", git_dir.as_str())
            .match_query(mockito::Matcher::UrlEncoded(
                "metadata".into(),
                "true".into(),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(format!(
                r#"{{"FullPath":"{git_dir}","Mtime":"2026-10-11T14:27:33Z","Mode":2147484141,"FileSize":0}}"#
            ))
            .create();

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");

        let step = ExecutionId::new();
        let volume = Volume {
            id: volume_id,
            name: "repo".to_string(),
            tenant_id: TenantId::consumer(),
            storage_class: StorageClass::persistent(),
            backend: VolumeBackend::SeaweedFS {
                filer_endpoint: FilerEndpoint::new(filer.url()).unwrap(),
                remote_path,
            },
            size_limit_bytes: 1_000_000,
            status: VolumeStatus::Available,
            ownership: VolumeOwnership::execution(step),
            created_at: chrono::Utc::now(),
            attached_at: None,
            detached_at: None,
            expires_at: None,
            host_node_id: None,
        };
        let repo = Arc::new(InMemoryVolumeRepository::new());
        rt.block_on(repo.save(&volume)).expect("volume saved");
        let fsal = Arc::new(AegisFSAL::new(
            Arc::new(SeaweedFSAdapter::new(filer.url())),
            repo as Arc<dyn VolumeRepository>,
            Arc::new(parking_lot::RwLock::new(HashMap::new())),
            Arc::new(NoEvents),
        ));

        let mount = FuseFsal {
            backend: Arc::new(DirectFsalBackend(fsal)),
            context: FuseVolumeContext {
                execution_id: step,
                volume_id,
                workflow_execution_id: None,
                container_uid: 0,
                container_gid: 0,
                policy: FsalAccessPolicy {
                    read: vec!["/**".to_string()],
                    write: vec!["/**".to_string()],
                },
            },
            inode_table: Arc::new(InodeTable::new()),
            runtime: rt.handle().clone(),
            last_completed_op_at: Arc::new(AtomicU64::new(0)),
            in_flight_ops: Arc::new(AtomicU32::new(0)),
            degraded: Arc::new(AtomicBool::new(false)),
            buffers: WriteBuffers::new(WRITE_BUFFER_FLUSH_AT),
            listings: DirListings::new(),
        };

        mount
            .make_directory(ROOT_INODE, ".git")
            .expect("mkdir .git");
        let looked_up = mount
            .lookup_entry(ROOT_INODE, ".git")
            .map(|attr| attr.kind)
            .map_err(|errno| format!("{errno:?}"));

        assert_eq!(
            looked_up,
            Ok(FuseFileType::Directory),
            "LOOKUP of the directory the shell made did not answer a directory"
        );
    }

    /// Regression (`forge-clone-index-pack-failed`): SETATTR ignored its
    /// size, so an `O_TRUNC` open or `truncate(2)` through the mount left the
    /// file as it was. A SETATTR with a size sets the file's length on the
    /// filer: size 3 of a 10-byte file PUTs its first 3 bytes.
    #[test]
    fn setattr_with_a_size_truncates_the_file_on_seaweedfs() {
        use crate::domain::events::StorageEvent;
        use crate::domain::fsal::EventPublisher;
        use crate::domain::repository::VolumeRepository;
        use crate::domain::volume::{
            FilerEndpoint, StorageClass, TenantId, Volume, VolumeBackend, VolumeOwnership,
            VolumeStatus,
        };
        use crate::infrastructure::repositories::InMemoryVolumeRepository;
        use crate::infrastructure::storage::seaweedfs::SeaweedFSAdapter;

        struct NoEvents;

        #[async_trait]
        impl EventPublisher for NoEvents {
            async fn publish_storage_event(&self, _: StorageEvent) {}
        }

        let volume_id = VolumeId::new();
        let remote_path = format!("/volumes/{volume_id}");
        let file = format!("{remote_path}/FETCH_HEAD");

        let mut filer = mockito::Server::new();
        filer
            .mock("GET", file.as_str())
            .match_query(mockito::Matcher::UrlEncoded(
                "metadata".into(),
                "true".into(),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(format!(
                r#"{{"FullPath":"{file}","Mtime":"2026-10-12T20:02:15Z","Mode":420,"FileSize":10}}"#
            ))
            .create();
        filer
            .mock("HEAD", file.as_str())
            .with_status(200)
            .with_header("content-length", "10")
            .create();
        // A cut to 0 is one PUT of nothing, carrying the file's mode (ADR-036
        // Update `file-modes-2026-12-22`); a cut above 0 clips the file's
        // chunks over the filer's gRPC (`seaweedfs_chunks`), which the
        // SeaweedFS e2e harness covers.
        let put = filer
            .mock("PUT", file.as_str())
            .match_query(mockito::Matcher::Exact("mode=644".into()))
            .match_body(mockito::Matcher::Exact(String::new()))
            .with_status(201)
            .expect(1)
            .create();

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");

        let step = ExecutionId::new();
        let volume = Volume {
            id: volume_id,
            name: "repo".to_string(),
            tenant_id: TenantId::consumer(),
            storage_class: StorageClass::persistent(),
            backend: VolumeBackend::SeaweedFS {
                filer_endpoint: FilerEndpoint::new(filer.url()).unwrap(),
                remote_path,
            },
            size_limit_bytes: 1_000_000,
            status: VolumeStatus::Available,
            ownership: VolumeOwnership::execution(step),
            created_at: chrono::Utc::now(),
            attached_at: None,
            detached_at: None,
            expires_at: None,
            host_node_id: None,
        };
        let repo = Arc::new(InMemoryVolumeRepository::new());
        rt.block_on(repo.save(&volume)).expect("volume saved");
        let fsal = Arc::new(AegisFSAL::new(
            Arc::new(SeaweedFSAdapter::new(filer.url())),
            repo as Arc<dyn VolumeRepository>,
            Arc::new(parking_lot::RwLock::new(HashMap::new())),
            Arc::new(NoEvents),
        ));

        let mount = FuseFsal {
            backend: Arc::new(DirectFsalBackend(fsal)),
            context: FuseVolumeContext {
                execution_id: step,
                volume_id,
                workflow_execution_id: None,
                container_uid: 0,
                container_gid: 0,
                policy: FsalAccessPolicy {
                    read: vec!["/**".to_string()],
                    write: vec!["/**".to_string()],
                },
            },
            inode_table: Arc::new(InodeTable::new()),
            runtime: rt.handle().clone(),
            last_completed_op_at: Arc::new(AtomicU64::new(0)),
            in_flight_ops: Arc::new(AtomicU32::new(0)),
            degraded: Arc::new(AtomicBool::new(false)),
            buffers: WriteBuffers::new(WRITE_BUFFER_FLUSH_AT),
            listings: DirListings::new(),
        };

        let ino: u64 = mount
            .lookup_entry(ROOT_INODE, "FETCH_HEAD")
            .expect("lookup FETCH_HEAD")
            .ino
            .into();
        let set = mount
            .set_attributes(ino, None, Some(0))
            .map(|_| ())
            .map_err(|errno| format!("{errno:?}"));

        assert_eq!(set, Ok(()), "SETATTR with a size failed");
        put.assert();
    }
}

/// Regression (`clerk-fs-write-not-visible-to-cmd-run`, the triage run's
/// RECORD clerk `c9995957` on 2026-10-09): a workflow's Agent state mounts its
/// own volume, owned by its execution, with the workflow's id in the mount's
/// context. The mount's handles named the workflow, which the FSAL authorises
/// only against a volume the workflow owns, so every LOOKUP of a file the
/// mount did not create was refused and answered ENOENT: the shell could not
/// see what `fs.write` wrote to the same volume.
#[cfg(test)]
mod handle_tests {
    use super::*;
    use crate::domain::events::StorageEvent;
    use crate::domain::fsal::{CreateFsalFileRequest, EventPublisher, VolumeContextLookup};
    use crate::domain::repository::VolumeRepository;
    use crate::domain::volume::{
        FilerEndpoint, StorageClass, TenantId, Volume, VolumeBackend, VolumeOwnership, VolumeStatus,
    };
    use crate::infrastructure::repositories::InMemoryVolumeRepository;
    use crate::infrastructure::storage::local_host_provider::LocalHostStorageProvider;

    const THREAD_IDS: &[u8] = b"<a@example.com>\n<b@example.com>\n";

    struct NoEvents;

    #[async_trait::async_trait]
    impl EventPublisher for NoEvents {
        async fn publish_storage_event(&self, _: StorageEvent) {}
    }

    /// The orchestrator's volume registry as the FSAL reads it: the execution
    /// a volume was registered for.
    struct Registered(Option<(VolumeId, ExecutionId)>);

    impl VolumeContextLookup for Registered {
        fn holds_registration(&self, volume_id: VolumeId, execution_id: ExecutionId) -> bool {
            self.0 == Some((volume_id, execution_id))
        }
    }

    fn all_paths() -> FsalAccessPolicy {
        FsalAccessPolicy {
            read: vec!["/**".to_string()],
            write: vec!["/**".to_string()],
        }
    }

    /// One volume on a scratch directory, the FSAL over it, and a mount of it.
    struct Fixture {
        _root: tempfile::TempDir,
        storage_root: std::path::PathBuf,
        rt: tokio::runtime::Runtime,
        fsal: Arc<AegisFSAL>,
        volume: Volume,
        mount: FuseFsal,
    }

    impl Fixture {
        /// `ownership` owns the volume; the mount serves `execution_id` in
        /// `workflow_execution_id`, as the runtime's mount request names them.
        fn new(
            ownership: VolumeOwnership,
            registered: Option<ExecutionId>,
            execution_id: ExecutionId,
            workflow_execution_id: Option<uuid::Uuid>,
        ) -> Self {
            let root = tempfile::tempdir().expect("scratch root");
            let storage_root = root.path().to_path_buf();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .expect("runtime");

            let volume_id = VolumeId::new();
            let volume = Volume {
                id: volume_id,
                name: "workspace".to_string(),
                tenant_id: TenantId::consumer(),
                storage_class: StorageClass::persistent(),
                backend: VolumeBackend::SeaweedFS {
                    filer_endpoint: FilerEndpoint::new("http://localhost:8888").unwrap(),
                    remote_path: format!("/volumes/{volume_id}"),
                },
                size_limit_bytes: 1_000_000,
                status: VolumeStatus::Available,
                ownership,
                created_at: chrono::Utc::now(),
                attached_at: None,
                detached_at: None,
                expires_at: None,
                host_node_id: None,
            };

            let repo = Arc::new(InMemoryVolumeRepository::new());
            rt.block_on(repo.save(&volume)).expect("volume saved");
            let fsal = Arc::new(
                AegisFSAL::new(
                    Arc::new(LocalHostStorageProvider::new(&storage_root).expect("storage")),
                    repo as Arc<dyn VolumeRepository>,
                    Arc::new(parking_lot::RwLock::new(HashMap::new())),
                    Arc::new(NoEvents),
                )
                .with_volume_context_lookup(Arc::new(Registered(
                    registered.map(|execution| (volume_id, execution)),
                ))),
            );

            let mount = FuseFsal {
                backend: Arc::new(DirectFsalBackend(fsal.clone())),
                context: FuseVolumeContext {
                    execution_id,
                    volume_id,
                    workflow_execution_id,
                    container_uid: 0,
                    container_gid: 0,
                    policy: all_paths(),
                },
                inode_table: Arc::new(InodeTable::new()),
                runtime: rt.handle().clone(),
                last_completed_op_at: Arc::new(AtomicU64::new(0)),
                in_flight_ops: Arc::new(AtomicU32::new(0)),
                degraded: Arc::new(AtomicBool::new(false)),
                buffers: WriteBuffers::new(WRITE_BUFFER_FLUSH_AT),
                listings: DirListings::new(),
            };

            Self {
                _root: root,
                storage_root,
                rt,
                fsal,
                volume,
                mount,
            }
        }

        /// What the orchestrator's `fs.write` does for `execution_id`
        /// (`builtin_fsal::invoke_fs_tool`): create, then write through an
        /// execution handle, outside the mount.
        fn fs_write(&self, execution_id: ExecutionId, path: &str, content: &[u8]) {
            let policy = all_paths();
            self.rt
                .block_on(async {
                    self.fsal
                        .create_file(CreateFsalFileRequest {
                            execution_id,
                            volume_id: self.volume.id,
                            path,
                            mode: crate::domain::storage::REGULAR_FILE_MODE,
                            policy: &policy,
                            emit_event: false,
                            caller_node_id: None,
                            host_node_id: None,
                            workflow_execution_id: None,
                        })
                        .await?;
                    self.fsal
                        .write(
                            &AegisFileHandle::new(execution_id, self.volume.id, "/"),
                            path,
                            &policy,
                            0,
                            content,
                        )
                        .await
                })
                .expect("fs.write");
        }

        /// The shell's `cat <path>` through the mount: LOOKUP of each
        /// component from the root, then READ.
        fn cat(&self, path: &str) -> Result<Vec<u8>, String> {
            let mut ino = ROOT_INODE;
            for name in path.trim_start_matches('/').split('/') {
                ino = self
                    .mount
                    .lookup_entry(ino, name)
                    .map_err(|errno| format!("LOOKUP {name}: {errno:?}"))?
                    .ino
                    .into();
            }
            self.mount
                .read_data(ino, 0, 4096)
                .map_err(|errno| format!("READ {path}: {errno:?}"))
        }
    }

    /// RECORD's case: its own volume, owned by its execution, mounted with the
    /// workflow's id. What `fs.write` wrote is found and read through the
    /// mount.
    #[test]
    fn a_workflow_steps_mount_reads_what_fs_write_wrote_to_the_steps_own_volume() {
        let step = ExecutionId::new();
        let workflow = uuid::Uuid::new_v4();
        let fixture = Fixture::new(VolumeOwnership::execution(step), None, step, Some(workflow));

        fixture.fs_write(step, "/thread-ids.txt", THREAD_IDS);

        assert_eq!(
            fixture.cat("/thread-ids.txt"),
            Ok(THREAD_IDS.to_vec()),
            "the step's mount did not find or read the file fs.write wrote to its own volume"
        );
    }

    /// The workflow's workspace, owned by the workflow and registered for the
    /// step, still reads through the step's mount.
    #[test]
    fn a_workflow_steps_mount_reads_what_fs_write_wrote_to_the_workflows_workspace() {
        let step = ExecutionId::new();
        let workflow = uuid::Uuid::new_v4();
        let fixture = Fixture::new(
            VolumeOwnership::workflow(workflow),
            Some(step),
            step,
            Some(workflow),
        );

        fixture.fs_write(step, "/thread-ids.txt", THREAD_IDS);

        assert_eq!(
            fixture.cat("/thread-ids.txt"),
            Ok(THREAD_IDS.to_vec()),
            "the step's mount did not find or read the file fs.write wrote to the workflow's workspace"
        );
    }

    /// ITEM-646: the mount's delete of a directory, sent after it saw none in
    /// it, meets a file that was written since. The directory is refused as
    /// not empty and the file stays; once the file is gone, it goes.
    #[test]
    fn a_directory_that_was_written_to_meanwhile_is_not_deleted() {
        let step = ExecutionId::new();
        let fixture = Fixture::new(VolumeOwnership::execution(step), None, step, None);
        fixture.fs_write(step, "/d/late.txt", THREAD_IDS);
        let delete = || {
            let backend = &fixture.mount.backend;
            let policy = all_paths();
            fixture
                .rt
                .block_on(backend.delete_directory(step, fixture.volume.id, "/d", &policy, None))
                .map_err(|e| format!("{:?}", fsal_error_to_errno(&e)))
        };

        assert_eq!(delete(), Err(format!("{:?}", Errno::ENOTEMPTY)));
        assert_eq!(fixture.cat("/d/late.txt"), Ok(THREAD_IDS.to_vec()));

        let on_disk = fixture
            .storage_root
            .join(format!("volumes/{}/d", fixture.volume.id));
        std::fs::remove_file(on_disk.join("late.txt")).expect("late.txt");
        assert_eq!(delete(), Ok(()));
        assert!(!on_disk.exists());
    }

    /// A directory the shell made through the mount (`mkdir out`): a file
    /// written into it outside the mount is found under the directory's own
    /// inode, which the kernel keeps from the MKDIR reply.
    #[test]
    fn a_file_written_into_a_directory_the_shell_made_reads_through_the_directorys_inode() {
        let step = ExecutionId::new();
        let workflow = uuid::Uuid::new_v4();
        let fixture = Fixture::new(VolumeOwnership::execution(step), None, step, Some(workflow));

        let out: u64 = fixture
            .mount
            .make_directory(ROOT_INODE, "out")
            .expect("mkdir out")
            .ino
            .into();
        let on_disk = fixture
            .storage_root
            .join(format!("volumes/{}/out/report.txt", fixture.volume.id));
        std::fs::write(&on_disk, THREAD_IDS).expect("report written");

        let report = fixture
            .mount
            .lookup_entry(out, "report.txt")
            .map(|attr| u64::from(attr.ino));
        assert!(
            report.is_ok(),
            "LOOKUP of report.txt under the directory the shell made was refused: {report:?}"
        );
        assert_eq!(
            fixture
                .mount
                .read_data(report.unwrap(), 0, 4096)
                .map_err(|errno| format!("{errno:?}")),
            Ok(THREAD_IDS.to_vec())
        );
    }
}

/// The inode a kernel holds for a file names that file across a rename and
/// is let go on unlink: git's lock-file protocol (`config.lock` renamed over
/// `config`, `index.lock` over `index`) depends on both.
#[cfg(test)]
mod inode_tests {
    use super::*;
    use crate::domain::fsal::FsalError;
    use crate::domain::storage::{DirEntry, FileAttributes, StorageError};
    use async_trait::async_trait;
    use std::collections::{BTreeMap, BTreeSet};

    const THREAD_IDS: &[u8] = b"<a@example.com>\n<b@example.com>\n";

    /// A volume held in memory, answering as a POSIX file system does: a
    /// rename moves a file or a directory with everything under it and
    /// replaces a file at its destination.
    #[derive(Default)]
    struct MemoryVolume {
        files: parking_lot::Mutex<BTreeMap<String, Vec<u8>>>,
        directories: parking_lot::Mutex<BTreeSet<String>>,
        /// Each file's mode, as the FSAL keeps it; 0644 when none was set.
        modes: parking_lot::Mutex<BTreeMap<String, u32>>,
        /// How often a directory's listing was asked for.
        listed: std::sync::atomic::AtomicUsize,
        /// A file another container writes right after the next listing.
        written_after_listing: parking_lot::Mutex<Option<String>>,
    }

    fn missing(path: &str) -> FsalError {
        FsalError::Storage(StorageError::FileNotFound(path.to_string()))
    }

    fn join(parent: &str, name: &str) -> String {
        FuseFsal::child_path(parent, name)
    }

    #[async_trait]
    impl FsalBackend for MemoryVolume {
        async fn sync(
            &self,
            _: ExecutionId,
            _: VolumeId,
            _: Option<uuid::Uuid>,
        ) -> Result<(), FsalError> {
            Ok(())
        }

        async fn getattr(
            &self,
            _: ExecutionId,
            _: VolumeId,
            path: &str,
            _: u32,
            _: u32,
            _: Option<uuid::Uuid>,
        ) -> Result<FileAttributes, FsalError> {
            let (file_type, size, mode, nlink) = if self.directories.lock().contains(path) {
                (FileType::Directory, 4096, 0o755, 2)
            } else {
                let files = self.files.lock();
                let data = files.get(path).ok_or_else(|| missing(path))?;
                let mode = self.modes.lock().get(path).copied().unwrap_or(0o644);
                (FileType::File, data.len() as u64, mode, 1)
            };
            Ok(FileAttributes {
                file_type,
                size,
                mtime: 0,
                atime: 0,
                ctime: 0,
                mode,
                uid: 1000,
                gid: 1000,
                nlink,
            })
        }

        async fn lookup(
            &self,
            parent: &AegisFileHandle,
            parent_path: &str,
            name: &str,
        ) -> Result<AegisFileHandle, FsalError> {
            let path = join(parent_path, name);
            if !self.files.lock().contains_key(&path) && !self.directories.lock().contains(&path) {
                return Err(missing(&path));
            }
            let execution_id = *parent
                .execution_context
                .execution_id()
                .expect("the mount's handles name its execution");
            Ok(AegisFileHandle::new(execution_id, parent.volume_id, &path))
        }

        async fn readdir(
            &self,
            _: ExecutionId,
            _: VolumeId,
            path: &str,
            _: &FsalAccessPolicy,
            _: Option<uuid::Uuid>,
        ) -> Result<Vec<DirEntry>, FsalError> {
            if !self.directories.lock().contains(path) {
                return Err(missing(path));
            }
            self.listed.fetch_add(1, Ordering::SeqCst);
            let child = |held: &str| -> Option<String> {
                let rest = held.strip_prefix(path)?.strip_prefix('/')?;
                (!rest.is_empty() && !rest.contains('/')).then(|| rest.to_string())
            };
            let mut entries: Vec<DirEntry> = self
                .files
                .lock()
                .keys()
                .filter_map(|held| child(held))
                .map(|name| DirEntry {
                    name,
                    file_type: FileType::File,
                })
                .collect();
            entries.extend(
                self.directories
                    .lock()
                    .iter()
                    .filter_map(|held| child(held))
                    .map(|name| DirEntry {
                        name,
                        file_type: FileType::Directory,
                    }),
            );
            if let Some(late) = self.written_after_listing.lock().take() {
                self.files.lock().insert(late, THREAD_IDS.to_vec());
            }
            Ok(entries)
        }

        async fn read(
            &self,
            _: &AegisFileHandle,
            path: &str,
            _: &FsalAccessPolicy,
            offset: u64,
            length: usize,
        ) -> Result<Vec<u8>, FsalError> {
            let files = self.files.lock();
            let data = files.get(path).ok_or_else(|| missing(path))?;
            let start = (offset as usize).min(data.len());
            let end = (start + length).min(data.len());
            Ok(data[start..end].to_vec())
        }

        async fn write(
            &self,
            _: &AegisFileHandle,
            path: &str,
            _: &FsalAccessPolicy,
            offset: u64,
            bytes: &[u8],
        ) -> Result<usize, FsalError> {
            let mut files = self.files.lock();
            let data = files.get_mut(path).ok_or_else(|| missing(path))?;
            let end = offset as usize + bytes.len();
            if data.len() < end {
                data.resize(end, 0);
            }
            data[offset as usize..end].copy_from_slice(bytes);
            Ok(bytes.len())
        }

        async fn truncate(
            &self,
            _: &AegisFileHandle,
            path: &str,
            _: &FsalAccessPolicy,
            size: u64,
        ) -> Result<(), FsalError> {
            let mut files = self.files.lock();
            let data = files.get_mut(path).ok_or_else(|| missing(path))?;
            data.resize(size as usize, 0);
            Ok(())
        }

        async fn create_file(
            &self,
            execution_id: ExecutionId,
            volume_id: VolumeId,
            path: &str,
            mode: u32,
            _: &FsalAccessPolicy,
            _: Option<uuid::Uuid>,
        ) -> Result<AegisFileHandle, FsalError> {
            self.files.lock().insert(path.to_string(), Vec::new());
            let mode = crate::domain::storage::volume_file_mode(mode);
            self.modes.lock().insert(path.to_string(), mode);
            Ok(AegisFileHandle::new(execution_id, volume_id, path))
        }

        /// As the FSAL does: 0755 or 0644, any other mode refused.
        async fn set_mode(
            &self,
            _: &AegisFileHandle,
            path: &str,
            _: &FsalAccessPolicy,
            mode: u32,
        ) -> Result<(), FsalError> {
            if !self.files.lock().contains_key(path) {
                return Err(missing(path));
            }
            let Some(mode) = crate::domain::storage::settable_file_mode(mode) else {
                return Err(FsalError::Storage(StorageError::PermissionDenied(
                    path.to_string(),
                )));
            };
            self.modes.lock().insert(path.to_string(), mode);
            Ok(())
        }

        async fn create_directory(
            &self,
            _: ExecutionId,
            _: VolumeId,
            path: &str,
            _: &FsalAccessPolicy,
            _: Option<uuid::Uuid>,
        ) -> Result<(), FsalError> {
            self.directories.lock().insert(path.to_string());
            Ok(())
        }

        async fn delete_file(
            &self,
            _: ExecutionId,
            _: VolumeId,
            path: &str,
            _: &FsalAccessPolicy,
            _: Option<uuid::Uuid>,
        ) -> Result<(), FsalError> {
            self.files
                .lock()
                .remove(path)
                .map(|_| ())
                .ok_or_else(|| missing(path))
        }

        async fn delete_directory(
            &self,
            _: ExecutionId,
            _: VolumeId,
            path: &str,
            _: &FsalAccessPolicy,
            _: Option<uuid::Uuid>,
        ) -> Result<(), FsalError> {
            // As the FSAL does: only an empty directory goes.
            let under = |held: &String| {
                held.strip_prefix(path)
                    .is_some_and(|rest| rest.starts_with('/'))
            };
            let mut directories = self.directories.lock();
            if self.files.lock().keys().any(under) || directories.iter().any(under) {
                return Err(FsalError::Storage(StorageError::NotEmpty(path.to_string())));
            }
            if !directories.remove(path) {
                return Err(missing(path));
            }
            Ok(())
        }

        async fn rename(
            &self,
            _: ExecutionId,
            _: VolumeId,
            from: &str,
            to: &str,
            _: &FsalAccessPolicy,
            _: Option<uuid::Uuid>,
        ) -> Result<(), FsalError> {
            let moved = |path: &str| -> Option<String> {
                if path == from {
                    Some(to.to_string())
                } else {
                    path.strip_prefix(from)
                        .filter(|rest| rest.starts_with('/'))
                        .map(|rest| format!("{to}{rest}"))
                }
            };
            let mut files = self.files.lock();
            let mut directories = self.directories.lock();
            if !files.contains_key(from) && !directories.contains(from) {
                return Err(missing(from));
            }
            let entries: Vec<(String, Vec<u8>)> = std::mem::take(&mut *files).into_iter().collect();
            for (path, data) in entries {
                files.insert(moved(&path).unwrap_or(path), data);
            }
            let dirs: Vec<String> = std::mem::take(&mut *directories).into_iter().collect();
            for path in dirs {
                directories.insert(moved(&path).unwrap_or(path));
            }
            Ok(())
        }
    }

    /// A mount of a [`MemoryVolume`].
    struct Fixture {
        _rt: tokio::runtime::Runtime,
        volume: Arc<MemoryVolume>,
        mount: FuseFsal,
    }

    impl Fixture {
        fn new() -> Self {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .expect("runtime");
            let volume = Arc::new(MemoryVolume::default());
            let mount = FuseFsal {
                backend: volume.clone(),
                context: FuseVolumeContext {
                    execution_id: ExecutionId::new(),
                    volume_id: VolumeId::new(),
                    workflow_execution_id: None,
                    container_uid: 0,
                    container_gid: 0,
                    policy: FsalAccessPolicy::default(),
                },
                inode_table: Arc::new(InodeTable::new()),
                runtime: rt.handle().clone(),
                last_completed_op_at: Arc::new(AtomicU64::new(0)),
                in_flight_ops: Arc::new(AtomicU32::new(0)),
                degraded: Arc::new(AtomicBool::new(false)),
                buffers: WriteBuffers::new(WRITE_BUFFER_FLUSH_AT),
                listings: DirListings::new(),
            };
            Self {
                _rt: rt,
                volume,
                mount,
            }
        }
    }

    /// ITEM-1418: a create through the mount keeps the mode it asks for,
    /// and a SETATTR with a mode (`chmod`) sets it through the FSAL; a mode
    /// the FSAL refuses is EPERM, never answered with success and left
    /// undone (ADR-036 Update `file-modes-2026-12-22`, M5).
    #[test]
    fn a_creates_mode_is_kept_and_a_chmod_is_set_or_refused() {
        let fixture = Fixture::new();
        let mount = &fixture.mount;

        let created = mount
            .create_entry(ROOT_INODE, "run.sh", 0o100755)
            .expect("create run.sh");
        assert_eq!(created.perm, 0o755);
        let ino: u64 = created.ino.into();

        assert_eq!(
            mount
                .set_attributes(ino, Some(0o100644), None)
                .map(|attr| attr.perm)
                .map_err(|errno| format!("{errno:?}")),
            Ok(0o644)
        );
        assert_eq!(
            mount
                .set_attributes(ino, Some(0o100700), None)
                .map(|attr| attr.perm)
                .map_err(|errno| format!("{errno:?}")),
            Err(format!("{:?}", Errno::EPERM)),
            "a chmod to a third mode answered success"
        );
        assert_eq!(
            mount
                .attributes(ino)
                .map(|attr| attr.perm)
                .map_err(|errno| format!("{errno:?}")),
            Ok(0o644),
            "a refused chmod changed the file"
        );
    }

    /// Regression (`clone-work-tree-io-error`, read on the box on
    /// 2026-10-11): git writes `.git/config` as `config.lock` and renames it
    /// over `config`. The kernel keeps the moved file's inode under its new
    /// name, and the mount went on naming that inode by the old path, so the
    /// GETATTR of `config` answered ENOENT and git died with "unknown error
    /// occurred while reading the configuration files"; the next
    /// `config.lock` was handed the moved file's inode as well.
    #[test]
    fn a_file_renamed_over_its_name_reads_through_the_inode_it_moved_with() {
        let fixture = Fixture::new();
        let mount = &fixture.mount;

        let lock: u64 = mount
            .create_entry(ROOT_INODE, "a.lock", 0o644)
            .expect("create a.lock")
            .ino
            .into();
        mount.write_data(lock, 0, THREAD_IDS).expect("write a.lock");
        mount
            .rename_entry(ROOT_INODE, "a.lock", ROOT_INODE, "a")
            .expect("rename a.lock to a");

        assert_eq!(
            mount
                .attributes(lock)
                .map(|attr| attr.size)
                .map_err(|errno| format!("{errno:?}")),
            Ok(THREAD_IDS.len() as u64),
            "GETATTR of the moved file's inode did not answer the moved file"
        );
        assert_eq!(
            mount
                .read_data(lock, 0, 4096)
                .map_err(|errno| format!("{errno:?}")),
            Ok(THREAD_IDS.to_vec()),
            "READ of the moved file's inode did not answer the moved bytes"
        );

        let next_lock: u64 = mount
            .create_entry(ROOT_INODE, "a.lock", 0o644)
            .expect("create a.lock again")
            .ino
            .into();
        assert_ne!(
            next_lock, lock,
            "a new a.lock was handed the inode of the file moved to a"
        );
    }

    /// A directory renamed with a file inside it: the file's inode names the
    /// file under the directory's new name.
    #[test]
    fn a_file_inside_a_renamed_directory_reads_through_its_own_inode() {
        let fixture = Fixture::new();
        let mount = &fixture.mount;

        let dir: u64 = mount
            .make_directory(ROOT_INODE, "tmp_pack")
            .expect("mkdir tmp_pack")
            .ino
            .into();
        let file: u64 = mount
            .create_entry(dir, "pack", 0o644)
            .expect("create tmp_pack/pack")
            .ino
            .into();
        mount.write_data(file, 0, THREAD_IDS).expect("write pack");
        mount
            .rename_entry(ROOT_INODE, "tmp_pack", ROOT_INODE, "pack")
            .expect("rename tmp_pack to pack");

        assert_eq!(
            mount
                .read_data(file, 0, 4096)
                .map_err(|errno| format!("{errno:?}")),
            Ok(THREAD_IDS.to_vec()),
            "READ of a file inside the renamed directory did not answer its bytes"
        );
    }

    /// A file removed and made again under the same name is a new file with
    /// an inode of its own.
    #[test]
    fn a_file_made_again_after_unlink_is_given_a_new_inode() {
        let fixture = Fixture::new();
        let mount = &fixture.mount;

        let first: u64 = mount
            .create_entry(ROOT_INODE, "index.lock", 0o644)
            .expect("create index.lock")
            .ino
            .into();
        mount
            .remove_file(ROOT_INODE, "index.lock")
            .expect("unlink index.lock");
        let second: u64 = mount
            .create_entry(ROOT_INODE, "index.lock", 0o644)
            .expect("create index.lock again")
            .ino
            .into();

        assert_ne!(
            second, first,
            "a file made again after its unlink was handed the removed file's inode"
        );
    }

    /// The kernel gives an inode's lookups back when it lets go of it. An
    /// inode it still holds, as it does for an open file, keeps its path.
    #[test]
    fn an_inode_goes_once_every_lookup_is_given_back() {
        let fixture = Fixture::new();
        let mount = &fixture.mount;
        let ino: u64 = mount
            .create_entry(ROOT_INODE, "a", 0o644)
            .expect("create a")
            .ino
            .into();
        mount.write_data(ino, 0, THREAD_IDS).expect("write a");
        let again: u64 = mount.lookup_entry(ROOT_INODE, "a").expect("a").ino.into();
        assert_eq!(again, ino);

        mount.forget_inode(ino, 1);
        assert_eq!(
            mount
                .read_data(ino, 0, 4096)
                .map_err(|errno| format!("{errno:?}")),
            Ok(THREAD_IDS.to_vec()),
            "a file the kernel still holds lost its path"
        );

        mount.write_data(ino, 0, b"later").expect("write a again");
        mount.forget_inode(ino, 1);
        assert_eq!(mount.inode_table.len(), 0);
        assert!(mount.read_data(ino, 0, 4096).is_err());

        // The file is there, with all that was written, under a new inode.
        let next: u64 = mount.lookup_entry(ROOT_INODE, "a").expect("a").ino.into();
        assert_ne!(next, ino);
        assert_eq!(
            mount
                .read_data(next, 0, 5)
                .map_err(|errno| format!("{errno:?}")),
            Ok(b"later".to_vec())
        );
        // The root is no entry, and a lookup given back twice is no error.
        mount.forget_inode(ROOT_INODE, 1);
        mount.forget_inode(ino, 1);
        assert_eq!(mount.inode_table.len(), 1);
    }

    /// The kernel looks no listed name up, and so gives none back.
    #[test]
    fn a_listing_adds_no_inode() {
        let fixture = Fixture::new();
        let mount = &fixture.mount;
        let dir: u64 = mount
            .make_directory(ROOT_INODE, "d")
            .expect("mkdir d")
            .ino
            .into();
        let a: u64 = mount.create_entry(dir, "a", 0o644).expect("a").ino.into();
        let b: u64 = mount.create_entry(dir, "b", 0o644).expect("b").ino.into();
        mount.forget_inode(b, 1);

        let listed: Vec<(u64, String)> = mount
            .list_directory(dir)
            .map_err(|errno| format!("{errno:?}"))
            .expect("listing")
            .into_iter()
            .map(|(ino, _, name)| (ino, name))
            .skip(2)
            .collect();
        assert_eq!(
            listed,
            vec![(a, "a".to_string()), (UNKNOWN_INODE, "b".to_string())]
        );
        assert_eq!(mount.inode_table.len(), 2);
    }

    /// A mount at its limit answers an error and makes nothing in storage;
    /// another mount goes on.
    #[test]
    fn a_mount_at_its_limit_leaves_the_others_alone() {
        use crate::infrastructure::path_room::{weight, Limits, SharedRoom};
        let two = 2 * weight("/a");
        let shared = SharedRoom::new(Limits {
            one: two,
            sure: two,
            shared: 0,
        });
        let mounted = || {
            let mut fixture = Fixture::new();
            fixture.mount.inode_table = Arc::new(InodeTable::within(shared.clone()));
            fixture
        };
        let (full, other) = (mounted(), mounted());
        let mount = &full.mount;
        let a: u64 = mount
            .create_entry(ROOT_INODE, "a", 0o644)
            .expect("a")
            .ino
            .into();
        mount.make_directory(ROOT_INODE, "b").expect("b");

        let full_at = |answer: Result<FileAttr, Errno>| {
            assert_eq!(
                answer
                    .map(|attr| attr.size)
                    .map_err(|errno| format!("{errno:?}")),
                Err(format!("{:?}", Errno::ENOMEM))
            );
        };
        full_at(mount.create_entry(ROOT_INODE, "c", 0o644));
        full_at(mount.make_directory(ROOT_INODE, "d"));
        let renamed = mount.rename_entry(ROOT_INODE, "a", ROOT_INODE, "aa");
        assert!(renamed.is_err());
        assert_eq!(mount.inode_table.len(), 2);

        // Nothing was made or moved, and a known name still answers.
        mount.forget_inode(a, 1);
        for name in ["c", "d", "aa"] {
            assert_eq!(
                mount
                    .lookup_entry(ROOT_INODE, name)
                    .map(|attr| attr.size)
                    .map_err(|errno| format!("{errno:?}")),
                Err(format!("{:?}", Errno::ENOENT)),
                "{name}"
            );
        }
        assert!(mount.lookup_entry(ROOT_INODE, "a").is_ok());

        assert!(other.mount.create_entry(ROOT_INODE, "c", 0o644).is_ok());
        assert!(other.mount.create_entry(ROOT_INODE, "d", 0o644).is_ok());
    }

    /// Regression (clone-work-tree-io-error, the end-to-end harness against a
    /// real filer on 2026-10-11): git removes a file and then tries `rmdir`
    /// of its directory, counting on ENOTEMPTY while the directory holds
    /// other files (`dir.c`, `remove_path`). The mount's RMDIR is the
    /// storage's delete of a directory with everything in it, so `git rm
    /// data/000.txt` took the other 149 files of `data` with it. RMDIR of a
    /// directory that is not empty is refused and removes nothing.
    #[test]
    fn rmdir_of_a_directory_that_holds_a_file_is_refused_and_removes_nothing() {
        let fixture = Fixture::new();
        let mount = &fixture.mount;

        let data: u64 = mount
            .make_directory(ROOT_INODE, "data")
            .expect("mkdir data")
            .ino
            .into();
        let kept: u64 = mount
            .create_entry(data, "001.txt", 0o644)
            .expect("create data/001.txt")
            .ino
            .into();
        mount
            .write_data(kept, 0, THREAD_IDS)
            .expect("write data/001.txt");

        assert_eq!(
            mount
                .remove_directory(ROOT_INODE, "data")
                .map_err(|errno| format!("{errno:?}")),
            Err(format!("{:?}", Errno::ENOTEMPTY)),
            "RMDIR of a directory holding a file was not refused with ENOTEMPTY"
        );
        assert_eq!(
            mount
                .read_data(kept, 0, 4096)
                .map_err(|errno| format!("{errno:?}")),
            Ok(THREAD_IDS.to_vec()),
            "the refused RMDIR removed the file inside the directory"
        );
    }

    /// ITEM-646: a file that another container writes after the mount looked
    /// into the directory survives its RMDIR, which answers ENOTEMPTY.
    #[test]
    fn rmdir_of_a_directory_written_to_after_the_look_is_refused() {
        let fixture = Fixture::new();
        let mount = &fixture.mount;
        let dir: u64 = mount
            .make_directory(ROOT_INODE, "d")
            .expect("mkdir d")
            .ino
            .into();
        *fixture.volume.written_after_listing.lock() = Some("/d/late".to_string());

        assert_eq!(
            mount
                .remove_directory(ROOT_INODE, "d")
                .map_err(|errno| format!("{errno:?}")),
            Err(format!("{:?}", Errno::ENOTEMPTY))
        );
        assert_eq!(
            mount
                .lookup_entry(dir, "late")
                .map(|attr| attr.size)
                .map_err(|errno| format!("{errno:?}")),
            Ok(THREAD_IDS.len() as u64),
            "the late file or its directory's inode is gone"
        );
    }

    /// RMDIR of an empty directory removes it.
    #[test]
    fn rmdir_of_an_empty_directory_removes_it() {
        let fixture = Fixture::new();
        let mount = &fixture.mount;

        mount.make_directory(ROOT_INODE, "lib").expect("mkdir lib");

        assert_eq!(
            mount
                .remove_directory(ROOT_INODE, "lib")
                .map_err(|errno| format!("{errno:?}")),
            Ok(())
        );
        assert!(
            mount.lookup_entry(ROOT_INODE, "lib").is_err(),
            "lib is still there after its RMDIR"
        );
    }

    /// A directory `name` under the root that holds `files` files.
    fn directory_of(mount: &FuseFsal, name: &str, files: usize) -> u64 {
        let dir: u64 = mount
            .make_directory(ROOT_INODE, name)
            .expect("mkdir")
            .ino
            .into();
        for n in 0..files {
            mount
                .create_entry(dir, &format!("file-{n:03}"), 0o644)
                .expect("create");
        }
        dir
    }

    /// The names one READDIR of the open directory `fh` answers from `offset`
    /// on, `most` of them, as the kernel's buffer holds only so many.
    fn piece(mount: &FuseFsal, dir: u64, fh: u64, offset: usize, most: usize) -> Vec<String> {
        mount
            .directory_from(dir, fh, offset as u64)
            .expect("readdir")
            .iter()
            .skip(offset)
            .take(most)
            .map(|(_, _, name)| name.clone())
            .collect()
    }

    /// Read the open directory `fh` to its end in pieces of 85 names, and
    /// hand each piece to `each` before the next is asked for. Answers how
    /// many names were read, and in how many pieces.
    fn read_in_pieces(
        mount: &FuseFsal,
        dir: u64,
        fh: u64,
        mut each: impl FnMut(&[String]),
    ) -> (usize, usize) {
        let (mut offset, mut pieces) = (0, 0);
        loop {
            let names = piece(mount, dir, fh, offset, 85);
            if names.is_empty() {
                return (offset, pieces);
            }
            offset += names.len();
            pieces += 1;
            each(&names);
        }
    }

    /// ITEM-559: a program that removes each piece's files before it asks
    /// for the next piece is still named every file, and can remove the
    /// directory afterwards.
    #[test]
    fn a_directory_emptied_while_it_is_read_is_named_whole() {
        let fixture = Fixture::new();
        let mount = &fixture.mount;
        let dir = directory_of(mount, "d", 300);

        let fh = mount.open_directory();
        let mut removed = BTreeSet::new();
        read_in_pieces(mount, dir, fh, |names| {
            for name in names {
                if name != "." && name != ".." {
                    mount.remove_file(dir, name).expect("unlink");
                    removed.insert(name.clone());
                }
            }
        });
        mount.close_directory(fh);

        assert_eq!(removed.len(), 300, "some files were never named");
        assert_eq!(
            mount
                .remove_directory(ROOT_INODE, "d")
                .map_err(|errno| format!("{errno:?}")),
            Ok(())
        );
    }

    /// One pass over a directory asks the backend for one listing, however
    /// many pieces it is read in.
    #[test]
    fn a_directory_read_in_pieces_is_listed_once() {
        let fixture = Fixture::new();
        let mount = &fixture.mount;
        let dir = directory_of(mount, "d", 300);
        let before = fixture.volume.listed.load(Ordering::SeqCst);

        let fh = mount.open_directory();
        let read = read_in_pieces(mount, dir, fh, |_| {});
        mount.close_directory(fh);

        // ".", ".." and the 300 files, in pieces of 85.
        assert_eq!(read, (302, 4));
        assert_eq!(fixture.volume.listed.load(Ordering::SeqCst) - before, 1);
    }

    /// A reader that starts again from the beginning, as `rewinddir` asks,
    /// is given the directory as it is then; further on in one pass it is
    /// given the list that pass began with.
    #[test]
    fn a_reader_that_starts_again_is_named_a_new_file() {
        let fixture = Fixture::new();
        let mount = &fixture.mount;
        let dir = directory_of(mount, "d", 2);

        let fh = mount.open_directory();
        assert_eq!(piece(mount, dir, fh, 0, 85).len(), 4);
        mount.create_entry(dir, "new", 0o644).expect("create new");
        assert_eq!(piece(mount, dir, fh, 4, 85), Vec::<String>::new());

        let again = piece(mount, dir, fh, 0, 85);
        assert!(again.contains(&"new".to_string()), "{again:?}");
        mount.close_directory(fh);
    }

    /// A mount at its limit for kept listings answers an error to the next
    /// reader, and its other readers and another mount go on. A directory
    /// that is closed gives its room back.
    #[test]
    fn a_mount_at_its_limit_for_kept_listings_leaves_the_others_alone() {
        use crate::infrastructure::fuse::dir_listings::weight;
        use crate::infrastructure::path_room::{Limits, SharedRoom};
        // Room in each mount for one listing of a directory with one file.
        let one = weight(&[
            (0, FuseFileType::Directory, ".".to_string()),
            (0, FuseFileType::Directory, "..".to_string()),
            (0, FuseFileType::RegularFile, "file-000".to_string()),
        ]);
        let shared = SharedRoom::new(Limits {
            one,
            sure: one,
            shared: 0,
        });
        let mounted = || {
            let mut fixture = Fixture::new();
            fixture.mount.listings = DirListings::within(shared.clone());
            fixture
        };
        let (full, other) = (mounted(), mounted());
        let mount = &full.mount;
        let dir = directory_of(mount, "d", 1);

        let first = mount.open_directory();
        assert_eq!(piece(mount, dir, first, 0, 85).len(), 3);
        let second = mount.open_directory();
        assert_eq!(
            mount
                .directory_from(dir, second, 0)
                .map(|kept| kept.len())
                .map_err(|errno| format!("{errno:?}")),
            Err(format!("{:?}", Errno::ENOMEM))
        );
        assert_eq!(piece(mount, dir, first, 3, 85), Vec::<String>::new());

        let theirs = directory_of(&other.mount, "d", 1);
        let fh = other.mount.open_directory();
        assert_eq!(piece(&other.mount, theirs, fh, 0, 85).len(), 3);

        mount.close_directory(first);
        assert_eq!(piece(mount, dir, second, 0, 85).len(), 3);
    }

    /// Per-file write buffering (`storage-faults`, 2026-12-12): what a
    /// file's writes leave in storage, through a mount over a backend held
    /// in memory.
    mod write_buffering {
        use super::*;
        use crate::domain::storage::FileType;
        use std::sync::Mutex as StdMutex;

        /// Files in memory, recording every write passed on to them.
        #[derive(Default)]
        struct Files {
            bytes: StdMutex<HashMap<String, Vec<u8>>>,
            writes: StdMutex<Vec<(String, u64, usize)>>,
            /// Refuse every write, as storage over its quota does.
            refuse: AtomicBool,
            /// Refuse every sync, as storage that does not answer does.
            away: AtomicBool,
        }

        impl Files {
            fn of(&self, path: &str) -> Option<Vec<u8>> {
                self.bytes.lock().unwrap().get(path).cloned()
            }
            fn writes_to(&self, path: &str) -> usize {
                self.writes
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(p, _, _)| p == path)
                    .count()
            }
        }

        struct MemoryBackend(Arc<Files>);

        fn attributes_of(size: u64, file_type: FileType) -> FileAttributes {
            FileAttributes {
                file_type,
                size,
                mtime: 0,
                atime: 0,
                ctime: 0,
                mode: 0o644,
                uid: 0,
                gid: 0,
                nlink: 1,
            }
        }

        #[async_trait]
        impl FsalBackend for MemoryBackend {
            async fn sync(
                &self,
                _: ExecutionId,
                _: VolumeId,
                _: Option<uuid::Uuid>,
            ) -> Result<(), FsalError> {
                if self.0.away.load(Ordering::SeqCst) {
                    return Err(FsalError::Storage(
                        crate::domain::storage::StorageError::Timeout,
                    ));
                }
                Ok(())
            }

            async fn getattr(
                &self,
                _: ExecutionId,
                _: VolumeId,
                path: &str,
                _: u32,
                _: u32,
                _: Option<uuid::Uuid>,
            ) -> Result<FileAttributes, FsalError> {
                self.0
                    .of(path)
                    .map(|b| attributes_of(b.len() as u64, FileType::File))
                    .ok_or_else(|| {
                        FsalError::Storage(crate::domain::storage::StorageError::FileNotFound(
                            path.to_string(),
                        ))
                    })
            }
            async fn lookup(
                &self,
                handle: &AegisFileHandle,
                parent_path: &str,
                name: &str,
            ) -> Result<AegisFileHandle, FsalError> {
                let path = FuseFsal::child_path(parent_path, name);
                self.0
                    .of(&path)
                    .map(|_| {
                        AegisFileHandle::new(
                            *handle.execution_id().unwrap(),
                            handle.volume_id,
                            &path,
                        )
                    })
                    .ok_or_else(|| {
                        FsalError::Storage(crate::domain::storage::StorageError::FileNotFound(
                            path.to_string(),
                        ))
                    })
            }
            async fn readdir(
                &self,
                _: ExecutionId,
                _: VolumeId,
                _: &str,
                _: &FsalAccessPolicy,
                _: Option<uuid::Uuid>,
            ) -> Result<Vec<DirEntry>, FsalError> {
                Ok(Vec::new())
            }
            async fn read(
                &self,
                _: &AegisFileHandle,
                path: &str,
                _: &FsalAccessPolicy,
                offset: u64,
                size: usize,
            ) -> Result<Vec<u8>, FsalError> {
                let bytes = self.0.of(path).unwrap_or_default();
                let start = (offset as usize).min(bytes.len());
                let end = (start + size).min(bytes.len());
                Ok(bytes[start..end].to_vec())
            }
            async fn write(
                &self,
                _: &AegisFileHandle,
                path: &str,
                _: &FsalAccessPolicy,
                offset: u64,
                data: &[u8],
            ) -> Result<usize, FsalError> {
                if self.0.refuse.load(Ordering::SeqCst) {
                    return Err(FsalError::QuotaExceeded {
                        requested_bytes: data.len() as u64,
                        available_bytes: 0,
                    });
                }
                let mut files = self.0.bytes.lock().unwrap();
                let bytes = files.entry(path.to_string()).or_default();
                let end = offset as usize + data.len();
                if bytes.len() < end {
                    bytes.resize(end, 0);
                }
                bytes[offset as usize..end].copy_from_slice(data);
                self.0
                    .writes
                    .lock()
                    .unwrap()
                    .push((path.to_string(), offset, data.len()));
                Ok(data.len())
            }
            async fn truncate(
                &self,
                _: &AegisFileHandle,
                path: &str,
                _: &FsalAccessPolicy,
                size: u64,
            ) -> Result<(), FsalError> {
                self.0
                    .bytes
                    .lock()
                    .unwrap()
                    .entry(path.to_string())
                    .or_default()
                    .resize(size as usize, 0);
                Ok(())
            }
            async fn create_file(
                &self,
                execution_id: ExecutionId,
                volume_id: VolumeId,
                path: &str,
                _: u32,
                _: &FsalAccessPolicy,
                _: Option<uuid::Uuid>,
            ) -> Result<AegisFileHandle, FsalError> {
                self.0
                    .bytes
                    .lock()
                    .unwrap()
                    .insert(path.to_string(), Vec::new());
                Ok(AegisFileHandle::new(execution_id, volume_id, path))
            }
            async fn set_mode(
                &self,
                _: &AegisFileHandle,
                _: &str,
                _: &FsalAccessPolicy,
                _: u32,
            ) -> Result<(), FsalError> {
                Ok(())
            }
            async fn create_directory(
                &self,
                _: ExecutionId,
                _: VolumeId,
                _: &str,
                _: &FsalAccessPolicy,
                _: Option<uuid::Uuid>,
            ) -> Result<(), FsalError> {
                Ok(())
            }
            async fn delete_file(
                &self,
                _: ExecutionId,
                _: VolumeId,
                path: &str,
                _: &FsalAccessPolicy,
                _: Option<uuid::Uuid>,
            ) -> Result<(), FsalError> {
                self.0.bytes.lock().unwrap().remove(path);
                Ok(())
            }
            async fn delete_directory(
                &self,
                _: ExecutionId,
                _: VolumeId,
                _: &str,
                _: &FsalAccessPolicy,
                _: Option<uuid::Uuid>,
            ) -> Result<(), FsalError> {
                Ok(())
            }
            async fn rename(
                &self,
                _: ExecutionId,
                _: VolumeId,
                from_path: &str,
                to_path: &str,
                _: &FsalAccessPolicy,
                _: Option<uuid::Uuid>,
            ) -> Result<(), FsalError> {
                let mut files = self.0.bytes.lock().unwrap();
                let moved = files.remove(from_path).ok_or_else(|| {
                    FsalError::Storage(crate::domain::storage::StorageError::FileNotFound(
                        from_path.to_string(),
                    ))
                })?;
                files.insert(to_path.to_string(), moved);
                Ok(())
            }
        }

        /// A mount over `files`, passing a file's gathered bytes on at
        /// `flush_at`.
        fn mount_over(
            files: &Arc<Files>,
            rt: &tokio::runtime::Runtime,
            flush_at: usize,
        ) -> FuseFsal {
            FuseFsal {
                backend: Arc::new(MemoryBackend(files.clone())),
                context: FuseVolumeContext {
                    execution_id: ExecutionId::new(),
                    volume_id: VolumeId::new(),
                    workflow_execution_id: None,
                    container_uid: 0,
                    container_gid: 0,
                    policy: FsalAccessPolicy {
                        read: vec!["/**".to_string()],
                        write: vec!["/**".to_string()],
                    },
                },
                inode_table: Arc::new(InodeTable::new()),
                runtime: rt.handle().clone(),
                last_completed_op_at: Arc::new(AtomicU64::new(0)),
                in_flight_ops: Arc::new(AtomicU32::new(0)),
                degraded: Arc::new(AtomicBool::new(false)),
                buffers: WriteBuffers::new(flush_at),
                listings: DirListings::new(),
            }
        }

        /// The inode of the file the mount creates as `name` in its root.
        fn new_file(mount: &FuseFsal, name: &str) -> u64 {
            mount.create_entry(ROOT_INODE, name, 0o644).unwrap().ino.0
        }

        fn runtime() -> tokio::runtime::Runtime {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("runtime")
        }

        /// A pseudo-random sequence, the same on every run.
        struct Lcg(u64);
        impl Lcg {
            fn next(&mut self, below: u64) -> u64 {
                self.0 = self
                    .0
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (self.0 >> 33) % below.max(1)
            }
        }

        /// The checkout of `storage-faults`: a 12.4 MB file arrived as 759
        /// writes of 16 KiB, each a round trip. Written in 16 KiB pieces, a
        /// file reaches storage in a few writes, byte for byte.
        #[test]
        fn a_file_written_in_small_pieces_reaches_storage_in_a_few_writes() {
            let rt = runtime();
            let files = Arc::new(Files::default());
            let mount = mount_over(&files, &rt, WRITE_BUFFER_FLUSH_AT);
            let ino = new_file(&mount, "catalog.json");
            let mut want = Vec::new();
            for i in 0..759u64 {
                let piece: Vec<u8> = (0..16 * 1024).map(|j| ((i * 31 + j) % 251) as u8).collect();
                assert_eq!(
                    mount.write_data(ino, i * 16 * 1024, &piece).unwrap(),
                    piece.len() as u32
                );
                want.extend_from_slice(&piece);
            }
            mount
                .flush_file(ino)
                .expect("the close passes every byte on");
            assert_eq!(files.of("/catalog.json").unwrap(), want);
            let writes = files.writes_to("/catalog.json");
            let at_most = want.len().div_ceil(WRITE_BUFFER_FLUSH_AT);
            assert!(
                writes <= at_most,
                "759 writes of 16 KiB reached storage as {writes} writes, not at most {at_most}"
            );
        }

        /// Random writes at random offsets, overlapping one another, with
        /// truncates between them: every read through the mount, and the
        /// file in storage after its close, are what was written.
        #[test]
        fn random_overlapping_writes_and_truncates_read_back_as_written() {
            let rt = runtime();
            let files = Arc::new(Files::default());
            let mount = mount_over(&files, &rt, 4096);
            let ino = new_file(&mount, "random.bin");
            let mut model: Vec<u8> = Vec::new();
            let mut rng = Lcg(0x5eed);
            for step in 0..2000u64 {
                match rng.next(10) {
                    0 => {
                        let size = rng.next(20_000);
                        mount.set_attributes(ino, None, Some(size)).unwrap();
                        model.resize(size as usize, 0);
                    }
                    1 | 2 => {
                        let offset = rng.next(model.len() as u64 + 1);
                        let size = rng.next(5000) as u32 + 1;
                        let read = mount.read_data(ino, offset, size).unwrap();
                        let end = (offset as usize + size as usize).min(model.len());
                        assert_eq!(read, model[offset as usize..end], "read {step} differs");
                    }
                    3 => {
                        let size = mount.attributes(ino).unwrap().size;
                        assert_eq!(size, model.len() as u64, "length at step {step} differs");
                    }
                    _ => {
                        // Mostly continuing the last write, sometimes not.
                        let offset = if rng.next(3) == 0 {
                            rng.next(model.len() as u64 + 2000)
                        } else {
                            model.len() as u64
                        };
                        let len = rng.next(3000) as usize + 1;
                        let data: Vec<u8> = (0..len).map(|_| rng.next(256) as u8).collect();
                        mount.write_data(ino, offset, &data).unwrap();
                        let end = offset as usize + len;
                        if model.len() < end {
                            model.resize(end, 0);
                        }
                        model[offset as usize..end].copy_from_slice(&data);
                    }
                }
            }
            mount.flush_file(ino).unwrap();
            assert_eq!(files.of("/random.bin").unwrap(), model);
        }

        /// A process that dies before closing a file loses only that file's
        /// bytes not yet passed on: a closed file, a synced file, and the
        /// bytes of the open file passed on at the threshold are all in
        /// storage.
        #[test]
        fn a_crash_before_close_loses_only_the_unflushed_bytes_of_that_file() {
            let rt = runtime();
            let files = Arc::new(Files::default());
            let mount = mount_over(&files, &rt, 64 * 1024);

            let closed = new_file(&mount, "closed");
            mount.write_data(closed, 0, &[1; 10_000]).unwrap();
            mount.write_data(closed, 10_000, &[2; 10_000]).unwrap();
            mount.flush_file(closed).unwrap();

            let synced = new_file(&mount, "synced");
            mount.write_data(synced, 0, &[3; 5_000]).unwrap();
            mount.flush_file(synced).unwrap(); // fsync

            let open = new_file(&mount, "open");
            for i in 0..5u64 {
                mount
                    .write_data(open, i * 16 * 1024, &[4; 16 * 1024])
                    .unwrap();
            }
            // 80 KiB written: the first 64 KiB reached the threshold and were
            // passed on; the last 16 KiB were not.

            drop(mount); // the process dies: no close, no unmount

            assert_eq!(
                files.of("/closed").unwrap(),
                [[1u8; 10_000], [2u8; 10_000]].concat()
            );
            assert_eq!(files.of("/synced").unwrap(), vec![3u8; 5_000]);
            assert_eq!(files.of("/open").unwrap(), vec![4u8; 64 * 1024]);
        }

        /// What `fsync` and close promise is unchanged: when the storage
        /// refuses the bytes, the flush answers the error.
        #[test]
        fn a_flush_answers_the_error_storage_answered() {
            let rt = runtime();
            let files = Arc::new(Files::default());
            let mount = mount_over(&files, &rt, WRITE_BUFFER_FLUSH_AT);
            let ino = new_file(&mount, "full");
            files.refuse.store(true, Ordering::SeqCst);
            mount.write_data(ino, 0, b"no room").unwrap();
            assert_eq!(
                mount.flush_file(ino).err().map(i32::from),
                Some(i32::from(Errno::ENOSPC))
            );
        }

        /// ADR-036: an fsync that failed is answered once more, by the
        /// file's next close, unless a later fsync went well.
        #[test]
        fn a_failed_fsync_is_answered_again_by_the_files_next_close() {
            let rt = runtime();
            let files = Arc::new(Files::default());
            let mount = mount_over(&files, &rt, WRITE_BUFFER_FLUSH_AT);
            let ino = new_file(&mount, "f");
            let other = new_file(&mount, "other");
            mount.write_data(ino, 0, b"bytes").unwrap();

            files.away.store(true, Ordering::SeqCst);
            assert!(mount.fsync_file(ino).is_err());
            mount.close_file(other).unwrap();
            assert_eq!(
                mount.close_file(ino).err().map(i32::from),
                Some(i32::from(Errno::EIO))
            );
            mount.close_file(ino).unwrap();

            assert!(mount.fsync_file(ino).is_err());
            files.away.store(false, Ordering::SeqCst);
            mount.fsync_file(ino).unwrap();
            mount.close_file(ino).unwrap();
        }

        /// A file's length and reads through the mount include its bytes not
        /// yet passed on.
        #[test]
        fn a_files_length_and_reads_include_its_gathered_bytes() {
            let rt = runtime();
            let files = Arc::new(Files::default());
            let mount = mount_over(&files, &rt, WRITE_BUFFER_FLUSH_AT);
            let ino = new_file(&mount, "f");
            mount.write_data(ino, 0, b"hello ").unwrap();
            mount.write_data(ino, 6, b"world").unwrap();
            assert_eq!(mount.attributes(ino).unwrap().size, 11);
            assert_eq!(mount.lookup_entry(ROOT_INODE, "f").unwrap().size, 11);
            assert_eq!(mount.read_data(ino, 0, 64).unwrap(), b"hello world");
        }

        /// Renamed before its close (git's lock files are), a file keeps its
        /// bytes; removed before it, its bytes are never written.
        #[test]
        fn a_renamed_file_keeps_its_bytes_and_a_removed_one_writes_none() {
            let rt = runtime();
            let files = Arc::new(Files::default());
            let mount = mount_over(&files, &rt, WRITE_BUFFER_FLUSH_AT);
            let ino = new_file(&mount, "index.lock");
            mount.write_data(ino, 0, b"index bytes").unwrap();
            mount
                .rename_entry(ROOT_INODE, "index.lock", ROOT_INODE, "index")
                .unwrap();
            mount.flush_file(ino).unwrap();
            assert_eq!(files.of("/index").unwrap(), b"index bytes");
            assert!(files.of("/index.lock").is_none());

            let gone = new_file(&mount, "gone");
            mount.write_data(gone, 0, b"never").unwrap();
            mount.remove_file(ROOT_INODE, "gone").unwrap();
            mount.flush_all_files().unwrap();
            assert!(files.of("/gone").is_none());
            assert_eq!(files.writes_to("/gone"), 0);
        }

        /// Unmounted, a mount passes every file's gathered bytes on.
        #[test]
        fn an_unmount_passes_every_files_bytes_on() {
            let rt = runtime();
            let files = Arc::new(Files::default());
            let mount = mount_over(&files, &rt, WRITE_BUFFER_FLUSH_AT);
            let a = new_file(&mount, "a");
            let b = new_file(&mount, "b");
            mount.write_data(a, 0, b"aaa").unwrap();
            mount.write_data(b, 0, b"bbb").unwrap();
            mount.flush_all_files().unwrap();
            assert_eq!(files.of("/a").unwrap(), b"aaa");
            assert_eq!(files.of("/b").unwrap(), b"bbb");
        }
    }
}

/// A LOOKUP's answer tells a name that does not exist from a storage read
/// that failed: git treats ENOENT as "no such file" and acts on it, so a
/// failed read must not be reported as one.
#[cfg(test)]
mod lookup_error_tests {
    use super::*;
    use crate::domain::execution::ExecutionId;
    use crate::domain::fsal::{AegisFileHandle, FsalAccessPolicy, FsalError};
    use crate::domain::storage::{DirEntry, FileAttributes, StorageError};
    use crate::domain::volume::VolumeId;
    use async_trait::async_trait;

    /// A backend whose LOOKUP always answers (as the FSAL's does: it builds
    /// the handle without touching storage) and whose GETATTR answers `/absent`
    /// as missing, `/broken` as a failed storage read, anything else as a file.
    struct Probing;

    #[async_trait]
    impl FsalBackend for Probing {
        async fn sync(
            &self,
            _: ExecutionId,
            _: VolumeId,
            _: Option<uuid::Uuid>,
        ) -> Result<(), FsalError> {
            Ok(())
        }

        async fn getattr(
            &self,
            _: ExecutionId,
            _: VolumeId,
            path: &str,
            _: u32,
            _: u32,
            _: Option<uuid::Uuid>,
        ) -> Result<FileAttributes, FsalError> {
            match path {
                _ if path.starts_with("/absent") => {
                    Err(FsalError::Storage(StorageError::FileNotFound(path.into())))
                }
                "/broken" => Err(FsalError::Storage(StorageError::IoError(
                    "the filer did not answer".into(),
                ))),
                _ => Ok(FileAttributes {
                    file_type: FileType::File,
                    size: 3,
                    mtime: 0,
                    atime: 0,
                    ctime: 0,
                    mode: 0o644,
                    uid: 0,
                    gid: 0,
                    nlink: 1,
                }),
            }
        }

        async fn lookup(
            &self,
            parent: &AegisFileHandle,
            parent_path: &str,
            name: &str,
        ) -> Result<AegisFileHandle, FsalError> {
            let execution_id = *parent
                .execution_context
                .execution_id()
                .expect("the mount's handles name its execution");
            Ok(AegisFileHandle::new(
                execution_id,
                parent.volume_id,
                &FuseFsal::child_path(parent_path, name),
            ))
        }

        async fn readdir(
            &self,
            _: ExecutionId,
            _: VolumeId,
            _: &str,
            _: &FsalAccessPolicy,
            _: Option<uuid::Uuid>,
        ) -> Result<Vec<DirEntry>, FsalError> {
            unimplemented!("stub")
        }

        async fn read(
            &self,
            _: &AegisFileHandle,
            _: &str,
            _: &FsalAccessPolicy,
            _: u64,
            _: usize,
        ) -> Result<Vec<u8>, FsalError> {
            unimplemented!("stub")
        }

        async fn write(
            &self,
            _: &AegisFileHandle,
            _: &str,
            _: &FsalAccessPolicy,
            _: u64,
            _: &[u8],
        ) -> Result<usize, FsalError> {
            unimplemented!("stub")
        }

        async fn truncate(
            &self,
            _: &AegisFileHandle,
            _: &str,
            _: &FsalAccessPolicy,
            _: u64,
        ) -> Result<(), FsalError> {
            unimplemented!("stub")
        }

        async fn create_file(
            &self,
            _: ExecutionId,
            _: VolumeId,
            _: &str,
            _: u32,
            _: &FsalAccessPolicy,
            _: Option<uuid::Uuid>,
        ) -> Result<AegisFileHandle, FsalError> {
            unimplemented!("stub")
        }

        async fn set_mode(
            &self,
            _: &AegisFileHandle,
            _: &str,
            _: &FsalAccessPolicy,
            _: u32,
        ) -> Result<(), FsalError> {
            unimplemented!("stub")
        }

        async fn create_directory(
            &self,
            _: ExecutionId,
            _: VolumeId,
            _: &str,
            _: &FsalAccessPolicy,
            _: Option<uuid::Uuid>,
        ) -> Result<(), FsalError> {
            unimplemented!("stub")
        }

        async fn delete_file(
            &self,
            _: ExecutionId,
            _: VolumeId,
            _: &str,
            _: &FsalAccessPolicy,
            _: Option<uuid::Uuid>,
        ) -> Result<(), FsalError> {
            unimplemented!("stub")
        }

        async fn delete_directory(
            &self,
            _: ExecutionId,
            _: VolumeId,
            _: &str,
            _: &FsalAccessPolicy,
            _: Option<uuid::Uuid>,
        ) -> Result<(), FsalError> {
            unimplemented!("stub")
        }

        async fn rename(
            &self,
            _: ExecutionId,
            _: VolumeId,
            _: &str,
            _: &str,
            _: &FsalAccessPolicy,
            _: Option<uuid::Uuid>,
        ) -> Result<(), FsalError> {
            unimplemented!("stub")
        }
    }

    fn mount(runtime: tokio::runtime::Handle) -> FuseFsal {
        FuseFsal {
            backend: Arc::new(Probing),
            context: FuseVolumeContext {
                execution_id: ExecutionId::new(),
                volume_id: VolumeId::new(),
                workflow_execution_id: None,
                container_uid: 0,
                container_gid: 0,
                policy: FsalAccessPolicy::default(),
            },
            inode_table: Arc::new(InodeTable::new()),
            runtime,
            last_completed_op_at: Arc::new(AtomicU64::new(0)),
            in_flight_ops: Arc::new(AtomicU32::new(0)),
            degraded: Arc::new(AtomicBool::new(false)),
            buffers: WriteBuffers::new(WRITE_BUFFER_FLUSH_AT),
            listings: DirListings::new(),
        }
    }

    #[test]
    fn a_missing_name_is_enoent_and_a_failed_read_is_eio() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let mount = mount(rt.handle().clone());
        let answer = |name: &str| {
            mount
                .lookup_entry(ROOT_INODE, name)
                .map(|attr| attr.size)
                .map_err(|errno| format!("{errno:?}"))
        };
        assert_eq!(answer("present"), Ok(3));
        assert_eq!(
            answer("absent"),
            Err(format!("{:?}", Errno::ENOENT)),
            "a name the volume does not hold"
        );
        assert_eq!(
            answer("broken"),
            Err(format!("{:?}", Errno::EIO)),
            "a storage read that failed was reported as a missing name"
        );
        // GETATTR of an inode the kernel holds answers the same way.
        let handle = |path: &str| {
            AegisFileHandle::new(mount.context.execution_id, mount.context.volume_id, path)
        };
        for (path, errno) in [("/absent", Errno::ENOENT), ("/broken", Errno::EIO)] {
            let ino = mount
                .inode_table
                .allocate(handle(path), path.to_string())
                .expect("room for the path");
            assert_eq!(
                mount
                    .attributes(ino)
                    .map(|attr| attr.size)
                    .map_err(|e| format!("{e:?}")),
                Err(format!("{errno:?}")),
                "GETATTR of {path}"
            );
        }
    }

    /// A mount keeps nothing of a name the volume does not hold.
    #[test]
    fn missing_names_leave_the_table_as_it_was() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let mount = mount(rt.handle().clone());
        mount.lookup_entry(ROOT_INODE, "present").expect("present");
        for n in 0..10_000 {
            assert!(mount
                .lookup_entry(ROOT_INODE, &format!("absent-{n}"))
                .is_err());
        }
        assert!(mount.lookup_entry(ROOT_INODE, "broken").is_err());
        assert_eq!(mount.inode_table.len(), 1);
    }
}

#[cfg(test)]
mod mountpoint_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A mount directory, and each parent the daemon creates for it, is 0700:
    /// no other host user can list or reach into a volume's mount
    /// (aegis-architecture ITEM-10; ADR-107 D8). A directory that already
    /// exists is accepted as it is, since it may be a live mount whose mode
    /// the FSAL owns.
    #[test]
    fn a_mount_directory_is_created_private() {
        let root = tempfile::tempdir().expect("scratch root");
        let parent = root.path().join("aegis-fuse-mounts");
        let at = parent.join("volume");
        create_private_dir_all(&at).expect("the mount directory is created");
        for dir in [&parent, &at] {
            let mode = std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{} was created {mode:o}", dir.display());
        }
        create_private_dir_all(&at).expect("an existing directory is accepted");
    }
}

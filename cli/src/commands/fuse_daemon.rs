// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Host-side FUSE daemon CLI subcommand (ADR-107)
//!
//! Runs the FUSE daemon as a standalone process that connects to the
//! orchestrator's FsalService over gRPC and exposes a FuseMountService
//! for the orchestrator to request mount/unmount operations.
//!
//! # Architecture
//!
//! - **Layer:** Interface / Presentation Layer
//! - **Purpose:** CLI entry point for the host-side FUSE daemon

use anyhow::{Context, Result};
use clap::Subcommand;
use colored::Colorize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::RwLock;
use tonic::transport::Server;
use tonic::{Request, Response, Status};
use tracing::{info, warn};

use aegis_orchestrator_core::domain::secrets::SensitiveUrl;
use aegis_orchestrator_core::presentation::grpc::health::{
    service_name, GrpcHealth, ServingStatus,
};

use aegis_orchestrator_core::infrastructure::aegis_runtime_proto::fuse_mount_service_server::{
    FuseMountService, FuseMountServiceServer,
};
use aegis_orchestrator_core::infrastructure::aegis_runtime_proto::{
    FuseHealthRequest, FuseHealthResponse, FuseMountRequest, FuseMountResponse, FuseUnmountRequest,
    FuseUnmountResponse,
};
use aegis_orchestrator_core::infrastructure::fuse::daemon::{
    default_mountpoint, DegradedMountRegistry, FuseDaemonError, FuseFsalDaemon, FuseMountHandle,
    FuseVolumeContext,
};
use aegis_orchestrator_core::infrastructure::fuse::grpc_backend::GrpcFsalBackend;
use aegis_orchestrator_core::infrastructure::unix_socket;

use super::fuse_mount_cleanup::{cleanup_stale_mounts, HostMountSystem};
use crate::output::OutputFormat;

#[derive(Subcommand)]
pub enum FuseDaemonCommand {
    /// Start the FUSE daemon process
    Start {
        /// gRPC endpoint of the orchestrator's FsalService: an address, or
        /// its socket file as unix:///path
        #[arg(long, default_value = "grpc://127.0.0.1:50051")]
        orchestrator_url: String,

        /// Host directory prefix for FUSE mountpoints
        #[arg(long, default_value = "/tmp/aegis-fuse-mounts")]
        mount_prefix: String,

        /// Address to listen on for FuseMountService gRPC
        #[arg(long, default_value = "0.0.0.0:50053")]
        listen_addr: String,

        /// Socket file to serve FuseMountService on as well, in a directory
        /// closed to the host's other users
        #[arg(long)]
        listen_socket: Option<PathBuf>,
    },

    /// Check FUSE daemon status
    Status,
}

/// Active mount handles keyed by `"{execution_id}/{volume_id}"`.
type MountHandleMap<H = FuseMountHandle> = Arc<RwLock<HashMap<String, H>>>;

/// A mount this daemon serves, as the service keeps it: [`FuseMountHandle`],
/// or a test's stand-in for one.
///
/// With [`Mounter`] it is the seam between the service's calls and the work
/// that holds a thread until the kernel has answered: the making of a mount
/// and its taking down.
trait Mounted: Send + Sync + 'static {
    /// The host path the mount is on.
    fn mountpoint(&self) -> &str;

    /// When the mount was made.
    fn created_at(&self) -> std::time::Instant;

    /// Takes the mount down. Holds its thread until the kernel has flushed
    /// and released it.
    fn take_down(self);
}

impl Mounted for FuseMountHandle {
    fn mountpoint(&self) -> &str {
        FuseMountHandle::mountpoint(self)
    }

    fn created_at(&self) -> std::time::Instant {
        FuseMountHandle::created_at(self)
    }

    fn take_down(self) {
        // Flush the kernel page cache before dropping the FUSE mount handle.
        if let Ok(fd) = std::fs::File::open(self.mountpoint()) {
            use std::os::unix::io::AsRawFd;
            // SAFETY: fd is a valid open file descriptor.
            if unsafe { libc::syncfs(fd.as_raw_fd()) } != 0 {
                let err = std::io::Error::last_os_error();
                warn!(
                    mountpoint = %self.mountpoint(),
                    error = %err,
                    "syncfs before FUSE unmount failed"
                );
            }
        }
        // Dropping the FuseMountHandle triggers the actual unmount.
        drop(self);
    }
}

/// What makes a mount: [`FuseFsalDaemon`], or a test's stand-in for it.
trait Mounter: Send + Sync + 'static {
    type Mount: Mounted;

    /// Mounts a volume on `mountpoint`. Holds its thread until the kernel
    /// has the mount.
    fn mount(
        &self,
        mountpoint: &Path,
        context: FuseVolumeContext,
    ) -> Result<Self::Mount, FuseDaemonError>;
}

impl Mounter for FuseFsalDaemon {
    type Mount = FuseMountHandle;

    fn mount(
        &self,
        mountpoint: &Path,
        context: FuseVolumeContext,
    ) -> Result<FuseMountHandle, FuseDaemonError> {
        FuseFsalDaemon::mount(self, mountpoint, context)
    }
}

/// Takes each of `mounts` down and removes its directory, on the runtime's
/// blocking threads.
///
/// Taking a mount down waits for the kernel: it flushes what the mount still
/// holds, through this daemon's own calls to the orchestrator, and then
/// releases it. On a worker of the runtime that wait held the worker, and
/// with it a share of what answers every other mount's reads: the one channel
/// to the orchestrator. Several at once, as when a run with several steps
/// ends, left that channel few workers or none (ITEM-566).
///
/// Each mount comes with its record in [`MountsInProgress`], which ends when
/// its directory is removed, so the orphan reaper leaves it alone meanwhile.
async fn take_down_all<H: Mounted>(mounts: Vec<(H, MountInProgress)>) -> Result<(), Status> {
    tokio::task::spawn_blocking(move || {
        for (mount, in_progress) in mounts {
            let mountpoint = mount.mountpoint().to_string();
            mount.take_down();
            let _ = std::fs::remove_dir(&mountpoint);
            drop(in_progress);
        }
    })
    .await
    .map_err(|e| Status::internal(format!("FUSE unmount did not end: {e}")))
}

/// The mountpoints whose mount has begun and whose handle is not yet in the
/// [`MountHandleMap`], or whose handle has left it and whose mount is not yet
/// taken down, with how many of each are under way.
///
/// A mount creates its directory before it has a handle
/// (`FuseFsalDaemon::mount` creates it, then mounts on it), so the orphan
/// reaper, which removes every directory no handle names, took a mount in
/// progress for an orphan: on 2026-10-02 the daemon logged "Mounting
/// /tmp/aegis-fuse-mounts/35b82af3-…" and, 11 ms later, "Reaped orphaned FUSE
/// mount directory" for the same path; the mount then failed with
/// "fusermount3: failed to access mountpoint". The mount path records its
/// mountpoint here before the directory exists and clears it only once the
/// handle is registered; the reaper reads this record and the handle map
/// together, so no mount is ever seen in neither.
///
/// A mount that is taken down is recorded the same way, from the moment its
/// handle leaves the map, under the map's write lock, until its directory is
/// removed: the reaper would otherwise unmount it lazily under its flush.
#[derive(Clone, Default)]
struct MountsInProgress(Arc<std::sync::Mutex<HashMap<String, usize>>>);

impl MountsInProgress {
    /// Records a mount of `mountpoint` as under way until the guard drops.
    fn begin(&self, mountpoint: &str) -> MountInProgress {
        *self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(mountpoint.to_string())
            .or_insert(0) += 1;
        MountInProgress {
            registry: self.clone(),
            mountpoint: mountpoint.to_string(),
        }
    }
}

/// A mount under way; dropping it ends the record.
struct MountInProgress {
    registry: MountsInProgress,
    mountpoint: String,
}

impl Drop for MountInProgress {
    fn drop(&mut self) {
        let mut in_progress = self.registry.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = in_progress.get_mut(&self.mountpoint) {
            *count -= 1;
            if *count == 0 {
                in_progress.remove(&self.mountpoint);
            }
        }
    }
}

/// One pass of the orphan reaper: lazily unmounts and removes each directory
/// under `prefix` that no mount names, active or in progress. Returns the
/// directories removed.
///
/// The caller holds the handle map's read lock for the whole pass, so no
/// handle is registered between the read of `active_mountpoints` and the
/// removal; the pass holds the in-progress record's lock, so no mount begins
/// between its check and its removal. A mount clears its record only after
/// its handle is registered, so every mount is seen in one or the other.
fn reap_orphaned_mount_dirs(
    prefix: &Path,
    active_mountpoints: &HashSet<String>,
    in_progress: &MountsInProgress,
) -> Vec<PathBuf> {
    let mut reaped = Vec::new();
    let Ok(entries) = std::fs::read_dir(prefix) else {
        return reaped;
    };
    let in_progress = in_progress.0.lock().unwrap_or_else(|e| e.into_inner());
    for entry in entries.flatten() {
        let path = entry.path();
        // The entry's type from the directory listing, not `stat(2)`: a stat
        // of a FUSE mount point whose server has exited fails with ENOTCONN,
        // and `is_dir()` then passed exactly the dead mounts by.
        if matches!(entry.file_type(), Ok(t) if !t.is_dir()) {
            continue;
        }
        let named = |mp: &String| Path::new(mp) == path;
        if active_mountpoints.iter().any(named) || in_progress.keys().any(named) {
            continue;
        }
        let path_str = path.to_string_lossy().to_string();
        let _ = std::process::Command::new("fusermount")
            .args(["-uz", &path_str])
            .output();
        if let Ok(()) = std::fs::remove_dir(&path) {
            info!(
                path = %path.display(),
                "Reaped orphaned FUSE mount directory"
            );
            reaped.push(path);
        }
    }
    reaped
}

/// FuseMountService gRPC implementation — receives mount/unmount commands
/// from the orchestrator and creates/destroys FUSE mounts on the host.
struct FuseMountServiceImpl<M: Mounter = FuseFsalDaemon> {
    daemon: Arc<M>,
    mount_prefix: String,
    handles: MountHandleMap<M::Mount>,
    /// Mounts begun and not yet in `handles`, and mounts that left `handles`
    /// and are not yet taken down, read by the orphan reaper.
    mounts_in_progress: MountsInProgress,
    /// Daemon-wide degraded-mount registry, shared with the in-process
    /// `FuseFsalDaemon` instance. Read by the `Health` RPC.
    degraded_registry: DegradedMountRegistry,
}

impl<M: Mounter> FuseMountServiceImpl<M> {
    /// A mount whose handle has just left the handle map, with its record as
    /// in progress. The caller still holds the map's write lock, so the
    /// orphan reaper, which reads under the read lock, sees the mount in the
    /// map or in the record.
    fn leaving(&self, mount: M::Mount) -> (M::Mount, MountInProgress) {
        let in_progress = self.mounts_in_progress.begin(mount.mountpoint());
        (mount, in_progress)
    }
}

fn mount_key(execution_id: &str, volume_id: &str) -> String {
    format!("{execution_id}/{volume_id}")
}

/// The host directory a mount request is mounted on (zaru ITEM-1801).
///
/// An empty `requested` takes [`default_mountpoint`]. Any other must be one
/// directory directly under `prefix`: absolute, a single normal last
/// component, absent or a real directory, never a symlink or a file. A
/// caller that reaches the daemon therefore cannot mount a volume's content
/// over a directory elsewhere on the host, such as a script directory a
/// systemd unit executes. Core never sends one: it lets the daemon decide.
fn confine_mountpoint(
    prefix: &str,
    requested: &str,
    execution_id: &str,
    volume_id: &str,
) -> Result<String, String> {
    if requested.is_empty() {
        return Ok(default_mountpoint(prefix, execution_id, volume_id));
    }
    let refusal = || format!("mount_point {requested} is not a directory directly under {prefix}");
    let path = Path::new(requested);
    if !path.is_absolute()
        || requested.ends_with('/')
        || path.components().any(|c| {
            !matches!(
                c,
                std::path::Component::RootDir | std::path::Component::Normal(_)
            )
        })
        || path.parent() != Some(Path::new(prefix))
    {
        return Err(refusal());
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => Ok(requested.to_string()),
        Ok(_) => Err(refusal()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(requested.to_string()),
        Err(e) => Err(format!("mount_point {requested} could not be read: {e}")),
    }
}

#[tonic::async_trait]
impl<M: Mounter> FuseMountService for FuseMountServiceImpl<M> {
    async fn mount(
        &self,
        request: Request<FuseMountRequest>,
    ) -> Result<Response<FuseMountResponse>, Status> {
        let req = request.into_inner();

        let execution_id = uuid::Uuid::parse_str(&req.execution_id)
            .map_err(|e| Status::invalid_argument(format!("Invalid execution_id: {e}")))?;
        let volume_id = uuid::Uuid::parse_str(&req.volume_id)
            .map_err(|e| Status::invalid_argument(format!("Invalid volume_id: {e}")))?;

        let workflow_execution_id = if req.workflow_execution_id.is_empty() {
            None
        } else {
            Some(
                uuid::Uuid::parse_str(&req.workflow_execution_id).map_err(|e| {
                    Status::invalid_argument(format!("Invalid workflow_execution_id: {e}"))
                })?,
            )
        };

        let mountpoint = confine_mountpoint(
            &self.mount_prefix,
            &req.mount_point,
            &req.execution_id,
            &req.volume_id,
        )
        .map_err(Status::invalid_argument)?;

        let context = FuseVolumeContext {
            execution_id: aegis_orchestrator_core::domain::execution::ExecutionId(execution_id),
            volume_id: aegis_orchestrator_core::domain::volume::VolumeId(volume_id),
            workflow_execution_id,
            container_uid: req.container_uid,
            container_gid: req.container_gid,
            policy: aegis_orchestrator_core::domain::fsal::FsalAccessPolicy {
                read: req.read_paths,
                write: req.write_paths,
            },
        };

        // Recorded before the mount creates its directory, cleared once the
        // handle is registered (or the mount fails): the orphan reaper never
        // sees this directory without one or the other.
        let in_progress = self.mounts_in_progress.begin(&mountpoint);

        // The mount waits for the kernel, so it is made on the runtime's
        // blocking threads: on a worker it held a share of what answers every
        // other mount's reads (`take_down_all`). Its record goes with it, so
        // that it ends with the mount when this call's caller has gone away.
        let daemon = self.daemon.clone();
        let path = PathBuf::from(&mountpoint);
        let (mounted, in_progress) = tokio::task::spawn_blocking(move || {
            let mounted = daemon.mount(&path, context);
            (mounted, in_progress)
        })
        .await
        .map_err(|e| Status::internal(format!("FUSE mount did not end: {e}")))?;
        let handle = mounted.map_err(|e| Status::internal(format!("FUSE mount failed: {e}")))?;

        let key = mount_key(&req.execution_id, &req.volume_id);
        let actual_mountpoint = handle.mountpoint().to_string();
        let mut handles = self.handles.write().await;
        let replaced = handles.insert(key, handle);
        drop(in_progress);
        drop(handles);
        if let Some(replaced) = replaced {
            // An earlier mount under the same key ends as its handle is
            // dropped, which waits for the kernel as well. Its directory is
            // the new mount's and stays.
            let _ = tokio::task::spawn_blocking(move || drop(replaced)).await;
        }

        info!(
            mountpoint = %actual_mountpoint,
            volume_id = %req.volume_id,
            execution_id = %req.execution_id,
            "FUSE mount created via gRPC"
        );

        Ok(Response::new(FuseMountResponse {
            mountpoint: actual_mountpoint,
        }))
    }

    async fn unmount(
        &self,
        request: Request<FuseUnmountRequest>,
    ) -> Result<Response<FuseUnmountResponse>, Status> {
        let req = request.into_inner();

        if req.execution_id.is_empty() {
            // Wildcard unmount: remove ALL mounts for this volume_id regardless
            // of execution_id. Used by DestroyWorkspaceVolume to ensure no stale
            // FUSE mountpoints survive after volume destruction.
            let suffix = format!("/{}", req.volume_id);
            let taken: Vec<(M::Mount, MountInProgress)> = {
                let mut handles = self.handles.write().await;
                let keys_to_remove: Vec<String> = handles
                    .keys()
                    .filter(|k| k.ends_with(&suffix))
                    .cloned()
                    .collect();
                keys_to_remove
                    .iter()
                    .filter_map(|key| handles.remove(key))
                    .map(|mount| self.leaving(mount))
                    .collect()
            };
            let count = taken.len();
            take_down_all(taken).await?;
            if count > 0 {
                info!(
                    volume_id = %req.volume_id,
                    count,
                    "FUSE mount(s) removed via gRPC wildcard unmount"
                );
            } else {
                warn!(
                    volume_id = %req.volume_id,
                    "No active FUSE mounts found for wildcard unmount request"
                );
            }
            return Ok(Response::new(FuseUnmountResponse {
                unmounted: count > 0,
            }));
        }

        let key = mount_key(&req.execution_id, &req.volume_id);

        let removed = {
            let mut handles = self.handles.write().await;
            handles.remove(&key).map(|mount| self.leaving(mount))
        };
        let unmounted = removed.is_some();

        if let Some(leaving) = removed {
            info!(
                volume_id = %req.volume_id,
                execution_id = %req.execution_id,
                "FUSE mount removed via gRPC"
            );
            take_down_all(vec![leaving]).await?;
        } else {
            warn!(
                volume_id = %req.volume_id,
                execution_id = %req.execution_id,
                "No active FUSE mount found for unmount request"
            );
        }

        Ok(Response::new(FuseUnmountResponse { unmounted }))
    }

    async fn health(
        &self,
        _request: Request<FuseHealthRequest>,
    ) -> Result<Response<FuseHealthResponse>, Status> {
        // Pure registry reads — must return in microseconds. NEVER block on
        // I/O here; this RPC is the orchestrator's pre-spawn liveness probe.
        let handles = self.handles.read().await;
        let degraded = self.degraded_registry.read().await;

        let active_mount_count = handles.len() as u64;
        let degraded_mount_count = degraded.len() as u64;
        let oldest_mount_age_secs = handles
            .values()
            .map(|h| h.created_at().elapsed().as_secs())
            .max()
            .unwrap_or(0);
        let healthy = degraded_mount_count == 0;

        Ok(Response::new(FuseHealthResponse {
            healthy,
            active_mount_count,
            degraded_mount_count,
            oldest_mount_age_secs,
            version: env!("CARGO_PKG_VERSION").to_string(),
        }))
    }
}

/// Lazy-unmount every active FUSE mount in the handle map. Used by the
/// SIGTERM handler so that restarting the daemon (`make install-cli`,
/// systemd, or operator-initiated) always releases kernel mount state —
/// preventing the orphan-D-state class of incidents this commit fixes.
///
/// Extracted as a free `pub(crate)` function so it can be unit-tested
/// without spawning a full gRPC server + signal-handling stack.
pub(crate) async fn shutdown_lazy_unmount(handles: MountHandleMap) -> Vec<(String, bool)> {
    let mountpoints: Vec<String> = {
        let guard = handles.read().await;
        guard.values().map(|h| h.mountpoint().to_string()).collect()
    };

    let mut results = Vec::with_capacity(mountpoints.len());
    for path in &mountpoints {
        // Try fusermount -uz first (the standard FUSE umount path), fall back
        // to umount -l. Either flavour performs a lazy unmount: the mount is
        // detached from the filesystem hierarchy immediately and references
        // are cleaned up when they drop. This is the failure mode that fixes
        // the orphan-PID incident.
        let ok = match std::process::Command::new("fusermount")
            .args(["-uz", path])
            .output()
        {
            Ok(out) if out.status.success() => true,
            _ => std::process::Command::new("umount")
                .args(["-l", path])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false),
        };
        info!(
            target: "fuse_health",
            path = %path,
            success = ok,
            "lazy-unmounted FUSE mount during shutdown"
        );
        results.push((path.clone(), ok));
    }

    // Drop the handle map (which triggers per-handle Drop -> fuser session
    // destroy on what's left).
    handles.write().await.clear();
    results
}

/// Awaits SIGTERM or SIGINT (whichever arrives first), then returns. Used by
/// the gRPC server's `serve_with_shutdown` so we can run cleanup on a clean
/// signal instead of relying on Drop-on-process-exit.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        let mut intr = signal(SignalKind::interrupt()).expect("install SIGINT handler");
        tokio::select! {
            _ = term.recv() => info!("FUSE daemon received SIGTERM"),
            _ = intr.recv() => info!("FUSE daemon received SIGINT"),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        info!("FUSE daemon received Ctrl-C");
    }
}

pub async fn handle_command(command: FuseDaemonCommand, _output: OutputFormat) -> Result<()> {
    match command {
        FuseDaemonCommand::Start {
            orchestrator_url,
            mount_prefix,
            listen_addr,
            listen_socket,
        } => {
            info!(
                orchestrator_url = %SensitiveUrl::new(orchestrator_url.as_str()),
                mount_prefix = %mount_prefix,
                listen_addr = %listen_addr,
                "Starting AEGIS FUSE daemon"
            );

            // Connect to orchestrator FsalService
            let backend = GrpcFsalBackend::connect(&orchestrator_url)
                .await
                .context("Failed to connect to orchestrator FsalService")?;

            // Create FuseFsalDaemon with the gRPC backend
            let daemon = Arc::new(FuseFsalDaemon::with_backend(Arc::new(backend)));

            // Ensure mount prefix directory exists
            std::fs::create_dir_all(&mount_prefix)
                .context("Failed to create mount prefix directory")?;

            // Unmount and remove what an earlier instance left under the prefix.
            cleanup_stale_mounts(Path::new(&mount_prefix), &HostMountSystem);

            // Start FuseMountService gRPC server
            let addr = listen_addr.parse().context("Invalid listen address")?;
            let socket = match &listen_socket {
                Some(path) => Some(
                    unix_socket::listen(path)
                        .with_context(|| format!("Cannot listen on {}", path.display()))?,
                ),
                None => None,
            };

            let handles: MountHandleMap = Arc::new(RwLock::new(HashMap::new()));

            // Share the daemon's degraded registry with the gRPC service so
            // the Health RPC can report `degraded_mount_count`.
            let degraded_registry = daemon.degraded_registry();

            let mounts_in_progress = MountsInProgress::default();

            let service = FuseMountServiceImpl {
                daemon,
                mount_prefix: mount_prefix.clone(),
                handles: handles.clone(),
                mounts_in_progress: mounts_in_progress.clone(),
                degraded_registry: degraded_registry.clone(),
            };

            // Spawn periodic mount reaper — cleans up orphaned FUSE mount
            // directories that have no corresponding active handle (e.g. after
            // a crash or missed unmount RPC).
            let reaper_handles = handles.clone();
            let reaper_in_progress = mounts_in_progress.clone();
            let reaper_prefix = PathBuf::from(&mount_prefix);
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
                loop {
                    interval.tick().await;
                    let active = reaper_handles.read().await;
                    let active_mountpoints: HashSet<String> = active
                        .values()
                        .map(|h| h.mountpoint().to_string())
                        .collect();
                    reap_orphaned_mount_dirs(
                        &reaper_prefix,
                        &active_mountpoints,
                        &reaper_in_progress,
                    );
                    drop(active);
                }
            });

            // Periodic FUSE daemon heartbeat. Wedge events become visible in
            // real time: a wedged daemon stops emitting these so Loki can
            // alert without us having to add a Prometheus scrape path.
            let heartbeat_handles = handles.clone();
            let heartbeat_registry = degraded_registry.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
                loop {
                    interval.tick().await;
                    let mounts_guard = heartbeat_handles.read().await;
                    let degraded_count = heartbeat_registry.read().await.len();
                    let oldest_mount_age_secs = mounts_guard
                        .values()
                        .map(|h| h.created_at().elapsed().as_secs())
                        .max()
                        .unwrap_or(0);
                    info!(
                        target: "fuse_health",
                        active_mount_count = mounts_guard.len(),
                        degraded_mount_count = degraded_count,
                        oldest_mount_age_secs = oldest_mount_age_secs,
                        "fuse daemon heartbeat"
                    );
                }
            });

            println!(
                "{}",
                format!("AEGIS FUSE daemon listening on {listen_addr}").green()
            );

            // Run gRPC server until SIGTERM/SIGINT, then lazy-unmount every
            // active mount before exiting so the kernel never holds dangling
            // FUSE mounts after a daemon restart.
            let shutdown_handles = handles.clone();
            // Its one dependency, the orchestrator's FsalService, was
            // connected above before the server starts, or is on its socket at
            // the first call: SERVING once listening.
            let fuse_server = FuseMountServiceServer::new(service);
            let (health, health_server) = GrpcHealth::new(&[service_name(&fuse_server)]).await;
            health.set(ServingStatus::Serving).await;
            let on_address = Server::builder()
                .add_service(health_server)
                .add_service(fuse_server.clone())
                .serve_with_shutdown(addr, shutdown_signal());
            let server_result = match socket {
                Some(socket) => {
                    let on_socket = Server::builder()
                        .add_service(fuse_server)
                        .serve_with_incoming_shutdown(socket, shutdown_signal());
                    tokio::try_join!(on_address, on_socket).map(|_| ())
                }
                None => on_address.await,
            };

            info!("FUSE daemon shutting down; lazy-unmounting all active mounts");
            let unmount_results = shutdown_lazy_unmount(shutdown_handles).await;
            info!(
                count = unmount_results.len(),
                "FUSE daemon shutdown lazy-unmount complete"
            );

            server_result.context("FUSE daemon gRPC server failed")?;

            Ok(())
        }
        FuseDaemonCommand::Status => {
            // TODO: Implement status check via health endpoint
            eprintln!("{}", "FUSE daemon status not yet implemented".yellow());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        confine_mountpoint, default_mountpoint, mount_key, reap_orphaned_mount_dirs,
        shutdown_lazy_unmount, FuseDaemonError, FuseMountRequest, FuseMountService,
        FuseMountServiceImpl, FuseUnmountRequest, FuseVolumeContext, MountHandleMap, Mounted,
        Mounter, MountsInProgress, Request,
    };
    use aegis_orchestrator_core::infrastructure::fuse::daemon::new_degraded_mount_registry;
    use std::collections::{HashMap, HashSet};
    use std::sync::Arc;
    use tokio::sync::RwLock;

    fn mount_prefix() -> tempfile::TempDir {
        tempfile::tempdir().expect("temporary mount prefix")
    }

    /// Regression (production, 2026-10-02, execution 85197647 iteration 3): a
    /// mount whose directory exists and whose handle is not yet registered is
    /// in progress, not an orphan; the reaper removed it 11 ms after the
    /// daemon began mounting there, and the agent then ran without
    /// `/workspace`.
    #[test]
    fn reaper_keeps_the_directory_of_a_mount_in_progress() {
        let prefix = mount_prefix();
        let mountpoint = prefix.path().join("35b82af3-0000-0000-0000-000000000000");
        let in_progress = MountsInProgress::default();

        // The mount path's order: record, then create the directory.
        let mount = in_progress.begin(&mountpoint.to_string_lossy());
        std::fs::create_dir_all(&mountpoint).unwrap();

        let reaped = reap_orphaned_mount_dirs(prefix.path(), &HashSet::new(), &in_progress);

        assert!(reaped.is_empty(), "reaped a mount in progress: {reaped:?}");
        assert!(mountpoint.is_dir(), "the mount's directory must survive");
        drop(mount);
    }

    /// A directory that no handle names and no mount is setting up is still
    /// an orphan, and so is the directory of a mount that has ended.
    #[test]
    fn reaper_removes_a_directory_with_no_handle_and_no_mount_in_progress() {
        let prefix = mount_prefix();
        let orphan = prefix.path().join("aaaaaaaa-0000-0000-0000-000000000000");
        let ended = prefix.path().join("bbbbbbbb-0000-0000-0000-000000000000");
        let active = prefix.path().join("cccccccc-0000-0000-0000-000000000000");
        for dir in [&orphan, &ended, &active] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let in_progress = MountsInProgress::default();
        drop(in_progress.begin(&ended.to_string_lossy()));
        let active_mountpoints = HashSet::from([active.to_string_lossy().to_string()]);

        let mut reaped = reap_orphaned_mount_dirs(prefix.path(), &active_mountpoints, &in_progress);
        reaped.sort();

        assert_eq!(reaped, vec![orphan.clone(), ended.clone()]);
        assert!(!orphan.exists() && !ended.exists());
        assert!(active.is_dir(), "an active mount's directory is kept");
    }

    /// Regression (production, 2026-10-02): a mount whose
    /// server has exited answers `stat` with ENOTCONN, so the reaper's
    /// `is_dir()` passed it by on every pass; it is unmounted and removed.
    #[test]
    #[ignore = "needs fuse-overlayfs and /dev/fuse"]
    fn reaper_unmounts_and_removes_a_dead_mount() {
        use crate::commands::fuse_mount_cleanup::tests::{mounted, overlay};
        let root = mount_prefix();
        let prefix = root.path().join("mounts");
        let mut dead = overlay(
            root.path(),
            &prefix.join("9c0f7a9e-0000-0000-0000-000000000000"),
        );
        dead.kill();

        let reaped =
            reap_orphaned_mount_dirs(&prefix, &HashSet::new(), &MountsInProgress::default());

        assert_eq!(reaped, vec![dead.mountpoint.clone()]);
        assert!(!mounted(&dead.mountpoint) && !dead.mountpoint.exists());
    }

    /// Two mounts of one mountpoint under way: the record holds until both end.
    #[test]
    fn a_mountpoint_stays_in_progress_until_its_last_mount_ends() {
        let prefix = mount_prefix();
        let mountpoint = prefix.path().join("dddddddd-0000-0000-0000-000000000000");
        std::fs::create_dir_all(&mountpoint).unwrap();
        let in_progress = MountsInProgress::default();
        let first = in_progress.begin(&mountpoint.to_string_lossy());
        let second = in_progress.begin(&mountpoint.to_string_lossy());

        drop(first);
        assert!(reap_orphaned_mount_dirs(prefix.path(), &HashSet::new(), &in_progress).is_empty());
        assert!(mountpoint.is_dir());

        drop(second);
        assert_eq!(
            reap_orphaned_mount_dirs(prefix.path(), &HashSet::new(), &in_progress),
            vec![mountpoint.clone()]
        );
    }

    /// Regression: wildcard unmount must correctly identify all mount keys
    /// matching a given volume_id, regardless of execution_id. Before this fix,
    /// gRPC FUSE mounts created during container step execution were never
    /// unmounted — DestroyWorkspaceVolume destroyed the volume but left stale
    /// FUSE mountpoints generating endless DirectoryListed storage events.
    ///
    /// The fix uses a suffix-matching pattern: when execution_id is empty,
    /// all keys ending with "/{volume_id}" are removed.
    #[test]
    fn test_wildcard_unmount_matches_all_executions_for_volume() {
        let volume_id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let exec_1 = "11111111-1111-1111-1111-111111111111";
        let exec_2 = "22222222-2222-2222-2222-222222222222";
        let other_volume = "ffffffff-ffff-ffff-ffff-ffffffffffff";

        let key_1 = mount_key(exec_1, volume_id);
        let key_2 = mount_key(exec_2, volume_id);
        let key_other = mount_key(exec_1, other_volume);

        let suffix = format!("/{volume_id}");

        assert!(
            key_1.ends_with(&suffix),
            "key for exec_1/volume must match wildcard"
        );
        assert!(
            key_2.ends_with(&suffix),
            "key for exec_2/volume must match wildcard"
        );
        assert!(
            !key_other.ends_with(&suffix),
            "key for different volume must NOT match wildcard"
        );
    }

    #[test]
    fn each_executions_mount_of_a_volume_has_its_own_path_directly_under_the_prefix() {
        let volume = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let first = default_mountpoint("/run/aegis/fuse", "step-1", volume);
        let second = default_mountpoint("/run/aegis/fuse", "step-2", volume);
        assert_ne!(first, second);
        for path in [&first, &second] {
            assert_eq!(
                std::path::Path::new(path).parent(),
                Some(std::path::Path::new("/run/aegis/fuse")),
                "the orphan reaper reads only the prefix's own directories"
            );
        }
    }

    /// zaru ITEM-1801: a mount request's `mount_point` is confined to the
    /// prefix. An empty one takes the default; any other must be one fresh
    /// or real directory directly under the prefix. A path elsewhere on the
    /// host (the daemon user's scripts, which a systemd unit executes), a
    /// `..`, a deeper path, the prefix itself, a relative path, a symlink
    /// and a file are refused, so no caller mounts a volume over them.
    #[test]
    fn a_requested_mount_point_outside_the_prefix_is_refused() {
        let prefix = mount_prefix();
        let root = prefix.path().to_str().expect("a UTF-8 prefix").to_string();
        let volume = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let execution = "11111111-2222-3333-4444-555555555555";

        assert_eq!(
            confine_mountpoint(&root, "", execution, volume),
            Ok(default_mountpoint(&root, execution, volume))
        );
        let fresh = format!("{root}/{volume}");
        assert_eq!(
            confine_mountpoint(&root, &fresh, execution, volume),
            Ok(fresh.clone())
        );
        std::fs::create_dir(&fresh).expect("an existing mount directory");
        assert_eq!(
            confine_mountpoint(&root, &fresh, execution, volume),
            Ok(fresh.clone())
        );

        let outside = tempfile::tempdir().expect("a directory outside the prefix");
        let outside_path = outside.path().to_str().expect("UTF-8").to_string();
        let link = format!("{root}/linked");
        std::os::unix::fs::symlink(outside.path(), &link).expect("a symlink under the prefix");
        let file = format!("{root}/a-file");
        std::fs::write(&file, b"").expect("a file under the prefix");
        for refused in [
            "/home/aegis/aegis-platform-deployment/scripts".to_string(),
            outside_path,
            format!("{root}/../escaped"),
            format!("{root}/{volume}/nested"),
            root.clone(),
            format!("{root}/"),
            "relative/mount".to_string(),
            link,
            file,
        ] {
            assert!(
                confine_mountpoint(&root, &refused, execution, volume).is_err(),
                "admitted mount point {refused}"
            );
        }
    }

    /// Regression: exact unmount (with both execution_id and volume_id) must
    /// only match the specific (execution_id, volume_id) pair — not other
    /// executions of the same volume.
    #[test]
    fn test_exact_unmount_matches_only_specific_key() {
        let volume_id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let exec_1 = "11111111-1111-1111-1111-111111111111";
        let exec_2 = "22222222-2222-2222-2222-222222222222";

        let key_1 = mount_key(exec_1, volume_id);
        let key_2 = mount_key(exec_2, volume_id);

        assert_ne!(
            key_1, key_2,
            "different execution_ids must produce different keys"
        );
        assert_eq!(
            key_1,
            mount_key(exec_1, volume_id),
            "same inputs must produce identical keys"
        );
    }

    /// Regression: `shutdown_lazy_unmount` on an empty handle map must
    /// return cleanly (zero iterations, empty result vec) without
    /// invoking any external commands. This validates the happy-path
    /// branch the SIGTERM handler hits when no mounts are active.
    #[tokio::test]
    async fn shutdown_lazy_unmount_empty_map_succeeds() {
        let handles: MountHandleMap = Arc::new(RwLock::new(HashMap::new()));
        let results = shutdown_lazy_unmount(handles.clone()).await;
        assert!(
            results.is_empty(),
            "empty handle map must produce zero unmount results"
        );
        assert_eq!(
            handles.read().await.len(),
            0,
            "handle map must remain empty after shutdown"
        );
    }

    /// The kernel, as far as a mount's making and its taking down wait for
    /// it: a test holds it, and every call that reaches it then holds its
    /// thread until the test releases it.
    #[derive(Clone, Default)]
    struct Kernel {
        held: Arc<std::sync::Mutex<Held>>,
        changed: Arc<std::sync::Condvar>,
    }

    #[derive(Default)]
    struct Held {
        holding: bool,
        waiting: usize,
    }

    impl Kernel {
        fn hold(&self) {
            self.held.lock().unwrap().holding = true;
        }

        fn release(&self) {
            self.held.lock().unwrap().holding = false;
            self.changed.notify_all();
        }

        /// What a call that needs the kernel does: it holds its thread while
        /// the kernel is held.
        fn answer(&self) {
            let mut held = self.held.lock().unwrap();
            held.waiting += 1;
            self.changed.notify_all();
            while held.holding {
                held = self.changed.wait(held).unwrap();
            }
            held.waiting -= 1;
        }

        /// Whether a call reached the kernel and is held there, within
        /// `within`. Releases the kernel when none did, so that nothing stays
        /// held when the test fails on it.
        fn holds_a_call(&self, within: std::time::Duration) -> bool {
            let held = self.held.lock().unwrap();
            let (held, waited) = self
                .changed
                .wait_timeout_while(held, within, |held| held.waiting == 0)
                .unwrap();
            let reached = !waited.timed_out();
            drop(held);
            if !reached {
                self.release();
            }
            reached
        }
    }

    /// Stands in for [`super::FuseFsalDaemon`]: it makes the mount's
    /// directory, as the daemon does, and waits for the test's kernel where
    /// the daemon waits for the host's.
    struct StandInMounter {
        kernel: Kernel,
    }

    struct StandInMount {
        mountpoint: String,
        created_at: std::time::Instant,
        kernel: Kernel,
    }

    impl Mounter for StandInMounter {
        type Mount = StandInMount;

        fn mount(
            &self,
            mountpoint: &std::path::Path,
            _context: FuseVolumeContext,
        ) -> Result<StandInMount, FuseDaemonError> {
            std::fs::create_dir_all(mountpoint)?;
            self.kernel.answer();
            Ok(StandInMount {
                mountpoint: mountpoint.display().to_string(),
                created_at: std::time::Instant::now(),
                kernel: self.kernel.clone(),
            })
        }
    }

    impl Mounted for StandInMount {
        fn mountpoint(&self) -> &str {
            &self.mountpoint
        }

        fn created_at(&self) -> std::time::Instant {
            self.created_at
        }

        fn take_down(self) {
            self.kernel.answer();
        }
    }

    type StandInService = Arc<FuseMountServiceImpl<StandInMounter>>;

    fn service_over(prefix: &std::path::Path, kernel: &Kernel) -> StandInService {
        Arc::new(FuseMountServiceImpl {
            daemon: Arc::new(StandInMounter {
                kernel: kernel.clone(),
            }),
            mount_prefix: prefix.to_string_lossy().to_string(),
            handles: Arc::new(RwLock::new(HashMap::new())),
            mounts_in_progress: MountsInProgress::default(),
            degraded_registry: new_degraded_mount_registry(),
        })
    }

    const VOLUME: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    const OTHER_VOLUME: &str = "ffffffff-ffff-ffff-ffff-ffffffffffff";
    const ONE_STEP: &str = "11111111-1111-1111-1111-111111111111";
    const OTHER_STEP: &str = "22222222-2222-2222-2222-222222222222";

    /// How long a call may take to reach the kernel.
    const REACHES_THE_KERNEL: std::time::Duration = std::time::Duration::from_secs(10);
    /// How long a read may take while the kernel is held.
    const ANSWERED_WITHIN: std::time::Duration = std::time::Duration::from_secs(2);

    fn mount_request(execution_id: &str, volume_id: &str) -> Request<FuseMountRequest> {
        Request::new(FuseMountRequest {
            volume_id: volume_id.to_string(),
            execution_id: execution_id.to_string(),
            mount_point: String::new(),
            read_paths: vec!["/".to_string()],
            write_paths: Vec::new(),
            container_uid: 0,
            container_gid: 0,
            workflow_execution_id: String::new(),
        })
    }

    fn unmount_request(execution_id: &str, volume_id: &str) -> Request<FuseUnmountRequest> {
        Request::new(FuseUnmountRequest {
            volume_id: volume_id.to_string(),
            execution_id: execution_id.to_string(),
        })
    }

    /// The daemon's runtime with one worker, so that one call that holds its
    /// worker leaves none.
    fn one_worker() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("a runtime")
    }

    /// Whether a read on a mount is answered within [`ANSWERED_WITHIN`], as
    /// far as the runtime decides it. A mount's read is served on a thread of
    /// its own, which waits on the runtime for the call to the orchestrator;
    /// a task of the runtime carries that call. Here the thread is a plain
    /// one and the task answers at once, so the read waits for nothing but a
    /// worker to run the task.
    fn a_read_is_answered(runtime: &tokio::runtime::Runtime) -> bool {
        let handle = runtime.handle().clone();
        let (answer, answered) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let read = handle.block_on(async { tokio::spawn(async { b"file".to_vec() }).await });
            let _ = answer.send(read);
        });
        matches!(answered.recv_timeout(ANSWERED_WITHIN), Ok(Ok(bytes)) if bytes == b"file")
    }

    fn mounted_keys(runtime: &tokio::runtime::Runtime, service: &StandInService) -> Vec<String> {
        let mut keys: Vec<String> =
            runtime.block_on(async { service.handles.read().await.keys().cloned().collect() });
        keys.sort();
        keys
    }

    /// ITEM-566: taking a mount down waits for the kernel, and that wait was
    /// on a worker of the runtime. One worker here, so one such wait left
    /// none: the read of another mount, which a task of the runtime carries
    /// to the orchestrator, was not answered until the unmount had ended.
    #[test]
    fn a_read_on_another_mount_is_answered_while_an_unmount_waits_for_the_kernel() {
        let prefix = mount_prefix();
        let kernel = Kernel::default();
        let runtime = one_worker();
        let service = service_over(prefix.path(), &kernel);
        for step in [ONE_STEP, OTHER_STEP] {
            runtime
                .block_on(service.mount(mount_request(step, VOLUME)))
                .expect("a mount");
        }

        kernel.hold();
        let ending = service.clone();
        let unmount =
            runtime.spawn(async move { ending.unmount(unmount_request(ONE_STEP, VOLUME)).await });
        assert!(
            kernel.holds_a_call(REACHES_THE_KERNEL),
            "the unmount never reached the kernel"
        );
        let answered = a_read_is_answered(&runtime);
        kernel.release();
        let unmounted = runtime
            .block_on(unmount)
            .expect("the unmount's task")
            .expect("the unmount")
            .into_inner()
            .unmounted;

        assert!(answered, "a read on the other mount waited for the unmount");
        assert!(unmounted);
        assert_eq!(
            mounted_keys(&runtime, &service),
            vec![mount_key(OTHER_STEP, VOLUME)]
        );
    }

    /// The same for the call that takes down every mount of a volume, which
    /// kept the handle map locked as well while it waited.
    #[test]
    fn a_read_on_another_mount_is_answered_while_a_volumes_mounts_are_taken_down() {
        let prefix = mount_prefix();
        let kernel = Kernel::default();
        let runtime = one_worker();
        let service = service_over(prefix.path(), &kernel);
        for (step, volume) in [
            (ONE_STEP, VOLUME),
            (OTHER_STEP, VOLUME),
            (OTHER_STEP, OTHER_VOLUME),
        ] {
            runtime
                .block_on(service.mount(mount_request(step, volume)))
                .expect("a mount");
        }

        kernel.hold();
        let ending = service.clone();
        let unmount =
            runtime.spawn(async move { ending.unmount(unmount_request("", VOLUME)).await });
        assert!(
            kernel.holds_a_call(REACHES_THE_KERNEL),
            "the unmount never reached the kernel"
        );
        let answered = a_read_is_answered(&runtime);
        kernel.release();
        let unmounted = runtime
            .block_on(unmount)
            .expect("the unmount's task")
            .expect("the unmount")
            .into_inner()
            .unmounted;

        assert!(answered, "a read on the other mount waited for the unmount");
        assert!(unmounted);
        assert_eq!(
            mounted_keys(&runtime, &service),
            vec![mount_key(OTHER_STEP, OTHER_VOLUME)]
        );
    }

    /// The same for the making of a mount: the kernel mount was made on a
    /// worker of the runtime.
    #[test]
    fn a_read_on_another_mount_is_answered_while_a_mount_waits_for_the_kernel() {
        let prefix = mount_prefix();
        let kernel = Kernel::default();
        let runtime = one_worker();
        let service = service_over(prefix.path(), &kernel);
        runtime
            .block_on(service.mount(mount_request(OTHER_STEP, VOLUME)))
            .expect("a mount");

        kernel.hold();
        let starting = service.clone();
        let mount =
            runtime.spawn(async move { starting.mount(mount_request(ONE_STEP, VOLUME)).await });
        assert!(
            kernel.holds_a_call(REACHES_THE_KERNEL),
            "the mount never reached the kernel"
        );
        let answered = a_read_is_answered(&runtime);
        kernel.release();
        let mountpoint = runtime
            .block_on(mount)
            .expect("the mount's task")
            .expect("the mount")
            .into_inner()
            .mountpoint;

        assert!(answered, "a read on the other mount waited for the mount");
        assert_eq!(
            mountpoint,
            default_mountpoint(&prefix.path().to_string_lossy(), ONE_STEP, VOLUME)
        );
        assert_eq!(
            mounted_keys(&runtime, &service),
            vec![mount_key(ONE_STEP, VOLUME), mount_key(OTHER_STEP, VOLUME)]
        );
    }

    /// A mount that is being taken down is in the handle map no longer, and
    /// its directory is still there: the orphan reaper took it for an orphan
    /// and unmounted it lazily under the flush.
    #[test]
    fn the_reaper_keeps_the_directory_of_a_mount_being_taken_down() {
        let prefix = mount_prefix();
        let kernel = Kernel::default();
        let runtime = one_worker();
        let service = service_over(prefix.path(), &kernel);
        let mountpoint = runtime
            .block_on(service.mount(mount_request(ONE_STEP, VOLUME)))
            .expect("a mount")
            .into_inner()
            .mountpoint;
        let mountpoint = std::path::PathBuf::from(mountpoint);
        assert!(mountpoint.is_dir(), "the stand-in makes the directory");

        kernel.hold();
        let ending = service.clone();
        let unmount =
            runtime.spawn(async move { ending.unmount(unmount_request(ONE_STEP, VOLUME)).await });
        assert!(
            kernel.holds_a_call(REACHES_THE_KERNEL),
            "the unmount never reached the kernel"
        );
        let reaped =
            reap_orphaned_mount_dirs(prefix.path(), &HashSet::new(), &service.mounts_in_progress);
        kernel.release();
        runtime
            .block_on(unmount)
            .expect("the unmount's task")
            .expect("the unmount");

        assert!(
            reaped.is_empty(),
            "reaped a mount being taken down: {reaped:?}"
        );
        assert!(!mountpoint.exists(), "the unmount removes the directory");
    }
}

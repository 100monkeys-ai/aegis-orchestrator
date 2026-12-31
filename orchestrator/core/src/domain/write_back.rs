// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The write-back queue (ADR-036 Updates, storage step 4)
//!
//! While this host holds a volume's lease, the files the volume gains here
//! are kept in memory and sent to the filer in batches: a file's create and
//! its data become one `CreateEntry` carrying its chunks (or its content,
//! under [`INLINE_LIMIT`]), and every entry of a batch goes on one ordered
//! stream. A batch goes when the queue is due (its oldest change is
//! [`MAX_AGE`] old, or it holds [`MAX_MUTATIONS`] changes or
//! [`MAX_VOLUME_BYTES`]), when a caller needs it in storage (fsync, a change
//! the queue does not hold, the lease about to be released, shutdown), and
//! when another host asks for a drain.
//!
//! **What the queue holds.** Only what this host knows wholly: directories
//! and files created under the epoch and not yet sent. Every other change
//! (a write to a file already in storage, a delete or rename of one) is a
//! barrier: the queue drains, then the change goes straight to storage as
//! before.
//!
//! **What it answers.** A file or directory it holds, and the absence of a
//! name in a directory it knows whole: one it created under the epoch, or
//! listed under it. That is how a create costs no lookup: the parent is
//! known, so the name's absence is known.
//!
//! **The fence.** Before a batch, the lease is confirmed by both clocks
//! ([`WriteBackLease::fence`]); every request of the batch ends by the
//! local deadline; every entry is stamped with the epoch and refused by the
//! filer if it carries a newer one. A lease held elsewhere drops the queue
//! with EIO, counted (ruling (a)). A lease that could not be confirmed keeps
//! it for the next try.
//!
//! **What is lost is told.** Changes dropped, or refused by the filer, are
//! remembered: every later fsync, and the end of every step that has the
//! volume, answers with them until the volume is let go of here. The answer
//! names the volume and their number; the log says why.
//!
//! **At a stop** ([`WriteBack::sync_all`]) nothing more is queued: each later
//! change goes to storage before it is answered. A volume with all of its
//! changes in storage, and none lost, has its lease given up, which tells the
//! next start of this node so.
//!
//! # Architecture
//!
//! - **Layer:** Domain
//! - **Purpose:** Batch a leased volume's new files into few filer writes

use async_trait::async_trait;
use futures::StreamExt;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, Notify};

use crate::domain::storage::{DirEntry, FileAttributes, FileType, StorageError};
use crate::domain::volume::VolumeId;
use crate::domain::volume_lease::{Fence, LeaseEpoch, LeaseListener, WriteBackLease, WriteMode};

/// A file this size or smaller goes in its entry, with no chunk.
pub const INLINE_LIMIT: usize = 4 * 1024;
/// The largest chunk a file is cut into.
pub const CHUNK_SIZE: usize = 8 * 1024 * 1024;
/// How many chunks upload at once.
pub const UPLOADS_AT_ONCE: usize = 16;
/// A queue whose oldest change is this old is due.
pub const MAX_AGE: Duration = Duration::from_secs(2);
/// A directory storage could not list is not listed again for this long.
pub const UNLISTED_FOR: Duration = Duration::from_secs(30);
/// A queue holding this many changes is due.
pub const MAX_MUTATIONS: usize = 4096;
/// A queue holding this many bytes is due.
pub const MAX_VOLUME_BYTES: u64 = 64 * 1024 * 1024;
/// The queues of this host holding this many bytes between them are due,
/// the largest first.
pub const MAX_HOST_BYTES: u64 = 256 * 1024 * 1024;
/// A write that would take a queue past this drains it first.
pub const HARD_VOLUME_BYTES: u64 = 2 * MAX_VOLUME_BYTES;
/// How often the queues are looked at.
const TICK: Duration = Duration::from_millis(250);
/// How long a drain waits to have the lease confirmed.
const FENCE_WITHIN: Duration = Duration::from_secs(5);
/// How long after a drain that failed a step's end tries the next.
const SEND_AGAIN_AFTER: Duration = Duration::from_millis(500);

/// The epoch stamp every entry the queue writes carries.
pub const EPOCH_KEY: &str = "aegis-lease-epoch";
/// How many newer epochs an entry's write is refused over.
pub const FENCED_EPOCHS: i64 = 8;

/// One chunk stored on a volume server, not yet in any entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedChunk {
    pub offset: u64,
    pub size: u64,
    /// The filer's own description of the chunk, opaque here.
    pub stored: Vec<u8>,
}

/// A file's content as its entry holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    Inline(Vec<u8>),
    Chunks {
        size: u64,
        chunks: Vec<UploadedChunk>,
    },
}

/// One entry the queue writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mutation {
    Directory {
        path: String,
        mtime: i64,
    },
    File {
        path: String,
        mode: u32,
        mtime: i64,
        content: Content,
    },
}

impl Mutation {
    pub fn path(&self) -> &str {
        match self {
            Mutation::Directory { path, .. } | Mutation::File { path, .. } => path,
        }
    }
}

/// What became of one mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    Done,
    /// The entry carries a newer epoch: another host holds the lease.
    Fenced,
    Failed(String),
}

/// The filer, as the queue writes to it.
#[async_trait]
pub trait FilerBatchPort: Send + Sync {
    /// Store `data`, the bytes at `offset` of the file at `path`, as a
    /// chunk no entry holds yet.
    async fn upload(
        &self,
        path: &str,
        offset: u64,
        data: Vec<u8>,
        deadline: Instant,
    ) -> Result<UploadedChunk, StorageError>;

    /// Apply `batch` in order on one stream, each entry stamped with
    /// `epoch` and refused if it holds a newer one; one answer per mutation.
    async fn apply(
        &self,
        epoch: LeaseEpoch,
        batch: Vec<Mutation>,
        deadline: Instant,
    ) -> Result<Vec<Applied>, StorageError>;
}

#[derive(Debug, Clone)]
struct PendingFile {
    data: Vec<u8>,
    mode: u32,
    mtime: i64,
}

/// Changes that will never be in storage.
struct Lost {
    changes: usize,
    /// Somebody was told of all of them.
    told: bool,
}

/// One volume's queue and what it knows.
#[derive(Default)]
struct VolumeQueue {
    /// The epoch the queue and its knowledge are under.
    epoch: Option<LeaseEpoch>,
    dirs: BTreeSet<String>,
    files: BTreeMap<String, PendingFile>,
    /// Directories known whole under the epoch: every name in each.
    known: HashMap<String, HashMap<String, FileType>>,
    /// Directories storage could not list, and when it was asked.
    unlisted: HashMap<String, Instant>,
    first_at: Option<Instant>,
    bytes: u64,
    urgent: bool,
    lost: Option<Lost>,
}

impl VolumeQueue {
    fn len(&self) -> usize {
        self.dirs.len() + self.files.len()
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn due(&self, now: Instant) -> bool {
        !self.is_empty()
            && (self.urgent
                || self.len() >= MAX_MUTATIONS
                || self.bytes >= MAX_VOLUME_BYTES
                || self.first_at.is_some_and(|at| now >= at + MAX_AGE))
    }

    fn forget_knowledge(&mut self) {
        self.known.clear();
        self.unlisted.clear();
    }

    /// How many changes are lost.
    fn lost_changes(&self) -> usize {
        self.lost.as_ref().map_or(0, |lost| lost.changes)
    }

    /// Remember that `changes` more are lost. `told`: a step's end was told
    /// already that these, and those lost before, are not in storage.
    fn lose(&mut self, changes: usize, told: bool) {
        let changes = self.lost_changes() + changes;
        self.lost = Some(Lost { changes, told });
    }

    /// The error that tells what `volume` lost, if it lost anything.
    fn tell_loss(&mut self, volume: VolumeId) -> Result<(), StorageError> {
        let Some(lost) = &mut self.lost else {
            return Ok(());
        };
        lost.told = true;
        Err(StorageError::IoError(format!(
            "volume {volume}: {} changes did not reach storage",
            lost.changes
        )))
    }

    fn name_in<'a>(&self, path: &'a str) -> Option<(&'a str, &'a str)> {
        split(path)
    }

    /// Whether `path`'s name is known absent from its known parent.
    fn known_absent(&self, path: &str) -> bool {
        self.name_in(path).is_some_and(|(parent, name)| {
            self.known
                .get(parent)
                .is_some_and(|names| !names.contains_key(name))
        })
    }

    fn note(&mut self, path: &str, kind: Option<FileType>) {
        if let Some((parent, name)) = split(path) {
            if let Some(names) = self.known.get_mut(parent) {
                match kind {
                    Some(kind) => {
                        names.insert(name.to_string(), kind);
                    }
                    None => {
                        names.remove(name);
                    }
                }
            }
        }
    }
}

/// `path` as its parent directory and its name; `None` for the root.
fn split(path: &str) -> Option<(&str, &str)> {
    let (parent, name) = path.trim_end_matches('/').rsplit_once('/')?;
    if name.is_empty() {
        return None;
    }
    Some((if parent.is_empty() { "/" } else { parent }, name))
}

fn depth(path: &str) -> usize {
    path.matches('/').count()
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

struct Shared {
    lease: Arc<dyn WriteBackLease>,
    port: Arc<dyn FilerBatchPort>,
    host_bytes: AtomicU64,
    /// The process is stopping: nothing more is queued.
    stopping: AtomicBool,
    /// Volumes of which a step's end was told that what is queued now is not
    /// in storage. A volume leaves with the next change queued for it.
    told: parking_lot::Mutex<HashSet<VolumeId>>,
}

impl Shared {
    /// How `volume`'s new writes go now.
    fn mode(&self, volume: VolumeId) -> WriteMode {
        if self.stopping.load(Ordering::SeqCst) {
            return WriteMode::WriteThrough;
        }
        self.lease.mode(volume)
    }

    /// Whether a step's end was told of what is queued for `volume`. Asked
    /// once, when the queue is emptied.
    fn take_told(&self, volume: VolumeId) -> bool {
        self.told.lock().remove(&volume)
    }
}

/// Every write-back queue of this host.
pub struct WriteBack {
    shared: Arc<Shared>,
    volumes: parking_lot::Mutex<HashMap<VolumeId, Arc<AsyncMutex<VolumeQueue>>>>,
    wake: Notify,
}

impl WriteBack {
    pub fn new(lease: Arc<dyn WriteBackLease>, port: Arc<dyn FilerBatchPort>) -> Self {
        Self {
            shared: Arc::new(Shared {
                lease,
                port,
                host_bytes: AtomicU64::new(0),
                stopping: AtomicBool::new(false),
                told: parking_lot::Mutex::new(HashSet::new()),
            }),
            volumes: parking_lot::Mutex::new(HashMap::new()),
            wake: Notify::new(),
        }
    }

    fn queue(&self, volume: VolumeId) -> Arc<AsyncMutex<VolumeQueue>> {
        self.volumes.lock().entry(volume).or_default().clone()
    }

    /// The queue of `volume`, drained first if the lease no longer covers
    /// what it holds, and set to the lease's current mode. Every FSAL
    /// operation on the volume passes through here; a mutating one keeps
    /// the gate for its whole length, so the volume's changes stay in
    /// order.
    pub async fn gate(&self, volume: VolumeId) -> Result<Gate<'_>, StorageError> {
        let queue = self.queue(volume);
        let mut guard = queue.lock_owned().await;
        let mode = self.shared.mode(volume);
        let covered = matches!(mode, WriteMode::WriteBack(epoch) if guard.epoch == Some(epoch));
        let mut drained = Ok(());
        if !guard.is_empty() && !covered {
            drained = drain(&self.shared, volume, &mut guard).await;
        }
        match mode {
            WriteMode::WriteBack(epoch) if guard.epoch != Some(epoch) => {
                if guard.is_empty() {
                    guard.forget_knowledge();
                    guard.epoch = Some(epoch);
                }
            }
            WriteMode::WriteBack(_) => {}
            WriteMode::WriteThrough => {
                if guard.is_empty() {
                    guard.forget_knowledge();
                    guard.epoch = None;
                }
            }
        }
        drained?;
        let epoch = match mode {
            WriteMode::WriteBack(epoch) if guard.epoch == Some(epoch) => Some(epoch),
            _ => None,
        };
        Ok(Gate {
            write_back: self,
            volume,
            epoch,
            queue: GateGuard(guard),
        })
    }

    /// Wait until this host may read and write `volume` in storage while
    /// another host holds its lease: the holder drained its queue since
    /// this host asked.
    pub async fn clear_to_read(&self, volume: VolumeId) -> Result<(), StorageError> {
        self.shared
            .lease
            .clear_to_read(volume)
            .await
            .map_err(|e| StorageError::Unavailable(format!("{e:#}")))
    }

    /// Send what `volume`'s queue holds, and wait for it. Changes lost before
    /// are answered as an error too.
    pub async fn sync(&self, volume: VolumeId) -> Result<(), StorageError> {
        let queue = self.queue(volume);
        let mut guard = queue.lock().await;
        let drained = drain(&self.shared, volume, &mut guard).await;
        let told = guard.tell_loss(volume);
        drained.and(told)
    }

    /// [`Self::sync`] for a step's end: what storage did not take is sent
    /// again, for at most `within`. The queue is free between two tries.
    /// The error is for the step's own tenant: why is in the log alone.
    pub async fn stored(&self, volume: VolumeId, within: Duration) -> Result<(), StorageError> {
        let queue = self.volumes.lock().get(&volume).cloned();
        let Some(queue) = queue else {
            return Ok(());
        };
        let until = tokio::time::Instant::now() + within;
        let mut missing = None;
        loop {
            let tried = tokio::time::timeout_at(until, async {
                let mut guard = queue.lock().await;
                missing = Some(guard.len() + guard.lost_changes());
                let drained = drain(&self.shared, volume, &mut guard).await;
                if guard.is_empty() {
                    Ok(guard.tell_loss(volume))
                } else {
                    Err(drained.err().unwrap_or(StorageError::Timeout))
                }
            })
            .await;
            let error = match tried {
                Ok(Ok(all)) => return all,
                Ok(Err(error)) => error,
                Err(_) => StorageError::Timeout,
            };
            if tokio::time::Instant::now() + SEND_AGAIN_AFTER >= until {
                self.shared.told.lock().insert(volume);
                tracing::error!(%volume, ?missing, %error, "a step's changes did not reach storage in time");
                let missing = missing.map_or_else(|| "its".to_string(), |n| n.to_string());
                return Err(StorageError::IoError(format!(
                    "volume {volume}: {missing} changes did not reach storage within {} seconds",
                    within.as_secs()
                )));
            }
            tokio::time::sleep(SEND_AGAIN_AFTER).await;
        }
    }

    /// Send what every queue holds, all of them at once: shutdown. From now
    /// on nothing more is queued, for nobody would send it: a change made
    /// later goes to storage, after what its volume's queue still holds,
    /// before it is answered. The lease of each volume mounted here is given
    /// up once all of it is stored.
    pub async fn sync_all(&self) -> Result<(), StorageError> {
        self.shared.stopping.store(true, Ordering::SeqCst);
        let mounted: HashSet<VolumeId> = self.shared.lease.mounted().into_iter().collect();
        let mounted = &mounted;
        let mut volumes: HashSet<VolumeId> = self.volumes.lock().keys().copied().collect();
        volumes.extend(mounted);
        let drained = futures::future::join_all(volumes.into_iter().map(|volume| async move {
            let drained = self.sync(volume).await;
            match &drained {
                Err(error) => {
                    tracing::error!(%volume, %error, "write-back queue not drained at shutdown");
                }
                Ok(()) if mounted.contains(&volume) => self.shared.lease.give_up(volume).await,
                Ok(()) => {}
            }
            drained
        }))
        .await;
        drained.into_iter().collect()
    }

    /// [`Self::sync_all`], for at most `limit`: a process that is killed
    /// while it waits for one volume stores no more of the others either.
    pub async fn sync_all_within(&self, limit: Duration) -> Result<(), StorageError> {
        match tokio::time::timeout(limit, self.sync_all()).await {
            Ok(drained) => drained,
            Err(_) => {
                tracing::error!(
                    limit_secs = limit.as_secs(),
                    bytes_left = self.host_bytes(),
                    "write-back queues still held changes when the time to store them was up; those changes are lost"
                );
                Err(StorageError::Timeout)
            }
        }
    }

    /// The bytes every queue of this host holds.
    pub fn host_bytes(&self) -> u64 {
        self.shared.host_bytes.load(Ordering::Relaxed)
    }

    /// One look at every queue: drain those due, and the largest while the
    /// host holds too much.
    pub async fn tick(&self) {
        let now = Instant::now();
        let queues: Vec<(VolumeId, Arc<AsyncMutex<VolumeQueue>>)> = self
            .volumes
            .lock()
            .iter()
            .map(|(v, q)| (*v, q.clone()))
            .collect();
        let mut sizes = Vec::new();
        for (volume, queue) in &queues {
            // A queue in use is drained by its user when it must be.
            let Ok(mut guard) = queue.try_lock() else {
                continue;
            };
            let mode = self.shared.mode(*volume);
            let covered = matches!(mode, WriteMode::WriteBack(epoch) if guard.epoch == Some(epoch));
            if guard.due(now) || (!guard.is_empty() && !covered) {
                if let Err(error) = drain(&self.shared, *volume, &mut guard).await {
                    tracing::warn!(%volume, %error, "write-back queue not drained");
                }
            } else if !guard.is_empty() {
                sizes.push((guard.bytes, *volume, queue.clone()));
            }
        }
        sizes.sort_by_key(|(bytes, _, _)| std::cmp::Reverse(*bytes));
        for (_, volume, queue) in sizes {
            if self.host_bytes() < MAX_HOST_BYTES {
                break;
            }
            let mut guard = queue.lock().await;
            if let Err(error) = drain(&self.shared, volume, &mut guard).await {
                tracing::warn!(%volume, %error, "write-back queue not drained");
            }
        }
        metrics::gauge!("aegis_write_back_queued_bytes").set(self.host_bytes() as f64);
    }

    /// Look at the queues every 250 ms, and at once when a drain is asked
    /// for.
    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(TICK) => {}
                    _ = self.wake.notified() => {}
                }
                self.tick().await;
            }
        })
    }
}

#[async_trait]
impl LeaseListener for WriteBack {
    fn wanted(&self, volume: VolumeId) {
        if let Some(queue) = self.volumes.lock().get(&volume) {
            if let Ok(mut guard) = queue.try_lock() {
                guard.urgent = true;
            }
        }
        self.wake.notify_one();
    }

    fn releasing(&self, volume: VolumeId, by: Instant) -> bool {
        let queue = self.volumes.lock().get(&volume).cloned();
        let Some(queue) = queue else {
            return true;
        };
        // In use, by a drain among others: the next time it is asked, it is
        // looked at again.
        let Ok(mut guard) = queue.try_lock_owned() else {
            return false;
        };
        if !guard.is_empty() && Instant::now() < by {
            let shared = self.shared.clone();
            tokio::spawn(async move {
                if let Err(error) = drain(&shared, volume, &mut guard).await {
                    tracing::warn!(%volume, %error, "write-back queue not drained before its lease is released");
                }
            });
            return false;
        }
        if !guard.is_empty() {
            let why = "storage did not take them while the volume's lease lasted";
            drop_queue(&self.shared, volume, &mut guard, why);
        }
        self.shared.take_told(volume);
        guard.forget_knowledge();
        guard.epoch = None;
        if guard.lost.as_ref().is_some_and(|lost| lost.told) {
            guard.lost = None;
        }
        true
    }

    async fn stored(&self, volume: VolumeId, within: Duration) -> Result<(), StorageError> {
        WriteBack::stored(self, volume, within).await
    }
}

/// Send what `queue` holds under its epoch, fenced.
async fn drain(
    shared: &Shared,
    volume: VolumeId,
    queue: &mut VolumeQueue,
) -> Result<(), StorageError> {
    queue.urgent = false;
    if queue.is_empty() {
        queue.first_at = None;
        shared.lease.set_drained(volume, true);
        return Ok(());
    }
    let Some(epoch) = queue.epoch else {
        return Err(drop_queue(shared, volume, queue, "it holds no epoch"));
    };
    let fence = tokio::time::timeout(FENCE_WITHIN, shared.lease.fence(volume, epoch)).await;
    let until = match fence.unwrap_or(Fence::Unanswered) {
        Fence::Held { until } => until,
        Fence::Unanswered => {
            metrics::counter!("aegis_write_back_drain_failures_total").increment(1);
            return Err(StorageError::Unavailable(
                "write-back: the volume's lease could not be confirmed".to_string(),
            ));
        }
        Fence::Lost => {
            return Err(drop_queue(
                shared,
                volume,
                queue,
                "the volume's lease is held by another host",
            ))
        }
    };
    let started = Instant::now();

    // The chunks of every file too large for its entry.
    let mut pieces = Vec::new();
    for (path, file) in &queue.files {
        if file.data.len() > INLINE_LIMIT {
            for (index, piece) in file.data.chunks(CHUNK_SIZE).enumerate() {
                pieces.push((path.clone(), (index * CHUNK_SIZE) as u64, piece.to_vec()));
            }
        }
    }
    let port = shared.port.clone();
    let uploaded: Vec<(String, Result<UploadedChunk, StorageError>)> =
        futures::stream::iter(pieces)
            .map(|(path, offset, data)| {
                let port = port.clone();
                async move {
                    let stored = match tokio::time::timeout_at(
                        until.into(),
                        port.upload(&path, offset, data, until),
                    )
                    .await
                    {
                        Ok(stored) => stored,
                        Err(_) => Err(StorageError::Timeout),
                    };
                    (path, stored)
                }
            })
            .buffer_unordered(UPLOADS_AT_ONCE)
            .collect()
            .await;
    let mut chunks: HashMap<String, Vec<UploadedChunk>> = HashMap::new();
    for (path, stored) in uploaded {
        match stored {
            Ok(chunk) => chunks.entry(path).or_default().push(chunk),
            // Kept for the next drain; the chunks stored so far are orphans
            // the orphan-chunk sweep collects.
            Err(error) => {
                metrics::counter!("aegis_write_back_drain_failures_total").increment(1);
                return Err(StorageError::IoError(format!(
                    "write-back of {path}: a chunk was not stored: {error}"
                )));
            }
        }
    }

    // Directories by depth, then files.
    let mut dirs: Vec<&String> = queue.dirs.iter().collect();
    dirs.sort_by_key(|path| (depth(path), path.as_str()));
    let mut batch: Vec<Mutation> = dirs
        .into_iter()
        .map(|path| Mutation::Directory {
            path: path.clone(),
            mtime: unix_now(),
        })
        .collect();
    for (path, file) in &queue.files {
        let content = if file.data.len() > INLINE_LIMIT {
            let mut stored = chunks.remove(path).unwrap_or_default();
            stored.sort_by_key(|c| c.offset);
            Content::Chunks {
                size: file.data.len() as u64,
                chunks: stored,
            }
        } else {
            Content::Inline(file.data.clone())
        };
        batch.push(Mutation::File {
            path: path.clone(),
            mode: file.mode,
            mtime: file.mtime,
            content,
        });
    }

    let sent = batch.len();
    let answers =
        match tokio::time::timeout_at(until.into(), shared.port.apply(epoch, batch.clone(), until))
            .await
        {
            Ok(Ok(answers)) if answers.len() == sent => answers,
            Ok(Ok(answers)) => {
                metrics::counter!("aegis_write_back_drain_failures_total").increment(1);
                return Err(StorageError::IoError(format!(
                    "write-back: {} answers to {sent} changes",
                    answers.len()
                )));
            }
            // Kept: a resend writes the same entries again.
            Ok(Err(error)) => {
                metrics::counter!("aegis_write_back_drain_failures_total").increment(1);
                return Err(error);
            }
            Err(_) => {
                metrics::counter!("aegis_write_back_drain_failures_total").increment(1);
                return Err(StorageError::Timeout);
            }
        };

    let mut failed = Vec::new();
    let mut fenced = false;
    for (mutation, answer) in batch.iter().zip(answers) {
        match answer {
            Applied::Done => {}
            Applied::Fenced => fenced = true,
            Applied::Failed(reason) => failed.push(format!("{}: {reason}", mutation.path())),
        }
    }
    if fenced {
        return Err(drop_queue(
            shared,
            volume,
            queue,
            "an entry holds a newer epoch: another host holds the volume",
        ));
    }
    let bytes = queue.bytes;
    queue.dirs.clear();
    queue.files.clear();
    queue.bytes = 0;
    queue.first_at = None;
    let told = shared.take_told(volume);
    shared.host_bytes.fetch_sub(bytes, Ordering::Relaxed);
    shared.lease.set_drained(volume, true);
    metrics::counter!("aegis_write_back_drains_total").increment(1);
    metrics::counter!("aegis_write_back_changes_total").increment(sent as u64);
    metrics::histogram!("aegis_write_back_drain_seconds").record(started.elapsed().as_secs_f64());
    if failed.is_empty() {
        Ok(())
    } else {
        metrics::counter!("aegis_write_back_failed_total").increment(failed.len() as u64);
        tracing::error!(%volume, failed = failed.len(), first = %failed[0], "write-back changes refused by the filer");
        queue.lose(failed.len(), told);
        Err(StorageError::IoError(format!(
            "write-back: {} of {sent} changes refused: {}",
            failed.len(),
            failed[0]
        )))
    }
}

/// Drop everything `queue` holds: it can no longer go to storage under its
/// epoch. Counted, and answered as EIO.
fn drop_queue(
    shared: &Shared,
    volume: VolumeId,
    queue: &mut VolumeQueue,
    why: &str,
) -> StorageError {
    let dropped = queue.len();
    shared.host_bytes.fetch_sub(queue.bytes, Ordering::Relaxed);
    let lost = queue.lost.take();
    *queue = VolumeQueue {
        lost,
        ..VolumeQueue::default()
    };
    queue.lose(dropped, shared.take_told(volume));
    shared.lease.set_drained(volume, true);
    metrics::counter!("aegis_write_back_dropped_total").increment(dropped as u64);
    tracing::error!(%volume, dropped, why, "write-back queue dropped");
    StorageError::IoError(format!(
        "write-back: {dropped} queued changes dropped: {why}"
    ))
}

struct GateGuard(tokio::sync::OwnedMutexGuard<VolumeQueue>);

/// One volume's queue, held for one FSAL operation. Every `try_` method
/// answers whether the queue took the change; when it did not, the caller
/// calls [`Gate::barrier`], makes the change in storage, and tells the
/// gate what it did.
pub struct Gate<'a> {
    write_back: &'a WriteBack,
    volume: VolumeId,
    epoch: Option<LeaseEpoch>,
    queue: GateGuard,
}

impl Gate<'_> {
    /// Whether this volume's changes may be queued now.
    pub fn writes_back(&self) -> bool {
        self.epoch.is_some()
    }

    fn q(&mut self) -> &mut VolumeQueue {
        &mut self.queue.0
    }

    fn queued(&mut self, bytes_before: u64) {
        let volume = self.volume;
        let shared = self.write_back.shared.clone();
        // Nobody was told of this change yet.
        shared.take_told(volume);
        let q = self.q();
        let bytes_after = q.bytes;
        if q.first_at.is_none() && !q.is_empty() {
            q.first_at = Some(Instant::now());
            shared.lease.set_drained(volume, false);
        }
        if bytes_after >= bytes_before {
            shared
                .host_bytes
                .fetch_add(bytes_after - bytes_before, Ordering::Relaxed);
        } else {
            shared
                .host_bytes
                .fetch_sub(bytes_before - bytes_after, Ordering::Relaxed);
        }
        if q.len() >= MAX_MUTATIONS || bytes_after >= MAX_VOLUME_BYTES {
            self.write_back.wake.notify_one();
        }
    }

    /// Drain the queue: the next change goes straight to storage, after
    /// everything queued.
    pub async fn barrier(&mut self) -> Result<(), StorageError> {
        let shared = self.write_back.shared.clone();
        let volume = self.volume;
        drain(&shared, volume, self.q()).await
    }

    /// Create an empty file at `path`.
    pub fn try_create_file(&mut self, path: &str, mode: u32) -> bool {
        if !self.writes_back() {
            return false;
        }
        let before = self.q().bytes;
        let q = self.q();
        if let Some(file) = q.files.get_mut(path) {
            q.bytes -= file.data.len() as u64;
            file.data.clear();
            file.mtime = unix_now();
        } else if q.known_absent(path) {
            q.files.insert(
                path.to_string(),
                PendingFile {
                    data: Vec::new(),
                    mode,
                    mtime: unix_now(),
                },
            );
            q.note(path, Some(FileType::File));
        } else {
            return false;
        }
        self.queued(before);
        true
    }

    /// Write `data` at `offset` of the file at `path`. Answers the file's
    /// size before, when the queue took it. A write that would take the
    /// queue past [`HARD_VOLUME_BYTES`] is refused, so the caller drains.
    pub fn try_write(&mut self, path: &str, offset: u64, data: &[u8]) -> Option<u64> {
        if !self.writes_back() {
            return None;
        }
        let before_bytes = self.q().bytes;
        let q = self.q();
        let file = q.files.get_mut(path)?;
        let size_before = file.data.len() as u64;
        let end = offset.checked_add(data.len() as u64)?;
        let grow = end.saturating_sub(size_before);
        if before_bytes + grow > HARD_VOLUME_BYTES {
            return None;
        }
        if end > size_before {
            file.data.resize(end as usize, 0);
        }
        file.data[offset as usize..end as usize].copy_from_slice(data);
        file.mtime = unix_now();
        q.bytes += grow;
        self.queued(before_bytes);
        Some(size_before)
    }

    /// Set the file at `path` to `size` bytes. Answers its size before.
    pub fn try_truncate(&mut self, path: &str, size: u64) -> Option<u64> {
        if !self.writes_back() {
            return None;
        }
        let before_bytes = self.q().bytes;
        let q = self.q();
        let file = q.files.get(path)?;
        let size_before = file.data.len() as u64;
        if before_bytes + size.saturating_sub(size_before) > HARD_VOLUME_BYTES {
            return None;
        }
        let file = q.files.get_mut(path)?;
        file.data.resize(size as usize, 0);
        file.mtime = unix_now();
        q.bytes = q.bytes - size_before + size;
        self.queued(before_bytes);
        Some(size_before)
    }

    /// Keep `mode` as the mode of the file at `path`, if the queue holds
    /// it: the file reaches storage with it.
    pub fn try_set_mode(&mut self, path: &str, mode: u32) -> bool {
        if !self.writes_back() {
            return false;
        }
        match self.q().files.get_mut(path) {
            Some(file) => {
                file.mode = mode;
                true
            }
            None => false,
        }
    }

    /// Create the directory at `path`.
    pub fn try_create_directory(&mut self, path: &str) -> bool {
        if !self.writes_back() {
            return false;
        }
        let before = self.q().bytes;
        let q = self.q();
        if !q.known_absent(path) {
            return false;
        }
        q.dirs.insert(path.to_string());
        q.note(path, Some(FileType::Directory));
        q.known.insert(path.to_string(), HashMap::new());
        self.queued(before);
        true
    }

    /// Remove the file at `path`, if the queue holds it. Answers its size.
    pub fn try_delete_file(&mut self, path: &str) -> Option<u64> {
        if !self.writes_back() {
            return None;
        }
        let before = self.q().bytes;
        let q = self.q();
        let file = q.files.remove(path)?;
        q.bytes -= file.data.len() as u64;
        q.note(path, None);
        if q.is_empty() {
            q.first_at = None;
        }
        self.queued(before);
        if self.q().is_empty() {
            self.write_back.shared.lease.set_drained(self.volume, true);
        }
        Some(file.data.len() as u64)
    }

    /// Remove the directory at `path`, if the queue holds it and nothing
    /// in it.
    pub fn try_delete_directory(&mut self, path: &str) -> bool {
        if !self.writes_back() {
            return false;
        }
        let q = self.q();
        let empty = q.known.get(path).is_some_and(|names| names.is_empty());
        if !q.dirs.contains(path) || !empty {
            return false;
        }
        q.dirs.remove(path);
        q.known.remove(path);
        q.note(path, None);
        if q.is_empty() {
            q.first_at = None;
            self.write_back.shared.lease.set_drained(self.volume, true);
        }
        true
    }

    /// The attributes of `path` as the queue knows them: `Some(Ok)` for a
    /// file or directory it holds, `Some(Err(FileNotFound))` for a name
    /// known absent, `None` when storage must answer.
    pub fn stat(&mut self, path: &str) -> Option<Result<FileAttributes, StorageError>> {
        if !self.writes_back() {
            return None;
        }
        let q = self.q();
        if let Some(file) = q.files.get(path) {
            return Some(Ok(attributes(
                FileType::File,
                file.data.len() as u64,
                file.mode,
                file.mtime,
            )));
        }
        if q.dirs.contains(path) {
            return Some(Ok(attributes(FileType::Directory, 0, 0o755, unix_now())));
        }
        if q.known_absent(path) {
            return Some(Err(StorageError::FileNotFound(path.to_string())));
        }
        None
    }

    /// Whether the names of the directory at `path` are known whole.
    pub fn knows(&mut self, path: &str) -> bool {
        self.writes_back() && self.q().known.contains_key(path)
    }

    /// Whether storage is to be asked for the names of the directory at
    /// `path`: they are not known, and no listing of it failed within
    /// [`UNLISTED_FOR`].
    pub fn wants_listing(&mut self, path: &str) -> bool {
        if !self.writes_back() || self.knows(path) {
            return false;
        }
        let failed_at = self.q().unlisted.get(path);
        failed_at.is_none_or(|at| at.elapsed() >= UNLISTED_FOR)
    }

    /// Storage could not list the directory at `path`: what is made in it
    /// goes straight to storage.
    pub fn not_listed(&mut self, path: &str) {
        let unlisted = &mut self.q().unlisted;
        unlisted.retain(|_, at| at.elapsed() < UNLISTED_FOR);
        unlisted.insert(path.to_string(), Instant::now());
    }

    /// The bytes at `[offset, offset + length)` of a file the queue holds.
    pub fn read(&mut self, path: &str, offset: u64, length: usize) -> Option<Vec<u8>> {
        if !self.writes_back() {
            return None;
        }
        let file = self.q().files.get(path)?;
        let start = (offset as usize).min(file.data.len());
        let end = start.saturating_add(length).min(file.data.len());
        Some(file.data[start..end].to_vec())
    }

    /// The entries of a directory the queue knows whole.
    pub fn readdir(&mut self, path: &str) -> Option<Vec<DirEntry>> {
        if !self.writes_back() {
            return None;
        }
        let names = self.q().known.get(path)?;
        let mut entries: Vec<DirEntry> = names
            .iter()
            .map(|(name, kind)| DirEntry {
                name: name.clone(),
                file_type: *kind,
            })
            .collect();
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Some(entries)
    }

    /// Storage listed the directory at `path` whole, with nothing queued
    /// under it.
    pub fn listed(&mut self, path: &str, entries: &[DirEntry]) {
        if !self.writes_back() {
            return;
        }
        let names = entries
            .iter()
            .map(|e| (e.name.clone(), e.file_type))
            .collect();
        self.q().known.insert(path.to_string(), names);
    }

    /// Storage created a file or directory at `path`.
    pub fn created(&mut self, path: &str, kind: FileType) {
        self.q().note(path, Some(kind));
    }

    /// Storage removed `path`.
    pub fn removed(&mut self, path: &str) {
        let q = self.q();
        q.note(path, None);
        forget_under(q, path);
    }

    /// Storage renamed `from` to `to`.
    pub fn renamed(&mut self, from: &str, to: &str) {
        let q = self.q();
        let kind = split(from).and_then(|(parent, name)| {
            q.known
                .get(parent)
                .and_then(|names| names.get(name).copied())
        });
        q.note(from, None);
        forget_under(q, from);
        forget_under(q, to);
        match kind {
            Some(kind) => q.note(to, Some(kind)),
            // Its kind is not known: neither is the destination's parent.
            None => {
                if let Some((parent, _)) = split(to) {
                    q.known.remove(parent);
                }
            }
        }
    }
}

/// Forget what is known of `path` and everything under it.
fn forget_under(q: &mut VolumeQueue, path: &str) {
    let prefix = format!("{}/", path.trim_end_matches('/'));
    q.known
        .retain(|dir, _| dir != path && !dir.starts_with(&prefix));
}

fn attributes(file_type: FileType, size: u64, mode: u32, mtime: i64) -> FileAttributes {
    FileAttributes {
        file_type,
        size,
        mtime,
        atime: mtime,
        ctime: mtime,
        mode,
        uid: 0,
        gid: 0,
        nlink: if file_type == FileType::Directory {
            2
        } else {
            1
        },
    }
}

#[cfg(test)]
#[path = "write_back_tests.rs"]
pub(crate) mod tests;

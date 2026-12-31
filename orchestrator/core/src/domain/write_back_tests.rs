// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The write-back queue against a fake lease and a fake filer.

use super::*;
use parking_lot::Mutex;

const ROOT: &str = "/aegis/volumes/t/v";

fn at(path: &str) -> String {
    format!("{ROOT}/{path}")
}

struct FakeLease {
    mode: Mutex<WriteMode>,
    fence: Mutex<Option<Fence>>,
    drained: Mutex<Option<bool>>,
}

impl FakeLease {
    fn holding(epoch: i64) -> Arc<Self> {
        Arc::new(Self {
            mode: Mutex::new(WriteMode::WriteBack(LeaseEpoch(epoch))),
            fence: Mutex::new(None),
            drained: Mutex::new(None),
        })
    }
}

#[async_trait]
impl WriteBackLease for FakeLease {
    fn mode(&self, _volume: VolumeId) -> WriteMode {
        *self.mode.lock()
    }
    async fn fence(&self, _volume: VolumeId, _epoch: LeaseEpoch) -> Fence {
        self.fence.lock().unwrap_or(Fence::Held {
            until: Instant::now() + Duration::from_secs(20),
        })
    }
    fn set_drained(&self, _volume: VolumeId, drained: bool) {
        *self.drained.lock() = Some(drained);
    }
    async fn clear_to_read(&self, _volume: VolumeId) -> anyhow::Result<()> {
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct FakeFiler {
    uploads: Mutex<Vec<(String, u64, usize)>>,
    pub(crate) batches: Mutex<Vec<(LeaseEpoch, Vec<Mutation>)>>,
    /// The answer to every mutation of the next batch, else Done.
    pub(crate) answer: Mutex<Option<Applied>>,
    /// The next apply fails whole.
    pub(crate) fail_next: Mutex<bool>,
    /// Every apply fails whole while this is set.
    pub(crate) away: Mutex<bool>,
}

#[async_trait]
impl FilerBatchPort for FakeFiler {
    async fn upload(
        &self,
        path: &str,
        offset: u64,
        data: Vec<u8>,
        _deadline: Instant,
    ) -> Result<UploadedChunk, StorageError> {
        self.uploads
            .lock()
            .push((path.to_string(), offset, data.len()));
        Ok(UploadedChunk {
            offset,
            size: data.len() as u64,
            stored: format!("{path}@{offset}").into_bytes(),
        })
    }
    async fn apply(
        &self,
        epoch: LeaseEpoch,
        batch: Vec<Mutation>,
        _deadline: Instant,
    ) -> Result<Vec<Applied>, StorageError> {
        if std::mem::take(&mut *self.fail_next.lock()) || *self.away.lock() {
            return Err(StorageError::Unavailable("filer away".into()));
        }
        let answer = self.answer.lock().clone().unwrap_or(Applied::Done);
        let answers = vec![answer; batch.len()];
        self.batches.lock().push((epoch, batch));
        Ok(answers)
    }
}

fn setup(epoch: i64) -> (Arc<FakeLease>, Arc<FakeFiler>, WriteBack, VolumeId) {
    let lease = FakeLease::holding(epoch);
    let filer = Arc::new(FakeFiler::default());
    let write_back = WriteBack::new(lease.clone(), filer.clone());
    (lease, filer, write_back, VolumeId::new())
}

/// The volume's root, listed empty: its names are known.
async fn listed_root(write_back: &WriteBack, volume: VolumeId) {
    let mut gate = write_back.gate(volume).await.unwrap();
    gate.listed(ROOT, &[]);
}

fn only_batch(filer: &FakeFiler) -> Vec<Mutation> {
    let batches = filer.batches.lock();
    assert_eq!(batches.len(), 1, "one batch");
    batches[0].1.clone()
}

#[tokio::test]
async fn a_new_file_is_one_entry_with_its_content_and_nothing_reaches_storage_before() {
    let (lease, filer, wb, volume) = setup(3);
    listed_root(&wb, volume).await;
    {
        let mut gate = wb.gate(volume).await.unwrap();
        assert!(gate.try_create_file(&at("a.txt"), 0o644));
        assert_eq!(gate.try_write(&at("a.txt"), 0, b"hello"), Some(0));
        assert_eq!(gate.try_write(&at("a.txt"), 5, b" world"), Some(5));
    }
    assert!(filer.batches.lock().is_empty(), "queued, not sent");
    assert_eq!(*lease.drained.lock(), Some(false));

    wb.sync(volume).await.unwrap();
    let batch = only_batch(&filer);
    assert_eq!(filer.batches.lock()[0].0, LeaseEpoch(3), "under the epoch");
    assert!(matches!(
        &batch[..],
        [Mutation::File { path, mode: 0o644, content: Content::Inline(data), .. }]
            if path == &at("a.txt") && data == b"hello world"
    ));
    assert!(filer.uploads.lock().is_empty(), "small: no chunk");
    assert_eq!(*lease.drained.lock(), Some(true));
    assert_eq!(wb.host_bytes(), 0);
}

#[tokio::test]
async fn a_large_file_goes_as_chunks_uploaded_before_its_entry() {
    let (_lease, filer, wb, volume) = setup(1);
    listed_root(&wb, volume).await;
    let size = CHUNK_SIZE * 2 + 10;
    {
        let mut gate = wb.gate(volume).await.unwrap();
        assert!(gate.try_create_file(&at("big"), 0o644));
        assert!(gate.try_write(&at("big"), 0, &vec![7u8; size]).is_some());
    }
    wb.sync(volume).await.unwrap();
    let mut uploads = filer.uploads.lock().clone();
    uploads.sort();
    assert_eq!(
        uploads,
        vec![
            (at("big"), 0, CHUNK_SIZE),
            (at("big"), CHUNK_SIZE as u64, CHUNK_SIZE),
            (at("big"), 2 * CHUNK_SIZE as u64, 10),
        ]
    );
    let batch = only_batch(&filer);
    let [Mutation::File {
        content: Content::Chunks { size: s, chunks },
        ..
    }] = &batch[..]
    else {
        panic!("one file of chunks: {batch:?}");
    };
    assert_eq!(*s, size as u64);
    let offsets: Vec<u64> = chunks.iter().map(|c| c.offset).collect();
    assert_eq!(offsets, vec![0, CHUNK_SIZE as u64, 2 * CHUNK_SIZE as u64]);
}

#[tokio::test]
async fn directories_go_by_depth_before_the_files_in_them() {
    let (_lease, filer, wb, volume) = setup(1);
    listed_root(&wb, volume).await;
    {
        let mut gate = wb.gate(volume).await.unwrap();
        assert!(gate.try_create_directory(&at("a")));
        assert!(gate.try_create_directory(&at("a/b")));
        assert!(gate.try_create_file(&at("a/b/f"), 0o600));
        assert!(gate.try_create_directory(&at("z")));
        assert!(!gate.try_create_directory(&at("a")), "already there");
    }
    wb.sync(volume).await.unwrap();
    let paths: Vec<String> = only_batch(&filer)
        .iter()
        .map(|m| m.path().to_string())
        .collect();
    assert_eq!(paths, vec![at("a"), at("z"), at("a/b"), at("a/b/f")]);
}

#[tokio::test]
async fn the_queue_answers_for_what_it_holds_and_what_it_knows_absent() {
    let (_lease, _filer, wb, volume) = setup(1);
    listed_root(&wb, volume).await;
    let mut gate = wb.gate(volume).await.unwrap();
    gate.try_create_directory(&at("d"));
    gate.try_create_file(&at("d/f"), 0o644);
    gate.try_write(&at("d/f"), 0, b"abcdef");

    let file = gate.stat(&at("d/f")).unwrap().unwrap();
    assert_eq!((file.file_type, file.size), (FileType::File, 6));
    assert_eq!(
        gate.stat(&at("d")).unwrap().unwrap().file_type,
        FileType::Directory
    );
    assert!(matches!(
        gate.stat(&at("d/nope")),
        Some(Err(StorageError::FileNotFound(_)))
    ));
    assert!(matches!(
        gate.stat(&at("nope")),
        Some(Err(StorageError::FileNotFound(_)))
    ));
    assert!(gate.stat("/elsewhere/x").is_none(), "storage answers");
    assert_eq!(gate.read(&at("d/f"), 2, 3).unwrap(), b"cde");
    assert_eq!(gate.read(&at("d/f"), 4, 100).unwrap(), b"ef");
    let names: Vec<String> = gate
        .readdir(&at("d"))
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names, vec!["f"]);
    assert!(gate.readdir("/elsewhere").is_none());
}

#[tokio::test]
async fn a_name_in_a_directory_not_known_is_not_queued() {
    let (_lease, _filer, wb, volume) = setup(1);
    let mut gate = wb.gate(volume).await.unwrap();
    assert!(!gate.try_create_file(&at("x"), 0o644), "parent not known");
    assert!(!gate.try_create_directory(&at("x")));
    assert_eq!(gate.try_write(&at("x"), 0, b"y"), None);
    assert!(gate.stat(&at("x")).is_none());
}

#[tokio::test]
async fn a_barrier_sends_the_queue_and_the_change_through_is_known_after() {
    let (_lease, filer, wb, volume) = setup(1);
    listed_root(&wb, volume).await;
    let mut gate = wb.gate(volume).await.unwrap();
    gate.try_create_file(&at("a"), 0o644);
    gate.barrier().await.unwrap();
    assert_eq!(filer.batches.lock().len(), 1);
    // The file is in storage now: a further write to it goes through.
    assert_eq!(gate.try_write(&at("a"), 0, b"x"), None);
    assert!(gate.stat(&at("a")).is_none(), "storage answers");
    // A rename through storage moves what is known.
    gate.renamed(&at("a"), &at("b"));
    assert!(matches!(
        gate.stat(&at("a")),
        Some(Err(StorageError::FileNotFound(_)))
    ));
    assert!(gate.stat(&at("b")).is_none());
    gate.removed(&at("b"));
    assert!(gate.try_create_file(&at("b"), 0o644), "absent again");
}

#[tokio::test]
async fn created_then_removed_sends_nothing() {
    let (lease, filer, wb, volume) = setup(1);
    listed_root(&wb, volume).await;
    {
        let mut gate = wb.gate(volume).await.unwrap();
        gate.try_create_directory(&at("d"));
        gate.try_create_file(&at("d/f"), 0o644);
        gate.try_write(&at("d/f"), 0, b"data");
        assert!(!gate.try_delete_directory(&at("d")), "not empty");
        assert_eq!(gate.try_delete_file(&at("d/f")), Some(4));
        assert!(gate.try_delete_directory(&at("d")));
        assert!(matches!(
            gate.stat(&at("d")),
            Some(Err(StorageError::FileNotFound(_)))
        ));
    }
    assert_eq!(*lease.drained.lock(), Some(true));
    wb.sync(volume).await.unwrap();
    assert!(filer.batches.lock().is_empty());
    assert_eq!(wb.host_bytes(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_queue_two_seconds_old_drains_by_itself() {
    let (_lease, filer, wb, volume) = setup(1);
    listed_root(&wb, volume).await;
    wb.gate(volume)
        .await
        .unwrap()
        .try_create_file(&at("a"), 0o644);
    wb.tick().await;
    assert!(filer.batches.lock().is_empty(), "not yet due");
    tokio::time::advance(MAX_AGE).await;
    // Instant is not paused with tokio's clock: wait for real age.
    std::thread::sleep(MAX_AGE);
    wb.tick().await;
    assert_eq!(filer.batches.lock().len(), 1);
}

#[tokio::test]
async fn a_queue_of_many_changes_drains_by_itself() {
    let (_lease, filer, wb, volume) = setup(1);
    listed_root(&wb, volume).await;
    {
        let mut gate = wb.gate(volume).await.unwrap();
        for n in 0..MAX_MUTATIONS {
            assert!(gate.try_create_file(&at(&format!("f{n}")), 0o644));
        }
    }
    wb.tick().await;
    assert_eq!(only_batch(&filer).len(), MAX_MUTATIONS);
}

#[tokio::test]
async fn a_write_past_the_hard_cap_is_refused_so_the_caller_drains() {
    let (_lease, _filer, wb, volume) = setup(1);
    listed_root(&wb, volume).await;
    let mut gate = wb.gate(volume).await.unwrap();
    gate.try_create_file(&at("a"), 0o644);
    let most = vec![0u8; HARD_VOLUME_BYTES as usize - 1];
    assert!(gate.try_write(&at("a"), 0, &most).is_some());
    assert!(gate
        .try_write(&at("a"), HARD_VOLUME_BYTES - 1, b"xy")
        .is_none());
    gate.barrier().await.unwrap();
}

/// Ruling (a): a lease lost before the flush drops the queue with EIO.
#[tokio::test]
async fn a_lease_lost_before_a_flush_drops_the_queue_with_eio() {
    let (lease, filer, wb, volume) = setup(1);
    listed_root(&wb, volume).await;
    {
        let mut gate = wb.gate(volume).await.unwrap();
        gate.try_create_file(&at("a"), 0o644);
        gate.try_write(&at("a"), 0, b"lost");
    }
    *lease.fence.lock() = Some(Fence::Lost);
    let err = wb.sync(volume).await.unwrap_err();
    assert!(
        matches!(err, StorageError::IoError(ref m) if m.contains("1 queued changes dropped")),
        "{err}"
    );
    assert!(filer.batches.lock().is_empty(), "nothing written late");
    assert_eq!(wb.host_bytes(), 0);
    assert_eq!(*lease.drained.lock(), Some(true));
    // And what it knew is gone with it.
    *lease.fence.lock() = None;
    let mut gate = wb.gate(volume).await.unwrap();
    assert!(gate.stat(&at("a")).is_none());
}

/// A lease lost mid-flush: the filer refuses the entries by their epoch.
#[tokio::test]
async fn a_lease_lost_mid_flush_is_refused_by_the_epoch_and_dropped() {
    let (_lease, filer, wb, volume) = setup(1);
    listed_root(&wb, volume).await;
    wb.gate(volume)
        .await
        .unwrap()
        .try_create_file(&at("a"), 0o644);
    *filer.answer.lock() = Some(Applied::Fenced);
    let err = wb.sync(volume).await.unwrap_err();
    assert!(matches!(err, StorageError::IoError(ref m) if m.contains("newer epoch")));
    *filer.answer.lock() = None;
    says_what_was_lost(&wb, volume).await;
    assert_eq!(filer.batches.lock().len(), 1, "not sent again");
}

#[tokio::test]
async fn a_batch_the_filer_did_not_answer_is_kept_and_sent_again() {
    let (_lease, filer, wb, volume) = setup(1);
    listed_root(&wb, volume).await;
    wb.gate(volume)
        .await
        .unwrap()
        .try_create_file(&at("a"), 0o644);
    *filer.fail_next.lock() = true;
    assert!(wb.sync(volume).await.is_err());
    wb.sync(volume).await.unwrap();
    assert_eq!(only_batch(&filer)[0].path(), at("a"));
}

#[tokio::test]
async fn a_refused_entry_is_counted_and_answered_as_eio_and_the_rest_land() {
    let (_lease, filer, wb, volume) = setup(1);
    listed_root(&wb, volume).await;
    wb.gate(volume)
        .await
        .unwrap()
        .try_create_file(&at("a"), 0o644);
    *filer.answer.lock() = Some(Applied::Failed("existing is a directory".into()));
    let err = wb.sync(volume).await.unwrap_err();
    assert!(matches!(err, StorageError::IoError(ref m) if m.contains("1 of 1 changes refused")));
    *filer.answer.lock() = None;
    says_what_was_lost(&wb, volume).await;
    assert_eq!(filer.batches.lock().len(), 1, "not sent again");
}

/// Changes lost in the background are told by the next fsync, and by each
/// after it.
#[tokio::test]
async fn an_fsync_tells_what_was_lost_before_it() {
    let (_lease, filer, wb, volume) = setup(1);
    listed_root(&wb, volume).await;
    wb.gate(volume)
        .await
        .unwrap()
        .try_create_file(&at("a"), 0o644);
    *filer.answer.lock() = Some(Applied::Failed("existing is a directory".into()));
    wb.wanted(volume);
    wb.tick().await;
    assert_eq!(filer.batches.lock().len(), 1, "sent by the background");
    *filer.answer.lock() = None;
    for _ in 0..2 {
        says_what_was_lost(&wb, volume).await;
    }
}

/// An fsync of `volume` answers that one change did not reach storage, and
/// names the volume.
async fn says_what_was_lost(wb: &WriteBack, volume: VolumeId) {
    let said = wb.sync(volume).await.unwrap_err().to_string();
    assert!(said.contains(&volume.to_string()), "{said}");
    assert!(said.contains("1 changes did not reach storage"), "{said}");
}

/// Another host asked for a drain: the lease turns to write-through, and
/// the next operation drains the queue before it goes on.
#[tokio::test]
async fn a_drain_asked_for_empties_the_queue_before_the_next_change() {
    let (lease, filer, wb, volume) = setup(1);
    listed_root(&wb, volume).await;
    wb.gate(volume)
        .await
        .unwrap()
        .try_create_file(&at("a"), 0o644);
    *lease.mode.lock() = WriteMode::WriteThrough;
    let mut gate = wb.gate(volume).await.unwrap();
    assert_eq!(filer.batches.lock().len(), 1, "drained first");
    assert!(!gate.writes_back());
    assert!(
        !gate.try_create_file(&at("b"), 0o644),
        "through from now on"
    );
    assert!(gate.stat(&at("b")).is_none());
}

#[tokio::test]
async fn a_drain_asked_for_is_answered_by_the_background_at_once() {
    let (lease, filer, wb, volume) = setup(1);
    listed_root(&wb, volume).await;
    wb.gate(volume)
        .await
        .unwrap()
        .try_create_file(&at("a"), 0o644);
    *lease.mode.lock() = WriteMode::WriteThrough;
    wb.wanted(volume);
    wb.tick().await;
    assert_eq!(filer.batches.lock().len(), 1);
    assert_eq!(*lease.drained.lock(), Some(true));
}

#[tokio::test]
async fn shutdown_drains_every_queue() {
    let (_lease, filer, wb, volume) = setup(1);
    let other = VolumeId::new();
    for v in [volume, other] {
        listed_root(&wb, v).await;
        wb.gate(v).await.unwrap().try_create_file(&at("a"), 0o644);
    }
    wb.sync_all().await.unwrap();
    assert_eq!(filer.batches.lock().len(), 2);
}

/// Once the stop has begun a change goes to storage before it is answered.
#[tokio::test]
async fn a_change_after_the_stop_began_is_not_queued() {
    let (_lease, _filer, wb, volume) = setup(1);
    listed_root(&wb, volume).await;
    wb.sync_all().await.unwrap();
    let mut gate = wb.gate(volume).await.unwrap();
    assert!(!gate.writes_back());
    assert!(!gate.try_create_file(&at("a"), 0o644));
}

/// What the stop could not send is sent before the next change is made, and
/// that change is refused while it cannot be.
#[tokio::test]
async fn a_change_after_the_stop_began_waits_for_what_is_still_queued() {
    let (_lease, filer, wb, volume) = setup(1);
    listed_root(&wb, volume).await;
    wb.gate(volume)
        .await
        .unwrap()
        .try_create_file(&at("a"), 0o644);
    *filer.away.lock() = true;
    assert!(wb.sync_all().await.is_err());
    assert!(wb.gate(volume).await.is_err());
    *filer.away.lock() = false;
    assert!(!wb.gate(volume).await.unwrap().writes_back());
    assert_eq!(only_batch(&filer)[0].path(), at("a"));
}

/// A step's end is told which volume and how many changes, not where in
/// storage they belong nor what storage answered.
#[tokio::test(start_paused = true)]
async fn a_steps_end_is_told_the_volume_and_the_number_alone() {
    for refused in [true, false] {
        let (_lease, filer, wb, volume) = setup(1);
        listed_root(&wb, volume).await;
        wb.gate(volume)
            .await
            .unwrap()
            .try_create_file(&at("a"), 0o644);
        if refused {
            *filer.answer.lock() = Some(Applied::Failed("existing is a directory".into()));
        } else {
            *filer.away.lock() = true;
        }
        let ended = wb.stored(volume, Duration::from_secs(60)).await;
        let said = ended.unwrap_err().to_string();
        let told = format!("volume {volume}: 1 changes did not reach storage");
        assert!(said.contains(&told), "{said}");
        for inner in [ROOT, "existing is a directory", "filer away"] {
            assert!(!said.contains(inner), "{said}");
        }
    }
}

/// A lease whose fence never answers for one volume.
struct StuckLease(VolumeId);

#[async_trait]
impl WriteBackLease for StuckLease {
    fn mode(&self, _volume: VolumeId) -> WriteMode {
        WriteMode::WriteBack(LeaseEpoch(1))
    }
    async fn fence(&self, volume: VolumeId, _epoch: LeaseEpoch) -> Fence {
        if volume == self.0 {
            std::future::pending::<()>().await;
        }
        Fence::Held {
            until: Instant::now() + Duration::from_secs(20),
        }
    }
    fn set_drained(&self, _volume: VolumeId, _drained: bool) {}
    async fn clear_to_read(&self, _volume: VolumeId) -> anyhow::Result<()> {
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn at_shutdown_a_volume_that_does_not_answer_holds_up_neither_the_stop_nor_the_others() {
    let stuck = VolumeId::new();
    let filer = Arc::new(FakeFiler::default());
    let wb = WriteBack::new(Arc::new(StuckLease(stuck)), filer.clone());
    let others = 8;
    for v in (0..others).map(|_| VolumeId::new()).chain([stuck]) {
        listed_root(&wb, v).await;
        wb.gate(v).await.unwrap().try_create_file(&at("a"), 0o644);
    }
    let limit = Duration::from_secs(4);
    let stored = tokio::time::timeout(limit * 2, wb.sync_all_within(limit))
        .await
        .expect("the stop waits for one volume");
    assert!(matches!(stored, Err(StorageError::Timeout)), "{stored:?}");
    assert_eq!(filer.batches.lock().len(), others);
}

#[tokio::test]
async fn a_new_epoch_forgets_what_the_old_one_knew() {
    let (lease, _filer, wb, volume) = setup(1);
    listed_root(&wb, volume).await;
    assert!(wb.gate(volume).await.unwrap().stat(&at("x")).is_some());
    *lease.mode.lock() = WriteMode::WriteBack(LeaseEpoch(2));
    assert!(wb.gate(volume).await.unwrap().stat(&at("x")).is_none());
}

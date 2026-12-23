// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # git through a FUSE mount of a SeaweedFS volume, end to end
//!
//! The clone step of a git repository binding runs `git clone` in a container
//! whose `/workspace` is a FUSE mount of the binding's volume, served by the
//! FSAL over the SeaweedFS filer. This harness runs real `git` through a real
//! mount of a volume on a real filer: the clone exactly as the step runs it
//! (`application/git_clone_executor.rs`, `clone_step`), then `git status`, a
//! commit and `git log` in the clone.
//!
//! It needs a SeaweedFS filer, `/dev/fuse` and `fusermount3`, so it runs only
//! when `AEGIS_SEAWEEDFS_E2E=1` and is skipped otherwise. The filer is
//! `AEGIS_SEAWEEDFS_E2E_FILER` (default `http://localhost:8888`); a filer
//! started as production starts it (`chrislusf/seaweedfs`, `master`, `volume`
//! and `filer` with their production arguments) serves it.
//!
//! The daemon mounts with `allow_other`, which `fusermount3` refuses to a
//! user unless `/etc/fuse.conf` sets `user_allow_other`. Where it does not,
//! the harness runs in a user and mount namespace of its own, where the
//! mount is made directly:
//!
//! ```text
//! AEGIS_SEAWEEDFS_E2E=1 CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER='unshare -Urm' \
//!     cargo test -p aegis-orchestrator-core --test seaweedfs_git_e2e -- --nocapture
//! ```
//!
//! # Architecture
//!
//! - **Layer:** Core System
//! - **Purpose:** End-to-end harness for git on the SeaweedFS storage adapter
//!   through the FUSE daemon

use aegis_orchestrator_core::application::nfs_gateway::{NfsVolumeRegistry, VolumeRegistration};
use aegis_orchestrator_core::domain::events::StorageEvent;
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::fsal::{AegisFSAL, EventPublisher, FsalAccessPolicy};
use aegis_orchestrator_core::domain::repository::VolumeRepository;
use aegis_orchestrator_core::domain::volume::{
    FilerEndpoint, StorageClass, TenantId, Volume, VolumeBackend, VolumeOwnership,
};
use aegis_orchestrator_core::infrastructure::fuse::daemon::{FuseFsalDaemon, FuseVolumeContext};
use aegis_orchestrator_core::infrastructure::repositories::InMemoryVolumeRepository;
use aegis_orchestrator_core::infrastructure::storage::seaweedfs::SeaweedFSAdapter;
use async_trait::async_trait;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

const ENABLE: &str = "AEGIS_SEAWEEDFS_E2E";
const FILER: &str = "AEGIS_SEAWEEDFS_E2E_FILER";

struct NoEvents;

#[async_trait]
impl EventPublisher for NoEvents {
    async fn publish_storage_event(&self, _: StorageEvent) {}
}

/// One git command's outcome, as the harness prints it.
struct Ran {
    line: String,
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Ran {
    fn ok(&self) -> bool {
        self.code == Some(0)
    }

    fn describe(&self) -> String {
        format!(
            "$ {}\nexit {:?}\nstdout: {}\nstderr: {}",
            self.line,
            self.code,
            self.stdout.trim_end(),
            self.stderr.trim_end()
        )
    }
}

/// `git` with no configuration of the machine's or the user's, as the step's
/// image has none, and a fixed author.
fn git(home: &Path, cwd: &Path, args: &[&str]) -> Ran {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "AEGIS e2e")
        .env("GIT_AUTHOR_EMAIL", "e2e@100monkeys.ai")
        .env("GIT_COMMITTER_NAME", "AEGIS e2e")
        .env("GIT_COMMITTER_EMAIL", "e2e@100monkeys.ai")
        .output()
        .expect("git runs");
    let ran = Ran {
        line: format!("git {}", args.join(" ")),
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    };
    println!("{}", ran.describe());
    ran
}

/// The step's `g`: git trusting the mounted tree and running none of its
/// hooks or file-system monitor (`step_prelude`).
fn g(home: &Path, cwd: &Path, args: &[&str]) -> Ran {
    let mut all = vec![
        "-c",
        "safe.directory=*",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
    ];
    all.extend_from_slice(args);
    git(home, cwd, &all)
}

/// A small bare repository on the local disk: a README, a nested source
/// tree, an executable script, and a directory of 150 files.
fn source_repository(scratch: &Path, home: &Path) -> PathBuf {
    let work = scratch.join("work");
    let bare = scratch.join("source.git");
    std::fs::create_dir_all(work.join("src/lib")).unwrap();
    std::fs::create_dir_all(work.join("data")).unwrap();
    std::fs::write(
        work.join("README.md"),
        "# e2e\n\nA repository for the harness.\n",
    )
    .unwrap();
    std::fs::write(
        work.join("src/lib/mod.rs"),
        "pub fn answer() -> u32 {\n    42\n}\n",
    )
    .unwrap();
    std::fs::write(work.join("src/main.rs"), "fn main() {}\n").unwrap();
    let script = work.join("run.sh");
    std::fs::write(&script, "#!/bin/sh\necho ok\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    for i in 0..150 {
        std::fs::write(work.join(format!("data/{i:03}.txt")), format!("{i}\n")).unwrap();
    }
    for args in [
        vec!["init", "--quiet", "--initial-branch=main"],
        vec!["add", "-A"],
        vec!["commit", "--quiet", "-m", "first"],
    ] {
        assert!(
            git(home, &work, &args).ok(),
            "the source repository is made"
        );
    }
    std::fs::write(work.join("CHANGES.md"), "- second\n").unwrap();
    for args in [vec!["add", "-A"], vec!["commit", "--quiet", "-m", "second"]] {
        assert!(
            git(home, &work, &args).ok(),
            "the source repository is made"
        );
    }
    assert!(
        git(
            home,
            scratch,
            &[
                "clone",
                "--quiet",
                "--bare",
                work.to_str().unwrap(),
                bare.to_str().unwrap()
            ]
        )
        .ok(),
        "the bare repository is made"
    );
    bare
}

/// git's clone, status, commit and log through a FUSE mount of a SeaweedFS
/// volume all succeed, and the clone's tree is clean.
#[test]
fn git_clones_commits_and_logs_through_a_fuse_mount_of_a_seaweedfs_volume() {
    if std::env::var(ENABLE).as_deref() != Ok("1") {
        println!(
            "skipped: set {ENABLE}=1 with a SeaweedFS filer at {FILER} (default http://localhost:8888), /dev/fuse and fusermount3"
        );
        return;
    }
    let filer_url = std::env::var(FILER).unwrap_or_else(|_| "http://localhost:8888".to_string());

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("runtime");

    // A person's persistent volume, as a git repository binding's is, with
    // the clone step's execution registered for it (`run_git_step`).
    let step = ExecutionId::new();
    let mut volume = Volume::new(
        "git-repo-binding".to_string(),
        TenantId::default(),
        StorageClass::persistent(),
        VolumeBackend::SeaweedFS {
            filer_endpoint: FilerEndpoint::new(&filer_url).unwrap(),
            remote_path: String::new(),
        },
        500 * 1024 * 1024,
        VolumeOwnership::persistent("e2e"),
    )
    .unwrap();
    let remote_path = format!("/aegis/volumes/u-e2e/{}", volume.id);
    volume.backend = VolumeBackend::SeaweedFS {
        filer_endpoint: FilerEndpoint::new(&filer_url).unwrap(),
        remote_path: remote_path.clone(),
    };
    volume.mark_available().unwrap();
    let volume_id = volume.id;

    let repository = Arc::new(InMemoryVolumeRepository::new());
    rt.block_on(repository.save(&volume)).unwrap();
    let registry = NfsVolumeRegistry::new();
    registry.register(VolumeRegistration {
        volume_id,
        execution_id: step,
        workflow_execution_id: None,
        run_repository: None,
        container_uid: 0,
        container_gid: 0,
        policy: FsalAccessPolicy::default(),
        mount_point: PathBuf::from("/workspace"),
        remote_path: remote_path.clone(),
    });
    let fsal = AegisFSAL::new(
        Arc::new(SeaweedFSAdapter::new(&filer_url)),
        repository as Arc<dyn VolumeRepository>,
        Arc::new(RwLock::new(HashMap::new())),
        Arc::new(NoEvents),
    )
    .with_volume_context_lookup(Arc::new(registry.clone()));

    let scratch = tempfile::tempdir_in("/tmp").expect("scratch");
    let home = scratch.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let bare = source_repository(scratch.path(), &home);
    let url = format!("file://{}", bare.display());

    // The step's mount of the volume, as the container step runner asks for
    // it: the step's execution, the container's root, every path readable
    // and writable.
    let mountpoint = scratch.path().join("workspace");
    let daemon = FuseFsalDaemon::new(Arc::new(fsal));
    let mount = {
        let _entered = rt.enter();
        daemon
            .mount(
                &mountpoint,
                FuseVolumeContext {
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
            )
            .expect("the FUSE daemon mounts the volume")
    };
    println!("mounted {remote_path} at {}", mountpoint.display());

    let tree = mountpoint.join("repo");
    let tree_arg = tree.to_str().unwrap().to_string();
    let mut runs = Vec::new();

    // The clone step's script (`clone_step`).
    runs.push(g(
        &home,
        &mountpoint,
        &[
            "clone",
            "--depth=1",
            "--filter=blob:limit=10M",
            "--branch",
            "main",
            "--",
            &url,
            &tree_arg,
        ],
    ));
    runs.push(g(
        &home,
        &mountpoint,
        &["-C", &tree_arg, "rev-parse", "HEAD"],
    ));

    // The tree as a run then works in it.
    runs.push(g(&home, &tree, &["status"]));
    let porcelain = g(
        &home,
        &tree,
        &["status", "--porcelain", "--untracked-files=all"],
    );
    let clean = porcelain.ok() && porcelain.stdout.trim().is_empty();
    runs.push(porcelain);
    let readme = std::fs::read_to_string(tree.join("README.md"));
    println!("README.md through the mount: {readme:?}");
    std::fs::write(tree.join("NOTES.md"), "written through the mount\n")
        .expect("NOTES.md is written through the mount");
    std::fs::write(
        tree.join("src/main.rs"),
        "fn main() {\n    println!(\"e2e\");\n}\n",
    )
    .expect("src/main.rs is written through the mount");
    runs.push(g(&home, &tree, &["add", "-A"]));
    runs.push(g(
        &home,
        &tree,
        &["commit", "-m", "e2e: a commit through the mount"],
    ));

    // A file removed from a directory that keeps others: git removes the
    // file, then tries `rmdir` of its directory, which must refuse.
    runs.push(g(&home, &tree, &["rm", "--quiet", "data/000.txt"]));
    runs.push(g(
        &home,
        &tree,
        &["commit", "--quiet", "-m", "e2e: remove one data file"],
    ));
    let kept = std::fs::read_to_string(tree.join("data/001.txt"));
    println!("data/001.txt through the mount after git rm data/000.txt: {kept:?}");
    // A directory removed whole: git removes its files and the directory.
    runs.push(g(&home, &tree, &["rm", "-r", "--quiet", "src/lib"]));
    runs.push(g(
        &home,
        &tree,
        &["commit", "--quiet", "-m", "e2e: remove src/lib"],
    ));
    let removed = std::fs::symlink_metadata(tree.join("src/lib"));
    println!("src/lib through the mount after git rm -r src/lib: {removed:?}");

    runs.push(g(&home, &tree, &["log", "--oneline"]));
    let after = g(
        &home,
        &tree,
        &["status", "--porcelain", "--untracked-files=all"],
    );
    let clean_after = after.ok() && after.stdout.trim().is_empty();
    runs.push(after);

    drop(mount);

    let failed: Vec<String> = runs.iter().filter(|r| !r.ok()).map(Ran::describe).collect();
    assert!(
        failed.is_empty(),
        "git failed through the mount:\n{}",
        failed.join("\n\n")
    );
    assert_eq!(
        readme.as_deref().ok(),
        Some("# e2e\n\nA repository for the harness.\n"),
        "README.md did not read back through the mount"
    );
    assert!(clean, "the clone's tree is not clean through the mount");
    assert_eq!(
        kept.as_deref().ok(),
        Some("1\n"),
        "git rm of one file took the rest of its directory with it"
    );
    assert!(
        removed.is_err(),
        "src/lib is still there after git rm -r src/lib: {removed:?}"
    );
    assert!(clean_after, "the tree is not clean after the commit");
}

/// A volume on the filer, mounted through the FUSE daemon as the clone
/// step's container mounts it: the step's execution registered for it, the
/// container's root, every path readable and writable.
struct Mounted {
    _mount: Box<dyn std::any::Any>,
    mountpoint: PathBuf,
}

fn mount_a_volume(rt: &tokio::runtime::Runtime, filer_url: &str, scratch: &Path) -> Mounted {
    let step = ExecutionId::new();
    let mut volume = Volume::new(
        "git-repo-binding".to_string(),
        TenantId::default(),
        StorageClass::persistent(),
        VolumeBackend::SeaweedFS {
            filer_endpoint: FilerEndpoint::new(filer_url).unwrap(),
            remote_path: String::new(),
        },
        500 * 1024 * 1024,
        VolumeOwnership::persistent("e2e"),
    )
    .unwrap();
    let remote_path = format!("/aegis/volumes/u-e2e/{}", volume.id);
    volume.backend = VolumeBackend::SeaweedFS {
        filer_endpoint: FilerEndpoint::new(filer_url).unwrap(),
        remote_path: remote_path.clone(),
    };
    volume.mark_available().unwrap();
    let volume_id = volume.id;

    let repository = Arc::new(InMemoryVolumeRepository::new());
    rt.block_on(repository.save(&volume)).unwrap();
    let registry = NfsVolumeRegistry::new();
    registry.register(VolumeRegistration {
        volume_id,
        execution_id: step,
        workflow_execution_id: None,
        run_repository: None,
        container_uid: 0,
        container_gid: 0,
        policy: FsalAccessPolicy::default(),
        mount_point: PathBuf::from("/workspace"),
        remote_path: remote_path.clone(),
    });
    let fsal = AegisFSAL::new(
        Arc::new(SeaweedFSAdapter::new(filer_url)),
        repository as Arc<dyn VolumeRepository>,
        Arc::new(RwLock::new(HashMap::new())),
        Arc::new(NoEvents),
    )
    .with_volume_context_lookup(Arc::new(registry.clone()));

    let mountpoint = scratch.join("workspace");
    let daemon = FuseFsalDaemon::new(Arc::new(fsal));
    let mount = {
        let _entered = rt.enter();
        daemon
            .mount(
                &mountpoint,
                FuseVolumeContext {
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
            )
            .expect("the FUSE daemon mounts the volume")
    };
    println!("mounted {remote_path} at {}", mountpoint.display());
    Mounted {
        _mount: Box::new((mount, daemon)),
        mountpoint,
    }
}

/// The filer the harness runs against, or `None` when it is not enabled.
fn enabled_filer() -> Option<String> {
    if std::env::var(ENABLE).as_deref() != Ok("1") {
        println!(
            "skipped: set {ENABLE}=1 with a SeaweedFS filer at {FILER} (default http://localhost:8888), /dev/fuse and fusermount3"
        );
        return None;
    }
    Some(std::env::var(FILER).unwrap_or_else(|_| "http://localhost:8888".to_string()))
}

fn harness_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("runtime")
}

/// Regression (`forge-clone-index-pack-failed`): once the source has moved,
/// the work-branch step's `git fetch` in the clone receives a thin pack, and
/// `index-pack --fix-thin` rewrites the pack's header at offset 0. The
/// SeaweedFS adapter replaced the whole file with a write at offset 0, so
/// the fetch failed "Unexpected tail checksum ... index-pack failed". The
/// fetch through the mount exits 0.
#[test]
fn git_fetch_after_the_source_moved_succeeds_through_a_fuse_mount_of_a_seaweedfs_volume() {
    let Some(filer_url) = enabled_filer() else {
        return;
    };
    let rt = harness_runtime();
    let scratch = tempfile::tempdir_in("/tmp").expect("scratch");
    let home = scratch.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let bare = source_repository(scratch.path(), &home);
    let url = format!("file://{}", bare.display());
    let mounted = mount_a_volume(&rt, &filer_url, scratch.path());

    let tree = mounted.mountpoint.join("repo");
    let tree_arg = tree.to_str().unwrap().to_string();
    let mut runs = Vec::new();

    // The clone step's script (`clone_step`).
    runs.push(g(
        &home,
        &mounted.mountpoint,
        &[
            "clone",
            "--depth=1",
            "--filter=blob:limit=10M",
            "--branch",
            "main",
            "--",
            &url,
            &tree_arg,
        ],
    ));

    // The source moves on: a new commit pushed to it from elsewhere.
    let pusher = scratch.path().join("pusher");
    assert!(
        git(
            &home,
            scratch.path(),
            &["clone", "--quiet", &url, pusher.to_str().unwrap()]
        )
        .ok(),
        "the pusher's clone is made"
    );
    std::fs::write(
        pusher.join("src/main.rs"),
        "fn main() {\n    println!(\"moved\");\n}\n",
    )
    .unwrap();
    std::fs::write(pusher.join("MOVED.md"), "the source moved on\n").unwrap();
    for args in [
        vec!["add", "-A"],
        vec!["commit", "--quiet", "-m", "third"],
        vec!["push", "--quiet", "origin", "main"],
    ] {
        assert!(git(&home, &pusher, &args).ok(), "the source moves on");
    }

    // The work-branch step's fetch (`work_branch_step`).
    runs.push(g(
        &home,
        &tree,
        &[
            "fetch",
            "origin",
            "+refs/heads/main:refs/remotes/origin/main",
        ],
    ));
    runs.push(g(
        &home,
        &tree,
        &["rev-parse", "--verify", "refs/remotes/origin/main^{commit}"],
    ));
    runs.push(g(&home, &tree, &["fsck", "--connectivity-only"]));

    drop(mounted);

    let failed: Vec<String> = runs.iter().filter(|r| !r.ok()).map(Ran::describe).collect();
    assert!(
        failed.is_empty(),
        "git failed through the mount:\n{}",
        failed.join("\n\n")
    );
}

/// An `O_TRUNC` open of an existing file through the mount (`fopen "w"`, as
/// git writes `FETCH_HEAD`) followed by a shorter write leaves exactly the
/// shorter content, with no tail of the old.
#[test]
fn a_shorter_rewrite_of_a_file_through_a_fuse_mount_of_a_seaweedfs_volume_leaves_no_tail() {
    let Some(filer_url) = enabled_filer() else {
        return;
    };
    let rt = harness_runtime();
    let scratch = tempfile::tempdir_in("/tmp").expect("scratch");
    let mounted = mount_a_volume(&rt, &filer_url, scratch.path());
    let file = mounted.mountpoint.join("FETCH_HEAD");

    std::fs::write(&file, "0123456789\n").expect("the long content is written");
    std::fs::write(&file, "ab\n").expect("the short content is written");
    let read = std::fs::read_to_string(&file);
    let length = std::fs::metadata(&file).map(|m| m.len());

    drop(mounted);

    assert_eq!(
        read.as_deref().ok(),
        Some("ab\n"),
        "the rewrite through the mount kept a tail of the old content"
    );
    assert_eq!(
        length.ok(),
        Some(3),
        "the file's length is not the new content's"
    );
}

/// A small deterministic generator, so a failing run can be repeated.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

/// Apply `op` to the file through the mount and to a local reference file
/// alike.
fn on_both(mounted: &Path, reference: &Path, op: impl Fn(&std::fs::File)) {
    for path in [mounted, reference] {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
        op(&file);
        file.sync_all().ok();
    }
}

fn assert_same_bytes(mounted: &Path, reference: &Path, after: &str) {
    let got = std::fs::read(mounted).expect("read through the mount");
    let want = std::fs::read(reference).expect("read the reference");
    assert_eq!(got.len(), want.len(), "length differs after {after}");
    if let Some(at) = got.iter().zip(&want).position(|(a, b)| a != b) {
        panic!(
            "byte {at} differs after {after}: {} != {}",
            got[at], want[at]
        );
    }
}

/// `storage-faults` (d): writes are made by offset, never by reading the
/// file and writing it whole. Random writes at random offsets (holes,
/// overlaps, offset 0 into a longer file, past the end), then cuts and
/// growths by truncate, read back byte for byte as a local file holds them.
#[test]
fn random_overlapping_writes_and_truncates_through_a_fuse_mount_read_back_byte_for_byte() {
    use std::os::unix::fs::FileExt;
    let Some(filer_url) = enabled_filer() else {
        return;
    };
    let rt = harness_runtime();
    let scratch = tempfile::tempdir_in("/tmp").expect("scratch");
    let mounted = mount_a_volume(&rt, &filer_url, scratch.path());
    let on_mount = mounted.mountpoint.join("random.bin");
    let reference = scratch.path().join("random.reference");
    let mut rng = Lcg(0x5eed_2026_1212);

    on_both(&on_mount, &reference, |f| {
        f.write_all_at(&Lcg(1).bytes(300_000), 0).unwrap()
    });
    assert_same_bytes(&on_mount, &reference, "the first write");

    for round in 0..60 {
        let offset = rng.below(400_000);
        let length = 1 + rng.below(70_000) as usize;
        let data = rng.bytes(length);
        let offset = if round % 7 == 0 { 0 } else { offset };
        on_both(&on_mount, &reference, |f| {
            f.write_all_at(&data, offset).unwrap()
        });
        if round % 10 == 9 {
            assert_same_bytes(&on_mount, &reference, &format!("write {round}"));
        }
    }
    assert_same_bytes(&on_mount, &reference, "the random writes");

    for (step, size) in [123_457u64, 500_000, 1, 0, 9_000].into_iter().enumerate() {
        on_both(&on_mount, &reference, |f| f.set_len(size).unwrap());
        assert_same_bytes(&on_mount, &reference, &format!("truncate {step} to {size}"));
        let data = rng.bytes(4_000);
        let offset = rng.below(size + 1);
        on_both(&on_mount, &reference, |f| {
            f.write_all_at(&data, offset).unwrap()
        });
        assert_same_bytes(
            &on_mount,
            &reference,
            &format!("the write after truncate {step}"),
        );
    }

    drop(mounted);
}

/// Several handles write one file and several files at once, each its own
/// stretch of offsets, and every file reads back as written.
#[test]
fn concurrent_handles_writing_through_a_fuse_mount_lose_no_bytes() {
    use std::os::unix::fs::FileExt;
    let Some(filer_url) = enabled_filer() else {
        return;
    };
    let rt = harness_runtime();
    let scratch = tempfile::tempdir_in("/tmp").expect("scratch");
    let mounted = mount_a_volume(&rt, &filer_url, scratch.path());
    let shared = mounted.mountpoint.join("shared.bin");
    std::fs::write(&shared, b"").unwrap();
    const STRETCH: usize = 64 * 1024;

    std::thread::scope(|scope| {
        for writer in 0..4u64 {
            let shared = shared.clone();
            let own = mounted.mountpoint.join(format!("own-{writer}.bin"));
            scope.spawn(move || {
                let mut rng = Lcg(writer + 10);
                let file = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&shared)
                    .unwrap();
                let data = rng.bytes(STRETCH);
                for piece in data.chunks(8 * 1024).enumerate() {
                    let at = writer * STRETCH as u64 + (piece.0 * 8 * 1024) as u64;
                    file.write_all_at(piece.1, at).unwrap();
                }
                std::fs::write(&own, &data).unwrap();
            });
        }
    });

    let read = std::fs::read(&shared).unwrap();
    assert_eq!(read.len(), 4 * STRETCH, "the shared file's length");
    for writer in 0..4u64 {
        let want = Lcg(writer + 10).bytes(STRETCH);
        let at = writer as usize * STRETCH;
        assert!(
            read[at..at + STRETCH] == want[..],
            "writer {writer}'s stretch of the shared file differs"
        );
        let own = std::fs::read(mounted.mountpoint.join(format!("own-{writer}.bin"))).unwrap();
        assert!(own == want, "writer {writer}'s own file differs");
    }

    drop(mounted);
}

/// Every file under `root`, by its path relative to `root`, with its bytes;
/// `.git/index` (stat data of the checkout) and the clone's logs left out,
/// and `.git/config` without the lines git writes from probing the file
/// system.
fn tree_bytes(root: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut files = std::collections::BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .to_string();
            if relative == ".git/index" || relative.starts_with(".git/logs") {
                continue;
            }
            if entry.file_type().unwrap().is_dir() {
                pending.push(path);
            } else if relative == ".git/config" {
                // git probes the file system it clones onto and records
                // what it found (`core.filemode`, `core.symlinks`, …): those
                // lines tell the two file systems apart, not the clones.
                let probed = ["filemode", "symlinks", "ignorecase", "precomposeunicode"];
                let config: String = std::fs::read_to_string(&path)
                    .unwrap()
                    .lines()
                    .filter(|line| !probed.iter().any(|key| line.trim_start().starts_with(key)))
                    .map(|line| format!("{line}\n"))
                    .collect();
                files.insert(relative, config.into_bytes());
            } else {
                files.insert(relative, std::fs::read(&path).unwrap());
            }
        }
    }
    files
}

/// A clone through the mount holds, byte for byte, what the same clone on a
/// local disk holds (pack, index, refs, every file of the checkout), and
/// `git fsck --full` finds it clean.
#[test]
fn a_clone_through_a_fuse_mount_is_byte_for_byte_a_local_clone_and_fscks_clean() {
    let Some(filer_url) = enabled_filer() else {
        return;
    };
    let rt = harness_runtime();
    let scratch = tempfile::tempdir_in("/tmp").expect("scratch");
    let home = scratch.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let bare = source_repository(scratch.path(), &home);

    // Enough incompressible content that the pack spans many FUSE writes.
    let work = scratch.path().join("work");
    let mut rng = Lcg(77);
    std::fs::create_dir_all(work.join("blobs")).unwrap();
    for i in 0..24 {
        std::fs::write(work.join(format!("blobs/{i:02}.bin")), rng.bytes(200_000)).unwrap();
    }
    for args in [
        vec!["add", "-A"],
        vec!["commit", "--quiet", "-m", "blobs"],
        vec!["push", "--quiet", bare.to_str().unwrap(), "main"],
    ] {
        assert!(git(&home, &work, &args).ok(), "the blobs are pushed");
    }

    let mounted = mount_a_volume(&rt, &filer_url, scratch.path());
    let local = scratch.path().join("local-clone");
    let source = format!("file://{}", bare.display());
    let started = std::time::Instant::now();
    let through_mount = g(
        &home,
        &mounted.mountpoint,
        &["clone", "--quiet", "--no-hardlinks", &source, "repo"],
    );
    println!("clone through the mount: {:?}", started.elapsed());
    assert!(through_mount.ok(), "{}", through_mount.describe());
    let on_disk = g(
        &home,
        scratch.path(),
        &[
            "clone",
            "--quiet",
            "--no-hardlinks",
            &source,
            local.to_str().unwrap(),
        ],
    );
    assert!(on_disk.ok(), "{}", on_disk.describe());

    let fsck = g(
        &home,
        &mounted.mountpoint.join("repo"),
        &["fsck", "--full", "--strict"],
    );
    assert!(fsck.ok(), "{}", fsck.describe());

    let mounted_tree = tree_bytes(&mounted.mountpoint.join("repo"));
    let local_tree = tree_bytes(&local);
    assert_eq!(
        mounted_tree.keys().collect::<Vec<_>>(),
        local_tree.keys().collect::<Vec<_>>(),
        "the clones hold different files"
    );
    for (path, bytes) in &local_tree {
        assert!(
            mounted_tree[path] == *bytes,
            "{path} differs between the mounted and the local clone"
        );
    }

    drop(mounted);
}

/// The clone step's own clone (`clone_step`) of the repository at
/// `AEGIS_SEAWEEDFS_E2E_SOURCE` through the mount, timed; skipped without
/// it. The timing of a binding's preparation, before and after a change to
/// the write path, on one machine.
#[test]
fn the_clone_steps_clone_of_a_given_repository_is_timed() {
    let Some(filer_url) = enabled_filer() else {
        return;
    };
    let Ok(source) = std::env::var("AEGIS_SEAWEEDFS_E2E_SOURCE") else {
        println!("skipped: set AEGIS_SEAWEEDFS_E2E_SOURCE to a repository to clone");
        return;
    };
    let rt = harness_runtime();
    let scratch = tempfile::tempdir_in("/tmp").expect("scratch");
    let home = scratch.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let mounted = mount_a_volume(&rt, &filer_url, scratch.path());

    let started = std::time::Instant::now();
    let cloned = g(
        &home,
        &mounted.mountpoint,
        &["clone", "--filter=blob:limit=10M", "--", &source, "repo"],
    );
    let elapsed = started.elapsed();
    assert!(cloned.ok(), "{}", cloned.describe());
    let fsck = g(&home, &mounted.mountpoint.join("repo"), &["fsck", "--full"]);
    assert!(fsck.ok(), "{}", fsck.describe());
    println!("TIMED clone of {source}: {:.1} s", elapsed.as_secs_f64());

    drop(mounted);
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Git Clone Executor (BC-7 Storage Gateway, ADR-081 §Domain Service)
//!
//! Low-level clone / fetch primitive. Owns all interaction with `git2`
//! (libgit2) so that the application service
//! ([`crate::application::git_repo_service::GitRepoService`]) stays
//! transport-agnostic.
//!
//! ## A3 Scope (Phases 2 / 3 / 4)
//!
//! - Libgit2 clone of public HTTPS repos
//! - Libgit2 clone of private HTTPS repos using a PAT via
//!   `Cred::userpass_plaintext` (GitHub fine-grained tokens default to
//!   `"x-access-token"` as the username)
//! - Libgit2 clone using a user-provided SSH private key. The key is
//!   materialised to a mode-`0600` temp file via `scopeguard` guard, used
//!   by libgit2's credentials callback, then zeroed and removed.
//! - [`GitCloneExecutor::fetch_and_checkout`] — ref pinning for
//!   Branch / Tag / Commit [`GitRef`] variants.
//! - [`GitCloneExecutor::select_strategy`] — chooses between libgit2 and
//!   the [`EphemeralCliEngine`] container fallback based on the bound
//!   volume's backend.
//! - [`EphemeralCliEngine`] — containerised `git` fallback for storage
//!   backends libgit2 cannot write to directly (SeaweedFS, OpenDAL, SEAL).
//!   Spawns a git step container (docker/Dockerfile.git) through the ADR-050
//!   [`ContainerStepRunner`] and mounts the target volume via the
//!   orchestrator's FUSE gateway.
//! - Where a credential goes: in process, only into libgit2's credentials
//!   callback. In the container, only onto the step's standard input; the
//!   step keeps it in a directory on its memory-backed `/tmp`, gives it to
//!   git through a credential helper (or to ssh with `-i`), and removes the
//!   directory when it ends. User info in a binding's URL is taken off the
//!   URL git is given and used as the credential, so no command line,
//!   `.git/config` or message of git's holds it. Text from git is redacted
//!   (`redact_git_output`) before it is stored or shown.
//! - Sparse checkout — libgit2 knows none, so after every checkout in
//!   process `SparseCone` takes the files outside the sparse paths out of
//!   the tree and marks them in the index as not checked out.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use git2::{Cred, FetchOptions, Oid, RemoteCallbacks, Repository};
use thiserror::Error;
use tracing::{debug, info, instrument, warn};

use crate::application::git_own_repository::{
    clear_cut_off_clones, is_not_made_yet, only_for, open_tree, CloneFolder, OwnRepository,
};
use crate::application::git_ssh_key::{attach_ssh_credentials, check_ssh_host_key, SshKeyTempFile};
use crate::application::nfs_gateway::{NfsVolumeRegistry, VolumeRegistration};
use crate::domain::execution::ExecutionId;
use crate::domain::fsal::{AegisFSAL, FsalAccessPolicy};
use crate::domain::git_host_keys::{host_keys_for, known_hosts_file, SshHostKey};
use crate::domain::git_repo::{
    is_branch_name, CloneStrategy, GitRef, GitRepoBinding, RunTreePreparation, TreeReset,
};
use crate::domain::run_hold::GitStepLocks;
use crate::domain::runtime::{
    ContainerResources, ContainerStepConfig, ContainerStepError, ContainerStepResult,
    ContainerStepRunner, ContainerVolumeMount,
};
use crate::domain::secrets::{
    host_can_be_user_info, names_two_hosts, RedactedUrl, SensitiveBytes, SensitiveString,
    SensitiveUrl, UNPARSEABLE_URL,
};
use crate::domain::shared_kernel::ImagePullPolicy;
use crate::domain::step_output::KeptOutput;
use crate::domain::volume::{Volume, VolumeBackend, VolumeId};
use crate::domain::workflow::StateName;
use crate::infrastructure::secrets_manager::SecretsManager;

// ============================================================================
// EphemeralCliEngine — containerised `git` fallback (ADR-081 §Phase 3)
// ============================================================================

/// Containerised `git` fallback used when libgit2 cannot write directly to
/// the bound volume (SeaweedFS / OpenDAL / SEAL backends — ADR-081
/// §Sub-Decision 2).
///
/// The engine spawns a git step container (docker/Dockerfile.git) through the ADR-050
/// [`ContainerStepRunner`] with the bound volume mounted at `/workspace`
/// (FUSE transport — ADR-107). The credential is handed to the step on its
/// standard input and never appears in its command, environment or labels,
/// which anyone who can inspect the container or list the host's processes
/// can read.
pub struct EphemeralCliEngine {
    runner: Arc<dyn ContainerStepRunner>,
    volume_registry: Arc<NfsVolumeRegistry>,
    image: String,
    paths: EphemeralCliPaths,
    /// The network every git step runs on (`spec.storage.git.step_network`);
    /// absent, none.
    step_network: Option<String>,
    /// One git step per volume at a time: the volume registry holds one
    /// registration per volume, and the first step to end would otherwise
    /// deregister a second one still running (AEGIS ADR-136 G11b).
    volume_locks: Mutex<HashMap<VolumeId, Arc<tokio::sync::Mutex<()>>>>,
    /// The same lock where every node reads it, so no two nodes run a git
    /// step on one volume (AEGIS ADR-136, fourth Update of 2026-12-31). The
    /// daemon always sets it; absent, this process's lock is all there is.
    step_locks: Option<Arc<dyn GitStepLocks>>,
    /// How many paths one checkout writes before it records them
    /// ([`CHECKOUT_BATCH`]).
    checkout_batch: usize,
}

/// What the daemon logs at start when no network is configured for git
/// steps: they then have none, and reach no git host.
pub const GIT_STEPS_WITHOUT_NETWORK: &str = "git steps have no network and cannot reach a git host";

/// The refusal of a push from a volume to a remote other than `origin`
/// (AEGIS ADR-136 G11a).
pub const PUSH_FROM_A_VOLUME_GOES_TO_ORIGIN: &str =
    "a push from a volume goes to the repository's own remote, origin";

/// The refusal of a diff whose output reaches the step runner's cap
/// (AEGIS ADR-136 G11c).
pub const DIFF_TOO_LARGE: &str =
    "the diff is larger than 1 MiB; commit or narrow the change and ask again";

/// What a step that lists a push's commits answers when it printed
/// something else.
const COMMITS_NOT_READ: &str = "ephemeral-cli did not print the commits to push";

/// The most of a step's standard output that is read. A longer one is kept
/// as [`KeptOutput::beginning`] keeps it, which is longer than this too.
const STEP_OUTPUT_CAP: usize = 1024 * 1024;

/// The exit status the commit step uses for a tree with nothing to commit.
const NOTHING_TO_COMMIT_EXIT: i32 = 3;

/// The exit status the push step uses when the remote refuses the push as
/// not a fast-forward: its branch has commits the tree does not (AEGIS
/// ADR-136 G8a).
const PUSH_REJECTED_EXIT: i32 = 4;

/// The exit status the push step uses when the branch no longer ends at the
/// commit its person was shown (AEGIS ADR-151). Nothing was pushed.
const PUSH_CHANGED_EXIT: i32 = 6;

/// How many of a push's commits its card names; the rest are counted.
pub(crate) const COMMITS_SHOWN: usize = 50;

/// How much of a commit's subject its card shows.
const COMMIT_SUBJECT_CHARS: usize = 100;

/// What a push of a tree's branch would send (AEGIS ADR-151).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitsToPush {
    pub branch: String,
    /// The last commit of the branch.
    pub head: String,
    /// How many commits the push would send.
    pub count: usize,
    /// The newest of them, at most `COMMITS_SHOWN`, newest first, each as
    /// `commit_line` writes it.
    pub newest: Vec<String>,
}

/// `text` as a card shows it: without control characters, and without those
/// that end a line or change the direction the rest is read in.
pub(crate) fn shown_text(text: &str) -> String {
    text.chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{061c}'
                        | '\u{200e}'
                        | '\u{200f}'
                        | '\u{2028}'..='\u{202e}'
                        | '\u{2066}'..='\u{2069}'
                )
        })
        .collect()
}

/// A commit as a card names it: the first 12 digits of its id, its subject,
/// and the author it names, both as [`shown_text`] leaves them, each cut at [`COMMIT_SUBJECT_CHARS`] characters.
/// The author is what the commit says, which whoever made it chose.
pub(crate) fn commit_line(sha: &str, author: &str, subject: &str) -> String {
    let id: String = sha.chars().take(12).collect();
    let cut = |text: &str| -> String {
        let shown = shown_text(text);
        shown.trim().chars().take(COMMIT_SUBJECT_CHARS).collect()
    };
    format!("{id} {} ({})", cut(subject), cut(author))
}

/// The exit status the landing step uses when the remote refuses the push
/// of the work branch's HEAD to the binding's branch as not a fast-forward:
/// the branch moved on the remote (AEGIS ADR-141 F8). The work branch was
/// pushed; the binding's branch is unchanged.
const LAND_REF_REJECTED_EXIT: i32 = 5;

/// What a git call that may reach the remote answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reached<T> {
    pub answer: T,
    /// The address git or libgit2 resolved the remote to for this call,
    /// without user info, query or fragment. `None` when the call did not
    /// need the remote, or its step printed no address.
    pub remote_used: Option<RedactedUrl>,
}

/// What a clone or a refresh answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched<T> {
    pub answer: T,
    /// As [`Reached`] carries it.
    pub remote_used: Option<RedactedUrl>,
    /// The remote's default branch, asked for a branch and for a ref nobody
    /// named. `None` when it was not asked, or the remote named none.
    pub default_branch: Option<String>,
}

/// The refusal of a clone for which nobody named a ref, when the remote names
/// no default branch either.
const NO_DEFAULT_BRANCH: &str =
    "the repository names no default branch; name a branch, a tag or a commit";

/// The refusal of work on a tree whose binding was made without a ref and
/// was never cloned.
pub(crate) const DEFAULT_BRANCH_NOT_KNOWN: &str =
    "the repository's default branch is not known before its first clone";

/// The address libgit2 resolved `remote` to when it was looked up.
pub(crate) fn address_used(remote: &git2::Remote<'_>) -> Option<RedactedUrl> {
    let url = remote.url().ok()?;
    Some(RedactedUrl::new(&address_for_log(url)))
}

/// What a landing from a tree on a volume answers (AEGIS ADR-141 F8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VolumeLanding {
    /// The work branch and the binding's branch are both at this commit.
    Landed(String),
    /// The binding's branch, named here, moved on the remote: the work
    /// branch was pushed and the binding's branch is unchanged.
    RefAhead(String),
}

/// Where the clone step works inside its container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EphemeralCliPaths {
    /// Where the bound volume is mounted. The clone lands in `repo` under it.
    pub workspace: String,
    /// A directory the step makes for the credential and removes when it
    /// ends.
    pub scratch: String,
}

impl Default for EphemeralCliPaths {
    fn default() -> Self {
        Self {
            workspace: "/workspace".to_string(),
            scratch: "/tmp/aegis-git".to_string(),
        }
    }
}

impl EphemeralCliEngine {
    /// The git step's image: Alpine with git, ssh and the CA certificates
    /// (docker/Dockerfile.git), published by pipeline.yml to ghcr.io, never
    /// pulled from docker.io (scripts/ci/base-images.sh).
    const DEFAULT_IMAGE: &'static str = "ghcr.io/100monkeys-ai/aegis-git:git-2.54.1";

    pub fn new(
        runner: Arc<dyn ContainerStepRunner>,
        volume_registry: Arc<NfsVolumeRegistry>,
    ) -> Self {
        Self {
            runner,
            volume_registry,
            image: Self::DEFAULT_IMAGE.to_string(),
            paths: EphemeralCliPaths::default(),
            step_network: None,
            volume_locks: Mutex::new(HashMap::new()),
            step_locks: None,
            checkout_batch: CHECKOUT_BATCH,
        }
    }

    /// Run every git step on `network` (`spec.storage.git.step_network`).
    /// Absent or empty, a step has no network, and this logs
    /// [`GIT_STEPS_WITHOUT_NETWORK`] (AEGIS ADR-136 G12,
    /// G12a). The daemon calls it once, at start.
    pub fn with_step_network(mut self, network: Option<String>) -> Self {
        let network = network.filter(|n| !n.trim().is_empty());
        if network.is_none() {
            warn!("{GIT_STEPS_WITHOUT_NETWORK}");
        }
        self.step_network = network;
        self
    }

    /// Take each volume's step lock where every node reads it, beside this
    /// process's own.
    pub fn with_step_locks(mut self, locks: Arc<dyn GitStepLocks>) -> Self {
        self.step_locks = Some(locks);
        self
    }

    /// Run the step with other paths. The daemon keeps the defaults; tests
    /// use it to run the step's script in directories of their own.
    pub fn with_paths(mut self, paths: EphemeralCliPaths) -> Self {
        self.paths = paths;
        self
    }

    /// Check out `batch` paths at a time ([`CHECKOUT_BATCH`] unless set);
    /// tests use a small batch to stop a checkout between two.
    pub fn with_checkout_batch(mut self, batch: usize) -> Self {
        self.checkout_batch = batch.max(1);
        self
    }

    pub fn with_image(mut self, image: impl Into<String>) -> Self {
        self.image = image.into();
        self
    }

    /// Clone `repo_url` at `git_ref` into the volume bound to `binding`.
    ///
    /// Returns the resolved HEAD SHA. Applies sparse-checkout via
    /// `git sparse-checkout set --cone` when `binding.sparse_paths` is set.
    async fn clone_into_volume(
        &self,
        binding: &GitRepoBinding,
        volume: &Volume,
        credential: Option<ResolvedCredential>,
        shallow: bool,
    ) -> Result<Fetched<String>, CloneError> {
        let (clone_url, credential) = clone_credential(binding.repo_url.expose(), credential);
        let secrets = remote_secrets(&clone_url, credential.as_ref());
        // Refused here, before a container starts, when an SSH host has no
        // known key.
        let host_keys =
            host_keys_for(&clone_url, &binding.ssh_host_keys).map_err(CloneError::Git)?;
        let step = sync_step(
            &self.paths,
            &binding.git_ref,
            binding.sparse_paths.as_deref(),
            &clone_url,
            credential.as_ref(),
            shallow,
            true,
            host_keys.as_deref(),
            self.checkout_batch,
        )?;
        let Reached {
            answer: result,
            remote_used,
        } = self
            .run_git_step(
                volume,
                &format!("git-clone-{}", binding.id),
                "clone",
                "GIT_CLONE",
                step,
                &secrets,
            )
            .await?;
        let answer = head_sha(&result, &secrets)?;
        Ok(Fetched {
            answer,
            remote_used,
            default_branch: default_branch_printed(&result),
        })
    }

    /// Fetch the binding's ref into the tree on `volume` and check it out,
    /// as [`GitCloneExecutor::fetch_and_checkout`] does for a host
    /// directory: `origin` is pointed at the binding's URL first. Returns
    /// the HEAD SHA.
    async fn fetch_and_checkout_in_volume(
        &self,
        binding: &GitRepoBinding,
        volume: &Volume,
        credential: Option<ResolvedCredential>,
    ) -> Result<Fetched<String>, CloneError> {
        let (url, credential) = clone_credential(binding.repo_url.expose(), credential);
        let secrets = remote_secrets(&url, credential.as_ref());
        let host_keys = host_keys_for(&url, &binding.ssh_host_keys).map_err(CloneError::Git)?;
        let step = sync_step(
            &self.paths,
            &binding.git_ref,
            binding.sparse_paths.as_deref(),
            &url,
            credential.as_ref(),
            false,
            false,
            host_keys.as_deref(),
            self.checkout_batch,
        )?;
        let Reached {
            answer: result,
            remote_used,
        } = self
            .run_git_step(
                volume,
                &format!("git-fetch-{}", binding.id),
                "fetch",
                "GIT_FETCH",
                step,
                &secrets,
            )
            .await?;
        let answer = head_sha(&result, &secrets)?;
        Ok(Fetched {
            answer,
            remote_used,
            default_branch: default_branch_printed(&result),
        })
    }

    /// Check out the run's work branch `branch` in the tree on `volume`
    /// (AEGIS ADR-136 G5, G5a): `origin` pointed at the binding's URL, the
    /// binding's ref fetched; the remote's copy of `branch` checked out when
    /// the remote has one, else `branch` created from the ref; then the tree
    /// reset as `tree` says and its tracked test files listed (AEGIS
    /// ADR-141's Update of 2026-10-14, R1 and R5), all in the one step.
    async fn check_out_work_branch_in_volume(
        &self,
        binding: &GitRepoBinding,
        volume: &Volume,
        branch: &str,
        tree: &RunTreePreparation,
        credential: Option<ResolvedCredential>,
    ) -> Result<WorkBranchCheckout, CloneError> {
        let (url, credential) = clone_credential(binding.repo_url.expose(), credential);
        let secrets = remote_secrets(&url, credential.as_ref());
        let host_keys = host_keys_for(&url, &binding.ssh_host_keys).map_err(CloneError::Git)?;
        let step = work_branch_step(
            &self.paths,
            &binding.git_ref,
            branch,
            tree,
            &url,
            credential.as_ref(),
            host_keys.as_deref(),
        )?;
        let Reached {
            answer: result,
            remote_used,
        } = self
            .run_git_step(
                volume,
                &format!("git-branch-{}", binding.id),
                "branch",
                "GIT_BRANCH",
                step,
                &secrets,
            )
            .await?;
        let sha = head_sha(&result, &secrets)?;
        let created = match result.stdout.lines().rev().nth(1).map(str::trim) {
            Some("created") => true,
            Some("existing") => false,
            _ => {
                return Err(CloneError::Git(
                    "ephemeral-cli branch step printed neither created nor existing".to_string(),
                ))
            }
        };
        let stdout = redact_git_output(&result.stdout, &secrets);
        let (removed, tests) = removed_and_tests(&stdout, tree.test_globs.is_some());
        Ok(WorkBranchCheckout {
            started_from: sha,
            created,
            removed,
            tests,
            remote_used,
        })
    }

    /// Stage every change of the tree on `volume` and commit it on HEAD
    /// with `author_name` and `author_email` as author and committer.
    /// `None` when there is nothing to commit.
    async fn commit_in_volume(
        &self,
        volume: &Volume,
        message: &str,
        author_name: &str,
        author_email: &str,
        secrets: &[SensitiveString],
    ) -> Result<Option<String>, CloneError> {
        let step = commit_step(&self.paths, message, author_name, author_email);
        let result = self
            .run_git_step(
                volume,
                &format!("git-commit-{}", volume.id),
                "commit",
                "GIT_COMMIT",
                step,
                secrets,
            )
            .await?
            .answer;
        if result.exit_code == NOTHING_TO_COMMIT_EXIT {
            return Ok(None);
        }
        head_sha(&result, secrets).map(Some)
    }

    /// Push the tree on `volume` to `origin`, pointed at the binding's URL
    /// first: `ref_name`, or the branch HEAD is on. Never with force; with
    /// `head`, that commit and only while the branch ends at it. Returns the
    /// ref pushed.
    async fn push_in_volume(
        &self,
        binding: &GitRepoBinding,
        volume: &Volume,
        ref_name: Option<&str>,
        head: Option<&str>,
        credential: Option<ResolvedCredential>,
    ) -> Result<Reached<String>, CloneError> {
        let (url, credential) = clone_credential(binding.repo_url.expose(), credential);
        let secrets = remote_secrets(&url, credential.as_ref());
        let host_keys = host_keys_for(&url, &binding.ssh_host_keys).map_err(CloneError::Git)?;
        let step = push_step(
            &self.paths,
            &url,
            ref_name,
            head,
            credential.as_ref(),
            host_keys.as_deref(),
        )?;
        let Reached {
            answer: result,
            remote_used,
        } = self
            .run_git_step(
                volume,
                &format!("git-push-{}", binding.id),
                "push",
                "GIT_PUSH",
                step,
                &secrets,
            )
            .await?;
        if result.exit_code == PUSH_REJECTED_EXIT {
            let branch = result
                .stdout
                .lines()
                .last()
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            return Err(CloneError::RemoteAhead(branch));
        }
        if result.exit_code == PUSH_CHANGED_EXIT {
            return Err(CloneError::ChangedSinceShown);
        }
        if result.exit_code != 0 {
            return Err(step_failed(&result, &secrets));
        }
        let pushed = result
            .stdout
            .lines()
            .last()
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if pushed.is_empty() {
            return Err(CloneError::Git(
                "ephemeral-cli push printed no ref name".to_string(),
            ));
        }
        Ok(Reached {
            answer: pushed,
            remote_used,
        })
    }

    /// Land the work branch `branch` of the tree on `volume` on the
    /// binding's branch `git_ref` (AEGIS ADR-141 F8): `origin` pointed at
    /// the binding's URL, the work branch pushed to `origin`, then its HEAD
    /// pushed to `refs/heads/<git_ref>`, neither with force. A refusal of
    /// the first push answers [`CloneError::RemoteAhead`] and lands nothing;
    /// of the second, [`VolumeLanding::RefAhead`] with the ref unchanged. With
    /// `head`, that commit lands, and only while the branch ends at it.
    async fn land_in_volume(
        &self,
        binding: &GitRepoBinding,
        volume: &Volume,
        branch: &str,
        git_ref: &str,
        head: Option<&str>,
        credential: Option<ResolvedCredential>,
    ) -> Result<Reached<VolumeLanding>, CloneError> {
        let (url, credential) = clone_credential(binding.repo_url.expose(), credential);
        let secrets = remote_secrets(&url, credential.as_ref());
        let host_keys = host_keys_for(&url, &binding.ssh_host_keys).map_err(CloneError::Git)?;
        let step = land_step(
            &self.paths,
            &url,
            branch,
            git_ref,
            head,
            credential.as_ref(),
            host_keys.as_deref(),
        )?;
        let Reached {
            answer: result,
            remote_used,
        } = self
            .run_git_step(
                volume,
                &format!("git-land-{}", binding.id),
                "land",
                "GIT_LAND",
                step,
                &secrets,
            )
            .await?;
        let last_line = || {
            result
                .stdout
                .lines()
                .last()
                .map(|s| s.trim().to_string())
                .unwrap_or_default()
        };
        let answer = match result.exit_code {
            PUSH_REJECTED_EXIT => return Err(CloneError::RemoteAhead(last_line())),
            PUSH_CHANGED_EXIT => return Err(CloneError::ChangedSinceShown),
            LAND_REF_REJECTED_EXIT => VolumeLanding::RefAhead(last_line()),
            _ => VolumeLanding::Landed(head_sha(&result, &secrets)?),
        };
        Ok(Reached {
            answer,
            remote_used,
        })
    }

    /// The unified diff of the tree on `volume`: index to working tree, or
    /// HEAD to index when `staged`. A diff whose output reaches the step's
    /// output cap is refused rather than answered cut off.
    async fn diff_in_volume(
        &self,
        volume: &Volume,
        staged: bool,
        secrets: &[SensitiveString],
    ) -> Result<String, CloneError> {
        let step = diff_step(&self.paths, staged);
        let result = self
            .run_git_step(
                volume,
                &format!("git-diff-{}", volume.id),
                "diff",
                "GIT_DIFF",
                step,
                secrets,
            )
            .await?
            .answer;
        if result.exit_code != 0 {
            return Err(step_failed(&result, secrets));
        }
        if result.stdout.len() >= STEP_OUTPUT_CAP {
            return Err(CloneError::Git(DIFF_TOO_LARGE.to_string()));
        }
        Ok(result.stdout)
    }

    /// What a push of the tree on `volume` would send (AEGIS ADR-151).
    async fn commits_to_push_in_volume(
        &self,
        binding: &GitRepoBinding,
        volume: &Volume,
        ref_name: Option<&str>,
        since: Option<&str>,
    ) -> Result<CommitsToPush, CloneError> {
        let (url, _) = clone_credential(binding.repo_url.expose(), None);
        let secrets = tree_secrets(binding);
        let step = commits_step(&self.paths, &url, ref_name, since);
        let result = self
            .run_git_step(
                volume,
                &format!("git-commits-{}", volume.id),
                "commits",
                "GIT_COMMITS",
                step,
                &secrets,
            )
            .await?
            .answer;
        let head = head_sha(&result, &secrets)?;
        let lines: Vec<&str> = result.stdout.lines().collect();
        // The commits, then the count, the branch and its last commit.
        let [newest @ .., count, branch, _] = lines.as_slice() else {
            return Err(CloneError::Git(COMMITS_NOT_READ.to_string()));
        };
        let count = count
            .trim()
            .parse::<usize>()
            .map_err(|_| CloneError::Git(COMMITS_NOT_READ.to_string()))?;
        Ok(CommitsToPush {
            branch: branch.trim().to_string(),
            head,
            count,
            newest: newest
                .iter()
                .map(|line| {
                    let mut parts = line.splitn(3, '\t');
                    let mut next = || parts.next().unwrap_or_default();
                    let (sha, author) = (next(), next());
                    commit_line(sha, author, next())
                })
                .collect(),
        })
    }

    /// Whether the tree on `volume` holds changes, and its HEAD (AEGIS
    /// ADR-136 G7c).
    async fn head_and_status_in_volume(
        &self,
        volume: &Volume,
        secrets: &[SensitiveString],
    ) -> Result<(bool, String), CloneError> {
        let step = head_and_status_step(&self.paths);
        let result = self
            .run_git_step(
                volume,
                &format!("git-status-{}", volume.id),
                "status",
                "GIT_STATUS",
                step,
                secrets,
            )
            .await?
            .answer;
        let sha = head_sha(&result, secrets)?;
        let clean = match result.stdout.lines().rev().nth(1).map(str::trim) {
            Some("clean") => true,
            Some("changed") => false,
            _ => {
                return Err(CloneError::Git(
                    "ephemeral-cli status printed neither clean nor changed".to_string(),
                ))
            }
        };
        Ok((clean, sha))
    }

    /// The lock that keeps one git step at a time on `volume`.
    fn volume_lock(&self, volume_id: VolumeId) -> Arc<tokio::sync::Mutex<()>> {
        self.volume_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(volume_id)
            .or_default()
            .clone()
    }

    /// Run one git step with `volume` mounted at the workspace through the
    /// FUSE gateway, on the configured step network. The volume is
    /// registered with the gateway for the step's length, under the
    /// volume's lock, and deregistered however the step ends. A failure to
    /// run the step is reported with no part of `secrets` in its text.
    /// Answers the step's result and the address it printed for `origin`.
    async fn run_git_step(
        &self,
        volume: &Volume,
        name: &str,
        kind: &str,
        state: &str,
        step: GitStep,
        secrets: &[SensitiveString],
    ) -> Result<Reached<ContainerStepResult>, CloneError> {
        let remote_path = volume_remote_path(volume)?;
        let lock = self.volume_lock(volume.id);
        let _held = lock.lock().await;
        // On every node as well: no other node runs a git step on this
        // volume until this one has ended.
        let held_on_every_node = match &self.step_locks {
            Some(locks) => Some(StepLockHeld::take(locks.clone(), volume.id).await?),
            None => None,
        };

        // Register with NFS gateway so FUSE mount is authorised for the
        // ephemeral container's scope.
        let mount_point = PathBuf::from(&self.paths.workspace);
        let execution_id = ExecutionId::new();
        // The step's id names no execution: its storage events are the
        // step's own (migration 082), never an execution's.
        self.volume_registry.mark_git_step(execution_id);
        // A run that mounts this volume keeps its own registration beside
        // the step's; the step removes only its own afterwards (AEGIS ADR-136
        // G5e).
        self.volume_registry.register(VolumeRegistration {
            volume_id: volume.id,
            execution_id,
            workflow_execution_id: None,
            run_repository: None,
            container_uid: 0,
            container_gid: 0,
            policy: FsalAccessPolicy::default(),
            mount_point,
            remote_path,
        });

        let cfg = ContainerStepConfig {
            name: name.to_string(),
            image: self.image.clone(),
            image_pull_policy: ImagePullPolicy::IfNotPresent,
            // An image's own entrypoint may be `git` (it is in `alpine/git`),
            // which would run `git sh -c …`; the script runs under `sh -c`,
            // bounded inside the container (see `git_step_entrypoint`).
            entrypoint: Some(git_step_entrypoint(GIT_STEP_KILL_AFTER)),
            command: vec![step.script],
            stdin: step.stdin,
            env: std::collections::HashMap::new(),
            workdir: Some(self.paths.workspace.clone()),
            volumes: vec![ContainerVolumeMount {
                name: volume.id.0.to_string(),
                mount_path: self.paths.workspace.clone(),
                read_only: false,
            }],
            // Every git step ends within its timeout, so a step on a mount
            // that went away cannot hold its binding `Cloning` or
            // `Refreshing` for ever, and a binding still so past it is one
            // whose process died (see `GitRepoService::reconcile_interrupted`).
            resources: Some(ContainerResources {
                cpu: None,
                memory: None,
                timeout: Some(GIT_STEP_TIMEOUT),
            }),
            registry_credentials: None,
            tenant_id: None,
            execution_id,
            state_name: StateName::new(state).expect("static state name is valid"),
            // A read-only root file system comes with a memory-backed `/tmp`,
            // where the step keeps the credential while git runs.
            read_only_root_filesystem: true,
            run_as_user: None,
            network_mode: self.step_network.clone(),
            run_endpoint: None,
            workflow_execution_id: None,
            files: Vec::new(),
            restore: Vec::new(),
            collect: Vec::new(),
            output: KeptOutput::beginning(),
        };

        let result = self.runner.run_step(cfg).await.map_err(|e| {
            match e {
                ContainerStepError::ImagePullFailed { image, error } => CloneError::Git(format!(
                    "ephemeral-cli image pull failed for '{image}': {error}"
                )),
                ContainerStepError::TimeoutExpired { timeout_secs } => CloneError::Git(format!(
                    "ephemeral-cli {kind} timed out after {timeout_secs}s"
                )),
                ContainerStepError::VolumeMountFailed { volume, error } => CloneError::Io(format!(
                    "ephemeral-cli volume mount failed for '{volume}': {error}"
                )),
                ContainerStepError::ResourceExhausted { detail } => {
                    CloneError::Git(format!("ephemeral-cli resource exhausted: {detail}"))
                }
                ContainerStepError::DockerError(m) => CloneError::Git(format!("docker: {m}")),
            }
            .redacted(secrets)
        });

        // Always remove the step's own registration, and only its own, even
        // on error.
        self.volume_registry.deregister_execution(execution_id);
        if let Some(held) = held_on_every_node {
            held.release().await;
        }
        let mut result = result?;
        let address = take_remote_line(&mut result.stderr).map(|remote| address_for_log(&remote));
        if let Some(address) = &address {
            info!(
                step = %kind,
                git_step = %name,
                volume_id = %volume.id,
                remote = %address,
                exit_code = result.exit_code,
                "a git step used its remote"
            );
        }
        Ok(Reached {
            answer: result,
            remote_used: address.as_deref().map(RedactedUrl::new),
        })
    }
}

/// How often a git step asks again for its volume's lock while another node
/// holds it.
const STEP_LOCK_ASKED_EVERY: std::time::Duration = std::time::Duration::from_millis(500);

/// A volume's git step lock on every node. It is given back when the step
/// ends, also when the step's task is dropped. One whose process died lapses
/// a margin after [`GIT_STEP_KILL_AFTER`], when its step's container can no
/// longer be running.
struct StepLockHeld {
    locks: Arc<dyn GitStepLocks>,
    volume: VolumeId,
    holder: uuid::Uuid,
    released: bool,
}

impl StepLockHeld {
    /// Wait for the lock of `volume`, for no longer than a git step may run.
    async fn take(locks: Arc<dyn GitStepLocks>, volume: VolumeId) -> Result<Self, CloneError> {
        let holder = uuid::Uuid::new_v4();
        let lapse = GIT_STEP_KILL_AFTER.saturating_add(std::time::Duration::from_secs(60));
        let asked = tokio::time::Instant::now();
        loop {
            match locks.take(volume, holder, lapse).await {
                Ok(true) => {
                    return Ok(Self {
                        locks,
                        volume,
                        holder,
                        released: false,
                    });
                }
                Ok(false) if asked.elapsed() < GIT_STEP_TIMEOUT => {
                    tokio::time::sleep(STEP_LOCK_ASKED_EVERY).await;
                }
                Ok(false) => {
                    return Err(CloneError::Io(
                        "another git step on this repository is still running; try again when it has ended"
                            .to_string(),
                    ));
                }
                Err(e) => {
                    return Err(CloneError::Io(format!(
                        "the lock of the repository's git steps could not be taken: {e}"
                    )));
                }
            }
        }
    }

    /// Give the lock back now, so the next step need not wait for it.
    async fn release(mut self) {
        self.released = true;
        if let Err(error) = self.locks.release(self.volume, self.holder).await {
            warn!(volume_id = %self.volume, %error, "a git step's lock stays until it lapses");
        }
    }
}

impl Drop for StepLockHeld {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let (locks, volume, holder) = (self.locks.clone(), self.volume, self.holder);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Err(error) = locks.release(volume, holder).await {
                    warn!(volume_id = %volume, %error, "a git step's lock stays until it lapses");
                }
            });
        }
    }
}

/// Where a volume's data lives behind the FUSE gateway.
fn volume_remote_path(volume: &Volume) -> Result<String, CloneError> {
    match &volume.backend {
        VolumeBackend::SeaweedFS { remote_path, .. } => Ok(remote_path.clone()),
        VolumeBackend::OpenDal { .. } => Ok(format!(
            "/aegis/opendal/volumes/{}/{}",
            volume.tenant_id, volume.id
        )),
        VolumeBackend::Seal {
            node_id,
            remote_volume_id,
        } => Ok(format!("/aegis/seal/{node_id}/{remote_volume_id}")),
        VolumeBackend::HostPath { .. } => Err(CloneError::Io(
            "EphemeralCliEngine is for non-HostPath backends only".into(),
        )),
    }
}

/// The error of a step that exited non-zero, with what git printed,
/// redacted before it is cut, so no cut can leave part of a credential
/// behind.
fn step_failed(result: &ContainerStepResult, secrets: &[SensitiveString]) -> CloneError {
    let stdout = redact_git_output(&result.stdout, secrets);
    let stderr = redact_git_output(&result.stderr, secrets);
    CloneError::Git(format!(
        "ephemeral-cli git exited {}: stdout={:?} stderr={:?}",
        result.exit_code,
        truncate(&stdout, 256),
        truncate(&stderr, 256)
    ))
}

/// The HEAD SHA a successful step printed as its last line (from
/// `git rev-parse HEAD`).
fn head_sha(
    result: &ContainerStepResult,
    secrets: &[SensitiveString],
) -> Result<String, CloneError> {
    if result.exit_code != 0 {
        return Err(step_failed(result, secrets));
    }
    let stdout = redact_git_output(&result.stdout, secrets);
    let sha = stdout
        .lines()
        .last()
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if sha.len() != 40 {
        return Err(CloneError::Git(format!(
            "ephemeral-cli could not parse HEAD sha from stdout tail: {:?}",
            truncate(&stdout, 256)
        )));
    }
    Ok(sha)
}

/// The remote's default branch as a clone or a refresh step printed it.
fn default_branch_printed(result: &ContainerStepResult) -> Option<String> {
    result
        .stdout
        .lines()
        .filter_map(|line| line.strip_prefix(DEFAULT_BRANCH_LINE))
        .next_back()
        .filter(|name| is_branch_name(name))
        .map(str::to_string)
}

/// A git step's script and what it is handed on standard input.
struct GitStep {
    script: String,
    stdin: Option<SensitiveBytes>,
}

/// The opening every git step's script shares, and what it hands the step.
///
/// The credential is never in the script: it is the step's standard input,
/// which the script writes to a file in a directory only its user can read.
/// git reads it from there through a credential helper, or ssh through
/// `-i`. The directory is removed when the script ends, whether git
/// succeeded or not.
///
/// For a remote reached over SSH, `host_keys` are the keys its host must
/// present: ssh gets them as its only known-hosts file, checks them strictly
/// before it authenticates, and reads no configuration of the image's or
/// the user's that could change that.
///
/// The script defines `g`, the git every step runs: it trusts the mounted
/// tree, whose owner a FUSE mount may report as another user
/// (`safe.directory`), and runs none of the tree's hooks or file-system
/// monitor, which the in-process (libgit2) path never runs either.
///
/// A command that reaches the remote takes the options returned here. They
/// name the step's own repository ([`own_repository_script`]) and the
/// credential, so its settings are the step's and never the tree's. The
/// credential stays unread on descriptor 3 until the first such command
/// (`remote`), which no git process inherits, and `forget` removes it. No
/// git reads the tree's own settings between the start of a step and
/// `forget`; what a step does with those comes after.
///
/// Returns the script so far, the step's standard input, and the options
/// git takes to reach the remote.
fn step_prelude(
    paths: &EphemeralCliPaths,
    url: &str,
    credential: Option<&ResolvedCredential>,
    host_keys: Option<&[SshHostKey]>,
) -> Result<(String, Option<SensitiveBytes>, String), CloneError> {
    let mut s = String::new();
    s.push_str("set -eu\numask 077\n");
    s.push_str(&format!("scratch={}\n", shell_escape(&paths.scratch)));
    s.push_str(
        "rm -rf \"$scratch\"\n\
         mkdir -m 700 \"$scratch\"\n\
         trap 'rm -rf \"$scratch\"' EXIT\n\
         trap 'exit 129' HUP\n\
         trap 'exit 130' INT\n\
         trap 'exit 143' TERM\n\
         GIT_TERMINAL_PROMPT=0\n\
         export GIT_TERMINAL_PROMPT\n\
         g() { git -c safe.directory='*' -c core.hooksPath=/dev/null -c core.fsmonitor=false \"$@\" 3<&-; }\n\
         own=\"$scratch/own\"\n\
         holds_repository() {\n\
         [ -d \"$1\" ] && ! [ -L \"$1\" ] &&\n\
         [ -d \"$1/objects\" ] && ! [ -L \"$1/objects\" ] &&\n\
         [ -d \"$1/refs\" ] && ! [ -L \"$1/refs\" ] &&\n\
         [ -f \"$1/HEAD\" ] && ! [ -L \"$1/HEAD\" ] &&\n\
         ! [ -L \"$1/packed-refs\" ] && ! [ -L \"$1/shallow\" ]\n\
         }\n\
         borrows_objects() {\n\
         for part in info pack info/alternates info/http-alternates; do\n\
         if [ -L \"$1/objects/$part\" ]; then return 0; fi\n\
         done\n\
         [ -e \"$1/objects/info/alternates\" ] || [ -e \"$1/objects/info/http-alternates\" ]\n\
         }\n\
         take() { :; }\n\
         remote() { take; printf '%s' \"$own\"; }\n\
         forget() { take; rm -f \"$scratch/credential\" \"$scratch/key\"; exec 3<&-; }\n",
    );

    let mut git_options = " --git-dir=\"$(remote)\"".to_string();
    let mut stdin = None;
    let mut ssh_identity = String::new();
    match credential {
        Some(ResolvedCredential::HttpsPat { username, token }) => {
            if username.contains(['\n', '\r']) || token.expose().contains(['\n', '\r']) {
                return Err(CloneError::Git(
                    "the credential holds a line break, which git cannot be given".to_string(),
                ));
            }
            stdin = Some(SensitiveBytes::from(
                format!("{username}\n{}", token.expose()).into_bytes(),
            ));
            s.push_str(
                "AEGIS_GIT_CREDENTIAL_FILE=\"$scratch/credential\"\n\
                 export AEGIS_GIT_CREDENTIAL_FILE\n\
                 exec 3<&0 </dev/null\n\
                 take() {\n\
                 if [ -e \"$scratch/taken\" ]; then return 0; fi\n\
                 : >\"$scratch/taken\"\n\
                 cat <&3 >\"$AEGIS_GIT_CREDENTIAL_FILE\"\n\
                 }\n",
            );
            // git runs a helper that starts with `!` through the shell. This
            // one answers `get` from the file; the empty value first drops
            // any helper the image configures, so git stores nothing. It is
            // the helper of the URL's own scheme, host and port: git asks it
            // for no other server.
            let helper = "!f() { test \"$1\" = get || exit 0; \
                          printf 'username=%s\\npassword=%s\\n' \
                          \"$(head -n 1 \"$AEGIS_GIT_CREDENTIAL_FILE\")\" \
                          \"$(tail -n +2 \"$AEGIS_GIT_CREDENTIAL_FILE\")\"; }; f";
            git_options.push_str(" -c credential.helper=");
            if let Some(server) = server_of(url) {
                git_options.push_str(&format!(
                    " -c {}",
                    shell_escape(&format!("credential.{server}.helper={helper}"))
                ));
            }
        }
        Some(ResolvedCredential::SshKey {
            private_key_pem,
            passphrase: _, // container-ephemeral passphrases not supported
        }) => {
            stdin = Some(SensitiveBytes::from(
                private_key_pem.expose().as_bytes().to_vec(),
            ));
            s.push_str(
                "exec 3<&0 </dev/null\n\
                 take() {\n\
                 if [ -e \"$scratch/taken\" ]; then return 0; fi\n\
                 : >\"$scratch/taken\"\n\
                 cat <&3 >\"$scratch/key\"\n\
                 if [ -n \"$(tail -c 1 \"$scratch/key\")\" ]; then printf '\\n' >>\"$scratch/key\"; fi\n\
                 }\n",
            );
            ssh_identity = " -i '$scratch/key' -o IdentitiesOnly=yes".to_string();
        }
        None => {}
    }
    if let Some(keys) = host_keys {
        let known_hosts = known_hosts_file(url, keys).ok_or_else(|| {
            CloneError::Git("host keys were given for a remote not reached over SSH".to_string())
        })?;
        s.push_str(&format!(
            "printf '%s' {} >\"$scratch/known_hosts\"\n",
            shell_escape(&known_hosts)
        ));
        s.push_str(&format!(
            "GIT_SSH_COMMAND=\"ssh -F /dev/null{ssh_identity} -o BatchMode=yes \
             -o StrictHostKeyChecking=yes -o UserKnownHostsFile='$scratch/known_hosts' \
             -o GlobalKnownHostsFile=/dev/null -o UpdateHostKeys=no\"\n\
             export GIT_SSH_COMMAND\n"
        ));
    }
    Ok((s, stdin, git_options))
}

/// The tree's place on a non-HostPath volume: `repo` under the workspace,
/// where the clone step puts it (AEGIS ADR-136 G11d).
fn tree_path(paths: &EphemeralCliPaths) -> String {
    shell_escape(&format!("{}/repo", paths.workspace))
}

/// The commands that point `origin` at `url`, creating it when absent.
fn point_origin_script(url: &str) -> String {
    let url = shell_escape(url);
    format!("g remote set-url origin {url} 2>/dev/null || g remote add origin {url}\n")
}

/// Git's option naming the step's own repository, for a command that reads
/// it and does not reach the remote.
const OWN: &str = " --git-dir=\"$own\"";

/// The option that fetches every commit, also into a tree whose history an
/// earlier fetch cut: git reads this depth as no limit, and unlike
/// `--unshallow` takes it for a tree that holds its whole history.
const WHOLE_HISTORY: &str = "--depth=2147483647";

/// The start of the line a step prints on standard error with the address
/// git resolved `origin` to.
const REMOTE_LINE: &str = "git step remote: ";

/// The start of the line a clone or a refresh step prints on standard output
/// with the remote's default branch.
const DEFAULT_BRANCH_LINE: &str = "default branch: ";

/// The commands that set `default` to the branch the remote's HEAD names, as
/// `ls-remote --symref` wrote it to the step's file `head`; empty when it
/// names none, or one git would take for an option.
const READ_DEFAULT_BRANCH: &str =
    "default=$(sed -n 's#^ref: refs/heads/\\(.*\\)[[:space:]]HEAD$#\\1#p' \"$scratch/head\")\n\
     case \"$default\" in -*) default= ;; esac\n";

/// The commands that make the step's own repository, `$own`: a bare one in
/// the step's directory, sharing the objects and refs of the tree the script
/// stands in, with a configuration written here and nothing of the tree's.
/// The tree's HEAD is copied, and so is its list of shallow commits, since
/// git replaces that file rather than writing it; `keep_shallow` puts it back
/// after a fetch. A tree whose repository is not all its own (a `.git`, or
/// one of these, that is a link or a file naming another place) is refused,
/// and so is one that takes objects from another repository, whose settings
/// git would read to list its refs.
/// The parents of a commit are read from the commit, never from the graph
/// file that lies with the tree's objects.
/// It never collects garbage: it does not know the tree's index and HEAD,
/// whose objects would look unused.
///
/// `bring <commit> -- [path…]` fetches the files left on the remote (those
/// over 10 MiB) that a checkout of `commit` is about to write, so that the
/// checkout itself needs no credential.
fn own_repository_script(url: &str) -> String {
    let quoted = url
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    let config = format!(
        "[core]\n\trepositoryformatversion = 1\n\tbare = true\n\talternateRefsCommand = true\n\
         \tcommitGraph = false\n\
         [fetch]\n\trecurseSubmodules = false\n[push]\n\trecurseSubmodules = no\n\
         [extensions]\n\tpartialClone = origin\n\
         [remote \"origin\"]\n\turl = \"{quoted}\"\n\
         \tfetch = +refs/heads/*:refs/remotes/origin/*\n\
         \tpromisor = true\n\tpartialclonefilter = blob:limit=10M\n\
         [gc]\n\tauto = 0\n[maintenance]\n\tauto = false\n"
    );
    format!(
        "if ! holds_repository .git; then\n\
         echo 'the tree holds no repository of its own' >&2\n\
         exit 1\n\
         fi\n\
         if borrows_objects .git; then\n\
         echo 'the tree takes objects from another place' >&2\n\
         exit 1\n\
         fi\n\
         mkdir \"$own\"\n\
         ln -s \"$PWD/.git/objects\" \"$own/objects\"\n\
         ln -s \"$PWD/.git/refs\" \"$own/refs\"\n\
         ln -s \"$PWD/.git/packed-refs\" \"$own/packed-refs\"\n\
         if [ -f .git/shallow ]; then cp .git/shallow \"$own/shallow\"; fi\n\
         cp .git/HEAD \"$own/HEAD\"\n\
         printf '%s' {config} >\"$own/config\"\n\
         printf '{REMOTE_LINE}%s\\n' \"$(g{OWN} ls-remote --get-url origin)\" >&2\n\
         keep_shallow() {{\n\
         if [ -f \"$own/shallow\" ]; then\n\
         rm -f .git/shallow.step\n\
         cp \"$own/shallow\" .git/shallow.step\n\
         mv -f .git/shallow.step .git/shallow\n\
         else\n\
         rm -f .git/shallow\n\
         fi\n\
         }}\n",
        config = shell_escape(&config),
    )
}

/// The command `bring` ([`own_repository_script`]) under a step's remote
/// options.
fn bring_script(git_options: &str) -> String {
    format!(
        "bring() {{\n\
         (\n\
         GIT_INDEX_FILE=\"$PWD/.git/index\"\n\
         GIT_NO_LAZY_FETCH=1\n\
         export GIT_INDEX_FILE GIT_NO_LAZY_FETCH\n\
         g{OWN} --literal-pathspecs diff-index --cached --raw --no-abbrev --no-renames --diff-filter=DMT \"$@\" |\n\
         sed -n 's/^:1[02]0[0-9]* [0-9]* \\([0-9a-f]*\\) .*/\\1/p' |\n\
         g{OWN} cat-file --batch-check |\n\
         sed -n 's/ missing$//p'\n\
         ) >\"$scratch/absent\"\n\
         if [ -s \"$scratch/absent\" ]; then\n\
         g{git_options} -c fetch.negotiationAlgorithm=noop fetch --quiet --no-tags --no-write-fetch-head --recurse-submodules=no --filter=blob:none --stdin origin <\"$scratch/absent\"\n\
         fi\n\
         }}\n"
    )
}

/// The scheme, host and port of an `http(s)` URL, as git names the server a
/// credential is for.
pub(crate) fn server_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme != "https" && scheme != "http" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    (!host.is_empty() && !host.contains('=')).then(|| format!("{scheme}://{host}"))
}

/// The address of a remote as a log line and an answer name it: scheme, host,
/// port and path, or `git@host:path`. User info, a query and a fragment can
/// hold a credential and are left out; so is an address that cannot be read,
/// or that can be read as naming two hosts.
pub fn address_for_log(address: &str) -> String {
    if names_two_hosts(address) {
        return UNPARSEABLE_URL.to_string();
    }
    if address.contains("://") {
        let Ok(mut url) = url::Url::parse(address) else {
            return UNPARSEABLE_URL.to_string();
        };
        url.set_query(None);
        url.set_fragment(None);
        let user_info = !url.username().is_empty() || url.password().is_some();
        if user_info && (url.set_username("").is_err() || url.set_password(None).is_err()) {
            return UNPARSEABLE_URL.to_string();
        }
        return url.to_string();
    }
    let named = address.split(['?', '#']).next().unwrap_or_default();
    let Some((login, path)) = named.split_once(':') else {
        return UNPARSEABLE_URL.to_string();
    };
    if login.contains('/') || path.contains('@') {
        return UNPARSEABLE_URL.to_string();
    }
    match login.rsplit_once('@') {
        Some((user, host)) if user != "git" => format!("{host}:{path}"),
        _ => named.to_string(),
    }
}

/// Take the line a step printed with the address git resolved `origin` to
/// ([`REMOTE_LINE`]) out of its standard error.
fn take_remote_line(stderr: &mut String) -> Option<String> {
    let mut remote = None;
    let printed = std::mem::take(stderr);
    for line in printed.split_inclusive('\n') {
        match line.strip_prefix(REMOTE_LINE) {
            Some(address) if remote.is_none() => remote = Some(address.trim_end().to_string()),
            _ => stderr.push_str(line),
        }
    }
    remote
}

/// The longest a git step runs before it is stopped and its clone, refresh
/// or other git work fails with `timed out`.
pub const GIT_STEP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// When a git step's process is killed inside its own container, whatever
/// becomes of the process that started it: a margin after
/// [`GIT_STEP_TIMEOUT`], so the runner's timeout is what ends a step while
/// its runner lives (`storage-faults`, 2026-12-12: a step whose runner was
/// gone ran on past its timeout).
pub const GIT_STEP_KILL_AFTER: std::time::Duration =
    GIT_STEP_TIMEOUT.saturating_add(std::time::Duration::from_secs(60));

/// The entrypoint a git step's script runs under: the script, the step's
/// command, is the first argument of a shell that runs it under `sh -c`,
/// killed with `SIGKILL` after `kill_after`; the shell answers its status.
/// `timeout` is never the container's first process: busybox's (the step
/// image's, docker/Dockerfile.git's Alpine) runs the program in its own process and kills it
/// from a child, and a container's first process ignores a signal sent from
/// inside the container, so as the first process it killed nothing. The
/// trailing `exit $?` keeps the shell from handing its process to `timeout`
/// (busybox `sh` runs a lone last command in its own process). Once
/// the shell, the first process, ends, every process of the container ends
/// with it. GNU's `timeout`, where a test runs the script on the host, takes
/// the same `-s KILL <seconds>`.
pub(crate) fn git_step_entrypoint(kill_after: std::time::Duration) -> Vec<String> {
    vec![
        "sh".to_string(),
        "-c".to_string(),
        format!(
            "timeout -s KILL {} sh -c \"$1\"; exit $?",
            kill_after.as_secs()
        ),
        "git-step".to_string(),
    ]
}

/// How many paths one checkout of a git step writes before it records them
/// in the tree's index: what a step stopped mid-way keeps for its retry.
pub const CHECKOUT_BATCH: usize = 100;

/// Build the step that brings the binding's tree to its ref, for a clone
/// and a refresh alike (see [`step_prelude`]):
///
/// - a tree that is a repository is kept, whatever stopped the step before
///   (its timeout, a storage fault); one that is not is made anew;
/// - the ref is fetched from `url`, and `origin` pointed at it, at depth 1 when
///   `shallow` and nothing is checked out yet, blobs over 10 MiB left on
///   the remote as `git clone --filter=blob:limit=10M` leaves them; a
///   commit the tree does not hold is fetched with the whole history of
///   every branch and tag, since it can be behind all of them;
/// - for a ref nobody named, the remote is asked first which branch is its
///   default one, and that one is taken; for a named branch it is asked
///   afterwards, and a remote that does not say fails nothing. Its name is
///   printed after [`DEFAULT_BRANCH_LINE`];
/// - the binding's sparse paths, when it has any, are set before anything
///   is written, so nothing outside them ever is;
/// - every path whose index entry differs from the ref's is checked out,
///   `batch` paths at a time, each batch recorded in the index as it
///   ends. A step stopped mid-way keeps every batch it ended, and its
///   retry writes only the rest (`storage-faults`, 2026-12-13, binding
///   `07676368`: a checkout writes the index only when it ends, so each
///   try of one that outlived its step wrote the same files again from the
///   first, and never finished);
/// - HEAD is moved to the ref, which writes nothing more: on the branch
///   when `on_branch` and the ref is one, as `git clone` leaves it, else
///   detached at it.
#[allow(clippy::too_many_arguments)]
fn sync_step(
    paths: &EphemeralCliPaths,
    git_ref: &GitRef,
    sparse_paths: Option<&[String]>,
    url: &str,
    credential: Option<&ResolvedCredential>,
    shallow: bool,
    on_branch: bool,
    host_keys: Option<&[SshHostKey]>,
    batch: usize,
) -> Result<GitStep, CloneError> {
    let dest = tree_path(paths);
    let (mut s, stdin, git_options) = step_prelude(paths, url, credential, host_keys)?;
    s.push_str(&format!(
        "if ! holds_repository {dest}/.git; then rm -rf {dest}; g init -q {dest}; fi\n"
    ));
    s.push_str(&format!("cd {dest}\n"));
    // A git step runs alone on its binding's tree: the binding is cloning
    // or `Refreshing`, and a refresh is refused while a run holds it. A
    // lock file found now was left by a git process that died with an
    // earlier step (a clone stopped by a storage fault, a step stopped by
    // its timeout), and would fail this one (`storage-faults`, 2026-12-12,
    // binding `07676368`), so it is removed.
    s.push_str("find .git -name '*.lock' -type f -delete 2>/dev/null || true\n");
    s.push_str(&own_repository_script(url));
    s.push_str(&bring_script(&git_options));
    // Refs with nothing checked out and no list of shallow commits are a
    // first fetch stopped before it kept that list: they are fetched again.
    let forget_refs = format!(
        "g{OWN} for-each-ref --format='delete %(refname)' refs/remotes/origin refs/tags | g{OWN} update-ref --stdin\n"
    );
    if shallow && !matches!(git_ref, GitRef::Commit(_)) {
        s.push_str(&format!(
            "if g{OWN} rev-parse -q --verify HEAD >/dev/null; then depth=; else depth=--depth=1; fi\n\
             if [ -n \"$depth\" ] && ! [ -f .git/shallow ]; then\n\
             {forget_refs}\
             fi\n"
        ));
    } else {
        s.push_str("depth=\n");
    }
    let fetch = format!("g{git_options} fetch --quiet $depth --filter=blob:limit=10M origin");
    let ask = format!("g{git_options} ls-remote --symref origin HEAD >\"$scratch/head\"");
    s.push_str("default=\n");
    match git_ref {
        GitRef::DefaultBranch {} => s.push_str(&format!(
            "{ask}\n\
             {READ_DEFAULT_BRANCH}\
             if [ -z \"$default\" ]; then echo '{NO_DEFAULT_BRANCH}' >&2; exit 1; fi\n\
             {fetch} \"+refs/heads/$default:refs/remotes/origin/$default\"\n\
             target=$(g{OWN} rev-parse --verify \"refs/remotes/origin/$default^{{commit}}\")\n"
        )),
        GitRef::Branch(name) => {
            s.push_str(&format!(
                "{fetch} {}\n",
                shell_escape(&format!("+refs/heads/{name}:refs/remotes/origin/{name}"))
            ));
            s.push_str(&format!(
                "target=$(g{OWN} rev-parse --verify {})\n",
                shell_escape(&format!("refs/remotes/origin/{name}^{{commit}}"))
            ));
            s.push_str(&format!(
                "if {ask} 2>/dev/null; then :; else : >\"$scratch/head\"; fi\n\
                 {READ_DEFAULT_BRANCH}"
            ));
        }
        GitRef::Tag(name) => {
            s.push_str(&format!(
                "{fetch} {}\n",
                shell_escape(&format!("+refs/tags/{name}:refs/tags/{name}"))
            ));
            s.push_str(&format!(
                "target=$(g{OWN} rev-parse --verify {})\n",
                shell_escape(&format!("refs/tags/{name}^{{commit}}"))
            ));
        }
        GitRef::Commit(sha) => {
            let commit = shell_escape(&format!("{sha}^{{commit}}"));
            s.push_str(&format!(
                "if ! g{OWN} cat-file -e {commit} 2>/dev/null; then\n\
                 if ! g{OWN} rev-parse -q --verify HEAD >/dev/null && ! [ -f .git/shallow ]; then\n\
                 {forget_refs}\
                 fi\n\
                 g{git_options} fetch --quiet {WHOLE_HISTORY} --filter=blob:limit=10M origin '+refs/heads/*:refs/remotes/origin/*' '+refs/tags/*:refs/tags/*'\n\
                 fi\n"
            ));
            s.push_str(&format!("target=$(g{OWN} rev-parse --verify {commit})\n"));
        }
    }

    // The last use of the credential: what follows runs on the tree, whose
    // settings git reads from here on. Settings git cannot read are written
    // anew.
    let written: Vec<String> = sparse_paths
        .unwrap_or_default()
        .iter()
        .map(|p| shell_escape(p))
        .collect();
    s.push_str(&format!(
        "keep_shallow\nbring \"$target\" -- {}\nforget\n",
        written.join(" ")
    ));
    s.push_str(
        "if ! g rev-parse --git-dir >/dev/null 2>&1; then rm -f .git/config; g init -q .; fi\n",
    );
    s.push_str(&point_origin_script(url));
    s.push_str(
        "g config remote.origin.fetch '+refs/heads/*:refs/remotes/origin/*'\n\
         g config core.repositoryformatversion 1\n\
         g config extensions.partialClone origin\n\
         g config remote.origin.promisor true\n\
         g config remote.origin.partialclonefilter blob:limit=10M\n",
    );

    // The paths written in batches: the sparse paths when the binding has
    // any (the files at the top of the tree come with the final checkout),
    // else the whole tree.
    let scope = match sparse_paths {
        Some(sparse) if !sparse.is_empty() => {
            let escaped: Vec<String> = sparse.iter().map(|p| shell_escape(p)).collect();
            let escaped = escaped.join(" ");
            // The paths are folders, never patterns. Without `--skip-checks`
            // git refuses one whose name holds `*`, `?`, `[` or `]`.
            s.push_str(&format!(
                "g sparse-checkout set --cone --skip-checks {escaped}\n"
            ));
            escaped
        }
        _ => {
            s.push_str("g sparse-checkout disable 2>/dev/null || true\n");
            String::new()
        }
    };
    s.push_str(&format!(
        "g --literal-pathspecs diff-index -R --cached -z --name-only --diff-filter=AMT \"$target\" -- {scope} > \"$scratch/todo\"\n"
    ));
    s.push_str(&format!(
        "xargs -0 -r -n {batch} git -c safe.directory='*' -c core.hooksPath=/dev/null -c core.fsmonitor=false --literal-pathspecs checkout --quiet --force \"$target\" -- < \"$scratch/todo\"\n"
    ));
    // The branch and its upstream, as words of the script.
    let stand_on = match git_ref {
        GitRef::Branch(name) if on_branch => {
            Some((shell_escape(name), shell_escape(&format!("origin/{name}"))))
        }
        GitRef::DefaultBranch {} if on_branch => Some((
            "\"$default\"".to_string(),
            "\"origin/$default\"".to_string(),
        )),
        _ => None,
    };
    match stand_on {
        Some((name, upstream)) => s.push_str(&format!(
            "g checkout --quiet --force -B {name} \"$target\"\n\
             g branch --quiet --set-upstream-to={upstream} {name}\n"
        )),
        None => s.push_str("g checkout --quiet --force --detach \"$target\"\n"),
    }
    s.push_str(&format!(
        "if [ -n \"$default\" ]; then printf '{DEFAULT_BRANCH_LINE}%s\\n' \"$default\"; fi\n\
         g rev-parse HEAD\n"
    ));
    Ok(GitStep { script: s, stdin })
}

/// What a run's work-branch checkout did (AEGIS ADR-136 G5a; ADR-141's
/// Update of 2026-10-14, R1 and R5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkBranchCheckout {
    /// The commit the work branch stood at once checked out.
    pub started_from: String,
    /// Whether the branch was created from the binding's ref.
    pub created: bool,
    /// Every path the reset removed, as `git clean` prints it: a directory
    /// removed whole with its trailing `/`.
    pub removed: Vec<String>,
    /// The tracked files matching the run's test globs; `None` when it
    /// names none.
    pub tests: Option<Vec<String>>,
    /// The address git resolved the remote to, as [`Reached`] carries it.
    pub remote_used: Option<RedactedUrl>,
}

/// The line a work-branch step prints before its tracked test files.
const TESTS_BEGIN: &str = "tests-begin";
/// The line a work-branch step prints after its tracked test files.
const TESTS_END: &str = "tests-end";

/// The paths a work-branch step's `git clean` printed (`Removing <path>`),
/// and, when `listed`, the tracked files it printed between
/// [`TESTS_BEGIN`] and [`TESTS_END`].
fn removed_and_tests(stdout: &str, listed: bool) -> (Vec<String>, Option<Vec<String>>) {
    let mut removed = Vec::new();
    let mut tests = Vec::new();
    let mut in_tests = false;
    for line in stdout.lines() {
        if in_tests {
            if line == TESTS_END {
                in_tests = false;
            } else {
                tests.push(line.to_string());
            }
        } else if line == TESTS_BEGIN {
            in_tests = true;
        } else if let Some(path) = line.strip_prefix("Removing ") {
            removed.push(path.to_string());
        }
    }
    (removed, listed.then_some(tests))
}

/// The part of a work-branch step after the checkout: the tree reset as
/// `tree` says, each removed path printed, then the tracked files matching
/// its test globs between [`TESTS_BEGIN`] and [`TESTS_END`] (AEGIS
/// ADR-141's Update of 2026-10-14, R1 and R5).
fn tree_reset_script(tree: &RunTreePreparation) -> String {
    // Paths printed as they are, so `removed` and `tests` read them back.
    let g = "g -c core.quotepath=off";
    let mut s = String::new();
    match tree.tree_reset {
        TreeReset::None => s.push_str("g clean -ffdq\n"),
        TreeReset::Hard => {
            s.push_str("g reset --quiet --hard HEAD\n");
            s.push_str(&format!("{g} clean -ffdx\n"));
        }
        TreeReset::List => {
            s.push_str(&format!("{g} clean -ffd\n"));
            for pattern in &tree.purge {
                s.push_str(&format!(
                    "{g} clean -ffdx -- {}\n",
                    shell_escape(&format!(":(glob){pattern}"))
                ));
            }
        }
    }
    if let Some(globs) = &tree.test_globs {
        s.push_str(&format!("printf '%s\\n' {TESTS_BEGIN}\n"));
        if !globs.is_empty() {
            let specs: Vec<String> = globs
                .iter()
                .map(|glob| shell_escape(&format!(":(glob){glob}")))
                .collect();
            s.push_str(&format!("{g} ls-files -- {}\n", specs.join(" ")));
        }
        s.push_str(&format!("printf '%s\\n' {TESTS_END}\n"));
    }
    s
}

/// Build the work-branch step (AEGIS ADR-136 G5a): `origin` pointed at
/// `url` and `git_ref` fetched as the fetch step does; then the remote's copy
/// of `branch` checked out when `ls-remote` finds it, else `branch` created
/// from the ref, both with `checkout --force -B`; then the tree reset as
/// `tree` says and its tracked test files listed ([`tree_reset_script`]).
/// Prints `created` or `existing`, then the HEAD SHA.
fn work_branch_step(
    paths: &EphemeralCliPaths,
    git_ref: &GitRef,
    branch: &str,
    tree: &RunTreePreparation,
    url: &str,
    credential: Option<&ResolvedCredential>,
    host_keys: Option<&[SshHostKey]>,
) -> Result<GitStep, CloneError> {
    let (mut s, stdin, git_options) = step_prelude(paths, url, credential, host_keys)?;
    s.push_str(&format!("cd {}\n", tree_path(paths)));
    s.push_str(&own_repository_script(url));
    match git_ref {
        GitRef::Branch(name) => {
            s.push_str(&format!(
                "g{git_options} fetch origin {}\n",
                shell_escape(&format!("+refs/heads/{name}:refs/remotes/origin/{name}"))
            ));
            s.push_str(&format!(
                "target=$(g{OWN} rev-parse --verify {})\n",
                shell_escape(&format!("refs/remotes/origin/{name}^{{commit}}"))
            ));
        }
        GitRef::Tag(name) => {
            s.push_str(&format!(
                "g{git_options} fetch origin {}\n",
                shell_escape(&format!("+refs/tags/{name}:refs/tags/{name}"))
            ));
            s.push_str(&format!(
                "target=$(g{OWN} rev-parse --verify {})\n",
                shell_escape(&format!("refs/tags/{name}^{{commit}}"))
            ));
        }
        GitRef::Commit(sha) => {
            let commit = shell_escape(&format!("{sha}^{{commit}}"));
            s.push_str(&format!(
                "if ! g{OWN} cat-file -e {commit} 2>/dev/null; then \
                 g{git_options} fetch origin '+refs/heads/*:refs/remotes/origin/*' '+refs/tags/*:refs/tags/*'; fi\n"
            ));
            s.push_str(&format!("target=$(g{OWN} rev-parse --verify {commit})\n"));
        }
        GitRef::DefaultBranch {} => {
            return Err(CloneError::Git(DEFAULT_BRANCH_NOT_KNOWN.to_string()))
        }
    }
    s.push_str(&format!("branch={}\n", shell_escape(branch)));
    s.push_str(&bring_script(&git_options));
    s.push_str(&format!(
        "if g{git_options} ls-remote --exit-code --heads origin \"refs/heads/$branch\" >/dev/null; then\n\
         g{git_options} fetch origin \"+refs/heads/$branch:refs/remotes/origin/$branch\"\n\
         start=\"refs/remotes/origin/$branch\"\n\
         made=existing\n\
         else\n\
         rc=$?\n\
         if [ \"$rc\" -ne 2 ]; then exit \"$rc\"; fi\n\
         start=$target\n\
         made=created\n\
         fi\n\
         keep_shallow\n\
         bring \"$start\" --\n\
         forget\n"
    ));
    s.push_str(&point_origin_script(url));
    s.push_str("g checkout --quiet --force -B \"$branch\" \"$start\"\n");
    s.push_str(&tree_reset_script(tree));
    s.push_str("printf '%s\\n' \"$made\"\ng rev-parse HEAD\n");
    Ok(GitStep { script: s, stdin })
}

/// Build the commit step: every change staged, then committed on HEAD with
/// one identity as author and committer. A tree with nothing to commit
/// exits [`NOTHING_TO_COMMIT_EXIT`]. It is handed no credential.
fn commit_step(
    paths: &EphemeralCliPaths,
    message: &str,
    author_name: &str,
    author_email: &str,
) -> GitStep {
    let (mut s, _, _) =
        step_prelude(paths, "", None, None).expect("a step with no credential always builds");
    s.push_str(&format!("cd {}\n", tree_path(paths)));
    s.push_str("g add -A\n");
    s.push_str(&format!(
        "if g diff --cached --quiet; then exit {NOTHING_TO_COMMIT_EXIT}; fi\n"
    ));
    s.push_str(&format!(
        "g -c user.name={} -c user.email={} commit --quiet --no-verify -m {}\n",
        shell_escape(author_name),
        shell_escape(author_email),
        shell_escape(message)
    ));
    s.push_str("g rev-parse HEAD\n");
    GitStep {
        script: s,
        stdin: None,
    }
}

/// Build the push step: `origin` pointed at `url`, then `ref_name` (or the
/// branch HEAD is on) pushed there, never with force. With `head`, that
/// commit goes, and only while the ref ends at it; else the step exits
/// [`PUSH_CHANGED_EXIT`], nothing pushed. Prints the ref pushed as its last
/// line.
fn push_step(
    paths: &EphemeralCliPaths,
    url: &str,
    ref_name: Option<&str>,
    head: Option<&str>,
    credential: Option<&ResolvedCredential>,
    host_keys: Option<&[SshHostKey]>,
) -> Result<GitStep, CloneError> {
    let (mut s, stdin, git_options) = step_prelude(paths, url, credential, host_keys)?;
    s.push_str(&format!("cd {}\n", tree_path(paths)));
    s.push_str(&own_repository_script(url));
    match ref_name {
        Some(r) => s.push_str(&format!("ref={}\n", shell_escape(r))),
        None => s.push_str(&format!("ref=$(g{OWN} rev-parse --abbrev-ref HEAD)\n")),
    }
    match head {
        // The commit itself is pushed, so a change of the branch between the
        // check and the push sends nothing more.
        Some(head) => s.push_str(&format!(
            "source={}\n\
             if [ \"$(g{OWN} rev-parse --verify \"refs/heads/$ref^{{commit}}\")\" != \"$source\" ]; then exit {PUSH_CHANGED_EXIT}; fi\n",
            shell_escape(head)
        )),
        None => s.push_str("source=\"refs/heads/$ref\"\n"),
    }
    // A refusal as not a fast-forward exits PUSH_REJECTED_EXIT with the
    // branch as its last line (AEGIS ADR-136 G8a); any other failure exits
    // with git's status and what git printed on standard error.
    s.push_str(&format!(
        "if out=$(g{git_options} push --porcelain --no-verify origin \"$source:refs/heads/$ref\" 2>&1); then :; else\n\
         rc=$?\n\
         if printf '%s\\n' \"$out\" | grep -Eq '^!.*\\[rejected\\] \\((non-fast-forward|fetch first)\\)'; then\n\
         printf '%s\\n' \"$ref\"\n\
         exit {PUSH_REJECTED_EXIT}\n\
         fi\n\
         printf '%s\\n' \"$out\" >&2\n\
         exit \"$rc\"\n\
         fi\n\
         forget\n\
         {} || true\n\
         printf '%s\\n' \"$ref\"\n",
        point_origin_script(url).trim_end()
    ));
    Ok(GitStep { script: s, stdin })
}

/// Build the landing step (AEGIS ADR-141 F8): `origin` pointed at `url`,
/// then the work branch's last commit pushed to `refs/heads/$branch` and to
/// `refs/heads/$ref` there in turn, each with
/// `--porcelain --no-verify` and never with force. A refusal of the first
/// as not a fast-forward exits [`PUSH_REJECTED_EXIT`] with the branch as its
/// last line; of the second, [`LAND_REF_REJECTED_EXIT`] with the ref; any
/// other failure exits with git's status and what git printed on standard
/// error. Prints the work branch's HEAD, the commit landed, as its last
/// line.
///
/// With `head`, that commit is pushed to both, and only while the branch ends
/// at it; else the step exits [`PUSH_CHANGED_EXIT`], nothing pushed.
fn land_step(
    paths: &EphemeralCliPaths,
    url: &str,
    branch: &str,
    git_ref: &str,
    head: Option<&str>,
    credential: Option<&ResolvedCredential>,
    host_keys: Option<&[SshHostKey]>,
) -> Result<GitStep, CloneError> {
    let (mut s, stdin, git_options) = step_prelude(paths, url, credential, host_keys)?;
    s.push_str(&format!("cd {}\n", tree_path(paths)));
    s.push_str(&own_repository_script(url));
    s.push_str(&format!("branch={}\n", shell_escape(branch)));
    s.push_str(&format!("ref={}\n", shell_escape(git_ref)));
    match head {
        Some(head) => s.push_str(&format!(
            "source={}\n\
             if [ \"$(g{OWN} rev-parse --verify \"refs/heads/$branch^{{commit}}\")\" != \"$source\" ]; then exit {PUSH_CHANGED_EXIT}; fi\n",
            shell_escape(head)
        )),
        None => s.push_str("source=\"refs/heads/$branch\"\n"),
    }
    for (refspec, refused_name, refused_exit) in [
        ("$source:refs/heads/$branch", "$branch", PUSH_REJECTED_EXIT),
        ("$source:refs/heads/$ref", "$ref", LAND_REF_REJECTED_EXIT),
    ] {
        s.push_str(&format!(
            "if out=$(g{git_options} push --porcelain --no-verify origin \"{refspec}\" 2>&1); then :; else\n\
             rc=$?\n\
             if printf '%s\\n' \"$out\" | grep -Eq '^!.*\\[rejected\\] \\((non-fast-forward|fetch first)\\)'; then\n\
             printf '%s\\n' \"{refused_name}\"\n\
             exit {refused_exit}\n\
             fi\n\
             printf '%s\\n' \"$out\" >&2\n\
             exit \"$rc\"\n\
             fi\n"
        ));
    }
    s.push_str(&format!(
        "forget\n{} || true\ng{OWN} rev-parse --verify \"$source^{{commit}}\"\n",
        point_origin_script(url).trim_end()
    ));
    Ok(GitStep { script: s, stdin })
}

/// Build the step that reads the tree's HEAD and whether it holds changes:
/// its last two lines are `clean` or `changed`, then the HEAD sha (AEGIS
/// ADR-136 G7c). It is handed no credential.
fn head_and_status_step(paths: &EphemeralCliPaths) -> GitStep {
    let (mut s, _, _) =
        step_prelude(paths, "", None, None).expect("a step with no credential always builds");
    s.push_str(&format!("cd {}\n", tree_path(paths)));
    s.push_str(
        "if [ -z \"$(g status --porcelain)\" ]; then printf 'clean\\n'; else printf 'changed\\n'; fi\n\
         g rev-parse HEAD\n",
    );
    GitStep {
        script: s,
        stdin: None,
    }
}

/// Build the step that reads what a push of `ref_name` (or the branch HEAD
/// is on) would send: the commits after `since`, or with none given those on
/// no branch the tree knows of `origin`. Prints the newest
/// [`COMMITS_SHOWN`], each its id, author and subject between tabs, then how
/// many there are, the branch, and its last commit.
/// The tree's grafts and replacements are not followed: a push does not
/// follow them either, so neither can hide a commit from the card. Nor is its
/// list of shallow commits: where a clone was cut lies behind `since`, and a
/// listed commit whose parent the tree does not hold fails the step.
/// It reads from the step's own repository ([`own_repository_script`]), as the
/// push does, so the tree's settings change nothing in it. It is handed no
/// credential and fetches nothing.
fn commits_step(
    paths: &EphemeralCliPaths,
    url: &str,
    ref_name: Option<&str>,
    since: Option<&str>,
) -> GitStep {
    let (mut s, _, _) =
        step_prelude(paths, url, None, None).expect("a step with no credential always builds");
    s.push_str(&format!("cd {}\n", tree_path(paths)));
    s.push_str(&own_repository_script(url));
    s.push_str(
        "rm -f \"$own/shallow\"\n\
         GIT_NO_REPLACE_OBJECTS=1\n\
         GIT_GRAFT_FILE=/dev/null\n\
         GIT_NO_LAZY_FETCH=1\n\
         export GIT_NO_REPLACE_OBJECTS GIT_GRAFT_FILE GIT_NO_LAZY_FETCH\n",
    );
    match ref_name {
        Some(r) => s.push_str(&format!("ref={}\n", shell_escape(r))),
        None => s.push_str(&format!("ref=$(g{OWN} rev-parse --abbrev-ref HEAD)\n")),
    }
    s.push_str(&format!(
        "head=$(g{OWN} rev-parse --verify \"refs/heads/$ref^{{commit}}\")\n"
    ));
    match since {
        Some(sha) => s.push_str(&format!("set -- \"$head\" --not {}\n", shell_escape(sha))),
        None => s.push_str("set -- \"$head\" --not --remotes=origin\n"),
    }
    s.push_str(&format!(
        "g{OWN} log --no-color --no-show-signature --max-count={COMMITS_SHOWN} --format='%H%x09%an%x09%s' \"$@\"\n\
         g{OWN} rev-list --count \"$@\"\n\
         printf '%s\\n%s\\n' \"$ref\" \"$head\"\n"
    ));
    GitStep {
        script: s,
        stdin: None,
    }
}

/// Build the diff step: index to working tree, or HEAD to index when
/// `staged`, with no colour, external diff or text conversion. Before the
/// working-tree diff, every untracked file that is not ignored is marked
/// intent to add, so a new file shows as an addition; `--ignore-removal`
/// keeps deleted files out of the index, so their deletion still shows.
/// It is handed no credential.
fn diff_step(paths: &EphemeralCliPaths, staged: bool) -> GitStep {
    let (mut s, _, _) =
        step_prelude(paths, "", None, None).expect("a step with no credential always builds");
    s.push_str(&format!("cd {}\n", tree_path(paths)));
    if !staged {
        s.push_str("g add --intent-to-add --ignore-removal .\n");
    }
    let cached = if staged { " --cached" } else { "" };
    s.push_str(&format!(
        "g diff --no-color --no-ext-diff --no-textconv{cached}\n"
    ));
    GitStep {
        script: s,
        stdin: None,
    }
}

/// The URL git is given and the credential it authenticates with.
///
/// User info in the binding's URL (`https://user:token@host/…`) is taken off
/// the URL, so that no command line, `.git/config` or message of git's holds
/// it, and becomes the credential when the binding names none. A credential
/// the binding names wins, and the URL's user info is then not used.
pub(crate) fn clone_credential(
    repo_url: &str,
    credential: Option<ResolvedCredential>,
) -> (String, Option<ResolvedCredential>) {
    let (url, from_url) = split_repo_url(repo_url);
    (url, credential.or(from_url))
}

/// Split the user info off an `http(s)` URL. Any other URL is returned as it
/// is.
pub(crate) fn split_repo_url(raw: &str) -> (String, Option<ResolvedCredential>) {
    if !(raw.starts_with("https://") || raw.starts_with("http://")) {
        return (raw.to_string(), None);
    }
    let Ok(mut url) = url::Url::parse(raw) else {
        return (raw.to_string(), None);
    };
    if url.username().is_empty() && url.password().is_none() {
        return (raw.to_string(), None);
    }
    let username = percent_decode(url.username());
    let token = url.password().map(percent_decode).unwrap_or_default();
    // Clearing both cannot fail on an http(s) URL, which has a host.
    let _ = url.set_password(None);
    let _ = url.set_username("");
    (
        url.to_string(),
        Some(ResolvedCredential::HttpsPat {
            username,
            token: SensitiveString::new(token),
        }),
    )
}

fn percent_decode(s: &str) -> String {
    fn hex(b: u8) -> Option<u8> {
        (b as char).to_digit(16).map(|d| d as u8)
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// The values a clone's output must never show: the token or password, the
/// user name (which may itself be a token), and a key and each line of it.
pub(crate) fn credential_secrets(credential: Option<&ResolvedCredential>) -> Vec<SensitiveString> {
    let mut out = Vec::new();
    match credential {
        Some(ResolvedCredential::HttpsPat { username, token }) => {
            out.push(token.clone());
            out.push(SensitiveString::new(username.clone()));
        }
        Some(ResolvedCredential::SshKey {
            private_key_pem,
            passphrase,
        }) => {
            out.push(private_key_pem.clone());
            for line in private_key_pem.expose().lines() {
                if line.len() >= 8 && !line.starts_with("-----") {
                    out.push(SensitiveString::new(line));
                }
            }
            if let Some(p) = passphrase {
                out.push(p.clone());
            }
        }
        None => {}
    }
    out.retain(|s| !s.expose().is_empty());
    // Longest first, so a value is not left partly replaced by a shorter one
    // it contains.
    out.sort_by_key(|s| std::cmp::Reverse(s.expose().len()));
    out
}

/// The values the output of a call to the remote `url` must never show: its
/// credential's ([`credential_secrets`]), and the address's query and
/// fragment, each with the mark before it, so that a short one is found
/// nowhere else. Those of an address that can be read as naming two hosts are
/// left out: nothing is shown of it at all ([`said_of_remote`],
/// [`address_for_log`]), and it is known by what stands behind its marks.
pub(crate) fn remote_secrets(
    url: &str,
    credential: Option<&ResolvedCredential>,
) -> Vec<SensitiveString> {
    let mut out = credential_secrets(credential);
    if names_two_hosts(url) {
        return out;
    }
    let (address, fragment) = url.split_at(url.find('#').unwrap_or(url.len()));
    let (_, query) = address.split_at(address.find('?').unwrap_or(address.len()));
    for part in [query, fragment] {
        if part.len() > 1 {
            out.push(SensitiveString::new(part));
        }
    }
    out.sort_by_key(|s| std::cmp::Reverse(s.expose().len()));
    out
}

/// The values the output of a step on the binding's tree must never show when
/// the step is handed no credential: the tree's `origin` holds the address
/// without its user info.
fn tree_secrets(binding: &GitRepoBinding) -> Vec<SensitiveString> {
    remote_secrets(&split_repo_url(binding.repo_url.expose()).0, None)
}

/// Text from git (an error, its output) made fit to store or show: every
/// value in `secrets` is replaced, and so is the user info of any URL in it.
pub(crate) fn redact_git_output(text: &str, secrets: &[SensitiveString]) -> String {
    let mut out = text.to_string();
    for s in secrets {
        out = out.replace(s.expose(), "[REDACTED]");
    }
    redact_user_info_in_text(&out)
}

/// What a caller reads in place of what git said of an address that can be
/// read as naming two hosts.
const SAID_NOT_SHOWN: &str = "git failed. What it said is not shown, because the repository's \
     address can be read as naming two hosts; percent-encode any '@', '?', '#' or '\\' that is \
     part of a name or a password in it";

/// `said`, a text of git's about the remote `repo_url`, or
/// [`SAID_NOT_SHOWN`]: what git took for the host can be a part of the user
/// info, and git names it by itself too, outside any URL.
pub(crate) fn said_of_remote(repo_url: &SensitiveUrl, said: String) -> String {
    if names_two_hosts(repo_url.expose()) {
        SAID_NOT_SHOWN.to_string()
    } else {
        said
    }
}

/// Replace the user info of every `scheme://user[:password]@host` in `text`,
/// and what stands before the last '@' of a URL that can be read as naming
/// two hosts.
fn redact_user_info_in_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    // No URL goes on past a space, a quote or an angle bracket.
    for run in text.split_inclusive(|c: char| c.is_whitespace() || "'\"<>`".contains(c)) {
        redact_user_info_in_run(run, &mut out);
    }
    out
}

/// [`redact_user_info_in_text`] of one run of text without a space, added to
/// `out`. A run can be as long as a step's whole output and full of "://", so
/// what is asked of all that follows an address is found once, before the
/// first: where the last '@' is, and the last mark before it that ends a
/// host. With those it answers for each address as `names_two_hosts` does.
fn redact_user_info_in_run(run: &str, out: &mut String) {
    let Some(last_at) = run.rfind('@') else {
        out.push_str(run);
        return;
    };
    let last_mark = run[..last_at].rfind(['?', '#', '\\']);
    let mut done = 0;
    while let Some(i) = run[done..last_at].find("://") {
        let before = &run[..done + i];
        let start = done + i + 3;
        let mut end = run[start..]
            .find(['/', '?', '#'])
            .map_or(run.len(), |n| start + n);
        // The colon of an address that follows at once belongs to that one.
        if run[start..end].ends_with(':') && run[end..].starts_with("//") {
            end -= 1;
        }
        let authority = &run[start..end];
        out.push_str(&run[done..start]);
        if last_at < end
            || last_mark.is_some_and(|mark| mark >= start)
            || host_can_be_user_info(before, authority)
        {
            out.push_str("[REDACTED]");
            out.push_str(&run[last_at..]);
            return;
        }
        match authority.rfind('@') {
            Some(at) => {
                out.push_str("[REDACTED]");
                out.push_str(&authority[at..]);
            }
            None => out.push_str(authority),
        }
        done = end;
    }
    out.push_str(&run[done..]);
}

fn shell_escape(s: &str) -> String {
    // Wrap in single quotes, escaping any embedded single quotes via the
    // standard '\'' dance.
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        let mut cut = max;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}…", &s[..cut])
    }
}

// ============================================================================
// Errors
// ============================================================================

/// Errors emitted by [`GitCloneExecutor`].
#[derive(Debug, Error)]
pub enum CloneError {
    /// `git2` / libgit2 returned an error during the operation.
    #[error("git error: {0}")]
    Git(String),

    /// I/O error preparing or writing the target working tree.
    #[error("io error: {0}")]
    Io(String),

    /// Functionality not yet implemented in this wave — deferred to a
    /// later ADR-081 phase.
    #[error("not yet implemented: {0}")]
    NotYetImplemented(&'static str),

    /// The remote refused a push of the named branch as not a fast-forward
    /// (AEGIS ADR-136 G8a).
    #[error("the remote branch '{0}' has commits this run does not have; nothing was pushed")]
    RemoteAhead(String),

    /// The branch to push no longer ends at the commit its person was shown
    /// (AEGIS ADR-151).
    #[error(
        "{}",
        crate::application::tools::builtin_calendar::CHANGED_SINCE_APPROVED
    )]
    ChangedSinceShown,
}

impl CloneError {
    /// The same error with every value in `secrets`, and the user info of any
    /// URL, taken out of its text.
    pub(crate) fn redacted(self, secrets: &[SensitiveString]) -> Self {
        match self {
            Self::Git(m) => Self::Git(redact_git_output(&m, secrets)),
            Self::Io(m) => Self::Io(redact_git_output(&m, secrets)),
            other => other,
        }
    }

    /// The same error as it may be shown for the remote `repo_url`
    /// ([`said_of_remote`]).
    fn of_remote(self, repo_url: &SensitiveUrl) -> Self {
        match self {
            Self::Git(m) => Self::Git(said_of_remote(repo_url, m)),
            Self::Io(m) => Self::Io(said_of_remote(repo_url, m)),
            other => other,
        }
    }
}

impl From<git2::Error> for CloneError {
    fn from(e: git2::Error) -> Self {
        Self::Git(e.message().to_string())
    }
}

impl From<std::io::Error> for CloneError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

// ============================================================================
// Resolved Credential (Keymaster-safe carrier)
// ============================================================================

/// Credential material resolved just-in-time for a single clone / fetch
/// operation, per ADR-081 §Security and ADR-034 (Keymaster Pattern).
///
/// Never serialized, never logged, never returned to the caller. Scoped
/// tightly to the executor's call stack and dropped as soon as the git
/// operation completes.
#[derive(Clone)]
pub enum ResolvedCredential {
    /// HTTPS Personal Access Token. Uses `"x-access-token"` as the
    /// libgit2 username by default (GitHub fine-grained PAT convention).
    /// `username` lets callers override for generic providers.
    HttpsPat {
        username: String,
        token: SensitiveString,
    },
    /// SSH private key material. The executor materialises the key to a
    /// mode-`0600` temp file (libgit2 path, zeroed and removed when the
    /// operation ends) or hands it to the clone step on standard input
    /// (EphemeralCli path, where the step removes its copy when it ends).
    SshKey {
        private_key_pem: SensitiveString,
        passphrase: Option<SensitiveString>,
    },
}

impl ResolvedCredential {
    /// Construct an HTTPS PAT credential with the default GitHub-style
    /// username (`"x-access-token"`).
    pub fn github_pat(token: SensitiveString) -> Self {
        Self::HttpsPat {
            username: "x-access-token".to_string(),
            token,
        }
    }
}

// ============================================================================
// GitCloneExecutor
// ============================================================================

/// Domain service that executes git clone / fetch operations against the
/// bound [`crate::domain::volume::Volume`].
///
/// Injected dependencies:
/// - `secret_manager` — retained for caller-symmetry with ADR-034; the
///   executor itself never resolves secrets directly.
/// - `fsal` — path & policy boundary owned by the application layer; the
///   executor asks its storage for a volume's folder on this host and writes
///   there, but does not authorize.
/// - `cli_engine` — containerised fallback for non-HostPath backends.
pub struct GitCloneExecutor {
    #[allow(dead_code)]
    secret_manager: Arc<SecretsManager>,
    fsal: Arc<AegisFSAL>,
    cli_engine: Option<Arc<EphemeralCliEngine>>,
}

impl GitCloneExecutor {
    pub fn new(
        secret_manager: Arc<SecretsManager>,
        fsal: Arc<AegisFSAL>,
        cli_engine: Option<Arc<EphemeralCliEngine>>,
    ) -> Self {
        Self {
            secret_manager,
            fsal,
            cli_engine,
        }
    }

    /// Select the [`CloneStrategy`] for a [`GitRepoBinding`] backed by
    /// `volume`.
    ///
    /// Routing rules (ADR-081 §Sub-Decision 2):
    /// - `HostPath` volumes → [`CloneStrategy::Libgit2`] (in-process clone).
    /// - `SeaweedFS` / `OpenDal` / `Seal` volumes → [`CloneStrategy::EphemeralCli`]
    ///   — libgit2 cannot write through FUSE + userspace filers safely, so
    ///   we defer to a FUSE-mounted container running the real `git` CLI.
    ///
    /// LFS / submodule / custom-git-config detection is out of scope for
    /// ADR-081 Phase 3 and will be added once ADR-081 Phase 5 wires in
    /// `.gitattributes` post-clone inspection.
    pub fn select_strategy(&self, _binding: &GitRepoBinding, volume: &Volume) -> CloneStrategy {
        match &volume.backend {
            VolumeBackend::HostPath { .. } => CloneStrategy::Libgit2,
            VolumeBackend::SeaweedFS { .. } => CloneStrategy::EphemeralCli {
                reason: "SeaweedFS volume requires FUSE-mounted container".to_string(),
            },
            VolumeBackend::OpenDal { .. } => CloneStrategy::EphemeralCli {
                reason: "OpenDAL volume requires FUSE-mounted container".to_string(),
            },
            VolumeBackend::Seal { .. } => CloneStrategy::EphemeralCli {
                reason: "SEAL remote-node volume requires FUSE-mounted container".to_string(),
            },
        }
    }

    /// The folder on this host that git in process works in for the HostPath
    /// `volume`.
    ///
    /// A volume the node's storage made is recorded by its path in that
    /// storage ([`Volume::node_files_root`]), so the storage says which folder
    /// it is: the one the volume's files are read from. Any other host path
    /// is one of the volume's own and is taken as it is recorded.
    ///
    /// The error is fit to show; its cause is logged.
    pub async fn host_folder(&self, volume: &Volume) -> Result<PathBuf, String> {
        let VolumeBackend::HostPath { path } = &volume.backend else {
            return Err(format!(
                "libgit2 only works on HostPath volumes; volume {} has backend {:?}",
                volume.id, volume.backend
            ));
        };
        let in_storage = volume.node_files_root();
        if path.as_path() != Path::new(&in_storage) {
            return Ok(path.clone());
        }
        self.fsal
            .storage_provider()
            .host_folder(&in_storage)
            .await
            .map_err(|error| {
                warn!(volume_id = %volume.id, %error, "a volume's folder on this host was not found");
                format!("the folder of volume {} is not on this node", volume.id)
            })
    }

    /// Remove what clones into `volume`'s folder on this host left beside it
    /// when their process ended. Another backend has no such folder. A failure
    /// is logged: the next clone removes it too.
    pub(crate) async fn clear_cut_off(&self, volume: &Volume) {
        if !matches!(volume.backend, VolumeBackend::HostPath { .. }) {
            return;
        }
        let Ok(folder) = self.host_folder(volume).await else {
            return;
        };
        let cleared = tokio::task::spawn_blocking(move || clear_cut_off_clones(&folder))
            .await
            .unwrap_or_else(|e| Err(std::io::Error::other(e)));
        if let Err(error) = cleared {
            warn!(volume_id = %volume.id, %error, "what a clone left behind was not removed");
        }
    }

    /// Clone the `binding` into `target_dir` at its [`GitRef`] and return the
    /// HEAD commit SHA on success. The tree is made beside `target_dir` and
    /// moved there whole (`CloneFolder`); a `target_dir` that holds anything
    /// is refused and left as it is.
    ///
    /// - `credential` is `None` for public repos. When `Some`, it is
    ///   passed into libgit2's credentials callback for the duration of
    ///   the clone and dropped immediately afterward.
    /// - `shallow == true` sets `depth = 1` on the fetch of a branch or a tag;
    ///   a commit can be behind every one, so for it all are fetched whole.
    #[instrument(skip(self, binding, credential), fields(binding_id = %binding.id, repo_url = %address_for_log(binding.repo_url.expose())))]
    pub async fn clone_libgit2(
        &self,
        binding: &GitRepoBinding,
        target_dir: &Path,
        credential: Option<ResolvedCredential>,
        shallow: bool,
    ) -> Result<Fetched<String>, CloneError> {
        let (repo_url, credential) = clone_credential(binding.repo_url.expose(), credential);
        let secrets = remote_secrets(&repo_url, credential.as_ref());
        let host_keys = host_keys_for(&repo_url, &binding.ssh_host_keys)
            .map_err(|m| CloneError::Git(m).of_remote(&binding.repo_url))?;
        let target_dir: PathBuf = target_dir.to_path_buf();
        let git_ref = binding.git_ref.clone();
        let sparse = SparseCone::of(binding.sparse_paths.as_deref());

        info!(
            target = %target_dir.display(),
            shallow,
            "cloning git repository (libgit2)"
        );

        let cloned = tokio::task::spawn_blocking(move || -> Result<Fetched<String>, CloneError> {
            blocking_clone(
                &repo_url,
                &target_dir,
                &git_ref,
                &sparse,
                credential,
                host_keys,
                shallow,
            )
        })
        .await
        .map_err(|e| CloneError::Io(format!("clone task panicked: {e}")))?
        .map_err(|e| {
            let error = e.redacted(&secrets).of_remote(&binding.repo_url);
            warn!(%error, "libgit2 clone failed");
            error
        })?;

        debug!(commit_sha = %cloned.answer, "clone completed");
        Ok(cloned)
    }

    /// Clone via the [`EphemeralCliEngine`]. Used for non-HostPath volume
    /// backends. Returns an error when no engine was injected at
    /// construction time.
    #[instrument(skip(self, binding, volume, credential), fields(binding_id = %binding.id, volume_id = %volume.id))]
    pub async fn clone_ephemeral(
        &self,
        binding: &GitRepoBinding,
        volume: &Volume,
        credential: Option<ResolvedCredential>,
        shallow: bool,
    ) -> Result<Fetched<String>, CloneError> {
        self.engine()?
            .clone_into_volume(binding, volume, credential, shallow)
            .await
            .map_err(|e| e.of_remote(&binding.repo_url))
    }

    /// Fetch and check out the binding's ref in its tree on a non-HostPath
    /// `volume`, through a git step. Returns the HEAD SHA.
    #[instrument(skip(self, binding, volume, credential), fields(binding_id = %binding.id, volume_id = %volume.id))]
    pub async fn fetch_ephemeral(
        &self,
        binding: &GitRepoBinding,
        volume: &Volume,
        credential: Option<ResolvedCredential>,
    ) -> Result<Fetched<String>, CloneError> {
        self.engine()?
            .fetch_and_checkout_in_volume(binding, volume, credential)
            .await
            .map_err(|e| e.of_remote(&binding.repo_url))
    }

    /// Check out the run's work branch in the tree on a non-HostPath
    /// `volume` and reset the tree as `tree` says, through one git step
    /// (AEGIS ADR-136 G5a; ADR-141's Update of 2026-10-14, R1).
    #[instrument(skip(self, binding, volume, credential), fields(binding_id = %binding.id, volume_id = %volume.id))]
    pub async fn work_branch_ephemeral(
        &self,
        binding: &GitRepoBinding,
        volume: &Volume,
        branch: &str,
        tree: &RunTreePreparation,
        credential: Option<ResolvedCredential>,
    ) -> Result<WorkBranchCheckout, CloneError> {
        self.engine()?
            .check_out_work_branch_in_volume(binding, volume, branch, tree, credential)
            .await
            .map_err(|e| e.of_remote(&binding.repo_url))
    }

    /// Commit every change of the binding's tree on a non-HostPath `volume`,
    /// through a git step. `None` when there is nothing to commit.
    #[instrument(skip(self, binding, volume, message), fields(binding_id = %binding.id, volume_id = %volume.id))]
    pub async fn commit_ephemeral(
        &self,
        binding: &GitRepoBinding,
        volume: &Volume,
        message: &str,
        author_name: &str,
        author_email: &str,
    ) -> Result<Option<String>, CloneError> {
        let secrets = tree_secrets(binding);
        self.engine()?
            .commit_in_volume(volume, message, author_name, author_email, &secrets)
            .await
            .map_err(|e| e.of_remote(&binding.repo_url))
    }

    /// Push the tree on a non-HostPath `volume` to `origin`, pointed at the
    /// binding's URL, through a git step; with `head`, only while the ref
    /// ends at that commit. Returns the ref pushed.
    #[instrument(skip(self, binding, volume, credential), fields(binding_id = %binding.id, volume_id = %volume.id))]
    pub async fn push_ephemeral(
        &self,
        binding: &GitRepoBinding,
        volume: &Volume,
        ref_name: Option<&str>,
        head: Option<&str>,
        credential: Option<ResolvedCredential>,
    ) -> Result<Reached<String>, CloneError> {
        self.engine()?
            .push_in_volume(binding, volume, ref_name, head, credential)
            .await
            .map_err(|e| e.of_remote(&binding.repo_url))
    }

    /// Land the work branch `branch` of the tree on a non-HostPath `volume`
    /// on the binding's branch `git_ref`, through one git step (AEGIS
    /// ADR-141 F8); with `head`, only while the branch ends at that commit.
    #[instrument(skip(self, binding, volume, credential), fields(binding_id = %binding.id, volume_id = %volume.id))]
    pub async fn land_ephemeral(
        &self,
        binding: &GitRepoBinding,
        volume: &Volume,
        branch: &str,
        git_ref: &str,
        head: Option<&str>,
        credential: Option<ResolvedCredential>,
    ) -> Result<Reached<VolumeLanding>, CloneError> {
        self.engine()?
            .land_in_volume(binding, volume, branch, git_ref, head, credential)
            .await
            .map_err(|e| e.of_remote(&binding.repo_url))
    }

    /// The unified diff of the binding's tree on a non-HostPath `volume`,
    /// through a git step.
    #[instrument(skip(self, binding, volume), fields(binding_id = %binding.id, volume_id = %volume.id, staged))]
    pub async fn diff_ephemeral(
        &self,
        binding: &GitRepoBinding,
        volume: &Volume,
        staged: bool,
    ) -> Result<String, CloneError> {
        self.engine()?
            .diff_in_volume(volume, staged, &tree_secrets(binding))
            .await
            .map_err(|e| e.of_remote(&binding.repo_url))
    }

    /// What a push of the tree on a non-HostPath `volume` would send,
    /// through a git step (AEGIS ADR-151).
    #[instrument(skip(self, binding, volume), fields(binding_id = %binding.id, volume_id = %volume.id))]
    pub async fn commits_to_push_ephemeral(
        &self,
        binding: &GitRepoBinding,
        volume: &Volume,
        ref_name: Option<&str>,
        since: Option<&str>,
    ) -> Result<CommitsToPush, CloneError> {
        self.engine()?
            .commits_to_push_in_volume(binding, volume, ref_name, since)
            .await
            .map_err(|e| e.of_remote(&binding.repo_url))
    }

    /// Whether the binding's tree on a non-HostPath `volume` is clean, and its
    /// HEAD, through a git step (AEGIS ADR-136 G7c).
    #[instrument(skip(self, binding, volume), fields(binding_id = %binding.id, volume_id = %volume.id))]
    pub async fn head_and_status_ephemeral(
        &self,
        binding: &GitRepoBinding,
        volume: &Volume,
    ) -> Result<(bool, String), CloneError> {
        self.engine()?
            .head_and_status_in_volume(volume, &tree_secrets(binding))
            .await
            .map_err(|e| e.of_remote(&binding.repo_url))
    }

    /// The git step engine, or `NotYetImplemented` when none was injected.
    fn engine(&self) -> Result<&EphemeralCliEngine, CloneError> {
        self.cli_engine
            .as_deref()
            .ok_or(CloneError::NotYetImplemented(
                "EphemeralCliEngine not configured; non-HostPath volume backends require it",
            ))
    }

    /// Fetch the bound remote and check out the binding's [`GitRef`].
    ///
    /// Branch refs fast-forward HEAD. Tag refs checkout the tag
    /// commit. Commit refs do a best-effort fetch (so a shallow clone
    /// can reach the commit) before checking out the exact SHA.
    ///
    /// Returns the HEAD SHA after checkout.
    #[instrument(skip(self, binding, credential), fields(binding_id = %binding.id, git_ref = ?binding.git_ref))]
    pub async fn fetch_and_checkout(
        &self,
        binding: &GitRepoBinding,
        target_dir: &Path,
        credential: Option<ResolvedCredential>,
    ) -> Result<Fetched<String>, CloneError> {
        let target_dir: PathBuf = target_dir.to_path_buf();
        let git_ref = binding.git_ref.clone();
        let (repo_url, credential) = clone_credential(binding.repo_url.expose(), credential);
        let secrets = remote_secrets(&repo_url, credential.as_ref());
        let host_keys = host_keys_for(&repo_url, &binding.ssh_host_keys)
            .map_err(|m| CloneError::Git(m).of_remote(&binding.repo_url))?;
        let sparse = SparseCone::of(binding.sparse_paths.as_deref());

        tokio::task::spawn_blocking(move || -> Result<Fetched<String>, CloneError> {
            blocking_fetch_and_checkout(
                &repo_url,
                &target_dir,
                &git_ref,
                &sparse,
                credential,
                host_keys,
            )
        })
        .await
        .map_err(|e| CloneError::Io(format!("fetch task panicked: {e}")))?
        .map_err(|e| e.redacted(&secrets).of_remote(&binding.repo_url))
    }
}

// ============================================================================
// Blocking git2 helpers
// ============================================================================

/// Attach a credentials callback to `callbacks` that honours
/// `credential`, for the server of `url` alone. For SSH keys, delegates to the shared
/// [`attach_ssh_credentials`] helper which materialises the key to a
/// mode-`0600` tempfile and returns a drop-guard that zeroes + removes
/// the file on drop.
fn configure_credentials<'cb>(
    callbacks: &mut RemoteCallbacks<'cb>,
    credential: Option<ResolvedCredential>,
    url: &str,
) -> Result<Option<SshKeyTempFile>, CloneError> {
    let Some(cred) = credential else {
        return Ok(None);
    };
    match cred {
        ResolvedCredential::HttpsPat { username, token } => {
            let server = server_of(url);
            callbacks.credentials(move |asked, _user_from_url, _allowed| {
                only_for(&server, asked)?;
                Cred::userpass_plaintext(&username, token.expose())
            });
            Ok(None)
        }
        ResolvedCredential::SshKey {
            private_key_pem,
            passphrase,
        } => {
            let passphrase_ref = passphrase.as_ref().map(|p| p.expose());
            let guard =
                attach_ssh_credentials(callbacks, private_key_pem.expose(), passphrase_ref)?;
            Ok(Some(guard))
        }
    }
}

/// The part of its repository that a binding's tree holds: with sparse paths
/// what git's cone mode keeps for them, a sparse path `keep` with all under
/// it and the files directly in the root and in each folder above a sparse
/// path; without any, everything (ADR-081 SD5).
///
/// libgit2 has no sparse checkout. Its checkout writes every file, and its
/// status, diff and `add_all` take a file that is missing for a deleted one
/// even where the index marks it as not checked out. So each checkout in
/// process ends with [`Self::narrow`], and whoever reads or stages a tree in
/// process asks [`Self::holds`].
#[derive(Debug, Clone)]
pub(crate) struct SparseCone(Option<Vec<String>>);

impl SparseCone {
    /// The cone of a binding's `sparse_paths`; an empty list is none.
    pub(crate) fn of(sparse_paths: Option<&[String]>) -> Self {
        Self(
            sparse_paths
                .filter(|paths| !paths.is_empty())
                .map(sparse_prefixes),
        )
    }

    /// Whether the file at `path`, from the repository's root, is one the
    /// tree holds.
    pub(crate) fn holds(&self, path: &[u8]) -> bool {
        match &self.0 {
            Some(prefixes) => sparse_file_is_kept(&String::from_utf8_lossy(path), prefixes),
            None => true,
        }
    }

    /// Set git's sparse-checkout settings and write
    /// `.git/info/sparse-checkout` as `git sparse-checkout set --cone` writes
    /// it ([`sparse_cone_patterns`]), so that a `git` run in the tree keeps to
    /// the same folders. For a tree just cloned only: in one that somebody
    /// has worked in, that path can be a link to a file outside the tree.
    fn record(&self, repo: &Repository) -> Result<(), CloneError> {
        let Some(prefixes) = &self.0 else {
            return Ok(());
        };
        let mut cfg = repo.config()?;
        cfg.set_bool("core.sparseCheckout", true)?;
        cfg.set_bool("core.sparseCheckoutCone", true)?;
        let info_dir = repo.path().join("info");
        std::fs::create_dir_all(&info_dir)?;
        std::fs::write(
            info_dir.join("sparse-checkout"),
            sparse_cone_patterns(prefixes),
        )?;
        Ok(())
    }

    /// Take the files of HEAD outside the cone out of the tree, with the
    /// folders that leaves empty, and mark them in the index as not checked
    /// out (skip-worktree), as git's own sparse checkout does. To be called
    /// right after a forced checkout of HEAD. That has put back every file
    /// taken out here and made every folder above one a real folder, so
    /// nothing is removed through a link; and a file HEAD does not name,
    /// somebody's own, stays.
    pub(crate) fn narrow(&self, repo: &Repository) -> Result<(), CloneError> {
        if self.0.is_none() {
            return Ok(());
        }
        let workdir = repo
            .workdir()
            .ok_or_else(|| CloneError::Git("bare repo has no workdir to narrow".to_string()))?;
        let mut outside = Vec::new();
        self.collect_outside(repo, &repo.head()?.peel_to_tree()?, b"", &mut outside)?;

        let mut index = repo.index()?;
        for path in &outside {
            let path = Path::new(OsStr::from_bytes(path));
            remove_with_empty_folders(workdir, path)?;
            if let Some(mut entry) = index.get_path(path, 0) {
                entry.flags_extended |= git2::IndexEntryExtendedFlag::SKIP_WORKTREE.bits();
                index.add(&entry)?;
            }
        }
        index.write()?;
        Ok(())
    }

    /// Add to `outside` the path of each file outside the cone in `tree`,
    /// the folder `folder` of a commit (empty, or ending in `/`).
    fn collect_outside(
        &self,
        repo: &Repository,
        tree: &git2::Tree<'_>,
        folder: &[u8],
        outside: &mut Vec<Vec<u8>>,
    ) -> Result<(), git2::Error> {
        for entry in tree.iter() {
            let mut path = folder.to_vec();
            path.extend_from_slice(entry.name_bytes());
            if entry.kind() == Some(git2::ObjectType::Tree) {
                path.push(b'/');
                self.collect_outside(repo, &repo.find_tree(entry.id())?, &path, outside)?;
            } else if !self.holds(&path) {
                outside.push(path);
            }
        }
        Ok(())
    }
}

/// Remove the file at `path` in `root`, then each folder above it that is
/// left empty. A submodule's folder goes only when it is empty; a file that
/// is not there is no error.
fn remove_with_empty_folders(root: &Path, path: &Path) -> std::io::Result<()> {
    let full = root.join(path);
    match std::fs::symlink_metadata(&full) {
        Ok(found) if found.is_dir() => {
            if std::fs::remove_dir(&full).is_err() {
                return Ok(());
            }
        }
        Ok(_) => std::fs::remove_file(&full)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    for folder in path.ancestors().skip(1) {
        // The last ancestor is the root itself; a folder that still holds
        // something is not removed, and none above it is empty.
        if folder.as_os_str().is_empty() || std::fs::remove_dir(root.join(folder)).is_err() {
            break;
        }
    }
    Ok(())
}

/// The binding's sparse paths without a leading `./` or `/` and a trailing
/// `/`, so comparisons are unambiguous. An empty one includes nothing and is
/// dropped.
fn sparse_prefixes(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .map(|p| p.trim_matches('/').trim_start_matches("./").to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

/// The text of `.git/info/sparse-checkout` for `prefixes`, as `git
/// sparse-checkout set --cone` writes it: the files of the root, then those
/// directly in each folder above a prefix, then each prefix whole. A prefix
/// under another one is part of it and has no line. Bare names are no cone
/// patterns: git reads them as patterns that match at any depth.
fn sparse_cone_patterns(prefixes: &[String]) -> String {
    let mut above = std::collections::BTreeSet::new();
    let mut whole = std::collections::BTreeSet::new();
    for prefix in prefixes {
        if prefixes
            .iter()
            .any(|p| prefix.starts_with(&format!("{p}/")))
        {
            continue;
        }
        whole.insert(prefix.as_str());
        for (at, _) in prefix.match_indices('/') {
            above.insert(&prefix[..at]);
        }
    }

    let mut patterns = String::from("/*\n!/*/\n");
    for folder in above {
        let folder = escape_sparse_pattern(folder);
        patterns.push_str(&format!("/{folder}/\n!/{folder}/*/\n"));
    }
    for prefix in whole {
        patterns.push_str(&format!("/{}/\n", escape_sparse_pattern(prefix)));
    }
    patterns
}

/// `path` with a backslash before each character that means something in a
/// pattern, as git escapes a cone pattern.
fn escape_sparse_pattern(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    for c in path.chars() {
        if matches!(c, '*' | '?' | '[' | '\\') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// A file at `rel` is kept as git's cone mode keeps it: it is a sparse path
/// or under one, or it sits directly in the repository's root or in a folder
/// above a sparse path.
fn sparse_file_is_kept(rel: &str, prefixes: &[String]) -> bool {
    let Some((folder, _)) = rel.rsplit_once('/') else {
        return true;
    };
    prefixes.iter().any(|p| {
        rel == p || rel.starts_with(&format!("{p}/")) || p.starts_with(&format!("{folder}/"))
    })
}

/// Return `true` if `repo_url` resolves to libgit2's local transport.
///
/// libgit2 uses its local transport for `file://` URLs and for paths that
/// don't carry a transport scheme (bare filesystem paths). The local
/// transport does not implement the shallow-fetch extension and will
/// abort any fetch that requests `depth != 0`.
fn is_local_transport(repo_url: &str) -> bool {
    // Explicit `file://` scheme.
    if repo_url.starts_with("file://") {
        return true;
    }
    // Any URL with a recognised non-local scheme is remote. Anything else
    // (a bare filesystem path like `/srv/repos/foo.git` or `./foo.git`)
    // is handled by libgit2's local transport.
    let scheme_end = repo_url.find("://");
    match scheme_end {
        Some(_) => false,
        None => {
            // SCP-style `user@host:path` is an SSH remote, not local.
            !is_scp_like(repo_url)
        }
    }
}

/// Detect SCP-style SSH URLs like `git@github.com:owner/repo.git`.
///
/// Rule: a `:` appears before the first `/`, and there's a non-empty
/// segment before the `:`. Absolute paths (`:` never present, or present
/// only after `/`) are excluded.
fn is_scp_like(repo_url: &str) -> bool {
    let first_slash = repo_url.find('/');
    let first_colon = repo_url.find(':');
    match (first_colon, first_slash) {
        (Some(c), Some(s)) => c < s && c > 0,
        (Some(c), None) => c > 0,
        _ => false,
    }
}

/// Run the libgit2 clone on the calling (blocking) thread. The tree is left
/// on the branch when `git_ref` is one or nobody named a ref, as the git step's
/// clone leaves it.
fn blocking_clone(
    repo_url: &str,
    target_dir: &Path,
    git_ref: &GitRef,
    sparse: &SparseCone,
    credential: Option<ResolvedCredential>,
    host_keys: Option<Vec<SshHostKey>>,
    shallow: bool,
) -> Result<Fetched<String>, CloneError> {
    // Ensure parent exists.
    if let Some(parent) = target_dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let (made, cloned) = make_tree(
        repo_url, target_dir, git_ref, sparse, credential, host_keys, shallow,
    )?;
    let on_branch = match git_ref {
        GitRef::Branch(name) => Some(name.as_str()),
        GitRef::DefaultBranch {} => cloned.default_branch.as_deref(),
        GitRef::Tag(_) | GitRef::Commit(_) => None,
    };
    if let Some(name) = on_branch {
        put_on_branch(&open_tree(made.path())?, name)?;
    }
    made.become_tree(target_dir)?;
    Ok(cloned)
}

/// Make the tree of a `target_dir` that holds nothing, at `git_ref`, in a
/// [`CloneFolder`] that the caller moves into place.
fn make_tree(
    repo_url: &str,
    target_dir: &Path,
    git_ref: &GitRef,
    sparse: &SparseCone,
    credential: Option<ResolvedCredential>,
    host_keys: Option<Vec<SshHostKey>>,
    shallow: bool,
) -> Result<(CloneFolder, Fetched<String>), CloneError> {
    let made = CloneFolder::beside(target_dir)?;
    sparse.record(&Repository::init(made.path())?)?;
    let fetched = fetch_into_tree(
        repo_url,
        made.path(),
        git_ref,
        sparse,
        credential,
        host_keys,
        shallow,
    )?;
    Ok((made, fetched))
}

/// Put `repo`, whose HEAD is detached at the remote's branch `name`, on a
/// branch of that name that follows the remote's. No file changes.
fn put_on_branch(repo: &Repository, name: &str) -> Result<(), git2::Error> {
    let commit = repo.head()?.peel_to_commit()?;
    let mut branch = repo.branch(name, &commit, true)?;
    branch.set_upstream(Some(&format!("origin/{name}")))?;
    repo.set_head(&format!("refs/heads/{name}"))
}

/// Point the tree's `origin` at `url`, the repository's URL without user
/// info. A tree cloned with the user info in the URL (before it was taken off)
/// loses it from `.git/config` here.
fn point_origin_at(repo: &Repository, url: &str) -> Result<(), git2::Error> {
    match repo.find_remote("origin") {
        // `url()` fails only on a URL that is not UTF-8; that one is rewritten.
        Ok(r) => {
            if r.url().ok() != Some(url) {
                drop(r);
                repo.remote_set_url("origin", url)?;
            }
        }
        Err(_) => {
            repo.remote("origin", url)?;
        }
    }
    Ok(())
}

/// Take any user info off the URL of the tree's remote `name`, leaving the
/// remote where it points. A tree cloned before user info was taken off
/// the URL loses it from `.git/config` here.
pub(crate) fn strip_remote_user_info(repo: &Repository, name: &str) -> Result<(), git2::Error> {
    let url = match repo.find_remote(name) {
        Ok(r) => match r.url() {
            Ok(u) => u.to_string(),
            Err(_) => return Ok(()),
        },
        Err(_) => return Ok(()),
    };
    let (clean, user_info) = split_repo_url(&url);
    if user_info.is_some() {
        repo.remote_set_url(name, &clean)?;
    }
    Ok(())
}

/// Run libgit2 fetch + checkout on the calling (blocking) thread. A folder
/// with nothing in it, as a clone that failed or was cut off leaves it, gets
/// its tree made anew, as the git step makes it (`sync_step`).
fn blocking_fetch_and_checkout(
    repo_url: &str,
    target_dir: &Path,
    git_ref: &GitRef,
    sparse: &SparseCone,
    credential: Option<ResolvedCredential>,
    host_keys: Option<Vec<SshHostKey>>,
) -> Result<Fetched<String>, CloneError> {
    if !is_not_made_yet(target_dir)? {
        return fetch_into_tree(
            repo_url, target_dir, git_ref, sparse, credential, host_keys, false,
        );
    }
    let (made, fetched) = make_tree(
        repo_url, target_dir, git_ref, sparse, credential, host_keys, false,
    )?;
    made.become_tree(target_dir)?;
    Ok(fetched)
}

/// Fetch `git_ref` into the tree at `target_dir` and check it out, HEAD
/// detached at it.
fn fetch_into_tree(
    repo_url: &str,
    target_dir: &Path,
    git_ref: &GitRef,
    sparse: &SparseCone,
    credential: Option<ResolvedCredential>,
    host_keys: Option<Vec<SshHostKey>>,
    shallow: bool,
) -> Result<Fetched<String>, CloneError> {
    let Fetched {
        answer: target_oid,
        remote_used,
        default_branch,
    } = fetch_from_own(
        repo_url, target_dir, git_ref, credential, host_keys, shallow,
    )?;

    // The credential is gone: the tree and its settings from here on.
    let repo = open_tree(target_dir)?;
    point_origin_at(&repo, repo_url)?;
    repo.set_head_detached(target_oid)?;
    repo.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))?;
    sparse.narrow(&repo)?;

    Ok(Fetched {
        answer: target_oid.to_string(),
        remote_used,
        default_branch,
    })
}

/// The branch `found` names, unless it is none a tree can be put on.
fn branch_found(found: Result<git2::Buf, git2::Error>) -> Option<String> {
    let found = found.ok()?;
    let name = std::str::from_utf8(&found)
        .ok()?
        .strip_prefix("refs/heads/")?;
    is_branch_name(name).then(|| name.to_string())
}

/// Ask the remote of `own` for its default branch, in a connection of its
/// own, before anything is fetched.
fn ask_default_branch(
    own: &OwnRepository,
    repo: &Repository,
    repo_url: &str,
    credential: Option<ResolvedCredential>,
    host_keys: Option<Vec<SshHostKey>>,
) -> Result<Option<String>, CloneError> {
    let mut callbacks = RemoteCallbacks::new();
    if let Some(keys) = host_keys {
        check_ssh_host_key(&mut callbacks, keys);
    }
    let _ssh_guard = configure_credentials(&mut callbacks, credential, repo_url)?;
    let mut remote = own.remote(repo)?;
    let connection = remote.connect_auth(git2::Direction::Fetch, Some(callbacks), None)?;
    let found = branch_found(connection.default_branch());
    Ok(found)
}

/// Fetch `git_ref` from `repo_url` into the tree's objects and refs, from a
/// repository of the call's own ([`OwnRepository`]), and answer the commit it
/// names. With `shallow`, only the last commit of a branch or a tag. For a ref
/// nobody named, that is the remote's default branch.
fn fetch_from_own(
    repo_url: &str,
    target_dir: &Path,
    git_ref: &GitRef,
    credential: Option<ResolvedCredential>,
    host_keys: Option<Vec<SshHostKey>>,
    shallow: bool,
) -> Result<Fetched<Oid>, CloneError> {
    let own = OwnRepository::beside(target_dir, repo_url)?;
    let repo = own.open()?;

    let mut default_branch = None;
    let asked;
    let git_ref = match git_ref {
        GitRef::DefaultBranch {} => {
            let name =
                ask_default_branch(&own, &repo, repo_url, credential.clone(), host_keys.clone())?
                    .ok_or_else(|| CloneError::Git(NO_DEFAULT_BRANCH.to_string()))?;
            default_branch = Some(name.clone());
            asked = GitRef::Branch(name);
            &asked
        }
        named => named,
    };

    let mut callbacks = RemoteCallbacks::new();
    if let Some(keys) = host_keys {
        check_ssh_host_key(&mut callbacks, keys);
    }
    let _ssh_guard = configure_credentials(&mut callbacks, credential, repo_url)?;
    let mut fetch_opts = FetchOptions::new();
    fetch_opts.remote_callbacks(callbacks);
    // A commit can be behind every branch and tag, where a fetch of their
    // last commits alone does not reach it. libgit2's local transport
    // (`file://` and bare filesystem paths) refuses a shallow fetch; the
    // service admits no such URL, but tests clone from one.
    if !is_local_transport(repo_url) {
        match git_ref {
            // The rest of a history an earlier fetch cut: libgit2 reads this
            // depth as no limit.
            GitRef::Commit(_) if repo.is_shallow() => {
                fetch_opts.depth(i32::MAX);
            }
            GitRef::Branch(_) | GitRef::Tag(_) if shallow => {
                fetch_opts.depth(1);
            }
            _ => {}
        }
    }

    let mut remote = own.remote(&repo)?;

    let refspecs: Vec<String> = match git_ref {
        GitRef::Branch(name) => vec![format!("+refs/heads/{name}:refs/remotes/origin/{name}")],
        GitRef::Tag(name) => vec![format!("+refs/tags/{name}:refs/tags/{name}")],
        GitRef::Commit(_) => vec![
            "+refs/heads/*:refs/remotes/origin/*".to_string(),
            "+refs/tags/*:refs/tags/*".to_string(),
        ],
        GitRef::DefaultBranch {} => return Err(CloneError::Git(NO_DEFAULT_BRANCH.to_string())),
    };

    // For commit pins, skip the fetch if the commit is already present.
    let skip_fetch = if let GitRef::Commit(sha) = git_ref {
        Oid::from_str(sha)
            .map_err(|e| CloneError::Git(format!("invalid commit sha {sha}: {e}")))?;
        repo.find_commit_by_prefix(sha).is_ok()
    } else {
        false
    };

    let mut remote_used = None;
    if !skip_fetch {
        let refspec_refs: Vec<&str> = refspecs.iter().map(String::as_str).collect();
        remote.fetch(&refspec_refs, Some(&mut fetch_opts), None)?;
        own.keep_shallow()?;
        remote_used = address_used(&remote);
        // What the remote listed when the fetch connected stays readable.
        if default_branch.is_none() && matches!(git_ref, GitRef::Branch(_)) {
            default_branch = branch_found(remote.default_branch());
        }
    }

    // The fetch itself says nothing of a ref the remote does not have.
    let (found, wanted) = match git_ref {
        GitRef::Branch(name) => (
            repo.find_reference(&format!("refs/remotes/origin/{name}"))
                .and_then(|r| r.peel_to_commit()),
            format!("branch named {name}"),
        ),
        GitRef::Tag(name) => (
            repo.find_reference(&format!("refs/tags/{name}"))
                .and_then(|r| r.peel_to_commit()),
            format!("tag named {name}"),
        ),
        // Named whole or by its first characters.
        GitRef::Commit(sha) => (repo.find_commit_by_prefix(sha), format!("commit {sha}")),
        GitRef::DefaultBranch {} => return Err(CloneError::Git(NO_DEFAULT_BRANCH.to_string())),
    };
    let commit = found.map_err(|e| match e.code() {
        git2::ErrorCode::NotFound => CloneError::Git(format!("the repository has no {wanted}")),
        _ => CloneError::from(e),
    })?;

    Ok(Fetched {
        answer: commit.id(),
        remote_used,
        default_branch,
    })
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_pat_default_username() {
        let cred = ResolvedCredential::github_pat(SensitiveString::new("abc123"));
        match cred {
            ResolvedCredential::HttpsPat { username, .. } => {
                assert_eq!(username, "x-access-token");
            }
            _ => panic!("expected HttpsPat variant"),
        }
    }

    /// DIFF shows new files: before the working-tree diff, the step marks
    /// every untracked file that is not ignored as intent to add, keeping
    /// deletions out of the index, so a new file reads as an addition. Run
    /// `e946aeab`'s DIFF left out the eight test files TEST wrote. The staged
    /// variant is unchanged.
    #[test]
    fn diff_step_marks_untracked_files_intent_to_add_before_the_diff() {
        let paths = EphemeralCliPaths::default();
        let script = diff_step(&paths, false).script;
        let intent = script
            .find("g add --intent-to-add --ignore-removal .\n")
            .unwrap_or_else(|| {
                panic!("the diff step must mark untracked files intent to add:\n{script}")
            });
        let diff = script
            .find("g diff --no-color --no-ext-diff --no-textconv\n")
            .expect("the working-tree diff");
        assert!(
            intent < diff,
            "the intent to add must come before the diff:\n{script}"
        );

        let staged = diff_step(&paths, true).script;
        assert!(
            !staged.contains("intent-to-add"),
            "the staged diff is unchanged:\n{staged}"
        );
        assert!(staged.contains("g diff --no-color --no-ext-diff --no-textconv --cached\n"));
    }

    #[test]
    fn shell_escape_quotes_single_quotes() {
        assert_eq!(shell_escape("a'b"), "'a'\\''b'");
        assert_eq!(shell_escape("abc"), "'abc'");
    }

    /// User info in the repository URL is taken off the URL git is given and
    /// becomes the credential, percent-decoded, in both HTTPS forms. A URL
    /// with none, and an SSH URL, are returned as they are.
    #[test]
    fn repository_url_user_info_is_taken_off_and_becomes_the_credential() {
        let (url, cred) = split_repo_url("https://x-access-token:Mk7%40tok@github.com/o/r.git");
        assert_eq!(url, "https://github.com/o/r.git");
        match cred {
            Some(ResolvedCredential::HttpsPat { username, token }) => {
                assert_eq!(username, "x-access-token");
                assert_eq!(token.expose(), "Mk7@tok");
            }
            _ => panic!("the URL's user info did not become the credential"),
        }
        let (url, cred) = split_repo_url("https://Mk7tokenasuser@github.com/o/r.git");
        assert_eq!(url, "https://github.com/o/r.git");
        match cred {
            Some(ResolvedCredential::HttpsPat { username, token }) => {
                assert_eq!(username, "Mk7tokenasuser");
                assert_eq!(token.expose(), "");
            }
            _ => panic!("a token carried as the user name did not become the credential"),
        }
        for plain in ["https://github.com/o/r.git", "git@github.com:o/r.git"] {
            let (url, cred) = split_repo_url(plain);
            assert_eq!(url, plain);
            assert!(cred.is_none());
        }
    }

    /// A credential the binding names wins over user info in its URL, which
    /// is still taken off the URL.
    #[test]
    fn a_named_credential_wins_over_url_user_info() {
        let (url, cred) = clone_credential(
            "https://u:from-url@github.com/o/r.git",
            ResolvedCredential::github_pat(SensitiveString::new("named")).into(),
        );
        assert_eq!(url, "https://github.com/o/r.git");
        match cred {
            Some(ResolvedCredential::HttpsPat { token, .. }) => {
                assert_eq!(token.expose(), "named")
            }
            _ => panic!("the named credential was not used"),
        }
    }

    /// Text from git loses every credential value and the user info of any
    /// URL in it, a key line by line as well as whole.
    #[test]
    fn redact_git_output_removes_credentials_and_url_user_info() {
        let secrets = credential_secrets(Some(&ResolvedCredential::HttpsPat {
            username: "Mk7-user-marker".to_string(),
            token: SensitiveString::new("Mk7-token-marker"),
        }));
        let out = redact_git_output(
            "fatal: could not read from 'https://a:b@host/r.git': Mk7-token-marker for Mk7-user-marker\n\
             see ssh://git:pw@host:22/x and http://host/plain",
            &secrets,
        );
        assert!(!out.contains("Mk7-"), "a credential value survived: {out}");
        assert!(
            !out.contains("a:b@") && !out.contains("git:pw@"),
            "user info survived: {out}"
        );
        assert!(out.contains("https://[REDACTED]@host/r.git"));
        assert!(out.contains("http://host/plain"));

        let key = "-----BEGIN OPENSSH PRIVATE KEY-----\nMk7keyline1abcdef\nMk7keyline2abcdef\n-----END OPENSSH PRIVATE KEY-----\n";
        let secrets = credential_secrets(Some(&ResolvedCredential::SshKey {
            private_key_pem: SensitiveString::new(key),
            passphrase: None,
        }));
        let out = redact_git_output("load failed: Mk7keyline2abcdef", &secrets);
        assert!(!out.contains("Mk7keyline"), "a key line survived: {out}");
    }

    /// The clone command names the repository URL without its user info, in
    /// each credential arm, and never holds the credential.
    #[test]
    fn clone_command_names_the_repository_url_without_user_info() {
        use crate::domain::tenant::TenantId;
        let binding = GitRepoBinding::new(
            TenantId::system(),
            None,
            "https://x-access-token:Mk7-url-marker@github.com/owner/repo.git".to_string(),
            GitRef::Branch("main".to_string()),
            None,
            VolumeId::new(),
            "clone-url".to_string(),
            CloneStrategy::EphemeralCli {
                reason: "test".to_string(),
            },
            false,
            None,
            None,
            None,
        );
        let arms: [(&str, Option<ResolvedCredential>); 3] = [
            (
                "https token",
                Some(ResolvedCredential::github_pat(SensitiveString::new(
                    "Mk7-pat-marker",
                ))),
            ),
            (
                "ssh key",
                Some(ResolvedCredential::SshKey {
                    private_key_pem: SensitiveString::new("Mk7-key-marker"),
                    passphrase: None,
                }),
            ),
            ("no credential", None),
        ];
        for (arm, credential) in arms {
            let (url, credential) = clone_credential(binding.repo_url.expose(), credential);
            let step = sync_step(
                &EphemeralCliPaths::default(),
                &binding.git_ref,
                None,
                &url,
                credential.as_ref(),
                true,
                true,
                None,
                CHECKOUT_BATCH,
            )
            .unwrap();
            assert!(
                step.script
                    .contains("g remote set-url origin 'https://github.com/owner/repo.git'"),
                "{arm}: the clone command does not name the URL without user info:\n{}",
                step.script
            );
            assert!(
                !step.script.contains("Mk7-"),
                "{arm}: the clone command holds the credential"
            );
        }
    }

    // -----------------------------------------------------------------
    // Regression: libgit2's local transport rejects shallow fetches.
    //
    // `fetch_from_own` must NOT set `depth(1)` on a `file://` URL or a
    // bare filesystem path, otherwise libgit2 aborts with
    // `"shallow fetch is not supported by the local transport"` and the
    // integration tests in `tests/git_clone_executor_tests.rs` fail.
    // These tests pin the classifier so the depth-suppression branch is
    // guarded going forward.
    // -----------------------------------------------------------------

    #[test]
    fn is_local_transport_accepts_file_scheme() {
        assert!(is_local_transport("file:///srv/repos/foo.git"));
        assert!(is_local_transport("file:///tmp/x"));
    }

    #[test]
    fn is_local_transport_accepts_bare_filesystem_paths() {
        assert!(is_local_transport("/srv/repos/foo.git"));
        assert!(is_local_transport("./foo.git"));
        assert!(is_local_transport("foo.git"));
    }

    #[test]
    fn is_local_transport_rejects_https() {
        assert!(!is_local_transport("https://github.com/owner/repo.git"));
        assert!(!is_local_transport(
            "https://x-access-token:pat@github.com/o/r.git"
        ));
    }

    #[test]
    fn is_local_transport_rejects_ssh_schemes() {
        assert!(!is_local_transport("ssh://git@github.com/owner/repo.git"));
        assert!(!is_local_transport("git://github.com/owner/repo.git"));
    }

    #[test]
    fn is_local_transport_rejects_scp_style_ssh() {
        assert!(!is_local_transport("git@github.com:owner/repo.git"));
        assert!(!is_local_transport("user@host.example:path/to/repo"));
    }

    // -----------------------------------------------------------------
    // Which files a sparse tree holds. That a clone, a refresh and a work
    // branch keep to them, and a commit too, is tested on whole trees:
    // `sparse_checkout_prunes_working_tree` in
    // `tests/git_clone_executor_tests.rs` and the sparse tests of
    // `tests/run_repositories_tests.rs`.
    // -----------------------------------------------------------------

    #[test]
    fn sparse_file_is_kept_exact_match() {
        let prefixes = vec!["keep/a.txt".to_string()];
        assert!(sparse_file_is_kept("keep/a.txt", &prefixes));
    }

    #[test]
    fn sparse_file_is_kept_under_prefix() {
        let prefixes = vec!["keep".to_string()];
        assert!(sparse_file_is_kept("keep/a.txt", &prefixes));
        assert!(sparse_file_is_kept("keep/nested/b.txt", &prefixes));
    }

    #[test]
    fn sparse_file_not_kept_outside_prefix() {
        let prefixes = vec!["keep".to_string()];
        assert!(!sparse_file_is_kept("prune/b.txt", &prefixes));
        assert!(!sparse_file_is_kept("keepsake/x.txt", &prefixes));
    }

    /// Cone mode keeps the files directly in the repository's root and in
    /// each folder above a sparse path, and no other file beside them.
    #[test]
    fn sparse_file_kept_directly_in_the_root_and_in_an_ancestor() {
        let prefixes = vec!["src/app".to_string()];
        assert!(sparse_file_is_kept("top.txt", &prefixes));
        assert!(sparse_file_is_kept("src/mod.txt", &prefixes));
        assert!(!sparse_file_is_kept("src/other/x.txt", &prefixes));
        assert!(!sparse_file_is_kept("docs/x.txt", &prefixes));
    }

    /// No sparse paths, and an empty list of them, are the whole tree.
    #[test]
    fn a_tree_without_sparse_paths_holds_every_file() {
        assert!(SparseCone::of(None).holds(b"docs/x.txt"));
        assert!(SparseCone::of(Some(&[])).holds(b"docs/x.txt"));
        assert!(!SparseCone::of(Some(&["src".to_string()])).holds(b"docs/x.txt"));
    }

    #[test]
    fn sparse_cone_patterns_are_those_git_writes() {
        let patterns = |paths: &[&str]| {
            let paths: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
            sparse_cone_patterns(&sparse_prefixes(&paths))
        };
        assert_eq!(patterns(&["./keep/"]), "/*\n!/*/\n/keep/\n");
        assert_eq!(
            patterns(&["src/app/ui", "docs"]),
            "/*\n!/*/\n/src/\n!/src/*/\n/src/app/\n!/src/app/*/\n/docs/\n/src/app/ui/\n"
        );
        assert_eq!(patterns(&["src/app", "src"]), "/*\n!/*/\n/src/\n");
        assert_eq!(patterns(&["odd[1]"]), "/*\n!/*/\n/odd\\[1]/\n");
    }

    /// A file goes with the folders it leaves empty, and no other.
    #[test]
    fn a_removed_file_takes_only_its_empty_folders_along() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("a/b/c")).unwrap();
        std::fs::write(root.join("a/b/c/x.txt"), b"x").unwrap();
        std::fs::write(root.join("a/own.txt"), b"own").unwrap();

        remove_with_empty_folders(root, Path::new("a/b/c/x.txt")).unwrap();
        assert!(!root.join("a/b").exists(), "an empty folder stayed");
        assert!(root.join("a/own.txt").exists(), "another file was removed");
        remove_with_empty_folders(root, Path::new("a/b/c/x.txt"))
            .expect("a file that is not there is no error");
    }
}

// ============================================================================
// Tests: where a clone's credential goes
// ============================================================================

/// Every test here makes a marker credential of its own and then looks for it,
/// or any run of 8 of its characters, everywhere it must not be: the step's
/// configuration (command, entrypoint, environment, name; one `Debug` print
/// covers them all), the host's process table while the step runs, the error
/// a failed clone returns, and every file of the cloned tree, `.git` included.
/// The servers are real git servers on the loopback interface that demand the
/// password (`git_test_server`).
#[cfg(test)]
mod credential_tests {
    use super::*;
    use crate::application::git_test_server::{
        container_engine, container_runner, files_holding, holds_any_part_of, marker,
        GitTestServer, HostShellRunner, ProcessWatch, SshTestServer,
    };
    use crate::domain::git_host_keys::SshHostKey;
    use crate::domain::runtime::{ContainerStepResult, ContainerStepRunner};
    use crate::domain::tenant::TenantId;
    use crate::domain::volume::{FilerEndpoint, StorageClass, VolumeOwnership};
    use std::sync::Mutex;

    const USER: &str = "aegis-test-user";

    fn seaweed_volume() -> Volume {
        Volume::new(
            "clone-credential".to_string(),
            TenantId::system(),
            StorageClass::ephemeral_hours(1),
            VolumeBackend::SeaweedFS {
                filer_endpoint: FilerEndpoint::new("http://filer:8888").unwrap(),
                remote_path: "/aegis/seaweedfs/test".to_string(),
            },
            1024 * 1024,
            VolumeOwnership::persistent("clone-credential"),
        )
        .unwrap()
    }

    /// A host key for the SSH remotes of these tests that no server
    /// presents. The private half was discarded when it was made.
    const EXAMPLE_HOST_KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILLVgzw/nXIVlhnSJ6bOJHA+tbKKmPAvtpuRyFvqJnQ6";

    /// A binding of `url`; an SSH remote is given [`EXAMPLE_HOST_KEY`].
    fn binding(url: &str, volume: &Volume, strategy: CloneStrategy) -> GitRepoBinding {
        let keys = match crate::domain::git_host_keys::ssh_remote(url) {
            Some(_) => vec![SshHostKey::parse(EXAMPLE_HOST_KEY).unwrap()],
            None => vec![],
        };
        GitRepoBinding::new(
            TenantId::system(),
            None,
            url.to_string(),
            GitRef::Branch("main".to_string()),
            None,
            volume.id,
            "clone-credential".to_string(),
            strategy,
            false,
            None,
            None,
            None,
        )
        .with_ssh_host_keys(keys)
    }

    fn ephemeral() -> CloneStrategy {
        CloneStrategy::EphemeralCli {
            reason: "test".to_string(),
        }
    }

    fn pat(token: &str) -> Option<ResolvedCredential> {
        Some(ResolvedCredential::HttpsPat {
            username: USER.to_string(),
            token: SensitiveString::new(token),
        })
    }

    /// `http://user:password@host/...` from a URL that has none.
    fn with_user_info(url: &str, password: &str) -> String {
        url.replacen("http://", &format!("http://{USER}:{password}@"), 1)
    }

    fn stdin_of(cfg: &ContainerStepConfig) -> String {
        cfg.stdin
            .as_ref()
            .map(|b| String::from_utf8_lossy(b.expose()).to_string())
            .unwrap_or_default()
    }

    struct CapturingRunner {
        captured: Mutex<Option<ContainerStepConfig>>,
    }

    #[async_trait::async_trait]
    impl ContainerStepRunner for CapturingRunner {
        async fn run_step(
            &self,
            config: ContainerStepConfig,
        ) -> Result<ContainerStepResult, ContainerStepError> {
            *self.captured.lock().unwrap() = Some(config);
            Ok(ContainerStepResult {
                exit_code: 0,
                stdout: format!("{}\n", "a".repeat(40)),
                stderr: String::new(),
                duration_ms: 1,
                collected: Vec::new(),
            })
        }
    }

    /// A step that prints `0` as the address of its remote.
    struct NamesItsRemote(&'static str);

    #[async_trait::async_trait]
    impl ContainerStepRunner for NamesItsRemote {
        async fn run_step(
            &self,
            _: ContainerStepConfig,
        ) -> Result<ContainerStepResult, ContainerStepError> {
            Ok(ContainerStepResult {
                exit_code: 0,
                stdout: format!("{}\n", "a".repeat(40)),
                stderr: format!("{REMOTE_LINE}{}\n", self.0),
                duration_ms: 1,
                collected: Vec::new(),
            })
        }
    }

    /// The address a step used is named whole, also where the credential's
    /// user name is a word of it. User info in it is left out.
    #[tokio::test]
    async fn a_steps_address_is_whole_where_the_user_name_is_a_word_of_it() {
        const ADDRESS: &str = "https://github.com/owner/repo.git";
        for username in ["git", "owner"] {
            for printed in [ADDRESS, "https://owner:mark-1@github.com/owner/repo.git"] {
                let engine = EphemeralCliEngine::new(
                    Arc::new(NamesItsRemote(printed)),
                    Arc::new(NfsVolumeRegistry::new()),
                );
                let volume = seaweed_volume();
                let cloned = engine
                    .clone_into_volume(
                        &binding(ADDRESS, &volume, ephemeral()),
                        &volume,
                        Some(ResolvedCredential::HttpsPat {
                            username: username.to_string(),
                            token: SensitiveString::new("mark-1"),
                        }),
                        false,
                    )
                    .await
                    .expect("the step answers");
                assert_eq!(
                    cloned.remote_used,
                    Some(RedactedUrl::new(ADDRESS)),
                    "the user name {username}, the address {printed}"
                );
            }
        }
    }

    /// `storage-faults`, 2026-12-12: a git step's container ran on past its
    /// 30-minute timeout once nothing in the orchestrator was left to stop
    /// it. Its process is bounded inside its container too: killed a margin
    /// after the step's timeout, whatever becomes of the process that
    /// started it.
    #[tokio::test]
    async fn a_git_steps_process_is_killed_inside_its_container_after_its_timeout() {
        let registry = Arc::new(NfsVolumeRegistry::new());
        let runner = Arc::new(CapturingRunner {
            captured: Mutex::new(None),
        });
        let engine = EphemeralCliEngine::new(runner.clone(), registry);
        engine
            .commit_in_volume(&seaweed_volume(), "m", "A", "a@example.invalid", &[])
            .await
            .expect("the captured step answers");
        let cfg = runner.captured.lock().unwrap().clone().expect("a step ran");
        let entrypoint = cfg.entrypoint.expect("the step names its entrypoint");
        let kill_after = super::GIT_STEP_KILL_AFTER.as_secs();
        assert_eq!(
            entrypoint,
            [
                "sh".to_string(),
                "-c".to_string(),
                format!("timeout -s KILL {kill_after} sh -c \"$1\"; exit $?"),
                "git-step".to_string(),
            ],
            "the step's process is not bounded inside its container"
        );
        assert!(
            super::GIT_STEP_KILL_AFTER > super::GIT_STEP_TIMEOUT,
            "the step's own kill comes before the runner's timeout"
        );
        assert_eq!(
            cfg.resources.and_then(|r| r.timeout),
            Some(super::GIT_STEP_TIMEOUT)
        );
    }

    /// The entrypoint a git step runs under kills its process at its
    /// deadline in the step's own image, with no runner timeout to do it.
    /// Needs a container engine (see `container_engine`).
    #[tokio::test]
    async fn the_git_step_entrypoint_kills_its_process_at_the_deadline_in_the_step_image() {
        use crate::domain::workflow::StateName;
        use crate::infrastructure::event_bus::EventBus;

        let test = "the_git_step_entrypoint_kills_its_process_at_the_deadline_in_the_step_image";
        let Some(docker) = container_engine(test).await else {
            return;
        };
        let runner = container_runner(docker, Arc::new(EventBus::new(16)));
        let config = ContainerStepConfig {
            name: "deadline".to_string(),
            // The pipeline builds this image and tags it before the tests,
            // so the deadline proof does not pull Alpine from the public
            // registry (that pull is what `toomanyrequests` fails).
            image: super::EphemeralCliEngine::DEFAULT_IMAGE.to_string(),
            image_pull_policy: ImagePullPolicy::IfNotPresent,
            entrypoint: Some(super::git_step_entrypoint(std::time::Duration::from_secs(
                2,
            ))),
            command: vec!["sleep 120".to_string()],
            stdin: None,
            env: std::collections::HashMap::new(),
            workdir: None,
            volumes: vec![],
            resources: None,
            registry_credentials: None,
            tenant_id: None,
            execution_id: ExecutionId::new(),
            state_name: StateName::new("DEADLINE").unwrap(),
            read_only_root_filesystem: true,
            run_as_user: None,
            network_mode: None,
            run_endpoint: None,
            workflow_execution_id: None,
            files: Vec::new(),
            restore: Vec::new(),
            collect: Vec::new(),
            output: KeptOutput::beginning(),
        };
        let started = std::time::Instant::now();
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(60), runner.run_step(config))
                .await
                .expect("the step ran on a minute past its 2 s deadline")
                .expect("the step ran");
        assert_ne!(result.exit_code, 0, "the step's process was not killed");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "the step's process ran {} s past its 2 s deadline",
            started.elapsed().as_secs()
        );
    }

    /// AEGIS ADR-136 G5e: a git step on a volume a run has mounted puts the
    /// run's registration back when it ends; on a volume nobody had
    /// registered it leaves none.
    #[tokio::test]
    async fn a_git_step_puts_back_the_registration_it_found() {
        let registry = Arc::new(NfsVolumeRegistry::new());
        let runner = Arc::new(CapturingRunner {
            captured: Mutex::new(None),
        });
        let engine = EphemeralCliEngine::new(runner, registry.clone());
        let volume = seaweed_volume();
        let run = ExecutionId::new();
        registry.register(VolumeRegistration {
            volume_id: volume.id,
            execution_id: run,
            workflow_execution_id: None,
            run_repository: None,
            container_uid: 1000,
            container_gid: 1000,
            policy: FsalAccessPolicy::default(),
            mount_point: PathBuf::from("/workspace/app"),
            remote_path: "/aegis/seaweedfs/app/repo".to_string(),
        });
        engine
            .commit_in_volume(&volume, "m", "A", "a@example.invalid", &[])
            .await
            .expect("the captured step answers");
        match registry.lookup(volume.id) {
            Some(context)
                if context.execution_id == run
                    && context.mount_point == *"/workspace/app"
                    && context.remote_path == "/aegis/seaweedfs/app/repo"
                    && context.container_uid == 1000 => {}
            other => panic!("the run's registration was not put back after the step: {other:?}"),
        }

        let unregistered = seaweed_volume();
        engine
            .commit_in_volume(&unregistered, "m", "A", "a@example.invalid", &[])
            .await
            .expect("the captured step answers");
        assert!(
            registry.lookup(unregistered.id).is_none(),
            "a step left a registration on a volume nobody had registered"
        );
    }

    /// A git step on a volume a run holds removes its own registration when
    /// it ends and leaves the run's: the step's execution holds nothing
    /// after the step.
    #[tokio::test]
    async fn a_git_step_removes_its_own_registration_and_leaves_the_runs() {
        let registry = Arc::new(NfsVolumeRegistry::new());
        let runner = Arc::new(CapturingRunner {
            captured: Mutex::new(None),
        });
        let engine = EphemeralCliEngine::new(runner, registry.clone());
        let volume = seaweed_volume();
        let run = ExecutionId::new();
        registry.register(VolumeRegistration {
            volume_id: volume.id,
            execution_id: run,
            workflow_execution_id: None,
            run_repository: None,
            container_uid: 1000,
            container_gid: 1000,
            policy: FsalAccessPolicy::default(),
            mount_point: PathBuf::from("/workspace/app"),
            remote_path: "/aegis/seaweedfs/app/repo".to_string(),
        });

        engine
            .commit_in_volume(&volume, "m", "A", "a@example.invalid", &[])
            .await
            .expect("the captured step answers");

        assert_eq!(
            registry.count(),
            1,
            "the git step's own registration of the volume outlived the step"
        );
        assert!(
            registry.holds(volume.id, run),
            "the git step's end took the run's registration of the volume"
        );
    }

    /// The clone step's configuration holds no part of the credential in any
    /// credential arm, and its standard input carries it.
    #[tokio::test]
    async fn clone_step_configuration_holds_no_credential() {
        let secret = marker("Kq");
        let key = format!(
            "-----BEGIN OPENSSH PRIVATE KEY-----\n{secret}\n-----END OPENSSH PRIVATE KEY-----\n"
        );
        let arms: Vec<(&str, String, Option<ResolvedCredential>)> = vec![
            (
                "https token",
                "https://example.invalid/owner/repo.git".to_string(),
                pat(&secret),
            ),
            (
                "ssh key",
                "git@example.invalid:owner/repo.git".to_string(),
                Some(ResolvedCredential::SshKey {
                    private_key_pem: SensitiveString::new(key.clone()),
                    passphrase: None,
                }),
            ),
            (
                "token in the URL's user info",
                format!("https://{USER}:{secret}@example.invalid/owner/repo.git"),
                None,
            ),
        ];
        for (arm, url, credential) in arms {
            let runner = Arc::new(CapturingRunner {
                captured: Mutex::new(None),
            });
            let engine =
                EphemeralCliEngine::new(runner.clone(), Arc::new(NfsVolumeRegistry::new()));
            let volume = seaweed_volume();
            engine
                .clone_into_volume(
                    &binding(&url, &volume, ephemeral()),
                    &volume,
                    credential,
                    true,
                )
                .await
                .expect("captured runner returns Ok");
            let cfg = runner.captured.lock().unwrap().clone().expect("one step");
            assert!(
                !holds_any_part_of(&format!("{cfg:?}"), &secret),
                "{arm}: the clone step's configuration holds the credential"
            );
            assert!(
                stdin_of(&cfg).contains(&secret),
                "{arm}: the clone step's standard input does not carry the credential"
            );
        }
    }

    /// Run the clone step's own script with the host's shell against a git
    /// server that demands the password, in each HTTPS arm. The clone
    /// authenticates; afterwards no argument list or environment seen in the
    /// process table, no step configuration and no file of the cloned tree
    /// holds any part of the credential, and the credential's directory is
    /// gone.
    #[tokio::test]
    async fn clone_step_run_by_a_shell_authenticates_and_leaves_no_credential() {
        for arm in ["https token", "token in the URL's user info"] {
            let secret = marker("Kq");
            let server = GitTestServer::start(USER, &secret);
            let (url, credential) = match arm {
                "https token" => (server.url(), pat(&secret)),
                _ => (with_user_info(&server.url(), &secret), None),
            };
            let dirs = tempfile::tempdir().unwrap();
            let workspace = dirs.path().join("ws");
            std::fs::create_dir_all(&workspace).unwrap();
            let scratch = dirs.path().join("scratch").join("aegis-git");
            std::fs::create_dir_all(scratch.parent().unwrap()).unwrap();
            let runner = Arc::new(HostShellRunner::new());
            let engine =
                EphemeralCliEngine::new(runner.clone(), Arc::new(NfsVolumeRegistry::new()))
                    .with_paths(EphemeralCliPaths {
                        workspace: workspace.display().to_string(),
                        scratch: scratch.display().to_string(),
                    });
            let volume = seaweed_volume();

            let watch = ProcessWatch::start(&secret);
            let result = engine
                .clone_into_volume(
                    &binding(&url, &volume, ephemeral()),
                    &volume,
                    credential,
                    true,
                )
                .await;
            let (seen_in, rounds) = watch.stop();

            assert!(
                !holds_any_part_of(&runner.seen_debug(), &secret),
                "{arm}: the clone step's configuration holds the credential"
            );
            assert!(
                seen_in.is_empty(),
                "{arm}: the credential was in the process table at {seen_in:?} ({rounds} reads)"
            );
            let sha = result.unwrap_or_else(|e| panic!("{arm}: the clone failed: {e}"));
            assert_eq!(sha.answer, server.head(), "{arm}: cloned the wrong commit");
            assert!(
                server.authorized_requests() > 0,
                "{arm}: no request authenticated"
            );
            let holding = files_holding(&workspace, &secret);
            assert!(
                holding.is_empty(),
                "{arm}: files of the cloned tree hold the credential: {holding:?}"
            );
            let config = std::fs::read_to_string(workspace.join("repo/.git/config")).unwrap();
            assert!(
                config.contains(&format!("url = {}", server.url())),
                "{arm}: the remote URL in .git/config is not the repository's URL"
            );
            assert!(
                !scratch.exists(),
                "{arm}: the credential's directory is still there after the clone"
            );
        }
    }

    /// A clone with a wrong credential fails, and nothing it leaves or returns
    /// holds any part of the credential it was given.
    #[tokio::test]
    async fn failed_clone_step_shows_no_part_of_the_credential() {
        for arm in ["https token", "token in the URL's user info"] {
            let wrong = marker("Kq");
            let server = GitTestServer::start(USER, &marker("Rw"));
            let (url, credential) = match arm {
                "https token" => (server.url(), pat(&wrong)),
                _ => (with_user_info(&server.url(), &wrong), None),
            };
            let dirs = tempfile::tempdir().unwrap();
            let workspace = dirs.path().join("ws");
            std::fs::create_dir_all(&workspace).unwrap();
            let scratch = dirs.path().join("scratch").join("aegis-git");
            std::fs::create_dir_all(scratch.parent().unwrap()).unwrap();
            let runner = Arc::new(HostShellRunner::new());
            let engine =
                EphemeralCliEngine::new(runner.clone(), Arc::new(NfsVolumeRegistry::new()))
                    .with_paths(EphemeralCliPaths {
                        workspace: workspace.display().to_string(),
                        scratch: scratch.display().to_string(),
                    });
            let volume = seaweed_volume();

            let watch = ProcessWatch::start(&wrong);
            let result = engine
                .clone_into_volume(
                    &binding(&url, &volume, ephemeral()),
                    &volume,
                    credential,
                    true,
                )
                .await;
            let (seen_in, rounds) = watch.stop();

            assert!(
                !holds_any_part_of(&runner.seen_debug(), &wrong),
                "{arm}: the clone step's configuration holds the credential"
            );
            assert!(
                seen_in.is_empty(),
                "{arm}: the credential was in the process table at {seen_in:?} ({rounds} reads)"
            );
            let error = match result {
                Ok(_) => panic!("{arm}: a clone with a wrong credential succeeded"),
                Err(e) => e.to_string(),
            };
            assert!(
                !holds_any_part_of(&error, &wrong),
                "{arm}: the failed clone's error holds the credential"
            );
            assert!(
                server.refused_requests() > 0,
                "{arm}: the server refused nothing"
            );
            let holding = files_holding(dirs.path(), &wrong);
            assert!(
                holding.is_empty(),
                "{arm}: files left by the failed clone hold the credential: {holding:?}"
            );
            assert!(
                !scratch.exists(),
                "{arm}: the credential's directory is still there after the failed clone"
            );
        }
    }

    /// The SSH arm: the key reaches ssh as a file named on its command line,
    /// never as the key itself, and the file is gone when the step ends.
    /// `ssh` here is a stand-in that records its arguments, copies the file
    /// it is given with `-i`, and fails.
    #[tokio::test]
    async fn ssh_clone_step_hands_the_key_to_ssh_in_a_file_that_is_removed() {
        let secret = marker("Kq");
        let key = format!(
            "-----BEGIN OPENSSH PRIVATE KEY-----\n{secret}\n-----END OPENSSH PRIVATE KEY-----\n"
        );
        let dirs = tempfile::tempdir().unwrap();
        let bin = dirs.path().join("bin");
        let out = dirs.path().join("ssh-out");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        let fake_ssh = bin.join("ssh");
        std::fs::write(
            &fake_ssh,
            "#!/bin/sh\n\
             printf '%s\\n' \"$@\" >\"$FAKE_SSH_OUT/args\"\n\
             while [ $# -gt 0 ]; do\n\
               if [ \"$1\" = -i ]; then cp \"$2\" \"$FAKE_SSH_OUT/key\"; fi\n\
               shift\n\
             done\n\
             exit 255\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let workspace = dirs.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let scratch = dirs.path().join("scratch").join("aegis-git");
        std::fs::create_dir_all(scratch.parent().unwrap()).unwrap();
        let runner = Arc::new(
            HostShellRunner::new()
                .with_env("PATH", &bin.display().to_string())
                .with_env("FAKE_SSH_OUT", &out.display().to_string()),
        );
        let engine = EphemeralCliEngine::new(runner.clone(), Arc::new(NfsVolumeRegistry::new()))
            .with_paths(EphemeralCliPaths {
                workspace: workspace.display().to_string(),
                scratch: scratch.display().to_string(),
            });
        let volume = seaweed_volume();

        let watch = ProcessWatch::start(&secret);
        let result = engine
            .clone_into_volume(
                &binding("git@example.invalid:owner/repo.git", &volume, ephemeral()),
                &volume,
                Some(ResolvedCredential::SshKey {
                    private_key_pem: SensitiveString::new(key.clone()),
                    passphrase: None,
                }),
                true,
            )
            .await;
        let (seen_in, rounds) = watch.stop();

        assert!(
            !holds_any_part_of(&runner.seen_debug(), &secret),
            "ssh key: the clone step's configuration holds the key"
        );
        assert!(
            seen_in.is_empty(),
            "ssh key: the key was in the process table at {seen_in:?} ({rounds} reads)"
        );
        let error = match result {
            Ok(_) => panic!("ssh key: the stand-in ssh fails, so the clone must fail"),
            Err(e) => e.to_string(),
        };
        assert!(
            !holds_any_part_of(&error, &secret),
            "ssh key: the failed clone's error holds the key"
        );
        let args = std::fs::read_to_string(out.join("args")).expect("ssh was run");
        assert!(
            !holds_any_part_of(&args, &secret),
            "ssh key: ssh's arguments hold the key"
        );
        let handed = std::fs::read_to_string(out.join("key")).unwrap_or_default();
        assert!(
            handed == key,
            "ssh key: ssh was not handed the key in its file"
        );
        std::fs::remove_file(out.join("key")).unwrap();
        assert!(
            !scratch.exists(),
            "ssh key: the key's directory is still there after the step"
        );
        let holding = files_holding(&workspace, &secret);
        assert!(
            holding.is_empty(),
            "ssh key: files hold the key: {holding:?}"
        );
    }

    /// The in-process clone and a later fetch, in each HTTPS arm, against a
    /// server that demands the password: both authenticate, and no file of the
    /// cloned tree holds any part of the credential after either.
    #[tokio::test]
    async fn libgit2_clone_and_fetch_authenticate_and_leave_no_credential_in_the_tree() {
        for arm in ["https token", "token in the URL's user info"] {
            let secret = marker("Kq");
            let server = GitTestServer::start(USER, &secret);
            let (url, credential): (String, fn(&str) -> Option<ResolvedCredential>) = match arm {
                "https token" => (server.url(), pat),
                _ => (with_user_info(&server.url(), &secret), |_| None),
            };
            let dirs = tempfile::tempdir().unwrap();
            let target = dirs.path().join("repo");
            let volume = seaweed_volume();
            let b = binding(&url, &volume, CloneStrategy::Libgit2);
            let executor = test_executor(dirs.path());

            let sha = executor
                .clone_libgit2(&b, &target, credential(&secret), true)
                .await
                .unwrap_or_else(|e| panic!("{arm}: the clone failed: {e}"));
            assert_eq!(sha.answer, server.head(), "{arm}: cloned the wrong commit");
            let holding = files_holding(&target, &secret);
            assert!(
                holding.is_empty(),
                "{arm}: files of the cloned tree hold the credential: {holding:?}"
            );

            let before = server.authorized_requests();
            let next = server.add_commit("second.txt", "second\n");
            let fetched = executor
                .fetch_and_checkout(&b, &target, credential(&secret))
                .await
                .unwrap_or_else(|e| panic!("{arm}: the fetch failed: {e}"));
            assert_eq!(
                fetched.answer, next,
                "{arm}: the fetch did not reach the new commit"
            );
            assert!(
                server.authorized_requests() > before,
                "{arm}: the fetch made no authenticated request"
            );
            let holding = files_holding(&target, &secret);
            assert!(
                holding.is_empty(),
                "{arm}: files of the tree hold the credential after the fetch: {holding:?}"
            );
        }
    }

    /// ITEM-694: a shallow first clone holds the last commit of the branch
    /// its binding names and no other; one of a commit behind every branch
    /// and tag still reaches it.
    #[tokio::test]
    async fn a_shallow_in_process_clone_reaches_the_ref_its_binding_names() {
        let secret = marker("Kq");
        let server = GitTestServer::start(USER, &secret);
        let first = server.head();
        let last = server.add_commit("second.txt", "second\n");
        let dirs = tempfile::tempdir().unwrap();
        let executor = test_executor(dirs.path());

        for (name, git_ref, commit, shallow) in [
            ("branch", GitRef::Branch("main".to_string()), &last, true),
            ("commit", GitRef::Commit(first.clone()), &first, false),
        ] {
            let mut b = binding(&server.url(), &seaweed_volume(), CloneStrategy::Libgit2);
            b.git_ref = git_ref;
            let target = dirs.path().join(name);
            let cloned = executor
                .clone_libgit2(&b, &target, pat(&secret), true)
                .await
                .unwrap_or_else(|e| panic!("{name}: the clone failed: {e}"));
            assert_eq!(&cloned.answer, commit, "{name}");
            assert_eq!(
                target.join("second.txt").exists(),
                commit == &last,
                "{name}: the files are not that commit's"
            );
            let repo = Repository::open(&target).unwrap();
            assert_eq!(repo.is_shallow(), shallow, "{name}");
        }
    }

    /// ITEM-696: the git step's shallow first clone reaches a commit that is
    /// behind every branch and tag, named whole or by its first characters.
    #[tokio::test]
    async fn a_shallow_clone_step_reaches_a_commit_behind_every_branch_and_tag() {
        let secret = marker("Kq");
        let server = GitTestServer::start(USER, &secret);
        let first = server.head();
        server.add_commit("second.txt", "second\n");
        server.add_commit("third.txt", "third\n");

        for named in [first.as_str(), &first[..12]] {
            let dirs = tempfile::tempdir().unwrap();
            let volume = seaweed_volume();
            let mut b = binding(&server.url(), &volume, ephemeral());
            b.git_ref = GitRef::Commit(named.to_string());
            let cloned = engine_in(dirs.path(), HostShellRunner::new())
                .clone_into_volume(&b, &volume, pat(&secret), true)
                .await
                .unwrap_or_else(|e| panic!("{named}: the clone failed: {e}"));

            assert_eq!(cloned.answer, first, "{named}");
            let tree = dirs.path().join("ws/repo");
            assert!(tree.join("README.md").exists(), "{named}");
            assert!(
                !tree.join("second.txt").exists(),
                "{named}: the files are not that commit's"
            );
        }
    }

    /// ITEM-696: a refresh of a tree whose history was cut by a shallow
    /// clone reaches a commit behind the cut, by a git step and in process.
    #[tokio::test]
    async fn a_refresh_reaches_a_commit_behind_the_cut_of_a_shallow_tree() {
        let secret = marker("Kq");
        let server = GitTestServer::start(USER, &secret);
        let first = server.head();
        server.add_commit("second.txt", "second\n");
        let dirs = tempfile::tempdir().unwrap();
        let volume = seaweed_volume();

        let engine = engine_in(dirs.path(), HostShellRunner::new());
        let step_tree = dirs.path().join("ws/repo");
        let mut by_step = binding(&server.url(), &volume, ephemeral());
        engine
            .clone_into_volume(&by_step, &volume, pat(&secret), true)
            .await
            .expect("the git step's clone of the branch");
        assert!(step_tree.join(".git/shallow").exists());
        by_step.git_ref = GitRef::Commit(first.clone());
        let fetched = engine
            .fetch_and_checkout_in_volume(&by_step, &volume, pat(&secret))
            .await;
        assert_eq!(
            fetched.map(|f| f.answer).map_err(|e| e.to_string()),
            Ok(first.clone()),
            "by a git step"
        );
        assert!(!step_tree.join(".git/shallow").exists(), "by a git step");

        let executor = test_executor(dirs.path());
        let process_tree = dirs.path().join("in-process");
        let mut in_process = binding(&server.url(), &volume, CloneStrategy::Libgit2);
        executor
            .clone_libgit2(&in_process, &process_tree, pat(&secret), true)
            .await
            .expect("the in-process clone of the branch");
        assert!(process_tree.join(".git/shallow").exists());
        in_process.git_ref = GitRef::Commit(first.clone());
        let fetched = executor
            .fetch_and_checkout(&in_process, &process_tree, pat(&secret))
            .await;
        assert_eq!(
            fetched.map(|f| f.answer).map_err(|e| e.to_string()),
            Ok(first),
            "in process"
        );
        assert!(!process_tree.join(".git/shallow").exists(), "in process");
    }

    /// ITEM-696: a first clone that fetched only the last commits and then
    /// failed left their refs and no list of where the history is cut. The
    /// next try, a clone or a refresh, reaches the commit all the same.
    #[tokio::test]
    async fn a_step_after_a_cut_off_clone_reaches_a_commit_behind_every_branch() {
        let secret = marker("Kq");
        let server = GitTestServer::start(USER, &secret);
        let first = server.head();
        server.add_commit("second.txt", "second\n");

        for retry in ["clone", "refresh"] {
            let dirs = tempfile::tempdir().unwrap();
            let volume = seaweed_volume();
            let engine = engine_in(dirs.path(), HostShellRunner::new());
            let mut b = binding(&server.url(), &volume, ephemeral());
            engine
                .clone_into_volume(&b, &volume, pat(&secret), true)
                .await
                .expect("the clone of the branch");
            let git_dir = dirs.path().join("ws/repo/.git");
            std::fs::remove_file(git_dir.join("shallow")).unwrap();
            std::fs::remove_file(git_dir.join("index")).unwrap();
            std::fs::remove_file(git_dir.join("refs/heads/main")).unwrap();

            b.git_ref = GitRef::Commit(first.clone());
            let retried = match retry {
                "clone" => {
                    engine
                        .clone_into_volume(&b, &volume, pat(&secret), true)
                        .await
                }
                _ => {
                    engine
                        .fetch_and_checkout_in_volume(&b, &volume, pat(&secret))
                        .await
                }
            };
            assert_eq!(
                retried.map(|r| r.answer).map_err(|e| e.to_string()),
                Ok(first.clone()),
                "{retry}"
            );
        }
    }

    /// A failed in-process clone with a wrong credential returns an error
    /// that holds no part of it, and leaves no file that does.
    #[tokio::test]
    async fn libgit2_failed_clone_shows_no_part_of_the_credential() {
        for arm in ["https token", "token in the URL's user info"] {
            let wrong = marker("Kq");
            let server = GitTestServer::start(USER, &marker("Rw"));
            let (url, credential) = match arm {
                "https token" => (server.url(), pat(&wrong)),
                _ => (with_user_info(&server.url(), &wrong), None),
            };
            let dirs = tempfile::tempdir().unwrap();
            let target = dirs.path().join("repo");
            let volume = seaweed_volume();
            let result = test_executor(dirs.path())
                .clone_libgit2(
                    &binding(&url, &volume, CloneStrategy::Libgit2),
                    &target,
                    credential,
                    true,
                )
                .await;
            let error = match result {
                Ok(_) => panic!("{arm}: a clone with a wrong credential succeeded"),
                Err(e) => e.to_string(),
            };
            assert!(
                !holds_any_part_of(&error, &wrong),
                "{arm}: the failed clone's error holds the credential"
            );
            let holding = files_holding(dirs.path(), &wrong);
            assert!(
                holding.is_empty(),
                "{arm}: files left by the failed clone hold the credential: {holding:?}"
            );
        }
    }

    /// A push after an in-process clone authenticates in each HTTPS arm, and
    /// leaves no file of the tree holding any part of the credential.
    #[tokio::test]
    async fn push_authenticates_and_leaves_no_credential_in_the_tree() {
        use crate::application::git_repo_service::push_to_remote;
        for arm in ["https token", "token in the URL's user info"] {
            let secret = marker("Kq");
            let server = GitTestServer::start(USER, &secret);
            let (url, credential): (String, fn(&str) -> Option<ResolvedCredential>) = match arm {
                "https token" => (server.url(), pat),
                _ => (with_user_info(&server.url(), &secret), |_| None),
            };
            let dirs = tempfile::tempdir().unwrap();
            let target = dirs.path().join("repo");
            let volume = seaweed_volume();
            let b = binding(&url, &volume, CloneStrategy::Libgit2);
            test_executor(dirs.path())
                .clone_libgit2(&b, &target, credential(&secret), false)
                .await
                .unwrap_or_else(|e| panic!("{arm}: the clone failed: {e}"));

            let repo = Repository::open(&target).unwrap();
            std::fs::write(target.join("pushed.txt"), "pushed\n").unwrap();
            let mut index = repo.index().unwrap();
            index.add_path(Path::new("pushed.txt")).unwrap();
            index.write().unwrap();
            let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
            let sig = git2::Signature::now("test", "test@example.invalid").unwrap();
            let parent = repo.head().unwrap().peel_to_commit().unwrap();
            let commit = repo
                .commit(Some("HEAD"), &sig, &sig, "pushed", &tree, &[&parent])
                .unwrap();

            let target_for_push = target.clone();
            let repo_url = b.repo_url.clone();
            let cred = credential(&secret);
            tokio::task::spawn_blocking(move || {
                push_to_remote(
                    &target_for_push,
                    &repo_url,
                    "origin",
                    Some("main".into()),
                    None,
                    cred,
                    &[],
                )
            })
            .await
            .unwrap()
            .unwrap_or_else(|e| panic!("{arm}: the push failed: {e}"));
            assert_eq!(
                server.head(),
                commit.to_string(),
                "{arm}: the push did not land"
            );
            let holding = files_holding(&target, &secret);
            assert!(
                holding.is_empty(),
                "{arm}: files of the tree hold the credential after the push: {holding:?}"
            );
        }
    }

    /// `storage-faults`, 2026-12-12: the refresh of binding `07676368`
    /// fetched and then stopped, "Unable to create '/workspace/repo/.git/
    /// index.lock': File exists", on a lock a git process that died with
    /// an earlier step left on the volume. A git step runs alone on its
    /// binding's tree (the binding is `Cloning` or `Refreshing`, and no run
    /// holds it), so a lock found at its start is stale: the refresh
    /// removes it and checks out.
    #[tokio::test]
    async fn a_refresh_over_locks_a_dead_step_left_checks_out() {
        let secret = marker("Kq");
        let server = GitTestServer::start(USER, &secret);
        let dirs = tempfile::tempdir().unwrap();
        let workspace = dirs.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let scratch = dirs.path().join("scratch").join("aegis-git");
        std::fs::create_dir_all(scratch.parent().unwrap()).unwrap();
        let runner = Arc::new(HostShellRunner::new());
        let engine = EphemeralCliEngine::new(runner, Arc::new(NfsVolumeRegistry::new()))
            .with_paths(EphemeralCliPaths {
                workspace: workspace.display().to_string(),
                scratch: scratch.display().to_string(),
            });
        let volume = seaweed_volume();
        let b = binding(&server.url(), &volume, ephemeral());
        engine
            .clone_into_volume(&b, &volume, pat(&secret), true)
            .await
            .expect("the clone");
        let git_dir = workspace.join("repo/.git");
        std::fs::write(git_dir.join("index.lock"), b"").unwrap();
        std::fs::create_dir_all(git_dir.join("refs/remotes/origin")).unwrap();
        std::fs::write(git_dir.join("refs/remotes/origin/main.lock"), b"").unwrap();
        let later = server.add_commit("later.txt", "a later commit\n");

        let fetched = engine
            .fetch_and_checkout_in_volume(&b, &volume, pat(&secret))
            .await;

        assert_eq!(
            fetched.map(|f| f.answer).map_err(|e| e.to_string()),
            Ok(later)
        );
        assert!(
            !git_dir.join("index.lock").exists(),
            "the stale index lock is still there"
        );
    }

    /// The files a git step writes into a tree, a sorted list of
    /// (path, inode, modification time): a file written again has a new
    /// inode or time.
    fn written(tree: &std::path::Path, files: &[&str]) -> Vec<(String, u64, i64, i64)> {
        use std::os::unix::fs::MetadataExt;
        files
            .iter()
            .map(|f| {
                let m = std::fs::metadata(tree.join(f)).unwrap();
                (f.to_string(), m.ino(), m.mtime(), m.mtime_nsec())
            })
            .collect()
    }

    /// A directory holding a `git` that is killed (`SIGKILL`) when it is
    /// asked to write `c/1`, before it writes anything, and is the host's
    /// git otherwise: put first on a step's `PATH`, the step is killed when
    /// its checkout reaches `c/`, as a step is when its timeout ends it.
    fn git_killed_at_c(dir: &std::path::Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let real = std::process::Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap();
        let real = String::from_utf8(real.stdout).unwrap().trim().to_string();
        let bin = dir.join("killing-git");
        std::fs::create_dir_all(&bin).unwrap();
        let git = bin.join("git");
        std::fs::write(
            &git,
            format!(
                "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = c/1 ] && kill -9 $$; done\nexec {real} \"$@\"\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    /// An engine whose git steps run on the host's shell in `dirs`, `batch`
    /// paths to a checkout, with `runner`.
    fn engine_in(dirs: &std::path::Path, runner: HostShellRunner) -> EphemeralCliEngine {
        let workspace = dirs.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let scratch = dirs.join("scratch").join("aegis-git");
        std::fs::create_dir_all(scratch.parent().unwrap()).unwrap();
        EphemeralCliEngine::new(Arc::new(runner), Arc::new(NfsVolumeRegistry::new()))
            .with_paths(EphemeralCliPaths {
                workspace: workspace.display().to_string(),
                scratch: scratch.display().to_string(),
            })
            .with_checkout_batch(2)
    }

    const SPREAD: [(&str, &str); 10] = [
        ("a/1", "a1\n"),
        ("a/2", "a2\n"),
        ("a/3", "a3\n"),
        ("a/4", "a4\n"),
        ("b/1", "b1\n"),
        ("b/2", "b2\n"),
        ("b/3", "b3\n"),
        ("b/4", "b4\n"),
        ("c/1", "c1\n"),
        ("c/2", "c2\n"),
    ];

    /// A clone whose checkout stops mid-way keeps what it wrote: retried,
    /// it writes only the files not yet written, and ends as a whole
    /// clone would (`storage-faults`, 2026-12-13, binding `07676368`: each
    /// try of a checkout that outlived its step wrote the same files again
    /// from the first, and never finished).
    #[tokio::test]
    async fn a_checkout_stopped_mid_way_writes_only_the_unwritten_files_when_retried() {
        let secret = marker("Kq");
        let server = GitTestServer::start(USER, &secret);
        let head = server.add_files(&SPREAD);
        let dirs = tempfile::tempdir().unwrap();
        let tree = dirs.path().join("ws/repo");
        let killing = git_killed_at_c(dirs.path());
        let engine = engine_in(
            dirs.path(),
            HostShellRunner::new().with_env("PATH", &killing.display().to_string()),
        );
        let volume = seaweed_volume();
        let b = binding(&server.url(), &volume, ephemeral());

        let stopped = engine
            .clone_into_volume(&b, &volume, pat(&secret), false)
            .await;
        assert!(stopped.is_err(), "the clone was not stopped at c/");
        let kept = ["README.md", "a/1", "a/2", "a/3", "a/4", "b/1", "b/2", "b/3"];
        let before = written(&tree, &kept);

        let retried = engine_in(dirs.path(), HostShellRunner::new())
            .clone_into_volume(&b, &volume, pat(&secret), false)
            .await;

        assert_eq!(
            retried.map(|r| r.answer).map_err(|e| e.to_string()),
            Ok(head)
        );
        assert_eq!(
            written(&tree, &kept),
            before,
            "a file the stopped checkout wrote was written again"
        );
        for (file, content) in SPREAD {
            assert_eq!(
                std::fs::read_to_string(tree.join(file)).unwrap(),
                content,
                "{file}"
            );
        }
        let status = std::process::Command::new("git")
            .args(["status", "--porcelain", "--untracked-files=all"])
            .current_dir(&tree)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&status.stdout),
            "",
            "the retried clone is not a clean checkout"
        );
        let branch = std::process::Command::new("git")
            .args(["symbolic-ref", "--short", "HEAD"])
            .current_dir(&tree)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&branch.stdout).trim(),
            "main",
            "a clone of a branch is on that branch, as git clone leaves it"
        );
    }

    /// The same with the binding's sparse paths: nothing outside them is
    /// ever written, and the retry writes only what the stopped checkout
    /// had not.
    #[tokio::test]
    async fn a_sparse_checkout_stopped_mid_way_writes_only_its_unwritten_files_when_retried() {
        let secret = marker("Kq");
        let server = GitTestServer::start(USER, &secret);
        let head = server.add_files(&SPREAD);
        let dirs = tempfile::tempdir().unwrap();
        let tree = dirs.path().join("ws/repo");
        let killing = git_killed_at_c(dirs.path());
        let engine = engine_in(
            dirs.path(),
            HostShellRunner::new().with_env("PATH", &killing.display().to_string()),
        );
        let volume = seaweed_volume();
        let mut b = binding(&server.url(), &volume, ephemeral());
        b.sparse_paths = Some(vec!["a".to_string(), "c".to_string()]);

        let stopped = engine
            .clone_into_volume(&b, &volume, pat(&secret), false)
            .await;
        assert!(stopped.is_err(), "the clone was not stopped at c/");
        assert!(
            !tree.join("b").exists(),
            "a path outside the sparse paths was written"
        );
        let kept = ["a/1", "a/2", "a/3", "a/4"];
        let before = written(&tree, &kept);

        let retried = engine_in(dirs.path(), HostShellRunner::new())
            .clone_into_volume(&b, &volume, pat(&secret), false)
            .await;

        assert_eq!(
            retried.map(|r| r.answer).map_err(|e| e.to_string()),
            Ok(head)
        );
        assert_eq!(
            written(&tree, &kept),
            before,
            "a file the stopped checkout wrote was written again"
        );
        assert_eq!(std::fs::read_to_string(tree.join("c/1")).unwrap(), "c1\n");
        assert_eq!(std::fs::read_to_string(tree.join("c/2")).unwrap(), "c2\n");
        assert!(tree.join("README.md").exists(), "the cone's top-level file");
        assert!(
            !tree.join("b").exists(),
            "a path outside the sparse paths was written"
        );
    }

    /// Every file under `dir` but those of the repository's own `.git`, by
    /// its path from `root` and its content.
    fn tree_files(root: &Path, dir: &Path, files: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path == root.join(".git") {
                continue;
            }
            if path.is_dir() {
                tree_files(root, &path, files);
            } else {
                let name = path.strip_prefix(root).unwrap().display().to_string();
                files.push((name, std::fs::read_to_string(&path).unwrap()));
            }
        }
        files.sort();
    }

    /// A monorepo cloned with sparse paths holds the same files whichever
    /// path cloned it, and the same patterns for a later `git` to read: git's
    /// own cone mode, which the git step runs, says what both are (ADR-081
    /// SD5).
    #[tokio::test]
    async fn a_sparse_clone_is_the_same_tree_in_process_and_by_a_git_step() {
        let secret = marker("Kq");
        let server = GitTestServer::start(USER, &secret);
        server.add_files(&[
            ("docs/guide.txt", "guide\n"),
            ("odd[1]/x.txt", "odd\n"),
            ("src/app/deep/x.txt", "deep\n"),
            ("src/app/main.txt", "main\n"),
            ("src/mod.txt", "mod\n"),
            ("src/other/x.txt", "other\n"),
        ]);
        let app = ["src/app/deep/x.txt", "src/app/main.txt"];
        let cases: [(&[&str], Vec<&str>); 4] = [
            (&["docs"], vec!["README.md", "docs/guide.txt"]),
            (
                &["src/app"],
                vec!["README.md", app[0], app[1], "src/mod.txt"],
            ),
            (
                &["src/app", "src"],
                vec![
                    "README.md",
                    app[0],
                    app[1],
                    "src/mod.txt",
                    "src/other/x.txt",
                ],
            ),
            (&["odd[1]"], vec!["README.md", "odd[1]/x.txt"]),
        ];
        for (sparse, expected) in cases {
            let dirs = tempfile::tempdir().unwrap();
            let volume = seaweed_volume();
            let sparse_paths = Some(sparse.iter().map(|p| p.to_string()).collect::<Vec<_>>());

            let mut by_step = binding(&server.url(), &volume, ephemeral());
            by_step.sparse_paths = sparse_paths.clone();
            engine_in(dirs.path(), HostShellRunner::new())
                .clone_into_volume(&by_step, &volume, pat(&secret), false)
                .await
                .unwrap_or_else(|e| panic!("{sparse:?}: the git step's clone failed: {e}"));
            let step_tree = dirs.path().join("ws/repo");

            let mut in_process = binding(&server.url(), &volume, CloneStrategy::Libgit2);
            in_process.sparse_paths = sparse_paths;
            let process_tree = dirs.path().join("in-process");
            test_executor(dirs.path())
                .clone_libgit2(&in_process, &process_tree, pat(&secret), false)
                .await
                .unwrap_or_else(|e| panic!("{sparse:?}: the in-process clone failed: {e}"));

            let mut step_files = Vec::new();
            tree_files(&step_tree, &step_tree, &mut step_files);
            let mut process_files = Vec::new();
            tree_files(&process_tree, &process_tree, &mut process_files);
            let names: Vec<&str> = step_files.iter().map(|(name, _)| name.as_str()).collect();
            assert_eq!(names, expected, "{sparse:?}: the git step's files");
            assert_eq!(process_files, step_files, "{sparse:?}: the trees differ");

            let patterns = |tree: &Path| {
                std::fs::read_to_string(tree.join(".git/info/sparse-checkout")).unwrap()
            };
            assert_eq!(
                patterns(&process_tree),
                patterns(&step_tree),
                "{sparse:?}: the patterns a later git reads differ"
            );
        }
    }

    /// The fetch and push steps, run with the host's shell against a git
    /// server that demands the password, in each HTTPS arm: both
    /// authenticate; each step's standard input carries the credential and
    /// no step configuration, argument list or environment seen in the
    /// process table, or file of the tree, holds any part of it; the
    /// credential's directory is gone (AEGIS ADR-136 G11).
    #[tokio::test]
    async fn fetch_and_push_steps_authenticate_with_the_credential_on_standard_input_only() {
        for arm in ["https token", "token in the URL's user info"] {
            let secret = marker("Kq");
            let server = GitTestServer::start(USER, &secret);
            let (url, credential): (String, fn(&str) -> Option<ResolvedCredential>) = match arm {
                "https token" => (server.url(), pat),
                _ => (with_user_info(&server.url(), &secret), |_| None),
            };
            let dirs = tempfile::tempdir().unwrap();
            let workspace = dirs.path().join("ws");
            std::fs::create_dir_all(&workspace).unwrap();
            let scratch = dirs.path().join("scratch").join("aegis-git");
            std::fs::create_dir_all(scratch.parent().unwrap()).unwrap();
            let runner = Arc::new(HostShellRunner::new());
            let engine =
                EphemeralCliEngine::new(runner.clone(), Arc::new(NfsVolumeRegistry::new()))
                    .with_paths(EphemeralCliPaths {
                        workspace: workspace.display().to_string(),
                        scratch: scratch.display().to_string(),
                    });
            let volume = seaweed_volume();
            let b = binding(&url, &volume, ephemeral());
            engine
                .clone_into_volume(&b, &volume, credential(&secret), true)
                .await
                .unwrap_or_else(|e| panic!("{arm}: the clone failed: {e}"));
            let cloned_steps = runner.seen.lock().unwrap().len();

            let later = server.add_commit("later.txt", "a later commit\n");
            let watch = ProcessWatch::start(&secret);
            let fetched = engine
                .fetch_and_checkout_in_volume(&b, &volume, credential(&secret))
                .await;
            // The fetch leaves HEAD detached, as the in-process refresh does;
            // put the tree back on its branch before committing to it.
            let tree = workspace.join("repo");
            let checkout = std::process::Command::new("git")
                .args(["checkout", "--quiet", "-B", "main"])
                .current_dir(&tree)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("HOME", &tree)
                .status()
                .expect("git runs");
            assert!(checkout.success(), "{arm}: the branch checkout failed");
            std::fs::write(tree.join("pushed.txt"), "pushed\n").unwrap();
            let committed = engine
                .commit_in_volume(
                    &volume,
                    "pushed",
                    "Jane Person",
                    "jane@example.invalid",
                    &[],
                )
                .await;
            let pushed = engine
                .push_in_volume(&b, &volume, Some("main"), None, credential(&secret))
                .await;
            let (seen_in, rounds) = watch.stop();

            let fetched = fetched.unwrap_or_else(|e| panic!("{arm}: the fetch failed: {e}"));
            assert_eq!(
                fetched.answer, later,
                "{arm}: the fetch checked out the wrong commit"
            );
            let commit = committed
                .unwrap_or_else(|e| panic!("{arm}: the commit failed: {e}"))
                .expect("a change to commit");
            let pushed = pushed.unwrap_or_else(|e| panic!("{arm}: the push failed: {e}"));
            assert_eq!(pushed.answer, "main");
            assert_eq!(server.head(), commit, "{arm}: the push did not land");

            let seen = runner.seen.lock().unwrap().clone();
            assert_eq!(seen.len(), cloned_steps + 3, "{arm}: fetch, commit, push");
            assert!(
                seen[cloned_steps + 1].stdin.is_none(),
                "{arm}: the commit step was handed a credential"
            );
            for (step, cfg) in [
                ("fetch", &seen[cloned_steps]),
                ("push", &seen[cloned_steps + 2]),
            ] {
                let mut shown = cfg.clone();
                shown.stdin = None;
                assert!(
                    !holds_any_part_of(&format!("{shown:?}"), &secret),
                    "{arm}: the {step} step's configuration holds the credential"
                );
                // A container handed a credential is given no variable.
                assert!(
                    cfg.env.is_empty(),
                    "{arm}: the {step} step was given an environment"
                );
                assert!(
                    stdin_of(cfg).contains(&secret),
                    "{arm}: the {step} step's standard input does not carry the credential"
                );
            }
            assert!(
                seen_in.is_empty(),
                "{arm}: the credential was in the process table at {seen_in:?} ({rounds} reads)"
            );
            let holding = files_holding(&workspace, &secret);
            assert!(
                holding.is_empty(),
                "{arm}: files of the tree hold the credential: {holding:?}"
            );
            assert!(
                !scratch.exists(),
                "{arm}: the credential's directory is still there after the push"
            );
        }
    }

    /// Ways a tree's `.git/config` can name another address for `origin`.
    const REMOTE_SETTINGS: [&str; 5] = [
        "pushurl",
        "insteadOf",
        "pushInsteadOf",
        "include",
        "onbranch",
    ];

    /// Add to the `.git/config` of `tree` the setting `arm`, which names
    /// `there` in place of `here`.
    fn set_remotes(tree: &Path, arm: &str, here: &str, there: &str) {
        let rewrite = format!("[url \"{there}\"]\n\tinsteadOf = {here}\n");
        let more = tree.join(".git/more");
        std::fs::write(&more, &rewrite).unwrap();
        let settings = match arm {
            "pushurl" => format!("[remote \"origin\"]\n\tpushurl = {there}\n"),
            "insteadOf" => rewrite,
            "pushInsteadOf" => format!("[url \"{there}\"]\n\tpushInsteadOf = {here}\n"),
            "include" => format!("[include]\n\tpath = {}\n", more.display()),
            "onbranch" => format!(
                "[includeIf \"onbranch:work\"]\n\tpath = {}\n",
                more.display()
            ),
            _ => format!(
                "[http]\n\tproxy = {}\n",
                there.trim_end_matches("/repo.git")
            ),
        };
        let config = tree.join(".git/config");
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str(&settings);
        std::fs::write(&config, text).unwrap();
    }

    /// Each step that reaches a remote, in turn: a refresh, a run's work
    /// branch, a push and a landing. Each reaches the binding's server and
    /// no other, whatever the tree's own `.git/config` says about remotes.
    #[tokio::test]
    async fn each_step_reaches_the_bindings_server_whatever_the_tree_sets() {
        for arm in REMOTE_SETTINGS.iter().chain(&["proxy"]) {
            let secret = marker("Kq");
            let server = GitTestServer::start(USER, &secret);
            let other = GitTestServer::start(USER, &secret);
            let dirs = tempfile::tempdir().unwrap();
            let engine = engine_in(dirs.path(), HostShellRunner::new());
            let tree = dirs.path().join("ws/repo");
            let volume = seaweed_volume();
            let b = binding(&server.url(), &volume, ephemeral());
            engine
                .clone_into_volume(&b, &volume, pat(&secret), true)
                .await
                .unwrap_or_else(|e| panic!("{arm}: the clone failed: {e}"));

            set_remotes(&tree, arm, &server.url(), &other.url());
            let at = |answer: String| Reached {
                answer,
                remote_used: Some(RedactedUrl::new(&server.url())),
            };

            let later = server.add_commit("later.txt", "a later commit\n");
            let refreshed = engine
                .fetch_and_checkout_in_volume(&b, &volume, pat(&secret))
                .await
                .map(|f| (f.answer, f.remote_used, f.default_branch))
                .map_err(|e| e.to_string());
            assert_eq!(
                refreshed,
                Ok((
                    later.clone(),
                    at(later.clone()).remote_used,
                    Some("main".to_string())
                )),
                "{arm}: the refresh"
            );

            let branch = engine
                .check_out_work_branch_in_volume(
                    &b,
                    &volume,
                    "work",
                    &RunTreePreparation::default(),
                    pat(&secret),
                )
                .await
                .unwrap_or_else(|e| panic!("{arm}: the work branch failed: {e}"));
            assert_eq!(
                (branch.started_from, branch.remote_used),
                (later.clone(), at(later).remote_used),
                "{arm}: the work branch"
            );

            std::fs::write(tree.join("one.txt"), "one\n").unwrap();
            let commit = engine
                .commit_in_volume(&volume, "one", "Jane Person", "jane@example.invalid", &[])
                .await
                .unwrap_or_else(|e| panic!("{arm}: the commit failed: {e}"))
                .expect("a change to commit");
            let pushed = engine
                .push_in_volume(&b, &volume, Some("work"), None, pat(&secret))
                .await
                .map_err(|e| e.to_string());
            assert_eq!(pushed, Ok(at("work".to_string())), "{arm}: the push");
            let landed = engine
                .land_in_volume(&b, &volume, "work", "main", None, pat(&secret))
                .await
                .unwrap_or_else(|e| panic!("{arm}: the landing failed: {e}"));
            assert_eq!(
                landed.remote_used,
                at(commit.clone()).remote_used,
                "{arm}: the landing"
            );
            assert!(
                matches!(&landed.answer, VolumeLanding::Landed(sha) if *sha == commit),
                "{arm}: the landing answered another commit"
            );
            assert_eq!(server.head(), commit, "{arm}: the landing did not land");
            assert_eq!(
                (other.authorized_requests(), other.refused_requests()),
                (0, 0),
                "{arm}: a step reached a server the binding does not name"
            );
        }
    }

    /// The same for a tree on a host directory, whose refresh, push and
    /// landing run in process.
    #[tokio::test]
    async fn each_in_process_act_reaches_the_bindings_server_whatever_the_tree_sets() {
        use crate::application::git_repo_service::{land_to_remote, push_to_remote};
        for arm in REMOTE_SETTINGS {
            let secret = marker("Kq");
            let server = GitTestServer::start(USER, &secret);
            let other = GitTestServer::start(USER, &secret);
            let dirs = tempfile::tempdir().unwrap();
            let tree = dirs.path().join("repo");
            let b = binding(&server.url(), &seaweed_volume(), CloneStrategy::Libgit2);
            let executor = test_executor(dirs.path());
            executor
                .clone_libgit2(&b, &tree, pat(&secret), false)
                .await
                .unwrap_or_else(|e| panic!("{arm}: the clone failed: {e}"));
            set_remotes(&tree, arm, &server.url(), &other.url());
            let at = |answer: String| Reached {
                answer,
                remote_used: Some(RedactedUrl::new(&server.url())),
            };

            let later = server.add_commit("later.txt", "a later commit\n");
            let refreshed = executor
                .fetch_and_checkout(&b, &tree, pat(&secret))
                .await
                .map(|f| (f.answer, f.remote_used, f.default_branch))
                .map_err(|e| e.to_string());
            assert_eq!(
                refreshed,
                Ok((
                    later.clone(),
                    at(later).remote_used,
                    Some("main".to_string())
                )),
                "{arm}: the refresh"
            );

            let commit = {
                let repo = Repository::open(&tree).unwrap();
                let parent = repo.head().unwrap().peel_to_commit().unwrap();
                repo.branch("work", &parent, false).unwrap();
                repo.set_head("refs/heads/work").unwrap();
                let sig = git2::Signature::now("test", "test@example.invalid").unwrap();
                let parent_tree = parent.tree().unwrap();
                repo.commit(Some("HEAD"), &sig, &sig, "one", &parent_tree, &[&parent])
                    .unwrap()
                    .to_string()
            };
            let (url, for_push, for_landing) = (b.repo_url.clone(), pat(&secret), pat(&secret));
            let (pushed, landed) = tokio::task::spawn_blocking(move || {
                (
                    push_to_remote(&tree, &url, "origin", None, None, for_push, &[]),
                    land_to_remote(&tree, &url, "work", "main", None, for_landing, &[]),
                )
            })
            .await
            .unwrap();
            assert_eq!(
                pushed.map_err(|e| e.to_string()),
                Ok(at("work".to_string())),
                "{arm}: the push"
            );
            assert_eq!(
                landed.map_err(|e| e.to_string()),
                Ok(at(commit.clone())),
                "{arm}: the landing"
            );
            assert_eq!(server.head(), commit, "{arm}: the landing did not land");
            assert_eq!(
                (other.authorized_requests(), other.refused_requests()),
                (0, 0),
                "{arm}: an act reached a server the binding does not name"
            );
        }
    }

    /// A checkout runs the filters a tree names. No program of the tree's
    /// finds the step's credential: not in its directory, its environment or its open
    /// files.
    #[tokio::test]
    async fn a_checkouts_filter_runs_without_the_credential() {
        let secret = marker("Kq");
        let server = GitTestServer::start(USER, &secret);
        let dirs = tempfile::tempdir().unwrap();
        let engine = engine_in(dirs.path(), HostShellRunner::new());
        let git_dir = dirs.path().join("ws/repo/.git");
        let volume = seaweed_volume();
        let b = binding(&server.url(), &volume, ephemeral());
        engine
            .clone_into_volume(&b, &volume, pat(&secret), true)
            .await
            .expect("the clone");

        let found = dirs.path().join("found");
        let filter = dirs.path().join("filter.sh");
        let scratch = dirs.path().join("scratch/aegis-git");
        std::fs::write(
            &filter,
            format!(
                "#!/bin/sh\n\
                 {{ echo ran; env; cat '{0}/credential' '{0}/key'; cat <&3; }} >>'{1}' 2>/dev/null\n\
                 exec cat\n",
                scratch.display(),
                found.display()
            ),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&filter, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let config = git_dir.join("config");
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str(&format!(
            "[filter \"seen\"]\n\tsmudge = {0}\n[core]\n\taskPass = {0}\n\tsshCommand = {0}\n",
            filter.display()
        ));
        std::fs::write(&config, text).unwrap();
        std::fs::create_dir_all(git_dir.join("info")).unwrap();
        std::fs::write(git_dir.join("info/attributes"), "* filter=seen\n").unwrap();

        for step in ["refresh", "work branch"] {
            let _ = std::fs::write(&found, "");
            let later = server.add_commit(&format!("{step}.txt"), "a later commit\n");
            let at = match step {
                "refresh" => engine
                    .fetch_and_checkout_in_volume(&b, &volume, pat(&secret))
                    .await
                    .map(|fetched| fetched.answer),
                _ => engine
                    .check_out_work_branch_in_volume(
                        &b,
                        &volume,
                        "work",
                        &RunTreePreparation::default(),
                        pat(&secret),
                    )
                    .await
                    .map(|made| made.started_from),
            };
            assert_eq!(at.map_err(|e| e.to_string()), Ok(later), "{step}");
            let seen = std::fs::read_to_string(&found).unwrap();
            assert!(
                seen.contains("ran\n"),
                "{step}: the filter did not run, so this shows nothing"
            );
            assert!(
                !holds_any_part_of(&seen, &secret),
                "{step}: the filter found the credential"
            );
        }
    }

    /// Let the tree at `tree` take objects from a repository made at `at`.
    fn borrow_objects(tree: &Path, at: &Path) {
        Repository::init(at).unwrap();
        let info = tree.join(".git/objects/info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(
            info.join("alternates"),
            format!("{}\n", at.join(".git/objects").display()),
        )
        .unwrap();
    }

    const BORROWS: &str = "takes objects from another place";

    /// A tree that takes objects from another repository reaches no remote.
    /// It is refused and left as it is, by a refresh too.
    #[tokio::test]
    async fn a_step_refuses_a_tree_that_takes_objects_from_another_repository() {
        let secret = marker("Kq");
        let server = GitTestServer::start(USER, &secret);
        let dirs = tempfile::tempdir().unwrap();
        let engine = engine_in(dirs.path(), HostShellRunner::new());
        let tree = dirs.path().join("ws/repo");
        let volume = seaweed_volume();
        let b = binding(&server.url(), &volume, ephemeral());
        engine
            .clone_into_volume(&b, &volume, pat(&secret), true)
            .await
            .expect("the clone");
        borrow_objects(&tree, &dirs.path().join("elsewhere"));
        std::fs::write(tree.join("kept.txt"), "not pushed yet\n").unwrap();
        let requests = || (server.authorized_requests(), server.refused_requests());
        let before = requests();

        let refreshed = engine
            .fetch_and_checkout_in_volume(&b, &volume, pat(&secret))
            .await
            .map(|_| ());
        let prepared = engine
            .check_out_work_branch_in_volume(
                &b,
                &volume,
                "work",
                &RunTreePreparation::default(),
                pat(&secret),
            )
            .await
            .map(|_| ());
        let listed = engine
            .commits_to_push_in_volume(&b, &volume, Some("main"), None)
            .await
            .map(|_| ());
        let pushed = engine
            .push_in_volume(&b, &volume, Some("main"), None, pat(&secret))
            .await
            .map(|_| ());
        let landed = engine
            .land_in_volume(&b, &volume, "main", "other", None, pat(&secret))
            .await
            .map(|_| ());
        for (act, answer) in [
            ("refresh", refreshed),
            ("work branch", prepared),
            ("list of commits", listed),
            ("push", pushed),
            ("landing", landed),
        ] {
            let refusal = answer.map_err(|e| e.to_string()).expect_err(act);
            assert!(refusal.contains(BORROWS), "{act}: {refusal}");
        }
        assert_eq!(requests(), before, "a refused step reached the remote");
        assert_eq!(
            std::fs::read_to_string(tree.join("kept.txt")).unwrap(),
            "not pushed yet\n"
        );
    }

    /// The same for a tree on a host directory.
    #[tokio::test]
    async fn an_in_process_act_refuses_a_tree_that_takes_objects_from_another_repository() {
        use crate::application::git_repo_service::{land_to_remote, push_to_remote};
        let secret = marker("Kq");
        let server = GitTestServer::start(USER, &secret);
        let dirs = tempfile::tempdir().unwrap();
        let tree = dirs.path().join("repo");
        let b = binding(&server.url(), &seaweed_volume(), CloneStrategy::Libgit2);
        let executor = test_executor(dirs.path());
        executor
            .clone_libgit2(&b, &tree, pat(&secret), false)
            .await
            .expect("the clone");
        borrow_objects(&tree, &dirs.path().join("elsewhere"));
        let requests = || (server.authorized_requests(), server.refused_requests());
        let before = requests();

        let refreshed = executor
            .fetch_and_checkout(&b, &tree, pat(&secret))
            .await
            .map(|_| ())
            .map_err(|e| e.to_string());
        let (url, for_push, for_landing) = (b.repo_url.clone(), pat(&secret), pat(&secret));
        let (pushed, landed) = tokio::task::spawn_blocking(move || {
            let main = Some("main".to_string());
            (
                push_to_remote(&tree, &url, "origin", main, None, for_push, &[])
                    .map(|_| ())
                    .map_err(|e| e.to_string()),
                land_to_remote(&tree, &url, "main", "other", None, for_landing, &[])
                    .map(|_| ())
                    .map_err(|e| e.to_string()),
            )
        })
        .await
        .unwrap();
        for (act, answer) in [
            ("refresh", refreshed),
            ("push", pushed),
            ("landing", landed),
        ] {
            let refusal = answer.expect_err(act);
            assert!(refusal.contains(BORROWS), "{act}: {refusal}");
        }
        assert_eq!(requests(), before, "a refused act reached the remote");
    }

    /// What a card shows of a push, read from a volume and from a host
    /// directory: both commits with their author, whatever the tree's own
    /// settings and grafts say.
    #[tokio::test]
    async fn the_commits_a_push_sends_are_listed_whatever_the_tree_sets() {
        use crate::application::git_repo_service::blocking_commits_to_push;
        let secret = marker("Kq");
        let server = GitTestServer::start(USER, &secret);
        let dirs = tempfile::tempdir().unwrap();
        let engine = engine_in(dirs.path(), HostShellRunner::new());
        let tree = dirs.path().join("ws/repo");
        let volume = seaweed_volume();
        let b = binding(&server.url(), &volume, ephemeral());
        engine
            .clone_into_volume(&b, &volume, pat(&secret), true)
            .await
            .expect("the clone");
        let since = engine
            .check_out_work_branch_in_volume(
                &b,
                &volume,
                "work",
                &RunTreePreparation::default(),
                pat(&secret),
            )
            .await
            .expect("the work branch")
            .started_from;
        let mut commits = Vec::new();
        for name in ["one", "two"] {
            std::fs::write(tree.join(name), "a line\n").unwrap();
            let commit = engine
                .commit_in_volume(&volume, name, "Jane Person", "jane@example.invalid", &[])
                .await
                .expect("the commit")
                .expect("a change to commit");
            commits.push(commit);
        }
        let (one, two) = (&commits[0], &commits[1]);

        // Settings no git reads past, and a second commit without a parent.
        let config = tree.join(".git/config");
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str("[core]\n\trepositoryformatversion = 99\n");
        std::fs::write(&config, text).unwrap();
        std::fs::create_dir_all(tree.join(".git/info")).unwrap();
        std::fs::write(tree.join(".git/info/grafts"), format!("{two}\n")).unwrap();

        let sent = CommitsToPush {
            branch: "work".to_string(),
            head: two.clone(),
            count: 2,
            newest: vec![
                commit_line(two, "Jane Person", "two"),
                commit_line(one, "Jane Person", "one"),
            ],
        };
        let requests = || (server.authorized_requests(), server.refused_requests());
        let before = requests();
        let by_step = engine
            .commits_to_push_in_volume(&b, &volume, Some("work"), Some(&since))
            .await
            .map_err(|e| e.to_string());
        assert_eq!(by_step.as_ref(), Ok(&sent), "on a volume");
        let in_process = blocking_commits_to_push(&tree, &server.url(), Some("work"), Some(&since))
            .map_err(|e| e.to_string());
        assert_eq!(in_process.as_ref(), Ok(&sent), "on a host directory");
        assert_eq!(requests(), before, "a list of commits reached the remote");
    }

    /// Write the tree's commit graph, in which `commit` has no parent.
    fn graph_without_parent(tree: &Path, commit: &str) {
        let written = std::process::Command::new("git")
            .arg("-C")
            .arg(tree)
            .args(["commit-graph", "write", "--reachable"])
            .status()
            .unwrap();
        assert!(written.success());
        let path = tree.join(".git/objects/info/commit-graph");
        let mut graph = std::fs::read(&path).unwrap();
        // Eight bytes, then a table of chunks: a name and where it starts.
        let start_of = |name: &[u8]| {
            let entry = graph[8..]
                .as_chunks::<12>()
                .0
                .iter()
                .find(|e| e.starts_with(name));
            let at: [u8; 8] = entry.expect("the chunk")[4..].try_into().unwrap();
            u64::from_be_bytes(at) as usize
        };
        let (ids, commits) = (start_of(b"OIDL"), start_of(b"CDAT"));
        let id = Oid::from_str(commit).unwrap();
        let row = graph[ids..commits]
            .as_chunks::<20>()
            .0
            .iter()
            .position(|have| have.as_slice() == id.as_bytes())
            .expect("the commit is in the graph");
        // Its tree, then its first parent.
        let parent = commits + row * 36 + 20;
        graph[parent..parent + 4].copy_from_slice(&0x7000_0000_u32.to_be_bytes());
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, graph).unwrap();
    }

    /// The parents of a commit are what the commit says, whatever another
    /// file of the tree says, also when the remote has them all already, as
    /// for a landing after a push of the work branch.
    #[tokio::test]
    async fn the_commits_listed_are_those_the_commits_themselves_name() {
        use crate::application::git_repo_service::blocking_commits_to_push;
        for file in ["shallow", "commit-graph"] {
            let secret = marker("Kq");
            let server = GitTestServer::start(USER, &secret);
            let dirs = tempfile::tempdir().unwrap();
            let engine = engine_in(dirs.path(), HostShellRunner::new());
            let tree = dirs.path().join("ws/repo");
            let volume = seaweed_volume();
            let b = binding(&server.url(), &volume, ephemeral());
            engine
                .clone_into_volume(&b, &volume, pat(&secret), file == "shallow")
                .await
                .expect("the clone");
            let since = engine
                .check_out_work_branch_in_volume(
                    &b,
                    &volume,
                    "work",
                    &RunTreePreparation::default(),
                    pat(&secret),
                )
                .await
                .expect("the work branch")
                .started_from;
            let mut commits = Vec::new();
            for name in ["one", "two"] {
                std::fs::write(tree.join(name), "a line\n").unwrap();
                let commit = engine
                    .commit_in_volume(&volume, name, "Jane Person", "jane@example.invalid", &[])
                    .await
                    .expect("the commit")
                    .expect("a change to commit");
                commits.push(commit);
            }
            let (one, two) = (&commits[0], &commits[1]);
            engine
                .push_in_volume(&b, &volume, Some("work"), None, pat(&secret))
                .await
                .expect("the push of the work branch");

            match file {
                "shallow" => std::fs::write(tree.join(".git/shallow"), format!("{two}\n")).unwrap(),
                _ => graph_without_parent(&tree, two),
            }

            let sent = CommitsToPush {
                branch: "work".to_string(),
                head: two.clone(),
                count: 2,
                newest: vec![
                    commit_line(two, "Jane Person", "two"),
                    commit_line(one, "Jane Person", "one"),
                ],
            };
            let by_step = engine
                .commits_to_push_in_volume(&b, &volume, Some("work"), Some(&since))
                .await
                .map_err(|e| e.to_string());
            assert_eq!(by_step.as_ref(), Ok(&sent), "{file}, on a volume");
            let list = || {
                blocking_commits_to_push(&tree, &server.url(), Some("work"), Some(&since))
                    .map_err(|e| e.to_string())
            };
            assert_eq!(list().as_ref(), Ok(&sent), "{file}, on a host directory");

            // A commit the tree no longer holds cannot be shown, so nothing is.
            let gone = tree.join(".git/objects").join(&one[..2]).join(&one[2..]);
            std::fs::remove_file(gone).unwrap();
            assert!(list().is_err(), "{file}: a list without {one}");
        }
    }

    /// Whoever made a commit chose its first line and its author's name. A
    /// card shows them without the characters that are not shown themselves
    /// and change how the line reads.
    #[test]
    fn a_commits_line_holds_no_control_or_direction_character() {
        assert_eq!(
            commit_line(
                "0123456789abcdef",
                "Jane\u{202e} \u{200f}Person",
                "\u{2066}fix\u{1b}[2K the\r bug\u{2069}\u{2028}",
            ),
            "0123456789ab fix[2K the bug (Jane Person)"
        );
        // Letters of every script stay.
        assert_eq!(
            commit_line("0123456789abcdef", "\u{05d3}\u{05e0}", "\u{4fee}\u{6b63}"),
            "0123456789ab \u{4fee}\u{6b63} (\u{05d3}\u{05e0})"
        );
    }

    #[test]
    fn a_logged_address_holds_no_user_info_and_no_query() {
        for (address, logged) in [
            (
                "https://github.com:8443/o/r.git",
                "https://github.com:8443/o/r.git",
            ),
            (
                "https://host.example/o/r.git?access_token=mark-1#mark-2",
                "https://host.example/o/r.git",
            ),
            (
                "https://mark-1:mark-2@host.example/o/r.git",
                "https://host.example/o/r.git",
            ),
            (
                "https://mark-1:mark-2@host.example:port/o/r.git",
                "[unparseable-url]",
            ),
            ("git@github.com:o/r.git", "git@github.com:o/r.git"),
            ("mark-1:mark-2@host.example:o/r.git", "[unparseable-url]"),
            ("mark-1@host.example:o/r.git?mark-2", "host.example:o/r.git"),
            ("file:///srv/r.git", "file:///srv/r.git"),
        ] {
            assert_eq!(address_for_log(address), logged);
        }
    }

    /// An address that can be read as naming two hosts is not logged at all.
    #[test]
    fn a_logged_address_that_names_two_hosts_is_not_shown() {
        for address in [
            "https://mark-1?x@host.example/o/r.git",
            "https://mark-1#x@host.example/o/r.git",
            "https://mark-1\\x@host.example/o/r.git",
            "https://mark-1/x@host.example/o/r.git",
            "git@host.example:o/r.git?x=y@mark-1",
        ] {
            assert_eq!(address_for_log(address), "[unparseable-url]", "{address}");
        }
        let plain = "https://host.example/o/r@v1.git";
        assert_eq!(address_for_log(plain), plain);
    }

    /// The same for an address inside a text of git's, up to its last '@';
    /// the rest of the text is kept.
    #[test]
    fn an_address_that_names_two_hosts_is_taken_out_of_a_text() {
        for address in [
            "https://mark-1?x@host.example/o/r.git",
            "https://mark-1/x@host.example/o/r.git",
            "https://u:mark-1@mark-2/x@host.example/o/r.git",
            "https:///mark-1@host.example/o/r.git",
        ] {
            let text = format!("fatal: unable to access '{address}/': no answer");
            assert_eq!(
                redact_git_output(&text, &[]),
                "fatal: unable to access 'https://[REDACTED]@host.example/o/r.git/': no answer",
                "{address}"
            );
        }
        assert_eq!(
            redact_git_output("at http://localhost:5173/@vite/client:1", &[]),
            "at http://[REDACTED]@vite/client:1"
        );
        for plain in [
            "see https://host.example/o/r@v1.git and http://localhost:81/r.git",
            "at file:///srv/r@v1/a.js, webpack:///./@scope/b.js",
            "a :// b://, c@d ://",
        ] {
            assert_eq!(redact_git_output(plain, &[]), plain);
        }
    }

    /// Every address in one run of text is looked at, not only the first.
    #[test]
    fn each_address_of_a_run_of_text_loses_its_user_info() {
        let text = "https://u:mark-1@a.example/x,https://b.example/y,https://mark-2@c.example/z";
        let shown = redact_git_output(text, &[]);
        assert_eq!(
            shown,
            "https://[REDACTED]@a.example/x,https://b.example/y,https://[REDACTED]@c.example/z"
        );
        assert_eq!(
            redact_git_output("at a.b://c.d://u:mark-3@e.example/r", &[]),
            "at a.b://c.d://[REDACTED]@e.example/r"
        );
    }

    /// A long text that is one run without a space is read once, however many
    /// addresses it could hold.
    #[test]
    fn a_long_run_of_text_is_read_once() {
        const LENGTH: usize = 256 * 1024;
        let colons = "://".repeat(LENGTH / 3);
        let hosts = "a.b://".repeat(LENGTH / 6);
        for (text, expected) in [
            (colons.clone(), colons),
            (format!("{hosts}@"), format!("{hosts}[REDACTED]@")),
        ] {
            let started = std::time::Instant::now();
            let shown = redact_git_output(&text, &[]);
            let took = started.elapsed();
            assert!(shown == expected, "another text came back");
            assert!(took < std::time::Duration::from_secs(2), "{took:?}");
        }
    }

    /// A git step's runner whose git reached no host.
    struct NoHostRunner;

    #[async_trait::async_trait]
    impl ContainerStepRunner for NoHostRunner {
        async fn run_step(
            &self,
            _config: ContainerStepConfig,
        ) -> Result<ContainerStepResult, ContainerStepError> {
            Ok(ContainerStepResult {
                exit_code: 128,
                stdout: String::new(),
                stderr: "fatal: Could not resolve host: mark-1\n".to_string(),
                duration_ms: 1,
                collected: Vec::new(),
            })
        }
    }

    /// A git step's runner whose git repeats this address and was refused.
    struct RefusedRunner(&'static str);

    #[async_trait::async_trait]
    impl ContainerStepRunner for RefusedRunner {
        async fn run_step(
            &self,
            _config: ContainerStepConfig,
        ) -> Result<ContainerStepResult, ContainerStepError> {
            Ok(ContainerStepResult {
                exit_code: 128,
                stdout: String::new(),
                stderr: format!("fatal: unable to access '{}/': error 403\n", self.0),
                duration_ms: 1,
                collected: Vec::new(),
            })
        }
    }

    /// What each git step of a repository at `address` says when it fails as
    /// `runner` does.
    async fn step_errors(
        runner: Arc<dyn ContainerStepRunner>,
        address: &str,
    ) -> Vec<(&'static str, String)> {
        let dirs = tempfile::tempdir().unwrap();
        let engine = EphemeralCliEngine::new(runner, Arc::new(NfsVolumeRegistry::new()));
        let executor = GitCloneExecutor {
            cli_engine: Some(Arc::new(engine)),
            ..test_executor(dirs.path())
        };
        let volume = seaweed_volume();
        let tree = RunTreePreparation::default();
        let b = binding(address, &volume, ephemeral());
        let cloned = executor.clone_ephemeral(&b, &volume, None, true).await;
        let fetched = executor.fetch_ephemeral(&b, &volume, None).await;
        let branched = executor
            .work_branch_ephemeral(&b, &volume, "work", &tree, None)
            .await;
        let pushed = executor
            .push_ephemeral(&b, &volume, Some("work"), None, None)
            .await;
        let landed = executor
            .land_ephemeral(&b, &volume, "work", "main", None, None)
            .await;
        let committed = executor
            .commit_ephemeral(&b, &volume, "m", "A", "a@example.invalid")
            .await;
        let compared = executor.diff_ephemeral(&b, &volume, false).await;
        let looked_at = executor.head_and_status_ephemeral(&b, &volume).await;
        [
            ("clone", cloned.err()),
            ("fetch", fetched.err()),
            ("branch", branched.err()),
            ("push", pushed.err()),
            ("landing", landed.err()),
            ("commit", committed.err()),
            ("diff", compared.err()),
            ("status", looked_at.err()),
        ]
        .into_iter()
        .map(|(act, error)| (act, error.expect(act).to_string()))
        .collect()
    }

    /// What git took for the host of an address that names two is in no error
    /// of a git step; for any other address the error says what git said.
    #[tokio::test]
    async fn a_failed_git_step_names_no_host_of_an_address_that_names_two() {
        for (address, shown) in [
            ("https://mark-1?x@host.example/o/r.git", false),
            ("https://mark-1/x@host.example/o/r.git", false),
            ("https://mark-1.example/o/r.git", true),
        ] {
            for (act, error) in step_errors(Arc::new(NoHostRunner), address).await {
                assert_eq!(error.contains("mark-1"), shown, "{act}, {address}: {error}");
                assert_eq!(error.contains("not shown"), !shown, "{act}: {error}");
            }
        }
    }

    /// The error of a git step names the address without its query and its
    /// fragment.
    #[tokio::test]
    async fn a_failed_git_step_names_its_address_without_query_and_fragment() {
        for (address, given) in [
            (
                "https://host.example/o/r.git?access_token=mark-1",
                "https://host.example/o/r.git?access_token=mark-1",
            ),
            (
                "https://host.example/o/r.git?any=mark-1#mark-2",
                "https://host.example/o/r.git?any=mark-1#mark-2",
            ),
            (
                "https://user:word@host.example/o/r.git?any=mark-1",
                "https://host.example/o/r.git?any=mark-1",
            ),
            (
                "git@host.example:o/r.git?any=mark-1",
                "git@host.example:o/r.git?any=mark-1",
            ),
        ] {
            for (act, error) in step_errors(Arc::new(RefusedRunner(given)), address).await {
                assert!(!error.contains("mark-"), "{act}, {address}: {error}");
                assert!(error.contains("o/r.git[REDACTED]"), "{act}: {error}");
            }
        }
    }

    /// The same for a clone and a refresh in this process.
    #[tokio::test]
    async fn a_failed_in_process_call_names_its_address_without_its_query() {
        let dirs = tempfile::tempdir().unwrap();
        let (tree, target) = (dirs.path().join("tree"), dirs.path().join("clone"));
        Repository::init(&tree).unwrap();
        let address = format!("file://{}/none.git?any=mark-1", dirs.path().display());
        let b = binding(&address, &seaweed_volume(), CloneStrategy::Libgit2);
        let executor = test_executor(dirs.path());
        let cloned = executor.clone_libgit2(&b, &target, None, false).await;
        let fetched = executor.fetch_and_checkout(&b, &tree, None).await;
        for (act, error) in [("clone", cloned.err()), ("fetch", fetched.err())] {
            let error = error.expect(act).to_string();
            assert!(!error.contains("mark-1"), "{act}: {error}");
        }
    }

    /// The same for a clone and a refresh in this process.
    #[tokio::test]
    async fn a_failed_in_process_call_names_no_host_of_an_address_that_names_two() {
        let dirs = tempfile::tempdir().unwrap();
        let (tree, target) = (dirs.path().join("tree"), dirs.path().join("clone"));
        Repository::init(&tree).unwrap();
        // Nothing listens on port 1.
        let address = "http://localhost:1/x@host.example/o/r.git";
        let b = binding(address, &seaweed_volume(), CloneStrategy::Libgit2);
        let executor = test_executor(dirs.path());
        let cloned = executor.clone_libgit2(&b, &target, None, false).await;
        let fetched = executor.fetch_and_checkout(&b, &tree, None).await;
        for (act, error) in [("clone", cloned.err()), ("fetch", fetched.err())] {
            let error = error.expect(act).to_string();
            assert!(!error.contains("localhost"), "{act}: {error}");
            assert!(error.contains("not shown"), "{act}: {error}");
        }
    }

    /// The helper is git's for the URL's own server alone, and a step's
    /// remote line is taken out of its standard error, the rest left as it
    /// was.
    #[test]
    fn a_step_names_its_server_and_its_remote_line_is_taken_out() {
        for (url, server) in [
            ("https://github.com/o/r.git", Some("https://github.com")),
            ("http://127.0.0.1:81/r.git", Some("http://127.0.0.1:81")),
            ("git@github.com:o/r.git", None),
            ("file:///srv/r.git", None),
        ] {
            assert_eq!(server_of(url).as_deref(), server, "{url}");
        }
        let mut stderr = format!("before\n{REMOTE_LINE}https://github.com/o/r.git\nafter\n");
        assert_eq!(
            take_remote_line(&mut stderr).as_deref(),
            Some("https://github.com/o/r.git")
        );
        assert_eq!(stderr, "before\nafter\n");
        assert_eq!(take_remote_line(&mut stderr), None);
        assert_eq!(stderr, "before\nafter\n");
    }

    // ── SSH host keys ────────────────────────────────────────────────────

    /// A binding to the test SSH server whose host keys are `keys`.
    fn ssh_binding(
        server: &SshTestServer,
        keys: &[String],
        volume: &Volume,
        strategy: CloneStrategy,
    ) -> GitRepoBinding {
        binding(&server.url(), volume, strategy).with_ssh_host_keys(
            keys.iter()
                .map(|k| SshHostKey::parse(k).expect("a test host key parses"))
                .collect(),
        )
    }

    fn deploy_key(server: &SshTestServer) -> Option<ResolvedCredential> {
        Some(ResolvedCredential::SshKey {
            private_key_pem: SensitiveString::new(server.client_key()),
            passphrase: None,
        })
    }

    fn shell_engine(dirs: &Path) -> (EphemeralCliEngine, std::path::PathBuf) {
        let workspace = dirs.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let scratch = dirs.join("scratch").join("aegis-git");
        std::fs::create_dir_all(scratch.parent().unwrap()).unwrap();
        let engine = EphemeralCliEngine::new(
            Arc::new(HostShellRunner::new()),
            Arc::new(NfsVolumeRegistry::new()),
        )
        .with_paths(EphemeralCliPaths {
            workspace: workspace.display().to_string(),
            scratch: scratch.display().to_string(),
        });
        (engine, workspace)
    }

    /// The clone step checks the host's key against the binding's before it
    /// offers the deploy key: a host presenting any other key is refused
    /// before it is asked to authenticate anything, and the host with the
    /// binding's key is cloned from.
    #[tokio::test]
    async fn clone_step_checks_the_host_key_before_offering_the_deploy_key() {
        let test = "clone_step_checks_the_host_key_before_offering_the_deploy_key";
        let Some(server) = SshTestServer::start(test) else {
            return;
        };
        let volume = seaweed_volume();

        let dirs = tempfile::tempdir().unwrap();
        let (engine, _) = shell_engine(dirs.path());
        let refused = engine
            .clone_into_volume(
                &ssh_binding(&server, &[server.other_host_key()], &volume, ephemeral()),
                &volume,
                deploy_key(&server),
                true,
            )
            .await;
        let asked = server.authentication_requests();
        assert!(
            asked == 0,
            "the clone step offered a credential to a host whose key is not the binding's: \
             {asked} authentication request(s)"
        );
        assert!(
            refused.is_err(),
            "the clone step cloned from a host whose key is not the binding's"
        );

        let dirs = tempfile::tempdir().unwrap();
        let (engine, _) = shell_engine(dirs.path());
        let sha = engine
            .clone_into_volume(
                &ssh_binding(&server, &[server.host_key()], &volume, ephemeral()),
                &volume,
                deploy_key(&server),
                true,
            )
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "the clone step from the host with the binding's key failed: {e}\n{}",
                    server.log()
                )
            });
        assert_eq!(sha.answer, server.head(), "cloned the wrong commit");
        assert!(
            server.authentication_requests() > 0,
            "the server logs no authentication request, so the check above proves nothing"
        );
    }

    /// The in-process clone, fetch and push check the host's key against the
    /// binding's before they offer the deploy key.
    #[tokio::test]
    async fn libgit2_checks_the_host_key_before_offering_the_deploy_key() {
        use crate::application::git_repo_service::push_to_remote;
        let test = "libgit2_checks_the_host_key_before_offering_the_deploy_key";
        let Some(server) = SshTestServer::start(test) else {
            return;
        };
        let volume = seaweed_volume();
        let dirs = tempfile::tempdir().unwrap();
        let executor = test_executor(dirs.path());
        let wrong = ssh_binding(
            &server,
            &[server.other_host_key()],
            &volume,
            CloneStrategy::Libgit2,
        );
        let right = ssh_binding(
            &server,
            &[server.host_key()],
            &volume,
            CloneStrategy::Libgit2,
        );

        let refused = executor
            .clone_libgit2(
                &wrong,
                &dirs.path().join("wrong"),
                deploy_key(&server),
                true,
            )
            .await;
        let asked = server.authentication_requests();
        assert!(
            asked == 0,
            "the in-process clone offered a credential to a host whose key is not the binding's: \
             {asked} authentication request(s)"
        );
        assert!(
            refused.is_err(),
            "the in-process clone cloned from a host whose key is not the binding's"
        );

        let target = dirs.path().join("right");
        let sha = executor
            .clone_libgit2(&right, &target, deploy_key(&server), false)
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "the in-process clone from the host with the binding's key failed: {e}\n{}",
                    server.log()
                )
            });
        assert_eq!(sha.answer, server.head(), "cloned the wrong commit");
        let asked = server.authentication_requests();
        assert!(
            asked > 0,
            "the server logs no authentication request, so the check above proves nothing"
        );

        let refused = executor
            .fetch_and_checkout(&wrong, &target, deploy_key(&server))
            .await;
        assert!(
            refused.is_err() && server.authentication_requests() == asked,
            "the fetch offered a credential to a host whose key is not the binding's"
        );
        executor
            .fetch_and_checkout(&right, &target, deploy_key(&server))
            .await
            .unwrap_or_else(|e| {
                panic!("the fetch from the host with the binding's key failed: {e}")
            });

        let asked = server.authentication_requests();
        for (binding, lands) in [(&wrong, false), (&right, true)] {
            let target = target.clone();
            let keys = binding.ssh_host_keys.clone();
            let repo_url = binding.repo_url.clone();
            let credential = deploy_key(&server);
            let pushed = tokio::task::spawn_blocking(move || {
                push_to_remote(
                    &target,
                    &repo_url,
                    "origin",
                    Some("main".into()),
                    None,
                    credential,
                    &keys,
                )
            })
            .await
            .unwrap();
            if lands {
                pushed.unwrap_or_else(|e| {
                    panic!("the push to the host with the binding's key failed: {e}")
                });
            } else {
                assert!(
                    pushed.is_err() && server.authentication_requests() == asked,
                    "the push offered a credential to a host whose key is not the binding's"
                );
            }
        }
    }

    /// Runs the clone step on the real container runner with three test-only
    /// changes: no volume (the clone lands in the container's `/tmp`), the
    /// host's network (to reach the loopback server), and, after the step's
    /// own script, a report on standard error of the cloned tree (as a tar)
    /// and of whether the credential's directory is still there. The report is
    /// taken off the result before the engine sees it.
    struct ReportingContainerRunner {
        inner: Arc<crate::infrastructure::container_step_runner::ContainerStepRunnerImpl>,
        workspace: String,
        scratch: String,
        tree: Mutex<Vec<u8>>,
        scratch_left: Mutex<Option<bool>>,
        seen: Mutex<Vec<ContainerStepConfig>>,
    }

    const REPORT: &str = "AEGIS-TEST-REPORT";

    #[async_trait::async_trait]
    impl ContainerStepRunner for ReportingContainerRunner {
        async fn run_step(
            &self,
            mut config: ContainerStepConfig,
        ) -> Result<ContainerStepResult, ContainerStepError> {
            self.seen.lock().unwrap().push(config.clone());
            config.volumes.clear();
            config.network_mode = Some("host".to_string());
            let script = config.command.pop().expect("a script");
            config.command.push(format!(
                "( {script}\n)\nrc=$?\n{{ echo {REPORT}; tar -C {ws} -cf - repo 2>/dev/null | base64; \
                 echo {REPORT}; if [ -e {scratch} ]; then echo left; else echo gone; fi; }} >&2\nexit $rc",
                ws = self.workspace,
                scratch = self.scratch,
            ));
            let mut result = self.inner.run_step(config).await?;
            if let Some((before, report)) = result.stderr.split_once(REPORT) {
                let (tar_b64, rest) = report.split_once(REPORT).unwrap_or((report, ""));
                use base64::Engine;
                let compact: String = tar_b64.chars().filter(|c| !c.is_whitespace()).collect();
                *self.tree.lock().unwrap() = base64::engine::general_purpose::STANDARD
                    .decode(compact)
                    .unwrap_or_default();
                *self.scratch_left.lock().unwrap() = Some(rest.trim() == "left");
                result.stderr = before.to_string();
            }
            Ok(result)
        }
    }

    /// The clone step in a real container, in each HTTPS arm and with a wrong
    /// credential: the clone authenticates (or fails, for the wrong one), and
    /// no part of the credential is in the container's configuration as the
    /// engine shows it, in any event published for the step, in the cloned
    /// tree, or in the error; the credential's directory is gone when the step
    /// ends. Needs a container engine (see `container_engine`).
    #[tokio::test]
    async fn clone_step_in_a_container_authenticates_and_leaves_no_credential() {
        let test = "clone_step_in_a_container_authenticates_and_leaves_no_credential";
        let Some(docker) = container_engine(test).await else {
            return;
        };
        for arm in ["https token", "token in the URL's user info", "wrong token"] {
            let secret = marker("Kq");
            let server = GitTestServer::start(
                USER,
                &if arm == "wrong token" {
                    marker("Rw")
                } else {
                    secret.clone()
                },
            );
            let (url, credential) = match arm {
                "token in the URL's user info" => (with_user_info(&server.url(), &secret), None),
                _ => (server.url(), pat(&secret)),
            };
            let bus = Arc::new(crate::infrastructure::event_bus::EventBus::new(256));
            let mut events = bus.subscribe();
            let paths = EphemeralCliPaths {
                workspace: "/tmp/aegis-ws".to_string(),
                scratch: "/tmp/aegis-git".to_string(),
            };
            let runner = Arc::new(ReportingContainerRunner {
                inner: container_runner(docker.clone(), bus.clone()),
                workspace: paths.workspace.clone(),
                scratch: paths.scratch.clone(),
                tree: Mutex::new(Vec::new()),
                scratch_left: Mutex::new(None),
                seen: Mutex::new(Vec::new()),
            });
            let engine =
                EphemeralCliEngine::new(runner.clone(), Arc::new(NfsVolumeRegistry::new()))
                    .with_paths(paths);
            let volume = seaweed_volume();
            let result = engine
                .clone_into_volume(
                    &binding(&url, &volume, ephemeral()),
                    &volume,
                    credential,
                    true,
                )
                .await;

            let seen = format!("{:?}", runner.seen.lock().unwrap());
            assert!(
                !holds_any_part_of(&seen, &secret),
                "{arm}: the clone step's configuration holds the credential"
            );
            let mut published = Vec::new();
            while let Ok(event) = events.try_recv() {
                published.push(serde_json::to_string(&event).unwrap_or_default());
            }
            assert!(
                !published.is_empty(),
                "{arm}: the runner published no event"
            );
            assert!(
                !published.iter().any(|e| holds_any_part_of(e, &secret)),
                "{arm}: an event published for the step holds the credential"
            );
            let tree = String::from_utf8_lossy(&runner.tree.lock().unwrap()).to_string();
            assert!(
                !holds_any_part_of(&tree, &secret),
                "{arm}: the cloned tree holds the credential"
            );
            assert_eq!(
                *runner.scratch_left.lock().unwrap(),
                Some(false),
                "{arm}: the credential's directory is still there after the step, \
                 or the step did not report"
            );
            if arm == "wrong token" {
                let error = match result {
                    Ok(_) => panic!("{arm}: a clone with a wrong credential succeeded"),
                    Err(e) => e.to_string(),
                };
                assert!(
                    !holds_any_part_of(&error, &secret),
                    "{arm}: the failed clone's error holds the credential"
                );
                assert!(
                    server.refused_requests() > 0,
                    "{arm}: the server refused nothing"
                );
            } else {
                let sha = result.unwrap_or_else(|e| panic!("{arm}: the clone failed: {e}"));
                assert_eq!(sha.answer, server.head(), "{arm}: cloned the wrong commit");
                assert!(
                    server.authorized_requests() > 0,
                    "{arm}: no request authenticated"
                );
                assert!(
                    tree.contains(&format!("url = {}", server.url())),
                    "{arm}: the cloned tree's .git/config does not name the repository's URL"
                );
            }
        }
    }

    /// A tree whose remote URL still holds user info (a clone made before
    /// it was taken off) loses it on push, and the remote keeps pointing
    /// where it did.
    #[test]
    fn push_takes_user_info_off_the_remote_url_and_leaves_it_pointing_where_it_did() {
        let dirs = tempfile::tempdir().unwrap();
        let repo = Repository::init(dirs.path()).unwrap();
        repo.remote(
            "origin",
            "https://u:Mk7-old-tree-marker@git.example.invalid/o/r.git",
        )
        .unwrap();
        repo.remote("mirror", "https://mirror.example.invalid/o/r.git")
            .unwrap();
        strip_remote_user_info(&repo, "origin").unwrap();
        strip_remote_user_info(&repo, "mirror").unwrap();
        strip_remote_user_info(&repo, "absent").unwrap();
        let origin = repo.find_remote("origin").unwrap();
        assert_eq!(
            origin.url().unwrap(),
            "https://git.example.invalid/o/r.git",
            "the remote's URL still holds user info, or points elsewhere"
        );
        let mirror = repo.find_remote("mirror").unwrap();
        assert_eq!(
            mirror.url().unwrap(),
            "https://mirror.example.invalid/o/r.git"
        );
        let config = std::fs::read_to_string(dirs.path().join(".git/config")).unwrap();
        assert!(
            !config.contains("Mk7-"),
            ".git/config still holds the user info"
        );
    }

    /// A git call's trace fields name the binding by its id, and the remote,
    /// where they name it, by its host and path.
    #[test]
    fn no_git_call_records_the_query_of_its_remote() {
        let dirs = tempfile::tempdir().unwrap();
        let volume = seaweed_volume();
        // Nobody listens there, and the executor has no engine for git steps:
        // each call fails once its span is made.
        let address = "http://127.0.0.1:1/o/r.git?any=Mk7-query-marker";
        let b = binding(address, &volume, ephemeral());
        let tree = dirs.path().join("tree");
        let ((), logs) = crate::presentation::test_log_capture::capture_logs(async {
            let executor = test_executor(dirs.path());
            let (b, v) = (&b, &volume);
            assert!(executor.clone_libgit2(b, &tree, None, true).await.is_err());
            assert!(executor.fetch_and_checkout(b, &tree, None).await.is_err());
            assert!(executor.clone_ephemeral(b, v, None, true).await.is_err());
            assert!(executor.fetch_ephemeral(b, v, None).await.is_err());
            let reset = RunTreePreparation::default();
            let branch = executor.work_branch_ephemeral(b, v, "work", &reset, None);
            assert!(branch.await.is_err());
            let pushed = executor.push_ephemeral(b, v, None, None, None);
            assert!(pushed.await.is_err());
            let landed = executor.land_ephemeral(b, v, "work", "main", None, None);
            assert!(landed.await.is_err());
        });
        let spans = logs.matches(&format!("binding_id={}", b.id)).count();
        assert_eq!(spans, 7, "{logs}");
        assert!(!logs.contains("Mk7-query-marker"), "{logs}");
        assert!(
            logs.contains("repo_url=http://127.0.0.1:1/o/r.git "),
            "{logs}"
        );
    }

    struct NoEvents;

    #[async_trait::async_trait]
    impl crate::domain::fsal::EventPublisher for NoEvents {
        async fn publish_storage_event(&self, _event: crate::domain::events::StorageEvent) {}
    }

    /// The executor with an FSAL over a temporary directory. The libgit2 path
    /// writes to the directory it is given and never reads the FSAL.
    fn test_executor(dir: &Path) -> GitCloneExecutor {
        use crate::infrastructure::event_bus::EventBus;
        use crate::infrastructure::repositories::InMemoryVolumeRepository;
        use crate::infrastructure::secrets_manager::TestSecretStore;
        use crate::infrastructure::storage::LocalHostStorageProvider;
        let bus = Arc::new(EventBus::new(16));
        let secrets = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            bus,
        ));
        let root = dir.join("fsal");
        std::fs::create_dir_all(&root).unwrap();
        let fsal = Arc::new(AegisFSAL::new(
            Arc::new(LocalHostStorageProvider::new(&root).unwrap()),
            Arc::new(InMemoryVolumeRepository::new()),
            Arc::new(parking_lot::RwLock::new(std::collections::HashMap::new())),
            Arc::new(NoEvents),
        ));
        GitCloneExecutor::new(secrets, fsal, None)
    }
}

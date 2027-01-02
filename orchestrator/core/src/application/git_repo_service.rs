// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Git Repository Binding Application Service (BC-7 Storage Gateway, ADR-081)
//!
//! [`GitRepoService`] — the primary interface for creating, listing,
//! cloning, refreshing, and deleting [`GitRepoBinding`]s. All business
//! logic lives here; the HTTP layer is a thin shell that translates
//! requests into command structs and maps errors onto status codes.
//!
//! ## A2 + A3 + B2 Scope
//!
//! | Method | Status |
//! |---|---|
//! | [`GitRepoService::create_binding`] | A2 — implemented |
//! | [`GitRepoService::create_and_clone`] | A2 — implemented (`create_binding`, and its clone begun) |
//! | [`GitRepoService::clone_repo`] | A2/A3 — implemented (HostPath + EphemeralCli) |
//! | [`GitRepoService::list_bindings`] | A2 — implemented |
//! | [`GitRepoService::get_binding`] | A2 — implemented |
//! | [`GitRepoService::delete_binding`] | A2 — implemented |
//! | [`GitRepoService::refresh_repo`] | A3 — implemented (fetch + checkout pin; a git step on non-HostPath volumes) |
//! | [`GitRepoService::handle_webhook`] | A3 — implemented (HMAC validated) |
//! | [`GitRepoService::commit`] | **B2 — implemented** (Canvas git-write; a git step on non-HostPath volumes) |
//! | [`GitRepoService::push`] | **B2 — implemented** (Canvas git-write; a git step on non-HostPath volumes) |
//! | [`GitRepoService::diff`] | **B2 — implemented** (Canvas git-write; a git step on non-HostPath volumes) |
//!
//! On a `HostPath` volume the tree is worked in process by libgit2; on any
//! other volume (SeaweedFS, OpenDAL, SEAL) by a git step, a container with
//! the volume mounted through the FUSE gateway (AEGIS ADR-136 G11).
//!
//! ## Keymaster Pattern
//!
//! Credentials never enter the binding row. The service resolves them
//! just-in-time from [`SecretsManager`] inside [`GitRepoService::clone_repo`]
//! / [`GitRepoService::refresh_repo`], passes them to [`GitCloneExecutor`],
//! and drops them immediately after the git operation returns.

use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use hmac::{Hmac, Mac};
use sha1::Sha1;
use sha2::Sha256;
use subtle::ConstantTimeEq;
use thiserror::Error;
use tracing::{error, info, instrument, warn};

use chrono::Utc;

use crate::application::credential_service::{CredentialError, CredentialManagementService};
use crate::application::git_clone_executor::{
    address_for_log, address_used, clone_credential, commit_line, redact_git_output,
    remote_secrets, said_of_remote, server_of, strip_remote_user_info, CloneError, CommitsToPush,
    Fetched, GitCloneExecutor, Reached, ResolvedCredential, SparseCone, VolumeLanding,
    WorkBranchCheckout, COMMITS_SHOWN, DEFAULT_BRANCH_NOT_KNOWN, GIT_STEP_KILL_AFTER,
    GIT_STEP_TIMEOUT, PUSH_FROM_A_VOLUME_GOES_TO_ORIGIN,
};
use crate::application::git_own_repository::{only_for, open_tree, OwnRepository};
use crate::application::git_ssh_key::{attach_ssh_credentials, check_ssh_host_key};
use crate::application::person_tier::PersonTiers;
use crate::application::stimulus_router::to_its_end;
use crate::application::user_volume_service::{
    clone_volume_size_for_tier, UserVolumeError, UserVolumeService, CLONE_VOLUME_NAME_PREFIX,
};
use crate::application::volume_manager::{CreateUserVolumeCommand, VolumeDeletion};
use crate::domain::credential::{
    CredentialBindingId, CredentialBindingRepository, CredentialStatus, CredentialType,
    UserCredentialBinding,
};
use crate::domain::execution::ServerChoice;
use crate::domain::git_host_keys::{host_keys_for, ssh_remote, SshHostKey};
use crate::domain::git_repo::{
    check_purge_pattern, default_work_branch, is_mountable_label, repository_name, same_repository,
    validate_repo_url, CloneStrategy, GitRef, GitRepoBinding, GitRepoBindingId,
    GitRepoBindingRepository, GitRepoEvent, GitRepoStatus, RemovalStart, RepositoryByUrl,
    RequestedRepository, RunAuthor, RunRepository, RunTreePreparation, TreeReset,
};
use crate::domain::git_repo_tier_limits::GitRepoTierLimits;
use crate::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
use crate::domain::repository::RepositoryError;
use crate::domain::run_hold::{RefreshClaim, RunHold, RunHoldStore, Taken};
use crate::domain::secrets::{AccessContext, SensitiveString, SensitiveUrl};
use crate::domain::shared_kernel::TenantId;
use crate::domain::volume::{
    AccessMode, Volume, VolumeBackend, VolumeMount, VolumeOwnership, VolumeStatus,
};
use crate::infrastructure::event_bus::EventBus;
use crate::infrastructure::secrets_manager::SecretsManager;

mod left_behind;
pub use left_behind::{LeftBehindError, LeftBehindRepository};

// ============================================================================
// Command Types
// ============================================================================

/// Audit 002 §4.37.13 — name of the OpenBao Transit key used to encrypt
/// webhook secrets at rest. The orchestrator pre-provisions this key at
/// startup; rotation is a Transit `rotate` operation that does not
/// invalidate ciphertexts encrypted with prior key versions.
const WEBHOOK_TRANSIT_KEY: &str = "webhook-secret";

/// Audit 002 §4.37.13 — compute the deterministic lookup hash that
/// replaces the previous `webhook_secret = $1` query path.
///
/// The cleartext is a `uuid::Uuid::new_v4().simple()` string (128 bits of
/// entropy), so a SHA-256 digest is computationally infeasible to
/// brute-force from DB-only access. We hex-encode the digest so the
/// lookup column type stays a plain `TEXT`.
fn compute_webhook_lookup_hash(cleartext: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(cleartext.as_bytes());
    hex::encode(digest)
}

/// Whether `event`, as `provider` names it (`X-GitHub-Event`,
/// `X-Gitlab-Event`, `X-Event-Key`), is a push: the only event that
/// refreshes a binding (ADR-081 SD3). An absent event is not a push.
pub fn is_push_event(provider: WebhookProvider, event: Option<&str>) -> bool {
    match (provider, event) {
        (WebhookProvider::GitHub, Some(event)) => event == "push",
        (WebhookProvider::GitLab, Some(event)) => event == "Push Hook",
        (WebhookProvider::Bitbucket, Some(event)) => {
            event == "repo:refs_changed" || event == "repo:push"
        }
        (_, None) => false,
    }
}

/// Request to create a new [`GitRepoBinding`].
///
/// Bundles all create-path inputs into a single struct so the service
/// signature stays within clippy's `too_many_arguments` limit.
#[derive(Debug, Clone)]
pub struct CreateGitRepoCommand {
    pub tenant_id: TenantId,
    pub owner: String,
    pub zaru_tier: ZaruTier,
    pub credential_binding_id: Option<CredentialBindingId>,
    /// May carry a token as user info; prints redacted.
    pub repo_url: SensitiveUrl,
    pub git_ref: GitRef,
    pub sparse_paths: Option<Vec<String>>,
    pub label: String,
    pub auto_refresh: bool,
    /// `true` (default) clones with `depth = 1`. Full-history clones
    /// require explicit opt-in; the binding keeps the choice.
    pub shallow: bool,
    /// The SSH host keys of the remote, as public key lines
    /// (`ssh-ed25519 AAAA…`). Required for an SSH remote on a host that is
    /// not well known; not allowed for an HTTPS remote.
    pub ssh_host_keys: Vec<String>,
    /// What the repository is for, in its owner's words.
    pub note: Option<String>,
}

impl CreateGitRepoCommand {
    /// Canonical default: shallow, no sparse, no auto-refresh.
    pub fn new(
        tenant_id: TenantId,
        owner: impl Into<String>,
        zaru_tier: ZaruTier,
        repo_url: impl Into<String>,
        label: impl Into<String>,
    ) -> Self {
        Self {
            tenant_id,
            owner: owner.into(),
            zaru_tier,
            credential_binding_id: None,
            repo_url: SensitiveUrl::new(repo_url),
            git_ref: GitRef::default(),
            sparse_paths: None,
            label: label.into(),
            auto_refresh: false,
            shallow: true,
            ssh_host_keys: Vec::new(),
            note: None,
        }
    }
}

// ============================================================================
// Errors
// ============================================================================

/// Service-layer errors. Handlers map these onto HTTP status codes.
#[derive(Debug, Error)]
pub enum GitRepoError {
    #[error("tier limit exceeded: {max} bindings allowed for this tier")]
    TierLimitExceeded { max: u32 },

    /// A feature the person's tier does not include: webhook refresh or
    /// sparse checkout on Free (ADR-081 SD6). Maps to HTTP `422` and the
    /// tool path's QuotaExceeded.
    #[error("{feature} is not included in this tier")]
    TierFeatureNotIncluded { feature: &'static str },

    #[error("git repo binding not found")]
    BindingNotFound,

    #[error("not owner")]
    NotOwned,

    /// The credential binding a git binding names is not an active
    /// credential binding of the caller's: another person's, a missing one,
    /// the caller's own one that is not `Active`, or an OAuth binding whose
    /// token can no longer be refreshed (AEGIS ADR-136 G2, G2a, G2c). Maps
    /// to HTTP `422 Unprocessable Entity` and the tool path's
    /// `INVALID_ARGUMENTS`.
    #[error("The credential named for this repository is not an active credential of yours.")]
    CredentialNotYours,

    /// A GitHub credential named for a repository that is not on
    /// github.com. Maps to HTTP `422 Unprocessable Entity` and the tool
    /// path's `INVALID_ARGUMENTS`.
    #[error("A GitHub credential is used only for a repository on github.com; this repository is on another host.")]
    GitHubCredentialElsewhere,

    /// The credential binding a git binding names is the caller's own active
    /// one, kept in another workspace than the repository's (AEGIS ADR-136
    /// G2, Update of 2026-12-30). Another person's, a missing one and an
    /// inactive one are [`GitRepoError::CredentialNotYours`], wherever they
    /// are kept. Maps as that refusal does.
    #[error("The credential named for this repository was added in another workspace. Add it in this workspace too to use it here.")]
    CredentialInAnotherWorkspace,

    /// A label that cannot be the directory the repository mounts at.
    /// Maps to HTTP `422`.
    #[error("The label {0:?} is the directory the repository mounts at: use letters, digits, '.', '_' or '-', and say what it is for in its note.")]
    LabelNotMountable(String),

    /// A repository in a team's workspace that is not used now: its team is
    /// not active, its person is not an active member of it, or either could
    /// not be read. The sentence does not say which; the log does. Maps to
    /// HTTP `409 Conflict` and the tool path's Conflict.
    #[error("This repository cannot be used in this workspace now.")]
    NotUsableNow,

    #[error("clone failed: {0}")]
    CloneFailed(String),

    #[error("repository error: {0}")]
    Repository(#[from] RepositoryError),

    #[error("secret resolution failed: {0}")]
    SecretResolutionFailed(String),

    /// The credential named for the repository is of a kind git cannot use.
    /// The sentence is for its person, who can name another.
    #[error("secret resolution failed: {0}")]
    NotForGit(&'static str),

    /// The service could not do the work at all: a fault of the
    /// orchestrator's own, not of the request. Maps to HTTP `500`.
    #[error("internal error: {0}")]
    Internal(String),

    #[error("url validation failed: {0}")]
    UrlValidationFailed(String),

    /// The SSH host keys given for a binding are missing, not keys, or given
    /// for a remote that is not reached over SSH. The message says what to
    /// send. Maps to HTTP `400 Bad Request`.
    #[error("{0}")]
    SshHostKeys(String),

    #[error("volume provisioning failed: {0}")]
    VolumeProvisioningFailed(String),

    #[error("webhook rejected: {0}")]
    WebhookRejected(String),

    #[error("not yet implemented: {0}")]
    NotYetImplemented(&'static str),

    /// Canvas git-write: `commit` invoked but the working tree has no
    /// staged changes relative to HEAD. Maps to HTTP `409 Conflict`.
    #[error("nothing to commit: working tree is clean")]
    NothingToCommit,

    /// Canvas git-write: HEAD is detached (no current branch), so `push`
    /// cannot auto-resolve a ref_name. Maps to HTTP `400 Bad Request`.
    ///
    /// **This variant currently has no producer**, and that is a recorded
    /// defect rather than an oversight in this file. `blocking_push` used to
    /// reach it from `Reference::shorthand()` returning `None`, but libgit2
    /// returns the direct `HEAD` reference for a detached head and its
    /// shorthand is the string `"HEAD"`, so the branch never fired; the only
    /// thing that produced `None` there was a non-UTF-8 reference name, which
    /// is a git failure and is now reported as [`Self::GitFailed`]. Making a
    /// detached head actually reach this variant needs an explicit
    /// `Repository::head_detached()` check and changes the HTTP status a client
    /// sees, so it is left to the owner. Pinned by
    /// `push_with_detached_head_reports_which_error`.
    #[error("repository HEAD is detached; no current branch to push")]
    NoHeadBranch,

    /// Canvas git-write: the binding is currently mid-refresh / mid-clone
    /// and cannot safely accept a commit / push / diff. Maps to HTTP
    /// `409 Conflict`.
    #[error("binding is busy (status: {0}); retry when Ready")]
    BindingBusy(String),

    /// Canvas git-write: a git2 operation failed inside
    /// [`GitRepoService::commit`] / [`GitRepoService::push`] /
    /// [`GitRepoService::diff`]. Maps to HTTP `502 Bad Gateway` (same
    /// class as [`Self::CloneFailed`]).
    #[error("git operation failed: {0}")]
    GitFailed(String),

    /// The binding is mounted in a run, which holds it until the run ends;
    /// refresh, delete, commit and push from outside that run are refused
    /// (AEGIS ADR-136 G4, G4a). Maps to HTTP `409 Conflict`.
    ///
    /// `by` is "a run", with the holder named after it where the record every
    /// node reads was asked (fourth Update of 2026-12-31).
    #[error("repository '{label}' is in use by {by}; try again when it has ended")]
    HeldByRun { label: String, by: String },

    /// The binding's volume is attached, so the binding is not removed. Maps
    /// to HTTP `409 Conflict` and the tool path's Conflict.
    #[error("the repository's volume is attached to work that is still running; try again when it has ended")]
    VolumeAttached,

    /// Running work mounts the binding's volume, so the binding is not
    /// removed. The sentence names the work of the caller's tenant. Maps to
    /// HTTP `409 Conflict` and the tool path's Conflict.
    #[error("{0}")]
    VolumeHeld(String),

    /// The remote refused a push as not a fast-forward: its branch has
    /// commits the tree does not (AEGIS ADR-136 G8, G8a). Nothing was
    /// pushed. Maps to HTTP `409 Conflict` and the tool path's Conflict.
    #[error("the remote branch '{branch}' has commits this run does not have; nothing was pushed")]
    RemoteAhead { branch: String },

    /// The branch to push no longer ends at the commit its person was shown
    /// before approving (AEGIS ADR-151). Nothing was pushed. Maps to HTTP
    /// `409 Conflict` and the tool path's Conflict.
    #[error(
        "{}",
        crate::application::tools::builtin_calendar::CHANGED_SINCE_APPROVED
    )]
    ChangedSinceShown,

    /// A landing's ref moved on the remote: its branch has commits the
    /// run's work branch does not (AEGIS ADR-141 F8). The work branch may
    /// have been pushed; the ref is unchanged. Maps to the tool path's
    /// Conflict.
    #[error(
        "the remote branch '{git_ref}' has commits this run does not have; nothing was landed"
    )]
    RefAhead { git_ref: String },

    /// A landing on a binding whose ref is a tag or a commit, refused before
    /// any push (AEGIS ADR-141 F8).
    #[error("a run lands only on a branch; '{git_ref}' is not one")]
    NotABranch { git_ref: String },

    /// What was asked was done, as the text held here says, and the
    /// repository's entry had gone when it was to be stored. Maps to HTTP
    /// `409 Conflict` and the tool path's Conflict.
    #[error("{0}, but this repository has since been removed from this workspace.")]
    DoneThenRemoved(&'static str),
}

impl From<UserVolumeError> for GitRepoError {
    fn from(e: UserVolumeError) -> Self {
        Self::VolumeProvisioningFailed(e.to_string())
    }
}

// ============================================================================
// The answer to a removal
// ============================================================================

/// The body the REST route and the tool answer the removal of a repository
/// with: `deletion` is what became of its volume.
pub fn repository_deletion_answer(deletion: VolumeDeletion) -> serde_json::Value {
    match deletion {
        VolumeDeletion::Deleted => serde_json::json!({"success": true}),
        VolumeDeletion::Owed => serde_json::json!({
            "success": true,
            "status": "deleting",
            "message": "The cloned files are being deleted, with any work in them that was not pushed.",
        }),
    }
}

// ============================================================================
// Webhook provider kinds
// ============================================================================

/// Inbound webhook provider. Controls HMAC algorithm and header lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebhookProvider {
    /// GitHub — `X-Hub-Signature-256: sha256=<hex>` over the raw body.
    GitHub,
    /// GitLab — `X-Gitlab-Token: <secret>` constant-time equality with
    /// the binding's `webhook_secret`.
    GitLab,
    /// Bitbucket — `X-Hub-Signature: sha1=<hex>` over the raw body
    /// (legacy BitBucket Server variant).
    Bitbucket,
}

/// Parsed authentication material extracted from a webhook request.
#[derive(Debug, Clone)]
pub struct WebhookAuth {
    pub provider: WebhookProvider,
    /// Raw `sha256=<hex>` / `sha1=<hex>` / `<token>` value as it appeared
    /// on the incoming header.
    pub signature: String,
}

// ============================================================================
// OAuth access tokens (AEGIS ADR-136 G1b, G2d)
// ============================================================================

/// Answers an `OAuth2` credential binding's access token: the stored one
/// while it is good for more than 60 seconds, otherwise a refreshed one (the
/// credential service's `access_token_for`). The git path reads an OAuth
/// binding's token only through this, never OpenBao field `value`.
#[async_trait]
pub trait OAuthAccessTokens: Send + Sync {
    async fn access_token_for(
        &self,
        binding_id: &CredentialBindingId,
    ) -> anyhow::Result<SensitiveString>;
}

/// [`OAuthAccessTokens`] over the credential service the daemon builds.
pub struct CredentialServiceTokens(pub Arc<dyn CredentialManagementService>);

#[async_trait]
impl OAuthAccessTokens for CredentialServiceTokens {
    async fn access_token_for(
        &self,
        binding_id: &CredentialBindingId,
    ) -> anyhow::Result<SensitiveString> {
        self.0.access_token_for(binding_id).await
    }
}

// ============================================================================
// The person a run's commits are authored as (AEGIS ADR-136 G5d)
// ============================================================================

/// Answers a person's name and email by their subject, from their profile
/// with the identity provider. `Ok(None)` when the provider holds no such
/// person, or none with an email; `Err` when it could not be asked.
#[async_trait]
pub trait PersonProfiles: Send + Sync {
    async fn name_and_email(&self, sub: &str) -> Result<Option<(String, String)>, String>;
}

/// What the daemon logs when a run's person's name and email could not be
/// read (AEGIS ADR-136 G5d): the run still starts, and commits as before.
pub const RUN_AUTHOR_UNREAD: &str =
    "the person's name and email could not be read; the run's commits carry the platform's author";

// ============================================================================
// Service
// ============================================================================

/// How often the process running a clone or refresh renews its binding's
/// lease ([`GitRepoBindingRepository::renew_lease`]).
pub const LEASE_EVERY: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// The longest a process renews one clone's or refresh's lease. A git step
/// ends within [`GIT_STEP_TIMEOUT`], and is killed inside its container at
/// [`GIT_STEP_KILL_AFTER`] whatever becomes of its runner; a clone or
/// refresh still running at twice the step's timeout is stuck, and its
/// lease is left to lapse so the binding is dealt with as interrupted.
pub const LEASE_LIMIT: std::time::Duration = GIT_STEP_TIMEOUT.saturating_mul(2);

/// How long after its last change a binding still `Cloning` or
/// `Refreshing` is one whose process died. The process running a clone or
/// refresh renews the binding's lease every [`LEASE_EVERY`], so a binding
/// past this has had no live process for longer than a git step's container
/// can outlive one ([`GIT_STEP_KILL_AFTER`]): no git step of it can still
/// run anywhere (`storage-faults`, 2026-12-12: a retry ran beside a live
/// step, whose `.git` lock files the retry's fetch step removes).
pub const INTERRUPTED_AFTER: std::time::Duration = GIT_STEP_KILL_AFTER
    .saturating_add(LEASE_EVERY)
    .saturating_add(std::time::Duration::from_secs(5 * 60));

/// How often a process looks for clones and refreshes whose process died.
pub const RECONCILE_EVERY: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// For how many workspaces a process retries interrupted clones and refreshes
/// side by side, one at a time for each.
const WORKSPACES_RETRIED_AT_ONCE: usize = 2;

/// Application service for [`GitRepoBinding`] lifecycle management.
pub struct GitRepoService {
    repo: Arc<dyn GitRepoBindingRepository>,
    volume_service: Arc<UserVolumeService>,
    clone_executor: Arc<GitCloneExecutor>,
    secret_manager: Arc<SecretsManager>,
    credential_repo: Option<Arc<dyn CredentialBindingRepository>>,
    /// Reads the team of a team's workspace, and whether a person is an
    /// active member of it, before a repository kept there is used. The
    /// daemon always sets it; absent, no such repository is used.
    team_members: Option<(
        Arc<dyn crate::domain::team::TeamRepository>,
        Arc<dyn crate::domain::team::MembershipRepository>,
    )>,
    /// Keeps on record which run uses a team's repository, and lists and
    /// removes those whose person is no longer a member. The daemon always
    /// sets it; absent, none is listed or removed.
    left_behind_store: Option<Arc<dyn crate::domain::left_behind_repository::LeftBehindStore>>,
    /// Answers an `OAuth2` binding's access token. Absent, a git binding
    /// naming an `OAuth2` credential is refused as not implemented.
    access_tokens: Option<Arc<dyn OAuthAccessTokens>>,
    /// Answers a run's person's name and email (AEGIS ADR-136 G5d). Absent,
    /// a run's commits carry the platform's author.
    person_profiles: Option<Arc<dyn PersonProfiles>>,
    /// Reads a binding owner's tier when a webhook for it arrives (ADR-081
    /// SD6; DEC-81 "A person's limits are their plan's"), so a binding made
    /// on Pro refreshes by webhook no more once its owner is on Free. The
    /// daemon always sets it; absent, a webhook is not tier-checked.
    person_tiers: Option<Arc<dyn PersonTiers>>,
    event_bus: Arc<EventBus>,
    /// Orchestrator identifier used in [`AccessContext`] audit rows.
    orchestrator_id: String,
    /// The run each held binding is mounted in (AEGIS ADR-136 G4a): the
    /// workflow execution, or the root agent execution. What this process
    /// mounts, kept in memory: a restart clears it. Who holds a binding is
    /// what `run_hold_store` says, where one is set.
    run_holds: std::sync::Mutex<std::collections::HashMap<GitRepoBindingId, uuid::Uuid>>,
    /// The holds as every node reads them, and where a refresh begins (AEGIS
    /// ADR-136, fourth Update of 2026-12-31). The daemon always sets it;
    /// absent, the holds are this process's own.
    run_hold_store: Option<Arc<dyn RunHoldStore>>,
    /// What each run's preparation did, kept until its first agent execution
    /// publishes it as narrative rows (AEGIS ADR-136 G5b, G13a) or the run
    /// is released.
    run_preparations:
        std::sync::Mutex<std::collections::HashMap<uuid::Uuid, Vec<PreparedRepository>>>,
    /// The service itself, set by [`GitRepoService::shared`], so a clone
    /// runs in its own task, outside the request that asked for it.
    this: std::sync::Weak<GitRepoService>,
    /// How often a clone or refresh renews its binding's lease
    /// ([`LEASE_EVERY`]; shorter in tests).
    lease_every: std::time::Duration,
}

/// A clone's or refresh's lease on its binding, renewed in its own task
/// every [`GitRepoService::lease_every`] until it is dropped or
/// [`LEASE_LIMIT`] has passed.
struct Lease(tokio::task::JoinHandle<()>);

impl Drop for Lease {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl GitRepoService {
    pub fn new(
        repo: Arc<dyn GitRepoBindingRepository>,
        volume_service: Arc<UserVolumeService>,
        clone_executor: Arc<GitCloneExecutor>,
        secret_manager: Arc<SecretsManager>,
        event_bus: Arc<EventBus>,
    ) -> Self {
        Self {
            repo,
            volume_service,
            clone_executor,
            secret_manager,
            credential_repo: None,
            left_behind_store: None,
            team_members: None,
            access_tokens: None,
            person_profiles: None,
            person_tiers: None,
            event_bus,
            orchestrator_id: "git-repo-service".to_string(),
            run_holds: std::sync::Mutex::new(std::collections::HashMap::new()),
            run_hold_store: None,
            run_preparations: std::sync::Mutex::new(std::collections::HashMap::new()),
            this: std::sync::Weak::new(),
            lease_every: LEASE_EVERY,
        }
    }

    /// Renew a clone's or refresh's lease every `every` instead of every
    /// [`LEASE_EVERY`].
    pub fn with_lease_every(mut self, every: std::time::Duration) -> Self {
        self.lease_every = every;
        self
    }

    /// Hold binding `id`'s lease while the clone or refresh running now
    /// lasts: renewed every [`GitRepoService::lease_every`] until the
    /// answered [`Lease`] is dropped, and never past [`LEASE_LIMIT`].
    fn hold_lease(&self, id: GitRepoBindingId) -> Lease {
        let repo = self.repo.clone();
        let every = self.lease_every;
        Lease(tokio::spawn(async move {
            let until = tokio::time::Instant::now() + LEASE_LIMIT;
            let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                if tokio::time::Instant::now() >= until {
                    warn!(binding_id = %id, "a clone or refresh outlasted its lease; it is left to lapse");
                    return;
                }
                match repo.renew_lease(&id).await {
                    Ok(true) => {}
                    Ok(false) => return,
                    Err(error) => {
                        warn!(binding_id = %id, %error, "a binding's lease could not be renewed")
                    }
                }
            }
        }))
    }

    /// Run `do_refresh` on `binding` in its own task, so it runs to its end
    /// however its caller goes: an HTTP request given up, a tool call
    /// cancelled (`storage-faults`, 2026-12-12: a refresh given up by its
    /// HTTP client after 120 s was dropped mid-step, its binding left
    /// `Refreshing` and its step's container running).
    async fn refresh_in_own_task(&self, binding: GitRepoBinding) -> Result<(), GitRepoError> {
        let this = self.itself()?;
        tokio::spawn(async move {
            let mut binding = binding;
            this.do_refresh(&mut binding, false).await
        })
        .await
        .map_err(|e| GitRepoError::Internal(format!("the refresh task ended: {e}")))?
    }

    /// The service, ready to use: shared, and holding its own handle so a
    /// clone a request asked for runs in its own task, finished however the
    /// request ends.
    pub fn shared(self) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            this: this.clone(),
            ..self
        })
    }

    /// The handle [`Self::shared`] gave the service.
    fn itself(&self) -> Result<Arc<Self>, GitRepoError> {
        self.this.upgrade().ok_or_else(|| {
            GitRepoError::Internal("the git repository service was not shared".to_string())
        })
    }

    /// Inject the credential-binding repository. When present, the
    /// service resolves private-repo credentials via the Keymaster
    /// pattern; absent, any binding that carries a
    /// `credential_binding_id` will fail with `NotYetImplemented`.
    pub fn with_credential_repo(mut self, repo: Arc<dyn CredentialBindingRepository>) -> Self {
        self.credential_repo = Some(repo);
        self
    }

    /// Inject the stores of teams and of their members, read before a
    /// repository in a team's workspace is used.
    pub fn with_team_members(
        mut self,
        teams: Arc<dyn crate::domain::team::TeamRepository>,
        memberships: Arc<dyn crate::domain::team::MembershipRepository>,
    ) -> Self {
        self.team_members = Some((teams, memberships));
        self
    }

    /// Inject the store that lists and removes a team's repositories whose
    /// person is no longer a member.
    pub fn with_left_behind_store(
        mut self,
        store: Arc<dyn crate::domain::left_behind_repository::LeftBehindStore>,
    ) -> Self {
        self.left_behind_store = Some(store);
        self
    }

    /// Inject the store of runs' holds that every node reads, so two runs
    /// that start on two nodes never work in one tree.
    pub fn with_run_holds(mut self, store: Arc<dyn RunHoldStore>) -> Self {
        self.run_hold_store = Some(store);
        self
    }

    /// Inject the reader of `OAuth2` bindings' access tokens (AEGIS ADR-136
    /// G2d).
    pub fn with_access_tokens(mut self, tokens: Arc<dyn OAuthAccessTokens>) -> Self {
        self.access_tokens = Some(tokens);
        self
    }

    /// Inject the reader of a run's person's name and email (AEGIS ADR-136
    /// G5d).
    pub fn with_person_profiles(mut self, profiles: Arc<dyn PersonProfiles>) -> Self {
        self.person_profiles = Some(profiles);
        self
    }

    /// Inject the reader of a person's tier, which a webhook consults for
    /// its binding's owner when it arrives (ADR-081 SD6). The daemon gives
    /// it the database reader, never a cached one (DEC-81: only the REST
    /// auth path caches a tier).
    pub fn with_person_tiers(mut self, tiers: Arc<dyn PersonTiers>) -> Self {
        self.person_tiers = Some(tiers);
        self
    }

    /// The author of `person`'s run (AEGIS ADR-136 G5d): their profile's
    /// name and email when both can stand in a commit, else none. A profile
    /// that cannot be read is logged and makes none.
    async fn run_author(&self, person: Option<&str>) -> Option<RunAuthor> {
        let (profiles, person) = (self.person_profiles.as_ref()?, person?);
        match profiles.name_and_email(person).await {
            Ok(found) => found.and_then(|(name, email)| RunAuthor::new(name, email)),
            Err(error) => {
                warn!(%error, "{RUN_AUTHOR_UNREAD}");
                None
            }
        }
    }

    /// Override the orchestrator identifier used in audit events.
    pub fn with_orchestrator_id(mut self, id: impl Into<String>) -> Self {
        self.orchestrator_id = id.into();
        self
    }

    // -----------------------------------------------------------------------
    // create_binding
    // -----------------------------------------------------------------------

    /// Validate the command, enforce tier limits, provision a persistent
    /// volume, and persist a new binding in [`GitRepoStatus::Pending`]. A
    /// binding that is not stored leaves no volume that was made for it.
    ///
    /// Nothing clones the binding yet, and a caller that stops waiting drops
    /// this where it stands: a request goes through
    /// [`Self::create_and_clone`].
    #[instrument(skip(self, cmd), fields(owner = %cmd.owner, repo_url = %address_for_log(cmd.repo_url.expose())))]
    pub async fn create_binding(
        &self,
        cmd: CreateGitRepoCommand,
    ) -> Result<GitRepoBinding, GitRepoError> {
        // The label is the directory the repository mounts at, checked
        // before anything is made; until it was checked here, a binding
        // with a label no run could mount was made and failed at mount.
        if !is_mountable_label(&cmd.label) {
            return Err(GitRepoError::LabelNotMountable(cmd.label.clone()));
        }
        // Read to validate its form.
        validate_repo_url(cmd.repo_url.expose()).map_err(GitRepoError::UrlValidationFailed)?;
        let ssh_host_keys = binding_host_keys(cmd.repo_url.expose(), &cmd.ssh_host_keys)?;

        // Only the caller's own active credential, checked before anything
        // is counted or provisioned (AEGIS ADR-136 G2, G2b).
        if let Some(cred_id) = &cmd.credential_binding_id {
            let credential = self
                .owned_active_credential(cred_id, &cmd.tenant_id, &cmd.owner)
                .await?;
            check_credential_host(&credential, cmd.repo_url.expose())?;
        }

        let limits = GitRepoTierLimits::for_tier(cmd.zaru_tier.clone());
        // Webhook refresh and sparse checkout are features of a tier,
        // refused before anything is counted or provisioned (ADR-081 SD6).
        if cmd.auto_refresh && !limits.auto_refresh {
            return Err(GitRepoError::TierFeatureNotIncluded {
                feature: "webhook refresh",
            });
        }
        let sparse = matches!(&cmd.sparse_paths, Some(paths) if !paths.is_empty());
        if sparse && !limits.sparse_checkout {
            return Err(GitRepoError::TierFeatureNotIncluded {
                feature: "sparse checkout",
            });
        }
        if let Some(max) = limits.max_bindings {
            let current = self.repo.count_by_owner(&cmd.tenant_id, &cmd.owner).await?;
            if current >= max {
                return Err(GitRepoError::TierLimitExceeded { max });
            }
        }

        // The clone volume counts against the bindings' allowance: a
        // `chat-attachments` volume given the tier's whole budget is shrunk
        // to the chat budget first (AEGIS ADR-136 Update G2c).
        self.volume_service
            .fit_chat_attachments_to_budget(&cmd.tenant_id, &cmd.owner, &cmd.zaru_tier)
            .await?;
        let clone_bytes =
            clone_volume_size_for_tier(&self.volume_service.tier_limits, &cmd.zaru_tier)
                .ok_or(UserVolumeError::UnknownTier)?;
        let volume = self
            .volume_service
            .create_volume(CreateUserVolumeCommand {
                tenant_id: cmd.tenant_id.clone(),
                owner_user_id: cmd.owner.clone(),
                // A full-history clone of a repository is a volume of its
                // own beside the shallow one, so it is named apart from it.
                label: if cmd.shallow {
                    format!("{CLONE_VOLUME_NAME_PREFIX}{}", cmd.label)
                } else {
                    format!("{CLONE_VOLUME_NAME_PREFIX}{}-full", cmd.label)
                },
                size_limit_bytes: clone_bytes,
                zaru_tier: cmd.zaru_tier.clone(),
            })
            .await?;

        let mut binding = match self.save_new_binding(&cmd, &volume, ssh_host_keys).await {
            Ok(binding) => binding,
            Err(e) => {
                self.discard_volume_made_for(&volume, &cmd.owner).await;
                return Err(e);
            }
        };
        self.drain_and_publish(&mut binding);
        info!(binding_id = %binding.id, volume_id = %volume.id, "git repo binding created");
        Ok(binding)
    }

    /// [`Self::create_binding`], and begin the binding's clone in a task of
    /// its own, which logs a clone that fails. Once asked for, both are
    /// carried to their end, also when the caller stops waiting: a request
    /// dropped between the two would leave a volume without a binding, or a
    /// binding that nothing clones.
    pub async fn create_and_clone(
        self: &Arc<Self>,
        cmd: CreateGitRepoCommand,
    ) -> Result<(GitRepoBinding, CloneTask), GitRepoError> {
        let service = self.clone();
        to_its_end(async move {
            let binding = service.create_binding(cmd).await?;
            let binding_id = binding.id;
            let clone = tokio::spawn(async move {
                let cloned = service.clone_repo(&binding_id).await;
                if let Err(error) = &cloned {
                    warn!(%binding_id, %error, "background clone failed");
                }
                cloned
            });
            Ok((binding, clone))
        })
        .await
    }

    /// Delete the volume that was made for a binding that was then not
    /// stored, so that it neither counts against `owner`'s quota nor holds its
    /// name. A failure is logged: the caller is told why the binding was not
    /// stored.
    async fn discard_volume_made_for(&self, volume: &Volume, owner: &str) {
        if let Err(error) = self.volume_service.delete_volume(&volume.id, owner).await {
            error!(
                volume_id = %volume.id,
                %error,
                "the volume of a repository that was not stored is left behind"
            );
        }
    }

    /// Build the binding `cmd` asks for on its `volume`, and store it.
    async fn save_new_binding(
        &self,
        cmd: &CreateGitRepoCommand,
        volume: &Volume,
        ssh_host_keys: Vec<SshHostKey>,
    ) -> Result<GitRepoBinding, GitRepoError> {
        // Generate a webhook secret whenever auto_refresh is requested.
        // The secret doubles as the `X-Aegis-Webhook-Secret` header value
        // routing the inbound event to its binding and as the HMAC key
        // for GitLab-style header-token verification.
        //
        // Audit 002 §4.37.13 — the cleartext is returned to the caller
        // (so they can configure the webhook in their git provider) but
        // is **never** persisted in plaintext. Encrypt the cleartext via
        // OpenBao Transit for at-rest storage, and persist a SHA-256
        // hash as a deterministic lookup index. The cleartext is
        // 128-bit random, so brute-forcing the hash from DB-only access
        // is computationally infeasible.
        let (webhook_secret, webhook_secret_ciphertext, webhook_lookup_hash) = if cmd.auto_refresh {
            let cleartext = uuid::Uuid::new_v4().simple().to_string();
            let ciphertext = self
                .secret_manager
                .encrypt(WEBHOOK_TRANSIT_KEY, cleartext.as_bytes())
                .await
                .map_err(|e| {
                    GitRepoError::SecretResolutionFailed(format!(
                        "transit-encrypt webhook secret: {e}"
                    ))
                })?;
            let hash = compute_webhook_lookup_hash(&cleartext);
            (Some(cleartext), Some(ciphertext), Some(hash))
        } else {
            (None, None, None)
        };

        // Pick a clone strategy based on the backing volume's backend.
        let provisional_strategy = match &volume.backend {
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
        };

        let mut binding = GitRepoBinding::new(
            cmd.tenant_id.clone(),
            cmd.credential_binding_id,
            cmd.repo_url.clone(),
            cmd.git_ref.clone(),
            cmd.sparse_paths.clone(),
            volume.id,
            cmd.label.clone(),
            provisional_strategy,
            cmd.auto_refresh,
            webhook_secret,
            webhook_secret_ciphertext,
            webhook_lookup_hash,
        )
        .with_ssh_host_keys(ssh_host_keys)
        .with_shallow(cmd.shallow);
        binding.note = crate::domain::git_repo::checked_note(cmd.note.as_deref());

        if let Err(e) = self.repo.save(&binding).await {
            // A save whose answer was lost may have stored the binding, which
            // would then be left without its volume.
            if let Err(error) = self.repo.delete(&binding.id).await {
                warn!(
                    binding_id = %binding.id,
                    %error,
                    "a repository that was not stored could not be cleared"
                );
            }
            return Err(e.into());
        }
        Ok(binding)
    }

    // -----------------------------------------------------------------------
    // clone_repo
    // -----------------------------------------------------------------------

    /// Execute the clone for `id` and transition the binding to
    /// [`GitRepoStatus::Ready`] (or `Failed` on error).
    #[instrument(skip(self), fields(binding_id = %id))]
    pub async fn clone_repo(&self, id: &GitRepoBindingId) -> Result<(), GitRepoError> {
        let mut binding = self
            .repo
            .find_by_id(id)
            .await?
            .ok_or(GitRepoError::BindingNotFound)?;

        binding.start_clone();
        // Its entry can have gone since it was read; it is not made again.
        if !self.repo.begin_step(&binding).await? {
            return Err(GitRepoError::BindingNotFound);
        }
        self.drain_and_publish(&mut binding);

        let volume = match self
            .volume_service
            .volume_repo
            .find_by_id(binding.volume_id)
            .await
        {
            Ok(Some(v)) => v,
            _ => {
                let msg = format!(
                    "volume {} not found for binding {}",
                    binding.volume_id, binding.id
                );
                self.fail(&mut binding, msg.clone()).await;
                return Err(GitRepoError::VolumeProvisioningFailed(msg));
            }
        };

        // Read after the status was stored: see `begin_removal`.
        if in_deletion(&volume) {
            self.fail(&mut binding, BEING_DELETED.to_string()).await;
            return Err(GitRepoError::BindingNotFound);
        }

        let credential = match self
            .resolve_credential(&binding, volume_owner(&volume))
            .await
        {
            Ok(c) => c,
            Err(e) => {
                let msg = e.to_string();
                self.fail(&mut binding, msg.clone()).await;
                return Err(e);
            }
        };

        let _lease = self.hold_lease(binding.id);
        let started = std::time::Instant::now();
        let shallow = binding.shallow;

        let strategy = self.clone_executor.select_strategy(&binding, &volume);
        // Persist the strategy back to the binding so the UI / operators
        // can see the real routing that was used.
        if strategy != binding.clone_strategy {
            binding.clone_strategy = strategy.clone();
        }

        let clone_result = match strategy {
            CloneStrategy::Libgit2 => {
                let target_dir = match self.clone_executor.host_folder(&volume).await {
                    Ok(p) => p,
                    Err(e) => {
                        self.fail(&mut binding, e.clone()).await;
                        return Err(GitRepoError::VolumeProvisioningFailed(e));
                    }
                };
                self.clone_executor
                    .clone_libgit2(&binding, &target_dir, credential, shallow)
                    .await
            }
            CloneStrategy::EphemeralCli { .. } => {
                self.clone_executor
                    .clone_ephemeral(&binding, &volume, credential, shallow)
                    .await
            }
        };

        match clone_result {
            Ok(Fetched {
                answer: sha,
                remote_used,
                default_branch,
            }) => {
                let duration_ms = started.elapsed().as_millis() as u64;
                binding.keep_default_branch(default_branch);
                binding.complete_clone(sha.clone(), duration_ms, remote_used);
                self.store_change(&binding).await?;
                self.drain_and_publish(&mut binding);
                info!(commit_sha = %sha, duration_ms, "clone completed");
                Ok(())
            }
            Err(e) => {
                let msg = match &e {
                    CloneError::Git(m) => format!("git: {m}"),
                    CloneError::Io(m) => format!("io: {m}"),
                    CloneError::NotYetImplemented(m) => format!("not_yet_implemented: {m}"),
                    CloneError::RemoteAhead(_) | CloneError::ChangedSinceShown => {
                        format!("git: {e}")
                    }
                };
                self.fail(&mut binding, msg.clone()).await;
                Err(GitRepoError::CloneFailed(msg))
            }
        }
    }

    // -----------------------------------------------------------------------
    // refresh_repo
    // -----------------------------------------------------------------------

    /// Refresh an existing binding against the remote. Transitions the
    /// binding through `Ready → Refreshing → Ready` (or `Failed`), emits
    /// the matching `Refresh*` events, and updates `last_commit_sha`.
    #[instrument(skip(self), fields(binding_id = %id))]
    pub async fn refresh_repo(
        &self,
        id: &GitRepoBindingId,
        tenant_id: &TenantId,
        owner: &str,
    ) -> Result<(), GitRepoError> {
        let binding = self.get_binding(id, tenant_id, owner).await?;
        // Before its status changes: one that is not used now stays as it is.
        self.refuse_unless_usable_now(&binding, Some(owner)).await?;
        self.refresh_in_own_task(binding).await
    }

    /// Internal refresh entry point that bypasses the ownership gate.
    /// Invoked by the webhook handler once the HMAC signature has been
    /// verified.
    ///
    /// `retried` is a refresh a process left `Refreshing` that this one took
    /// up ([`Self::reconcile_interrupted`]).
    async fn do_refresh(
        &self,
        binding: &mut GitRepoBinding,
        retried: bool,
    ) -> Result<(), GitRepoError> {
        self.refuse_if_held(binding, None).await?;
        self.begin_refresh_on_record(binding, retried).await?;
        let old_sha = binding
            .last_commit_sha
            .clone()
            .unwrap_or_else(|| "unknown".to_string());

        binding.start_refresh();
        // As in `clone_repo`.
        if !self.repo.begin_step(binding).await? {
            return Err(GitRepoError::BindingNotFound);
        }
        self.drain_and_publish(binding);

        let volume = match self
            .volume_service
            .volume_repo
            .find_by_id(binding.volume_id)
            .await
        {
            Ok(Some(v)) => v,
            _ => {
                let msg = format!(
                    "volume {} not found for binding {}",
                    binding.volume_id, binding.id
                );
                self.fail_refresh(binding, msg.clone()).await;
                return Err(GitRepoError::VolumeProvisioningFailed(msg));
            }
        };

        // As in `clone_repo`.
        if in_deletion(&volume) {
            self.fail_refresh(binding, BEING_DELETED.to_string()).await;
            return Err(GitRepoError::BindingNotFound);
        }

        let credential = match self
            .resolve_credential(binding, volume_owner(&volume))
            .await
        {
            Ok(c) => c,
            Err(e) => {
                let msg = e.to_string();
                self.fail_refresh(binding, msg.clone()).await;
                return Err(e);
            }
        };

        let _lease = self.hold_lease(binding.id);
        let started = std::time::Instant::now();
        // A HostPath tree is fetched in process; any other volume's by a git
        // step (AEGIS ADR-136 G11).
        let fetched = match &volume.backend {
            VolumeBackend::HostPath { .. } => {
                match self.clone_executor.host_folder(&volume).await {
                    Ok(target_dir) => {
                        self.clone_executor
                            .fetch_and_checkout(binding, &target_dir, credential)
                            .await
                    }
                    Err(e) => Err(CloneError::Io(e)),
                }
            }
            _ => {
                self.clone_executor
                    .fetch_ephemeral(binding, &volume, credential)
                    .await
            }
        };
        match fetched {
            Ok(Fetched {
                answer: new_sha,
                remote_used,
                default_branch,
            }) => {
                let duration_ms = started.elapsed().as_millis() as u64;
                binding.keep_default_branch(default_branch);
                binding.complete_refresh(old_sha, new_sha.clone(), duration_ms, remote_used);
                self.store_change(binding).await?;
                self.drain_and_publish(binding);
                info!(new_commit_sha = %new_sha, duration_ms, "refresh completed");
                Ok(())
            }
            Err(e) => {
                let msg = match &e {
                    CloneError::Git(m) => format!("git: {m}"),
                    CloneError::Io(m) => format!("io: {m}"),
                    CloneError::NotYetImplemented(m) => format!("not_yet_implemented: {m}"),
                    CloneError::RemoteAhead(_) | CloneError::ChangedSinceShown => {
                        format!("git: {e}")
                    }
                };
                self.fail_refresh(binding, msg.clone()).await;
                Err(GitRepoError::CloneFailed(msg))
            }
        }
    }

    // -----------------------------------------------------------------------
    // Clones and refreshes whose process died
    // -----------------------------------------------------------------------

    /// Deal with every binding a dead process left `Cloning` or
    /// `Refreshing`: one past [`INTERRUPTED_AFTER`] since its last change,
    /// which no live process can still be running, as every git step ends
    /// within [`GIT_STEP_TIMEOUT`]. Its first interruption is retried, a
    /// clone afresh and a refresh as a refresh; interrupted again, it is
    /// `Failed` with the reason. Each binding is taken by one process only
    /// ([`GitRepoBindingRepository::claim_interrupted`]). Few workspaces are
    /// dealt with side by side (`WORKSPACES_RETRIED_AT_ONCE`), the bindings
    /// of one in turn. Answers how many this pass took.
    pub async fn reconcile_interrupted(&self) -> Result<usize, GitRepoError> {
        let cutoff =
            Utc::now() - chrono::Duration::from_std(INTERRUPTED_AFTER).expect("a bounded duration");
        let mut of_each: Vec<Vec<GitRepoBinding>> = Vec::new();
        for binding in self.repo.find_interrupted(cutoff).await? {
            match of_each
                .iter_mut()
                .find(|of_one| of_one[0].tenant_id == binding.tenant_id)
            {
                Some(of_one) => of_one.push(binding),
                None => of_each.push(vec![binding]),
            }
        }
        let passes: Vec<_> = of_each
            .into_iter()
            .map(|of_one| self.retry_in_turn(of_one))
            .collect();
        let taken: Vec<Result<usize, GitRepoError>> = futures::stream::iter(passes)
            .buffer_unordered(WORKSPACES_RETRIED_AT_ONCE)
            .collect()
            .await;
        taken.into_iter().sum()
    }

    /// [`Self::reconcile_interrupted`] for the `bindings` of one workspace.
    async fn retry_in_turn(&self, bindings: Vec<GitRepoBinding>) -> Result<usize, GitRepoError> {
        let mut taken = 0;
        for binding in bindings {
            let Some(interruptions) = self
                .repo
                .claim_interrupted(&binding.id, binding.updated_at)
                .await?
            else {
                continue;
            };
            taken += 1;
            let refreshing = binding.status == GitRepoStatus::Refreshing;
            let Some(mut binding) = self.repo.find_by_id(&binding.id).await? else {
                continue;
            };
            if interruptions > 1 {
                let reason = format!(
                    "the {} was interrupted {interruptions} times by the orchestrator stopping; \
                     refresh the repository to try again",
                    if refreshing { "refresh" } else { "clone" }
                );
                // No further try comes by itself to clear what this one left,
                // and a removal of the binding would not find it.
                let volumes = &self.volume_service.volume_repo;
                if let Ok(Some(volume)) = volumes.find_by_id(binding.volume_id).await {
                    self.clone_executor.clear_cut_off(&volume).await;
                }
                if refreshing {
                    self.fail_refresh(&mut binding, reason).await;
                } else {
                    self.fail(&mut binding, reason).await;
                }
                continue;
            }
            info!(binding_id = %binding.id, refreshing, "retrying a clone or refresh whose process died");
            let retried = if refreshing {
                self.do_refresh(&mut binding, true).await
            } else {
                self.clone_repo(&binding.id).await
            };
            if let Err(error) = retried {
                warn!(binding_id = %binding.id, %error, "the retried clone or refresh failed");
            }
        }
        Ok(taken)
    }

    /// Run [`GitRepoService::reconcile_interrupted`] now and every
    /// [`RECONCILE_EVERY`] after, for the life of the process.
    pub fn reconcile_interrupted_periodically(self: Arc<Self>) {
        tokio::spawn(async move {
            let mut every = tokio::time::interval(RECONCILE_EVERY);
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                every.tick().await;
                match self.reconcile_interrupted().await {
                    Ok(0) => {}
                    Ok(taken) => info!(taken, "interrupted clones and refreshes dealt with"),
                    Err(error) => {
                        warn!(%error, "interrupted clones and refreshes could not be read")
                    }
                }
            }
        });
    }

    // -----------------------------------------------------------------------
    // A repository named by its URL (AEGIS ADR-141 F2a)
    // -----------------------------------------------------------------------

    /// The binding a run's entry naming a repository by its URL stands for,
    /// reached only through the GitHub binding the run named (Zaru ADR-0071
    /// D1 (d)): with none named, refused with the run sentence. The
    /// person's own binding of that URL and ref (without a ref, the one on
    /// the repository's own default branch) when they have one made with
    /// that credential or with none; else one made from the named
    /// credential, labelled with the repository's name, its clone begun and
    /// added to `clones`. A binding whose clone fails is kept `Failed` with
    /// the clone's own sentence, where a caller that gave up can still read
    /// why (ITEM-758). The next run naming the URL clones it again on that
    /// binding.
    async fn binding_for_url(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        tier: ZaruTier,
        github: &ServerChoice,
        by_url: RepositoryByUrl,
        clones: &mut CloneTasks,
    ) -> Result<RunRepository, RunRepositoryError> {
        let entry = |binding_id: GitRepoBindingId| RunRepository {
            binding_id,
            branch: by_url.branch.clone(),
            author: None,
            label: None,
            git_ref: None,
            started_from: None,
            tree_reset: None,
            purge: None,
            test_globs: None,
            tests: None,
        };
        let Some(owner) = person else {
            return Err(RunRepositoryError::Refused(
                NO_GITHUB_CREDENTIAL.to_string(),
            ));
        };
        let credential = self
            .named_github_credential(tenant_id, owner, github)
            .await?;
        let wanted_ref = by_url.git_ref.clone().map(GitRef::Branch);
        if let Some(binding) = self
            .list_bindings(tenant_id, owner)
            .await?
            .into_iter()
            .find(|b| {
                wanted_ref
                    .as_ref()
                    .map_or_else(|| b.is_on_default_branch(), |wanted| b.git_ref == *wanted)
                    && b.shallow != by_url.full_history
                    && same_repository(b.repo_url.expose(), &by_url.url)
            })
        {
            // Reached with the credential the run named, or with none; a
            // binding made with another credential would reach past it.
            if binding
                .credential_binding_id
                .is_some_and(|used| used != credential)
            {
                return Err(RunRepositoryError::Refused(
                    LINKED_WITH_ANOTHER_GITHUB_CREDENTIAL.to_string(),
                ));
            }
            // A binding whose clone failed is cloned again on it: the
            // run names the URL, not the failure.
            let begun = clones.iter().any(|(id, _)| *id == binding.id);
            if clone_failed(&binding) && !begun {
                clones.push((binding.id, self.clone_in_own_task(binding.id)?));
            }
            return Ok(entry(binding.id));
        }
        let label = repository_name(&by_url.url).ok_or_else(|| {
            RunRepositoryError::Refused(crate::domain::git_repo::REPOSITORIES_SHAPE.to_string())
        })?;
        let mut cmd =
            CreateGitRepoCommand::new(tenant_id.clone(), owner, tier, by_url.url.clone(), label);
        cmd.credential_binding_id = Some(credential);
        cmd.git_ref = wanted_ref.unwrap_or_default();
        cmd.shallow = !by_url.full_history;
        let this = self.itself().map_err(refusal_of)?;
        let (binding, clone) = this.create_and_clone(cmd).await.map_err(refusal_of)?;
        clones.push((binding.id, clone));
        info!(binding_id = %binding.id, "a binding was made for a repository a run named by its URL");
        Ok(entry(binding.id))
    }

    /// Begin the clone of the binding `id` in a task of its own: a caller
    /// that gives up never leaves the binding `Cloning`, and a clone that
    /// fails leaves it `Failed` with the clone's own sentence (`clone_repo`
    /// records it).
    fn clone_in_own_task(&self, id: GitRepoBindingId) -> Result<CloneTask, RunRepositoryError> {
        let this = self.itself().map_err(refusal_of)?;
        Ok(tokio::spawn(async move { this.clone_repo(&id).await }))
    }

    /// The credential `named` for a clone made inside a run whose GitHub
    /// choice is `github`: one of the bindings the run chose, held to
    /// `named_github_credential`'s rules. One the run did not choose
    /// is refused with [`CREDENTIAL_NOT_THE_RUNS`].
    pub async fn credential_for_run_clone(
        &self,
        named: CredentialBindingId,
        tenant_id: &TenantId,
        owner: &str,
        github: &ServerChoice,
    ) -> Result<CredentialBindingId, RunRepositoryError> {
        let chosen = match github {
            ServerChoice::Bindings(ids) if !ids.contains(&named) => {
                return Err(RunRepositoryError::Refused(
                    CREDENTIAL_NOT_THE_RUNS.to_string(),
                ));
            }
            ServerChoice::Bindings(_) => ServerChoice::Bindings(vec![named]),
            none => none.clone(),
        };
        self.named_github_credential(tenant_id, owner, &chosen)
            .await
    }

    /// The GitHub credential binding the run named (Zaru ADR-0071 D1 (d)):
    /// of the bindings its `github` choice names, the one that is the
    /// person's own active GitHub binding. Naming nothing, or `null`, is
    /// refused with the run sentence; naming none that is active, with
    /// [`NO_GITHUB_CREDENTIAL`]; naming several active ones, with
    /// [`several_github_credentials`].
    async fn named_github_credential(
        &self,
        tenant_id: &TenantId,
        owner: &str,
        github: &ServerChoice,
    ) -> Result<CredentialBindingId, RunRepositoryError> {
        let ServerChoice::Bindings(named) = github else {
            return Err(RunRepositoryError::Refused(
                crate::application::credential_service::no_profile_names_sentence(GITHUB_PROVIDER),
            ));
        };
        let Some(repo) = self.credential_repo.as_ref() else {
            return Err(RunRepositoryError::Refused(
                NO_GITHUB_CREDENTIAL.to_string(),
            ));
        };
        let github: Vec<CredentialBindingId> = repo
            .find_by_owner(tenant_id, owner)
            .await
            .map_err(|e| GitRepoError::SecretResolutionFailed(e.to_string()))?
            .into_iter()
            .filter(|cb| {
                cb.provider.as_str() == GITHUB_PROVIDER
                    && cb.status == CredentialStatus::Active
                    && cb.owner_user_id == owner
                    && named.contains(&cb.id)
            })
            .map(|cb| cb.id)
            .collect();
        match github.as_slice() {
            [one] => Ok(*one),
            [] => {
                // Named, the person's own and active, but of another
                // workspace: the refusal says what to do (AEGIS ADR-136 G2,
                // Update of 2026-12-30).
                for id in named {
                    let kept = repo
                        .find_by_id(id)
                        .await
                        .map_err(|e| GitRepoError::SecretResolutionFailed(e.to_string()))?;
                    if kept.is_some_and(|cb| {
                        cb.provider.as_str() == GITHUB_PROVIDER
                            && own_active_elsewhere(&cb, tenant_id, owner)
                    }) {
                        return Err(refusal_of(GitRepoError::CredentialInAnotherWorkspace));
                    }
                }
                Err(RunRepositoryError::Refused(
                    NO_GITHUB_CREDENTIAL.to_string(),
                ))
            }
            several => Err(RunRepositoryError::Refused(several_github_credentials(
                several.len(),
            ))),
        }
    }

    // -----------------------------------------------------------------------
    // list_bindings
    // -----------------------------------------------------------------------

    #[instrument(skip(self))]
    pub async fn list_bindings(
        &self,
        tenant_id: &TenantId,
        owner: &str,
    ) -> Result<Vec<GitRepoBinding>, GitRepoError> {
        let bindings = self.repo.find_by_owner(tenant_id, owner).await?;
        let owned_volumes = self.volume_service.list_volumes(tenant_id, owner).await?;
        let owned_volume_ids: std::collections::HashSet<_> =
            owned_volumes.into_iter().map(|v| v.id).collect();
        // Audit 002 §4.37.13 — wipe the transient cleartext webhook_secret on
        // any read path. See `get_binding` for the full rationale.
        Ok(bindings
            .into_iter()
            .filter(|b| owned_volume_ids.contains(&b.volume_id))
            .map(|mut b| {
                b.webhook_secret = None;
                b
            })
            .collect())
    }

    #[instrument(skip(self), fields(binding_id = %id))]
    pub async fn get_binding(
        &self,
        id: &GitRepoBindingId,
        tenant_id: &TenantId,
        owner: &str,
    ) -> Result<GitRepoBinding, GitRepoError> {
        let mut binding = self
            .repo
            .find_by_id(id)
            .await?
            .ok_or(GitRepoError::BindingNotFound)?;
        if &binding.tenant_id != tenant_id {
            return Err(GitRepoError::BindingNotFound);
        }
        let owned_volumes = self.volume_service.list_volumes(tenant_id, owner).await?;
        if !owned_volumes.iter().any(|v| v.id == binding.volume_id) {
            return Err(GitRepoError::BindingNotFound);
        }
        // Audit 002 §4.37.13 — `webhook_secret` is a transient cleartext slot
        // surfaced only on initial create/auto-refresh so the caller can
        // configure the upstream provider. On any subsequent read it MUST be
        // wiped to enforce the at-rest contract (only `webhook_secret_ciphertext`
        // + `webhook_lookup_hash` are persisted). Wipe at the service boundary
        // so this holds regardless of the underlying repository impl (Postgres
        // never stores it; in-memory repos and tests would otherwise leak it).
        binding.webhook_secret = None;
        Ok(binding)
    }

    /// Set or clear the note of the owner's binding: a blank note clears
    /// it. Another person's binding is [`GitRepoError::BindingNotFound`].
    pub async fn set_note(
        &self,
        id: &GitRepoBindingId,
        tenant_id: &TenantId,
        owner: &str,
        note: Option<String>,
    ) -> Result<GitRepoBinding, GitRepoError> {
        let mut binding = self.get_binding(id, tenant_id, owner).await?;
        binding.note = crate::domain::git_repo::checked_note(note.as_deref());
        binding.updated_at = chrono::Utc::now();
        self.store_change(&binding).await?;
        Ok(binding)
    }

    // -----------------------------------------------------------------------
    // delete_binding
    // -----------------------------------------------------------------------

    /// Remove the owner's binding with its volume, and say whether the
    /// volume's files are deleted or still owed.
    ///
    /// The volume is taken into deletion first, then the binding goes, then
    /// the files. A removal that stops on the way is finished by the clean-up
    /// or by asking again. While a clone or a refresh runs it is
    /// [`GitRepoError::BindingBusy`], and while work mounts the volume
    /// [`GitRepoError::VolumeHeld`], and nothing changes. Of several at once,
    /// the one that removes the binding publishes it.
    #[instrument(skip(self), fields(binding_id = %id))]
    pub async fn delete_binding(
        &self,
        id: &GitRepoBindingId,
        tenant_id: &TenantId,
        owner: &str,
    ) -> Result<VolumeDeletion, GitRepoError> {
        let mut binding = self.owned_binding_to_delete(id, tenant_id, owner).await?;
        self.refuse_if_held(&binding, None).await?;
        match self.repo.begin_removal(&binding.id).await? {
            RemovalStart::Begun => {}
            RemovalStart::Busy(status) => {
                return Err(GitRepoError::BindingBusy(format!("{status:?}")))
            }
            RemovalStart::Held(held) => {
                return Err(GitRepoError::VolumeHeld(held.told_to(tenant_id)))
            }
            RemovalStart::NotThere => return Err(GitRepoError::BindingNotFound),
        }
        let volume_id = binding.volume_id;
        // The entry goes once the volume is deleted or its deletion is owed.
        let owed = match self.volume_service.start_deletion(&volume_id, owner).await {
            Ok(()) => true,
            Err(UserVolumeError::NotFound(_)) => false,
            Err(UserVolumeError::VolumeAttached) => return Err(GitRepoError::VolumeAttached),
            Err(UserVolumeError::VolumeHeld(told)) => return Err(GitRepoError::VolumeHeld(told)),
            Err(UserVolumeError::RepositoryBusy(status)) => {
                return Err(GitRepoError::BindingBusy(status))
            }
            Err(e) => {
                return Err(GitRepoError::Internal(format!(
                    "the repository's volume was not deleted: {e}"
                )))
            }
        };
        if self.repo.delete_if_there(&binding.id).await? {
            binding.mark_deleted();
            self.drain_and_publish(&mut binding);
        }
        if !owed {
            return Ok(VolumeDeletion::Deleted);
        }
        Ok(self.volume_service.finish_deletion(&volume_id, owner).await)
    }

    /// The owner's binding, whatever the status of its volume. The owner is
    /// read from the volume itself: [`Self::get_binding`] goes by the list of
    /// volumes, which leaves out one being deleted, and a removal asked for
    /// again has to reach its binding. Another person's binding is
    /// [`GitRepoError::BindingNotFound`], and so is one whose volume cannot be
    /// read: whose it is, is not known.
    async fn owned_binding_to_delete(
        &self,
        id: &GitRepoBindingId,
        tenant_id: &TenantId,
        owner: &str,
    ) -> Result<GitRepoBinding, GitRepoError> {
        let binding = self
            .repo
            .find_by_id(id)
            .await?
            .filter(|b| &b.tenant_id == tenant_id)
            .ok_or(GitRepoError::BindingNotFound)?;
        self.volume_service
            .volume_repo
            .find_by_id(binding.volume_id)
            .await
            .or_else(|e| match e {
                RepositoryError::Serialization(reason) => {
                    error!(volume_id = %binding.volume_id, %reason, "a repository's volume cannot be read");
                    Ok(None)
                }
                e => Err(e),
            })?
            .filter(|v| &v.tenant_id == tenant_id && volume_owner(v) == Some(owner))
            .ok_or(GitRepoError::BindingNotFound)?;
        Ok(binding)
    }

    // -----------------------------------------------------------------------
    // commit / push / diff — B2 (Canvas git-write)
    // -----------------------------------------------------------------------

    /// Stage every change in the working tree, create a commit on HEAD,
    /// and emit [`GitRepoEvent::CommitMade`].
    ///
    /// Behaviour:
    /// - Verifies tenant + ownership via [`Self::get_binding`].
    /// - Refuses if the binding is not in [`GitRepoStatus::Ready`] — a
    ///   concurrent refresh/clone could leave the index inconsistent.
    /// - Stages all workdir changes (`index.add_all(["*"], …)`), of a
    ///   binding with sparse paths only those inside them, writes the tree,
    ///   and commits against the current `HEAD` parent.
    /// - Returns the commit SHA as a 40-char hex string.
    /// - Returns [`GitRepoError::NothingToCommit`] when the tree has no
    ///   changes relative to HEAD.
    #[instrument(skip(self, message), fields(binding_id = %id, owner = %owner))]
    pub async fn commit(
        &self,
        id: &GitRepoBindingId,
        tenant_id: &TenantId,
        owner: &str,
        message: &str,
        author_name: &str,
        author_email: &str,
    ) -> Result<String, GitRepoError> {
        self.commit_as(
            None,
            id,
            tenant_id,
            owner,
            message,
            author_name,
            author_email,
        )
        .await
    }

    /// [`Self::commit`] from inside the run `run`, which may commit on a
    /// binding it holds itself (AEGIS ADR-136 G7, G7b).
    #[allow(clippy::too_many_arguments)]
    #[instrument(skip(self, message), fields(binding_id = %id, owner = %owner, run = %run))]
    pub async fn commit_for_run(
        &self,
        run: uuid::Uuid,
        id: &GitRepoBindingId,
        tenant_id: &TenantId,
        owner: &str,
        message: &str,
        author_name: &str,
        author_email: &str,
    ) -> Result<String, GitRepoError> {
        // A run's commit carries a subject of at most 72 characters (AEGIS
        // ADR-141 F4). An empty one is refused before this call by the
        // repository step (`RepositoryActionError::NoMessage`); an agent's
        // `aegis.git.commit` with one commits with an empty message.
        let message = run_commit_message(message).unwrap_or_default();
        self.commit_as(
            Some(run),
            id,
            tenant_id,
            owner,
            &message,
            author_name,
            author_email,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn commit_as(
        &self,
        acting_run: Option<uuid::Uuid>,
        id: &GitRepoBindingId,
        tenant_id: &TenantId,
        owner: &str,
        message: &str,
        author_name: &str,
        author_email: &str,
    ) -> Result<String, GitRepoError> {
        let mut binding = self.get_binding(id, tenant_id, owner).await?;
        ensure_binding_ready(&binding)?;
        self.refuse_if_held(&binding, acting_run).await?;
        // A commit calls no host, but it is a use of the repository.
        self.refuse_unless_usable_now(&binding, Some(owner)).await?;
        // A commit reads no credential, but a binding naming one that is not
        // the caller's active credential is refused here too (AEGIS ADR-136
        // G2).
        if let Some(cred_id) = &binding.credential_binding_id {
            self.owned_active_credential(cred_id, &binding.tenant_id, owner)
                .await?;
        }

        let commit_sha = match self.resolve_tree(&binding).await? {
            Tree::Host(target_dir) => {
                let message = message.to_string();
                let author_name = author_name.to_string();
                let author_email = author_email.to_string();
                let sparse = SparseCone::of(binding.sparse_paths.as_deref());

                // libgit2 is blocking — off-load to the pool so we never stall
                // the tokio reactor.
                tokio::task::spawn_blocking(move || -> Result<String, GitRepoError> {
                    blocking_commit(&target_dir, &sparse, &message, &author_name, &author_email)
                })
                .await
                .map_err(|e| GitRepoError::GitFailed(format!("commit task panicked: {e}")))??
            }
            Tree::Volume(volume) => self
                .clone_executor
                .commit_ephemeral(&binding, &volume, message, author_name, author_email)
                .await
                .map_err(step_error)?
                .ok_or(GitRepoError::NothingToCommit)?,
        };

        binding.domain_events.push(GitRepoEvent::CommitMade {
            id: binding.id,
            commit_sha: commit_sha.clone(),
            committed_at: Utc::now(),
        });
        self.store_done(&mut binding, "The commit was made").await?;

        info!(%commit_sha, "commit created on canvas git binding");
        Ok(commit_sha)
    }

    /// Push the binding's current branch (or the explicit `ref_name`) to
    /// the remote. Emits [`GitRepoEvent::PushCompleted`] on success.
    ///
    /// Credential resolution reuses the A2 `resolve_credential` path.
    /// Both HTTPS-PAT and SSH credentials are supported; the SSH path
    /// materialises the private key via the shared
    /// `git_ssh_key::attach_ssh_credentials` helper (same Keymaster
    /// Pattern used by the clone path).
    ///
    /// Defaults: `remote = "origin"`. When `ref_name` is `None` we read
    /// the working tree's current branch via
    /// `repo.head()?.shorthand()?`. A non-UTF-8 reference name → [`GitRepoError::GitFailed`].
    #[instrument(skip(self), fields(binding_id = %id, owner = %owner))]
    pub async fn push(
        &self,
        id: &GitRepoBindingId,
        tenant_id: &TenantId,
        owner: &str,
        remote: Option<&str>,
        ref_name: Option<&str>,
    ) -> Result<(), GitRepoError> {
        self.push_as(None, id, tenant_id, owner, remote, ref_name, None)
            .await
            .map(|_| ())
    }

    /// What a push of `ref_name` (or the branch HEAD is on) would send: the
    /// commits after `since`, or with none given those the tree's record of
    /// `origin` does not have. Reads the tree alone: nothing is fetched and
    /// no credential is used.
    pub async fn commits_to_push(
        &self,
        acting_run: Option<uuid::Uuid>,
        id: &GitRepoBindingId,
        tenant_id: &TenantId,
        owner: &str,
        ref_name: Option<&str>,
        since: Option<&str>,
    ) -> Result<PushToShow, GitRepoError> {
        let binding = self.get_binding(id, tenant_id, owner).await?;
        ensure_binding_ready(&binding)?;
        self.refuse_if_held(&binding, acting_run).await?;
        let commits = match self.resolve_tree(&binding).await? {
            Tree::Host(target_dir) => {
                let repo_url = binding.repo_url.clone();
                let ref_name = ref_name.map(str::to_string);
                let since = since.map(str::to_string);
                tokio::task::spawn_blocking(move || {
                    let (url, _) = clone_credential(repo_url.expose(), None);
                    let secrets = remote_secrets(&url, None);
                    blocking_commits_to_push(
                        &target_dir,
                        &url,
                        ref_name.as_deref(),
                        since.as_deref(),
                    )
                    .map_err(|e| match e {
                        GitRepoError::GitFailed(m) => GitRepoError::GitFailed(said_of_remote(
                            &repo_url,
                            redact_git_output(&m, &secrets),
                        )),
                        other => other,
                    })
                })
                .await
                .map_err(|e| GitRepoError::GitFailed(format!("commits task panicked: {e}")))??
            }
            Tree::Volume(volume) => self
                .clone_executor
                .commits_to_push_ephemeral(&binding, &volume, ref_name, since)
                .await
                .map_err(step_error)?,
        };
        Ok(PushToShow {
            label: binding.label.clone(),
            remote_url: crate::domain::secrets::RedactedUrl::new(binding.repo_url.expose())
                .as_str()
                .to_string(),
            commits,
        })
    }

    /// Push `branch` while it ends at `head`, the last commit its person was
    /// shown, never with force; else refuse with
    /// [`GitRepoError::ChangedSinceShown`], nothing pushed (AEGIS ADR-151).
    #[allow(clippy::too_many_arguments)]
    #[instrument(skip(self), fields(binding_id = %id, owner = %owner))]
    pub async fn push_shown(
        &self,
        acting_run: Option<uuid::Uuid>,
        id: &GitRepoBindingId,
        tenant_id: &TenantId,
        owner: &str,
        remote: Option<&str>,
        branch: &str,
        head: &str,
    ) -> Result<RunPush, GitRepoError> {
        let (pushed, remote_url) = self
            .push_as(
                acting_run,
                id,
                tenant_id,
                owner,
                remote,
                Some(branch),
                Some(head),
            )
            .await?;
        let branch_url = branch_url(&remote_url, &pushed.answer);
        Ok(RunPush {
            branch: pushed.answer,
            remote_url,
            remote_used: pushed.remote_used,
            branch_url,
        })
    }

    /// Push the work branch `branch` of a binding the run `run` holds to
    /// `origin`, never with force (AEGIS ADR-136 G8, G8a, G8b). Answers the
    /// branch, the binding's URL with no user info, and the host's page of
    /// the branch.
    #[instrument(skip(self), fields(binding_id = %id, owner = %owner, run = %run))]
    pub async fn push_for_run(
        &self,
        run: uuid::Uuid,
        id: &GitRepoBindingId,
        tenant_id: &TenantId,
        owner: &str,
        branch: &str,
    ) -> Result<RunPush, GitRepoError> {
        let (pushed, remote_url) = self
            .push_as(
                Some(run),
                id,
                tenant_id,
                owner,
                Some("origin"),
                Some(branch),
                None,
            )
            .await?;
        let branch_url = branch_url(&remote_url, &pushed.answer);
        Ok(RunPush {
            branch: pushed.answer,
            remote_url,
            remote_used: pushed.remote_used,
            branch_url,
        })
    }

    /// Land the work branch `branch` of a binding the run `run` holds on
    /// the binding's ref (AEGIS ADR-141 F8): in one git step with the
    /// person's credential, push the work branch to `origin` as
    /// [`Self::push_for_run`] does, then push its HEAD to
    /// `refs/heads/<the binding's ref>`, neither with force. A ref that is a
    /// tag or a commit is refused before any push. A landing is never a
    /// merge, a rebase or a squash.
    pub async fn land_for_run(
        &self,
        run: uuid::Uuid,
        id: &GitRepoBindingId,
        tenant_id: &TenantId,
        owner: &str,
        branch: &str,
    ) -> Result<RunLanding, GitRepoError> {
        self.land_shown(run, id, tenant_id, owner, branch, None)
            .await
    }

    /// [`Self::land_for_run`]; with `head`, the last commit its person was
    /// shown, only while the work branch ends at it, else
    /// [`GitRepoError::ChangedSinceShown`] and nothing is pushed (ITEM-370).
    #[instrument(skip(self), fields(binding_id = %id, owner = %owner, run = %run))]
    pub async fn land_shown(
        &self,
        run: uuid::Uuid,
        id: &GitRepoBindingId,
        tenant_id: &TenantId,
        owner: &str,
        branch: &str,
        head: Option<&str>,
    ) -> Result<RunLanding, GitRepoError> {
        let mut binding = self.get_binding(id, tenant_id, owner).await?;
        ensure_binding_ready(&binding)?;
        self.refuse_if_held(&binding, Some(run)).await?;
        let git_ref = landing_ref(&binding.git_ref)?.to_string();
        let tree = self.resolve_tree(&binding).await?;
        let credential = self.resolve_credential(&binding, Some(owner)).await?;
        let Reached {
            answer: commit_sha,
            remote_used,
        } = match tree {
            Tree::Host(target_dir) => {
                let repo_url = binding.repo_url.clone();
                let ssh_host_keys = binding.ssh_host_keys.clone();
                let branch = branch.to_string();
                let git_ref = git_ref.clone();
                let head = head.map(str::to_string);
                tokio::task::spawn_blocking(move || -> Result<Reached<String>, GitRepoError> {
                    land_to_remote(
                        &target_dir,
                        &repo_url,
                        &branch,
                        &git_ref,
                        head.as_deref(),
                        credential,
                        &ssh_host_keys,
                    )
                })
                .await
                .map_err(|e| GitRepoError::GitFailed(format!("land task panicked: {e}")))??
            }
            Tree::Volume(volume) => match self
                .clone_executor
                .land_ephemeral(&binding, &volume, branch, &git_ref, head, credential)
                .await
            {
                Ok(Reached {
                    answer: VolumeLanding::Landed(commit_sha),
                    remote_used,
                }) => Reached {
                    answer: commit_sha,
                    remote_used,
                },
                Ok(Reached {
                    answer: VolumeLanding::RefAhead(git_ref),
                    ..
                }) => return Err(GitRepoError::RefAhead { git_ref }),
                Err(e) => return Err(step_error(e)),
            },
        };
        let now = Utc::now();
        for ref_name in [branch.to_string(), git_ref.clone()] {
            binding.domain_events.push(GitRepoEvent::PushCompleted {
                id: binding.id,
                remote: "origin".to_string(),
                ref_name,
                remote_used: remote_used.clone(),
                pushed_at: now,
            });
        }
        self.store_done(&mut binding, "The branch was landed")
            .await?;
        info!(%commit_sha, git_ref = %git_ref, "a run's work branch landed on its binding's ref");
        let remote_url = crate::domain::secrets::RedactedUrl::new(binding.repo_url.expose())
            .as_str()
            .to_string();
        Ok(RunLanding {
            label: binding.label.clone(),
            branch: branch.to_string(),
            branch_url: branch_url(&remote_url, &git_ref),
            git_ref,
            commit_sha,
            remote_url,
        })
    }

    /// The tree of a binding the run `run` holds: whether it holds changes,
    /// and its HEAD, read from the tree (AEGIS ADR-136 G7c).
    #[instrument(skip(self), fields(binding_id = %id, owner = %owner, run = %run))]
    pub async fn status_for_run(
        &self,
        run: uuid::Uuid,
        id: &GitRepoBindingId,
        tenant_id: &TenantId,
        owner: &str,
    ) -> Result<RunTreeStatus, GitRepoError> {
        let binding = self.get_binding(id, tenant_id, owner).await?;
        ensure_binding_ready(&binding)?;
        self.refuse_if_held(&binding, Some(run)).await?;
        let (clean, head) = match self.resolve_tree(&binding).await? {
            Tree::Host(target_dir) => {
                let sparse = SparseCone::of(binding.sparse_paths.as_deref());
                tokio::task::spawn_blocking(move || blocking_head_and_status(&target_dir, &sparse))
                    .await
                    .map_err(|e| GitRepoError::GitFailed(format!("status task panicked: {e}")))??
            }
            Tree::Volume(volume) => self
                .clone_executor
                .head_and_status_ephemeral(&binding, &volume)
                .await
                .map_err(step_error)?,
        };
        Ok(RunTreeStatus { clean, head })
    }

    /// [`Self::diff`] of a binding the run `run` holds (AEGIS ADR-136 G7).
    pub async fn diff_for_run(
        &self,
        run: uuid::Uuid,
        id: &GitRepoBindingId,
        tenant_id: &TenantId,
        owner: &str,
        staged: bool,
    ) -> Result<String, GitRepoError> {
        let binding = self.get_binding(id, tenant_id, owner).await?;
        self.refuse_if_held(&binding, Some(run)).await?;
        self.diff(id, tenant_id, owner, staged).await
    }

    /// Answers the ref pushed, with the address the push used, and the
    /// binding's URL with no user info. With `head`, the ref goes only while
    /// it ends at that commit.
    #[allow(clippy::too_many_arguments)]
    async fn push_as(
        &self,
        acting_run: Option<uuid::Uuid>,
        id: &GitRepoBindingId,
        tenant_id: &TenantId,
        owner: &str,
        remote: Option<&str>,
        ref_name: Option<&str>,
        head: Option<&str>,
    ) -> Result<(Reached<String>, String), GitRepoError> {
        let mut binding = self.get_binding(id, tenant_id, owner).await?;
        ensure_binding_ready(&binding)?;
        self.refuse_if_held(&binding, acting_run).await?;

        let tree = self.resolve_tree(&binding).await?;
        // A push goes only where the binding's credential belongs: origin,
        // the binding's URL (AEGIS ADR-136 G11a; DEC-136 CLAUSE-1136), from
        // a volume and from a host directory alike.
        if remote.is_some_and(|r| r != "origin") {
            return Err(GitRepoError::GitFailed(
                PUSH_FROM_A_VOLUME_GOES_TO_ORIGIN.to_string(),
            ));
        }
        let credential = self.resolve_credential(&binding, Some(owner)).await?;

        let pushed = match tree {
            Tree::Host(target_dir) => {
                let remote_name = remote.unwrap_or("origin").to_string();
                let explicit_ref = ref_name.map(str::to_string);
                let head = head.map(str::to_string);
                let repo_url = binding.repo_url.clone();
                let ssh_host_keys = binding.ssh_host_keys.clone();

                tokio::task::spawn_blocking(move || -> Result<Reached<String>, GitRepoError> {
                    push_to_remote(
                        &target_dir,
                        &repo_url,
                        &remote_name,
                        explicit_ref,
                        head.as_deref(),
                        credential,
                        &ssh_host_keys,
                    )
                })
                .await
                .map_err(|e| GitRepoError::GitFailed(format!("push task panicked: {e}")))??
            }
            Tree::Volume(volume) => self
                .clone_executor
                .push_ephemeral(&binding, &volume, ref_name, head, credential)
                .await
                .map_err(step_error)?,
        };

        binding.domain_events.push(GitRepoEvent::PushCompleted {
            id: binding.id,
            remote: remote.unwrap_or("origin").to_string(),
            ref_name: pushed.answer.clone(),
            remote_used: pushed.remote_used.clone(),
            pushed_at: Utc::now(),
        });
        self.store_done(&mut binding, "The branch was pushed")
            .await?;

        info!("push completed on canvas git binding");
        let remote_url = crate::domain::secrets::RedactedUrl::new(binding.repo_url.expose())
            .as_str()
            .to_string();
        Ok((pushed, remote_url))
    }

    /// Return the unified diff of the binding's working tree.
    ///
    /// - `staged == false` (default): diff index → workdir — what the
    ///   user has edited but not yet staged.
    /// - `staged == true`: diff HEAD's tree → index — what is staged and
    ///   ready to commit.
    ///
    /// No binding mutation, no domain event.
    #[instrument(skip(self), fields(binding_id = %id, owner = %owner, staged))]
    pub async fn diff(
        &self,
        id: &GitRepoBindingId,
        tenant_id: &TenantId,
        owner: &str,
        staged: bool,
    ) -> Result<String, GitRepoError> {
        let binding = self.get_binding(id, tenant_id, owner).await?;
        ensure_binding_ready(&binding)?;

        let diff_text = match self.resolve_tree(&binding).await? {
            Tree::Host(target_dir) => {
                let sparse = SparseCone::of(binding.sparse_paths.as_deref());
                tokio::task::spawn_blocking(move || -> Result<String, GitRepoError> {
                    blocking_diff(&target_dir, &sparse, staged)
                })
                .await
                .map_err(|e| GitRepoError::GitFailed(format!("diff task panicked: {e}")))??
            }
            Tree::Volume(volume) => self
                .clone_executor
                .diff_ephemeral(&binding, &volume, staged)
                .await
                .map_err(step_error)?,
        };

        Ok(diff_text)
    }

    /// Where a binding's working tree is: a host directory libgit2 works in,
    /// or a volume a git step mounts. Shared by [`Self::commit`],
    /// [`Self::push`], and [`Self::diff`].
    async fn resolve_tree(&self, binding: &GitRepoBinding) -> Result<Tree, GitRepoError> {
        let volume = self
            .volume_service
            .volume_repo
            .find_by_id(binding.volume_id)
            .await
            .map_err(|e| GitRepoError::VolumeProvisioningFailed(e.to_string()))?
            .ok_or_else(|| {
                GitRepoError::VolumeProvisioningFailed(format!(
                    "volume {} not found for binding {}",
                    binding.volume_id, binding.id
                ))
            })?;
        Ok(match &volume.backend {
            VolumeBackend::HostPath { .. } => Tree::Host(
                self.clone_executor
                    .host_folder(&volume)
                    .await
                    .map_err(GitRepoError::VolumeProvisioningFailed)?,
            ),
            _ => Tree::Volume(Box::new(volume)),
        })
    }

    // -----------------------------------------------------------------------
    // handle_webhook — A3 (HMAC-authenticated webhook)
    // -----------------------------------------------------------------------

    /// Handle an inbound webhook. Validates the HMAC signature using the
    /// binding's `webhook_secret` then, when `event` is a push
    /// ([`is_push_event`]), triggers a refresh; any other signed event is
    /// acknowledged and changes nothing (ADR-081 SD3).
    ///
    /// Returns `Ok(())` on success, `WebhookRejected` on a bad signature, an
    /// unknown secret or a push that did not refresh, whatever the reason,
    /// `TierFeatureNotIncluded` when the owner's tier does not include
    /// webhook refresh, and `Internal` when the binding cannot be looked
    /// up. No answer carries the error of a store; the log does.
    pub async fn handle_webhook(
        &self,
        secret: &str,
        auth: &WebhookAuth,
        event: Option<&str>,
        payload: &[u8],
    ) -> Result<(), GitRepoError> {
        use subtle::ConstantTimeEq;

        // Audit 002 §4.37.13 — the binding is no longer indexed by
        // cleartext secret. Compute the deterministic lookup hash and
        // query by that. The DB row carries only the ciphertext + hash;
        // the cleartext is decrypted on demand via Transit below.
        let lookup_hash = compute_webhook_lookup_hash(secret);
        let mut binding = self
            .repo
            .find_by_webhook_lookup_hash(&lookup_hash)
            .await
            .map_err(|error| {
                warn!(%error, "a webhook's repository could not be looked up");
                GitRepoError::Internal(WEBHOOK_NOT_CHECKED.to_string())
            })?
            .ok_or_else(|| GitRepoError::WebhookRejected("unknown webhook secret".into()))?;

        let Some(ciphertext) = binding.webhook_secret_ciphertext.as_ref() else {
            return Err(GitRepoError::WebhookRejected(
                "binding has no webhook secret configured".into(),
            ));
        };

        // Decrypt the stored ciphertext via Transit. The cleartext is held
        // in a `Zeroizing` buffer, typed here so a `decrypt` that answered a
        // plain `Vec<u8>` again would not compile, and it is dropped -- and
        // so wiped -- as soon as the constant-time match and the HMAC check
        // are done (ADR-034 amendment §4.37.13, DEC-34 clause 8; zaru
        // ITEM-1479).
        let stored_secret_bytes: zeroize::Zeroizing<Vec<u8>> = self
            .secret_manager
            .decrypt(WEBHOOK_TRANSIT_KEY, ciphertext)
            .await
            .map_err(|error| {
                warn!(binding_id = %binding.id, %error, "a webhook's stored secret could not be read");
                GitRepoError::WebhookRejected(WEBHOOK_NOT_CHECKED.to_string())
            })?;

        // Audit 002 §4.13: defense in depth — constant-time compare the
        // presented header value against the decrypted stored value so
        // a hash collision (or future repository drift) cannot leak
        // per-byte timing through the response path.
        let presented = secret.as_bytes();
        let stored = stored_secret_bytes.as_slice();
        let length_match = (presented.len() == stored.len()) as u8;
        let lhs = if length_match == 1 { presented } else { stored };
        if (lhs.ct_eq(stored).unwrap_u8() & length_match) != 1 {
            return Err(GitRepoError::WebhookRejected(
                "webhook secret mismatch".into(),
            ));
        }

        if !verify_webhook(auth, payload, stored) {
            return Err(GitRepoError::WebhookRejected(
                "hmac signature verification failed".into(),
            ));
        }
        // The cleartext is not needed past this point: wipe it now rather
        // than at the end of the refresh below.
        drop(stored_secret_bytes);

        // Only a push refreshes (ADR-081 SD3); any other signed event is
        // acknowledged and changes nothing.
        if !is_push_event(auth.provider, event) {
            info!(binding_id = %binding.id, ?event, "webhook event is not a push; not refreshed");
            return Ok(());
        }

        // Before the owner's tier, whose refusal has words of its own.
        self.refuse_webhook_unless_usable_now(&binding).await?;

        // Webhook refresh is a feature of the owner's tier as it stands now,
        // not of the tier the binding was made under (ADR-081 SD6; DEC-81
        // "A person's limits are their plan's"; aegis-architecture ITEM-98).
        let id = binding.id;
        self.refuse_webhook_beyond_owner_tier(&binding)
            .await
            .map_err(|e| webhook_refusal(id, e))?;

        // Emit WebhookReceived event.
        let source = match auth.provider {
            WebhookProvider::GitHub => "github",
            WebhookProvider::GitLab => "gitlab",
            WebhookProvider::Bitbucket => "bitbucket",
        };
        binding
            .domain_events
            .push(crate::domain::git_repo::GitRepoEvent::WebhookReceived {
                id: binding.id,
                source: source.to_string(),
                received_at: chrono::Utc::now(),
            });
        self.drain_and_publish(&mut binding);

        self.refresh_in_own_task(binding)
            .await
            .map_err(|e| webhook_refusal(id, e))
    }

    /// Refuse a webhook refresh of `binding` when its owner's tier, read
    /// now, does not include webhook refresh: a binding made on Pro whose
    /// owner is on Free answers [`GitRepoError::TierFeatureNotIncluded`] and
    /// is not refreshed. The owner is the binding's volume's.
    async fn refuse_webhook_beyond_owner_tier(
        &self,
        binding: &GitRepoBinding,
    ) -> Result<(), GitRepoError> {
        let Some(tiers) = &self.person_tiers else {
            return Ok(());
        };
        let volume = match self
            .volume_service
            .volume_repo
            .find_by_id(binding.volume_id)
            .await
        {
            Ok(Some(v)) => v,
            _ => {
                return Err(GitRepoError::VolumeProvisioningFailed(format!(
                    "volume {} not found for binding {}",
                    binding.volume_id, binding.id
                )));
            }
        };
        let Some(owner) = volume_owner(&volume) else {
            return Err(GitRepoError::Internal(format!(
                "the volume of binding {} has no owner",
                binding.id
            )));
        };
        let tier = tiers
            .tier_of(owner)
            .await
            .map_err(|e| GitRepoError::Internal(e.to_string()))?;
        if !GitRepoTierLimits::for_tier(tier).auto_refresh {
            info!(binding_id = %binding.id, "webhook refused: the owner's tier does not include webhook refresh");
            return Err(GitRepoError::TierFeatureNotIncluded {
                feature: "webhook refresh",
            });
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Internal helpers
    // -----------------------------------------------------------------------

    /// Refuse to use `binding`, kept in a team's workspace, unless that team
    /// is active and `owner`, the person the binding's volume belongs to, is
    /// an active member of it. Both are read now, so a use begun earlier (a
    /// run under way, the retry of an interrupted clone) is held to them
    /// too, and one that cannot be read refuses. A binding in any other
    /// workspace has no team to read.
    async fn refuse_unless_usable_now(
        &self,
        binding: &GitRepoBinding,
        owner: Option<&str>,
    ) -> Result<(), GitRepoError> {
        if !binding.tenant_id.is_team() {
            return Ok(());
        }
        match self.used_by_active_member(&binding.tenant_id, owner).await {
            Ok(()) => Ok(()),
            Err(reason) => {
                warn!(binding_id = %binding.id, %reason, "a repository in a team's workspace was not used");
                Err(GitRepoError::NotUsableNow)
            }
        }
    }

    /// Whether `owner` is an active member of the active team of
    /// `tenant_id`; `Err` says, for the log, why not.
    async fn used_by_active_member(
        &self,
        tenant_id: &TenantId,
        owner: Option<&str>,
    ) -> Result<(), String> {
        let (teams, memberships) = self
            .team_members
            .as_ref()
            .ok_or("no store of teams is configured")?;
        let owner = owner.ok_or("its volume has no person")?;
        let team = teams
            .find_by_tenant_id(tenant_id)
            .await
            .map_err(|e| format!("the team could not be read: {e}"))?
            .ok_or("the workspace has no team")?;
        if team.status != crate::domain::team::TeamStatus::Active {
            return Err("the team is not active".to_string());
        }
        match memberships.is_active_member(owner, &team.id).await {
            Ok(true) => Ok(()),
            Ok(false) => Err("its person is not an active member of the team".to_string()),
            Err(e) => Err(format!("the membership could not be read: {e}")),
        }
    }

    /// [`Self::refuse_unless_usable_now`] for a signed push, before anything
    /// of the binding changes, and for a binding with no credential too. Its
    /// sender reads the answer in the git host's delivery log, so it is
    /// [`NO_WEBHOOKS_NOW`] whatever the reason.
    async fn refuse_webhook_unless_usable_now(
        &self,
        binding: &GitRepoBinding,
    ) -> Result<(), GitRepoError> {
        if !binding.tenant_id.is_team() {
            return Ok(());
        }
        let volume = self
            .volume_service
            .volume_repo
            .find_by_id(binding.volume_id)
            .await
            .ok()
            .flatten();
        self.refuse_unless_usable_now(binding, volume.as_ref().and_then(volume_owner))
            .await
            .map_err(|_| GitRepoError::WebhookRejected(NO_WEBHOOKS_NOW.to_string()))
    }

    /// Store a change of `binding`. Its entry can have gone since it was
    /// read; only [`Self::create_binding`] makes one.
    async fn store_change(&self, binding: &GitRepoBinding) -> Result<(), GitRepoError> {
        match self.repo.update(binding).await? {
            true => Ok(()),
            false => Err(GitRepoError::BindingNotFound),
        }
    }

    /// [`Self::store_change`] after a git step that cannot be taken back,
    /// and publish what it did. When the entry has gone meanwhile, the
    /// answer says what was `done`.
    async fn store_done(
        &self,
        binding: &mut GitRepoBinding,
        done: &'static str,
    ) -> Result<(), GitRepoError> {
        let stored = self.repo.update(binding).await?;
        self.drain_and_publish(binding);
        match stored {
            true => Ok(()),
            false => Err(GitRepoError::DoneThenRemoved(done)),
        }
    }

    async fn fail(&self, binding: &mut GitRepoBinding, error: String) {
        warn!(binding_id = %binding.id, %error, "marking binding as Failed (clone)");
        binding.fail_clone(error);
        if let Err(e) = self.store_change(binding).await {
            error!(?e, "failed to persist Failed binding state");
        }
        self.drain_and_publish(binding);
    }

    async fn fail_refresh(&self, binding: &mut GitRepoBinding, error: String) {
        warn!(binding_id = %binding.id, %error, "marking binding as Failed (refresh)");
        binding.fail_refresh(error);
        if let Err(e) = self.store_change(binding).await {
            error!(?e, "failed to persist Failed binding state");
        }
        self.drain_and_publish(binding);
    }

    /// The credential binding `cred_id` when it is an active credential
    /// binding of `owner` in `tenant_id`; otherwise
    /// [`GitRepoError::CredentialNotYours`], whether it is another person's,
    /// missing, or the owner's own inactive one (AEGIS ADR-136 G2, G2a). The
    /// owner's own active one of another tenant is never used either, and is
    /// refused with [`GitRepoError::CredentialInAnotherWorkspace`].
    async fn owned_active_credential(
        &self,
        cred_id: &CredentialBindingId,
        tenant_id: &TenantId,
        owner: &str,
    ) -> Result<UserCredentialBinding, GitRepoError> {
        let repo = self
            .credential_repo
            .as_ref()
            .ok_or(GitRepoError::NotYetImplemented(
                "credential-backed clone requires CredentialBindingRepository injection",
            ))?;

        let cb = repo
            .find_by_id(cred_id)
            .await
            .map_err(|e| GitRepoError::SecretResolutionFailed(e.to_string()))?;
        match cb {
            Some(cb)
                if &cb.tenant_id == tenant_id
                    && cb.owner_user_id == owner
                    && cb.status == CredentialStatus::Active
                    // An App's key is no git credential.
                    && cb.credential_type != CredentialType::App =>
            {
                Ok(cb)
            }
            Some(cb) if own_active_elsewhere(&cb, tenant_id, owner) => {
                warn!(
                    credential_binding_id = %cred_id,
                    "a git binding names its owner's credential of another workspace; refused"
                );
                Err(GitRepoError::CredentialInAnotherWorkspace)
            }
            _ => {
                warn!(
                    credential_binding_id = %cred_id,
                    "a git binding names a credential that is not an active credential of its owner; refused"
                );
                Err(GitRepoError::CredentialNotYours)
            }
        }
    }

    /// Resolve a [`ResolvedCredential`] from OpenBao if the binding has
    /// a credential pinned. Returns `Ok(None)` for public repos. `owner` is
    /// the person the binding's volume belongs to; the credential must be
    /// theirs, active, and of the binding's tenant (AEGIS ADR-136 G2).
    async fn resolve_credential(
        &self,
        binding: &GitRepoBinding,
        owner: Option<&str>,
    ) -> Result<Option<ResolvedCredential>, GitRepoError> {
        // Every call to the git host resolves its credential first, so here
        // each of them is held to the workspace, one with no credential too.
        self.refuse_unless_usable_now(binding, owner).await?;
        let Some(cred_id) = binding.credential_binding_id else {
            return Ok(None);
        };
        let Some(owner) = owner else {
            // A volume with no persistent owner has no person whose
            // credential it could carry.
            return Err(GitRepoError::CredentialNotYours);
        };
        let cb = self
            .owned_active_credential(&cred_id, &binding.tenant_id, owner)
            .await?;
        check_credential_host(&cb, binding.repo_url.expose())?;

        let ctx = AccessContext::system(&self.orchestrator_id);
        let engine = cb.secret_path.effective_mount();

        match cb.credential_type {
            // An OAuth binding's token comes from the credential service,
            // refreshed as needed, never from field `value` (AEGIS ADR-136
            // G1b, G2c, G2d).
            CredentialType::OAuth2 => self.oauth_credential(&cb).await,
            CredentialType::Secret | CredentialType::ServiceAccount => {
                // For PAT / service-account credentials we read
                // the canonical "value" field from the KV record. The
                // optional "username" field lets callers override the
                // default `x-access-token`.
                let pat = self
                    .secret_manager
                    .read_secret_field(&engine, cb.secret_path.path(), "value", &ctx)
                    .await
                    .map_err(|e| GitRepoError::SecretResolutionFailed(e.to_string()))?;

                // Differentiate PAT vs SSH by reading an optional
                // "kind" field. When absent, default to PAT (preserves
                // existing API-key bindings).
                let kind = self
                    .secret_manager
                    .read_secret_field(&engine, cb.secret_path.path(), "kind", &ctx)
                    .await
                    .map(|s| s.expose_owned())
                    .unwrap_or_else(|_| "pat".to_string());

                if kind == "ssh_key" {
                    let passphrase = self
                        .secret_manager
                        .read_secret_field(&engine, cb.secret_path.path(), "passphrase", &ctx)
                        .await
                        .ok();
                    return Ok(Some(ResolvedCredential::SshKey {
                        private_key_pem: pat,
                        passphrase,
                    }));
                }

                let username = self
                    .secret_manager
                    .read_secret_field(&engine, cb.secret_path.path(), "username", &ctx)
                    .await
                    .map(|s| s.expose_owned())
                    .unwrap_or_else(|_| default_username_for(&cb));

                Ok(Some(ResolvedCredential::HttpsPat {
                    username,
                    token: pat,
                }))
            }
            CredentialType::Variable => Err(GitRepoError::NotForGit(
                "non-secret credentials cannot be used for git authentication",
            )),
            CredentialType::Mailbox => Err(GitRepoError::NotForGit(
                "mailbox credentials cannot be used for git authentication",
            )),
            CredentialType::Calendar => Err(GitRepoError::NotForGit(
                "calendar credentials cannot be used for git authentication",
            )),
            CredentialType::App => Err(GitRepoError::CredentialNotYours),
        }
    }

    /// An `OAuth2` binding's git credential: its access token as the HTTPS
    /// password. A token that can no longer be refreshed (the binding is now
    /// `Expired`) is refused at once (AEGIS ADR-136 G2c); a binding holding
    /// no OAuth token at all is no credential (G1b).
    async fn oauth_credential(
        &self,
        cb: &UserCredentialBinding,
    ) -> Result<Option<ResolvedCredential>, GitRepoError> {
        let tokens = self
            .access_tokens
            .as_ref()
            .ok_or(GitRepoError::NotYetImplemented(
                "an OAuth credential for git requires the credential service's access tokens",
            ))?;
        match tokens.access_token_for(&cb.id).await {
            Ok(token) => Ok(Some(ResolvedCredential::HttpsPat {
                username: default_username_for(cb),
                token,
            })),
            Err(e) => match e.downcast_ref::<CredentialError>() {
                Some(CredentialError::OAuthExchangeFailed { error, .. })
                    if error == "invalid_grant" =>
                {
                    Err(GitRepoError::CredentialNotYours)
                }
                Some(CredentialError::BindingNotActive { .. }) => {
                    Err(GitRepoError::CredentialNotYours)
                }
                Some(CredentialError::NoAccessToken { .. }) => Ok(None),
                _ => Err(GitRepoError::SecretResolutionFailed(e.to_string())),
            },
        }
    }

    // -----------------------------------------------------------------------
    // A run's repositories (AEGIS ADR-136 G3, G4, G5; G3a, G4a, G5a)
    // -----------------------------------------------------------------------

    /// Refuse an act on a binding a run holds, from outside that run (G4a):
    /// `acting_run` may act on a binding it holds itself (G7b).
    /// Asked of the record every node reads, where there is one.
    async fn refuse_if_held(
        &self,
        binding: &GitRepoBinding,
        acting_run: Option<uuid::Uuid>,
    ) -> Result<(), GitRepoError> {
        if let Some(store) = self.run_hold_store.as_deref() {
            return match store.holder(&binding.id, acting_run).await? {
                Some(hold) => Err(held_by(binding, Some(&hold))),
                None => Ok(()),
            };
        }
        let holder = self.run_holding(&binding.id);
        if holder.is_some_and(|holder| Some(holder) != acting_run) {
            return Err(held_by(binding, None));
        }
        Ok(())
    }

    /// Begin a refresh of `binding` where every node reads it: refused while
    /// a clone or another refresh is going, and while a run holds it. Without
    /// such a record there is nothing to ask.
    async fn begin_refresh_on_record(
        &self,
        binding: &GitRepoBinding,
        retried: bool,
    ) -> Result<(), GitRepoError> {
        let Some(store) = self.run_hold_store.as_deref() else {
            return Ok(());
        };
        match store.begin_refresh(&binding.id, retried).await? {
            RefreshClaim::Begun => Ok(()),
            RefreshClaim::ByRun(hold) => Err(held_by(binding, Some(&hold))),
            RefreshClaim::Going => Err(GitRepoError::BindingBusy(
                "cloning or refreshing".to_string(),
            )),
            RefreshClaim::Gone => Err(GitRepoError::BindingNotFound),
        }
    }

    /// The run holding `id`, if any.
    pub fn run_holding(&self, id: &GitRepoBindingId) -> Option<uuid::Uuid> {
        self.run_holds
            .lock()
            .expect("run holds lock")
            .get(id)
            .copied()
    }

    /// Hold `binding` for `run`, or refuse when another run holds it.
    /// Answers whether this call took the hold.
    /// Taken on the record every node reads, where there is one: in one
    /// step there, and only when no other run holds the binding or that run
    /// has ended (fourth Update of 2026-12-31).
    async fn hold_for_run(
        &self,
        binding: &GitRepoBinding,
        run: uuid::Uuid,
    ) -> Result<bool, RunRepositoryError> {
        let Some(store) = self.run_hold_store.as_deref() else {
            return self
                .hold_here(binding, run)
                .map_err(RunRepositoryError::Refused);
        };
        let taken = store
            .take(&binding.id, run)
            .await
            .map_err(|e| RunRepositoryError::Failed(e.into()))?;
        let new = match taken {
            Taken::New => true,
            Taken::Renewed => false,
            Taken::ByAnother(hold) => {
                return Err(RunRepositoryError::Refused(format!(
                    "repository '{}' is in use by another run ({})",
                    binding.label,
                    hold.named()
                )));
            }
            Taken::Busy(status) => {
                return Err(RunRepositoryError::Refused(format!(
                    "repository '{}' is not ready (it is {status}); start the run when its clone has finished",
                    binding.label
                )));
            }
            Taken::Gone => return Err(RunRepositoryError::Failed(GitRepoError::BindingNotFound)),
        };
        // What this node mounts for the run, for its own comparison with the
        // runs' records. Who holds the binding is what the store says.
        self.run_holds
            .lock()
            .expect("run holds lock")
            .insert(binding.id, run);
        Ok(new)
    }

    /// [`Self::hold_for_run`] in this process alone, where no record that
    /// every node reads is set.
    fn hold_here(&self, binding: &GitRepoBinding, run: uuid::Uuid) -> Result<bool, String> {
        let mut holds = self.run_holds.lock().expect("run holds lock");
        match holds.get(&binding.id) {
            Some(holder) if *holder == run => Ok(false),
            Some(_) => Err(format!(
                "repository '{}' is in use by another run",
                binding.label
            )),
            None => {
                holds.insert(binding.id, run);
                Ok(true)
            }
        }
    }

    /// Release every binding `run` holds.
    pub fn release_run(&self, run: uuid::Uuid) {
        self.run_preparations
            .lock()
            .expect("run preparations lock")
            .remove(&run);
        let mut holds = self.run_holds.lock().expect("run holds lock");
        let before = holds.len();
        holds.retain(|_, holder| *holder != run);
        if holds.len() != before {
            info!(run = %run, released = before - holds.len(), "a run's repositories released");
        }
        drop(holds);
        // On the record every node reads as well. A hold that could not be
        // deleted holds nothing once its run is on record as ended, or once
        // it has lapsed.
        if let (Some(store), Ok(runtime)) = (
            self.run_hold_store.clone(),
            tokio::runtime::Handle::try_current(),
        ) {
            runtime.spawn(async move {
                if let Err(error) = store.release_run(run).await {
                    warn!(%run, %error, "a run's holds on repositories could not be released on record");
                }
            });
        }
    }

    /// Release a run's repositories when it ends, however it ends: a root
    /// agent execution's end events and a workflow execution's (AEGIS
    /// ADR-136 G4). A run that is neither holds nothing, and its release is
    /// a no-op. The ends that peers relay count too: the node that took a
    /// run's end need not be one that prepared its repositories (AEGIS
    /// ADR-152 D3).
    pub fn release_runs_on_end(self: Arc<Self>) {
        let mut events = self.event_bus.subscribe_cluster_wide();
        tokio::spawn(async move {
            use crate::domain::events::{ExecutionEvent, WorkflowEvent};
            use crate::infrastructure::event_bus::{DomainEvent, EventBusError};
            loop {
                let run = match events.recv().await {
                    Ok(DomainEvent::Execution(
                        ExecutionEvent::ExecutionCompleted { execution_id, .. }
                        | ExecutionEvent::ExecutionFailed { execution_id, .. }
                        | ExecutionEvent::ExecutionCancelled { execution_id, .. }
                        | ExecutionEvent::ExecutionTimedOut { execution_id, .. },
                    )) => execution_id.0,
                    Ok(DomainEvent::Workflow(
                        WorkflowEvent::WorkflowExecutionCompleted { execution_id, .. }
                        | WorkflowEvent::WorkflowExecutionFailed { execution_id, .. }
                        | WorkflowEvent::WorkflowExecutionCancelled { execution_id, .. },
                    )) => execution_id.0,
                    Ok(_) => continue,
                    Err(EventBusError::Lagged(n)) => {
                        warn!(skipped = n, "repository release listener lagged");
                        continue;
                    }
                    Err(_) => break,
                };
                self.release_run(run);
            }
        });
    }

    /// The binding a run names, read for `person` in `tenant_id`, with its
    /// label checked as a directory name; another person's binding is named
    /// by the first eight hex digits of its id (G3a).
    async fn run_binding(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        entry: &RunRepository,
    ) -> Result<GitRepoBinding, RunRepositoryError> {
        let not_yours = || {
            RunRepositoryError::Refused(format!(
                "repository '{}' is not one of yours",
                &entry.binding_id.0.to_string()[..8]
            ))
        };
        let Some(person) = person else {
            return Err(not_yours());
        };
        let binding = match self.get_binding(&entry.binding_id, tenant_id, person).await {
            Ok(binding) => binding,
            Err(GitRepoError::BindingNotFound | GitRepoError::NotOwned) => return Err(not_yours()),
            Err(e) => return Err(RunRepositoryError::Failed(e)),
        };
        if !is_mountable_label(&binding.label) {
            return Err(RunRepositoryError::Refused(format!(
                "repository '{}' cannot be mounted: its label must be letters, digits, '.', '_' or '-'",
                binding.label
            )));
        }
        if let GitRepoStatus::Failed { error } = &binding.status {
            let (what, again) = if clone_failed(&binding) {
                (
                    "clone",
                    "name the repository by its URL in a run to clone it again",
                )
            } else {
                ("refresh", "refresh the repository to try again")
            };
            return Err(RunRepositoryError::Refused(format!(
                "repository '{}' is not ready: its {what} failed: {error}; {again}",
                binding.label
            )));
        }
        if binding.status != GitRepoStatus::Ready {
            return Err(RunRepositoryError::Refused(format!(
                "repository '{}' is not ready (it is {}); start the run when its clone has finished",
                binding.label,
                status_word(&binding.status)
            )));
        }
        Ok(binding)
    }

    /// Fetch the binding's ref and check out `branch` in its tree (G5,
    /// G5a): the remote's copy when the remote has the branch, else the
    /// branch created from the ref; then the tree reset and its test files
    /// listed as `tree` says (AEGIS ADR-141's Update of 2026-10-14, R1 and
    /// R5), in the same git step or libgit2 pass.
    async fn check_out_work_branch(
        &self,
        binding: &GitRepoBinding,
        owner: &str,
        branch: &str,
        tree: &RunTreePreparation,
    ) -> Result<WorkBranchCheckout, GitRepoError> {
        let credential = self.resolve_credential(binding, Some(owner)).await?;
        match self.resolve_tree(binding).await? {
            Tree::Host(target_dir) => {
                let repo_url = binding.repo_url.clone();
                let git_ref = binding.git_ref.clone();
                let ssh_host_keys = binding.ssh_host_keys.clone();
                let branch = branch.to_string();
                let sparse = SparseCone::of(binding.sparse_paths.as_deref());
                let tree = tree.clone();
                tokio::task::spawn_blocking(move || {
                    work_branch_in_dir(
                        &target_dir,
                        &repo_url,
                        &git_ref,
                        &branch,
                        &sparse,
                        &tree,
                        credential,
                        &ssh_host_keys,
                    )
                })
                .await
                .map_err(|e| GitRepoError::GitFailed(format!("branch task panicked: {e}")))?
            }
            Tree::Volume(volume) => self
                .clone_executor
                .work_branch_ephemeral(binding, &volume, branch, tree, credential)
                .await
                .map_err(step_error),
        }
    }

    /// The mount of a binding's working tree at `/workspace/<label>` (G3a):
    /// a host directory's root, or the `repo` directory of any other volume.
    async fn tree_mount(&self, binding: &GitRepoBinding) -> Result<VolumeMount, GitRepoError> {
        let mount_point = PathBuf::from(format!("/workspace/{}", binding.label));
        Ok(match self.resolve_tree(binding).await? {
            Tree::Host(_) => {
                let volume = self
                    .volume_service
                    .volume_repo
                    .find_by_id(binding.volume_id)
                    .await
                    .map_err(|e| GitRepoError::VolumeProvisioningFailed(e.to_string()))?
                    .ok_or_else(|| {
                        GitRepoError::VolumeProvisioningFailed(format!(
                            "volume {} not found for binding {}",
                            binding.volume_id, binding.id
                        ))
                    })?;
                volume.to_mount(mount_point, AccessMode::ReadWrite)
            }
            Tree::Volume(volume) => {
                let mut mount = volume.to_mount(mount_point, AccessMode::ReadWrite);
                mount.remote_path = format!("{}/repo", mount.remote_path.trim_end_matches('/'));
                mount
            }
        })
    }

    /// Every check of G3 and G3a on a run's entries, before anything is
    /// held: each binding the person's, Ready, with a mountable label named
    /// once, its work branch (the run's default when none is given, G5a)
    /// not the binding's ref.
    async fn checked_entries(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        run: uuid::Uuid,
        entries: &[RunRepository],
    ) -> Result<Vec<(GitRepoBinding, String)>, RunRepositoryError> {
        let mut checked: Vec<(GitRepoBinding, String)> = Vec::with_capacity(entries.len());
        for entry in entries {
            let binding = self.run_binding(tenant_id, person, entry).await?;
            if checked
                .iter()
                .any(|(other, _)| other.label == binding.label)
            {
                return Err(RunRepositoryError::Refused(format!(
                    "repository '{}' is named twice",
                    binding.label
                )));
            }
            let branch = entry
                .branch
                .clone()
                .unwrap_or_else(|| default_work_branch(run));
            let ref_name = binding
                .git_ref
                .name()
                .ok_or_else(|| GitRepoError::GitFailed(DEFAULT_BRANCH_NOT_KNOWN.to_string()))?;
            if branch == ref_name {
                return Err(RunRepositoryError::Refused(format!(
                    "a run works on its own branch, not on '{ref_name}'"
                )));
            }
            checked.push((binding, branch));
        }
        Ok(checked)
    }

    fn drain_and_publish(&self, binding: &mut GitRepoBinding) {
        for event in binding.take_events() {
            self.event_bus.publish_git_repo_event(event);
        }
    }
}

/// The HTTPS username a git credential uses when its secret stores none (a
/// `username` field in OpenBao, read first): `x-access-token`, which GitHub
/// takes for a token and other hosts ignore beside one. It is the same for
/// every provider, as it was when the providers were matched by name; no
/// provider name is known here (AEGIS ADR-125, Update of 2026-10-04,
/// clause 1).
const DEFAULT_GIT_USERNAME: &str = "x-access-token";

fn default_username_for(_cb: &UserCredentialBinding) -> String {
    DEFAULT_GIT_USERNAME.to_string()
}

/// A credential of the provider `github` is for repositories on github.com.
fn check_credential_host(cb: &UserCredentialBinding, repo_url: &str) -> Result<(), GitRepoError> {
    if cb.provider.as_str() == GITHUB_PROVIDER
        && !crate::domain::git_repo::is_on_github_com(repo_url)
    {
        return Err(GitRepoError::GitHubCredentialElsewhere);
    }
    Ok(())
}

// ============================================================================
// HMAC verification
// ============================================================================

/// Verify an inbound webhook signature against the stored secret.
///
/// Returns `true` when the signature matches; `false` for any failure
/// (malformed header, algorithm mismatch, hex decode failure, or
/// signature mismatch). All comparisons use constant-time equality.
pub fn verify_webhook(auth: &WebhookAuth, payload: &[u8], secret: &[u8]) -> bool {
    match auth.provider {
        WebhookProvider::GitLab => ct_slice_eq(secret, auth.signature.as_bytes()),
        WebhookProvider::GitHub => {
            let Some(hex_sig) = auth.signature.strip_prefix("sha256=") else {
                return false;
            };
            let Ok(given) = hex::decode(hex_sig) else {
                return false;
            };
            let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret) else {
                return false;
            };
            mac.update(payload);
            let expected = mac.finalize().into_bytes();
            ct_slice_eq(&given, expected.as_slice())
        }
        WebhookProvider::Bitbucket => {
            let Some(hex_sig) = auth.signature.strip_prefix("sha1=") else {
                return false;
            };
            let Ok(given) = hex::decode(hex_sig) else {
                return false;
            };
            let Ok(mut mac) = Hmac::<Sha1>::new_from_slice(secret) else {
                return false;
            };
            mac.update(payload);
            let expected = mac.finalize().into_bytes();
            let valid = ct_slice_eq(&given, expected.as_slice());
            if valid {
                // Audit 002 §4.37.5 — Bitbucket Cloud's webhook signature
                // header uses HMAC-SHA1, which is past its cryptographic
                // shelf life. Bitbucket has not yet shipped a SHA-256
                // alternative, so we still honour the signature, but every
                // accepted SHA-1 verification gets a deprecation warning so
                // the operator dashboard can track the residual risk and
                // prepare to disable this provider once Bitbucket rolls a
                // stronger algorithm.
                warn!(
                    provider = "bitbucket",
                    algorithm = "hmac-sha1",
                    "accepted Bitbucket webhook with deprecated HMAC-SHA1 signature; \
                     track upgrade to HMAC-SHA256 when Bitbucket \
                     publishes the alternative header"
                );
            }
            valid
        }
    }
}

/// Length-checked constant-time slice equality. `subtle`'s
/// `ConstantTimeEq::ct_eq` on `[T]` panics when lengths differ, so we
/// short-circuit the length check ourselves.
fn ct_slice_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.ct_eq(b).into()
}

// ============================================================================
// Module-private helpers
// ============================================================================

/// Where a binding's working tree is (see `GitRepoService::resolve_tree`).
enum Tree {
    /// A HostPath volume's directory, worked in process by libgit2.
    Host(PathBuf),
    /// Any other volume, worked by a git step that mounts it.
    Volume(Box<Volume>),
}

// ============================================================================
// A run's repositories (AEGIS ADR-136 G3, G4, G5)
// ============================================================================

/// Why a run's repositories could not be prepared or mounted: a refusal of
/// G3 or G3a, answered to the caller in its own words, or a failure of the
/// git path.
#[derive(Debug, Error)]
pub enum RunRepositoryError {
    #[error("{0}")]
    Refused(String),
    #[error(transparent)]
    Failed(#[from] GitRepoError),
}

/// The most removed paths a run's preparation keeps for its narrative row
/// (AEGIS ADR-141's Update of 2026-10-14, R1).
pub const REMOVED_PATHS_KEPT: usize = 200;

/// What a run's preparation did for one repository (AEGIS ADR-136 G5b;
/// ADR-141's Update of 2026-10-14, R1 and R5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedRepository {
    pub label: String,
    pub branch: String,
    /// The commit the work branch stood at once checked out.
    pub started_from: String,
    /// Whether the branch was created from the binding's ref.
    pub created: bool,
    /// How the tree was reset.
    pub tree_reset: TreeReset,
    /// The paths the reset removed, as `git clean` prints them, at most
    /// [`REMOVED_PATHS_KEPT`].
    pub removed: Vec<String>,
    /// How many paths were removed, when more than `removed` keeps.
    pub removed_count: Option<usize>,
    /// The tracked files matching the run's test globs; `None` when it
    /// names none.
    pub tests: Option<Vec<String>>,
    /// The address git resolved `origin` to when it fetched.
    pub remote_used: Option<crate::domain::secrets::RedactedUrl>,
    pub prepared_at: chrono::DateTime<Utc>,
}

/// What a push would send, as its person reads it before approving (AEGIS
/// ADR-151).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushToShow {
    /// The binding's label.
    pub label: String,
    /// The binding's URL, with no user info.
    pub remote_url: String,
    pub commits: CommitsToPush,
}

/// What a run's push answers (AEGIS ADR-136 G5c, G8a, G8b).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunPush {
    pub branch: String,
    /// The binding's URL, with no user info.
    pub remote_url: String,
    /// The address git resolved `origin` to for the push.
    pub remote_used: Option<crate::domain::secrets::RedactedUrl>,
    /// The host's page of the branch.
    pub branch_url: String,
}

// ============================================================================
// The workflow interpreter's repository steps (AEGIS ADR-141 F5)
// ============================================================================

/// The refusal of a repository step in a workflow run that holds no
/// repository (AEGIS ADR-141 F5).
pub const RUN_HOLDS_NO_REPOSITORY: &str = "this run holds no repository";

/// The refusal of `aegis.git.land` called by anything but a workflow's own
/// landing step (AEGIS ADR-141 F8).
pub const LAND_IS_THE_WORKFLOWS: &str =
    "aegis.git.land is answered only for a workflow's own landing step";

/// What one of the workflow interpreter's repository steps answers (AEGIS
/// ADR-141 F5): the commit made or landed, the run's work branch, the
/// binding's ref, the diff, and, when the step did not act, the sentence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepositoryActionAnswer {
    pub commit_sha: Option<String>,
    pub branch: String,
    pub git_ref: String,
    pub diff: Option<String>,
    pub sentence: Option<String>,
}

impl RepositoryActionAnswer {
    pub fn refused(sentence: impl Into<String>) -> Self {
        Self {
            sentence: Some(sentence.into()),
            ..Self::default()
        }
    }
}

/// Why a repository step could not be answered at all.
#[derive(Debug, thiserror::Error)]
pub enum RepositoryActionError {
    #[error("unknown repository action '{0}': expected diff, commit, land, tree_diff, tree_write or tree_land")]
    UnknownAction(String),
    #[error("a commit message needs a subject line")]
    NoMessage,
    #[error("workflow execution {0} not found")]
    RunNotFound(uuid::Uuid),
    #[error("{0} is not configured on this node")]
    NotConfigured(&'static str),
    #[error("{0}")]
    Failed(String),
}

/// What a run's landing answers (AEGIS ADR-141 F8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunLanding {
    pub label: String,
    pub branch: String,
    /// The binding's ref, the branch the landing fast-forwarded.
    pub git_ref: String,
    /// The work branch's HEAD, now the ref's.
    pub commit_sha: String,
    /// The binding's URL, with no user info.
    pub remote_url: String,
    /// The host's page of the ref.
    pub branch_url: String,
}

/// The branch a binding's ref lands on, or the refusal of a tag or a commit
/// (AEGIS ADR-141 F8).
pub fn landing_ref(git_ref: &GitRef) -> Result<&str, GitRepoError> {
    match git_ref {
        GitRef::Branch(name) => Ok(name),
        GitRef::Tag(name) | GitRef::Commit(name) => Err(GitRepoError::NotABranch {
            git_ref: name.clone(),
        }),
        GitRef::DefaultBranch {} => Err(GitRepoError::GitFailed(
            DEFAULT_BRANCH_NOT_KNOWN.to_string(),
        )),
    }
}

/// A run's tree as `aegis.git.status` reads it (AEGIS ADR-136 G7c).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunTreeStatus {
    pub clean: bool,
    pub head: String,
}

/// The host's page of `branch` for a repository URL that holds no user info
/// (AEGIS ADR-136 G8b): an `http(s)` URL without `.git`, plus
/// `/tree/<branch>`; an scp-style or `ssh://` URL becomes
/// `https://<host>/<path>/tree/<branch>`. The branch is percent-encoded. An
/// address that is not shown has no page: it is answered as it is.
pub fn branch_url(remote_url: &str, branch: &str) -> String {
    let url = remote_url.trim();
    if url == crate::domain::secrets::UNPARSEABLE_URL {
        return url.to_string();
    }
    let base = if url.starts_with("https://") || url.starts_with("http://") {
        url.to_string()
    } else if let Some(rest) = url.strip_prefix("ssh://") {
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let host = authority.rsplit('@').next().unwrap_or(authority);
        let host = host.split(':').next().unwrap_or(host);
        format!("https://{host}/{path}")
    } else if let Some((host, path)) = url
        .split_once(':')
        .filter(|(host, _)| !host.is_empty() && !host.contains('/'))
    {
        let host = host.rsplit('@').next().unwrap_or(host);
        format!("https://{host}/{}", path.trim_start_matches('/'))
    } else {
        url.to_string()
    };
    let base = base.trim_end_matches('/');
    let base = base.strip_suffix(".git").unwrap_or(base);
    let branch = branch
        .split('/')
        .map(|part| url::form_urlencoded::byte_serialize(part.as_bytes()).collect::<String>())
        .collect::<Vec<_>>()
        .join("/");
    format!("{base}/tree/{branch}")
}

/// One repository mounted in a run's container.
#[derive(Debug, Clone)]
pub struct RunMount {
    pub label: String,
    pub mount: VolumeMount,
}

/// The tier a caller's git repository bindings are counted against: a
/// consumer's own Zaru tier, and Enterprise for every other identity and
/// for none.
pub fn zaru_tier_of(identity: Option<&UserIdentity>) -> ZaruTier {
    match identity.map(|identity| &identity.identity_kind) {
        Some(IdentityKind::ConsumerUser { zaru_tier, .. }) => zaru_tier.clone(),
        _ => ZaruTier::Enterprise,
    }
}

/// Whether `credential` is `owner`'s own active one, kept in another tenant
/// than `tenant_id` (AEGIS ADR-136 G2, Update of 2026-12-30). Only then does
/// a refusal say so: nothing is told about another person's credential, nor
/// about a connection that holds an App's key, which serves no repository.
fn own_active_elsewhere(
    credential: &UserCredentialBinding,
    tenant_id: &TenantId,
    owner: &str,
) -> bool {
    credential.owner_user_id == owner
        && credential.status == CredentialStatus::Active
        && credential.credential_type != crate::domain::credential::CredentialType::App
        && &credential.tenant_id != tenant_id
}

/// The answer to a webhook whose signature could not be checked, because its
/// repository or that repository's secret could not be read.
const WEBHOOK_NOT_CHECKED: &str = "this webhook cannot be checked now";

/// The answer to a signed push that did not refresh its repository: its
/// team's workspace takes none now, or the refresh failed. It does not say
/// which.
const NO_WEBHOOKS_NOW: &str = "this repository is not refreshed by webhooks now";

/// What a webhook's sender is answered when a signed push did not refresh
/// the binding `id` because of `error`: [`NO_WEBHOOKS_NOW`], whatever the
/// error. The answer is read in the git host's delivery log, not by the
/// repository's owner, who finds a failed refresh's reason in the binding's
/// status (AEGIS ADR-136 G2, Update of 2026-12-30); the log has every reason.
/// Only a tier without webhook refresh is answered as it is (ADR-081 SD6).
fn webhook_refusal(id: GitRepoBindingId, error: GitRepoError) -> GitRepoError {
    if matches!(error, GitRepoError::TierFeatureNotIncluded { .. }) {
        return error;
    }
    warn!(binding_id = %id, %error, "a signed push did not refresh its repository");
    GitRepoError::WebhookRejected(NO_WEBHOOKS_NOW.to_string())
}

/// The provider of a GitHub credential binding (AEGIS ADR-136 G1).
pub const GITHUB_PROVIDER: &str = "github";

/// The refusal of a repository named by its URL when its person holds no
/// active GitHub credential to make its binding with (AEGIS ADR-141 F2a).
pub const NO_GITHUB_CREDENTIAL: &str = "no active GitHub credential of yours";

/// The refusal of a clone inside a run naming a credential the run's
/// `contexts` did not choose.
pub const CREDENTIAL_NOT_THE_RUNS: &str =
    "The credential named for this repository is not one this run chose.";

/// The refusal of a repository named by its URL when the person's binding
/// of it was linked with another GitHub credential than the one the run
/// names (Zaru ADR-0071 D1 (d)).
pub const LINKED_WITH_ANOTHER_GITHUB_CREDENTIAL: &str = "your binding of this repository is linked with another GitHub credential than the one this run names; name its binding_id, or choose a profile that names that credential";

/// The refusal of a repository named by its URL when its person holds
/// `count` active GitHub credentials, so which one makes its binding is not
/// known (AEGIS ADR-141 F2a).
pub fn several_github_credentials(count: usize) -> String {
    format!(
        "you have {count} active GitHub credentials, so which one reaches this repository is not known; link the repository with the one to use, then name its binding_id"
    )
}

/// The refusal of a repository named by its URL on a node that cannot find
/// or make its binding.
pub const URL_NOT_RESOLVED: &str =
    "this node cannot find a repository by its URL; name its binding_id";

/// What a run needs of its repositories: prepared once when the run starts
/// (checked, held, the work branch checked out), mounted in each of its
/// agent executions, released when it ends (AEGIS ADR-136 G3 to G5).
#[async_trait]
pub trait RunRepositories: Send + Sync {
    /// [`Self::resolve_requested`], without waiting for the clones it begins:
    /// what only a clone can tell is answered by
    /// [`NamedRepositories::cloning`], everything else is refused here.
    async fn name_requested(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        tier: ZaruTier,
        github: &ServerChoice,
        requested: Vec<RequestedRepository>,
    ) -> Result<NamedRepositories, RunRepositoryError> {
        let entries = self
            .resolve_requested(tenant_id, person, tier, github, requested)
            .await?;
        Ok(NamedRepositories {
            entries,
            cloning: None,
        })
    }

    /// At a run's start, before any container: every entry checked (G3,
    /// G3a), every binding held for `run` (G4a), each work branch checked
    /// out (G5, G5a). Answers the entries with each branch filled in, the
    /// run's default where none was given. Nothing stays held on a refusal.
    async fn prepare_for_run(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        run: uuid::Uuid,
        entries: &[RunRepository],
    ) -> Result<Vec<RunRepository>, RunRepositoryError>;

    /// For each agent execution of `run` (its root, a workflow state, a
    /// child): the entries checked again and the mount of each tree at
    /// `/workspace/<label>`. A binding no run holds is held for `run` again
    /// (after a restart, G4a); one another run holds is refused.
    async fn mounts_for_run(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        run: uuid::Uuid,
        entries: &[RunRepository],
    ) -> Result<Vec<RunMount>, RunRepositoryError>;

    /// Before a run is prepared: each entry naming a repository by its URL
    /// replaced by a binding of it (AEGIS ADR-141 F2a), reached only through
    /// the GitHub binding the run named in `github`, its `contexts`' choice
    /// for GitHub (Zaru ADR-0071 D1 (d)): the person's own binding of that
    /// URL and ref, else one made from the named credential, its clone
    /// awaited. Entries naming a binding pass as given; nothing is held. A
    /// node that cannot resolve a URL refuses it.
    async fn resolve_requested(
        &self,
        _tenant_id: &TenantId,
        _person: Option<&str>,
        _tier: ZaruTier,
        _github: &ServerChoice,
        requested: Vec<RequestedRepository>,
    ) -> Result<Vec<RunRepository>, RunRepositoryError> {
        requested
            .into_iter()
            .map(|entry| match entry {
                RequestedRepository::Binding(entry) => Ok(entry),
                RequestedRepository::Url(_) => {
                    Err(RunRepositoryError::Refused(URL_NOT_RESOLVED.to_string()))
                }
            })
            .collect()
    }

    /// Release every binding `run` holds.
    fn release_run(&self, run: uuid::Uuid);

    /// What `run`'s preparation did, once: the first agent execution of the
    /// run takes it to publish its narrative rows (AEGIS ADR-136 G5b, G13a).
    fn take_prepared(&self, run: uuid::Uuid) -> Vec<PreparedRepository>;
}

/// A clone that runs in a task of its own.
pub type CloneTask = tokio::task::JoinHandle<Result<(), GitRepoError>>;

/// The clones begun for one run, each with its binding.
type CloneTasks = Vec<(GitRepoBindingId, CloneTask)>;

/// The end of the clones a run waits for: a clone that failed is refused with
/// its own sentence. The clones go on when this is dropped.
pub type Cloning = futures::future::BoxFuture<'static, Result<(), RunRepositoryError>>;

/// A run's repositories, each a binding by now.
#[derive(Default)]
pub struct NamedRepositories {
    pub entries: Vec<RunRepository>,
    /// The clones the run has to wait for, where it has to.
    pub cloning: Option<Cloning>,
}

/// Wait for `clones`, and answer the first failure in their order.
async fn all_cloned(clones: CloneTasks) -> Result<(), RunRepositoryError> {
    for (_, clone) in clones {
        let cloned = clone.await.map_err(|e| {
            refusal_of(GitRepoError::Internal(format!("the clone task ended: {e}")))
        })?;
        cloned.map_err(|e| match e {
            GitRepoError::CloneFailed(sentence) => RunRepositoryError::Refused(sentence),
            other => refusal_of(other),
        })?;
    }
    Ok(())
}

/// The bindings runs hold, and what their preparation did.
#[async_trait]
impl crate::application::held_runs::HeldByRuns for GitRepoService {
    fn what(&self) -> &'static str {
        "repositories"
    }

    async fn runs(&self) -> Vec<uuid::Uuid> {
        let mut runs: std::collections::HashSet<uuid::Uuid> = self
            .run_holds
            .lock()
            .expect("run holds lock")
            .values()
            .copied()
            .collect();
        runs.extend(
            self.run_preparations
                .lock()
                .expect("run preparations lock")
                .keys(),
        );
        runs.into_iter().collect()
    }

    async fn free(&self, run: uuid::Uuid) {
        GitRepoService::release_run(self, run);
    }
}

#[async_trait]
impl RunRepositories for GitRepoService {
    async fn resolve_requested(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        tier: ZaruTier,
        github: &ServerChoice,
        requested: Vec<RequestedRepository>,
    ) -> Result<Vec<RunRepository>, RunRepositoryError> {
        let named = self
            .name_requested(tenant_id, person, tier, github, requested)
            .await?;
        if let Some(cloning) = named.cloning {
            cloning.await?;
        }
        Ok(named.entries)
    }

    async fn name_requested(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        tier: ZaruTier,
        github: &ServerChoice,
        requested: Vec<RequestedRepository>,
    ) -> Result<NamedRepositories, RunRepositoryError> {
        let mut entries = Vec::with_capacity(requested.len());
        let mut clones = CloneTasks::new();
        for entry in requested {
            entries.push(match entry {
                RequestedRepository::Binding(entry) => entry,
                RequestedRepository::Url(by_url) => {
                    let tier = tier.clone();
                    self.binding_for_url(tenant_id, person, tier, github, by_url, &mut clones)
                        .await?
                }
            });
        }
        let cloning = (!clones.is_empty()).then(|| Box::pin(all_cloned(clones)) as Cloning);
        Ok(NamedRepositories { entries, cloning })
    }

    async fn prepare_for_run(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        run: uuid::Uuid,
        entries: &[RunRepository],
    ) -> Result<Vec<RunRepository>, RunRepositoryError> {
        // A purge pattern naming a path outside the repository is refused
        // before anything is held (AEGIS ADR-141's Update of 2026-10-14, R1).
        for pattern in entries.iter().flat_map(|e| e.purge.iter().flatten()) {
            check_purge_pattern(pattern).map_err(RunRepositoryError::Refused)?;
        }
        let checked = self
            .checked_entries(tenant_id, person, run, entries)
            .await?;
        let mut taken = Vec::new();
        for (binding, _) in &checked {
            match self.hold_for_run(binding, run).await {
                Ok(true) => taken.push(binding.id),
                Ok(false) => {}
                Err(refused) => {
                    self.release_ids(run, &taken).await;
                    return Err(refused);
                }
            }
        }
        let held: Vec<_> = checked.iter().map(|(binding, _)| binding.id).collect();
        let owner = person.unwrap_or_default();
        // The author is the platform's: any an entry carried is replaced by
        // the person's own, or removed when there is none (G5d).
        let author = self.run_author(person).await;
        let mut prepared = Vec::with_capacity(checked.len());
        let mut preparations = Vec::with_capacity(checked.len());
        for ((binding, branch), entry) in checked.into_iter().zip(entries) {
            // On record before each git step, for the other nodes and for
            // this one after a restart.
            if let Err(e) = self.record_hold(tenant_id, run, &held).await {
                self.give_up_holds(tenant_id, run, &taken).await;
                return Err(RunRepositoryError::Failed(e));
            }
            let tree = RunTreePreparation {
                tree_reset: entry.tree_reset.unwrap_or_default(),
                purge: entry.purge.clone().unwrap_or_default(),
                test_globs: entry.test_globs.clone(),
            };
            match self
                .check_out_work_branch(&binding, owner, &branch, &tree)
                .await
            {
                Ok(WorkBranchCheckout {
                    started_from,
                    created,
                    removed,
                    tests,
                    remote_used,
                }) => {
                    info!(
                        run = %run,
                        repository = %binding.label,
                        branch = %branch,
                        started_from = %started_from,
                        created,
                        tree_reset = tree.tree_reset.as_str(),
                        removed = ?removed,
                        "a run's repository is prepared"
                    );
                    let removed_count =
                        (removed.len() > REMOVED_PATHS_KEPT).then_some(removed.len());
                    let mut kept = removed;
                    kept.truncate(REMOVED_PATHS_KEPT);
                    preparations.push(PreparedRepository {
                        label: binding.label.clone(),
                        branch: branch.clone(),
                        started_from: started_from.clone(),
                        created,
                        tree_reset: tree.tree_reset,
                        removed: kept,
                        removed_count,
                        tests: tests.clone(),
                        remote_used,
                        prepared_at: Utc::now(),
                    });
                    prepared.push(RunRepository {
                        binding_id: binding.id,
                        branch: Some(branch),
                        author: author.clone(),
                        label: Some(binding.label.clone()),
                        git_ref: binding.git_ref.name().map(str::to_string),
                        started_from: Some(started_from),
                        tree_reset: entry.tree_reset,
                        purge: entry.purge.clone(),
                        test_globs: entry.test_globs.clone(),
                        tests,
                    });
                }
                Err(e) => {
                    self.give_up_holds(tenant_id, run, &taken).await;
                    return Err(RunRepositoryError::Failed(e));
                }
            }
        }
        self.run_preparations
            .lock()
            .expect("run preparations lock")
            .insert(run, preparations);
        Ok(prepared)
    }

    async fn mounts_for_run(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        run: uuid::Uuid,
        entries: &[RunRepository],
    ) -> Result<Vec<RunMount>, RunRepositoryError> {
        let checked = self
            .checked_entries(tenant_id, person, run, entries)
            .await?;
        // Each state of a run mounts again, so each is held to the team and
        // the membership as they are now.
        for (binding, _) in &checked {
            if let Err(e) = self.refuse_unless_usable_now(binding, person).await {
                return Err(self.refusal_at_mount(tenant_id, person, e).await);
            }
        }
        let mut mounts = Vec::with_capacity(checked.len());
        for (binding, _) in &checked {
            self.hold_for_run(binding, run).await?;
            mounts.push(RunMount {
                label: binding.label.clone(),
                mount: self.tree_mount(binding).await?,
            });
        }
        Ok(mounts)
    }

    fn release_run(&self, run: uuid::Uuid) {
        GitRepoService::release_run(self, run);
    }

    fn take_prepared(&self, run: uuid::Uuid) -> Vec<PreparedRepository> {
        self.run_preparations
            .lock()
            .expect("run preparations lock")
            .remove(&run)
            .unwrap_or_default()
    }
}

/// Releases a run's repositories when dropped, unless it was given none or
/// was disarmed (AEGIS ADR-136 G4): every early return of a start after the
/// run was prepared, and the end of the task that runs it, drop it.
pub struct RunHoldGuard {
    repositories: Option<Arc<dyn RunRepositories>>,
    run: uuid::Uuid,
}

impl RunHoldGuard {
    pub fn new(repositories: Option<Arc<dyn RunRepositories>>, run: uuid::Uuid) -> Self {
        Self { repositories, run }
    }

    /// Keep the hold: the run has started and its end releases it.
    pub fn disarm(mut self) {
        self.repositories = None;
    }
}

impl Drop for RunHoldGuard {
    fn drop(&mut self) {
        if let Some(repositories) = self.repositories.take() {
            repositories.release_run(self.run);
        }
    }
}

impl GitRepoService {
    /// Release the holds `run` took in a call that is now refused.
    async fn release_ids(&self, run: uuid::Uuid, ids: &[GitRepoBindingId]) {
        {
            let mut holds = self.run_holds.lock().expect("run holds lock");
            for id in ids {
                if holds.get(id) == Some(&run) {
                    holds.remove(id);
                }
            }
        }
        let Some(store) = self.run_hold_store.as_deref() else {
            return;
        };
        if ids.is_empty() {
            return;
        }
        if let Err(error) = store.release(run, ids).await {
            warn!(%run, %error, "the hold of a run that was not prepared stays on record until it lapses");
        }
    }
}

/// The word a refusal uses for a binding's status (G3).
/// A failed binding creation for a repository named by its URL, as the
/// run's refusal: what the person can act on is refused in the service's
/// own words; a store or secret failure is a failure.
fn refusal_of(e: GitRepoError) -> RunRepositoryError {
    match e {
        GitRepoError::Repository(_)
        | GitRepoError::SecretResolutionFailed(_)
        | GitRepoError::NotForGit(_)
        | GitRepoError::Internal(_) => RunRepositoryError::Failed(e),
        other => RunRepositoryError::Refused(other.to_string()),
    }
}

/// The refusal of an act on `binding` from outside the run that holds it,
/// which names that run where it was read (`hold`).
fn held_by(binding: &GitRepoBinding, hold: Option<&RunHold>) -> GitRepoError {
    GitRepoError::HeldByRun {
        label: binding.label.clone(),
        by: match hold {
            Some(hold) => format!("a run ({})", hold.named()),
            None => "a run".to_string(),
        },
    }
}

/// Whether `binding` is `Failed` from a clone: it never cloned, so the
/// failure is its clone's, not a refresh's.
fn clone_failed(binding: &GitRepoBinding) -> bool {
    matches!(binding.status, GitRepoStatus::Failed { .. }) && binding.last_cloned_at.is_none()
}

fn status_word(status: &GitRepoStatus) -> &'static str {
    match status {
        GitRepoStatus::Pending => "pending",
        GitRepoStatus::Cloning => "cloning",
        GitRepoStatus::Ready => "ready",
        GitRepoStatus::Refreshing => "refreshing",
        GitRepoStatus::Failed { .. } => "failed",
        GitRepoStatus::Deleted => "deleted",
    }
}

/// Attach `credential` to `callbacks` for the server of `url` alone. The
/// guard of an SSH key must outlive the git call.
fn attach_credential(
    callbacks: &mut git2::RemoteCallbacks<'_>,
    credential: Option<&ResolvedCredential>,
    url: &str,
) -> Result<Option<crate::application::git_ssh_key::SshKeyTempFile>, GitRepoError> {
    match credential {
        None => Ok(None),
        Some(ResolvedCredential::HttpsPat { username, token }) => {
            let username = username.clone();
            let token = token.clone();
            let server = server_of(url);
            callbacks.credentials(move |asked, _user_from_url, _allowed| {
                only_for(&server, asked)?;
                git2::Cred::userpass_plaintext(&username, token.expose())
            });
            Ok(None)
        }
        Some(ResolvedCredential::SshKey {
            private_key_pem,
            passphrase,
        }) => attach_ssh_credentials(
            callbacks,
            private_key_pem.expose(),
            passphrase.as_ref().map(|p| p.expose()),
        )
        .map(Some)
        .map_err(|e| GitRepoError::GitFailed(e.to_string())),
    }
}

/// The work-branch checkout on a host directory, by libgit2 (AEGIS ADR-136
/// G5a): the ref fetched from the binding's URL ([`OwnRepository`]), then
/// `origin` pointed at it; the remote's copy of `branch` checked out when the remote lists it, else
/// `branch` created from the ref; then, in the same pass, the tree reset as
/// `tree` says and its tracked test files listed, as the volume's git step
/// does (AEGIS ADR-141's Update of 2026-10-14, R1 and R5). Of a binding with
/// sparse paths only what `sparse` holds is in the tree afterwards. An
/// error's text holds no part of the credential.
#[allow(clippy::too_many_arguments)]
fn work_branch_in_dir(
    target_dir: &std::path::Path,
    repo_url: &SensitiveUrl,
    git_ref: &GitRef,
    branch: &str,
    sparse: &SparseCone,
    tree: &RunTreePreparation,
    credential: Option<ResolvedCredential>,
    ssh_host_keys: &[crate::domain::git_host_keys::SshHostKey],
) -> Result<WorkBranchCheckout, GitRepoError> {
    let (url, credential) = clone_credential(repo_url.expose(), credential);
    let secrets = remote_secrets(&url, credential.as_ref());
    let failed = |said: &str| {
        GitRepoError::GitFailed(said_of_remote(repo_url, redact_git_output(said, &secrets)))
    };
    let git = |e: git2::Error| failed(e.message());
    let keys = host_keys_for(&url, ssh_host_keys).map_err(|m| failed(&m))?;
    let callbacks = || -> Result<_, GitRepoError> {
        let mut callbacks = git2::RemoteCallbacks::new();
        if let Some(keys) = keys.clone() {
            check_ssh_host_key(&mut callbacks, keys);
        }
        let guard = attach_credential(&mut callbacks, credential.as_ref(), &url)?;
        Ok((callbacks, guard))
    };

    let own = OwnRepository::beside(target_dir, &url)
        .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;
    let own_repo = own.open().map_err(git)?;
    let mut remote = own.remote(&own_repo).map_err(git)?;

    // Does the remote have the branch? (`ls-remote`)
    let branch_ref = format!("refs/heads/{branch}");
    let on_remote = {
        let (cbs, _guard) = callbacks()?;
        let connection = remote
            .connect_auth(git2::Direction::Fetch, Some(cbs), None)
            .map_err(git)?;
        let listed = connection.list().map_err(git)?;
        listed.iter().any(|head| head.name() == branch_ref)
    };

    let mut refspecs: Vec<String> = match git_ref {
        GitRef::Branch(name) => vec![format!("+refs/heads/{name}:refs/remotes/origin/{name}")],
        GitRef::Tag(name) => vec![format!("+refs/tags/{name}:refs/tags/{name}")],
        GitRef::Commit(_) => vec![
            "+refs/heads/*:refs/remotes/origin/*".to_string(),
            "+refs/tags/*:refs/tags/*".to_string(),
        ],
        GitRef::DefaultBranch {} => return Err(failed(DEFAULT_BRANCH_NOT_KNOWN)),
    };
    if on_remote {
        refspecs.push(format!("+{branch_ref}:refs/remotes/origin/{branch}"));
    }
    {
        let (cbs, _guard) = callbacks()?;
        let mut fetch_opts = git2::FetchOptions::new();
        fetch_opts.remote_callbacks(cbs);
        let specs: Vec<&str> = refspecs.iter().map(String::as_str).collect();
        remote
            .fetch(&specs, Some(&mut fetch_opts), None)
            .map_err(git)?;
    }
    own.keep_shallow()
        .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;
    let remote_used = address_used(&remote);

    // Nothing reaches the remote from here on: the tree and its settings.
    let repo = open_tree(target_dir).map_err(git)?;
    if repo.find_remote("origin").is_ok() {
        repo.remote_set_url("origin", &url).map_err(git)?;
    } else {
        repo.remote("origin", &url).map_err(git)?;
    }

    let start = if on_remote {
        repo.find_reference(&format!("refs/remotes/origin/{branch}"))
            .and_then(|r| r.peel_to_commit())
            .map_err(git)?
    } else {
        match git_ref {
            GitRef::Branch(name) => repo
                .find_reference(&format!("refs/remotes/origin/{name}"))
                .and_then(|r| r.peel_to_commit()),
            GitRef::Tag(name) => repo
                .find_reference(&format!("refs/tags/{name}"))
                .and_then(|r| r.peel_to_commit()),
            GitRef::Commit(sha) => git2::Oid::from_str(sha).and_then(|oid| repo.find_commit(oid)),
            GitRef::DefaultBranch {} => return Err(failed(DEFAULT_BRANCH_NOT_KNOWN)),
        }
        .map_err(git)?
    };

    // `checkout --force -B <branch> <start>`: HEAD leaves the branch first,
    // since libgit2 will not move the branch HEAD is on.
    repo.set_head_detached(start.id()).map_err(git)?;
    repo.branch(branch, &start, true).map_err(git)?;
    repo.set_head(&branch_ref).map_err(git)?;
    repo.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))
        .map_err(git)?;
    if tree.tree_reset == TreeReset::Hard {
        // `reset --hard <start>`; its `clean -ffdx` follows below.
        repo.reset(
            start.as_object(),
            git2::ResetType::Hard,
            Some(git2::build::CheckoutBuilder::new().force()),
        )
        .map_err(git)?;
    }
    // After the last checkout: each writes the whole commit.
    sparse.narrow(&repo).map_err(|e| failed(&e.to_string()))?;

    let mut removed = Vec::new();
    match tree.tree_reset {
        TreeReset::None => {
            clean_in_dir(&repo, target_dir, false, &[], &mut removed)?;
        }
        TreeReset::Hard => {
            // `clean -ffdx`.
            clean_in_dir(&repo, target_dir, true, &[], &mut removed)?;
        }
        TreeReset::List => {
            // `clean -ffd`, then `clean -ffdx -- ':(glob)<pattern>'` each.
            clean_in_dir(&repo, target_dir, false, &[], &mut removed)?;
            for pattern in &tree.purge {
                clean_in_dir(
                    &repo,
                    target_dir,
                    true,
                    std::slice::from_ref(pattern),
                    &mut removed,
                )?;
            }
        }
    }

    // `ls-files -- ':(glob)<glob>'…`: the tracked files the globs match.
    let tests = match &tree.test_globs {
        None => None,
        Some(globs) if globs.is_empty() => Some(Vec::new()),
        Some(globs) => {
            let index = repo.index().map_err(git)?;
            Some(
                index
                    .iter()
                    .filter_map(|entry| String::from_utf8(entry.path).ok())
                    .filter(|path| globs.iter().any(|glob| pathspec_matches(glob, path)))
                    .collect(),
            )
        }
    };

    Ok(WorkBranchCheckout {
        started_from: start.id().to_string(),
        created: !on_remote,
        removed,
        tests,
        remote_used,
    })
}

/// `git clean -ffd` on a host directory by libgit2, or `-ffdx` when
/// `ignored`, limited to `patterns` when there are any: each removed path
/// pushed onto `removed` as git prints it, a directory removed whole with
/// its trailing `/`. A directory no pattern matches is walked for paths
/// inside it that one does, as git does.
fn clean_in_dir(
    repo: &git2::Repository,
    target_dir: &std::path::Path,
    ignored: bool,
    patterns: &[String],
    removed: &mut Vec<String>,
) -> Result<(), GitRepoError> {
    let candidates = if ignored {
        // `-x`: every path that is not tracked, a directory holding no
        // tracked file taken whole, as git takes it. libgit2's status
        // leaves out an ignored file in an ignored directory that also
        // holds a tracked one, which git cleans.
        let tracked: std::collections::BTreeSet<String> = repo
            .index()
            .map_err(|e| GitRepoError::GitFailed(format!("clean: {}", e.message())))?
            .iter()
            .filter_map(|entry| String::from_utf8(entry.path).ok())
            .collect();
        let mut candidates = Vec::new();
        untracked_paths(target_dir, "", &tracked, &mut candidates)
            .map_err(|e| GitRepoError::GitFailed(format!("clean: {e}")))?;
        candidates
    } else {
        let mut options = git2::StatusOptions::new();
        options
            .include_untracked(true)
            .recurse_untracked_dirs(false)
            .include_ignored(false);
        repo.statuses(Some(&mut options))
            .map_err(|e| GitRepoError::GitFailed(format!("clean: {}", e.message())))?
            .iter()
            .filter(|entry| entry.status().contains(git2::Status::WT_NEW))
            .filter_map(|entry| entry.path().ok().map(str::to_string))
            .collect()
    };
    for candidate in candidates {
        clean_candidate(target_dir, &candidate, patterns, removed)?;
    }
    Ok(())
}

/// The paths under `prefix` (relative, empty or ending in `/`) that no
/// `tracked` path is or lies under, in name order: a file by its path, a
/// directory holding no tracked file by its path and a trailing `/`. The
/// repository's own `.git` is left out.
fn untracked_paths(
    target_dir: &std::path::Path,
    prefix: &str,
    tracked: &std::collections::BTreeSet<String>,
    out: &mut Vec<String>,
) -> std::io::Result<()> {
    let mut names: Vec<String> = std::fs::read_dir(target_dir.join(prefix))?
        .filter_map(|child| child.ok())
        .filter_map(|child| child.file_name().into_string().ok())
        .filter(|name| !(prefix.is_empty() && name == ".git"))
        .collect();
    names.sort();
    for name in names {
        let path = format!("{prefix}{name}");
        let full = target_dir.join(&path);
        if full.is_dir() && !full.is_symlink() {
            let dir = format!("{path}/");
            let holds_tracked = tracked
                .range(dir.clone()..)
                .next()
                .is_some_and(|first| first.starts_with(&dir));
            if holds_tracked {
                untracked_paths(target_dir, &dir, tracked, out)?;
            } else {
                out.push(dir);
            }
        } else if !tracked.contains(&path) {
            out.push(path);
        }
    }
    Ok(())
}

/// Remove `candidate` (relative to `target_dir`, a directory ending in `/`)
/// when no `patterns` are given or one matches it; else walk into a
/// directory for what one matches.
fn clean_candidate(
    target_dir: &std::path::Path,
    candidate: &str,
    patterns: &[String],
    removed: &mut Vec<String>,
) -> Result<(), GitRepoError> {
    let path = target_dir.join(candidate.trim_end_matches('/'));
    let is_dir = path.is_dir() && !path.is_symlink();
    let candidate = if is_dir && !candidate.ends_with('/') {
        format!("{candidate}/")
    } else {
        candidate.to_string()
    };
    let clean = |e: std::io::Error| GitRepoError::GitFailed(format!("clean: {e}"));
    if patterns.is_empty() || patterns.iter().any(|p| pathspec_matches(p, &candidate)) {
        if is_dir {
            std::fs::remove_dir_all(&path).map_err(clean)?;
        } else {
            std::fs::remove_file(&path).map_err(clean)?;
        }
        removed.push(candidate);
        return Ok(());
    }
    if is_dir
        && patterns
            .iter()
            .any(|p| pathspec_may_match_inside(p, &candidate))
    {
        let mut children: Vec<String> = std::fs::read_dir(&path)
            .map_err(clean)?
            .filter_map(|child| child.ok())
            .filter_map(|child| child.file_name().into_string().ok())
            .collect();
        children.sort();
        for child in children {
            clean_candidate(
                target_dir,
                &format!("{candidate}{child}"),
                patterns,
                removed,
            )?;
        }
    }
    Ok(())
}

/// Whether a `:(glob)` pathspec `pattern` matches `path` as git matches it:
/// a pattern with no wildcard matches the path itself or any path inside
/// it; one with a wildcard matches the whole path by `wildmatch` with
/// `WM_PATHNAME` (`*` and `?` stop at `/`, `**/` spans directories, a
/// trailing `/**` everything inside). A directory's path ends in `/`, so
/// a wildcard pattern matches a directory only when written `dir/` or
/// `dir/**`.
fn pathspec_matches(pattern: &str, path: &str) -> bool {
    if has_wildcard(pattern) {
        return wildmatch(pattern.as_bytes(), path.as_bytes(), true);
    }
    let literal = pattern.trim_end_matches('/');
    if pattern.ends_with('/') && !path.ends_with('/') && path == literal {
        return false;
    }
    let bare = path.trim_end_matches('/');
    bare == literal || path.starts_with(&format!("{literal}/"))
}

/// Whether a path inside the directory `dir` (ending in `/`) could match
/// `pattern`: its part before the first wildcard and `dir` agree.
fn pathspec_may_match_inside(pattern: &str, dir: &str) -> bool {
    let fixed = match pattern.find(['*', '?', '[', '\\']) {
        Some(at) => &pattern[..at],
        None => pattern,
    };
    fixed.starts_with(dir) || dir.starts_with(fixed)
}

fn has_wildcard(pattern: &str) -> bool {
    pattern.contains(['*', '?', '[', '\\'])
}

/// git's `wildmatch` with `WM_PATHNAME`: `text` matched whole by `pattern`.
/// `segment_start` says the pattern stands at the start of a path segment,
/// where `**` followed by `/` or the end spans directories.
fn wildmatch(pattern: &[u8], text: &[u8], segment_start: bool) -> bool {
    match pattern.first() {
        None => text.is_empty(),
        Some(b'*') => {
            if pattern.get(1) == Some(&b'*')
                && segment_start
                && matches!(pattern.get(2), None | Some(b'/'))
            {
                if pattern.len() == 2 {
                    return true;
                }
                let rest = &pattern[3..];
                if wildmatch(rest, text, true) {
                    return true;
                }
                return text
                    .iter()
                    .enumerate()
                    .any(|(at, &c)| c == b'/' && wildmatch(rest, &text[at + 1..], true));
            }
            let rest = {
                let stars = pattern.iter().take_while(|&&c| c == b'*').count();
                &pattern[stars..]
            };
            for at in 0..=text.len() {
                if wildmatch(rest, &text[at..], false) {
                    return true;
                }
                if text.get(at) == Some(&b'/') {
                    return false;
                }
            }
            false
        }
        Some(b'?') => match text.first() {
            Some(&c) if c != b'/' => wildmatch(&pattern[1..], &text[1..], false),
            _ => false,
        },
        Some(b'[') => {
            let Some(&c) = text.first() else {
                return false;
            };
            if c == b'/' {
                return false;
            }
            let mut at = 1;
            let negated = matches!(pattern.get(at), Some(b'!') | Some(b'^'));
            if negated {
                at += 1;
            }
            let mut matched = false;
            let mut first = true;
            loop {
                match pattern.get(at) {
                    None => return false,
                    Some(b']') if !first => break,
                    Some(&low) => {
                        if pattern.get(at + 1) == Some(&b'-')
                            && pattern.get(at + 2).is_some_and(|&h| h != b']')
                        {
                            let high = pattern[at + 2];
                            matched |= low <= c && c <= high;
                            at += 3;
                        } else {
                            matched |= low == c;
                            at += 1;
                        }
                    }
                }
                first = false;
            }
            matched != negated && wildmatch(&pattern[at + 1..], &text[1..], false)
        }
        Some(b'\\') => match (pattern.get(1), text.first()) {
            (Some(p), Some(t)) if p == t => wildmatch(&pattern[2..], &text[1..], *t == b'/'),
            _ => false,
        },
        Some(&p) => match text.first() {
            Some(&t) if t == p => wildmatch(&pattern[1..], &text[1..], t == b'/'),
            _ => false,
        },
    }
}

/// A git step's failure as the commit, push and diff calls answer it.
fn step_error(e: CloneError) -> GitRepoError {
    match e {
        CloneError::Git(m) | CloneError::Io(m) => GitRepoError::GitFailed(m),
        CloneError::NotYetImplemented(m) => GitRepoError::NotYetImplemented(m),
        CloneError::RemoteAhead(branch) => GitRepoError::RemoteAhead { branch },
        CloneError::ChangedSinceShown => GitRepoError::ChangedSinceShown,
    }
}

/// Why a clone or a refresh of a repository that is being removed did not run.
const BEING_DELETED: &str = "the repository is being deleted";

/// Whether `volume` is deleted or in deletion: no git step writes to it.
fn in_deletion(volume: &Volume) -> bool {
    matches!(
        volume.status,
        VolumeStatus::Deleting | VolumeStatus::Deleted
    )
}

/// The person a binding's volume belongs to, when it is a persistent one.
fn volume_owner(volume: &Volume) -> Option<&str> {
    match &volume.ownership {
        VolumeOwnership::Persistent { owner } => Some(owner.as_str()),
        _ => None,
    }
}

/// Concurrency gate for B2 commit / push / diff.
///
/// Only [`GitRepoStatus::Ready`] bindings accept canvas writes. A
/// mid-clone or mid-refresh binding could have an inconsistent index or
/// detached working tree — refusing the operation is safer than racing
/// libgit2 against our own fetch task.
fn ensure_binding_ready(binding: &GitRepoBinding) -> Result<(), GitRepoError> {
    match &binding.status {
        GitRepoStatus::Ready => Ok(()),
        other => Err(GitRepoError::BindingBusy(format!("{other:?}"))),
    }
}

/// The longest subject line a run's commit carries (AEGIS ADR-141 F4).
pub const COMMIT_SUBJECT_LIMIT: usize = 72;

/// A run's commit message as it is committed (AEGIS ADR-141 F4): the
/// message trimmed of surrounding whitespace, its first line (the subject)
/// cut to [`COMMIT_SUBJECT_LIMIT`] characters at the last word boundary
/// before the limit where one exists (else at the limit), with nothing
/// appended, and everything after the first line kept as written. An empty
/// subject is refused with [`RepositoryActionError::NoMessage`].
pub fn run_commit_message(message: &str) -> Result<String, RepositoryActionError> {
    let message = message.trim();
    let (subject, rest) = match message.split_once('\n') {
        Some((subject, rest)) => (subject, Some(rest)),
        None => (message, None),
    };
    let subject = capped_subject(subject.trim_end());
    if subject.is_empty() {
        return Err(RepositoryActionError::NoMessage);
    }
    Ok(match rest {
        Some(rest) => format!("{subject}\n{rest}"),
        None => subject.to_string(),
    })
}

/// `subject` cut to [`COMMIT_SUBJECT_LIMIT`] characters, at the last
/// whitespace before the limit where one exists.
fn capped_subject(subject: &str) -> &str {
    let Some((cut, next)) = subject.char_indices().nth(COMMIT_SUBJECT_LIMIT) else {
        return subject;
    };
    let head = &subject[..cut];
    if next.is_whitespace() {
        return head.trim_end();
    }
    match head.rfind(char::is_whitespace) {
        Some(space) if !head[..space].trim_end().is_empty() => head[..space].trim_end(),
        _ => head,
    }
}

/// Blocking libgit2 commit against `target_dir`.
///
/// Stages every change in the workdir that `sparse` holds, writes the tree,
/// and commits on `HEAD` against the existing parent. Returns the 40-char hex
/// SHA. Returns [`GitRepoError::NothingToCommit`] when the staged tree is
/// identical to HEAD's.
fn blocking_commit(
    target_dir: &std::path::Path,
    sparse: &SparseCone,
    message: &str,
    author_name: &str,
    author_email: &str,
) -> Result<String, GitRepoError> {
    use git2::IndexAddOption;

    let repo = open_tree(target_dir).map_err(|e| GitRepoError::GitFailed(e.to_string()))?;

    // Stage everything under the workdir. A file outside the sparse paths is
    // passed over (an answer above 0): it is not in the tree, and libgit2
    // would stage it as deleted.
    let mut index = repo
        .index()
        .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;
    let mut pass_over = |path: &std::path::Path, _pathspec: &[u8]| -> i32 {
        i32::from(!sparse.holds(path.as_os_str().as_bytes()))
    };
    index
        .add_all(
            ["*"].iter(),
            IndexAddOption::DEFAULT,
            Some(&mut pass_over as &mut git2::IndexMatchedPath),
        )
        .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;
    index
        .write()
        .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;

    let tree_id = index
        .write_tree()
        .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;
    let tree = repo
        .find_tree(tree_id)
        .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;

    // Resolve parent (HEAD). A "nothing to commit" guard: if HEAD's tree
    // matches the freshly-written tree, refuse.
    let parent_commit = repo
        .head()
        .map_err(|e| GitRepoError::GitFailed(e.to_string()))?
        .peel_to_commit()
        .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;
    let parent_tree_id = parent_commit.tree_id();
    if parent_tree_id == tree_id {
        return Err(GitRepoError::NothingToCommit);
    }

    let sig = git2::Signature::now(author_name, author_email)
        .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;

    let commit_oid = repo
        .commit(Some("HEAD"), &sig, &sig, message, &tree, &[&parent_commit])
        .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;

    Ok(commit_oid.to_string())
}

/// The SSH host keys a new binding holds, from the lines its creator gave.
///
/// An SSH remote on a host other than the well-known ones must be given its
/// key, since every clone checks it; keys given for a remote that is not
/// reached over SSH are refused rather than ignored.
fn binding_host_keys(repo_url: &str, lines: &[String]) -> Result<Vec<SshHostKey>, GitRepoError> {
    let keys = lines
        .iter()
        .map(|line| SshHostKey::parse(line))
        .collect::<Result<Vec<_>, _>>()
        .map_err(GitRepoError::SshHostKeys)?;
    if ssh_remote(repo_url).is_none() {
        if keys.is_empty() {
            return Ok(keys);
        }
        return Err(GitRepoError::SshHostKeys(
            "`ssh_host_keys` is for a repository reached over SSH (git@host:path); this one is not"
                .to_string(),
        ));
    }
    host_keys_for(repo_url, &keys).map_err(GitRepoError::SshHostKeys)?;
    Ok(keys)
}

/// Push the working tree at `target_dir` to `repo_url`, its binding's
/// repository, authenticating with `credential`. `remote_name` can only be
/// `origin`.
///
/// The credential is the one the binding names or, failing that, the user
/// info of its URL, as for a clone. The push runs from a repository of its
/// own ([`OwnRepository`]); afterwards user info is taken off the URL of the
/// tree's `origin` in `.git/config`. An error's text holds no part of the
/// credential. With `head`, that commit goes, and only while the ref ends at
/// it, else [`GitRepoError::ChangedSinceShown`] and nothing is pushed.
pub(crate) fn push_to_remote(
    target_dir: &std::path::Path,
    repo_url: &SensitiveUrl,
    remote_name: &str,
    ref_name: Option<String>,
    head: Option<&str>,
    credential: Option<ResolvedCredential>,
    ssh_host_keys: &[crate::domain::git_host_keys::SshHostKey],
) -> Result<Reached<String>, GitRepoError> {
    let (url, credential) = clone_credential(repo_url.expose(), credential);
    let secrets = remote_secrets(&url, credential.as_ref());
    let pushed = (|| {
        if remote_name != "origin" {
            return Err(GitRepoError::GitFailed(
                PUSH_FROM_A_VOLUME_GOES_TO_ORIGIN.to_string(),
            ));
        }
        let keys = host_keys_for(&url, ssh_host_keys).map_err(GitRepoError::GitFailed)?;
        blocking_push(target_dir, &url, ref_name, head, credential, keys)
    })();
    forget_remote_user_info(target_dir);
    pushed.map_err(|e| match e {
        GitRepoError::GitFailed(m) => {
            GitRepoError::GitFailed(said_of_remote(repo_url, redact_git_output(&m, &secrets)))
        }
        other => other,
    })
}

/// Take user info off the URL of the tree's `origin`, once a push is over.
fn forget_remote_user_info(target_dir: &std::path::Path) {
    let stripped = open_tree(target_dir).and_then(|repo| strip_remote_user_info(&repo, "origin"));
    if let Err(e) = stripped {
        warn!(error = %e.message(), "the tree's remote could not be rewritten");
    }
}

/// Blocking libgit2 push of `target_dir` to `url`.
///
/// Resolves `ref_name` to the shorthand of HEAD when `None`; a reference name
/// that is not valid UTF-8 returns [`GitRepoError::GitFailed`]. Credentials map the
/// [`ResolvedCredential`] surface onto the libgit2 callback — HTTPS-PAT
/// via `Cred::userpass_plaintext`, SSH via the shared
/// [`attach_ssh_credentials`] helper (mode-`0600` tempfile, zeroize-on-
/// drop).
/// Returns the resolved `ref_name` and the address used so the service can
/// emit [`GitRepoEvent::PushCompleted`] with what was pushed, and where.
fn blocking_push(
    target_dir: &std::path::Path,
    url: &str,
    ref_name: Option<String>,
    head: Option<&str>,
    credential: Option<ResolvedCredential>,
    ssh_host_keys: Option<Vec<crate::domain::git_host_keys::SshHostKey>>,
) -> Result<Reached<String>, GitRepoError> {
    let own = OwnRepository::beside(target_dir, url)
        .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;
    let repo = own
        .open()
        .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;

    // Resolve the ref to push: explicit value wins, else the shorthand of
    // whatever HEAD resolves to.
    //
    // `Reference::shorthand()` fails on exactly one condition — the reference
    // name is not valid UTF-8 — in git2 0.20 (`None`) and 0.21 (`Err`) alike.
    // It does NOT fail on a detached HEAD: libgit2's `git_repository_head`
    // returns the direct `HEAD` reference in that case and
    // `git_reference__shorthand` returns the full name when no `refs/` prefix
    // matches, so the shorthand is the string "HEAD". The previous code mapped
    // this failure to `NoHeadBranch`, which reported every such git failure as
    // "no current branch"; a UTF-8 failure is a git failure and is reported as
    // one. See the arc note on `NoHeadBranch` having no producer on this path.
    let resolved_ref = match ref_name {
        Some(r) => r,
        None => {
            let head = repo
                .head()
                .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;
            head.shorthand()
                .map_err(|e| GitRepoError::GitFailed(e.to_string()))?
                .to_string()
        }
    };
    let source = source_of_push(&repo, &resolved_ref, head)?;
    drop(repo);

    match blocking_push_refs(
        &own,
        url,
        &[(source, resolved_ref.clone())],
        credential,
        ssh_host_keys,
    )? {
        Pushed::All(remote_used) => Ok(Reached {
            answer: resolved_ref,
            remote_used,
        }),
        Pushed::RefusedAt(_) => Err(GitRepoError::RemoteAhead {
            branch: resolved_ref,
        }),
    }
}

/// What a push of `branch` sends: with `head`, the commit its person was
/// shown, that commit, so a change of the branch during the push sends nothing
/// more; [`GitRepoError::ChangedSinceShown`] when the branch does not end at
/// it. With none, the branch.
fn source_of_push(
    repo: &git2::Repository,
    branch: &str,
    head: Option<&str>,
) -> Result<String, GitRepoError> {
    let branch = format!("refs/heads/{branch}");
    let Some(head) = head else {
        return Ok(branch);
    };
    let now = repo
        .refname_to_id(&branch)
        .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;
    if now.to_string() != head {
        return Err(GitRepoError::ChangedSinceShown);
    }
    Ok(head.to_string())
}

/// How far a sequence of pushes went.
enum Pushed {
    /// Every push was accepted, at this address.
    All(Option<crate::domain::secrets::RedactedUrl>),
    /// The push at this index was refused as not a fast-forward; none after
    /// it was attempted.
    RefusedAt(usize),
}

/// Blocking libgit2 pushes from `own` to its `url`, in order, each of
/// `<source>`, a ref or a commit, to `refs/heads/<destination>`, never with force,
/// one connection's credentials for all. A push the remote refuses as not a
/// fast-forward stops the sequence and answers its index (AEGIS ADR-136
/// G8a, ADR-141 F8); any other refusal is a git failure.
fn blocking_push_refs(
    own: &OwnRepository,
    url: &str,
    refs: &[(String, String)],
    credential: Option<ResolvedCredential>,
    ssh_host_keys: Option<Vec<crate::domain::git_host_keys::SshHostKey>>,
) -> Result<Pushed, GitRepoError> {
    use git2::{PushOptions, RemoteCallbacks};

    let repo = own
        .open()
        .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;
    let mut remote = own
        .remote(&repo)
        .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;

    let mut callbacks = RemoteCallbacks::new();
    if let Some(keys) = ssh_host_keys {
        check_ssh_host_key(&mut callbacks, keys);
    }
    // SSH guard must outlive the `remote.push()` calls — libgit2 reads
    // the key tempfile from inside `push`. Dropping the guard before
    // then zeros the file and would break auth. Bind it into this
    // outer scope so it lives until the function returns.
    let _ssh_guard = if let Some(cred) = credential {
        match cred {
            ResolvedCredential::HttpsPat { username, token } => {
                let server = server_of(url);
                callbacks.credentials(
                    move |asked: &str, _user_from_url: Option<&str>, _allowed| {
                        only_for(&server, asked)?;
                        git2::Cred::userpass_plaintext(&username, token.expose())
                    },
                );
                None
            }
            ResolvedCredential::SshKey {
                private_key_pem,
                passphrase,
            } => {
                let passphrase_ref = passphrase.as_ref().map(|p| p.expose());
                let guard = attach_ssh_credentials(
                    &mut callbacks,
                    private_key_pem.expose(),
                    passphrase_ref,
                )
                .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;
                Some(guard)
            }
        }
    } else {
        None
    };

    // The remote's answer for the ref: a refusal arrives here, not as an
    // error of `push` (AEGIS ADR-136 G8a).
    let refused: std::rc::Rc<std::cell::RefCell<Option<String>>> = Default::default();
    let refused_in_callback = refused.clone();
    callbacks.push_update_reference(move |_refname, status| {
        if let Some(status) = status {
            *refused_in_callback.borrow_mut() = Some(status.to_string());
        }
        Ok(())
    });

    let mut push_opts = PushOptions::new();
    push_opts.remote_callbacks(callbacks);

    for (index, (source, destination)) in refs.iter().enumerate() {
        refused.borrow_mut().take();
        let refspec = format!("{source}:refs/heads/{destination}");
        if let Err(e) = remote.push(&[refspec.as_str()], Some(&mut push_opts)) {
            if e.code() == git2::ErrorCode::NotFastForward {
                return Ok(Pushed::RefusedAt(index));
            }
            return Err(GitRepoError::GitFailed(e.to_string()));
        }
        let status = refused.borrow_mut().take();
        if let Some(status) = status {
            if status.contains("non-fast-forward") || status.contains("fetch first") {
                return Ok(Pushed::RefusedAt(index));
            }
            return Err(GitRepoError::GitFailed(format!(
                "the remote refused the push of {source} to {destination}: {status}"
            )));
        }
    }
    Ok(Pushed::All(address_used(&remote)))
}

/// Land the work branch `branch` of the working tree at `target_dir` on the
/// binding's branch `git_ref` (AEGIS ADR-141 F8): push the work branch to
/// `origin`, then its HEAD to `refs/heads/<git_ref>`, neither with force,
/// with the credential a push takes ([`push_to_remote`]). Answers the commit
/// landed. A refusal of the first push answers G8's sentence and lands
/// nothing; of the second, [`GitRepoError::RefAhead`] with the ref unchanged.
/// With `head`, that commit lands, and only while the branch ends at it, else
/// [`GitRepoError::ChangedSinceShown`] and nothing is pushed.
pub(crate) fn land_to_remote(
    target_dir: &std::path::Path,
    repo_url: &SensitiveUrl,
    branch: &str,
    git_ref: &str,
    head: Option<&str>,
    credential: Option<ResolvedCredential>,
    ssh_host_keys: &[crate::domain::git_host_keys::SshHostKey],
) -> Result<Reached<String>, GitRepoError> {
    let (url, credential) = clone_credential(repo_url.expose(), credential);
    let secrets = remote_secrets(&url, credential.as_ref());
    let landed = (|| {
        let own = OwnRepository::beside(target_dir, &url)
            .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;
        let repo = own
            .open()
            .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;
        let source = source_of_push(&repo, branch, head)?;
        let commit_sha = repo
            .revparse_single(&source)
            .map_err(|e| GitRepoError::GitFailed(e.to_string()))?
            .id()
            .to_string();
        let keys = host_keys_for(&url, ssh_host_keys).map_err(GitRepoError::GitFailed)?;
        match blocking_push_refs(
            &own,
            &url,
            &[
                (source.clone(), branch.to_string()),
                (source, git_ref.to_string()),
            ],
            credential,
            keys,
        )? {
            Pushed::All(remote_used) => Ok(Reached {
                answer: commit_sha,
                remote_used,
            }),
            Pushed::RefusedAt(0) => Err(GitRepoError::RemoteAhead {
                branch: branch.to_string(),
            }),
            Pushed::RefusedAt(_) => Err(GitRepoError::RefAhead {
                git_ref: git_ref.to_string(),
            }),
        }
    })();
    forget_remote_user_info(target_dir);
    landed.map_err(|e| match e {
        GitRepoError::GitFailed(m) => {
            GitRepoError::GitFailed(said_of_remote(repo_url, redact_git_output(&m, &secrets)))
        }
        other => other,
    })
}

/// Whether the tree at `target_dir` is clean (no change, staged or not, and
/// no untracked file that is not ignored), and its HEAD (AEGIS ADR-136 G7c).
/// A file outside the sparse paths that is not there is no change.
fn blocking_head_and_status(
    target_dir: &std::path::Path,
    sparse: &SparseCone,
) -> Result<(bool, String), GitRepoError> {
    let repo = open_tree(target_dir).map_err(|e| GitRepoError::GitFailed(e.to_string()))?;
    let mut options = git2::StatusOptions::new();
    options.include_untracked(true).include_ignored(false);
    let clean = repo
        .statuses(Some(&mut options))
        .map_err(|e| GitRepoError::GitFailed(e.to_string()))?
        .iter()
        .all(|entry| {
            entry.status() == git2::Status::WT_DELETED && !sparse.holds(entry.path_bytes())
        });
    let head = repo
        .head()
        .map_err(|e| GitRepoError::GitFailed(e.to_string()))?
        .peel_to_commit()
        .map_err(|e| GitRepoError::GitFailed(e.to_string()))?
        .id()
        .to_string();
    Ok((clean, head))
}

/// The commits a walk met, newest first, and the parents it did not find in
/// the tree, each with the commit that names it.
#[derive(Default)]
struct Walked {
    met: Vec<git2::Oid>,
    missing: Vec<(git2::Oid, git2::Oid)>,
    /// Whether it came to a commit without a parent.
    to_the_first: bool,
}

/// Walk from `tips` to the commits they name as parents, not past `ends`.
/// Each parent is read from the commit itself: libgit2's own walk believes
/// the tree's commit graph.
fn walk_commits(
    repo: &git2::Repository,
    tips: &[git2::Oid],
    ends: &[git2::Oid],
) -> Result<Walked, git2::Error> {
    let mut walked = Walked::default();
    let mut seen: std::collections::HashSet<_> = ends.iter().copied().collect();
    let mut next = std::collections::BinaryHeap::new();
    for tip in tips {
        if seen.insert(*tip) {
            next.push((repo.find_commit(*tip)?.time().seconds(), *tip));
        }
    }
    while let Some((_, id)) = next.pop() {
        walked.met.push(id);
        let commit = repo.find_commit(id)?;
        walked.to_the_first |= commit.parent_count() == 0;
        for parent in commit.parent_ids() {
            if !seen.insert(parent) {
                continue;
            }
            match repo.find_commit(parent) {
                Ok(found) => next.push((found.time().seconds(), parent)),
                Err(e) if e.code() == git2::ErrorCode::NotFound => {
                    walked.missing.push((id, parent));
                }
                Err(e) => return Err(e),
            }
        }
    }
    Ok(walked)
}

/// The commits `head` reaches and none of `known` does, newest first. A
/// commit among them whose parent the tree does not hold is an error: what
/// lies below it cannot be told.
fn commits_beyond(
    repo: &git2::Repository,
    head: git2::Oid,
    known: &[git2::Oid],
) -> Result<Vec<git2::Oid>, git2::Error> {
    let mut walked = walk_commits(repo, &[head], known)?;
    // A walk whose every path ended at a known commit met nothing older.
    if walked.to_the_first || !walked.missing.is_empty() {
        let behind = walk_commits(repo, known, &[])?;
        let mut old: std::collections::HashSet<_> = behind.met.into_iter().collect();
        old.extend(behind.missing.into_iter().map(|(_, parent)| parent));
        walked.met.retain(|id| !old.contains(id));
        let cut = walked
            .missing
            .iter()
            .find(|(child, parent)| !old.contains(child) && !old.contains(parent));
        if let Some((child, _)) = cut {
            return Err(git2::Error::from_str(&format!(
                "the tree does not hold a parent of commit {child}"
            )));
        }
    }
    Ok(walked.met)
}

/// What a push of `ref_name` (or the branch HEAD is on) from the tree at
/// `target_dir` would send: the commits after `since`, or with none given
/// those on no branch the tree knows of `origin`. Read from a repository of
/// its own ([`OwnRepository`]) with `url` as its `origin`, as a push is made,
/// so nothing the tree sets hides a commit; no remote is reached. The parents
/// are what the commits themselves say ([`commits_beyond`]).
pub(crate) fn blocking_commits_to_push(
    target_dir: &std::path::Path,
    url: &str,
    ref_name: Option<&str>,
    since: Option<&str>,
) -> Result<CommitsToPush, GitRepoError> {
    let git = |e: git2::Error| GitRepoError::GitFailed(e.to_string());
    let own = OwnRepository::beside(target_dir, url)
        .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;
    let repo = own.open_unshallowed().map_err(git)?;
    let branch = match ref_name {
        Some(name) => name.to_string(),
        None => {
            let head = repo.head().map_err(git)?;
            head.shorthand().map_err(git)?.to_string()
        }
    };
    let head = repo
        .find_reference(&format!("refs/heads/{branch}"))
        .and_then(|reference| reference.peel_to_commit())
        .map_err(git)?
        .id();
    let mut known = Vec::new();
    match since {
        Some(sha) => known.push(git2::Oid::from_str(sha).map_err(git)?),
        None => {
            let origins = repo.references_glob("refs/remotes/origin/*");
            for reference in origins.map_err(git)? {
                let commit = reference.and_then(|r| r.peel_to_commit()).map_err(git)?;
                known.push(commit.id());
            }
        }
    }
    let commits = commits_beyond(&repo, head, &known).map_err(git)?;
    let mut newest = Vec::new();
    for id in commits.iter().take(COMMITS_SHOWN) {
        let commit = repo.find_commit(*id).map_err(git)?;
        let message = String::from_utf8_lossy(commit.message_bytes()).into_owned();
        let subject = message.trim_start().lines().next().unwrap_or_default();
        let author = commit.author();
        let author = String::from_utf8_lossy(author.name_bytes());
        newest.push(commit_line(&id.to_string(), &author, subject));
    }
    Ok(CommitsToPush {
        branch,
        head: head.to_string(),
        count: commits.len(),
        newest,
    })
}

/// Blocking libgit2 diff against `target_dir`.
///
/// - `staged == true`  → HEAD tree vs index (what would be committed).
/// - `staged == false` → index vs workdir (what has been edited). A file
///   outside the sparse paths that is not there is no edit.
///
/// Emits a unified patch text.
fn blocking_diff(
    target_dir: &std::path::Path,
    sparse: &SparseCone,
    staged: bool,
) -> Result<String, GitRepoError> {
    use git2::DiffFormat;

    let repo = open_tree(target_dir).map_err(|e| GitRepoError::GitFailed(e.to_string()))?;

    let diff = if staged {
        let head_tree = repo
            .head()
            .map_err(|e| GitRepoError::GitFailed(e.to_string()))?
            .peel_to_tree()
            .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;
        repo.diff_tree_to_index(Some(&head_tree), None, None)
            .map_err(|e| GitRepoError::GitFailed(e.to_string()))?
    } else {
        repo.diff_index_to_workdir(None, None)
            .map_err(|e| GitRepoError::GitFailed(e.to_string()))?
    };

    let mut output = String::new();
    diff.print(DiffFormat::Patch, |delta, _hunk, line| {
        let not_checked_out = !staged
            && delta.status() == git2::Delta::Deleted
            && delta
                .old_file()
                .path_bytes()
                .is_some_and(|path| !sparse.holds(path));
        if not_checked_out {
            return true;
        }
        let origin = line.origin();
        // Hunk-header / file-header lines arrive with origins outside the
        // '+' / '-' / ' ' set; libgit2's own print routine already
        // includes the correct leading char in `line.content()` for
        // those, so we emit the origin for context/add/remove lines
        // only, and otherwise fall back to no prefix.
        match origin {
            '+' | '-' | ' ' => output.push(origin),
            _ => {}
        }
        output.push_str(std::str::from_utf8(line.content()).unwrap_or(""));
        true
    })
    .map_err(|e| GitRepoError::GitFailed(e.to_string()))?;

    Ok(output)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// `storage-faults`, 2026-12-12: a reconcile pass took a binding for
    /// interrupted while its git step still ran. A binding is taken only
    /// once no git step of it can still run: its lease, renewed every
    /// `LEASE_EVERY` while its process lives, has lapsed for longer than a
    /// git step's container outlives that process (`GIT_STEP_KILL_AFTER`),
    /// and a process renews a lease past every step's own timeout.
    #[test]
    fn a_binding_is_taken_for_interrupted_only_once_no_git_step_of_it_can_run() {
        assert!(INTERRUPTED_AFTER > GIT_STEP_KILL_AFTER.saturating_add(LEASE_EVERY));
        assert!(GIT_STEP_KILL_AFTER > GIT_STEP_TIMEOUT);
        assert!(LEASE_LIMIT > GIT_STEP_KILL_AFTER);
    }

    /// An existing GitHub or GitLab binding (a GitLab one was stored as
    /// `custom:gitlab` and reads as `gitlab`) clones with the username it
    /// had before the provider arms were removed: `x-access-token`, unless
    /// its secret stores a `username` (AEGIS ADR-125, Update of 2026-10-04,
    /// clause 1; the coordinator's correction C1).
    #[test]
    fn a_git_binding_keeps_its_default_username_whatever_its_provider() {
        use crate::domain::credential::{
            CredentialMetadata, CredentialProvider, CredentialScope, CredentialStatus,
            CredentialType,
        };
        use crate::domain::secrets::SecretPath;
        for provider in ["github", "gitlab", "bitbucket", "stripe"] {
            let binding = UserCredentialBinding {
                id: crate::domain::credential::CredentialBindingId::new(),
                owner_user_id: "user-1".to_string(),
                tenant_id: TenantId::consumer(),
                credential_type: CredentialType::Secret,
                provider: CredentialProvider::new(provider),
                secret_path: SecretPath::new("aegis-system", "kv", "users/x/credentials/y"),
                scope: CredentialScope::Personal,
                status: CredentialStatus::Active,
                metadata: CredentialMetadata {
                    label: "pat".to_string(),
                    tags: None,
                    service_url: None,
                    external_account_id: None,
                    oauth_scopes: None,
                    mailbox: None,
                    reach: None,
                    calendar: None,
                    credential_template: None,
                    secret_replaced_at: None,
                    app: None,
                },
                grants: Vec::new(),
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            };
            assert_eq!(
                default_username_for(&binding),
                "x-access-token",
                "{provider}"
            );
        }
    }

    /// A connection that holds an App's key serves no repository, so none is
    /// told that it is kept in another workspace.
    #[test]
    fn an_apps_connection_is_no_credential_kept_elsewhere() {
        use crate::domain::credential::{
            CredentialMetadata, CredentialProvider, CredentialScope, CredentialStatus,
            CredentialType,
        };
        use crate::domain::secrets::SecretPath;
        let here = TenantId::for_consumer_user("user-1").unwrap();
        for (credential_type, told) in
            [(CredentialType::Secret, true), (CredentialType::App, false)]
        {
            let binding = UserCredentialBinding {
                id: crate::domain::credential::CredentialBindingId::new(),
                owner_user_id: "user-1".to_string(),
                tenant_id: TenantId::consumer(),
                credential_type,
                provider: CredentialProvider::new("github"),
                secret_path: SecretPath::new("aegis-system", "kv", "users/x/credentials/y"),
                scope: CredentialScope::Personal,
                status: CredentialStatus::Active,
                metadata: CredentialMetadata {
                    label: "pat".to_string(),
                    tags: None,
                    service_url: None,
                    external_account_id: None,
                    oauth_scopes: None,
                    mailbox: None,
                    reach: None,
                    calendar: None,
                    credential_template: None,
                    secret_replaced_at: None,
                    app: None,
                },
                grants: Vec::new(),
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            };
            assert_eq!(
                own_active_elsewhere(&binding, &here, "user-1"),
                told,
                "{:?}",
                binding.credential_type
            );
        }
    }

    #[test]
    fn create_git_repo_command_debug_does_not_print_the_url_credential() {
        let cmd = CreateGitRepoCommand::new(
            TenantId::consumer(),
            "user-1",
            ZaruTier::Pro,
            "https://user:Mk7-create-command-pat-marker@github.com/o/r.git",
            "label",
        );
        let printed = format!("{cmd:?}");
        assert!(
            !printed.contains("Mk7-create-command-pat-marker"),
            "CreateGitRepoCommand's Debug printed the repository URL's credential: {printed}"
        );
        assert!(
            printed.contains("github.com"),
            "Debug lost the repository host: {printed}"
        );
    }

    /// Only a push refreshes a binding (ADR-081 SD3: a webhook "that
    /// refreshes on push"); any other signed event changes nothing
    /// (aegis-architecture ITEM-98).
    #[test]
    fn only_a_push_event_refreshes() {
        assert!(is_push_event(WebhookProvider::GitHub, Some("push")));
        assert!(!is_push_event(WebhookProvider::GitHub, Some("issues")));
        assert!(!is_push_event(WebhookProvider::GitHub, None));
        assert!(is_push_event(WebhookProvider::GitLab, Some("Push Hook")));
        assert!(!is_push_event(
            WebhookProvider::GitLab,
            Some("Merge Request Hook")
        ));
        assert!(is_push_event(
            WebhookProvider::Bitbucket,
            Some("repo:refs_changed")
        ));
        assert!(is_push_event(WebhookProvider::Bitbucket, Some("repo:push")));
        assert!(!is_push_event(
            WebhookProvider::Bitbucket,
            Some("pr:opened")
        ));
    }

    fn gh_signature(secret: &[u8], body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
        mac.update(body);
        let out = mac.finalize().into_bytes();
        format!("sha256={}", hex::encode(out))
    }

    fn bb_signature(secret: &[u8], body: &[u8]) -> String {
        let mut mac = Hmac::<Sha1>::new_from_slice(secret).unwrap();
        mac.update(body);
        let out = mac.finalize().into_bytes();
        format!("sha1={}", hex::encode(out))
    }

    #[test]
    fn github_hmac_verifies() {
        let body = b"{\"ref\":\"refs/heads/main\"}";
        let secret = b"s3cr3t";
        let auth = WebhookAuth {
            provider: WebhookProvider::GitHub,
            signature: gh_signature(secret, body),
        };
        assert!(verify_webhook(&auth, body, secret));
    }

    #[test]
    fn github_hmac_rejects_wrong_secret() {
        let body = b"payload";
        let auth = WebhookAuth {
            provider: WebhookProvider::GitHub,
            signature: gh_signature(b"right", body),
        };
        assert!(!verify_webhook(&auth, body, b"wrong"));
    }

    #[test]
    fn github_hmac_rejects_wrong_body() {
        let secret = b"s";
        let auth = WebhookAuth {
            provider: WebhookProvider::GitHub,
            signature: gh_signature(secret, b"a"),
        };
        assert!(!verify_webhook(&auth, b"b", secret));
    }

    #[test]
    fn github_hmac_rejects_missing_prefix() {
        let auth = WebhookAuth {
            provider: WebhookProvider::GitHub,
            signature: "deadbeef".to_string(),
        };
        assert!(!verify_webhook(&auth, b"", b"s"));
    }

    #[test]
    fn gitlab_token_verifies_constant_time() {
        let auth = WebhookAuth {
            provider: WebhookProvider::GitLab,
            signature: "shared-secret".to_string(),
        };
        assert!(verify_webhook(&auth, b"", b"shared-secret"));
        assert!(!verify_webhook(&auth, b"", b"shared-secre-"));
    }

    #[test]
    fn bitbucket_hmac_verifies() {
        let body = b"bb";
        let secret = b"s";
        let auth = WebhookAuth {
            provider: WebhookProvider::Bitbucket,
            signature: bb_signature(secret, body),
        };
        assert!(verify_webhook(&auth, body, secret));
    }

    /// Audit 002 §4.37.5 regression. Bitbucket's webhook signature still uses
    /// HMAC-SHA1 (Bitbucket Cloud has not shipped a SHA-256 alternative as of
    /// this audit). We continue to honour the signature so legitimate
    /// Bitbucket integrations keep working, but every accepted SHA-1
    /// verification logs a deprecation warning so operators can track the
    /// residual risk and prepare to disable this provider once a stronger
    /// header lands. This test pins the dual contract: a valid SHA-1
    /// signature must still verify (so we don't silently break the
    /// integration) AND a tampered payload must still be rejected (so the
    /// deprecation warning never ships at the cost of skipping verification).
    #[test]
    fn bitbucket_sha1_remains_accepted_with_deprecation_path() {
        let body = b"bb-payload";
        let secret = b"bb-secret";
        let auth = WebhookAuth {
            provider: WebhookProvider::Bitbucket,
            signature: bb_signature(secret, body),
        };
        // Acceptance arm — exercises the `warn!`-emitting branch.
        assert!(
            verify_webhook(&auth, body, secret),
            "Bitbucket SHA-1 signatures must still verify; the deprecation \
             warning is informational only and must not change semantics"
        );
        // Tamper arm — the deprecation logging must NOT bypass HMAC checks.
        let tampered = b"bb-payload-tampered";
        assert!(
            !verify_webhook(&auth, tampered, secret),
            "Bitbucket SHA-1 verification must reject tampered payloads"
        );
    }

    // -----------------------------------------------------------------
    // Regression: SSH credentials on push must NOT return
    // `NotYetImplemented`.
    //
    // Wave A3 shipped SSH for clone; push was still returning
    // `NotYetImplemented("SSH credential support for push is deferred
    // to ADR-081 Wave A3")` for every `ResolvedCredential::SshKey`,
    // which broke every Canvas git-write session bound to an SSH-
    // authenticated remote. This test drives `blocking_push` against
    // a real on-disk repo with an SSH remote and asserts the SSH code
    // path actually executes — the push will fail (the remote is
    // unreachable / the key is a dummy), but the failure MUST be a
    // real git error, not the old stub.
    // -----------------------------------------------------------------

    #[test]
    fn push_with_ssh_credential_no_longer_returns_not_yet_implemented() {
        use crate::domain::secrets::SensitiveString;

        let tmp = tempfile::tempdir().expect("tempdir");
        let workdir = tmp.path();

        // Init a repo with a commit on `main` so libgit2 has a ref to
        // push. This mirrors the A2 `ready_binding` fixture pattern —
        // a real working tree that the service's push path can open.
        // Initialise straight onto `main`, so the push refspec is the same
        // whatever the host git's `init.defaultBranch` is.
        let repo = git2::Repository::init_opts(
            workdir,
            git2::RepositoryInitOptions::new().initial_head("main"),
        )
        .expect("git init");
        {
            let sig = git2::Signature::now("Tester", "test@aegis.test").unwrap();
            let mut index = repo.index().unwrap();
            std::fs::write(workdir.join("README.md"), b"hi\n").unwrap();
            index.add_path(std::path::Path::new("README.md")).unwrap();
            index.write().unwrap();
            let tree_id = index.write_tree().unwrap();
            let tree = repo.find_tree(tree_id).unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "initial", &tree, &[])
                .unwrap();
        }

        // SSH remote pointing at a deliberately-unreachable address.
        // libgit2 must reach the credentials callback (proving the
        // SSH code path executes) and then fail on transport.
        let url = "ssh://git@127.0.0.1:1/does-not-exist/repo.git";

        // A syntactically-valid-ish OpenSSH key header. libgit2 will
        // reject it, but only after traversing the SSH credentials
        // code path — which is exactly what this test pins.
        let fake_key = SensitiveString::new(
            "-----BEGIN OPENSSH PRIVATE KEY-----\n\
             AAAA-not-a-real-key-just-test-bytes\n\
             -----END OPENSSH PRIVATE KEY-----\n",
        );
        let credential = ResolvedCredential::SshKey {
            private_key_pem: fake_key,
            passphrase: None,
        };

        let res = blocking_push(
            workdir,
            url,
            Some("main".to_string()),
            None,
            Some(credential),
            None,
        );

        // The fix: any failure mode is acceptable EXCEPT the old
        // `NotYetImplemented` stub. A `GitFailed` means the SSH
        // credentials code path ran and libgit2 itself rejected the
        // operation (transport, auth, or key parsing).
        match res {
            Err(GitRepoError::NotYetImplemented(msg)) => {
                panic!(
                    "push with SSH credential still returns NotYetImplemented: {msg:?} \
                     — the SSH push path must be wired"
                );
            }
            Err(GitRepoError::GitFailed(_)) => {
                // Expected: libgit2 executed the SSH credentials
                // callback and failed on transport / auth / key parse.
            }
            Err(other) => {
                // Other error types (NoHeadBranch, etc.) are also
                // acceptable — they prove the old stub is gone. Only
                // NotYetImplemented is disallowed.
                let _ = other;
            }
            Ok(_) => {
                // Pushing to 127.0.0.1:1 cannot succeed; if it did,
                // something is wrong with the test fixture. Don't
                // fail the regression assertion on this — the point
                // is that `NotYetImplemented` no longer fires.
            }
        }
    }

    /// What git took for the host of an address that can be read as naming two
    /// is in no error of a push, a landing or a work-branch checkout in this
    /// process.
    #[test]
    fn a_failed_in_process_act_names_no_host_of_an_address_that_names_two() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let workdir = tmp.path();
        let repo = git2::Repository::init_opts(
            workdir,
            git2::RepositoryInitOptions::new().initial_head("main"),
        )
        .expect("git init");
        let sig = git2::Signature::now("Tester", "test@aegis.test").unwrap();
        let empty = repo.treebuilder(None).unwrap().write().unwrap();
        let empty = repo.find_tree(empty).unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "initial", &empty, &[])
            .unwrap();

        // Nothing listens on port 1.
        let url = SensitiveUrl::new("http://localhost:1/x@host.example/o/r.git");
        let main = GitRef::Branch("main".to_string());
        let whole = SparseCone::of(None);
        let tree = RunTreePreparation::default();
        let pushed = push_to_remote(
            workdir,
            &url,
            "origin",
            Some("main".into()),
            None,
            None,
            &[],
        );
        let landed = land_to_remote(workdir, &url, "main", "other", None, None, &[]);
        let branched = work_branch_in_dir(workdir, &url, &main, "work", &whole, &tree, None, &[]);
        for (act, error) in [
            ("push", pushed.err()),
            ("landing", landed.err()),
            ("branch", branched.err()),
        ] {
            let error = error.expect(act).to_string();
            assert!(!error.contains("localhost"), "{act}: {error}");
            assert!(error.contains("not shown"), "{act}: {error}");
        }

        // Nor is an address's query in one.
        let url = format!("file://{}/none.git?any=mark-1", workdir.display());
        let url = SensitiveUrl::new(url);
        let pushed = push_to_remote(
            workdir,
            &url,
            "origin",
            Some("main".into()),
            None,
            None,
            &[],
        );
        let landed = land_to_remote(workdir, &url, "main", "other", None, None, &[]);
        let branched = work_branch_in_dir(workdir, &url, &main, "work", &whole, &tree, None, &[]);
        for (act, error) in [
            ("push", pushed.err()),
            ("landing", landed.err()),
            ("branch", branched.err()),
        ] {
            let error = error.expect(act).to_string();
            assert!(!error.contains("mark-1"), "{act}: {error}");
        }
    }

    /// Every file under `root` with its bytes.
    fn files_under(root: &std::path::Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        let mut files = std::collections::BTreeMap::new();
        let mut folders = vec![root.to_path_buf()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    let bytes = std::fs::read(&path).unwrap();
                    files.insert(path, bytes);
                }
            }
        }
        files
    }

    /// A work-branch checkout, a commit, a status and a diff in this process
    /// keep to the tree's own folder: a tree of which a part is in another
    /// folder is refused, and that folder stays as it was.
    #[test]
    fn an_in_process_act_refuses_a_tree_with_a_part_in_another_folder() {
        use std::os::unix::fs::symlink;

        const NOT_ITS_OWN: &str = "holds no repository of its own";
        for (part, refusal) in [
            ("files", "name another folder"),
            ("common", NOT_ITS_OWN),
            ("config", NOT_ITS_OWN),
            ("index", NOT_ITS_OWN),
            ("logs", NOT_ITS_OWN),
            ("refs/heads", NOT_ITS_OWN),
        ] {
            let dirs = tempfile::tempdir().unwrap();
            let root = dirs.path().canonicalize().unwrap();
            let (origin, workdir, other) =
                (root.join("origin"), root.join("tree"), root.join("other"));
            let made = git2::Repository::init_opts(
                &origin,
                git2::RepositoryInitOptions::new().initial_head("main"),
            )
            .unwrap();
            std::fs::write(origin.join("README.md"), "one\n").unwrap();
            let mut index = made.index().unwrap();
            index.add_path(std::path::Path::new("README.md")).unwrap();
            let files = made.find_tree(index.write_tree().unwrap()).unwrap();
            let sig = git2::Signature::now("Tester", "test@aegis.test").unwrap();
            made.commit(Some("HEAD"), &sig, &sig, "initial", &files, &[])
                .unwrap();
            let address = format!("file://{}", origin.display());
            let tree = git2::build::RepoBuilder::new()
                .clone(&address, &workdir)
                .unwrap();

            std::fs::create_dir(&other).unwrap();
            std::fs::write(other.join("README.md"), "not the tree's\n").unwrap();
            let git = workdir.join(".git");
            match part {
                "files" => tree
                    .config()
                    .unwrap()
                    .set_str("core.worktree", other.to_str().unwrap())
                    .unwrap(),
                "common" => {
                    let shared = origin.join(".git");
                    std::fs::write(git.join("commondir"), shared.to_str().unwrap()).unwrap();
                }
                moved => {
                    let to = other.join("moved");
                    std::fs::rename(git.join(moved), &to).unwrap();
                    symlink(&to, git.join(moved)).unwrap();
                }
            }
            drop(tree);
            std::fs::write(workdir.join("README.md"), "two\n").unwrap();
            let before = (files_under(&other), files_under(&origin));

            let whole = SparseCone::of(None);
            let branched = work_branch_in_dir(
                &workdir,
                &SensitiveUrl::new(address),
                &GitRef::Branch("main".to_string()),
                "work",
                &whole,
                &RunTreePreparation::default(),
                None,
                &[],
            );
            let committed = blocking_commit(&workdir, &whole, "two", "Tester", "test@aegis.test");
            let status = blocking_head_and_status(&workdir, &whole);
            let diff = blocking_diff(&workdir, &whole, false);
            let after = (files_under(&other), files_under(&origin));
            assert!(after == before, "{part}: another folder was written to");
            for (act, answer) in [
                ("work branch", branched.map(|_| ())),
                ("commit", committed.map(|_| ())),
                ("status", status.map(|_| ())),
                ("diff", diff.map(|_| ())),
            ] {
                let error = answer.expect_err(act).to_string();
                assert!(error.contains(refusal), "{part}, {act}: {error}");
            }
        }
    }

    /// A commit through `commit_for_run`'s message rule, on a fresh repository
    /// with one change; answers HEAD's message as stored.
    fn committed_message(message: &str) -> String {
        let tmp = tempfile::tempdir().expect("tempdir");
        let workdir = tmp.path();
        // Initialise straight onto `main`, so the push refspec is the same
        // whatever the host git's `init.defaultBranch` is.
        let repo = git2::Repository::init_opts(
            workdir,
            git2::RepositoryInitOptions::new().initial_head("main"),
        )
        .expect("git init");
        {
            let sig = git2::Signature::now("Tester", "test@aegis.test").unwrap();
            let mut index = repo.index().unwrap();
            std::fs::write(workdir.join("README.md"), b"hi\n").unwrap();
            index.add_path(std::path::Path::new("README.md")).unwrap();
            index.write().unwrap();
            let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "initial", &tree, &[])
                .unwrap();
        }
        std::fs::write(workdir.join("CHANGE.md"), b"a change\n").unwrap();
        let message = run_commit_message(message).expect("a message with a subject commits");
        let whole = SparseCone::of(None);
        let sha = blocking_commit(workdir, &whole, &message, "Tester", "test@aegis.test")
            .expect("commit");
        let oid = git2::Oid::from_str(&sha).unwrap();
        let stored = repo
            .find_commit(oid)
            .unwrap()
            .message()
            .unwrap()
            .to_string();
        stored
    }

    #[test]
    fn a_long_single_line_message_commits_with_its_subject_cut_at_a_word_boundary() {
        let message = "the-forge: name the validation judge code-quality-judge in each of the sample agents of the Forge up";
        assert_eq!(message.chars().count(), 100);
        let stored = committed_message(message);
        assert!(
            stored.chars().count() <= COMMIT_SUBJECT_LIMIT,
            "the subject is {} characters: {stored:?}",
            stored.chars().count()
        );
        assert!(
            !stored.contains('\n'),
            "a single line stays one line: {stored:?}"
        );
        assert!(
            message.starts_with(&stored),
            "the subject is the message's start: {stored:?}"
        );
        assert!(
            message[stored.len()..].starts_with(' '),
            "the cut is at a word boundary: {stored:?}"
        );
        assert_eq!(
            stored,
            "the-forge: name the validation judge code-quality-judge in each of the"
        );
    }

    #[test]
    fn a_message_with_a_body_keeps_its_body_unchanged() {
        let body = "Body line one.\n\n  An indented line, kept as written.\n- a list item";
        let message = format!(
            "  \n the-forge: name the validation judge code-quality-judge in each of the sample agents of the Forge up  \n\n{body}\n\n"
        );
        let stored = committed_message(&message);
        let (subject, kept) = stored.split_once("\n\n").expect("a subject and a body");
        assert_eq!(
            subject,
            "the-forge: name the validation judge code-quality-judge in each of the"
        );
        assert_eq!(kept, body);
    }

    #[test]
    fn an_empty_subject_is_refused_in_its_sentence() {
        for message in ["", "   ", " \n\t\n "] {
            match run_commit_message(message) {
                Err(e) => assert_eq!(e.to_string(), "a commit message needs a subject line"),
                Ok(m) => panic!("the message {message:?} committed as {m:?}"),
            }
        }
    }

    #[test]
    fn a_short_message_is_committed_as_written_but_trimmed() {
        assert_eq!(
            run_commit_message("  the-forge: fix the typo\n").unwrap(),
            "the-forge: fix the typo"
        );
        let word = "x".repeat(80);
        assert_eq!(
            run_commit_message(&word).unwrap(),
            "x".repeat(COMMIT_SUBJECT_LIMIT),
            "a subject with no word boundary is cut at the limit"
        );
    }

    /// Run `git` in `dir` with no configuration of the machine's.
    fn probe_git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Probe")
            .env("GIT_AUTHOR_EMAIL", "probe@example.invalid")
            .env("GIT_COMMITTER_NAME", "Probe")
            .env("GIT_COMMITTER_EMAIL", "probe@example.invalid")
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// The probe repository of the arc `forge-tree-reset`: tracked
    /// `.gitignore` (`__pycache__/`, `*.log`), `test/a_test.py`,
    /// `test/keep.pyc`, `src/b.py` and `lib/__pycache__/keep.pyc`; left
    /// untracked or ignored beside them as earlier runs leave files.
    fn probe_repository(root: &std::path::Path) {
        probe_git(root, &["init", "--quiet", "."]);
        let write = |path: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x\n").unwrap();
        };
        std::fs::write(root.join(".gitignore"), "__pycache__/\n*.log\n").unwrap();
        for path in [
            "test/a_test.py",
            "test/keep.pyc",
            "src/b.py",
            "lib/__pycache__/keep.pyc",
        ] {
            write(path);
        }
        probe_git(root, &["add", "-f", "."]);
        probe_git(root, &["commit", "--quiet", "-m", "probe"]);
        for path in [
            "test/__pycache__/x.pyc",
            "__pycache__/top.pyc",
            "test/old.py",
            "newdir/sub/n.pyc",
            "a.log",
            "src/__pycache__/y.pyc",
            "lib/__pycache__/junk.pyc",
            "deep/a/__pycache__/z.pyc",
            "deep/a/keep.txt",
        ] {
            write(path);
        }
    }

    /// AEGIS ADR-141's Update of 2026-10-14, R1: on a host directory a purge
    /// pattern removes what `git clean -ffdx -- ':(glob)<pattern>'` removes
    /// on the same tree, named as git names it, so the two kinds of volume
    /// answer alike. Among them: `**/__pycache__` removes nothing, since a
    /// wildcard reaches an untracked directory only when written `dir/` or
    /// `dir/**`.
    #[test]
    fn a_purge_pattern_on_a_host_directory_removes_what_git_clean_removes() {
        for pattern in [
            "**/__pycache__",
            "**/__pycache__/",
            "**/__pycache__/**",
            "**/*.pyc",
            "*.pyc",
            "*.log",
            "lib",
            "test",
            "deep/a/",
            "deep/a/__pycache__/z.pyc",
            "**/a",
            "newdir/**",
        ] {
            let by_git = tempfile::tempdir().unwrap();
            probe_repository(by_git.path());
            let mut want: Vec<String> = probe_git(
                by_git.path(),
                &[
                    "-c",
                    "core.quotepath=off",
                    "clean",
                    "-ffdx",
                    "--",
                    &format!(":(glob){pattern}"),
                ],
            )
            .lines()
            .filter_map(|line| line.strip_prefix("Removing ").map(str::to_string))
            .collect();
            want.sort();

            let by_us = tempfile::tempdir().unwrap();
            probe_repository(by_us.path());
            let repo = git2::Repository::open(by_us.path()).unwrap();
            let mut removed = Vec::new();
            clean_in_dir(
                &repo,
                by_us.path(),
                true,
                &[pattern.to_string()],
                &mut removed,
            )
            .unwrap();
            removed.sort();
            assert_eq!(removed, want, "pattern {pattern}");
            for path in &removed {
                assert!(
                    !by_us.path().join(path.trim_end_matches('/')).exists(),
                    "{path} named but not removed"
                );
            }
        }
    }
}

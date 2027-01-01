// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Vibe-Code Canvas Service (BC-7 Storage Gateway, ADR-106)
//!
//! Application service that orchestrates the [`CanvasSession`] aggregate
//! lifecycle for The Studio (ADR-106). Wires the Canvas domain aggregate
//! ([`crate::domain::canvas`]) to:
//!
//! - [`CanvasSessionRepository`] — aggregate persistence
//! - [`VolumeService`] — provisioning of ephemeral workspace volumes
//! - [`UserVolumeService`] — provisioning of persistent workspace volumes, held
//!   to the person's quota (ADR-079)
//! - [`GitRepoBindingRepository`] — resolves a caller's git binding for
//!   [`WorkspaceMode::GitLinked`] sessions
//! - [`EventBus`] — publishes [`CanvasEvent`]s
//!
//! ## Bounded Context
//!
//! BC-7 Storage Gateway, ADR-106 §Application Service.

use std::sync::Arc;

use async_trait::async_trait;

use crate::application::stimulus_router::to_its_end;
use crate::application::user_volume_service::{UserVolumeError, UserVolumeService};
use crate::application::volume_manager::{CreateUserVolumeCommand, VolumeService};
use crate::domain::canvas::{
    CanvasEvent, CanvasSession, CanvasSessionId, CanvasSessionRepository, CanvasTierLimits,
    ConversationId, WorkspaceMode,
};
use crate::domain::git_repo::{GitRepoBindingId, GitRepoBindingRepository, GitRepoStatus};
use crate::domain::iam::ZaruTier;
use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::{TenantId, VolumeId};
use crate::domain::volume::{StorageClass, VolumeOwnership};
use crate::infrastructure::event_bus::EventBus;

// ============================================================================
// Errors
// ============================================================================

/// Error type returned by [`CanvasService`] methods (ADR-106 §Application
/// Service).
#[derive(Debug, thiserror::Error)]
pub enum CanvasError {
    /// The requested session does not exist.
    #[error("canvas session not found: {0}")]
    NotFound(CanvasSessionId),
    /// The caller does not own the requested session. Returned as
    /// [`CanvasError::NotFound`] through the HTTP layer to avoid information
    /// leaks (ADR-106 §Security Considerations).
    #[error("canvas session not owned by caller")]
    NotOwned,
    /// The [`ZaruTier`] of the caller does not permit the requested
    /// [`WorkspaceMode`] (ADR-106 §Sub-Decision 5).
    #[error("workspace mode not allowed for tier")]
    NotAllowedByTier,
    /// The referenced [`GitRepoBinding`](crate::domain::git_repo::GitRepoBinding)
    /// does not exist, or is not the caller's own in the tenant the request
    /// acts in.
    #[error("git repo binding not found: {0}")]
    GitBindingNotFound(GitRepoBindingId),
    /// The referenced [`GitRepoBinding`](crate::domain::git_repo::GitRepoBinding)
    /// is not in [`GitRepoStatus::Ready`]; the caller must wait for the clone
    /// to complete before binding a canvas session.
    #[error("git repo binding not ready")]
    GitBindingNotReady,
    /// Volume provisioning failed at the infrastructure layer.
    #[error("volume provisioning failed: {0}")]
    VolumeProvisioningFailed(String),
    /// The persistent workspace volume was not created: the person's quota
    /// has no room for it, they have a volume of that name, or the service
    /// failed.
    #[error("{0}")]
    UserVolume(#[from] UserVolumeError),
    /// Persistence-layer error surfaced from the repository.
    #[error("repository error: {0}")]
    RepositoryError(#[from] RepositoryError),
    /// The [`CreateCanvasSessionCommand`] failed validation in the aggregate
    /// constructor (e.g. empty persistent label, GitLinked/binding_id
    /// mismatch).
    #[error("invalid command: {0}")]
    InvalidCommand(String),
}

// ============================================================================
// Command
// ============================================================================

/// Command to create a new [`CanvasSession`] (ADR-106 §Application Service).
///
/// Constructed by the HTTP handler from the authenticated caller's identity
/// (`tenant_id`, `owner`, `tier`) plus the JSON body (`conversation_id`,
/// `workspace_mode`, optional `git_binding_id`).
#[derive(Debug, Clone)]
pub struct CreateCanvasSessionCommand {
    /// Tenant that will own the session.
    pub tenant_id: TenantId,
    /// Caller's user subject (Keycloak `sub`). Used as the ownership anchor
    /// for any volumes provisioned for the session.
    pub owner: String,
    /// Caller's [`ZaruTier`] — resolved from the OIDC `zaru_tier` claim. Used
    /// to look up [`CanvasTierLimits`].
    pub tier: ZaruTier,
    /// Conversation the session is bound to (ADR-106 §Domain Model).
    pub conversation_id: ConversationId,
    /// Requested backing mode. Payload-bearing variants (`Persistent`,
    /// `GitLinked`) carry their sub-fields here.
    pub workspace_mode: WorkspaceMode,
    /// Optional human-readable name for the session.
    pub name: Option<String>,
}

/// Command to update a [`CanvasSession`]'s mutable fields (name, archived).
#[derive(Debug, Clone)]
pub struct UpdateCanvasSessionCommand {
    /// Session to update.
    pub session_id: CanvasSessionId,
    /// Tenant that owns the session.
    pub tenant_id: TenantId,
    /// Caller's user subject.
    pub owner: String,
    /// If `Some`, sets the session name (pass `Some(None)` to clear).
    pub name: Option<Option<String>>,
    /// If `Some`, sets the archived flag.
    pub archived: Option<bool>,
}

// ============================================================================
// Service Trait
// ============================================================================

/// Primary interface for managing [`CanvasSession`] aggregates (ADR-106).
#[async_trait]
pub trait CanvasService: Send + Sync {
    /// Create a new canvas session. Provisions the backing workspace volume
    /// according to the requested [`WorkspaceMode`] and enforces
    /// [`CanvasTierLimits`]. A session that is not saved leaves no volume
    /// that was made for it. Once asked for, it is opened or refused to the
    /// end, also when the caller stops waiting.
    async fn create_session(
        &self,
        cmd: CreateCanvasSessionCommand,
    ) -> Result<CanvasSession, CanvasError>;

    /// List `owner`'s canvas sessions in `tenant_id`. When `include_archived`
    /// is false (default), archived sessions are excluded.
    ///
    /// In a tenant that several people share, a team's or a company's, each
    /// person's sessions are their own, as their volumes and repositories
    /// are.
    async fn list_sessions(
        &self,
        tenant_id: &TenantId,
        owner: &str,
        include_archived: bool,
    ) -> Result<Vec<CanvasSession>, CanvasError>;

    /// Update a session's name and/or archived flag, when it is the
    /// command's owner's; otherwise [`CanvasError::NotFound`].
    async fn update_session(
        &self,
        cmd: UpdateCanvasSessionCommand,
    ) -> Result<CanvasSession, CanvasError>;

    /// Load a single session by id. Returns [`CanvasError::NotFound`] for one
    /// that is missing, of another tenant or another person's (see ADR-106
    /// §Security Considerations — no information leak).
    async fn get_session(
        &self,
        id: &CanvasSessionId,
        tenant_id: &TenantId,
        owner: &str,
    ) -> Result<CanvasSession, CanvasError>;

    /// Terminate a session. Transitions status to
    /// [`crate::domain::canvas::CanvasSessionStatus::Terminated`], publishes
    /// [`CanvasEvent::SessionTerminated`], and deletes the backing volume
    /// when the session is [`WorkspaceMode::Ephemeral`]. Persistent and
    /// git-linked volumes are retained.
    ///
    /// Only its owner's session is ended; any other is
    /// [`CanvasError::NotFound`].
    async fn terminate_session(
        &self,
        id: &CanvasSessionId,
        tenant_id: &TenantId,
        owner: &str,
    ) -> Result<(), CanvasError>;
}

// ============================================================================
// Concrete Service Implementation
// ============================================================================

/// Production implementation of [`CanvasService`] (ADR-106 §Application
/// Service).
///
/// Wires the [`CanvasSessionRepository`], the [`VolumeService`] used for
/// ephemeral workspace provisioning, the [`UserVolumeService`] used for
/// persistent workspace provisioning, the [`GitRepoBindingRepository`] used to validate git-linked bindings, and
/// the [`EventBus`] used to publish domain events.
#[derive(Clone)]
pub struct StandardCanvasService {
    session_repo: Arc<dyn CanvasSessionRepository>,
    volume_service: Arc<dyn VolumeService>,
    user_volumes: Arc<UserVolumeService>,
    git_repo_repo: Arc<dyn GitRepoBindingRepository>,
    event_bus: Arc<EventBus>,
}

impl StandardCanvasService {
    pub fn new(
        session_repo: Arc<dyn CanvasSessionRepository>,
        volume_service: Arc<dyn VolumeService>,
        user_volumes: Arc<UserVolumeService>,
        git_repo_repo: Arc<dyn GitRepoBindingRepository>,
        event_bus: Arc<EventBus>,
    ) -> Self {
        Self {
            session_repo,
            volume_service,
            user_volumes,
            git_repo_repo,
            event_bus,
        }
    }

    /// Default size (MB) for canvas ephemeral workspace volumes. Generous
    /// enough to scaffold a multi-file browser app but well below the Free
    /// tier per-volume quota (`TierStorageLimit.max_file_size_bytes`).
    const EPHEMERAL_SIZE_MB: u64 = 256;

    /// Default size (MB) for canvas persistent workspace volumes.
    const PERSISTENT_SIZE_MB: u64 = 512;

    /// Default TTL for ephemeral canvas workspaces. Matches the orchestrator's
    /// default ephemeral-volume TTL (24h); the session-terminate path
    /// short-circuits the TTL by deleting the volume immediately when the
    /// user closes the session.
    const EPHEMERAL_TTL_HOURS: i64 = 24;

    /// Provision the workspace volume for a new [`CanvasSession`] and return
    /// its id. Dispatches on [`WorkspaceMode`]:
    ///
    /// - [`WorkspaceMode::Ephemeral`] → new ephemeral SeaweedFS volume owned
    ///   by the caller, outside their quota.
    /// - [`WorkspaceMode::Persistent`] → new persistent volume labeled from
    ///   the variant payload, held to the quota of the caller's `tier`.
    /// - [`WorkspaceMode::GitLinked`] → reuses the existing `GitRepoBinding`
    ///   volume; verifies the binding belongs to the caller's tenant, its
    ///   volume to the caller, and that it is in [`GitRepoStatus::Ready`].
    async fn provision_workspace_volume(
        &self,
        tenant_id: &TenantId,
        owner: &str,
        tier: &ZaruTier,
        workspace_mode: &WorkspaceMode,
    ) -> Result<VolumeId, CanvasError> {
        match workspace_mode {
            WorkspaceMode::Ephemeral => {
                let label = format!("canvas-ephemeral-{}", uuid::Uuid::new_v4());
                self.volume_service
                    .create_volume(
                        label,
                        tenant_id.clone(),
                        StorageClass::ephemeral_hours(Self::EPHEMERAL_TTL_HOURS),
                        Self::EPHEMERAL_SIZE_MB,
                        VolumeOwnership::persistent(owner.to_string()),
                    )
                    .await
                    .map_err(|e| CanvasError::VolumeProvisioningFailed(e.to_string()))
            }
            WorkspaceMode::Persistent { volume_label } => {
                let volume = self
                    .user_volumes
                    .create_volume(CreateUserVolumeCommand {
                        tenant_id: tenant_id.clone(),
                        owner_user_id: owner.to_string(),
                        label: volume_label.clone(),
                        size_limit_bytes: Self::PERSISTENT_SIZE_MB * 1024 * 1024,
                        zaru_tier: tier.clone(),
                    })
                    .await?;
                Ok(volume.id)
            }
            WorkspaceMode::GitLinked { binding_id } => {
                let binding = self
                    .git_repo_repo
                    .find_by_id(binding_id)
                    .await?
                    .ok_or(CanvasError::GitBindingNotFound(*binding_id))?;
                // Tenant isolation: a caller cannot bind a canvas to another
                // tenant's repository even if they know the binding id.
                if binding.tenant_id != *tenant_id {
                    return Err(CanvasError::GitBindingNotFound(*binding_id));
                }
                // A repository is its volume's owner's, as the git routes
                // read it; anybody else's is answered as absent.
                let volume = self
                    .volume_service
                    .get_volume(binding.volume_id)
                    .await
                    .map_err(|e| CanvasError::VolumeProvisioningFailed(e.to_string()))?;
                if volume.ownership != VolumeOwnership::persistent(owner) {
                    return Err(CanvasError::GitBindingNotFound(*binding_id));
                }
                // The binding must have completed its initial clone.
                if binding.status != GitRepoStatus::Ready {
                    return Err(CanvasError::GitBindingNotReady);
                }
                Ok(binding.volume_id)
            }
        }
    }

    /// Make the workspace volume of the session `cmd` asks for, and save the
    /// session on it; when that fails, the volume goes again.
    async fn open_session(
        &self,
        cmd: CreateCanvasSessionCommand,
    ) -> Result<CanvasSession, CanvasError> {
        // Tier gating (ADR-106 §Sub-Decision 5). The aggregate constructor
        // handles structural invariants; the tier check gates *allowed
        // combinations*.
        let limits = CanvasTierLimits::for_tier(cmd.tier.clone());
        if !limits.is_allowed(&cmd.workspace_mode) {
            return Err(CanvasError::NotAllowedByTier);
        }

        // Workspace volume provisioning.
        let workspace_volume_id = self
            .provision_workspace_volume(&cmd.tenant_id, &cmd.owner, &cmd.tier, &cmd.workspace_mode)
            .await?;

        let owner = cmd.owner.clone();
        let workspace_mode = cmd.workspace_mode.clone();
        let mut session = match self.save_new_session(cmd, workspace_volume_id).await {
            Ok(session) => session,
            Err(e) => {
                self.discard_volume_made_for(&workspace_mode, workspace_volume_id, &owner)
                    .await;
                return Err(e);
            }
        };

        let events = session.take_events();
        self.publish_events(events);

        Ok(session)
    }

    /// Build the session `cmd` asks for on its workspace volume, and save it.
    async fn save_new_session(
        &self,
        cmd: CreateCanvasSessionCommand,
        workspace_volume_id: VolumeId,
    ) -> Result<CanvasSession, CanvasError> {
        // The GitLinked workspace mode carries its binding_id inside the
        // enum payload; the aggregate's cross-field invariant requires the
        // constructor's `git_binding_id` argument to match. For non-git
        // modes it must be None.
        let git_binding_id = match &cmd.workspace_mode {
            WorkspaceMode::GitLinked { binding_id } => Some(*binding_id),
            _ => None,
        };

        let session = CanvasSession::new(
            cmd.tenant_id,
            cmd.conversation_id,
            workspace_volume_id,
            cmd.workspace_mode,
            git_binding_id,
            cmd.name,
        )
        .map_err(CanvasError::InvalidCommand)?
        .opened_by(&cmd.owner);

        if let Err(e) = self.session_repo.save(&session).await {
            // A save whose answer was lost may have stored the session, which
            // would then be listed without its volume.
            if let Err(left) = self.session_repo.delete(&session.id).await {
                tracing::warn!(
                    session_id = %session.id,
                    error = %left,
                    "a canvas session that was not saved could not be cleared"
                );
            }
            return Err(e.into());
        }
        Ok(session)
    }

    /// Delete the volume that was made for a session that was then not
    /// opened, so that it neither counts against `owner`'s quota nor holds its
    /// name. A git-linked session's volume is its repository's and stays. A
    /// failure is logged: the caller is told why the session was not opened.
    async fn discard_volume_made_for(
        &self,
        workspace_mode: &WorkspaceMode,
        volume_id: VolumeId,
        owner: &str,
    ) {
        let discarded = match workspace_mode {
            WorkspaceMode::GitLinked { .. } => return,
            WorkspaceMode::Ephemeral => self
                .volume_service
                .delete_volume_or_owe(volume_id)
                .await
                .map_err(|e| format!("{e:#}")),
            WorkspaceMode::Persistent { .. } => self
                .user_volumes
                .delete_volume(&volume_id, owner)
                .await
                .map_err(|e| e.to_string()),
        };
        if let Err(e) = discarded {
            tracing::error!(
                volume_id = %volume_id,
                error = %e,
                "the volume of a canvas session that was not opened is left behind"
            );
        }
    }

    /// `owner`'s session `id` in `tenant_id`. Any other is answered as absent,
    /// so that nobody learns of another person's (ADR-106 §Security).
    async fn owned_session(
        &self,
        id: &CanvasSessionId,
        tenant_id: &TenantId,
        owner: &str,
    ) -> Result<CanvasSession, CanvasError> {
        self.session_repo
            .find_owned(id, tenant_id, owner)
            .await?
            .ok_or(CanvasError::NotFound(*id))
    }

    /// Drain the aggregate's buffered domain events and publish each to the
    /// event bus.
    fn publish_events(&self, events: Vec<CanvasEvent>) {
        for event in events {
            self.event_bus.publish_canvas_event(event);
        }
    }
}

#[async_trait]
impl CanvasService for StandardCanvasService {
    async fn create_session(
        &self,
        cmd: CreateCanvasSessionCommand,
    ) -> Result<CanvasSession, CanvasError> {
        // A request whose client goes away is dropped where it stands, which
        // between the volume and the session would leave the volume alone. Only
        // the end of this process still can. A persistent volume left that way
        // is not cleared later: its person sees it in their list and may have
        // put files on it since, so it can no longer be told from their own.
        let service = self.clone();
        to_its_end(async move { service.open_session(cmd).await }).await
    }

    async fn list_sessions(
        &self,
        tenant_id: &TenantId,
        owner: &str,
        include_archived: bool,
    ) -> Result<Vec<CanvasSession>, CanvasError> {
        Ok(self
            .session_repo
            .find_by_owner(tenant_id, owner, include_archived)
            .await?)
    }

    async fn update_session(
        &self,
        cmd: UpdateCanvasSessionCommand,
    ) -> Result<CanvasSession, CanvasError> {
        let mut session = self
            .owned_session(&cmd.session_id, &cmd.tenant_id, &cmd.owner)
            .await?;

        if let Some(name) = cmd.name {
            session.rename(name);
        }
        if let Some(archived) = cmd.archived {
            session.set_archived(archived);
        }

        self.session_repo.save(&session).await?;
        Ok(session)
    }

    async fn get_session(
        &self,
        id: &CanvasSessionId,
        tenant_id: &TenantId,
        owner: &str,
    ) -> Result<CanvasSession, CanvasError> {
        self.owned_session(id, tenant_id, owner).await
    }

    async fn terminate_session(
        &self,
        id: &CanvasSessionId,
        tenant_id: &TenantId,
        owner: &str,
    ) -> Result<(), CanvasError> {
        let mut session = self.owned_session(id, tenant_id, owner).await?;

        session.terminate();
        let workspace_volume_id = session.workspace_volume_id;
        let is_ephemeral = matches!(session.workspace_mode, WorkspaceMode::Ephemeral);

        // Audit 002 §4.37.4 — persist the Terminated state BEFORE attempting
        // to release the ephemeral volume. The previous order (delete volume
        // first, then save session) had a hole: if `delete_volume` failed,
        // the session row stayed in its prior status and the next terminate
        // attempt would re-issue the delete on a volume that may already be
        // half-removed, leaving an orphan. Persisting the session first
        // means the row reflects domain reality (the user terminated the
        // session) regardless of cleanup outcome, and the volume cleanup
        // becomes an at-least-once retryable side effect.
        //
        // Migration 020 uses `ON DELETE SET NULL` on `workspace_volume_id`
        // so the historical session row is preserved if the volume is later
        // pruned by the janitor.
        self.session_repo.save(&session).await?;

        // Drain the SessionTerminated event from the aggregate so callers
        // see the terminate signal even if cleanup races below.
        let mut events = session.take_events();

        if is_ephemeral {
            match self
                .volume_service
                .delete_volume_or_owe(workspace_volume_id)
                .await
            {
                // Removed, or still owed: the volume clean-up finishes it.
                Ok(_) => {}
                Err(e) => {
                    // Don't fail the terminate. The session is already
                    // Terminated in storage. Emit a follow-up
                    // `WorkspaceVolumeOrphaned` event so a janitor /
                    // operator-visible alert can finish the cleanup. The
                    // event carries the volume id so retries don't need to
                    // re-resolve it.
                    events.push(CanvasEvent::WorkspaceVolumeOrphaned {
                        session_id: *id,
                        volume_id: workspace_volume_id,
                        reason: e.to_string(),
                        observed_at: chrono::Utc::now(),
                    });
                    self.publish_events(events);
                    return Err(CanvasError::VolumeProvisioningFailed(e.to_string()));
                }
            }
        }

        self.publish_events(events);

        Ok(())
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Team Tenancy Application Service (ADR-111)
//!
//! Orchestrates the [`Team`] / [`Membership`] / [`TeamInvitation`] aggregate
//! lifecycle for the Colony (Zaru Client Phase 5) product surface. Wires the
//! team domain aggregates to:
//!
//! - [`TeamRepository`] / [`MembershipRepository`] / [`TeamInvitationRepository`]
//! - [`TenantRepository`] — inserts the backing `tenants` row (ADR-056)
//! - [`BillingService`] — Stripe customer provisioning; seats are billed
//!   after the change of members is stored, by
//!   [`team_bill_outbox`](super::team_bill_outbox)
//! - [`EventBus`] — publishes [`TeamEvent`]s
//!
//! ## Bounded Context
//!
//! BC-1 Agent Lifecycle shares the tenancy boundary with this service —
//! team-tenancy is a tenant-lifecycle concern that happens to be driven by
//! human invitation rather than operator provisioning (contrast with
//! [`tenant_onboarding`](super::tenant_onboarding)).

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{Duration, Utc};
use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::application::billing_service::{BillingService, BillingServiceError};
use crate::application::effective_tier_service::{
    teams_changed, EffectiveTierService, ZaruSessions,
};
use crate::domain::events::DriftEvent;
use crate::domain::repository::{RepositoryError, TenantRepository};
use crate::domain::secrets::{SensitiveBytes, SensitiveString};
use crate::domain::team::{
    InvitationStatus, InvitationTokenDigest, Membership, MembershipRepository, MembershipRole,
    MembershipStatus, Team, TeamEvent, TeamId, TeamInvitation, TeamInvitationId,
    TeamInvitationRepository, TeamRepository,
};
use crate::domain::tenancy::{Tenant, TenantTier};
use crate::infrastructure::event_bus::EventBus;
use crate::infrastructure::iam::keycloak_admin_client::{KeycloakAdminClient, UserWrite};

type HmacSha256 = Hmac<Sha256>;

// ============================================================================
// Errors
// ============================================================================

/// Error type returned by [`TeamService`] methods (ADR-111 §Application
/// Service).
#[derive(Debug, thiserror::Error)]
pub enum TeamServiceError {
    /// The caller's tier does not permit team creation (Free rejected).
    #[error("tier does not permit team creation: {0:?}")]
    TierNotPermitted(TenantTier),
    /// The caller's own subscription does not pay for a colony at the
    /// requested tier (ADR-111 §Tier Gating).
    #[error("your own plan, {personal:?}, cannot own a colony at {requested:?}; a colony needs its owner's own Business or Enterprise plan")]
    PersonalTierTooLow {
        personal: TenantTier,
        requested: TenantTier,
    },
    /// The team's seat cap for the current tier has been reached.
    #[error("seat cap reached for tier (limit={limit}, current={current})")]
    SeatCapReached { limit: u32, current: u32 },
    /// The caller is not authorized to perform this action on the team
    /// (typically: not an Owner or Admin).
    #[error("caller is not authorized for this team action")]
    Unauthorized,
    /// The target team, invitation, or membership does not exist.
    #[error("not found: {0}")]
    NotFound(String),
    /// The invitation token does not match any pending invitation, or the
    /// authenticated email does not match the invitation's invitee.
    #[error("invalid invitation token")]
    InvalidInvitation,
    /// The caller's email address is not verified, so it cannot show that
    /// the invitation was sent to them.
    #[error("your email address is not verified; verify it, then accept the invitation again")]
    EmailNotVerified,
    /// The invitation has expired.
    #[error("invitation has expired")]
    InvitationExpired,
    /// The invitation is not in [`InvitationStatus::Pending`].
    #[error("invitation is not pending")]
    InvitationNotPending,
    /// Owner role cannot be modified through [`TeamService::update_role`] —
    /// it moves only by a handover of the team
    /// ([`team_ownership`](super::team_ownership)).
    #[error("owner role cannot be reassigned through role change")]
    OwnerRoleImmutable,
    /// Invalid command payload (e.g. empty display_name).
    #[error("invalid command: {0}")]
    InvalidCommand(String),
    /// Underlying aggregate invariant rejected.
    #[error("domain invariant violation: {0}")]
    Domain(String),
    /// Repository-layer error.
    #[error("repository error: {0}")]
    Repository(#[from] RepositoryError),
    /// Billing service error.
    #[error("billing error: {0}")]
    Billing(#[from] BillingServiceError),
    /// Team invitations are disabled: no HMAC key is configured, or the node
    /// knows no web client to mail an invitation through.
    #[error("team invitations are not configured")]
    InvitationsNotConfigured,
    /// The invitation is stored and pending, but its mail was not handed
    /// over. `reason` is for this node's log, never for the caller.
    #[error("the invitation is kept, but its mail could not be sent; send it again")]
    InvitationNotSent { reason: String },
}

// ============================================================================
// Commands
// ============================================================================

/// Command to provision a new team (ADR-111 §Decision).
#[derive(Debug, Clone)]
pub struct ProvisionTeamCommand {
    pub display_name: String,
    pub owner_user_id: String,
    pub owner_email: String,
    pub tier: TenantTier,
}

/// Command to invite a user to a team (ADR-111 §Invitation Flow).
#[derive(Debug, Clone)]
pub struct InviteMemberCommand {
    pub team_id: TeamId,
    pub invitee_email: String,
    pub invited_by_user_id: String,
}

/// Command to accept an invitation.
#[derive(Debug, Clone)]
pub struct AcceptInvitationCommand {
    /// Raw invitation token from the email link. Prints redacted.
    pub token: SensitiveString,
    /// Email address of the authenticated caller — must match the
    /// invitation's invitee (case-insensitive).
    pub authenticated_email: String,
    /// Whether the identity provider says the caller proved that
    /// `authenticated_email` is theirs (the token's `email_verified`).
    pub authenticated_email_verified: bool,
    /// Keycloak `sub` of the authenticated caller.
    pub authenticated_user_id: String,
}

/// What the inviter is answered once an invitation's mail is handed over.
/// The token is not in it: it goes to the invitee's mail alone (ADR-111
/// §Invitation Flow).
#[derive(Debug, Clone)]
pub struct InvitationIssued {
    pub invitation_id: TeamInvitationId,
    pub team_id: TeamId,
    pub invitee_email: String,
    pub expires_at: chrono::DateTime<Utc>,
}

/// What an invitee is mailed (ADR-111 §Invitation Flow). The token is in
/// this mail and nowhere else: in no answer to the inviter and in no log.
#[derive(Debug, Clone)]
pub struct InvitationMail {
    pub invitation_id: TeamInvitationId,
    pub team_id: TeamId,
    /// The team's name as its members read it.
    pub team_name: String,
    /// Normalized lowercase; the only address the mail goes to.
    pub invitee_email: String,
    /// The invitation token. Prints redacted.
    pub token: SensitiveString,
    pub expires_at: chrono::DateTime<Utc>,
    /// Keycloak `sub` of the Owner or Admin who sent it, or sent it again.
    pub sent_by_user_id: String,
}

/// Port that delivers an invitation to its invitee's address. Production
/// wiring hands it to the web client, which mails it through its mail
/// provider (ADR-074); tests keep the mails and send none.
#[async_trait]
pub trait InvitationMailer: Send + Sync {
    /// `Ok` only once the mail is handed over for delivery. The error says
    /// why it was not, for this node's log, and never holds the token.
    async fn send(&self, mail: &InvitationMail) -> Result<(), String>;
}

// ============================================================================
// Service Trait
// ============================================================================

/// Primary interface for managing team tenants (ADR-111 §Application Service).
#[async_trait]
pub trait TeamService: Send + Sync {
    /// Provision a new team: creates the [`Tenant`] row, the [`Team`]
    /// aggregate, the Owner [`Membership`], and the Stripe Customer.
    /// Publishes [`TeamEvent::TeamProvisioned`].
    async fn provision_team(&self, cmd: ProvisionTeamCommand) -> Result<Team, TeamServiceError>;

    /// Issue a new invitation and mail it to the invitee. Caller must be an
    /// Owner or Admin of the team and the team must be below its per-tier
    /// seat cap. The token is in the mail and not in the answer. Publishes
    /// [`TeamEvent::InvitationSent`] once the mail is handed over; when it is
    /// not, the invitation stays pending and the answer is
    /// [`TeamServiceError::InvitationNotSent`].
    async fn invite_member(
        &self,
        cmd: InviteMemberCommand,
    ) -> Result<InvitationIssued, TeamServiceError>;

    /// Mail a pending invitation again, with the token it had. Caller must be
    /// an Owner or Admin of the team. One that is no longer pending, or has
    /// expired, is not sent again.
    async fn resend_invitation(
        &self,
        invitation_id: TeamInvitationId,
        actor_user_id: String,
    ) -> Result<InvitationIssued, TeamServiceError>;

    /// Accept a pending invitation. Verifies the token and creates an Active
    /// membership, for which the bill at Stripe is then owed. Publishes
    /// [`TeamEvent::InvitationAccepted`] and [`TeamEvent::SeatCountChanged`]
    /// if the seat count actually changed.
    async fn accept_invitation(
        &self,
        cmd: AcceptInvitationCommand,
    ) -> Result<Membership, TeamServiceError>;

    /// Cancel a pending invitation. Caller must be an Owner or Admin of the
    /// team.
    async fn cancel_invitation(
        &self,
        invitation_id: TeamInvitationId,
        actor_user_id: String,
    ) -> Result<(), TeamServiceError>;

    /// Revoke an active membership. Caller must be an Owner or Admin of the
    /// team; Owner role cannot be revoked.
    async fn revoke_membership(
        &self,
        team_id: TeamId,
        user_id: String,
        actor_user_id: String,
    ) -> Result<(), TeamServiceError>;

    /// Change a member's role. Caller must be an Owner or Admin of the team;
    /// Owner role cannot be demoted through this path.
    async fn update_role(
        &self,
        team_id: TeamId,
        user_id: String,
        new_role: MembershipRole,
        actor_user_id: String,
    ) -> Result<(), TeamServiceError>;

    /// List all memberships (active and revoked) for a user across every team
    /// they belong to.
    async fn list_memberships_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<Membership>, TeamServiceError>;

    /// List pending invitations for a team. Caller must be an Owner or Admin
    /// of the team.
    async fn list_pending_invitations(
        &self,
        team_id: TeamId,
        actor_user_id: &str,
    ) -> Result<Vec<TeamInvitation>, TeamServiceError>;
}

// ============================================================================
// TeamMembershipsSyncPort — write the `team_memberships` Keycloak attribute
// ============================================================================

/// Port that stamps the multi-valued `team_memberships` attribute on a
/// Keycloak user. The attribute carries the list of `t-{uuid}` tenant slugs
/// the user is currently an active member of; the upstream MCP middleware
/// reads it off the JWT to authorize team-tenant tool calls and fails closed
/// with 403 when an entry is missing.
///
/// Production wiring is [`KeycloakTeamMembershipsSyncPort`]; tests provide an
/// in-memory recorder.
#[async_trait]
pub trait TeamMembershipsSyncPort: Send + Sync {
    /// Replace the user's `team_memberships` attribute with `tenants`.
    /// An empty slice clears the attribute (no active memberships).
    /// Implementations MUST be idempotent.
    async fn set_team_memberships(
        &self,
        user_id: &str,
        tenants: &[String],
    ) -> Result<(), TeamServiceError>;
}

/// Keycloak-backed implementation that writes the attribute in the shared
/// `zaru-consumer` realm. Enterprise team realms are out of scope for this
/// port: the MCP middleware authorizes against the consumer JWT.
pub struct KeycloakTeamMembershipsSyncPort {
    keycloak_admin: Arc<KeycloakAdminClient>,
    realm: String,
    sessions: Option<ZaruSessions>,
    event_bus: Option<Arc<EventBus>>,
}

impl KeycloakTeamMembershipsSyncPort {
    pub fn new(keycloak_admin: Arc<KeycloakAdminClient>) -> Self {
        Self {
            keycloak_admin,
            realm: "zaru-consumer".to_string(),
            sessions: None,
            event_bus: None,
        }
    }

    /// End the user's web sessions through `sessions` when a write changed
    /// their teams. This is the write a removal makes first; the recompute
    /// after it finds nothing left to change.
    pub fn with_sessions(mut self, sessions: ZaruSessions) -> Self {
        self.sessions = Some(sessions);
        self
    }

    /// Raise sessions that could not be ended as a drift event on `event_bus`.
    pub fn with_event_bus(mut self, event_bus: Arc<EventBus>) -> Self {
        self.event_bus = Some(event_bus);
        self
    }

    pub fn with_realm(mut self, realm: impl Into<String>) -> Self {
        self.realm = realm.into();
        self
    }
}

#[async_trait]
impl TeamMembershipsSyncPort for KeycloakTeamMembershipsSyncPort {
    async fn set_team_memberships(
        &self,
        user_id: &str,
        tenants: &[String],
    ) -> Result<(), TeamServiceError> {
        let written = self
            .keycloak_admin
            .set_user_team_memberships(&self.realm, user_id, tenants)
            .await
            .map_err(|e| {
                TeamServiceError::Repository(RepositoryError::Unknown(format!(
                    "set_user_team_memberships: {e}"
                )))
            })?;
        if let (Some(sessions), UserWrite::Written { before }) = (&self.sessions, &written) {
            if teams_changed(before, tenants) {
                sessions
                    .end_or_report(user_id, self.event_bus.as_deref())
                    .await;
            }
        }
        Ok(())
    }
}

// ============================================================================
// Standard Implementation
// ============================================================================

/// How many times a `team_memberships` claim write is tried before its
/// failure is reported (zaru ITEM-1500).
const TEAM_MEMBERSHIPS_SYNC_ATTEMPTS: u32 = 3;

/// Production implementation of [`TeamService`].
pub struct StandardTeamService {
    team_repo: Arc<dyn TeamRepository>,
    membership_repo: Arc<dyn MembershipRepository>,
    invitation_repo: Arc<dyn TeamInvitationRepository>,
    tenant_repo: Arc<dyn TenantRepository>,
    billing_service: Arc<dyn BillingService>,
    event_bus: Arc<EventBus>,
    /// Raw HMAC key bytes used to derive invitation token hashes. `None` when
    /// `BillingConfig.invitation_hmac_key` is absent — invitation operations
    /// then return [`TeamServiceError::InvitationsNotConfigured`].
    invitation_hmac_key: Option<SensitiveBytes>,
    /// Effective tier synchronizer (ADR-111 Phase 3). When set, membership
    /// transitions (accept / revoke) trigger a recompute + Keycloak sync for
    /// the affected user. Optional so the service works in environments
    /// without Keycloak wired (e.g. tests).
    effective_tier_service: Option<Arc<dyn EffectiveTierService>>,
    /// `team_memberships` JWT claim synchronizer. When set, every membership
    /// mutation (provision_team / accept_invitation / revoke_membership)
    /// recomputes the affected user's active team-tenant slug list and
    /// stamps it on their Keycloak user record. Optional so the service
    /// works in environments without Keycloak wired (e.g. tests).
    team_memberships_sync: Option<Arc<dyn TeamMembershipsSyncPort>>,
    /// Delivers an invitation's token to its invitee. `None` when the node
    /// knows nobody to mail through; inviting and resending then return
    /// [`TeamServiceError::InvitationsNotConfigured`], so that no invitation
    /// is stored whose invitee cannot be told of it.
    invitation_mailer: Option<Arc<dyn InvitationMailer>>,
    /// The workflow runs and where their execution tokens are given back,
    /// for a member whose membership ends. `None` on a node that runs none.
    run_tokens: Option<(
        Arc<dyn crate::domain::repository::WorkflowExecutionRepository>,
        Arc<dyn crate::domain::execution_token::ExecutionTokens>,
    )>,
}

impl StandardTeamService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        team_repo: Arc<dyn TeamRepository>,
        membership_repo: Arc<dyn MembershipRepository>,
        invitation_repo: Arc<dyn TeamInvitationRepository>,
        tenant_repo: Arc<dyn TenantRepository>,
        billing_service: Arc<dyn BillingService>,
        event_bus: Arc<EventBus>,
        invitation_hmac_key: Option<SensitiveBytes>,
        effective_tier_service: Option<Arc<dyn EffectiveTierService>>,
        team_memberships_sync: Option<Arc<dyn TeamMembershipsSyncPort>>,
    ) -> Self {
        Self {
            team_repo,
            membership_repo,
            invitation_repo,
            tenant_repo,
            billing_service,
            event_bus,
            invitation_hmac_key,
            effective_tier_service,
            team_memberships_sync,
            invitation_mailer: None,
            run_tokens: None,
        }
    }

    /// Give back through `tokens` the execution tokens of a member's runs in
    /// the team, read from `runs`, before their membership ends.
    pub fn with_run_tokens(
        mut self,
        runs: Arc<dyn crate::domain::repository::WorkflowExecutionRepository>,
        tokens: Arc<dyn crate::domain::execution_token::ExecutionTokens>,
    ) -> Self {
        self.run_tokens = Some((runs, tokens));
        self
    }

    /// Mail invitations through `mailer`; with `None` the service invites
    /// nobody.
    pub fn with_invitation_mailer(mut self, mailer: Option<Arc<dyn InvitationMailer>>) -> Self {
        self.invitation_mailer = mailer;
        self
    }

    /// Give back the execution token of each unfinished run `user_id` has in
    /// the team's workspace: a token is given back with the connection it was
    /// minted with, which goes with the membership (Zaru ADR-0085 S10). A run
    /// goes on without it. What cannot be read or given back never keeps
    /// somebody in the team: the token's own expiry ends it.
    async fn give_back_run_tokens(&self, team_id: &TeamId, user_id: &str) {
        use futures::StreamExt;
        /// How many tokens are given back at a time.
        const AT_ONCE: usize = 8;
        let Some((runs, tokens)) = &self.run_tokens else {
            return;
        };
        let tenant_id = match self.team_repo.find_by_id(team_id).await {
            Ok(Some(team)) => team.tenant_id,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(error = %e, team_id = %team_id, user_id, "The team of a membership that ends could not be read; the tokens of that person's runs there end by their expiry");
                return;
            }
        };
        let active = match runs
            .list_active(Some(&tenant_id), None, i32::MAX as usize, 0)
            .await
        {
            Ok(active) => active,
            Err(e) => {
                tracing::warn!(error = %e, team_id = %team_id, user_id, "The runs of a person whose membership ends could not be read; their tokens end by their expiry");
                return;
            }
        };
        let mut releases = Vec::new();
        for run in active {
            if run.initiating_user_sub.as_deref() != Some(user_id)
                || run
                    .input
                    .get(crate::domain::run_tree::TREES_INPUT_KEY)
                    .is_none()
            {
                continue;
            }
            let contexts = crate::domain::execution::ExecutionContexts::from_value(
                run.input.get(crate::domain::execution::CONTEXTS_INPUT_KEY),
            );
            let (tenant_id, tokens) = (&tenant_id, tokens.as_ref());
            releases.push(async move {
                tokens
                    .release_for_run(tenant_id, Some(user_id), run.id.0, &contexts)
                    .await;
            });
        }
        futures::stream::iter(releases)
            .buffer_unordered(AT_ONCE)
            .collect::<Vec<()>>()
            .await;
    }

    /// Recompute the user's active team-tenant list from the membership
    /// repository and stamp it via [`TeamMembershipsSyncPort`]. No-op when
    /// the port is not wired. A failed read or write is tried again, up to
    /// [`TEAM_MEMBERSHIPS_SYNC_ATTEMPTS`] times; when every attempt fails,
    /// the failure is reported as a drift event an operator is alerted by
    /// ([`Self::report_claim_sync_failure`]), not only logged: until the
    /// claim is written, the user's tokens may still name a team they left,
    /// which the MCP gate trusts alone (zaru ITEM-1500, DEC-115 clause 2).
    /// It never aborts the caller's workflow: the database holds the truth,
    /// and the backfill loop heals the claim on next startup.
    async fn sync_team_memberships(&self, user_id: &str) {
        let Some(port) = &self.team_memberships_sync else {
            return;
        };
        let mut last_error = String::new();
        for attempt in 1..=TEAM_MEMBERSHIPS_SYNC_ATTEMPTS {
            match self.write_team_memberships(port.as_ref(), user_id).await {
                Ok(()) => return,
                Err(e) => {
                    tracing::warn!(error = %e, user_id, attempt, "team_memberships sync failed");
                    last_error = e;
                }
            }
            if attempt < TEAM_MEMBERSHIPS_SYNC_ATTEMPTS {
                let backoff = std::time::Duration::from_millis(100 * u64::from(attempt));
                tokio::time::sleep(backoff).await;
            }
        }
        self.report_claim_sync_failure(user_id, TEAM_MEMBERSHIPS_SYNC_ATTEMPTS, last_error);
    }

    /// One read of the user's active team tenants and one write of the
    /// claim; the error names the step that failed.
    async fn write_team_memberships(
        &self,
        port: &dyn TeamMembershipsSyncPort,
        user_id: &str,
    ) -> Result<(), String> {
        let tenants = self
            .membership_repo
            .find_active_team_tenants_for_user(user_id)
            .await
            .map_err(|e| format!("find_active_team_tenants_for_user: {e}"))?;
        port.set_team_memberships(user_id, &tenants)
            .await
            .map_err(|e| format!("team_memberships Keycloak stamp: {e}"))
    }

    /// A claim write for `user_id` that did not succeed: an error log and
    /// [`DriftEvent::TeamMembershipsSyncFailed`] on the event bus, which
    /// drift observers route to alerting (zaru ITEM-1500).
    fn report_claim_sync_failure(&self, user_id: &str, attempts: u32, error: String) {
        tracing::error!(
            error = %error,
            user_id,
            attempts,
            "team_memberships claim not written; the user's tokens may still name a team they left"
        );
        self.event_bus
            .publish_drift_event(DriftEvent::TeamMembershipsSyncFailed {
                user_sub: user_id.to_string(),
                attempts,
                error,
                detected_at: Utc::now(),
            });
    }

    /// Compute `HMAC-SHA256(key, team_id || ':' || invitee_email)`, returning
    /// it hex-encoded. This is the invitation token: the value in the
    /// invitee's link, which accepts the invitation. It is never stored; the
    /// `token_hash` column holds its [`InvitationTokenDigest`].
    fn token_for(&self, team_id: TeamId, invitee_email: &str) -> Result<String, TeamServiceError> {
        // Read to key the HMAC that derives the invitation token.
        let key = self
            .invitation_hmac_key
            .as_ref()
            .map(SensitiveBytes::expose)
            .ok_or(TeamServiceError::InvitationsNotConfigured)?;
        let mut mac = HmacSha256::new_from_slice(key)
            .map_err(|e| TeamServiceError::Domain(format!("hmac init failed: {e}")))?;
        mac.update(team_id.to_string().as_bytes());
        mac.update(b":");
        mac.update(invitee_email.to_ascii_lowercase().as_bytes());
        let bytes = mac.finalize().into_bytes();
        Ok(hex::encode(bytes))
    }

    async fn ensure_manager(
        &self,
        team_id: TeamId,
        actor_user_id: &str,
    ) -> Result<Membership, TeamServiceError> {
        // aa ITEM-182: `find_by_team` answers revoked rows too, and a revoked
        // row keeps its role, so only an active membership may manage.
        let memberships = self.membership_repo.find_by_team(&team_id).await?;
        memberships
            .into_iter()
            .find(|m| {
                m.user_id == actor_user_id
                    && m.status == MembershipStatus::Active
                    && m.role.can_manage_membership()
            })
            .ok_or(TeamServiceError::Unauthorized)
    }

    /// [`TeamEvent::SeatCountChanged`] when the team no longer has `previous`
    /// active members. The change of members is stored already, so a count
    /// that cannot be read is logged and fails nothing.
    async fn seat_count_changed(&self, team_id: TeamId, previous: u32) -> Option<TeamEvent> {
        match self.membership_repo.count_active(&team_id).await {
            Ok(new_count) if new_count != previous => Some(TeamEvent::SeatCountChanged {
                team_id,
                previous_count: previous,
                new_count,
                changed_at: Utc::now(),
            }),
            Ok(_) => None,
            Err(e) => {
                tracing::warn!(error = %e, team_id = %team_id, "a team's members could not be counted for its event");
                None
            }
        }
    }

    /// Hand `invitation` and its token to `mailer`. A refusal is logged with
    /// its reason and told to the caller without it.
    async fn mail_invitation(
        &self,
        mailer: &dyn InvitationMailer,
        team: &Team,
        invitation: &TeamInvitation,
        token: SensitiveString,
        sent_by_user_id: &str,
    ) -> Result<(), TeamServiceError> {
        let mail = InvitationMail {
            invitation_id: invitation.id,
            team_id: team.id,
            team_name: team.display_name.clone(),
            invitee_email: invitation.invitee_email.clone(),
            token,
            expires_at: invitation.expires_at,
            sent_by_user_id: sent_by_user_id.to_string(),
        };
        mailer.send(&mail).await.map_err(|reason| {
            tracing::warn!(
                reason = %reason,
                invitation_id = %invitation.id,
                team_id = %team.id,
                "a team invitation's mail was not sent; the invitation stays pending"
            );
            TeamServiceError::InvitationNotSent { reason }
        })
    }

    fn publish_team_events(&self, events: Vec<TeamEvent>) {
        for event in events {
            self.event_bus.publish_team_event(event);
        }
    }
}

#[async_trait]
impl TeamService for StandardTeamService {
    async fn provision_team(&self, cmd: ProvisionTeamCommand) -> Result<Team, TeamServiceError> {
        // ADR-111 §Tier Gating: the caller's own subscription, not a tier a
        // team they are a member of gives them, must be Business or
        // Enterprise, and at least the tier they ask for: a team's tier is
        // its owner's. This is the authoritative gate; the UI
        // hides ineligible options but the server is the source of truth.
        if let Some(svc) = &self.effective_tier_service {
            let personal = svc.own_tier(&cmd.owner_user_id).await.map_err(|e| {
                TeamServiceError::Repository(RepositoryError::Unknown(format!("own_tier: {e}")))
            })?;
            if !personal.allows_colony() || cmd.tier > personal {
                return Err(TeamServiceError::PersonalTierTooLow {
                    personal,
                    requested: cmd.tier,
                });
            }
        }

        // Per ADR-111 (colony tier model): only Business and Enterprise may
        // own a colony. Free/Pro are personal-only; System is never a
        // user-facing tier.
        if !cmd.tier.allows_colony() {
            return Err(TeamServiceError::TierNotPermitted(cmd.tier));
        }

        let mut team = Team::provision(
            cmd.display_name.clone(),
            cmd.owner_user_id.clone(),
            cmd.tier,
        )
        .map_err(TeamServiceError::InvalidCommand)?;

        // Insert the backing tenants row (ADR-056). Business shares the
        // `zaru-consumer` realm via group-scoped membership; Enterprise gets
        // its own dedicated realm. The `allows_colony()` guard above
        // guarantees we never see Free/Pro/System here.
        let keycloak_realm = match team.tier {
            TenantTier::Business => "zaru-consumer".to_string(),
            TenantTier::Enterprise => format!("team-{}", team.slug.as_str()),
            TenantTier::Free | TenantTier::Pro | TenantTier::System => {
                unreachable!("allows_colony() guard rejects these tiers")
            }
        };
        let openbao_namespace = format!("tenant-{}", team.tenant_id.as_str());
        let tenant_row = Tenant::new(
            team.tenant_id.clone(),
            cmd.display_name.clone(),
            keycloak_realm,
            openbao_namespace,
        );
        self.tenant_repo.insert(&tenant_row).await?;

        // Persist the team aggregate.
        self.team_repo.save(&team).await?;

        // Insert the Owner membership.
        let owner_membership =
            Membership::new_active(team.id, cmd.owner_user_id.clone(), MembershipRole::Owner);
        self.membership_repo.save(&owner_membership).await?;

        // Provision the Stripe customer + TenantSubscription row.
        self.billing_service
            .provision_team_customer(team.id, cmd.owner_email, &team.tenant_id, team.tier)
            .await?;

        // Stamp the `team_memberships` JWT claim on the owner — they are now
        // an active member of this newly-provisioned tenant. Without this the
        // upstream MCP middleware fails closed with 403 on the owner's first
        // tenant-scoped tool call.
        self.sync_team_memberships(&cmd.owner_user_id).await;

        // Drain events & publish.
        let events = team.take_events();
        self.publish_team_events(events);

        Ok(team)
    }

    async fn invite_member(
        &self,
        cmd: InviteMemberCommand,
    ) -> Result<InvitationIssued, TeamServiceError> {
        // Authorization: caller must be Owner/Admin.
        let _actor = self
            .ensure_manager(cmd.team_id, &cmd.invited_by_user_id)
            .await?;
        // Nothing is stored that cannot be mailed: the mail is the only way
        // the token reaches the invitee.
        let mailer = self
            .invitation_mailer
            .clone()
            .ok_or(TeamServiceError::InvitationsNotConfigured)?;

        let team = self
            .team_repo
            .find_by_id(&cmd.team_id)
            .await?
            .ok_or_else(|| TeamServiceError::NotFound(format!("team {}", cmd.team_id)))?;

        // Seat-cap enforcement against the tier limit (ADR-111 §Tier Gating).
        // Pending invitations count toward the cap so we don't oversell.
        let current_active = self.membership_repo.count_active(&cmd.team_id).await?;
        let pending = self
            .invitation_repo
            .find_pending_by_team(&cmd.team_id)
            .await?;
        let projected = current_active
            .saturating_add(pending.len() as u32)
            .saturating_add(1);
        let limit = team.max_seats();
        if projected > limit {
            return Err(TeamServiceError::SeatCapReached {
                limit,
                current: current_active,
            });
        }

        // Normalize email for token binding and storage.
        let email_lower = cmd.invitee_email.trim().to_ascii_lowercase();
        let token = SensitiveString::new(self.token_for(cmd.team_id, &email_lower)?);
        let token_hash = InvitationTokenDigest::of(&token);
        let expires_at = Utc::now() + Duration::days(7);

        let mut invitation = TeamInvitation::send(
            cmd.team_id,
            email_lower.clone(),
            token_hash,
            cmd.invited_by_user_id.clone(),
            expires_at,
        );
        self.invitation_repo.save(&invitation).await?;
        let events = invitation.take_events();

        // The mail is the only place the token goes. The invitation is told
        // as sent only once the mail is handed over.
        self.mail_invitation(
            mailer.as_ref(),
            &team,
            &invitation,
            token,
            &cmd.invited_by_user_id,
        )
        .await?;
        self.publish_team_events(events);

        Ok(InvitationIssued {
            invitation_id: invitation.id,
            team_id: cmd.team_id,
            invitee_email: email_lower,
            expires_at,
        })
    }

    async fn resend_invitation(
        &self,
        invitation_id: TeamInvitationId,
        actor_user_id: String,
    ) -> Result<InvitationIssued, TeamServiceError> {
        let invitation = self
            .invitation_repo
            .find_by_id(&invitation_id)
            .await?
            .ok_or_else(|| TeamServiceError::NotFound(format!("invitation {invitation_id}")))?;
        let _actor = self
            .ensure_manager(invitation.team_id, &actor_user_id)
            .await?;
        let mailer = self
            .invitation_mailer
            .clone()
            .ok_or(TeamServiceError::InvitationsNotConfigured)?;

        if invitation.status != InvitationStatus::Pending {
            return Err(TeamServiceError::InvitationNotPending);
        }
        // The token is derived from the team and the address, so an expired
        // invitation has no other one to send.
        if Utc::now() >= invitation.expires_at {
            return Err(TeamServiceError::InvitationExpired);
        }

        let team = self
            .team_repo
            .find_by_id(&invitation.team_id)
            .await?
            .ok_or_else(|| TeamServiceError::NotFound(format!("team {}", invitation.team_id)))?;
        let token = SensitiveString::new(self.token_for(team.id, &invitation.invitee_email)?);
        self.mail_invitation(mailer.as_ref(), &team, &invitation, token, &actor_user_id)
            .await?;
        self.publish_team_events(vec![TeamEvent::InvitationSent {
            invitation_id: invitation.id,
            team_id: invitation.team_id,
            invitee_email: invitation.invitee_email.clone(),
            invited_by: actor_user_id,
            sent_at: Utc::now(),
        }]);

        Ok(InvitationIssued {
            invitation_id: invitation.id,
            team_id: invitation.team_id,
            invitee_email: invitation.invitee_email,
            expires_at: invitation.expires_at,
        })
    }

    async fn accept_invitation(
        &self,
        cmd: AcceptInvitationCommand,
    ) -> Result<Membership, TeamServiceError> {
        // The email is what binds the invitation to a person, so it counts
        // only when the identity provider says the caller proved it is
        // theirs. Without that, anyone the realm lets sign in with an
        // address they do not own could accept an invitation sent to it.
        if !cmd.authenticated_email_verified {
            return Err(TeamServiceError::EmailNotVerified);
        }

        // The row is found by the digest of the presented token; the stored
        // digest itself, presented as a token, finds nothing.
        let invitation = self
            .invitation_repo
            .find_by_token_hash(&InvitationTokenDigest::of(&cmd.token))
            .await?
            .ok_or(TeamServiceError::InvalidInvitation)?;

        if invitation.status != InvitationStatus::Pending {
            return Err(TeamServiceError::InvitationNotPending);
        }

        // Email binding: the token is HMAC'd over `(team_id, invitee_email)`,
        // so re-deriving the token and comparing is structurally equivalent,
        // but we still check the stored email here as a defense-in-depth
        // explicit check (and to give a clear error).
        if !invitation
            .invitee_email
            .eq_ignore_ascii_case(&cmd.authenticated_email)
        {
            return Err(TeamServiceError::InvalidInvitation);
        }

        if Utc::now() >= invitation.expires_at {
            return Err(TeamServiceError::InvitationExpired);
        }

        // Reconstruct the expected token and verify in constant time.
        let expected = self.token_for(
            invitation.team_id,
            &invitation.invitee_email.to_ascii_lowercase(),
        )?;
        // Constant-time: read to compare with the token this invitation
        // should carry.
        if !constant_time_eq(expected.as_bytes(), cmd.token.expose().as_bytes()) {
            return Err(TeamServiceError::InvalidInvitation);
        }

        let previous = self
            .membership_repo
            .count_active(&invitation.team_id)
            .await?;

        // The invitation, the new Active membership, the seat count and the
        // bill it owes are stored together, and only while the invitation is
        // still pending. Stripe is told afterwards, so it cannot fail a join.
        let mut invitation = invitation;
        invitation
            .accept(cmd.authenticated_user_id.clone())
            .map_err(TeamServiceError::Domain)?;
        let membership = Membership::new_active(
            invitation.team_id,
            cmd.authenticated_user_id.clone(),
            MembershipRole::Member,
        );
        let membership = self
            .invitation_repo
            .accept(&invitation.id, &membership)
            .await?
            .ok_or(TeamServiceError::InvitationNotPending)?;

        // Stamp the `team_memberships` JWT claim — the new tenant must be
        // present before the invitee makes their first tenant-scoped MCP
        // call, or the middleware fails closed with 403.
        self.sync_team_memberships(&cmd.authenticated_user_id).await;

        // ADR-111 Phase 3: lift the joining member's effective personal tier
        // to match this colony's tier. Failures here are logged but do not
        // abort the invitation flow — the membership is saved regardless; a
        // subsequent recompute will heal the tier.
        if let Some(service) = &self.effective_tier_service {
            if let Err(e) = service.recompute_for_user(&cmd.authenticated_user_id).await {
                tracing::warn!(
                    error = %e,
                    user_id = %cmd.authenticated_user_id,
                    team_id = %invitation.team_id,
                    "effective tier recompute failed on accept_invitation"
                );
                self.report_claim_sync_failure(
                    &cmd.authenticated_user_id,
                    1,
                    format!("effective tier recompute: {e}"),
                );
            }
        }

        // Drain invitation events + emit SeatCountChanged if the count moved.
        let mut events = invitation.take_events();
        events.extend(self.seat_count_changed(invitation.team_id, previous).await);
        self.publish_team_events(events);

        Ok(membership)
    }

    async fn cancel_invitation(
        &self,
        invitation_id: TeamInvitationId,
        actor_user_id: String,
    ) -> Result<(), TeamServiceError> {
        let invitation = self
            .invitation_repo
            .find_by_id(&invitation_id)
            .await?
            .ok_or_else(|| TeamServiceError::NotFound(format!("invitation {invitation_id}")))?;
        let _actor = self
            .ensure_manager(invitation.team_id, &actor_user_id)
            .await?;

        let mut invitation = invitation;
        invitation
            .cancel(actor_user_id)
            .map_err(TeamServiceError::Domain)?;
        if !self.invitation_repo.cancel(&invitation.id).await? {
            return Err(TeamServiceError::InvitationNotPending);
        }
        let events = invitation.take_events();
        self.publish_team_events(events);
        Ok(())
    }

    async fn revoke_membership(
        &self,
        team_id: TeamId,
        user_id: String,
        actor_user_id: String,
    ) -> Result<(), TeamServiceError> {
        let _actor = self.ensure_manager(team_id, &actor_user_id).await?;

        let memberships = self.membership_repo.find_by_team(&team_id).await?;
        let target = memberships
            .iter()
            .find(|m| m.user_id == user_id)
            .ok_or_else(|| TeamServiceError::NotFound(format!("membership {user_id}")))?;
        if target.role == MembershipRole::Owner {
            return Err(TeamServiceError::OwnerRoleImmutable);
        }

        // First, while the connections they were minted with are still there.
        self.give_back_run_tokens(&team_id, &user_id).await;

        let previous = self.membership_repo.count_active(&team_id).await?;
        self.membership_repo.revoke(&team_id, &user_id).await?;

        // Drop the revoked tenant from the user's `team_memberships` JWT
        // claim immediately — leaving a stale entry would let the MCP
        // middleware authorize calls against a tenant the user no longer
        // belongs to.
        self.sync_team_memberships(&user_id).await;

        // ADR-111 Phase 3: drop the revoked member's effective tier back to
        // their personal subscription tier (or any remaining active colony).
        if let Some(service) = &self.effective_tier_service {
            if let Err(e) = service.recompute_for_user(&user_id).await {
                tracing::warn!(
                    error = %e,
                    user_id = %user_id,
                    team_id = %team_id,
                    "effective tier recompute failed on revoke_membership"
                );
                self.report_claim_sync_failure(
                    &user_id,
                    1,
                    format!("effective tier recompute: {e}"),
                );
            }
        }

        let mut events = vec![TeamEvent::MembershipRevoked {
            team_id,
            user_id: user_id.clone(),
            revoked_by: actor_user_id,
            revoked_at: Utc::now(),
        }];
        events.extend(self.seat_count_changed(team_id, previous).await);
        self.publish_team_events(events);
        Ok(())
    }

    async fn update_role(
        &self,
        team_id: TeamId,
        user_id: String,
        new_role: MembershipRole,
        actor_user_id: String,
    ) -> Result<(), TeamServiceError> {
        let _actor = self.ensure_manager(team_id, &actor_user_id).await?;

        let memberships = self.membership_repo.find_by_team(&team_id).await?;
        let target = memberships
            .into_iter()
            .find(|m| m.user_id == user_id)
            .ok_or_else(|| TeamServiceError::NotFound(format!("membership {user_id}")))?;

        if target.role == MembershipRole::Owner || new_role == MembershipRole::Owner {
            return Err(TeamServiceError::OwnerRoleImmutable);
        }

        let previous_role = target.role;
        let updated = Membership {
            role: new_role,
            ..target
        };
        self.membership_repo.save(&updated).await?;

        self.publish_team_events(vec![TeamEvent::MembershipRoleChanged {
            team_id,
            user_id,
            from_role: previous_role,
            to_role: new_role,
            changed_by: actor_user_id,
            changed_at: Utc::now(),
        }]);
        Ok(())
    }

    async fn list_memberships_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<Membership>, TeamServiceError> {
        Ok(self.membership_repo.find_by_user(user_id).await?)
    }

    async fn list_pending_invitations(
        &self,
        team_id: TeamId,
        actor_user_id: &str,
    ) -> Result<Vec<TeamInvitation>, TeamServiceError> {
        let _actor = self.ensure_manager(team_id, actor_user_id).await?;
        Ok(self.invitation_repo.find_pending_by_team(&team_id).await?)
    }
}

// ============================================================================
// Helpers
// ============================================================================

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    use subtle::ConstantTimeEq;
    a.ct_eq(b).into()
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    #[test]
    fn invitation_commands_debug_does_not_print_the_token() {
        let accept = super::AcceptInvitationCommand {
            token: "Mk7-accept-invitation-token-marker".into(),
            authenticated_email: "invitee@example.com".to_string(),
            authenticated_email_verified: true,
            authenticated_user_id: "user-2".to_string(),
        };
        let mail = super::InvitationMail {
            invitation_id: crate::domain::team::TeamInvitationId::new(),
            team_id: crate::domain::team::TeamId::new(),
            team_name: "Acme".to_string(),
            invitee_email: "invitee@example.com".to_string(),
            token: "Mk7-invitation-mail-token-marker".into(),
            expires_at: chrono::Utc::now(),
            sent_by_user_id: "user-1".to_string(),
        };
        let printed = format!("{accept:?} {mail:?}");
        for marker in [
            "Mk7-accept-invitation-token-marker",
            "Mk7-invitation-mail-token-marker",
        ] {
            assert!(
                !printed.contains(marker),
                "an invitation command's Debug printed its token: {printed}"
            );
        }
        assert!(printed.contains("invitee@example.com"));
    }

    use super::*;
    use crate::domain::team::{MembershipStatus, TeamInvitationRepository, TeamSlug, TeamStatus};
    use crate::domain::tenancy::{Tenant, TenantStatus};
    use std::sync::Mutex;

    // ── In-memory fixtures ──────────────────────────────────────────────────

    #[derive(Default)]
    struct MemTeamRepo {
        teams: Mutex<Vec<Team>>,
    }

    #[async_trait]
    impl TeamRepository for MemTeamRepo {
        async fn save(&self, team: &Team) -> Result<(), RepositoryError> {
            let mut g = self.teams.lock().unwrap();
            if let Some(existing) = g.iter_mut().find(|t| t.id == team.id) {
                *existing = team.clone();
            } else {
                g.push(team.clone());
            }
            Ok(())
        }
        async fn find_by_id(&self, id: &TeamId) -> Result<Option<Team>, RepositoryError> {
            Ok(self
                .teams
                .lock()
                .unwrap()
                .iter()
                .find(|t| t.id == *id)
                .cloned())
        }
        async fn find_by_slug(&self, slug: &TeamSlug) -> Result<Option<Team>, RepositoryError> {
            Ok(self
                .teams
                .lock()
                .unwrap()
                .iter()
                .find(|t| t.slug == *slug)
                .cloned())
        }
        async fn find_by_owner(&self, owner_user_id: &str) -> Result<Vec<Team>, RepositoryError> {
            Ok(self
                .teams
                .lock()
                .unwrap()
                .iter()
                .filter(|t| t.owner_user_id == owner_user_id)
                .cloned()
                .collect())
        }
        async fn find_by_tenant_id(
            &self,
            tenant_id: &crate::domain::tenant::TenantId,
        ) -> Result<Option<Team>, RepositoryError> {
            Ok(self
                .teams
                .lock()
                .unwrap()
                .iter()
                .find(|t| &t.tenant_id == tenant_id)
                .cloned())
        }
        async fn delete(&self, id: &TeamId) -> Result<(), RepositoryError> {
            self.teams.lock().unwrap().retain(|t| t.id != *id);
            Ok(())
        }
    }

    #[derive(Default)]
    struct MemMembershipRepo {
        items: Mutex<Vec<Membership>>,
    }

    #[async_trait]
    impl MembershipRepository for MemMembershipRepo {
        async fn save(&self, m: &Membership) -> Result<(), RepositoryError> {
            let mut items = self.items.lock().unwrap();
            match items
                .iter_mut()
                .find(|kept| kept.team_id == m.team_id && kept.user_id == m.user_id)
            {
                Some(kept) => *kept = m.clone(),
                None => items.push(m.clone()),
            }
            Ok(())
        }
        async fn find_by_team(&self, team_id: &TeamId) -> Result<Vec<Membership>, RepositoryError> {
            Ok(self
                .items
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m.team_id == *team_id)
                .cloned()
                .collect())
        }
        async fn find_by_user(&self, user_id: &str) -> Result<Vec<Membership>, RepositoryError> {
            Ok(self
                .items
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m.user_id == user_id)
                .cloned()
                .collect())
        }
        async fn find_active_for_user(
            &self,
            user_id: &str,
        ) -> Result<Vec<Membership>, RepositoryError> {
            Ok(self
                .items
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m.user_id == user_id && m.status == MembershipStatus::Active)
                .cloned()
                .collect())
        }
        async fn find_active_team_tenants_for_user(
            &self,
            user_id: &str,
        ) -> Result<Vec<String>, RepositoryError> {
            // The in-memory fake derives the slug from the team_id; production
            // performs the equivalent JOIN against the `teams.tenant_id`
            // column. This stays consistent with `Team::provision`, which
            // sets `tenant_id = TeamSlug::new(team_id).to_tenant_id()`.
            Ok(self
                .items
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m.user_id == user_id && m.status == MembershipStatus::Active)
                .map(|m| TeamSlug::new(m.team_id).as_str().to_string())
                .collect())
        }
        async fn is_active_member(
            &self,
            user_id: &str,
            team_id: &TeamId,
        ) -> Result<bool, RepositoryError> {
            Ok(self.items.lock().unwrap().iter().any(|m| {
                m.user_id == user_id
                    && m.team_id == *team_id
                    && m.status == MembershipStatus::Active
            }))
        }
        async fn count_active(&self, team_id: &TeamId) -> Result<u32, RepositoryError> {
            Ok(self
                .items
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m.team_id == *team_id && m.status == MembershipStatus::Active)
                .count() as u32)
        }
        async fn revoke(&self, team_id: &TeamId, user_id: &str) -> Result<(), RepositoryError> {
            for m in self.items.lock().unwrap().iter_mut() {
                if m.team_id == *team_id && m.user_id == user_id {
                    m.status = MembershipStatus::Revoked;
                }
            }
            Ok(())
        }
    }

    struct MemInvitationRepo;

    #[async_trait]
    impl TeamInvitationRepository for MemInvitationRepo {
        async fn save(&self, _: &TeamInvitation) -> Result<(), RepositoryError> {
            Ok(())
        }
        async fn find_by_id(
            &self,
            _: &TeamInvitationId,
        ) -> Result<Option<TeamInvitation>, RepositoryError> {
            Ok(None)
        }
        async fn find_by_token_hash(
            &self,
            _: &InvitationTokenDigest,
        ) -> Result<Option<TeamInvitation>, RepositoryError> {
            Ok(None)
        }
        async fn find_pending_by_team(
            &self,
            _: &TeamId,
        ) -> Result<Vec<TeamInvitation>, RepositoryError> {
            Ok(Vec::new())
        }
        async fn accept(
            &self,
            _: &TeamInvitationId,
            _: &Membership,
        ) -> Result<Option<Membership>, RepositoryError> {
            Ok(None)
        }
        async fn cancel(&self, _: &TeamInvitationId) -> Result<bool, RepositoryError> {
            Ok(false)
        }
    }

    #[derive(Default)]
    struct MemTenantRepo {
        rows: Mutex<Vec<Tenant>>,
    }

    #[async_trait]
    impl crate::domain::repository::TenantRepository for MemTenantRepo {
        async fn find_by_slug(
            &self,
            slug: &crate::domain::tenant::TenantId,
        ) -> Result<Option<Tenant>, RepositoryError> {
            Ok(self
                .rows
                .lock()
                .unwrap()
                .iter()
                .find(|t| &t.slug == slug)
                .cloned())
        }
        async fn find_all_active(&self) -> Result<Vec<Tenant>, RepositoryError> {
            Ok(self
                .rows
                .lock()
                .unwrap()
                .iter()
                .filter(|t| t.status == TenantStatus::Active)
                .cloned()
                .collect())
        }
        async fn insert(&self, tenant: &Tenant) -> Result<(), RepositoryError> {
            self.rows.lock().unwrap().push(tenant.clone());
            Ok(())
        }
        async fn update_status(
            &self,
            _slug: &crate::domain::tenant::TenantId,
            _status: &TenantStatus,
        ) -> Result<(), RepositoryError> {
            Ok(())
        }
    }

    struct NoopBilling;

    #[async_trait]
    impl BillingService for NoopBilling {
        async fn bill_seats(
            &self,
            _: &crate::domain::tenant::TenantId,
            _: u32,
            _: uuid::Uuid,
        ) -> Result<(), BillingServiceError> {
            Ok(())
        }
        async fn provision_team_customer(
            &self,
            _: TeamId,
            _: String,
            _: &crate::domain::tenant::TenantId,
            _: TenantTier,
        ) -> Result<String, BillingServiceError> {
            Ok("cus_test".to_string())
        }
        async fn cancel_team_subscription(
            &self,
            _: &crate::domain::tenant::TenantId,
        ) -> Result<(), BillingServiceError> {
            Ok(())
        }
        async fn lower_owner_seats(
            &self,
            _: &crate::domain::tenant::TenantId,
            _: u32,
        ) -> Result<(), BillingServiceError> {
            Ok(())
        }
        async fn bill_owner_seats(
            &self,
            _: &crate::domain::tenant::TenantId,
            _: &[(crate::domain::tenant::TenantId, u32)],
            _: uuid::Uuid,
        ) -> Result<(), BillingServiceError> {
            Ok(())
        }
    }

    fn build_service() -> StandardTeamService {
        StandardTeamService::new(
            Arc::new(MemTeamRepo::default()),
            Arc::new(MemMembershipRepo::default()),
            Arc::new(MemInvitationRepo),
            Arc::new(MemTenantRepo::default()),
            Arc::new(NoopBilling),
            Arc::new(EventBus::with_default_capacity()),
            Some(b"test-key-32-bytes-long-xxxxxxxxxx".to_vec().into()),
            None,
            None,
        )
    }

    fn cmd(tier: TenantTier) -> ProvisionTeamCommand {
        ProvisionTeamCommand {
            display_name: "Acme".into(),
            owner_user_id: "user-1".into(),
            owner_email: "owner@example.com".into(),
            tier,
        }
    }

    // ── provision_team tier gating (ADR-111) ────────────────────────────────

    #[tokio::test]
    async fn provision_team_rejects_free() {
        let svc = build_service();
        let err = svc.provision_team(cmd(TenantTier::Free)).await;
        assert!(matches!(
            err,
            Err(TeamServiceError::TierNotPermitted(TenantTier::Free))
        ));
    }

    #[tokio::test]
    async fn provision_team_rejects_pro() {
        // Per ADR-111: Pro is personal-only and cannot own a colony.
        let svc = build_service();
        let err = svc.provision_team(cmd(TenantTier::Pro)).await;
        assert!(matches!(
            err,
            Err(TeamServiceError::TierNotPermitted(TenantTier::Pro))
        ));
    }

    #[tokio::test]
    async fn provision_team_rejects_system() {
        let svc = build_service();
        let err = svc.provision_team(cmd(TenantTier::System)).await;
        assert!(matches!(
            err,
            Err(TeamServiceError::TierNotPermitted(TenantTier::System))
        ));
    }

    #[tokio::test]
    async fn provision_team_accepts_business_with_5_included_seats() {
        let svc = build_service();
        let team = svc.provision_team(cmd(TenantTier::Business)).await.unwrap();
        assert_eq!(team.tier, TenantTier::Business);
        assert_eq!(team.status, TeamStatus::Active);
        assert_eq!(team.tier.included_seats(), 5);
    }

    #[tokio::test]
    async fn provision_team_accepts_enterprise_with_10_included_seats() {
        let svc = build_service();
        let team = svc
            .provision_team(cmd(TenantTier::Enterprise))
            .await
            .unwrap();
        assert_eq!(team.tier, TenantTier::Enterprise);
        assert_eq!(team.status, TeamStatus::Active);
        assert_eq!(team.tier.included_seats(), 10);
    }

    // ── ADR-111 §Tier Gating: personal-tier gate on provision ──────────────

    use crate::application::effective_tier_service::{EffectiveTierError, EffectiveTierService};

    /// Stub `EffectiveTierService` returning a fixed personal tier.
    /// `recompute_*` are not exercised by `provision_team`.
    struct StubPersonalTier(TenantTier);

    #[async_trait]
    impl EffectiveTierService for StubPersonalTier {
        async fn recompute_for_user(
            &self,
            _user_id: &str,
        ) -> Result<TenantTier, EffectiveTierError> {
            Ok(self.0)
        }
        async fn recompute_for_team(&self, _team_id: &TeamId) -> Result<(), EffectiveTierError> {
            Ok(())
        }
        async fn own_tier(&self, _user_id: &str) -> Result<TenantTier, EffectiveTierError> {
            Ok(self.0)
        }
        async fn compute_effective_tier(
            &self,
            _user_id: &str,
        ) -> Result<TenantTier, EffectiveTierError> {
            Ok(self.0)
        }
    }

    fn build_service_with_personal(personal: TenantTier) -> StandardTeamService {
        StandardTeamService::new(
            Arc::new(MemTeamRepo::default()),
            Arc::new(MemMembershipRepo::default()),
            Arc::new(MemInvitationRepo),
            Arc::new(MemTenantRepo::default()),
            Arc::new(NoopBilling),
            Arc::new(EventBus::with_default_capacity()),
            Some(b"test-key-32-bytes-long-xxxxxxxxxx".to_vec().into()),
            Some(Arc::new(StubPersonalTier(personal))),
            None,
        )
    }

    #[tokio::test]
    async fn provision_team_rejects_when_personal_tier_below_business() {
        let svc = build_service_with_personal(TenantTier::Free);
        let err = svc.provision_team(cmd(TenantTier::Business)).await;
        assert!(
            matches!(
                err,
                Err(TeamServiceError::PersonalTierTooLow {
                    personal: TenantTier::Free,
                    requested: TenantTier::Business,
                })
            ),
            "expected PersonalTierTooLow, got {err:?}"
        );
    }

    #[tokio::test]
    async fn provision_team_allows_business_personal() {
        let svc = build_service_with_personal(TenantTier::Business);
        let team = svc
            .provision_team(cmd(TenantTier::Business))
            .await
            .expect("business personal must allow business colony");
        assert_eq!(team.tier, TenantTier::Business);
    }

    // ── team_memberships JWT claim stamping (MCP middleware fail-closed gap) ─

    /// Recording fake of [`TeamMembershipsSyncPort`]. Captures every
    /// `set_team_memberships(user_id, tenants)` call in order so tests can
    /// assert both the sequence of stamps and the resulting tenant set per
    /// user.
    #[derive(Default)]
    struct RecordingMembershipsSync {
        calls: Mutex<Vec<(String, Vec<String>)>>,
    }

    #[async_trait]
    impl TeamMembershipsSyncPort for RecordingMembershipsSync {
        async fn set_team_memberships(
            &self,
            user_id: &str,
            tenants: &[String],
        ) -> Result<(), TeamServiceError> {
            self.calls
                .lock()
                .unwrap()
                .push((user_id.to_string(), tenants.to_vec()));
            Ok(())
        }
    }

    /// Stateful in-memory invitation repo so accept_invitation can round-trip
    /// a token through `find_by_token_hash` → `accept`.
    #[derive(Default)]
    struct StatefulInvitationRepo {
        items: Mutex<Vec<TeamInvitation>>,
        /// Where an accepted invitation's membership is stored.
        members: Arc<MemMembershipRepo>,
        /// What another request makes of the invitation just before the next
        /// change of it is stored.
        meanwhile: Mutex<Option<InvitationStatus>>,
    }

    impl StatefulInvitationRepo {
        /// Gives a pending invitation its outcome; `false` when it is no
        /// longer pending.
        fn settle(&self, id: &TeamInvitationId, outcome: InvitationStatus) -> bool {
            let mut items = self.items.lock().unwrap();
            let Some(invitation) = items.iter_mut().find(|i| i.id == *id) else {
                return false;
            };
            if let Some(status) = self.meanwhile.lock().unwrap().take() {
                invitation.status = status;
            }
            let pending = invitation.status == InvitationStatus::Pending;
            if pending {
                invitation.status = outcome;
            }
            pending
        }
    }

    #[async_trait]
    impl TeamInvitationRepository for StatefulInvitationRepo {
        async fn save(&self, invitation: &TeamInvitation) -> Result<(), RepositoryError> {
            let mut g = self.items.lock().unwrap();
            if let Some(slot) = g.iter_mut().find(|i| i.id == invitation.id) {
                *slot = invitation.clone();
            } else {
                g.push(invitation.clone());
            }
            Ok(())
        }
        async fn find_by_id(
            &self,
            id: &TeamInvitationId,
        ) -> Result<Option<TeamInvitation>, RepositoryError> {
            Ok(self
                .items
                .lock()
                .unwrap()
                .iter()
                .find(|i| i.id == *id)
                .cloned())
        }
        async fn find_by_token_hash(
            &self,
            token_hash: &InvitationTokenDigest,
        ) -> Result<Option<TeamInvitation>, RepositoryError> {
            Ok(self
                .items
                .lock()
                .unwrap()
                .iter()
                .find(|i| i.token_hash == *token_hash)
                .cloned())
        }
        async fn find_pending_by_team(
            &self,
            team_id: &TeamId,
        ) -> Result<Vec<TeamInvitation>, RepositoryError> {
            Ok(self
                .items
                .lock()
                .unwrap()
                .iter()
                .filter(|i| i.team_id == *team_id && i.status == InvitationStatus::Pending)
                .cloned()
                .collect())
        }
        async fn accept(
            &self,
            id: &TeamInvitationId,
            membership: &Membership,
        ) -> Result<Option<Membership>, RepositoryError> {
            if !self.settle(id, InvitationStatus::Accepted) {
                return Ok(None);
            }
            self.members.save(membership).await?;
            Ok(Some(membership.clone()))
        }
        async fn cancel(&self, id: &TeamInvitationId) -> Result<bool, RepositoryError> {
            Ok(self.settle(id, InvitationStatus::Cancelled))
        }
    }

    fn build_service_with_memberships_sync(
        sync: Arc<RecordingMembershipsSync>,
    ) -> StandardTeamService {
        let invitations = Arc::new(StatefulInvitationRepo::default());
        StandardTeamService::new(
            Arc::new(MemTeamRepo::default()),
            invitations.members.clone(),
            invitations,
            Arc::new(MemTenantRepo::default()),
            Arc::new(NoopBilling),
            Arc::new(EventBus::with_default_capacity()),
            Some(b"test-key-32-bytes-long-xxxxxxxxxx".to_vec().into()),
            None,
            Some(sync),
        )
        .with_invitation_mailer(Some(Arc::new(RecordingMailer::default())))
    }

    /// Regression: provisioning a team must stamp `team_memberships` on the
    /// owner so the new tenant is present in their JWT before they make any
    /// tenant-scoped MCP call. Without this the upstream middleware fails
    /// closed with 403 on the very first request.
    #[tokio::test]
    async fn team_memberships_stamped_on_provision_team() {
        let sync = Arc::new(RecordingMembershipsSync::default());
        let svc = build_service_with_memberships_sync(sync.clone());

        let team = svc
            .provision_team(cmd(TenantTier::Business))
            .await
            .expect("provision must succeed");

        let calls = sync.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1, "exactly one stamp on provision (owner)");
        assert_eq!(calls[0].0, "user-1", "owner is the stamp target");
        assert_eq!(
            calls[0].1,
            vec![team.tenant_id.as_str().to_string()],
            "owner's claim must contain exactly the new team tenant slug",
        );
    }

    /// Regression: accept_invitation must stamp `team_memberships` on the
    /// invitee with the new tenant included.
    #[tokio::test]
    async fn team_memberships_stamped_on_accept_invitation() {
        let sync = Arc::new(RecordingMembershipsSync::default());
        let svc = build_service_with_memberships_sync(sync.clone());

        let team = svc
            .provision_team(cmd(TenantTier::Business))
            .await
            .expect("provision must succeed");

        // Owner sends invite, then invitee accepts.
        let issued = svc
            .invite_member(InviteMemberCommand {
                team_id: team.id,
                invitee_email: "newbie@example.com".to_string(),
                invited_by_user_id: "user-1".to_string(),
            })
            .await
            .expect("invite must succeed");

        sync.calls.lock().unwrap().clear();

        svc.accept_invitation(AcceptInvitationCommand {
            token: token_of(&svc, &issued),
            authenticated_email: "newbie@example.com".to_string(),
            authenticated_email_verified: true,
            authenticated_user_id: "user-2".to_string(),
        })
        .await
        .expect("accept must succeed");

        let calls = sync.calls.lock().unwrap().clone();
        let stamps_for_user2: Vec<&Vec<String>> = calls
            .iter()
            .filter(|(uid, _)| uid == "user-2")
            .map(|(_, t)| t)
            .collect();
        assert_eq!(
            stamps_for_user2.len(),
            1,
            "exactly one stamp on accept (invitee)"
        );
        assert!(
            stamps_for_user2[0].contains(&team.tenant_id.as_str().to_string()),
            "invitee's claim must include the new tenant; got {:?}",
            stamps_for_user2[0]
        );
    }

    /// An invitation is not accepted by a caller whose email address is not
    /// verified, even when the address and the token match: without
    /// verification the address does not show the invitation was sent to
    /// them. The invitation stays pending, and the same person accepts it
    /// once the address is verified.
    #[tokio::test]
    async fn an_invitation_is_not_accepted_when_the_email_is_not_verified() {
        let sync = Arc::new(RecordingMembershipsSync::default());
        let svc = build_service_with_memberships_sync(sync.clone());
        let team = svc
            .provision_team(cmd(TenantTier::Business))
            .await
            .expect("provision must succeed");
        let issued = svc
            .invite_member(InviteMemberCommand {
                team_id: team.id,
                invitee_email: "newbie@example.com".to_string(),
                invited_by_user_id: "user-1".to_string(),
            })
            .await
            .expect("invite must succeed");
        sync.calls.lock().unwrap().clear();

        let refused = svc
            .accept_invitation(AcceptInvitationCommand {
                token: token_of(&svc, &issued),
                authenticated_email: "newbie@example.com".to_string(),
                authenticated_email_verified: false,
                authenticated_user_id: "user-2".to_string(),
            })
            .await;
        assert!(
            matches!(refused, Err(TeamServiceError::EmailNotVerified)),
            "a caller whose email is not verified accepted the invitation: {:?}",
            refused.map(|m| (m.team_id, m.user_id))
        );
        assert!(
            sync.calls.lock().unwrap().is_empty(),
            "a refused acceptance changed the caller's team memberships"
        );

        svc.accept_invitation(AcceptInvitationCommand {
            token: token_of(&svc, &issued),
            authenticated_email: "newbie@example.com".to_string(),
            authenticated_email_verified: true,
            authenticated_user_id: "user-2".to_string(),
        })
        .await
        .expect("the invitation is still pending and accepted once the email is verified");
    }

    /// Regression: revoke_membership must re-stamp the affected user's
    /// `team_memberships` with the revoked tenant removed. A stale entry
    /// would let the MCP middleware authorize calls against a tenant the
    /// user no longer belongs to.
    #[tokio::test]
    async fn team_memberships_stamped_on_revoke_membership() {
        let sync = Arc::new(RecordingMembershipsSync::default());
        let svc = build_service_with_memberships_sync(sync.clone());

        let team = svc
            .provision_team(cmd(TenantTier::Business))
            .await
            .expect("provision must succeed");

        let issued = svc
            .invite_member(InviteMemberCommand {
                team_id: team.id,
                invitee_email: "victim@example.com".to_string(),
                invited_by_user_id: "user-1".to_string(),
            })
            .await
            .expect("invite must succeed");

        svc.accept_invitation(AcceptInvitationCommand {
            token: token_of(&svc, &issued),
            authenticated_email: "victim@example.com".to_string(),
            authenticated_email_verified: true,
            authenticated_user_id: "user-2".to_string(),
        })
        .await
        .expect("accept must succeed");

        sync.calls.lock().unwrap().clear();

        svc.revoke_membership(team.id, "user-2".to_string(), "user-1".to_string())
            .await
            .expect("revoke must succeed");

        let calls = sync.calls.lock().unwrap().clone();
        let stamps_for_user2: Vec<&Vec<String>> = calls
            .iter()
            .filter(|(uid, _)| uid == "user-2")
            .map(|(_, t)| t)
            .collect();
        assert_eq!(stamps_for_user2.len(), 1, "exactly one stamp on revoke");
        assert!(
            !stamps_for_user2[0].contains(&team.tenant_id.as_str().to_string()),
            "revoked tenant must NOT appear in the re-stamped claim; got {:?}",
            stamps_for_user2[0]
        );
        assert!(
            stamps_for_user2[0].is_empty(),
            "victim had only this one membership; claim must be empty"
        );
    }

    /// A `team_memberships` sync port whose next `fail_next` writes fail, as
    /// an unreachable Keycloak would; every write that succeeds is recorded
    /// (zaru ITEM-1500).
    #[derive(Default)]
    struct FlakyMembershipsSync {
        fail_next: std::sync::atomic::AtomicUsize,
        attempts: std::sync::atomic::AtomicUsize,
        written: Mutex<Vec<(String, Vec<String>)>>,
    }

    #[async_trait]
    impl TeamMembershipsSyncPort for FlakyMembershipsSync {
        async fn set_team_memberships(
            &self,
            user_id: &str,
            tenants: &[String],
        ) -> Result<(), TeamServiceError> {
            use std::sync::atomic::Ordering;
            self.attempts.fetch_add(1, Ordering::SeqCst);
            if self
                .fail_next
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(TeamServiceError::Repository(RepositoryError::Unknown(
                    "keycloak unreachable".to_string(),
                )));
            }
            self.written
                .lock()
                .unwrap()
                .push((user_id.to_string(), tenants.to_vec()));
            Ok(())
        }
    }

    /// A team with user-1 as owner and user-2 as an accepted member, on a
    /// service whose claim writes go to `sync` and whose events to `bus`.
    async fn team_with_member(
        sync: Arc<FlakyMembershipsSync>,
        bus: Arc<EventBus>,
    ) -> (StandardTeamService, Team) {
        let invitations = Arc::new(StatefulInvitationRepo::default());
        let svc = StandardTeamService::new(
            Arc::new(MemTeamRepo::default()),
            invitations.members.clone(),
            invitations,
            Arc::new(MemTenantRepo::default()),
            Arc::new(NoopBilling),
            bus,
            Some(b"test-key-32-bytes-long-xxxxxxxxxx".to_vec().into()),
            None,
            Some(sync),
        )
        .with_invitation_mailer(Some(Arc::new(RecordingMailer::default())));
        let team = svc
            .provision_team(cmd(TenantTier::Business))
            .await
            .expect("provision must succeed");
        let issued = svc
            .invite_member(InviteMemberCommand {
                team_id: team.id,
                invitee_email: "member@example.com".to_string(),
                invited_by_user_id: "user-1".to_string(),
            })
            .await
            .expect("invite must succeed");
        svc.accept_invitation(AcceptInvitationCommand {
            token: token_of(&svc, &issued),
            authenticated_email: "member@example.com".to_string(),
            authenticated_email_verified: true,
            authenticated_user_id: "user-2".to_string(),
        })
        .await
        .expect("accept must succeed");
        (svc, team)
    }

    /// AEGIS DEC-115 clause 3: removing a member renews their web sessions
    /// once, although their tier stays the same. The removal writes the claim
    /// first and the recompute then finds nothing to change, so the first
    /// write must do it. The real Keycloak ports, both services.
    #[tokio::test]
    async fn removing_a_member_at_the_same_tier_ends_their_sessions_once() {
        use crate::application::effective_tier_service::tests::{
            invalidation_counter, FakeBillingRepo,
        };
        use crate::application::effective_tier_service::{
            KeycloakTierSyncPort, StandardEffectiveTierService, ZaruSessions,
        };
        use crate::domain::billing::SubscriptionStatus;
        use crate::domain::tenant::TenantId;
        use crate::infrastructure::iam::keycloak_admin_client::tests::{
            existing_user, serve_keycloak_double, SharedDouble,
        };
        use std::sync::atomic::Ordering;
        const MEMBER: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";

        let double = SharedDouble::default();
        let mut user = existing_user();
        user["id"] = serde_json::json!(MEMBER);
        user["attributes"]["zaru_tier"] = serde_json::json!(["business"]);
        double
            .lock()
            .unwrap()
            .users
            .entry("zaru-consumer".to_string())
            .or_default()
            .insert(MEMBER.to_string(), user);
        let keycloak = Arc::new(serve_keycloak_double(double).await);
        let (zaru_url, ended) = invalidation_counter();
        let secret = || Some("internal-secret".to_string());

        let team_repo = Arc::new(MemTeamRepo::default());
        let membership_repo = Arc::new(MemMembershipRepo::default());
        let billing_repo = Arc::new(FakeBillingRepo::default());
        billing_repo.set(
            &TenantId::for_consumer_user(MEMBER).unwrap(),
            TenantTier::Business,
            SubscriptionStatus::Active,
        );
        let tiers = StandardEffectiveTierService::new(
            team_repo.clone(),
            membership_repo.clone(),
            billing_repo,
            Arc::new(KeycloakTierSyncPort::new(
                keycloak.clone(),
                Some(zaru_url.clone()),
                secret(),
            )),
        );
        let bus = Arc::new(EventBus::with_default_capacity());
        let mut team =
            Team::provision("Team".into(), "user-1".into(), TenantTier::Business).expect("a team");
        team.take_events();
        team_repo.save(&team).await.unwrap();
        for (user, role) in [
            ("user-1", MembershipRole::Owner),
            (MEMBER, MembershipRole::Member),
        ] {
            membership_repo
                .save(&Membership::new_active(team.id, user.into(), role))
                .await
                .unwrap();
        }
        // Keycloak holds the team and the tier, as after the member joined.
        tiers.recompute_for_user(MEMBER).await.unwrap();
        ended.store(0, Ordering::SeqCst);

        let service = StandardTeamService::new(
            team_repo,
            membership_repo,
            Arc::new(MemInvitationRepo),
            Arc::new(MemTenantRepo::default()),
            Arc::new(NoopBilling),
            bus,
            None,
            Some(Arc::new(tiers)),
            Some(Arc::new(
                KeycloakTeamMembershipsSyncPort::new(keycloak)
                    .with_sessions(ZaruSessions::new(Some(zaru_url), secret())),
            )),
        );
        service
            .revoke_membership(team.id, MEMBER.to_string(), "user-1".to_string())
            .await
            .expect("the member is removed");
        assert_eq!(ended.load(Ordering::SeqCst), 1);
    }

    /// One release: the tenant, the person, the run, whether the run's own
    /// choice of connection came with it, and whether the person was still a
    /// member then.
    type Release = (String, String, uuid::Uuid, bool, bool);

    /// Records each release of a run's execution token.
    struct TokensGivenBack {
        members: Arc<MemMembershipRepo>,
        released: Mutex<Vec<Release>>,
    }

    #[async_trait]
    impl crate::domain::execution_token::ExecutionTokens for TokensGivenBack {
        async fn mint_for_run(
            &self,
            _: &crate::domain::tenant::TenantId,
            _: Option<&str>,
            _: uuid::Uuid,
            _: &crate::domain::execution_token::RunWorkflow,
            _: &crate::domain::execution::ExecutionContexts,
            _: &crate::domain::run_tree::RunTree,
            _: Option<&str>,
            _: &[&str],
        ) -> Result<(), crate::domain::run_tree::RunTreeError> {
            Ok(())
        }

        async fn release_for_run(
            &self,
            tenant_id: &crate::domain::tenant::TenantId,
            person: Option<&str>,
            run: uuid::Uuid,
            contexts: &crate::domain::execution::ExecutionContexts,
        ) {
            let person = person.unwrap_or_default().to_string();
            let still_a_member = self
                .members
                .items
                .lock()
                .unwrap()
                .iter()
                .any(|m| m.user_id == person && m.status == MembershipStatus::Active);
            let chosen = format!("{:?}", contexts.server("notes")).contains("4f6b1c1e");
            self.released.lock().unwrap().push((
                tenant_id.as_str().to_string(),
                person,
                run,
                chosen,
                still_a_member,
            ));
        }
    }

    /// Zaru ADR-0085 S10 (aegis-architecture ITEM-619): before a membership
    /// ends, the execution tokens of that person's unfinished runs in the
    /// team are given back, while the connection each was minted with is
    /// still there. Another member's run, a run that has ended, one that
    /// names no tree and one in another workspace are left alone.
    #[tokio::test]
    async fn the_tokens_of_a_members_going_runs_are_given_back_before_the_membership_ends() {
        use crate::domain::execution::{ExecutionId, ExecutionStatus};
        use crate::domain::repository::WorkflowExecutionRepository;
        use crate::domain::tenant::TenantId;
        use crate::domain::workflow::WorkflowExecution;
        use crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository;

        let workflow = crate::infrastructure::workflow_parser::WorkflowParser::parse_yaml(
            r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: checks
  version: "1.0.0"
spec:
  initial_state: CHECK
  states:
    CHECK:
      kind: ContainerRun
      name: check
      image: "alpine:3.20"
      command: ["true"]
      transitions: []
"#,
        )
        .expect("the workflow parses");
        let team_repo = Arc::new(MemTeamRepo::default());
        let members = Arc::new(MemMembershipRepo::default());
        let mut team =
            Team::provision("Team".into(), "user-1".into(), TenantTier::Business).expect("a team");
        team.take_events();
        team_repo.save(&team).await.unwrap();
        for (user, role) in [
            ("user-1", MembershipRole::Owner),
            ("user-2", MembershipRole::Member),
        ] {
            members
                .save(&Membership::new_active(team.id, user.into(), role))
                .await
                .unwrap();
        }

        let runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let elsewhere = TenantId::for_consumer_user("user-2").unwrap();
        let mut expected = Vec::new();
        for (tenant, person, status, names_a_tree, given_back) in [
            (
                &team.tenant_id,
                "user-2",
                ExecutionStatus::Running,
                true,
                true,
            ),
            (
                &team.tenant_id,
                "user-2",
                ExecutionStatus::Pending,
                true,
                true,
            ),
            (
                &team.tenant_id,
                "user-2",
                ExecutionStatus::Completed,
                true,
                false,
            ),
            (
                &team.tenant_id,
                "user-2",
                ExecutionStatus::Running,
                false,
                false,
            ),
            (
                &team.tenant_id,
                "user-1",
                ExecutionStatus::Running,
                true,
                false,
            ),
            (&elsewhere, "user-2", ExecutionStatus::Running, true, false),
        ] {
            let mut input = serde_json::json!({
                "contexts": { "notes": "4f6b1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e" }
            });
            if names_a_tree {
                input["trees"] =
                    serde_json::json!([{ "workspace": "w", "path": "code/x", "revision": 1 }]);
            }
            let id = ExecutionId::new();
            let mut run =
                WorkflowExecution::new(&workflow, id, input, "aegis-system-operator".to_string());
            run.tenant_id = tenant.clone();
            run.status = status;
            run.initiating_user_sub = Some(person.to_string());
            runs.save_for_tenant(tenant, &run).await.unwrap();
            if given_back {
                expected.push((
                    tenant.as_str().to_string(),
                    person.to_string(),
                    id.0,
                    true,
                    true,
                ));
            }
        }

        let tokens = Arc::new(TokensGivenBack {
            members: members.clone(),
            released: Mutex::new(Vec::new()),
        });
        let service = StandardTeamService::new(
            team_repo,
            members,
            Arc::new(MemInvitationRepo),
            Arc::new(MemTenantRepo::default()),
            Arc::new(NoopBilling),
            Arc::new(EventBus::with_default_capacity()),
            None,
            None,
            None,
        )
        .with_run_tokens(runs, tokens.clone());
        service
            .revoke_membership(team.id, "user-2".to_string(), "user-1".to_string())
            .await
            .expect("the member is removed");

        let mut released = tokens.released.lock().unwrap().clone();
        released.sort();
        expected.sort();
        assert_eq!(released, expected);
    }

    /// zaru ITEM-1500: a claim write that fails is retried, so a revoked
    /// member's `team_memberships` drops the team although Keycloak refused
    /// the first two writes. Before, one failure was logged and the claim
    /// kept naming the team until a backfill.
    #[tokio::test]
    async fn a_failed_team_memberships_write_is_retried_on_revoke() {
        let sync = Arc::new(FlakyMembershipsSync::default());
        let (svc, team) =
            team_with_member(sync.clone(), Arc::new(EventBus::with_default_capacity())).await;
        sync.written.lock().unwrap().clear();
        sync.fail_next.store(2, std::sync::atomic::Ordering::SeqCst);

        svc.revoke_membership(team.id, "user-2".to_string(), "user-1".to_string())
            .await
            .expect("revoke must succeed");

        let written = sync.written.lock().unwrap().clone();
        assert_eq!(
            written,
            vec![("user-2".to_string(), Vec::<String>::new())],
            "the revoked member's claim is written, empty, after the failed attempts"
        );
    }

    /// zaru ITEM-1500: a claim write that keeps failing does not end in a log
    /// line alone: the service raises a drift event an operator is alerted
    /// by, naming the user. The membership itself stays revoked.
    #[tokio::test]
    async fn a_team_memberships_write_that_keeps_failing_raises_a_drift_event() {
        let sync = Arc::new(FlakyMembershipsSync::default());
        let bus = Arc::new(EventBus::with_default_capacity());
        let (svc, team) = team_with_member(sync.clone(), bus.clone()).await;
        let mut events = bus.subscribe();
        sync.fail_next
            .store(usize::MAX, std::sync::atomic::Ordering::SeqCst);

        svc.revoke_membership(team.id, "user-2".to_string(), "user-1".to_string())
            .await
            .expect("the revocation stands although the claim write failed");

        let mut drift = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let crate::infrastructure::event_bus::DomainEvent::Drift(d) = event {
                drift.push(format!("{d:?}"));
            }
        }
        assert_eq!(
            drift.len(),
            1,
            "one drift event for the failed claim write: {drift:?}"
        );
        assert!(
            drift[0].contains("user-2"),
            "the event names the user: {drift:?}"
        );
    }

    /// Regression for the new `find_active_team_tenants_for_user` repo
    /// method: it must return the `t-{uuid}` slug for every active
    /// membership and skip revoked rows. This is the source list the
    /// `team_memberships` JWT claim is computed from.
    #[tokio::test]
    async fn find_active_team_tenants_for_user_returns_active_only() {
        use crate::domain::team::TeamSlug;

        let repo = MemMembershipRepo::default();
        let team_a = TeamId::new();
        let team_b = TeamId::new();
        let team_c = TeamId::new();

        // Two active, one revoked (the revoked team_c slug must NOT appear).
        let active_a = Membership::new_active(team_a, "user-x".into(), MembershipRole::Member);
        let active_b = Membership::new_active(team_b, "user-x".into(), MembershipRole::Owner);
        let mut revoked_c = Membership::new_active(team_c, "user-x".into(), MembershipRole::Member);
        revoked_c.status = MembershipStatus::Revoked;

        repo.save(&active_a).await.unwrap();
        repo.save(&active_b).await.unwrap();
        repo.save(&revoked_c).await.unwrap();
        // A membership for someone else — must not leak.
        repo.save(&Membership::new_active(
            team_a,
            "user-y".into(),
            MembershipRole::Member,
        ))
        .await
        .unwrap();

        let mut tenants = repo
            .find_active_team_tenants_for_user("user-x")
            .await
            .unwrap();
        tenants.sort();

        let mut expected = vec![
            TeamSlug::new(team_a).as_str().to_string(),
            TeamSlug::new(team_b).as_str().to_string(),
        ];
        expected.sort();

        assert_eq!(tenants, expected);
        assert!(
            !tenants.contains(&TeamSlug::new(team_c).as_str().to_string()),
            "revoked team must not be reported"
        );
    }

    /// A person whose own subscription is `own`, and whom a team they are a
    /// member of raises to `effective`.
    struct MemberOfATeam {
        own: TenantTier,
        effective: TenantTier,
    }

    #[async_trait]
    impl EffectiveTierService for MemberOfATeam {
        async fn recompute_for_user(
            &self,
            _user_id: &str,
        ) -> Result<TenantTier, EffectiveTierError> {
            Ok(self.effective)
        }
        async fn recompute_for_team(&self, _team_id: &TeamId) -> Result<(), EffectiveTierError> {
            Ok(())
        }
        async fn own_tier(&self, _user_id: &str) -> Result<TenantTier, EffectiveTierError> {
            Ok(self.own)
        }
        async fn compute_effective_tier(
            &self,
            _user_id: &str,
        ) -> Result<TenantTier, EffectiveTierError> {
            Ok(self.effective)
        }
    }

    /// ADR-111: the owner's own subscription sets the team's tier. What
    /// another team gives them does not, and a Business subscription does not
    /// make an Enterprise team.
    #[tokio::test]
    async fn a_team_is_created_on_its_owners_own_subscription() {
        use TenantTier::{Business, Enterprise, Free, Pro};
        for (own, effective, requested, created) in [
            (Free, Business, Business, false),
            (Pro, Enterprise, Business, false),
            (Business, Business, Enterprise, false),
            (Business, Enterprise, Enterprise, false),
            (Business, Business, Business, true),
            (Enterprise, Enterprise, Enterprise, true),
            (Enterprise, Enterprise, Business, true),
        ] {
            let mut svc = build_service();
            svc.effective_tier_service = Some(Arc::new(MemberOfATeam { own, effective }));
            let answer = svc.provision_team(cmd(requested)).await;
            let refused = matches!(
                &answer,
                Err(TeamServiceError::PersonalTierTooLow { personal, .. }) if *personal == own
            );
            assert_eq!(
                (answer.is_ok(), refused),
                (created, !created),
                "own {own:?}, effective {effective:?}, requested {requested:?}: {answer:?}"
            );
        }
    }

    /// The invitation token of `issued`, as the invitee's mail carries it.
    fn token_of(svc: &StandardTeamService, issued: &InvitationIssued) -> SensitiveString {
        SensitiveString::new(
            svc.token_for(issued.team_id, &issued.invitee_email)
                .expect("the service has an invitation key"),
        )
    }

    /// Keeps every invitation mail it is handed and sends none. While `fails`
    /// is set it refuses, as a web client that cannot mail does.
    #[derive(Default)]
    struct RecordingMailer {
        mails: Mutex<Vec<InvitationMail>>,
        fails: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl InvitationMailer for RecordingMailer {
        async fn send(&self, mail: &InvitationMail) -> Result<(), String> {
            if self.fails.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("the web client answered 502".to_string());
            }
            self.mails.lock().unwrap().push(mail.clone());
            Ok(())
        }
    }

    fn build_service_with_invitations(
        invitations: Arc<StatefulInvitationRepo>,
    ) -> StandardTeamService {
        build_service_with_mailer(invitations, Some(Arc::new(RecordingMailer::default())))
    }

    /// A service over `invitations` that hands its invitation mails to
    /// `mailer`, or that knows nobody to mail through.
    fn build_service_with_mailer(
        invitations: Arc<StatefulInvitationRepo>,
        mailer: Option<Arc<RecordingMailer>>,
    ) -> StandardTeamService {
        let mailer = mailer.map(|mailer| mailer as Arc<dyn InvitationMailer>);
        StandardTeamService::new(
            Arc::new(MemTeamRepo::default()),
            invitations.members.clone(),
            invitations,
            Arc::new(MemTenantRepo::default()),
            Arc::new(NoopBilling),
            Arc::new(EventBus::with_default_capacity()),
            Some(b"test-key-32-bytes-long-xxxxxxxxxx".to_vec().into()),
            None,
            None,
        )
        .with_invitation_mailer(mailer)
    }

    /// aa ITEM-182: a revoked Admin keeps no manager rights. The revoked
    /// row still names the Admin role, so a check on role alone passes it.
    #[tokio::test]
    async fn a_revoked_admin_cannot_manage_the_team() {
        let invitations = Arc::new(StatefulInvitationRepo::default());
        let svc = build_service_with_invitations(invitations.clone());
        let team = svc
            .provision_team(cmd(TenantTier::Business))
            .await
            .expect("provision must succeed");
        let issued = svc
            .invite_member(InviteMemberCommand {
                team_id: team.id,
                invitee_email: "admin@example.com".to_string(),
                invited_by_user_id: "user-1".to_string(),
            })
            .await
            .expect("invite must succeed");
        svc.accept_invitation(AcceptInvitationCommand {
            token: token_of(&svc, &issued),
            authenticated_email: "admin@example.com".to_string(),
            authenticated_email_verified: true,
            authenticated_user_id: "user-2".to_string(),
        })
        .await
        .expect("accept must succeed");
        svc.update_role(
            team.id,
            "user-2".to_string(),
            MembershipRole::Admin,
            "user-1".to_string(),
        )
        .await
        .expect("promote must succeed");
        let pending = svc
            .invite_member(InviteMemberCommand {
                team_id: team.id,
                invitee_email: "pending@example.com".to_string(),
                invited_by_user_id: "user-2".to_string(),
            })
            .await
            .expect("an active admin invites");
        svc.revoke_membership(team.id, "user-2".to_string(), "user-1".to_string())
            .await
            .expect("revoke must succeed");

        let cancelled = svc
            .cancel_invitation(pending.invitation_id, "user-2".to_string())
            .await;
        assert!(
            matches!(cancelled, Err(TeamServiceError::Unauthorized)),
            "a revoked admin cancelled an invitation: {cancelled:?}"
        );
        let invited = svc
            .invite_member(InviteMemberCommand {
                team_id: team.id,
                invitee_email: "other@example.com".to_string(),
                invited_by_user_id: "user-2".to_string(),
            })
            .await;
        assert!(
            matches!(invited, Err(TeamServiceError::Unauthorized)),
            "a revoked admin invited a member"
        );
        let role_changed = svc
            .update_role(
                team.id,
                "user-2".to_string(),
                MembershipRole::Admin,
                "user-2".to_string(),
            )
            .await;
        assert!(
            matches!(role_changed, Err(TeamServiceError::Unauthorized)),
            "a revoked admin changed a role: {role_changed:?}"
        );
        let removed = svc
            .revoke_membership(team.id, "user-2".to_string(), "user-2".to_string())
            .await;
        assert!(
            matches!(removed, Err(TeamServiceError::Unauthorized)),
            "a revoked admin revoked a membership: {removed:?}"
        );
        let still_pending = invitations
            .items
            .lock()
            .unwrap()
            .iter()
            .any(|i| i.id == pending.invitation_id && i.status == InvitationStatus::Pending);
        assert!(still_pending, "the invitation is no longer pending");
    }

    /// An invitation has one outcome. Whoever comes second, after both have
    /// read it as pending, is refused, and nothing follows from it.
    #[tokio::test]
    async fn of_an_invitation_accepted_and_cancelled_at_once_only_the_first_counts() {
        let invitations = Arc::new(StatefulInvitationRepo::default());
        let svc = build_service_with_invitations(invitations.clone());
        let team = svc
            .provision_team(cmd(TenantTier::Business))
            .await
            .expect("provision must succeed");
        let invite = |email: &str| InviteMemberCommand {
            team_id: team.id,
            invitee_email: email.to_string(),
            invited_by_user_id: "user-1".to_string(),
        };

        let issued = svc.invite_member(invite("one@example.com")).await.unwrap();
        *invitations.meanwhile.lock().unwrap() = Some(InvitationStatus::Cancelled);
        let accepted = svc
            .accept_invitation(AcceptInvitationCommand {
                token: token_of(&svc, &issued),
                authenticated_email: "one@example.com".to_string(),
                authenticated_email_verified: true,
                authenticated_user_id: "user-2".to_string(),
            })
            .await;
        assert!(
            matches!(accepted, Err(TeamServiceError::InvitationNotPending)),
            "{accepted:?}"
        );
        let members = invitations.members.find_by_team(&team.id).await.unwrap();
        assert!(members.iter().all(|member| member.user_id != "user-2"));

        let issued = svc.invite_member(invite("two@example.com")).await.unwrap();
        *invitations.meanwhile.lock().unwrap() = Some(InvitationStatus::Accepted);
        let cancelled = svc
            .cancel_invitation(issued.invitation_id, "user-1".to_string())
            .await;
        assert!(
            matches!(cancelled, Err(TeamServiceError::InvitationNotPending)),
            "{cancelled:?}"
        );
    }

    /// The invitation keeps the digest of the token it issued, never the
    /// token, and the kept value presented as a token accepts nothing.
    #[tokio::test]
    async fn invitation_keeps_a_digest_that_cannot_accept_it() {
        let invitations = Arc::new(StatefulInvitationRepo::default());
        let svc = build_service_with_invitations(invitations.clone());
        let team = svc
            .provision_team(cmd(TenantTier::Business))
            .await
            .expect("provision must succeed");
        let issued = svc
            .invite_member(InviteMemberCommand {
                team_id: team.id,
                invitee_email: "newbie@example.com".to_string(),
                invited_by_user_id: "user-1".to_string(),
            })
            .await
            .expect("invite must succeed");

        let kept = invitations.items.lock().unwrap()[0].token_hash.clone();
        assert_eq!(kept, InvitationTokenDigest::of(&token_of(&svc, &issued)));
        assert_ne!(kept.as_str(), token_of(&svc, &issued).expose());

        let with_kept_value = svc
            .accept_invitation(AcceptInvitationCommand {
                token: kept.as_str().into(),
                authenticated_email: "newbie@example.com".to_string(),
                authenticated_email_verified: true,
                authenticated_user_id: "user-2".to_string(),
            })
            .await;
        assert!(
            matches!(with_kept_value, Err(TeamServiceError::InvalidInvitation)),
            "the kept digest was taken as the token: {with_kept_value:?}"
        );

        svc.accept_invitation(AcceptInvitationCommand {
            token: token_of(&svc, &issued),
            authenticated_email: "newbie@example.com".to_string(),
            authenticated_email_verified: true,
            authenticated_user_id: "user-2".to_string(),
        })
        .await
        .expect("the token in the link accepts the invitation");
    }

    /// A service, its team with user-1 as owner, the mails it handed over and
    /// the invitations it stored.
    type TeamThatMails = (
        StandardTeamService,
        Team,
        Arc<RecordingMailer>,
        Arc<StatefulInvitationRepo>,
    );

    async fn team_that_mails() -> TeamThatMails {
        let invitations = Arc::new(StatefulInvitationRepo::default());
        let mailer = Arc::new(RecordingMailer::default());
        let svc = build_service_with_mailer(invitations.clone(), Some(mailer.clone()));
        let team = svc
            .provision_team(cmd(TenantTier::Business))
            .await
            .expect("provision must succeed");
        (svc, team, mailer, invitations)
    }

    fn invite(team: &Team, email: &str, by: &str) -> InviteMemberCommand {
        InviteMemberCommand {
            team_id: team.id,
            invitee_email: email.to_string(),
            invited_by_user_id: by.to_string(),
        }
    }

    fn accept_as(token: SensitiveString, email: &str, user: &str) -> AcceptInvitationCommand {
        AcceptInvitationCommand {
            token,
            authenticated_email: email.to_string(),
            authenticated_email_verified: true,
            authenticated_user_id: user.to_string(),
        }
    }

    /// ADR-111 §Invitation Flow: the token goes to the invitee's mail and to
    /// nobody else. One mail goes to the invited address, with the token that
    /// accepts the invitation, and the inviter's answer holds no token.
    #[tokio::test]
    async fn an_invitation_is_mailed_to_the_invitee_and_the_inviter_gets_no_token() {
        let (svc, team, mailer, _invitations) = team_that_mails().await;
        let issued = svc
            .invite_member(invite(&team, "Newbie@Example.com", "user-1"))
            .await
            .expect("invite must succeed");

        let mails = mailer.mails.lock().unwrap().clone();
        assert_eq!(mails.len(), 1, "one mail for one invitation");
        let mail = &mails[0];
        assert_eq!(mail.invitee_email, "newbie@example.com");
        assert_eq!(mail.team_name, "Acme");
        assert_eq!(mail.invitation_id, issued.invitation_id);
        assert_eq!(mail.expires_at, issued.expires_at);
        assert_eq!(mail.sent_by_user_id, "user-1");
        let answer = format!("{issued:?}");
        assert!(
            !answer.contains(mail.token.expose()),
            "the inviter's answer holds the token: {answer}"
        );

        svc.accept_invitation(accept_as(
            mail.token.clone(),
            "newbie@example.com",
            "user-2",
        ))
        .await
        .expect("the mailed token accepts the invitation");
    }

    /// A node that knows nobody to mail through invites nobody: the invitation
    /// is refused before anything is stored.
    #[tokio::test]
    async fn an_invitation_nobody_can_mail_is_refused_and_not_stored() {
        let invitations = Arc::new(StatefulInvitationRepo::default());
        let svc = build_service_with_mailer(invitations.clone(), None);
        let team = svc
            .provision_team(cmd(TenantTier::Business))
            .await
            .expect("provision must succeed");

        let refused = svc
            .invite_member(invite(&team, "newbie@example.com", "user-1"))
            .await;
        assert!(
            matches!(refused, Err(TeamServiceError::InvitationsNotConfigured)),
            "{refused:?}"
        );
        assert!(invitations.items.lock().unwrap().is_empty());
    }

    /// A mail that could not be sent is told to the inviter. The invitation
    /// stays pending, and sending it again delivers the token it had.
    #[tokio::test]
    async fn an_invitation_whose_mail_fails_stays_pending_and_is_sent_again() {
        use std::sync::atomic::Ordering;
        let (svc, team, mailer, invitations) = team_that_mails().await;
        mailer.fails.store(true, Ordering::SeqCst);

        let unsent = svc
            .invite_member(invite(&team, "newbie@example.com", "user-1"))
            .await;
        assert!(
            matches!(unsent, Err(TeamServiceError::InvitationNotSent { .. })),
            "{unsent:?}"
        );
        let pending = invitations.items.lock().unwrap().clone();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].status == InvitationStatus::Pending);

        mailer.fails.store(false, Ordering::SeqCst);
        let resent = svc
            .resend_invitation(pending[0].id, "user-1".to_string())
            .await
            .expect("a pending invitation is sent again");
        assert_eq!(resent.invitation_id, pending[0].id);
        let mails = mailer.mails.lock().unwrap().clone();
        assert_eq!(mails.len(), 1);
        svc.accept_invitation(accept_as(
            mails[0].token.clone(),
            "newbie@example.com",
            "user-2",
        ))
        .await
        .expect("the token sent again accepts the invitation");
    }

    /// DEC-111 clause 7, owner actions: an Owner or Admin sends a pending
    /// invitation again, with the token it had. A Member does not, and one
    /// that is accepted, expired or unknown is not sent again.
    #[tokio::test]
    async fn only_a_manager_resends_and_only_a_pending_invitation() {
        let (svc, team, mailer, invitations) = team_that_mails().await;
        let issued = svc
            .invite_member(invite(&team, "newbie@example.com", "user-1"))
            .await
            .expect("invite must succeed");
        let other = svc
            .invite_member(invite(&team, "member@example.com", "user-1"))
            .await
            .expect("invite must succeed");
        svc.accept_invitation(accept_as(
            token_of(&svc, &other),
            "member@example.com",
            "user-2",
        ))
        .await
        .expect("accept must succeed");
        mailer.mails.lock().unwrap().clear();

        let by_a_member = svc
            .resend_invitation(issued.invitation_id, "user-2".to_string())
            .await;
        assert!(
            matches!(by_a_member, Err(TeamServiceError::Unauthorized)),
            "{by_a_member:?}"
        );
        let accepted = svc
            .resend_invitation(other.invitation_id, "user-1".to_string())
            .await;
        assert!(
            matches!(accepted, Err(TeamServiceError::InvitationNotPending)),
            "{accepted:?}"
        );
        assert!(mailer.mails.lock().unwrap().is_empty());

        svc.resend_invitation(issued.invitation_id, "user-1".to_string())
            .await
            .expect("the owner sends a pending invitation again");
        let mails = mailer.mails.lock().unwrap().clone();
        assert_eq!(mails.len(), 1);
        assert_eq!(mails[0].invitee_email, "newbie@example.com");
        assert_eq!(mails[0].token, token_of(&svc, &issued));

        for invitation in invitations.items.lock().unwrap().iter_mut() {
            invitation.expires_at = Utc::now() - Duration::hours(1);
        }
        let expired = svc
            .resend_invitation(issued.invitation_id, "user-1".to_string())
            .await;
        assert!(
            matches!(expired, Err(TeamServiceError::InvitationExpired)),
            "{expired:?}"
        );
        let unknown = svc
            .resend_invitation(TeamInvitationId::new(), "user-1".to_string())
            .await;
        assert!(
            matches!(unknown, Err(TeamServiceError::NotFound(_))),
            "{unknown:?}"
        );
        assert_eq!(mailer.mails.lock().unwrap().len(), 1);
    }

    /// A team's pending invitations are listed for its Owner and its Admins,
    /// who manage them. A Member, a former Admin and a stranger are refused.
    #[tokio::test]
    async fn the_pending_invitations_are_listed_for_a_manager_only() {
        let (svc, team, _mailer, _invitations) = team_that_mails().await;
        for (email, user) in [
            ("admin@example.com", "user-2"),
            ("member@example.com", "user-3"),
            ("former@example.com", "user-4"),
        ] {
            let issued = svc
                .invite_member(invite(&team, email, "user-1"))
                .await
                .expect("invite must succeed");
            svc.accept_invitation(accept_as(token_of(&svc, &issued), email, user))
                .await
                .expect("accept must succeed");
        }
        for admin in ["user-2", "user-4"] {
            svc.update_role(
                team.id,
                admin.to_string(),
                MembershipRole::Admin,
                "user-1".to_string(),
            )
            .await
            .expect("the owner makes a member an admin");
        }
        svc.revoke_membership(team.id, "user-4".to_string(), "user-1".to_string())
            .await
            .expect("the owner removes an admin");
        svc.invite_member(invite(&team, "newbie@example.com", "user-1"))
            .await
            .expect("invite must succeed");

        for manager in ["user-1", "user-2"] {
            let listed: Vec<String> = svc
                .list_pending_invitations(team.id, manager)
                .await
                .expect("a manager lists the invitations")
                .into_iter()
                .map(|invitation| invitation.invitee_email)
                .collect();
            assert_eq!(listed, ["newbie@example.com"], "listed for {manager}");
        }
        for other in ["user-3", "user-4", "stranger"] {
            let refused = svc.list_pending_invitations(team.id, other).await;
            assert!(
                matches!(refused, Err(TeamServiceError::Unauthorized)),
                "{other} was answered {refused:?}"
            );
        }
    }

    /// DEC-111 clause 7: an invitation is accepted only by the person it was
    /// mailed to. Somebody else who holds the token, signed in with a verified
    /// address of their own, is refused, and the invitation stays pending for
    /// its invitee.
    #[tokio::test]
    async fn an_acceptance_from_another_email_is_refused() {
        let (svc, team, mailer, invitations) = team_that_mails().await;
        svc.invite_member(invite(&team, "invitee@example.com", "user-1"))
            .await
            .expect("invite must succeed");
        let token = mailer.mails.lock().unwrap()[0].token.clone();

        let by_another = svc
            .accept_invitation(accept_as(token.clone(), "other@example.com", "user-3"))
            .await;
        assert!(
            matches!(by_another, Err(TeamServiceError::InvalidInvitation)),
            "{by_another:?}"
        );
        let members = invitations.members.find_by_team(&team.id).await.unwrap();
        assert!(members.iter().all(|member| member.user_id != "user-3"));

        svc.accept_invitation(accept_as(token, "invitee@example.com", "user-2"))
            .await
            .expect("the invitee still accepts");
    }

    /// DEC-111 clause 7, owner actions: a cancelled invitation is over. Its
    /// token accepts nothing afterwards.
    #[tokio::test]
    async fn a_cancelled_invitation_accepts_nothing() {
        let (svc, team, mailer, invitations) = team_that_mails().await;
        let issued = svc
            .invite_member(invite(&team, "invitee@example.com", "user-1"))
            .await
            .expect("invite must succeed");
        let token = mailer.mails.lock().unwrap()[0].token.clone();

        svc.cancel_invitation(issued.invitation_id, "user-1".to_string())
            .await
            .expect("the owner cancels a pending invitation");
        let cancelled = invitations
            .items
            .lock()
            .unwrap()
            .iter()
            .any(|i| i.id == issued.invitation_id && i.status == InvitationStatus::Cancelled);
        assert!(cancelled, "the invitation is not cancelled");

        let late = svc
            .accept_invitation(accept_as(token, "invitee@example.com", "user-2"))
            .await;
        assert!(
            matches!(late, Err(TeamServiceError::InvitationNotPending)),
            "{late:?}"
        );
    }

    /// DEC-111 clause 7, owner actions: a kicked member is no longer active,
    /// and the Owner is not kicked.
    #[tokio::test]
    async fn a_member_is_kicked_and_the_owner_is_not() {
        let (svc, team, _mailer, invitations) = team_that_mails().await;
        let issued = svc
            .invite_member(invite(&team, "member@example.com", "user-1"))
            .await
            .expect("invite must succeed");
        svc.accept_invitation(accept_as(
            token_of(&svc, &issued),
            "member@example.com",
            "user-2",
        ))
        .await
        .expect("accept must succeed");
        let members = &invitations.members;

        svc.revoke_membership(team.id, "user-2".to_string(), "user-1".to_string())
            .await
            .expect("the owner kicks a member");
        let active = members.is_active_member("user-2", &team.id).await;
        assert!(!active.unwrap());

        let owner_kicked = svc
            .revoke_membership(team.id, "user-1".to_string(), "user-1".to_string())
            .await;
        assert!(
            matches!(owner_kicked, Err(TeamServiceError::OwnerRoleImmutable)),
            "{owner_kicked:?}"
        );
        let active = members.is_active_member("user-1", &team.id).await;
        assert!(active.unwrap());
    }

    /// DEC-111 clause 7, owner actions: a member is switched between Admin
    /// and Member. Nobody is made Owner that way, and the Owner is not
    /// switched: ownership moves only by a transfer of its own.
    #[tokio::test]
    async fn a_member_is_switched_between_admin_and_member_and_never_to_owner() {
        let (svc, team, _mailer, invitations) = team_that_mails().await;
        let issued = svc
            .invite_member(invite(&team, "member@example.com", "user-1"))
            .await
            .expect("invite must succeed");
        svc.accept_invitation(accept_as(
            token_of(&svc, &issued),
            "member@example.com",
            "user-2",
        ))
        .await
        .expect("accept must succeed");
        let role_of = |user: &str| {
            let members = invitations.members.items.lock().unwrap();
            let member = members.iter().find(|m| m.user_id == user);
            member.map(|m| m.role)
        };
        assert_eq!(role_of("user-2"), Some(MembershipRole::Member));

        for role in [MembershipRole::Admin, MembershipRole::Member] {
            svc.update_role(team.id, "user-2".to_string(), role, "user-1".to_string())
                .await
                .expect("the owner switches a member's role");
            assert_eq!(role_of("user-2"), Some(role));
        }

        let made_owner = svc
            .update_role(
                team.id,
                "user-2".to_string(),
                MembershipRole::Owner,
                "user-1".to_string(),
            )
            .await;
        assert!(
            matches!(made_owner, Err(TeamServiceError::OwnerRoleImmutable)),
            "{made_owner:?}"
        );
        let owner_switched = svc
            .update_role(
                team.id,
                "user-1".to_string(),
                MembershipRole::Admin,
                "user-1".to_string(),
            )
            .await;
        assert!(
            matches!(owner_switched, Err(TeamServiceError::OwnerRoleImmutable)),
            "{owner_switched:?}"
        );
        assert_eq!(role_of("user-1"), Some(MembershipRole::Owner));
        assert_eq!(role_of("user-2"), Some(MembershipRole::Member));
    }
}

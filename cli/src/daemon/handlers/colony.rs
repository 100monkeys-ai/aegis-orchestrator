// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Colony management handlers (ADR-111 Phase 2).
//!
//! The Colony surface is the product entry point for team tenants: CRUD over
//! `Team`, invitation lifecycle, membership management, role updates, SAML
//! configuration, and subscription summaries. All handlers delegate the
//! tenancy logic to [`TeamService`]
//! and resolve the active tenant from request extensions populated by
//! [`tenant_context_middleware`](aegis_orchestrator_core::presentation::tenant_middleware::tenant_context_middleware).
//!
//! Endpoint map:
//!
//! | Method | Path | Auth |
//! | --- | --- | --- |
//! | `GET` | `/v1/colony/access` | Bearer JWT |
//! | `GET` | `/v1/colony/teams` | Bearer JWT |
//! | `POST` | `/v1/colony/teams` | Bearer JWT |
//! | `DELETE` | `/v1/colony/teams/:team_id` | Bearer JWT (Owner) |
//! | `GET` | `/v1/colony/members` | Bearer JWT (team member; former members to Owner/Admin only) |
//! | `POST` | `/v1/colony/invitations` | Bearer JWT (Owner/Admin) |
//! | `GET` | `/v1/colony/invitations` | Bearer JWT (team member) |
//! | `DELETE` | `/v1/colony/invitations/:id` | Bearer JWT (Owner/Admin) |
//! | `POST` | `/v1/colony/invitations/:id/resend` | Bearer JWT (Owner/Admin) |
//! | `POST` | `/v1/colony/invitations/:token/accept` | Bearer JWT |
//! | `DELETE` | `/v1/colony/members/:user_id` | Bearer JWT (Owner/Admin) |
//! | `PUT` | `/v1/colony/roles` | Bearer JWT (Owner/Admin) |
//! | `GET` | `/v1/colony/saml` | Bearer JWT (Owner, Enterprise) |
//! | `PUT` | `/v1/colony/saml` | Bearer JWT (Owner, Enterprise) |
//! | `GET` | `/v1/colony/subscription` | Bearer JWT |

use std::str::FromStr;
use std::sync::Arc;

use axum::extract::{Extension, Path, Request, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use uuid::Uuid;

use aegis_orchestrator_core::application::team_service::InvitationIssued;
use aegis_orchestrator_core::application::team_service::{
    AcceptInvitationCommand, InviteMemberCommand, ProvisionTeamCommand, TeamService,
    TeamServiceError,
};
use aegis_orchestrator_core::domain::billing::{SubscriptionStatus, TenantSubscription};
use aegis_orchestrator_core::domain::iam::UserIdentity;
use aegis_orchestrator_core::domain::team::{
    InvitationStatus, MembershipRepository, MembershipRole, MembershipStatus, Team, TeamId,
    TeamInvitationId, TeamSlug,
};
use aegis_orchestrator_core::domain::tenancy::{TenantKind, TenantTier};
use aegis_orchestrator_core::infrastructure::iam::keycloak_admin_client::{
    KeycloakAdminClient, KeycloakAdminError, SamlIdpConfig,
};

use crate::daemon::handlers::resolved_tenant;
use crate::daemon::state::AppState;

// ── Request / Response types ──────────────────────────────────────────────────

#[derive(Debug, serde::Deserialize)]
pub(crate) struct CreateTeamRequest {
    pub display_name: String,
    pub tier: String,
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct InviteRequest {
    pub invitee_email: String,
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct UpdateRoleRequest {
    pub user_id: String,
    pub role: String,
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct SamlConfigRequest {
    pub entity_id: String,
    pub sso_url: String,
    pub certificate: String,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct TeamSummary {
    pub id: String,
    pub slug: String,
    pub display_name: String,
    pub tier: String,
    pub tenant_id: String,
    pub role: String,
    pub status: String,
    pub member_count: u32,
    /// Why nobody can act in the team, and since when; `null` while it is
    /// active. `status` is the caller's membership, not the team's.
    pub suspension: Option<TeamSuspension>,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct TeamSuspension {
    pub reason: &'static str,
    pub since: String,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct TeamCreated {
    pub id: String,
    pub slug: String,
    pub display_name: String,
    pub tier: String,
    pub tenant_id: String,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct MemberView {
    pub user_id: String,
    pub email: Option<String>,
    pub name: Option<String>,
    pub role: String,
    pub status: String,
    pub joined_at: i64,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct InvitationView {
    pub id: String,
    pub team_id: String,
    pub invitee_email: String,
    pub status: String,
    pub expires_at: String,
    pub created_at: String,
    pub invited_by: String,
}

/// What an inviter is answered. It holds no token: the token goes to the
/// invitee's mail alone (ADR-111 §Invitation Flow).
#[derive(Debug, serde::Serialize)]
pub(crate) struct InvitationIssuedView {
    pub id: String,
    pub team_id: String,
    pub invitee_email: String,
    pub expires_at: String,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct SubscriptionResponse {
    /// `{ended_on, closes_on}` of a team nothing pays for: it is suspended on
    /// `closes_on` (ADR-111, Update `a-plan-ends-2026-12-23`, E2).
    pub plan_end: Option<serde_json::Value>,
    pub tier: String,
    pub members_used: u32,
    pub members_limit: u32,
    pub seat_count: Option<u32>,
    /// The team has no plan because its owner's payment is due.
    pub owner_payment_due: bool,
    pub status: Option<String>,
    pub current_period_end: Option<String>,
    pub is_team: bool,
    /// The plan the platform gave the team, `{tier, until, ends_soon}`, while
    /// it holds (ADR-111, Update `plan-by-hand-2026-12-23`, G6).
    pub given_plan: Option<serde_json::Value>,
    /// A team's tier from what is paid for it, given plan aside.
    pub paid_tier: Option<String>,
}

// ── Small helpers ─────────────────────────────────────────────────────────────

fn parse_tier(s: &str) -> Result<TenantTier, String> {
    match s.to_ascii_lowercase().as_str() {
        "pro" => Ok(TenantTier::Pro),
        "business" => Ok(TenantTier::Business),
        "enterprise" => Ok(TenantTier::Enterprise),
        other => Err(format!("unsupported tier: {other}")),
    }
}

fn tier_str(t: &TenantTier) -> &'static str {
    match t {
        TenantTier::Free => "free",
        TenantTier::Pro => "pro",
        TenantTier::Business => "business",
        TenantTier::Enterprise => "enterprise",
        TenantTier::System => "system",
    }
}

fn team_service(state: &AppState) -> Result<Arc<dyn TeamService>, Box<axum::response::Response>> {
    state.team_service.clone().ok_or_else(|| {
        Box::new(
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "error": "teams_not_configured",
                    "message": "Team tenancy is not configured on this node",
                })),
            )
                .into_response(),
        )
    })
}

fn unauthenticated() -> axum::response::Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(serde_json::json!({"error": "Authentication required"})),
    )
        .into_response()
}

fn map_service_error(err: TeamServiceError) -> axum::response::Response {
    let (status, code): (StatusCode, &str) = match &err {
        TeamServiceError::Unauthorized => (StatusCode::FORBIDDEN, "forbidden"),
        TeamServiceError::TierNotPermitted(_) => (StatusCode::FORBIDDEN, "tier_not_permitted"),
        TeamServiceError::PersonalTierTooLow { .. } => {
            (StatusCode::PAYMENT_REQUIRED, "personal_tier_too_low")
        }
        TeamServiceError::SeatCapReached { .. } => (StatusCode::CONFLICT, "seat_cap_reached"),
        TeamServiceError::NotFound(_) => (StatusCode::NOT_FOUND, "not_found"),
        TeamServiceError::InvalidInvitation => (StatusCode::BAD_REQUEST, "invalid_invitation"),
        TeamServiceError::EmailNotVerified => (StatusCode::FORBIDDEN, "email_not_verified"),
        TeamServiceError::InvitationExpired => (StatusCode::GONE, "invitation_expired"),
        TeamServiceError::InvitationNotPending => (StatusCode::CONFLICT, "invitation_not_pending"),
        TeamServiceError::OwnerRoleImmutable => (StatusCode::BAD_REQUEST, "owner_role_immutable"),
        TeamServiceError::InvalidCommand(_) => (StatusCode::BAD_REQUEST, "invalid_command"),
        TeamServiceError::Domain(_) => (StatusCode::BAD_REQUEST, "domain_invariant"),
        TeamServiceError::InvitationsNotConfigured => (
            StatusCode::SERVICE_UNAVAILABLE,
            "invitations_not_configured",
        ),
        TeamServiceError::InvitationNotSent { .. } => {
            (StatusCode::BAD_GATEWAY, "invitation_not_sent")
        }
        TeamServiceError::Repository(_) | TeamServiceError::Billing(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "internal")
        }
    };
    (
        status,
        Json(serde_json::json!({
            "error": code,
            "message": err.to_string(),
        })),
    )
        .into_response()
}

fn parse_team_id(s: &str) -> Result<TeamId, Box<axum::response::Response>> {
    match Uuid::parse_str(s) {
        Ok(u) => Ok(TeamId(u)),
        Err(_) => Err(Box::new(
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_team_id"})),
            )
                .into_response(),
        )),
    }
}

fn parse_invitation_id(s: &str) -> Result<TeamInvitationId, Box<axum::response::Response>> {
    match Uuid::parse_str(s) {
        Ok(u) => Ok(TeamInvitationId(u)),
        Err(_) => Err(Box::new(
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_invitation_id"})),
            )
                .into_response(),
        )),
    }
}

/// Resolve the team the caller is operating in. Requires the
/// `tenant_context_middleware` to have switched the tenant to a `t-{uuid}`
/// slug via the `X-Tenant-Id` header — which by construction verified the
/// caller's Active membership.
///
/// Returns `Ok(Some(team))` when the active tenant is a team tenant,
/// `Ok(None)` when the caller is operating in their personal tenant, and
/// `Err(response)` on infrastructure failure.
async fn resolve_active_team(
    state: &AppState,
    tenant_kind: TenantKind,
    tenant_slug: &str,
) -> Result<Option<Team>, Box<axum::response::Response>> {
    if tenant_kind != TenantKind::Team {
        return Ok(None);
    }
    let team_repo = state.team_repo.clone().ok_or_else(|| {
        Box::new(
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": "teams_not_configured"})),
            )
                .into_response(),
        )
    })?;
    let slug = TeamSlug::parse(tenant_slug).map_err(|e| {
        Box::new(
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_team_slug", "message": e})),
            )
                .into_response(),
        )
    })?;
    match team_repo.find_by_slug(&slug).await {
        Ok(Some(t)) => Ok(Some(t)),
        Ok(None) => Err(Box::new(
            (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "team_not_found"})),
            )
                .into_response(),
        )),
        Err(e) => Err(Box::new(
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": e.to_string()})),
            )
                .into_response(),
        )),
    }
}

/// Look up the caller's role within the given team.
/// Whether a member may read or replace the team realm's SAML identity
/// provider: its active Owner only, as the endpoint map says. The provider
/// decides who signs in to `team-{slug}`, which ADR-111 does not give an
/// Admin (aegis-architecture ITEM-331).
fn may_configure_saml(role: MembershipRole, status: MembershipStatus) -> bool {
    role == MembershipRole::Owner && status == MembershipStatus::Active
}

async fn caller_role(
    state: &AppState,
    team_id: TeamId,
    user_id: &str,
) -> Result<Option<(MembershipRole, MembershipStatus)>, Box<axum::response::Response>> {
    let repo = state.membership_repo.clone().ok_or_else(|| {
        Box::new(
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": "teams_not_configured"})),
            )
                .into_response(),
        )
    })?;
    let members = repo.find_by_team(&team_id).await.map_err(|e| {
        Box::new(
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": e.to_string()})),
            )
                .into_response(),
        )
    })?;
    Ok(members
        .into_iter()
        .find(|m| m.user_id == user_id)
        .map(|m| (m.role, m.status)))
}

// ── Handlers ──────────────────────────────────────────────────────────────────

/// `GET /v1/colony/access` — the workspace this request acts in, by name:
/// `{"tenant_id": ...}`. Whether the caller may act in the team they name in
/// `X-Tenant-Id` is the tenant middleware's decision, made before this
/// handler: 403 for a team they are no active member of, 402 for a suspended
/// one, 500 when it cannot be read.
pub(crate) async fn workspace_access(
    identity: Option<Extension<UserIdentity>>,
    request: Request,
) -> axum::response::Response {
    let Some(Extension(identity)) = identity else {
        return unauthenticated();
    };
    let tenant = resolved_tenant(&request, Some(&identity));
    (
        StatusCode::OK,
        Json(serde_json::json!({"tenant_id": tenant.as_str()})),
    )
        .into_response()
}

/// `team` as the list of the caller's teams shows it, with their membership
/// `m` and its active members.
fn team_summary(
    team: &Team,
    m: &aegis_orchestrator_core::domain::team::Membership,
    member_count: u32,
) -> TeamSummary {
    TeamSummary {
        id: team.id.to_string(),
        slug: team.slug.as_str().to_string(),
        display_name: team.display_name.clone(),
        tier: tier_str(&team.tier).to_string(),
        tenant_id: team.tenant_id.as_str().to_string(),
        role: m.role.as_str().to_string(),
        status: m.status.as_str().to_string(),
        member_count,
        suspension: team.suspended_since().map(|since| TeamSuspension {
            reason: aegis_orchestrator_core::domain::team::SUSPENSION_REASON,
            since: since.to_rfc3339(),
        }),
    }
}

/// `GET /v1/colony/teams` — list teams the caller belongs to.
pub(crate) async fn list_teams(
    State(state): State<Arc<AppState>>,
    identity: Option<Extension<UserIdentity>>,
) -> axum::response::Response {
    let Some(Extension(identity)) = identity else {
        return unauthenticated();
    };
    let svc = match team_service(&state) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let memberships = match svc.list_memberships_for_user(&identity.sub).await {
        Ok(m) => m,
        Err(e) => return map_service_error(e),
    };
    let team_repo = match state.team_repo.clone() {
        Some(r) => r,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": "teams_not_configured"})),
            )
                .into_response()
        }
    };
    let membership_repo = match state.membership_repo.clone() {
        Some(r) => r,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": "teams_not_configured"})),
            )
                .into_response()
        }
    };
    let mut out: Vec<TeamSummary> = Vec::new();
    for m in memberships {
        if m.status != MembershipStatus::Active {
            continue;
        }
        let team = match team_repo.find_by_id(&m.team_id).await {
            Ok(Some(t)) => t,
            Ok(None) => continue,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": e.to_string()})),
                )
                    .into_response()
            }
        };
        let count = membership_repo.count_active(&team.id).await.unwrap_or(0);
        out.push(team_summary(&team, &m, count));
    }
    let count = out.len();
    (
        StatusCode::OK,
        Json(serde_json::json!({"teams": out, "count": count})),
    )
        .into_response()
}

/// `POST /v1/colony/teams` — create a new team.
pub(crate) async fn create_team(
    State(state): State<Arc<AppState>>,
    identity: Option<Extension<UserIdentity>>,
    Json(payload): Json<CreateTeamRequest>,
) -> axum::response::Response {
    let Some(Extension(identity)) = identity else {
        return unauthenticated();
    };
    let owner_email = match identity.email.clone() {
        Some(e) => e,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "missing_email",
                    "message": "Owner email is required to provision a Stripe customer",
                })),
            )
                .into_response()
        }
    };
    let tier = match parse_tier(&payload.tier) {
        Ok(t) => t,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_tier", "message": e})),
            )
                .into_response()
        }
    };
    let svc = match team_service(&state) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let team = match svc
        .provision_team(ProvisionTeamCommand {
            display_name: payload.display_name,
            owner_user_id: identity.sub.clone(),
            owner_email,
            tier,
        })
        .await
    {
        Ok(t) => t,
        Err(e) => return map_service_error(e),
    };

    // Enterprise tier: also materialize the dedicated Keycloak realm. For
    // Pro/Business we defer group creation until the first invite (the group
    // is cheap and idempotent there).
    if matches!(team.tier, TenantTier::Enterprise) {
        if let Some(kc) = state.keycloak_admin.clone() {
            if let Err(e) = kc.create_team_realm(team.slug.as_str()).await {
                tracing::warn!(
                    error = %e,
                    team_id = %team.id,
                    "Failed to create team realm in Keycloak; team provisioned anyway",
                );
            }
        }
    }

    let view = TeamCreated {
        id: team.id.to_string(),
        slug: team.slug.as_str().to_string(),
        display_name: team.display_name.clone(),
        tier: tier_str(&team.tier).to_string(),
        tenant_id: team.tenant_id.as_str().to_string(),
    };
    (StatusCode::CREATED, Json(serde_json::json!({"team": view}))).into_response()
}

/// `DELETE /v1/colony/teams/:team_id` — owner-only team deletion.
pub(crate) async fn delete_team(
    State(state): State<Arc<AppState>>,
    identity: Option<Extension<UserIdentity>>,
    Path(team_id_str): Path<String>,
) -> axum::response::Response {
    let Some(Extension(identity)) = identity else {
        return unauthenticated();
    };
    let team_id = match parse_team_id(&team_id_str) {
        Ok(t) => t,
        Err(r) => return *r,
    };
    let team_repo = match state.team_repo.clone() {
        Some(r) => r,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": "teams_not_configured"})),
            )
                .into_response()
        }
    };
    let team = match team_repo.find_by_id(&team_id).await {
        Ok(Some(t)) => t,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "not_found"})),
            )
                .into_response()
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": e.to_string()})),
            )
                .into_response()
        }
    };
    if team.owner_user_id != identity.sub {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": "owner_only"})),
        )
            .into_response();
    }
    // DEC-111 clause 8 (aegis-architecture ITEM-12): the delete below revokes
    // the team's edges; the streams this process holds drop at once (one a
    // relay holds ends at its next re-check, ADR-117 §C).
    let team_edges: Vec<_> = match state.edge_api.as_ref() {
        Some(api) => api
            .edge_repo
            .list_by_tenant(&team.tenant_id)
            .await
            .map(|edges| edges.into_iter().map(|e| e.node_id).collect())
            .unwrap_or_default(),
        None => Vec::new(),
    };
    // The delete also owes the end of the team's billing: Stripe is told
    // after it, until it answers, so Stripe cannot fail a deletion (DEC-111
    // clause 1).
    if let Err(e) = team_repo.delete(&team_id).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()})),
        )
            .into_response();
    }
    if let Some(api) = state.edge_api.as_ref() {
        for node_id in &team_edges {
            api.connection_registry.evict(node_id);
        }
    }
    // Tear down the Keycloak realm for Enterprise teams. For Pro/Business
    // remove the group.
    if let Some(kc) = state.keycloak_admin.clone() {
        match team.tier {
            TenantTier::Enterprise => {
                let realm = format!("team-{}", team.slug.as_str());
                if let Err(e) = kc.delete_realm(&realm).await {
                    tracing::warn!(error = %e, realm, "Failed to delete team realm");
                }
            }
            _ => {
                if let Ok(Some(group_id)) = kc
                    .find_group_by_name("zaru-consumer", team.slug.as_str())
                    .await
                {
                    if let Err(e) = kc.delete_group("zaru-consumer", &group_id).await {
                        tracing::warn!(error = %e, "Failed to delete team group");
                    }
                }
            }
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

/// `GET /v1/colony/members` — list members of the active team tenant.
pub(crate) async fn list_members(
    State(state): State<Arc<AppState>>,
    identity: Option<Extension<UserIdentity>>,
    request: Request,
) -> axum::response::Response {
    let Some(Extension(identity)) = identity else {
        return unauthenticated();
    };
    let tenant_id = resolved_tenant(&request, Some(&identity));
    let kind = team_kind_for(&tenant_id);
    let team = match resolve_active_team(&state, kind, tenant_id.as_str()).await {
        Ok(Some(t)) => t,
        Ok(None) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "team_context_required",
                    "message": "Send X-Tenant-Id: t-{uuid} to list team members",
                })),
            )
                .into_response()
        }
        Err(r) => return *r,
    };

    let repo = match state.membership_repo.clone() {
        Some(r) => r,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": "teams_not_configured"})),
            )
                .into_response()
        }
    };
    members_answer(
        repo.as_ref(),
        state.keycloak_admin.as_deref(),
        &team,
        &identity.sub,
    )
    .await
}

/// What `caller` is answered when they ask for the members of `team`. Only an
/// active member may ask. They are answered the active members; an owner or
/// admin, who manages the members, is also answered the former ones, each
/// with its status.
async fn members_answer(
    repo: &dyn MembershipRepository,
    kc: Option<&KeycloakAdminClient>,
    team: &Team,
    caller: &str,
) -> axum::response::Response {
    let mut members = match repo.find_by_team(&team.id).await {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": e.to_string()})),
            )
                .into_response()
        }
    };
    let Some(role) = members
        .iter()
        .find(|m| m.user_id == caller && m.status == MembershipStatus::Active)
        .map(|m| m.role)
    else {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": "not_a_member"})),
        )
            .into_response();
    };
    if !role.can_manage_membership() {
        members.retain(|m| m.status == MembershipStatus::Active);
    }

    // Enrich with email/name from Keycloak where available.
    let realm = match team.tier {
        TenantTier::Enterprise => format!("team-{}", team.slug.as_str()),
        _ => "zaru-consumer".to_string(),
    };

    let mut out = Vec::with_capacity(members.len());
    for m in members {
        let (email, name) = if let Some(kc) = kc {
            match kc.get_user(&realm, &m.user_id).await {
                Ok(Some(u)) => {
                    let name = match (&u.first_name, &u.last_name) {
                        (Some(f), Some(l)) => Some(format!("{f} {l}")),
                        (Some(f), None) => Some(f.clone()),
                        (None, Some(l)) => Some(l.clone()),
                        (None, None) => None,
                    };
                    (u.email, name)
                }
                _ => (None, None),
            }
        } else {
            (None, None)
        };
        out.push(MemberView {
            user_id: m.user_id.clone(),
            email,
            name,
            role: m.role.as_str().to_string(),
            status: m.status.as_str().to_string(),
            joined_at: m.joined_at.timestamp_millis(),
        });
    }
    let count = out.len();
    (
        StatusCode::OK,
        Json(serde_json::json!({"members": out, "count": count})),
    )
        .into_response()
}

/// `POST /v1/colony/invitations` — owner/admin issues a new invitation.
pub(crate) async fn create_invitation(
    State(state): State<Arc<AppState>>,
    identity: Option<Extension<UserIdentity>>,
    request: Request,
) -> axum::response::Response {
    let Some(Extension(identity)) = identity else {
        return unauthenticated();
    };
    let tenant_id = resolved_tenant(&request, Some(&identity));
    let kind = team_kind_for(&tenant_id);

    // Body extraction (since we took Request for extension access).
    let (parts, body) = request.into_parts();
    let _ = parts;
    let bytes = match axum::body::to_bytes(body, 1 << 16).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": e.to_string()})),
            )
                .into_response()
        }
    };
    let payload: InviteRequest = match serde_json::from_slice(&bytes) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_body", "message": e.to_string()})),
            )
                .into_response()
        }
    };

    let team = match resolve_active_team(&state, kind, tenant_id.as_str()).await {
        Ok(Some(t)) => t,
        Ok(None) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "team_context_required"})),
            )
                .into_response()
        }
        Err(r) => return *r,
    };

    let svc = match team_service(&state) {
        Ok(s) => s,
        Err(r) => return *r,
    };

    let issued = match svc
        .invite_member(InviteMemberCommand {
            team_id: team.id,
            invitee_email: payload.invitee_email.clone(),
            invited_by_user_id: identity.sub.clone(),
        })
        .await
    {
        Ok(i) => i,
        Err(e) => return map_service_error(e),
    };

    // Materialize the Keycloak user + group membership now so that when the
    // invitee logs in they are already routed to the correct realm/group.
    if let Some(kc) = state.keycloak_admin.clone() {
        if let Err(e) = materialize_invitee(&kc, team.tier, team.slug.as_str(), &issued).await {
            tracing::warn!(
                error = %e,
                team_id = %team.id,
                "Failed to materialize Keycloak user for invite; invitation stands",
            );
        }
    }

    (
        StatusCode::CREATED,
        Json(serde_json::json!({"invitation": view_of_issued(issued)})),
    )
        .into_response()
}

/// What the inviter is answered: the invitation, without its token.
fn view_of_issued(issued: InvitationIssued) -> InvitationIssuedView {
    InvitationIssuedView {
        id: issued.invitation_id.to_string(),
        team_id: issued.team_id.to_string(),
        invitee_email: issued.invitee_email,
        expires_at: issued.expires_at.to_rfc3339(),
    }
}

/// `GET /v1/colony/invitations` — list pending invitations for the active team.
pub(crate) async fn list_invitations(
    State(state): State<Arc<AppState>>,
    identity: Option<Extension<UserIdentity>>,
    request: Request,
) -> axum::response::Response {
    let Some(Extension(identity)) = identity else {
        return unauthenticated();
    };
    let tenant_id = resolved_tenant(&request, Some(&identity));
    let kind = team_kind_for(&tenant_id);
    let team = match resolve_active_team(&state, kind, tenant_id.as_str()).await {
        Ok(Some(t)) => t,
        Ok(None) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "team_context_required"})),
            )
                .into_response()
        }
        Err(r) => return *r,
    };

    // Gate: must be a member.
    match caller_role(&state, team.id, &identity.sub).await {
        Ok(Some((_, MembershipStatus::Active))) => {}
        Ok(_) => {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({"error": "not_a_member"})),
            )
                .into_response()
        }
        Err(r) => return *r,
    }

    let svc = match team_service(&state) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let pending = match svc.list_pending_invitations(team.id).await {
        Ok(v) => v,
        Err(e) => return map_service_error(e),
    };
    let invitations: Vec<InvitationView> = pending
        .into_iter()
        .filter(|i| i.status == InvitationStatus::Pending)
        .map(|i| InvitationView {
            id: i.id.to_string(),
            team_id: i.team_id.to_string(),
            invitee_email: i.invitee_email,
            status: i.status.as_str().to_string(),
            expires_at: i.expires_at.to_rfc3339(),
            created_at: i.created_at.to_rfc3339(),
            invited_by: i.invited_by,
        })
        .collect();

    let count = invitations.len();
    (
        StatusCode::OK,
        Json(serde_json::json!({"invitations": invitations, "count": count})),
    )
        .into_response()
}

/// `DELETE /v1/colony/invitations/:id` — cancel a pending invitation.
pub(crate) async fn cancel_invitation(
    State(state): State<Arc<AppState>>,
    identity: Option<Extension<UserIdentity>>,
    Path(invitation_id_str): Path<String>,
) -> axum::response::Response {
    let Some(Extension(identity)) = identity else {
        return unauthenticated();
    };
    let invitation_id = match parse_invitation_id(&invitation_id_str) {
        Ok(i) => i,
        Err(r) => return *r,
    };
    let svc = match team_service(&state) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    match svc
        .cancel_invitation(invitation_id, identity.sub.clone())
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => map_service_error(e),
    }
}

/// `POST /v1/colony/invitations/:id/resend` — mail a pending invitation
/// again. The answer holds the invitation and no token.
pub(crate) async fn resend_invitation(
    State(state): State<Arc<AppState>>,
    identity: Option<Extension<UserIdentity>>,
    Path(invitation_id_str): Path<String>,
) -> axum::response::Response {
    let Some(Extension(identity)) = identity else {
        return unauthenticated();
    };
    let invitation_id = match parse_invitation_id(&invitation_id_str) {
        Ok(i) => i,
        Err(r) => return *r,
    };
    let svc = match team_service(&state) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let issued = match svc
        .resend_invitation(invitation_id, identity.sub.clone())
        .await
    {
        Ok(i) => i,
        Err(e) => return map_service_error(e),
    };

    // As on the first send: the invitee's Keycloak user, should the first
    // attempt not have made it.
    if let (Some(kc), Some(teams)) = (state.keycloak_admin.clone(), state.team_repo.clone()) {
        match teams.find_by_id(&issued.team_id).await {
            Ok(Some(team)) => {
                let made = materialize_invitee(&kc, team.tier, team.slug.as_str(), &issued).await;
                if let Err(e) = made {
                    tracing::warn!(
                        error = %e,
                        team_id = %team.id,
                        "Failed to materialize Keycloak user for a resent invite; invitation stands",
                    );
                }
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    team_id = %issued.team_id,
                    "The team of a resent invitation could not be read; invitation stands",
                );
            }
        }
    }

    (
        StatusCode::OK,
        Json(serde_json::json!({"invitation": view_of_issued(issued)})),
    )
        .into_response()
}

/// Make sure the invitee has a Keycloak user, and for a Business team put
/// it in the team's group. No user attribute is written and the invitation
/// token is not sent; Keycloak has no use for either.
pub(crate) async fn materialize_invitee(
    kc: &KeycloakAdminClient,
    tier: TenantTier,
    team_slug: &str,
    issued: &InvitationIssued,
) -> Result<String, KeycloakAdminError> {
    kc.invite_team_user(tier, team_slug, &issued.invitee_email)
        .await
}

/// `POST /v1/colony/invitations/:token/accept` — invitee accepts. Does NOT
/// require `X-Tenant-Id`; the target tenant is derived from the token.
pub(crate) async fn accept_invitation(
    State(state): State<Arc<AppState>>,
    identity: Option<Extension<UserIdentity>>,
    Path(token): Path<String>,
) -> axum::response::Response {
    let Some(Extension(identity)) = identity else {
        return unauthenticated();
    };
    let Some(email) = identity.email.clone() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "missing_email",
                "message": "Authenticated caller must have a verified email to accept an invitation",
            })),
        )
            .into_response();
    };
    let svc = match team_service(&state) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let membership = match svc
        .accept_invitation(AcceptInvitationCommand {
            token: token.into(),
            authenticated_email: email,
            authenticated_email_verified: identity.email_verified,
            authenticated_user_id: identity.sub.clone(),
        })
        .await
    {
        Ok(m) => m,
        Err(e) => return map_service_error(e),
    };
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "team_id": membership.team_id.to_string(),
            "user_id": membership.user_id,
            "role": membership.role.as_str(),
            "status": membership.status.as_str(),
        })),
    )
        .into_response()
}

/// `DELETE /v1/colony/members/:user_id` — revoke membership.
pub(crate) async fn remove_member(
    State(state): State<Arc<AppState>>,
    identity: Option<Extension<UserIdentity>>,
    Path(target_user_id): Path<String>,
    request: Request,
) -> axum::response::Response {
    let Some(Extension(identity)) = identity else {
        return unauthenticated();
    };
    let tenant_id = resolved_tenant(&request, Some(&identity));
    let kind = team_kind_for(&tenant_id);
    let team = match resolve_active_team(&state, kind, tenant_id.as_str()).await {
        Ok(Some(t)) => t,
        Ok(None) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "team_context_required"})),
            )
                .into_response()
        }
        Err(r) => return *r,
    };
    let svc = match team_service(&state) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    if let Err(e) = svc
        .revoke_membership(team.id, target_user_id.clone(), identity.sub.clone())
        .await
    {
        return map_service_error(e);
    }
    // Mirror to Keycloak: Pro/Business = remove from group; Enterprise = remove from realm.
    if let Some(kc) = state.keycloak_admin.clone() {
        match team.tier {
            TenantTier::Enterprise => {
                let realm = format!("team-{}", team.slug.as_str());
                if let Err(e) = kc.remove_user(&realm, &target_user_id).await {
                    tracing::warn!(error = %e, "Failed to remove user from team realm");
                }
            }
            _ => {
                if let Ok(Some(group_id)) = kc
                    .find_group_by_name("zaru-consumer", team.slug.as_str())
                    .await
                {
                    if let Err(e) = kc
                        .remove_user_from_group("zaru-consumer", &target_user_id, &group_id)
                        .await
                    {
                        tracing::warn!(error = %e, "Failed to detach user from team group");
                    }
                }
            }
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

/// `PUT /v1/colony/roles` — change a member's role.
pub(crate) async fn update_role(
    State(state): State<Arc<AppState>>,
    identity: Option<Extension<UserIdentity>>,
    request: Request,
) -> axum::response::Response {
    let Some(Extension(identity)) = identity else {
        return unauthenticated();
    };
    let tenant_id = resolved_tenant(&request, Some(&identity));
    let kind = team_kind_for(&tenant_id);

    let (_, body) = request.into_parts();
    let bytes = match axum::body::to_bytes(body, 1 << 16).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": e.to_string()})),
            )
                .into_response()
        }
    };
    let payload: UpdateRoleRequest = match serde_json::from_slice(&bytes) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_body", "message": e.to_string()})),
            )
                .into_response()
        }
    };

    let team = match resolve_active_team(&state, kind, tenant_id.as_str()).await {
        Ok(Some(t)) => t,
        Ok(None) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "team_context_required"})),
            )
                .into_response()
        }
        Err(r) => return *r,
    };

    let new_role = match MembershipRole::from_str(&payload.role) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_role", "message": e})),
            )
                .into_response()
        }
    };

    let svc = match team_service(&state) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    match svc
        .update_role(team.id, payload.user_id, new_role, identity.sub.clone())
        .await
    {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({"status": "updated"})),
        )
            .into_response(),
        Err(e) => map_service_error(e),
    }
}

/// `GET /v1/colony/saml` — fetch SAML IdP config (Enterprise only).
pub(crate) async fn get_saml_config(
    State(state): State<Arc<AppState>>,
    identity: Option<Extension<UserIdentity>>,
    request: Request,
) -> axum::response::Response {
    let Some(Extension(identity)) = identity else {
        return unauthenticated();
    };
    let tenant_id = resolved_tenant(&request, Some(&identity));
    let kind = team_kind_for(&tenant_id);
    let team = match resolve_active_team(&state, kind, tenant_id.as_str()).await {
        Ok(Some(t)) => t,
        Ok(None) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "team_context_required"})),
            )
                .into_response()
        }
        Err(r) => return *r,
    };
    if !matches!(team.tier, TenantTier::Enterprise) {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "enterprise_only",
                "message": "SAML federation is only available on Enterprise teams",
            })),
        )
            .into_response();
    }
    match caller_role(&state, team.id, &identity.sub).await {
        Ok(Some((role, status))) if may_configure_saml(role, status) => {}
        _ => {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({"error": "forbidden"})),
            )
                .into_response()
        }
    }
    let Some(kc) = state.keycloak_admin.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": "Keycloak admin not configured"})),
        )
            .into_response();
    };
    let realm = format!("team-{}", team.slug.as_str());
    match kc.get_idp_config(&realm).await {
        Ok(Some(cfg)) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "entity_id": cfg.entity_id,
                "sso_url": cfg.sso_url,
                "certificate": cfg.certificate,
            })),
        )
            .into_response(),
        Ok(None) => (StatusCode::OK, Json(serde_json::json!({"saml": null}))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

/// `PUT /v1/colony/saml` — configure SAML IdP (Enterprise only, owner/admin).
pub(crate) async fn set_saml_config(
    State(state): State<Arc<AppState>>,
    identity: Option<Extension<UserIdentity>>,
    request: Request,
) -> axum::response::Response {
    let Some(Extension(identity)) = identity else {
        return unauthenticated();
    };
    let tenant_id = resolved_tenant(&request, Some(&identity));
    let kind = team_kind_for(&tenant_id);
    let (_, body) = request.into_parts();
    let bytes = match axum::body::to_bytes(body, 1 << 16).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": e.to_string()})),
            )
                .into_response()
        }
    };
    let payload: SamlConfigRequest = match serde_json::from_slice(&bytes) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_body", "message": e.to_string()})),
            )
                .into_response()
        }
    };
    let team = match resolve_active_team(&state, kind, tenant_id.as_str()).await {
        Ok(Some(t)) => t,
        Ok(None) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "team_context_required"})),
            )
                .into_response()
        }
        Err(r) => return *r,
    };
    if !matches!(team.tier, TenantTier::Enterprise) {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": "enterprise_only"})),
        )
            .into_response();
    }
    match caller_role(&state, team.id, &identity.sub).await {
        Ok(Some((role, status))) if may_configure_saml(role, status) => {}
        _ => {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({"error": "forbidden"})),
            )
                .into_response()
        }
    }
    let Some(kc) = state.keycloak_admin.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": "Keycloak admin not configured"})),
        )
            .into_response();
    };
    let realm = format!("team-{}", team.slug.as_str());
    let cfg = SamlIdpConfig {
        entity_id: payload.entity_id,
        sso_url: payload.sso_url,
        certificate: payload.certificate,
    };
    match kc.set_idp_config(&realm, &cfg).await {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({"status": "configured"})),
        )
            .into_response(),
        Err(KeycloakAdminError::InvalidIdpConfig(message)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "invalid_saml_config", "message": message})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

/// `GET /v1/colony/subscription` — subscription summary for the active tenant.
///
/// For a team tenant: returns seat count, status, and the per-tier seat cap.
/// For a personal tenant: returns the caller's current tier and per-tier cap
/// (members_used is always 1 for solo tenants).
pub(crate) async fn get_subscription(
    State(state): State<Arc<AppState>>,
    identity: Option<Extension<UserIdentity>>,
    request: Request,
) -> axum::response::Response {
    let Some(Extension(identity)) = identity else {
        return unauthenticated();
    };
    let tenant_id = resolved_tenant(&request, Some(&identity));
    let kind = team_kind_for(&tenant_id);

    let Some(tenant_repo) = state.tenant_repo.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": "tenant repository not configured"})),
        )
            .into_response();
    };

    let tenant = match tenant_repo.find_by_slug(&tenant_id).await {
        Ok(Some(t)) => t,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "Tenant not found"})),
            )
                .into_response()
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": e.to_string()})),
            )
                .into_response()
        }
    };
    // Keep the repo probe as the tenant existence check; the tier is resolved
    // from the subscription row below (single source of truth).
    let _ = &tenant;

    // Resolve the tier from `tenant_subscriptions.tier` — there is no tier
    // column on the tenants row anymore. A missing/canceled subscription
    // collapses to Free.
    // A team's is the one its limits are held to, its owner's subscription
    // and a plan given by hand included (ADR-111).
    let team_tier = match (state.billing_repo.as_ref(), &state.person_tiers) {
        (Some(br), Some(tiers)) if kind == TenantKind::Team => {
            match aegis_orchestrator_core::application::tenant_quota::team_tier(
                tiers.as_ref(),
                br.as_ref(),
                &tenant_id,
            )
            .await
            {
                Ok(tier) => Some(tier),
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({"error": e.to_string()})),
                    )
                        .into_response()
                }
            }
        }
        _ => None,
    };
    let effective_tier: TenantTier = match (&team_tier, state.billing_repo.as_ref()) {
        (Some(tier), _) => tier.held(),
        (None, Some(br)) => match br.get_subscription(&tenant_id).await {
            Ok(Some(sub))
                if matches!(
                    sub.status,
                    aegis_orchestrator_core::domain::billing::SubscriptionStatus::Active
                        | aegis_orchestrator_core::domain::billing::SubscriptionStatus::Trialing
                ) =>
            {
                sub.tier
            }
            _ => TenantTier::Free,
        },
        (None, None) => TenantTier::Free,
    };

    let members_limit: u32 = match &effective_tier {
        TenantTier::Free => 1,
        TenantTier::Pro => 5,
        TenantTier::Business => 25,
        TenantTier::Enterprise | TenantTier::System => u32::MAX,
    };

    let mut payment_due = false;
    let (members_used, is_team) = if kind == TenantKind::Team {
        let team = match resolve_active_team(&state, kind, tenant_id.as_str()).await {
            Ok(Some(t)) => t,
            Ok(None) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({"error": "team_not_found"})),
                )
                    .into_response()
            }
            Err(r) => return *r,
        };
        let repo = match state.membership_repo.clone() {
            Some(r) => r,
            None => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({"error": "teams_not_configured"})),
                )
                    .into_response()
            }
        };
        let count = repo.count_active(&team.id).await.unwrap_or(0);
        if let (Ok(owner), Some(billing)) = (
            aegis_orchestrator_core::domain::tenant::TenantId::for_consumer_user(
                &team.owner_user_id,
            ),
            state.billing_repo.as_ref(),
        ) {
            match billing.get_subscription(&owner).await {
                Ok(sub) => payment_due = owner_payment_due(&effective_tier, sub.as_ref()),
                Err(e) => tracing::warn!(
                    error = %e,
                    team_id = %team.id,
                    "the owner's subscription could not be read; their team is not told of a payment due"
                ),
            }
        }
        (count, true)
    } else {
        (1, false)
    };

    let (seat_count, status, period_end) = match state.billing_repo.as_ref() {
        Some(br) => match br.get_subscription(&tenant_id).await {
            Ok(Some(sub)) => (
                Some(sub.seat_count),
                Some(sub.status.as_str().to_string()),
                sub.current_period_end.map(|t| t.to_rfc3339()),
            ),
            _ => (None, None, None),
        },
        None => (None, None, None),
    };

    // Once something pays again the notice is wrong, even before the daily
    // job has stored that the end is over.
    let plan_end = match &state.team_plan_ends {
        Some(ends) if is_team && !effective_tier.allows_colony() => {
            match ends.end_of(&tenant_id).await {
                Ok(end) => end
                    .filter(|end| end.paid_again_on.is_none())
                    .map(|end| end.told()),
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({"error": e.to_string()})),
                    )
                        .into_response()
                }
            }
        }
        _ => None,
    };

    let resp = SubscriptionResponse {
        plan_end,
        tier: tier_str(&effective_tier).to_string(),
        members_used,
        members_limit,
        seat_count,
        owner_payment_due: payment_due,
        status,
        current_period_end: period_end,
        is_team,
        given_plan: team_tier
            .as_ref()
            .and_then(|tier| tier.given.as_ref())
            .map(|plan| plan.for_the_team(chrono::Utc::now().date_naive())),
        paid_tier: team_tier.map(|tier| tier_str(&tier.paid).to_string()),
    };
    (StatusCode::OK, Json(serde_json::json!(resp))).into_response()
}

// ── helpers ────────────────────────────────────────────────────────────────────

/// Whether a team is without a plan because its owner's own subscription,
/// which gives the team its tier (ADR-111), is past due.
fn owner_payment_due(team_tier: &TenantTier, owner: Option<&TenantSubscription>) -> bool {
    !team_tier.allows_colony()
        && owner.is_some_and(|sub| {
            sub.status == SubscriptionStatus::PastDue && sub.tier.allows_colony()
        })
}

fn team_kind_for(tenant_id: &aegis_orchestrator_core::domain::tenant::TenantId) -> TenantKind {
    let s = tenant_id.as_str();
    if s == "aegis-system" {
        TenantKind::System
    } else if s == "zaru-consumer" || s.starts_with("u-") {
        TenantKind::Consumer
    } else if s.starts_with("t-") {
        TenantKind::Team
    } else {
        TenantKind::Enterprise
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::handlers::test_key_workspaces::{own, team_world, FORMER, MEMBER};
    use crate::daemon::handlers::test_support::consumer;
    use aegis_orchestrator_core::domain::tenant::TenantId;
    use aegis_orchestrator_core::presentation::tenant_middleware::{
        tenant_context_middleware, TenantMiddlewareState,
    };

    /// `GET /v1/colony/access` by `sub`, through the tenant middleware over
    /// `teams`, naming `team` in `X-Tenant-Id` when given.
    async fn access(
        teams: &TenantMiddlewareState,
        sub: &str,
        team: Option<&str>,
    ) -> (u16, serde_json::Value) {
        let identity = consumer(sub);
        let app = axum::Router::new()
            .route("/v1/colony/access", axum::routing::get(workspace_access))
            .layer(axum::middleware::from_fn_with_state(
                teams.clone(),
                tenant_context_middleware,
            ))
            .layer(axum::middleware::from_fn(
                move |mut request: Request, next: axum::middleware::Next| {
                    let identity = identity.clone();
                    async move {
                        request.extensions_mut().insert(identity);
                        next.run(request).await
                    }
                },
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let mut request = reqwest::Client::new().get(format!("http://{address}/v1/colony/access"));
        if let Some(team) = team {
            request = request.header("x-tenant-id", team);
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        let body = response.json().await.unwrap();
        server.abort();
        (status, body)
    }

    /// The workspace a request acts in is answered by name: a member's team,
    /// or the person's own when none is named. A team the person is not a
    /// member of and a suspended team are refused as on every route.
    #[tokio::test]
    async fn the_workspace_a_request_acts_in_is_answered_by_name() {
        let world = team_world();
        let platform = world.platform.tenant_id.as_str();

        let (status, body) = access(&world.teams, MEMBER, Some(platform)).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body, serde_json::json!({"tenant_id": platform}));

        let (status, body) = access(&world.teams, MEMBER, None).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body, serde_json::json!({"tenant_id": own(MEMBER).as_str()}));

        let (status, body) = access(&world.teams, FORMER, Some(platform)).await;
        assert_eq!(status, 403, "{body}");
        assert_eq!(body["error"], "not_a_team_member");

        let lapsed = world.lapsed.tenant_id.as_str();
        let (status, body) = access(&world.teams, MEMBER, Some(lapsed)).await;
        assert_eq!(status, 402, "{body}");
        assert_eq!(body["error"], "colony_suspended");
    }

    /// aegis-architecture ITEM-33: the list of a person's teams says which one
    /// is suspended, why, and since when.
    #[test]
    fn a_suspended_team_is_listed_with_why_and_since_when() {
        use aegis_orchestrator_core::domain::team::Membership;
        let mut team =
            Team::provision("Acme".into(), "user-1".into(), TenantTier::Business).unwrap();
        let member = Membership::new_active(team.id, "user-2".into(), MembershipRole::Member);
        let listed = serde_json::json!(team_summary(&team, &member, 2));
        assert_eq!(listed["suspension"], serde_json::Value::Null);

        team.suspend().unwrap();
        let listed = serde_json::json!(team_summary(&team, &member, 2));
        assert_eq!(
            listed["suspension"],
            serde_json::json!({
                "reason": "owner_subscription_below_business",
                "since": team.updated_at.to_rfc3339(),
            })
        );

        team.resume().unwrap();
        let listed = serde_json::json!(team_summary(&team, &member, 2));
        assert_eq!(listed["suspension"], serde_json::Value::Null);
    }

    /// The user ids Keycloak was asked for, in order.
    type AskedFor = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

    /// A loopback stand-in for the Keycloak admin API that knows every user
    /// by id, `{id}@example.test`, and records whom it was asked for.
    async fn keycloak_of_everybody() -> (KeycloakAdminClient, AskedFor) {
        use aegis_orchestrator_core::domain::secrets::SensitiveString;
        use aegis_orchestrator_core::infrastructure::iam::keycloak_admin_client::KeycloakAdminConfig;
        let asked = AskedFor::default();
        let record = asked.clone();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            let record = record.clone();
            async move {
                let Some((_, id)) = uri.path().split_once("/users/") else {
                    return Json(
                        serde_json::json!({"access_token": "admin-token", "expires_in": 300}),
                    );
                };
                record.lock().unwrap().push(id.to_string());
                Json(serde_json::json!({
                    "id": id,
                    "email": format!("{id}@example.test"),
                    "firstName": id,
                    "createdTimestamp": 0,
                }))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let kc = KeycloakAdminClient::new(KeycloakAdminConfig {
            host: format!("http://{addr}"),
            admin_username: "admin".to_string(),
            admin_password: SensitiveString::new("admin-password"),
        });
        (kc, asked)
    }

    /// The member list as `caller` reads it, of a team with the active
    /// `owner`, `admin` and `member` and the former `left` and `left-admin`:
    /// the status, the body, and whom Keycloak was asked for.
    async fn member_list_for(caller: &str) -> (u16, serde_json::Value, Vec<String>) {
        use crate::daemon::handlers::test_support::Memberships;
        use aegis_orchestrator_core::domain::team::Membership;
        let team = Team::provision("Acme".into(), "owner".into(), TenantTier::Business).unwrap();
        let active = |id: &str, role| Membership::new_active(team.id, id.into(), role);
        let former = |id: &str, role| Membership {
            status: MembershipStatus::Revoked,
            revoked_at: Some(chrono::Utc::now()),
            ..active(id, role)
        };
        let members = Memberships(vec![
            active("owner", MembershipRole::Owner),
            former("left", MembershipRole::Member),
            active("admin", MembershipRole::Admin),
            former("left-admin", MembershipRole::Admin),
            active("member", MembershipRole::Member),
        ]);
        let (kc, asked) = keycloak_of_everybody().await;
        let answer = members_answer(&members, Some(&kc), &team, caller).await;
        let status = answer.status().as_u16();
        let bytes = axum::body::to_bytes(answer.into_body(), 1 << 16)
            .await
            .unwrap();
        let asked = asked.lock().unwrap().clone();
        (status, serde_json::from_slice(&bytes).unwrap(), asked)
    }

    /// `(email, status)` of each member in an answered list.
    fn listed(body: &serde_json::Value) -> Vec<(&str, &str)> {
        body["members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (m["email"].as_str().unwrap(), m["status"].as_str().unwrap()))
            .collect()
    }

    /// aegis-architecture ITEM-626: a plain member's list holds the active
    /// members, its count is theirs, and nobody else is looked up for it.
    #[tokio::test]
    async fn a_plain_member_is_listed_the_active_members() {
        let (status, body, asked) = member_list_for("member").await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            listed(&body),
            [
                ("owner@example.test", "active"),
                ("admin@example.test", "active"),
                ("member@example.test", "active"),
            ]
        );
        assert_eq!(body["count"], 3);
        assert_eq!(asked, ["owner", "admin", "member"]);
    }

    /// aegis-architecture ITEM-626: who manages the members also reads the
    /// former ones, each with its status.
    #[tokio::test]
    async fn an_owner_and_an_admin_are_listed_the_former_members_too() {
        for caller in ["owner", "admin"] {
            let (status, body, _) = member_list_for(caller).await;
            assert_eq!(status, 200, "{caller}: {body}");
            assert_eq!(
                listed(&body),
                [
                    ("owner@example.test", "active"),
                    ("left@example.test", "revoked"),
                    ("admin@example.test", "active"),
                    ("left-admin@example.test", "revoked"),
                    ("member@example.test", "active"),
                ],
                "{caller}"
            );
            assert_eq!(body["count"], 5, "{caller}");
        }
    }

    /// A former member, whatever their role was, and a stranger are refused,
    /// and nobody is looked up for them.
    #[tokio::test]
    async fn the_member_list_is_refused_to_who_is_no_active_member() {
        for caller in ["left", "left-admin", "stranger"] {
            let (status, body, asked) = member_list_for(caller).await;
            assert_eq!(status, 403, "{caller}: {body}");
            assert_eq!(body, serde_json::json!({"error": "not_a_member"}));
            assert!(asked.is_empty(), "{caller}: {asked:?}");
        }
    }

    fn issued_view() -> InvitationIssuedView {
        InvitationIssuedView {
            id: "inv-1".to_string(),
            team_id: "team-1".to_string(),
            invitee_email: "invitee@example.com".to_string(),
            expires_at: "2026-09-28T00:00:00+00:00".to_string(),
        }
    }

    /// Every call the Keycloak stand-in has seen.
    type SeenCalls = std::sync::Arc<std::sync::Mutex<Vec<(String, String, String)>>>;

    /// A loopback stand-in for the Keycloak admin API: grants an admin token,
    /// answers the user search with one existing user or none, and records
    /// every call.
    async fn fake_keycloak(
        axum::extract::State((seen, existing_user)): axum::extract::State<(SeenCalls, bool)>,
        method: axum::http::Method,
        uri: axum::http::Uri,
        body: axum::body::Bytes,
    ) -> axum::response::Response {
        let path = uri.path().to_string();
        seen.lock().unwrap().push((
            method.to_string(),
            format!("{uri}"),
            String::from_utf8_lossy(&body).to_string(),
        ));
        if path.ends_with("/protocol/openid-connect/token") {
            Json(serde_json::json!({"access_token": "admin-token", "expires_in": 300}))
                .into_response()
        } else if method == axum::http::Method::GET && path.ends_with("/users") && existing_user {
            Json(serde_json::json!([{
                "id": "user-9",
                "email": "invitee@example.com",
                "createdTimestamp": 0
            }]))
            .into_response()
        } else if method == axum::http::Method::GET {
            Json(serde_json::json!([])).into_response()
        } else {
            (
                StatusCode::CREATED,
                [(axum::http::header::LOCATION, format!("{path}/user-1"))],
                "",
            )
                .into_response()
        }
    }

    /// Materialise an invitee against the fake Keycloak and return every call
    /// it received as (method, URI, body).
    async fn materialize_against_fake_keycloak(
        existing_user: bool,
    ) -> Vec<(String, String, String)> {
        use aegis_orchestrator_core::domain::secrets::SensitiveString;
        use aegis_orchestrator_core::infrastructure::iam::keycloak_admin_client::KeycloakAdminConfig;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = axum::Router::new()
            .fallback(fake_keycloak)
            .with_state((seen.clone(), existing_user));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let kc = KeycloakAdminClient::new(KeycloakAdminConfig {
            host: format!("http://{addr}"),
            admin_username: "admin".to_string(),
            admin_password: SensitiveString::new("admin-password"),
        });
        let issued = InvitationIssued {
            invitation_id: aegis_orchestrator_core::domain::team::TeamInvitationId::new(),
            team_id: aegis_orchestrator_core::domain::team::TeamId::new(),
            invitee_email: "invitee@example.com".to_string(),
            expires_at: chrono::Utc::now(),
        };

        materialize_invitee(&kc, TenantTier::Enterprise, "acme", &issued)
            .await
            .expect("the fake Keycloak accepts the invitee");

        let seen = seen.lock().unwrap().clone();
        seen
    }

    /// Keycloak is sent what it needs for the invitee (its email) and no
    /// attribute, whether the invitee's user is created or already exists. An
    /// existing user is not rewritten. The invitation token is not there to
    /// send: what a handler holds of an invitation has none.
    #[tokio::test]
    async fn an_invitees_keycloak_user_gets_its_email_and_no_attribute() {
        for existing_user in [false, true] {
            let seen = materialize_against_fake_keycloak(existing_user).await;
            let writes: Vec<_> = seen
                .iter()
                .filter(|(m, u, _)| {
                    (m == "POST" || m == "PUT") && u.starts_with("/admin/realms/team-acme/users")
                })
                .collect();
            if existing_user {
                assert!(
                    writes.is_empty(),
                    "an existing invitee's user was rewritten: {writes:?}"
                );
            } else {
                let (_, _, body) = writes
                    .first()
                    .unwrap_or_else(|| panic!("no POST of the invitee reached Keycloak: {seen:?}"));
                let body: serde_json::Value = serde_json::from_str(body).unwrap();
                assert_eq!(body["email"], "invitee@example.com");
                assert!(
                    body.get("attributes").is_none(),
                    "Keycloak was sent attributes for the invitee: {body}"
                );
            }
        }
    }

    /// What an inviter is answered by `POST /v1/colony/invitations` and by a
    /// resend: the invitation, and no token. The token goes to the invitee's
    /// mail alone (ADR-111 §Invitation Flow).
    #[test]
    fn the_answer_to_an_inviter_holds_no_token() {
        assert_eq!(
            serde_json::to_string(&issued_view()).unwrap(),
            r#"{"id":"inv-1","team_id":"team-1","invitee_email":"invitee@example.com","expires_at":"2026-09-28T00:00:00+00:00"}"#
        );
    }

    /// An invitation whose mail was not sent is a 502 that says to send it
    /// again, and not why the web client refused.
    #[tokio::test]
    async fn an_unsent_invitation_is_a_502_that_says_to_send_it_again() {
        let resp = map_service_error(TeamServiceError::InvitationNotSent {
            reason: "the web client answered 503".to_string(),
        });
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], "invitation_not_sent");
        let message = body["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("send it again") && !message.contains("503"),
            "{body}"
        );
    }

    /// A refusal for an unverified email is a 403 whose message tells the
    /// person to verify their address.
    #[tokio::test]
    async fn an_unverified_email_is_refused_with_a_message_to_verify_it() {
        let resp = map_service_error(TeamServiceError::EmailNotVerified);
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], "email_not_verified");
        let message = body["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("not verified") && message.contains("verify it"),
            "the refusal does not tell the person to verify their address: {body}"
        );
    }

    /// ADR-111: a team's tier is its owner's own subscription, so an owner's
    /// refused payment takes it to Free. A team with a plan all the same, or
    /// whose owner never paid for a team, is told nothing.
    #[test]
    fn a_team_hears_that_its_owners_payment_is_due_only_when_it_lost_its_plan() {
        use aegis_orchestrator_core::domain::billing::SubscriptionStatus::{
            self, Active, Canceled, PastDue,
        };
        use TenantTier::{Business, Enterprise, Free, Pro};
        let owners = |tier: TenantTier, status: SubscriptionStatus| TenantSubscription {
            tenant_id: TenantId::from_string("u-12345678").unwrap(),
            stripe_customer_id: "cus_1".to_string(),
            stripe_subscription_id: Some("sub_1".to_string()),
            tier,
            status,
            current_period_end: None,
            cancel_at_period_end: false,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            seat_count: 5,
            user_sub: None,
        };
        for (team, owner, due) in [
            (Free, Some(owners(Business, PastDue)), true),
            (Free, Some(owners(Enterprise, PastDue)), true),
            (Business, Some(owners(Business, PastDue)), false),
            (Free, Some(owners(Pro, PastDue)), false),
            (Free, Some(owners(Free, PastDue)), false),
            (Free, Some(owners(Business, Canceled)), false),
            (Business, Some(owners(Business, Active)), false),
            (Free, None, false),
        ] {
            assert_eq!(
                owner_payment_due(&team, owner.as_ref()),
                due,
                "a {team:?} team, owner {owner:?}"
            );
        }
    }

    #[test]
    fn parse_tier_accepts_known_tiers() {
        assert!(matches!(parse_tier("pro"), Ok(TenantTier::Pro)));
        assert!(matches!(parse_tier("business"), Ok(TenantTier::Business)));
        assert!(matches!(
            parse_tier("ENTERPRISE"),
            Ok(TenantTier::Enterprise)
        ));
    }

    #[test]
    fn parse_tier_rejects_free_and_system() {
        assert!(parse_tier("free").is_err());
        assert!(parse_tier("system").is_err());
    }

    #[test]
    fn team_kind_detection() {
        assert_eq!(
            team_kind_for(&TenantId::from_string("zaru-consumer").unwrap()),
            TenantKind::Consumer
        );
        assert_eq!(
            team_kind_for(&TenantId::from_string("aegis-system").unwrap()),
            TenantKind::System
        );
        assert_eq!(
            team_kind_for(&TenantId::from_string("u-12345678").unwrap()),
            TenantKind::Consumer
        );
        assert_eq!(
            team_kind_for(&TenantId::from_string("t-12345678").unwrap()),
            TenantKind::Team
        );
        assert_eq!(
            team_kind_for(&TenantId::from_string("acme-corp").unwrap()),
            TenantKind::Enterprise
        );
    }

    /// aegis-architecture ITEM-331: only the team's active Owner reads or
    /// replaces its SAML identity provider, as the endpoint map says; an
    /// Admin manages members and invitations, not who signs in to the realm.
    #[test]
    fn only_the_active_owner_configures_saml() {
        assert!(may_configure_saml(
            MembershipRole::Owner,
            MembershipStatus::Active
        ));
        assert!(!may_configure_saml(
            MembershipRole::Admin,
            MembershipStatus::Active
        ));
        assert!(!may_configure_saml(
            MembershipRole::Member,
            MembershipStatus::Active
        ));
        assert!(!may_configure_saml(
            MembershipRole::Owner,
            MembershipStatus::Revoked
        ));
    }

    /// aegis-architecture ITEM-331: both SAML handlers gate on
    /// [`may_configure_saml`], not on membership management.
    #[test]
    fn both_saml_handlers_gate_on_the_owner() {
        let src = include_str!("colony.rs");
        for handler in [
            "pub(crate) async fn get_saml_config(",
            "pub(crate) async fn set_saml_config(",
        ] {
            let start = src.find(handler).unwrap();
            let body = &src[start..];
            let end = body[1..]
                .find("pub(crate) async fn ")
                .map_or(body.len(), |e| e + 1);
            let body = &body[..end];
            assert!(
                body.contains("may_configure_saml(role, status)"),
                "{handler} must gate on may_configure_saml"
            );
            assert!(
                !body.contains("role.can_manage_membership()"),
                "{handler} must not admit every member manager"
            );
        }
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! TenantContext middleware (ADR-056, ADR-111 §Tenant-Context Header Extension)
//!
//! Extracts `TenantId` from validated `UserIdentity` and inserts it into
//! request extensions. Runs after `iam_auth_middleware`.
//!
//! # Tenant Resolution Order
//!
//! 1. **Operator override** — `X-Aegis-Tenant` on an admin `Operator`
//!    identity. The tenant exists and is active, or the request is refused.
//!    Audited via [`TenantEvent::AdminCrossTenantAccess`].
//! 2. **Service-account delegation** — `X-Tenant-Id` on a `ServiceAccount`
//!    identity (ADR-100).
//! 3. **Consumer team switch** — `X-Tenant-Id: t-{uuid}` on a `ConsumerUser`
//!    or `TenantUser` identity. The caller MUST have an Active membership on
//!    the target team. Audited via [`TeamEvent::TenantContextSwitched`].
//! 4. **JWT default** — derive from the validated identity's claims.
//!
//! Whichever step names it, a tenant that an operator suspended is refused
//! 403 `tenant_suspended` ([`tenant_refusal`]; ADR-073 §6), and a deleted one
//! 403 `tenant_deleted`.
//!
//! An `aegis_*` key with no stored role and no escalation acts in the
//! workspace stored for it (`api_keys.workspace_tenant_id`) in place of
//! step 4, its owner's membership checked on every call, and an
//! `X-Tenant-Id` naming any other workspace refused: [`key_workspace_tenant`]
//! (AEGIS ADR-111's entry of 2026-12-07). The routes a key reaches,
//! `/v1/seal/attest` and `/v1/seal/tools`, apply it themselves.

use crate::application::request_context_cache::{
    TeamAccess, TeamAccessCache, TeamSessionAccess, TeamSessionRefusal,
};
use crate::application::tenant_standing::{TenantRefusal, TenantStandings};
use std::sync::Arc;

use chrono::Utc;

use crate::domain::events::TenantEvent;
use crate::domain::iam::{IdentityKind, UserIdentity};
use crate::domain::repository::TenantRepository;
use crate::domain::team::{MembershipRepository, Team, TeamEvent, TeamRepository, TeamSlug};
use crate::domain::tenant::TenantId;
use crate::infrastructure::event_bus::EventBus;
use axum::{
    extract::{Request, State},
    http::{Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};

use crate::domain::team::TeamStatus;

/// State carried into [`tenant_context_middleware`] via
/// [`axum::middleware::from_fn_with_state`].
///
/// Holds the collaborators required to resolve a consumer/tenant user's
/// `X-Tenant-Id` header against the team membership table (ADR-111).
#[derive(Clone)]
pub struct TenantMiddlewareState {
    /// Resolves a `t-{uuid}` slug to a `Team` (and therefore a `TeamId`).
    /// `None` on a node with no team store: a consumer's team switch is
    /// refused, and a team's status counts as one that could not be read.
    pub team_repo: Option<Arc<dyn TeamRepository>>,
    /// Authorization primitive for the consumer team-switch branch.
    pub membership_repo: Option<Arc<dyn MembershipRepository>>,
    /// Event bus used to publish [`TenantEvent::AdminCrossTenantAccess`] and
    /// [`TeamEvent::TenantContextSwitched`] audit events.
    pub event_bus: Arc<EventBus>,
    /// The team lookups above, remembered briefly for the request path
    /// ([`crate::application::request_context_cache`]). One per process,
    /// shared by every router built from it.
    pub team_access: Arc<TeamAccessCache>,
    /// The registry every request's tenant has its status read in (ADR-073
    /// §6), and the tenant an administrator names in `X-Aegis-Tenant` is
    /// looked up in (ADR-056 §Admin Cross-Tenant Access). A node with none
    /// refuses the override, and its administrators act in their own tenant.
    pub tenant_repo: Option<Arc<dyn TenantRepository>>,
}

/// Derive the base [`TenantId`] from a [`UserIdentity`] — the JWT-default
/// branch of the resolution order.
///
/// Back-compat shim: the strict implementation lives in
/// [`crate::domain::iam::derive_tenant_id_strict`] which returns
/// `Result<TenantId, IamError>`. This wrapper fails closed onto
/// `TenantId::system()` instead of the historic
/// `unwrap_or_else(|_| TenantId::consumer())` footgun (ADR-097): a
/// `TenantUser` with a malformed `tenant_slug` is an authentication
/// failure, not a silent downgrade into the shared consumer tenant.
pub fn derive_tenant_id(identity: &UserIdentity) -> TenantId {
    match crate::domain::iam::derive_tenant_id_strict(identity) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(
                sub = %identity.sub,
                error = %e,
                "tenant slug rejected; failing closed onto TenantId::system()"
            );
            TenantId::system()
        }
    }
}

/// Paths exempt from tenant extraction (match the IAM exempt paths).
fn is_tenant_exempt(path: &str) -> bool {
    path == "/health"
        || path.starts_with("/v1/dispatch-gateway")
        || path.starts_with("/v1/seal/")
        || path.starts_with("/v1/webhooks/")
        || path.starts_with("/v1/edge/daemon-releases/self")
}

/// Where a person reads, closes and keeps their own account. It is open to
/// them while their own tenant is deleted: nobody else can restore it.
const OWN_ACCOUNT_PATH: &str = "/v1/account/closing";

/// JSON error body used for consumer-team-switch failures.
fn forbid(code: &'static str, message: &'static str) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({ "error": code, "message": message })),
    )
        .into_response()
}

/// Why the tenant an administrator names in `X-Aegis-Tenant` is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NamedTenantRefusal {
    /// The header is not a tenant slug.
    NotASlug,
    /// This node has no tenant registry to look it up in.
    NoRegistry,
    /// No such tenant, or it is not active.
    NotActive,
    /// The lookup failed.
    Unread,
}

impl IntoResponse for NamedTenantRefusal {
    fn into_response(self) -> Response {
        let (status, code, message) = match self {
            NamedTenantRefusal::NotASlug => (
                StatusCode::BAD_REQUEST,
                "invalid_tenant_slug",
                "X-Aegis-Tenant is not a tenant slug",
            ),
            NamedTenantRefusal::NoRegistry => (
                StatusCode::FORBIDDEN,
                "tenant_registry_unavailable",
                "X-Aegis-Tenant cannot be looked up on this node",
            ),
            NamedTenantRefusal::NotActive => (
                StatusCode::BAD_REQUEST,
                "unknown_or_inactive_tenant",
                "X-Aegis-Tenant names no active tenant",
            ),
            NamedTenantRefusal::Unread => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "tenant_lookup_failed",
                "The tenant could not be looked up. Try again.",
            ),
        };
        let body = Json(serde_json::json!({ "error": code, "message": message }));
        (status, body).into_response()
    }
}

/// The tenant an administrator names in `X-Aegis-Tenant` (ADR-056 §Admin
/// Cross-Tenant Access): one that exists and is active. Any other is refused,
/// never served in the administrator's own tenant: a result in another tenant
/// than the one asked for would be wrong without saying so. gRPC decides alike
/// ([`crate::presentation::grpc::auth_interceptor`]).
async fn named_tenant(
    state: &TenantMiddlewareState,
    named: &axum::http::HeaderValue,
) -> Result<TenantId, NamedTenantRefusal> {
    let target = named
        .to_str()
        .ok()
        .and_then(|slug| TenantId::from_realm_slug(slug).ok())
        .ok_or(NamedTenantRefusal::NotASlug)?;
    let Some(tenants) = state.tenant_repo.as_ref() else {
        tracing::warn!(target_tenant = %target, "a tenant was named on a node with no tenant registry");
        return Err(NamedTenantRefusal::NoRegistry);
    };
    match tenants.find_by_slug(&target).await {
        Ok(Some(tenant)) if tenant.is_active() => Ok(target),
        Ok(_) => Err(NamedTenantRefusal::NotActive),
        Err(e) => {
            tracing::error!(error = %e, target_tenant = %target, "the named tenant could not be read");
            Err(NamedTenantRefusal::Unread)
        }
    }
}

/// Why nothing may act in `tenant_id` now by its status in the tenant
/// registry (ADR-073 §6); `None` when it may, and on a node with no registry.
/// No path is open in a suspended tenant, billing included: an operator
/// closed it, and only an operator opens it. A team's own suspension, which
/// a payment ends, is another question (`colony_refusal`). A deleted tenant is
/// closed alike.
pub async fn tenant_refusal(
    state: &TenantMiddlewareState,
    tenant_id: &TenantId,
) -> Option<TenantRefusal> {
    let tenants = state.tenant_repo.clone()?;
    TenantStandings::new(tenants, state.team_access.clone())
        .refusal(tenant_id)
        .await
}

impl IntoResponse for TenantRefusal {
    fn into_response(self) -> Response {
        match self {
            TenantRefusal::Suspended => forbid(
                "tenant_suspended",
                crate::domain::tenancy::TENANT_SUSPENDED_MESSAGE,
            ),
            TenantRefusal::Deleted => forbid(
                "tenant_deleted",
                crate::domain::tenancy::TENANT_DELETED_MESSAGE,
            ),
            TenantRefusal::Unread => TeamSwitchRefusal::Internal.into_response(),
        }
    }
}

/// What the platform's own services still ask in a suspended or deleted
/// tenant: a run's record, and its cancel. The workflow worker brings the
/// tenant's runs to their end with these two.
fn brings_a_run_to_its_end(method: &Method, path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/v1/executions/") else {
        return false;
    };
    let run = if method == Method::GET {
        Some(rest)
    } else if method == Method::POST {
        rest.strip_suffix("/cancel")
    } else {
        None
    };
    run.is_some_and(|run| !run.is_empty() && !run.contains('/'))
}

/// The workflow worker's call when a schedule's time has come. It is let in
/// to a suspended workspace, where the schedule service starts nothing and
/// records the time as skipped (ADR-111, Update `a-plan-ends-2026-12-23`, E4).
fn tells_of_a_due_time(method: &Method, path: &str) -> bool {
    method == Method::POST
        && path
            .strip_prefix("/v1/internal/schedules/")
            .and_then(|rest| rest.strip_suffix("/fire"))
            .is_some_and(|schedule| !schedule.is_empty() && !schedule.contains('/'))
}

/// Recovery allowlist for suspended team tenants.
///
/// A suspended colony MUST remain reachable on a narrow set of paths so its
/// people can see that it is suspended, and its owner can restore a
/// Business-or-higher subscription. Everything else 402s.
fn suspension_allowlisted(method: &Method, path: &str) -> bool {
    // Billing endpoints (checkout, portal, subscription, seats, invoices)
    // must remain reachable so the owner can self-serve recovery.
    path.starts_with("/v1/billing/")
        // The caller's own teams, each with its suspension: the one page of
        // a suspended team (aegis-architecture ITEM-33).
        || (method == Method::GET && path == "/v1/colony/teams")
        // The team's webhook sources, each shown as paused with the reason
        // and the date (ADR-111, Update `a-plan-ends-2026-12-23`, E6).
        || (method == Method::GET && path == "/v1/webhook-sources")
}

/// Apply the ADR-111 colony suspension gate.
///
/// When the resolved tenant is a team colony whose status is `Suspended`,
/// reject the request with HTTP 402 Payment Required — unless the path is in
/// the recovery allowlist ([`suspension_allowlisted`]).
///
/// Returns `Some(response)` when the gate fired (caller must short-circuit).
/// Returns `None` when the request is allowed to proceed.
async fn suspension_gate(
    state: &TenantMiddlewareState,
    method: &Method,
    path: &str,
    tenant_id: &TenantId,
) -> Option<Response> {
    colony_refusal(state, method, path, tenant_id)
        .await
        .map(IntoResponse::into_response)
}

/// A suspended team colony a request may not act in (ADR-111): answered
/// 402 `colony_suspended` naming the team and its tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuspendedColony {
    team_id: crate::domain::team::TeamId,
    tenant_id: TenantId,
}

impl IntoResponse for SuspendedColony {
    fn into_response(self) -> Response {
        let body = serde_json::json!({
            "error": "colony_suspended",
            "team_id": self.team_id,
            "tenant_id": self.tenant_id,
            "reason": crate::domain::team::SUSPENSION_REASON,
            "remediation": "Team owner must restore a Business or Enterprise subscription."
        });
        (StatusCode::PAYMENT_REQUIRED, Json(body)).into_response()
    }
}

/// Why a request may not act in a team colony now (ADR-111).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColonyRefusal {
    /// The colony is suspended.
    Suspended(SuspendedColony),
    /// The colony's status could not be read: answered 500, never as if the
    /// colony were active.
    Unread,
}

impl IntoResponse for ColonyRefusal {
    fn into_response(self) -> Response {
        match self {
            ColonyRefusal::Suspended(colony) => colony.into_response(),
            ColonyRefusal::Unread => TeamSwitchRefusal::Internal.into_response(),
        }
    }
}

/// Why a request to `method` `path` outside the recovery allowlist may not
/// act in the team colony `tenant_id`; `None` when it may.
pub(crate) async fn colony_refusal(
    state: &TenantMiddlewareState,
    method: &Method,
    path: &str,
    tenant_id: &TenantId,
) -> Option<ColonyRefusal> {
    if !tenant_id.is_team() {
        return None;
    }
    if suspension_allowlisted(method, path) {
        return None;
    }
    let status = match state.team_access.colony(tenant_id) {
        Some(status) => status,
        None => {
            let read_at = state.team_access.generation();
            // No team store on this node: no team's status can be read here.
            let Some(team_repo) = state.team_repo.as_ref() else {
                tracing::warn!(
                    tenant_id = %tenant_id,
                    "no team store to check team status for suspension gate"
                );
                return Some(ColonyRefusal::Unread);
            };
            match team_repo.find_by_tenant_id(tenant_id).await {
                Ok(team) => {
                    let status = team.map(|team| (team.id, team.status));
                    // Only an allowing answer is remembered (ADR-081, Update
                    // of 2026-12-13; DEC-81 clause 8).
                    if !matches!(status, Some((_, TeamStatus::Suspended))) {
                        state
                            .team_access
                            .remember_colony(tenant_id, status, read_at);
                    }
                    status
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        tenant_id = %tenant_id,
                        "failed to check team status for suspension gate"
                    );
                    return Some(ColonyRefusal::Unread);
                }
            }
        }
    };
    match status {
        Some((team_id, TeamStatus::Suspended)) => Some(ColonyRefusal::Suspended(SuspendedColony {
            team_id,
            tenant_id: tenant_id.clone(),
        })),
        // Active, or read and no team there (a deleted team's tenant, which
        // `tenant_refusal` closes): nothing is suspended.
        _ => None,
    }
}

/// Why a consumer's or tenant user's `X-Tenant-Id` team switch is refused
/// (ADR-111 §Tenant-Context Header Extension).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeamSwitchRefusal {
    /// The header is not a `t-{uuid}` team slug.
    NotATeam,
    /// No such team, the caller is not an Active member of it, or the team
    /// domain is not wired on this node. One answer for all three, so the
    /// refusal does not say whether the team exists.
    NotAMember,
    /// The team or membership lookup failed.
    Internal,
}

impl IntoResponse for TeamSwitchRefusal {
    fn into_response(self) -> Response {
        match self {
            TeamSwitchRefusal::NotATeam => forbid(
                "forbidden_tenant_switch",
                "Consumers may only switch tenant context to teams they belong to.",
            ),
            TeamSwitchRefusal::NotAMember => forbid(
                "not_a_team_member",
                "You are not an active member of this team.",
            ),
            TeamSwitchRefusal::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "internal" })),
            )
                .into_response(),
        }
    }
}

/// The ADR-111 consumer team switch: the tenant a consumer or tenant user
/// acts in when their request names `requested` in `X-Tenant-Id`. Only a
/// `t-{uuid}` team slug of a team the caller is an Active member of is
/// honoured; the switch is published as [`TeamEvent::TenantContextSwitched`]
/// from `base_tenant`. Anything else is refused, never served in the
/// caller's own tenant.
///
/// Read only through [`team_tenant`], which adds the colony
/// suspension gate.
async fn consumer_team_switch(
    state: &TenantMiddlewareState,
    identity: &UserIdentity,
    base_tenant: &TenantId,
    requested: &str,
    via: &str,
) -> Result<TenantId, TeamSwitchRefusal> {
    let team_slug = TeamSlug::parse(requested).map_err(|_| TeamSwitchRefusal::NotATeam)?;
    if let Some(access) = state.team_access.member(&identity.sub, team_slug.as_str()) {
        publish_switch(state, identity, base_tenant, &access, via);
        return Ok(access.tenant_id);
    }
    let read_at = state.team_access.generation();
    let (Some(team_repo), Some(membership_repo)) =
        (state.team_repo.as_ref(), state.membership_repo.as_ref())
    else {
        // Team domain not wired on this node: refuse rather than silently
        // fall back to the JWT tenant, which would hide the misconfiguration.
        return Err(TeamSwitchRefusal::NotAMember);
    };
    let team = match team_repo.find_by_slug(&team_slug).await {
        Ok(Some(team)) => team,
        // Don't leak existence.
        Ok(None) => return Err(TeamSwitchRefusal::NotAMember),
        Err(e) => {
            tracing::error!(error = %e, "team_repo.find_by_slug failed");
            return Err(TeamSwitchRefusal::Internal);
        }
    };
    match membership_repo
        .is_active_member(&identity.sub, &team.id)
        .await
    {
        Ok(true) => {
            let access = TeamAccess {
                team_id: team.id,
                tenant_id: team.tenant_id.clone(),
            };
            state.team_access.remember_member(
                &identity.sub,
                team_slug.as_str(),
                access.clone(),
                read_at,
            );
            publish_switch(state, identity, base_tenant, &access, via);
            Ok(access.tenant_id)
        }
        Ok(false) => Err(TeamSwitchRefusal::NotAMember),
        Err(e) => {
            tracing::error!(error = %e, "membership_repo.is_active_member failed");
            Err(TeamSwitchRefusal::Internal)
        }
    }
}

/// Log and audit a consumer's switch into `access`'s team, as every switch
/// is, remembered or read.
fn publish_switch(
    state: &TenantMiddlewareState,
    identity: &UserIdentity,
    base_tenant: &TenantId,
    access: &TeamAccess,
    via: &str,
) {
    tracing::info!(
        user_sub = %identity.sub,
        source_tenant = %base_tenant,
        target_tenant = %access.tenant_id,
        team_id = %access.team_id,
        "Consumer tenant-context switch"
    );
    state
        .event_bus
        .publish_team_event(TeamEvent::TenantContextSwitched {
            caller_user_id: identity.sub.clone(),
            from_tenant_id: base_tenant.clone(),
            to_tenant_id: access.tenant_id.clone(),
            via_header: via.to_string(),
            switched_at: Utc::now(),
        });
}

/// Why a consumer's or tenant user's request may not act in the team it
/// names in `X-Tenant-Id`: the switch or the colony refuses it. Answered as
/// the tenant middleware answers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeamTenantRefusal {
    /// The switch into the team is refused.
    Switch(TeamSwitchRefusal),
    /// The team's colony is suspended, or its status could not be read.
    Colony(ColonyRefusal),
    /// A call on an API key may not act where it asked to: the key's own
    /// workspace is the only one it acts in.
    Key(KeyWorkspaceRefusal),
}

impl IntoResponse for TeamTenantRefusal {
    fn into_response(self) -> Response {
        match self {
            TeamTenantRefusal::Switch(refusal) => refusal.into_response(),
            TeamTenantRefusal::Colony(refusal) => refusal.into_response(),
            TeamTenantRefusal::Key(refusal) => refusal.into_response(),
        }
    }
}

/// The tenant a consumer or tenant user acts in when their request to
/// `method` `path` names `requested` in `X-Tenant-Id`: the ADR-111 switch
/// into a team they are an Active member of, then the colony suspension
/// gate on that team (402 for a suspended colony outside the recovery
/// allowlist). `Err` is the answer the
/// request gets, never a fallback to the caller's own tenant.
///
/// The one decision for every route that honours the header: this
/// middleware, and `/v1/seal/attest` and `/v1/seal/tools`, which are exempt
/// from it and resolve the caller themselves. gRPC makes the same one by
/// [`grpc_team_tenant`].
pub async fn consumer_team_tenant(
    state: &TenantMiddlewareState,
    identity: &UserIdentity,
    base_tenant: &TenantId,
    requested: &str,
    method: &Method,
    path: &str,
) -> Result<TenantId, TeamTenantRefusal> {
    team_tenant(
        state,
        identity,
        base_tenant,
        requested,
        "X-Tenant-Id",
        method,
        path,
    )
    .await
}

/// [`consumer_team_tenant`] for a gRPC call of `grpc_method` naming
/// `requested` in its `x-aegis-tenant` metadata. No gRPC method is in the
/// recovery allowlist, so a suspended team is closed to every one.
pub async fn grpc_team_tenant(
    state: &TenantMiddlewareState,
    identity: &UserIdentity,
    requested: &str,
    grpc_method: &str,
) -> Result<TenantId, TeamTenantRefusal> {
    let base_tenant = derive_tenant_id(identity);
    team_tenant(
        state,
        identity,
        &base_tenant,
        requested,
        "x-aegis-tenant",
        &Method::POST,
        grpc_method,
    )
    .await
}

/// The one way a person's request enters a team: the switch, then the
/// suspension gate. `via` is what named the team, for the audit event.
async fn team_tenant(
    state: &TenantMiddlewareState,
    identity: &UserIdentity,
    base_tenant: &TenantId,
    requested: &str,
    via: &str,
    method: &Method,
    path: &str,
) -> Result<TenantId, TeamTenantRefusal> {
    let target_tenant = consumer_team_switch(state, identity, base_tenant, requested, via)
        .await
        .map_err(TeamTenantRefusal::Switch)?;
    if let Some(refusal) = colony_refusal(state, method, path, &target_tenant).await {
        return Err(TeamTenantRefusal::Colony(refusal));
    }
    Ok(target_tenant)
}

/// The route the colony suspension gate reads a SEAL session's call as: one
/// outside the recovery allowlist.
const SESSION_CALL_PATH: &str = "/v1/seal/invoke";

/// Why a SEAL session may not be attested in, or act in, the team colony
/// `tenant_id` now (ADR-111): the suspension gate's own answer for a route
/// outside the recovery allowlist, remembered and forgotten as the request
/// path's is. `None` for an active team and for a tenant that is no team.
///
/// Asked for every session in a team's tenant, with or without a person's
/// switch into it. An operator's session is the one exception, and its
/// callers make it: operators are who puts a suspended team right.
pub async fn session_colony_refusal(
    state: &TenantMiddlewareState,
    tenant_id: &TenantId,
) -> Option<ColonyRefusal> {
    colony_refusal(state, &Method::POST, SESSION_CALL_PATH, tenant_id).await
}

/// A colony's refusal as a session's call is answered it.
fn as_session_refusal(refusal: ColonyRefusal) -> TeamSessionRefusal {
    match refusal {
        ColonyRefusal::Suspended(_) => TeamSessionRefusal::Suspended,
        ColonyRefusal::Unread => TeamSessionRefusal::Unavailable,
    }
}

/// A call of a SEAL session attested into a team, read as the request path
/// reads the team switch (ADR-111; ADR-081, Update of 2026-12-13): the
/// person's active membership, then the colony suspension gate, each
/// remembered and forgotten as [`consumer_team_tenant`]'s are. Nothing is
/// audited here: the switch was, when the session was attested.
#[async_trait::async_trait]
impl TeamSessionAccess for TenantMiddlewareState {
    async fn session_refusal(
        &self,
        user_sub: &str,
        tenant_id: &TenantId,
    ) -> Option<TeamSessionRefusal> {
        // A team's slug is its tenant id (`TeamSlug::to_tenant_id`), so a
        // membership the switch remembered is found here by the tenant.
        if self
            .team_access
            .member(user_sub, tenant_id.as_str())
            .is_none()
        {
            let read_at = self.team_access.generation();
            let (Some(team_repo), Some(membership_repo)) =
                (self.team_repo.as_ref(), self.membership_repo.as_ref())
            else {
                return Some(TeamSessionRefusal::NotAMember);
            };
            let team = match team_repo.find_by_tenant_id(tenant_id).await {
                Ok(Some(team)) => team,
                Ok(None) => return Some(TeamSessionRefusal::NotAMember),
                Err(e) => {
                    tracing::error!(
                        error = %e,
                        tenant_id = %tenant_id,
                        "team_repo.find_by_tenant_id failed for a session's call"
                    );
                    return Some(TeamSessionRefusal::Unavailable);
                }
            };
            match membership_repo.is_active_member(user_sub, &team.id).await {
                Ok(true) => self.team_access.remember_member(
                    user_sub,
                    team.slug.as_str(),
                    TeamAccess {
                        team_id: team.id,
                        tenant_id: team.tenant_id.clone(),
                    },
                    read_at,
                ),
                Ok(false) => return Some(TeamSessionRefusal::NotAMember),
                Err(e) => {
                    tracing::error!(
                        error = %e,
                        tenant_id = %tenant_id,
                        "membership_repo.is_active_member failed for a session's call"
                    );
                    return Some(TeamSessionRefusal::Unavailable);
                }
            }
        }
        session_colony_refusal(self, tenant_id)
            .await
            .map(as_session_refusal)
    }

    async fn status_refusal(&self, tenant_id: &TenantId) -> Option<TeamSessionRefusal> {
        session_colony_refusal(self, tenant_id)
            .await
            .map(as_session_refusal)
    }
}

/// Why a call on an API key may not act in the workspace stored for the key
/// (AEGIS ADR-111's entry of 2026-12-07). Never answered by acting in
/// another workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyWorkspaceRefusal {
    /// The call named another workspace in `X-Tenant-Id`; the key's own,
    /// as a sentence reads it.
    Mismatch(String),
    /// The key's owner is no longer an active member of its team
    /// workspace; the team's name, or its id when the team is gone.
    NotAMember(String),
    /// The key's team workspace is a suspended colony, or its status could
    /// not be read.
    Colony(ColonyRefusal),
    /// The team or membership lookup failed.
    Internal,
}

impl KeyWorkspaceRefusal {
    /// The sentence the refusal is told with.
    pub fn sentence(&self) -> String {
        match self {
            KeyWorkspaceRefusal::Mismatch(workspace) => format!(
                "This key acts in {workspace}. To act in another, change its workspace on the API keys page in Zaru."
            ),
            KeyWorkspaceRefusal::NotAMember(name) => format!(
                "This key acts in the team workspace {name}, which you are no longer a member of. Choose another workspace for it on the API keys page in Zaru."
            ),
            KeyWorkspaceRefusal::Colony(_) | KeyWorkspaceRefusal::Internal => String::new(),
        }
    }
}

impl IntoResponse for KeyWorkspaceRefusal {
    fn into_response(self) -> Response {
        let message = self.sentence();
        match self {
            KeyWorkspaceRefusal::Mismatch(_) => (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "error": "key_workspace_mismatch", "message": message })),
            )
                .into_response(),
            KeyWorkspaceRefusal::NotAMember(_) => (
                StatusCode::FORBIDDEN,
                Json(
                    serde_json::json!({ "error": "key_workspace_not_member", "message": message }),
                ),
            )
                .into_response(),
            KeyWorkspaceRefusal::Colony(refusal) => refusal.into_response(),
            KeyWorkspaceRefusal::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "internal" })),
            )
                .into_response(),
        }
    }
}

/// The workspace stored for a key, for its owner `owner_sub` whose own
/// tenant is `personal`: their own (`Ok(None)`), or a team they are an
/// active member of (`Ok(Some(team))`). A team they are not a member of, a
/// value that is no team, and a team that is gone are
/// [`KeyWorkspaceRefusal::NotAMember`].
pub async fn key_workspace_team(
    state: &TenantMiddlewareState,
    owner_sub: &str,
    personal: &TenantId,
    workspace: &str,
) -> Result<Option<Team>, KeyWorkspaceRefusal> {
    if workspace == personal.as_str() {
        return Ok(None);
    }
    let not_a_member = || KeyWorkspaceRefusal::NotAMember(workspace.to_string());
    let slug = TeamSlug::parse(workspace).map_err(|_| not_a_member())?;
    let (Some(team_repo), Some(membership_repo)) =
        (state.team_repo.as_ref(), state.membership_repo.as_ref())
    else {
        return Err(not_a_member());
    };
    let team = match team_repo.find_by_slug(&slug).await {
        Ok(Some(team)) => team,
        Ok(None) => return Err(not_a_member()),
        Err(e) => {
            tracing::error!(error = %e, "team_repo.find_by_slug failed for a key's workspace");
            return Err(KeyWorkspaceRefusal::Internal);
        }
    };
    match membership_repo.is_active_member(owner_sub, &team.id).await {
        Ok(true) => Ok(Some(team)),
        Ok(false) => Err(KeyWorkspaceRefusal::NotAMember(team.display_name)),
        Err(e) => {
            tracing::error!(error = %e, "membership_repo.is_active_member failed for a key's workspace");
            Err(KeyWorkspaceRefusal::Internal)
        }
    }
}

/// The tenant a call on an API key acts in (AEGIS ADR-111's entry of
/// 2026-12-07): the key's stored `workspace`, never another. An
/// `X-Tenant-Id` (`requested`) naming any other workspace is refused; a team
/// workspace is admitted only while the key's owner is an active member of
/// it and the colony is not suspended, the switch audited as
/// `TenantContextSwitched` with `via_header` `api_key_workspace`.
/// `Ok(None)` is the owner's own tenant.
pub async fn key_workspace_tenant(
    state: &TenantMiddlewareState,
    identity: &UserIdentity,
    personal: &TenantId,
    workspace: &str,
    requested: Option<&str>,
    method: &Method,
    path: &str,
) -> Result<Option<TenantId>, KeyWorkspaceRefusal> {
    if let Some(requested) = requested.filter(|r| *r != workspace) {
        tracing::warn!(
            user_sub = %identity.sub,
            workspace = %workspace,
            requested = %requested,
            "a key's call named a workspace other than the key's"
        );
        return Err(KeyWorkspaceRefusal::Mismatch(
            workspace_label(state, personal, workspace).await,
        ));
    }
    let Some(team) = key_workspace_team(state, &identity.sub, personal, workspace).await? else {
        return Ok(None);
    };
    state
        .event_bus
        .publish_team_event(TeamEvent::TenantContextSwitched {
            caller_user_id: identity.sub.clone(),
            from_tenant_id: personal.clone(),
            to_tenant_id: team.tenant_id.clone(),
            via_header: "api_key_workspace".to_string(),
            switched_at: Utc::now(),
        });
    if let Some(refusal) = colony_refusal(state, method, path, &team.tenant_id).await {
        return Err(KeyWorkspaceRefusal::Colony(refusal));
    }
    Ok(Some(team.tenant_id))
}

/// A key's workspace as a sentence reads it: "your personal workspace", or
/// `the team workspace <name>` (its id when the team cannot be read).
pub async fn workspace_label(
    state: &TenantMiddlewareState,
    personal: &TenantId,
    workspace: &str,
) -> String {
    if workspace == personal.as_str() {
        return "your personal workspace".to_string();
    }
    let name = match (state.team_repo.as_ref(), TeamSlug::parse(workspace)) {
        (Some(teams), Ok(slug)) => teams
            .find_by_slug(&slug)
            .await
            .ok()
            .flatten()
            .map(|team| team.display_name),
        _ => None,
    };
    format!(
        "the team workspace {}",
        name.unwrap_or_else(|| workspace.to_string())
    )
}

/// TenantContext middleware.
///
/// Resolves the effective [`TenantId`] from the authenticated
/// [`UserIdentity`] and, when present, honours a header-based override
/// according to the rules documented at the module level.
pub async fn tenant_context_middleware(
    State(state): State<TenantMiddlewareState>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_string();

    // Skip tenant extraction for exempt paths
    if is_tenant_exempt(&path) {
        return next.run(request).await;
    }

    // Extract UserIdentity from extensions (set by iam_auth_middleware).
    let identity = request.extensions().get::<UserIdentity>().cloned();

    let Some(id) = identity else {
        // No identity — authentication was skipped or failed upstream. Fall
        // back to default tenant so handlers behave as before.
        let mut request = request;
        request.extensions_mut().insert(TenantId::default());
        return next.run(request).await;
    };

    let method = request.method().clone();

    // Use the strict derivation: a `TenantUser` carrying a malformed
    // `tenant_slug` is an authentication failure, not a silent downgrade
    // into `TenantId::consumer()` (ADR-097 footgun #5).
    let base_tenant = match crate::domain::iam::derive_tenant_id_strict(&id) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(
                sub = %id.sub,
                error = %e,
                route = %crate::presentation::matched_route(&request),
                "rejecting request: tenant slug in token is invalid"
            );
            return (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({
                    "error": "invalid_tenant_slug",
                    "message": e.to_string(),
                })),
            )
                .into_response();
        }
    };

    // 1. Operator cross-tenant override.
    if let Some(named) = request.headers().get("x-aegis-tenant").cloned() {
        if let IdentityKind::Operator { ref aegis_role } = id.identity_kind {
            if aegis_role.is_admin() {
                let target_tenant = match named_tenant(&state, &named).await {
                    Ok(tenant) => tenant,
                    Err(refusal) => return refusal.into_response(),
                };
                tracing::info!(
                    admin_sub = %id.sub,
                    source_tenant = %base_tenant,
                    target_tenant = %target_tenant,
                    "Admin cross-tenant access"
                );
                state
                    .event_bus
                    .publish_tenant_event(TenantEvent::AdminCrossTenantAccess {
                        admin_identity: id.sub.clone(),
                        target_tenant_id: target_tenant.clone(),
                        accessed_at: Utc::now(),
                    });
                if let Some(gate) = suspension_gate(&state, &method, &path, &target_tenant).await {
                    return gate;
                }
                let mut request = request;
                request.extensions_mut().insert(target_tenant);
                return next.run(request).await;
            }
        }
    }

    // 2/3. `X-Tenant-Id` header dispatch.
    //
    // Service-account callers follow ADR-100 delegation (branch 2); consumer /
    // tenant-user callers follow ADR-111 team-switch (branch 3). The two
    // branches are disjoint by identity kind.
    if let Some(header_val) = request
        .headers()
        .get("x-tenant-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
    {
        match &id.identity_kind {
            IdentityKind::ServiceAccount { .. } => {
                // ADR-100: service-account delegation.
                if !header_val.is_empty() {
                    if let Ok(target) = TenantId::from_realm_slug(&header_val) {
                        let due_time = tells_of_a_due_time(&method, &path);
                        if !due_time && !brings_a_run_to_its_end(&method, &path) {
                            if let Some(refusal) = tenant_refusal(&state, &target).await {
                                return refusal.into_response();
                            }
                        }
                        if !due_time {
                            if let Some(gate) =
                                suspension_gate(&state, &method, &path, &target).await
                            {
                                return gate;
                            }
                        }
                        let mut request = request;
                        request.extensions_mut().insert(target);
                        return next.run(request).await;
                    }
                }
                // Empty / invalid → fall through to base_tenant below.
            }
            IdentityKind::ConsumerUser { .. } | IdentityKind::TenantUser { .. } => {
                // ADR-111: consumer team-switch.
                match consumer_team_tenant(&state, &id, &base_tenant, &header_val, &method, &path)
                    .await
                {
                    Ok(target_tenant) => {
                        if let Some(refusal) = tenant_refusal(&state, &target_tenant).await {
                            return refusal.into_response();
                        }
                        let mut request = request;
                        request.extensions_mut().insert(target_tenant);
                        return next.run(request).await;
                    }
                    Err(refusal) => return refusal.into_response(),
                }
            }
            IdentityKind::Operator { .. } => {
                // Operators use `X-Aegis-Tenant`, not `X-Tenant-Id`. Ignore
                // the header and fall through to the base tenant.
            }
            IdentityKind::Workload { .. } => {
                // A workload acts in its binding's workspace alone (AEGIS
                // ADR-164 W6); a realm token is never one.
            }
        }
    }

    // 4. JWT default.
    if let Some(refusal) = tenant_refusal(&state, &base_tenant).await {
        if refusal != TenantRefusal::Deleted || path != OWN_ACCOUNT_PATH {
            return refusal.into_response();
        }
    }
    if let Some(gate) = suspension_gate(&state, &method, &path, &base_tenant).await {
        return gate;
    }
    let mut request = request;
    request.extensions_mut().insert(base_tenant);
    next.run(request).await
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::domain::iam::{AegisRole, ZaruTier};
    use crate::domain::repository::RepositoryError;
    use crate::domain::team::{
        Membership, MembershipRole, MembershipStatus, Team, TeamId, TeamInvitation,
        TeamInvitationId, TeamInvitationRepository,
    };
    use crate::domain::tenancy::{Tenant, TenantStatus};
    use async_trait::async_trait;
    use axum::{body::Body, http::Request as HttpRequest, routing::get, Router};
    use std::collections::HashMap;
    use std::sync::Mutex;
    use tower::util::ServiceExt;

    // ----- derive_tenant_id unit tests (unchanged behaviour) -----

    #[test]
    fn derive_consumer_tenant() {
        let id = UserIdentity {
            sub: "user-1".to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Free,
                tenant_id: TenantId::consumer(),
            },
        };
        assert_eq!(derive_tenant_id(&id), TenantId::consumer());
    }

    #[test]
    fn derive_operator_tenant() {
        let id = UserIdentity {
            sub: "admin-1".to_string(),
            realm_slug: "aegis-system".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::Operator {
                aegis_role: AegisRole::Admin,
            },
        };
        assert_eq!(derive_tenant_id(&id), TenantId::system());
    }

    #[test]
    fn derive_tenant_user() {
        let id = UserIdentity {
            sub: "tu-1".to_string(),
            realm_slug: "tenant-acme".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::TenantUser {
                tenant_slug: "tenant-acme".to_string(),
            },
        };
        let tid = derive_tenant_id(&id);
        assert_eq!(tid.as_str(), "tenant-acme");
    }

    #[test]
    fn derive_service_account_tenant() {
        let id = UserIdentity {
            sub: "sa-1".to_string(),
            realm_slug: "aegis-system".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ServiceAccount {
                client_id: "sdk-python".to_string(),
            },
        };
        assert_eq!(derive_tenant_id(&id), TenantId::system());
    }

    // ── ADR-097 footgun #5 regression ─────────────────────────────────────
    //
    // A `TenantUser` with a malformed `tenant_slug` MUST NOT silently
    // collapse onto `TenantId::consumer()`. The back-compat shim now
    // fails closed onto `TenantId::system()` and the middleware itself
    // rejects the JWT with 401.
    #[test]
    fn derive_tenant_user_with_invalid_slug_does_not_fall_back_to_consumer() {
        let id = UserIdentity {
            sub: "tu-bad".to_string(),
            realm_slug: "tenant-Bad Slug!".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::TenantUser {
                tenant_slug: "Bad Slug!".to_string(),
            },
        };
        let tid = derive_tenant_id(&id);
        assert_ne!(
            tid,
            TenantId::consumer(),
            "ADR-097 footgun #5: malformed tenant_slug must not fall back to consumer"
        );
        assert_eq!(tid, TenantId::system(), "must fail closed onto system");
    }

    #[test]
    fn exempt_paths() {
        assert!(is_tenant_exempt("/health"));
        assert!(is_tenant_exempt("/v1/dispatch-gateway"));
        assert!(is_tenant_exempt("/v1/dispatch-gateway/abc"));
        assert!(is_tenant_exempt("/v1/seal/attest"));
        assert!(is_tenant_exempt("/v1/seal/invoke"));
        assert!(is_tenant_exempt("/v1/webhooks/github"));
        // The legacy route is gone (DEC-170 CLAUSE-975, zaru ITEM-881).
        assert!(!is_tenant_exempt("/v1/temporal-events"));
        assert!(!is_tenant_exempt("/v1/executions"));
        assert!(!is_tenant_exempt("/v1/agents"));
        assert!(is_tenant_exempt("/v1/edge/daemon-releases/self"));
        assert!(is_tenant_exempt("/v1/edge/daemon-releases/self/abc"));
        assert!(!is_tenant_exempt("/v1/edge/daemon-releases"));
    }

    // ----- In-memory repositories (ADR-111 Phase 1.5 test doubles) -----

    /// In-memory [`TeamRepository`] for middleware tests.
    #[derive(Default)]
    pub(crate) struct InMemoryTeamRepo {
        by_slug: Mutex<HashMap<String, Team>>,
        /// Set, a read by tenant answers an error.
        tenant_reads_fail: std::sync::atomic::AtomicBool,
    }

    impl InMemoryTeamRepo {
        pub(crate) fn insert(&self, team: Team) {
            self.by_slug
                .lock()
                .unwrap()
                .insert(team.slug.as_str().to_string(), team);
        }
    }

    #[async_trait]
    impl TeamRepository for InMemoryTeamRepo {
        async fn save(&self, team: &Team) -> Result<(), RepositoryError> {
            self.insert(team.clone());
            Ok(())
        }
        async fn find_by_id(&self, id: &TeamId) -> Result<Option<Team>, RepositoryError> {
            Ok(self
                .by_slug
                .lock()
                .unwrap()
                .values()
                .find(|t| t.id == *id)
                .cloned())
        }
        async fn find_by_slug(&self, slug: &TeamSlug) -> Result<Option<Team>, RepositoryError> {
            Ok(self.by_slug.lock().unwrap().get(slug.as_str()).cloned())
        }
        async fn find_by_owner(&self, owner_user_id: &str) -> Result<Vec<Team>, RepositoryError> {
            Ok(self
                .by_slug
                .lock()
                .unwrap()
                .values()
                .filter(|t| t.owner_user_id == owner_user_id)
                .cloned()
                .collect())
        }
        async fn find_by_tenant_id(
            &self,
            tenant_id: &TenantId,
        ) -> Result<Option<Team>, RepositoryError> {
            if self
                .tenant_reads_fail
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(RepositoryError::Database("down".into()));
            }
            Ok(self
                .by_slug
                .lock()
                .unwrap()
                .values()
                .find(|t| &t.tenant_id == tenant_id)
                .cloned())
        }
        async fn delete(&self, id: &TeamId) -> Result<(), RepositoryError> {
            self.by_slug.lock().unwrap().retain(|_, t| t.id != *id);
            Ok(())
        }
    }

    /// A [`TeamRepository`] whose every read fails, as a store that is down.
    pub(crate) struct UnreadableTeamRepo;

    fn team_store_is_down<T>() -> Result<T, RepositoryError> {
        Err(RepositoryError::Database("the team store is down".into()))
    }

    #[async_trait]
    impl TeamRepository for UnreadableTeamRepo {
        async fn save(&self, _: &Team) -> Result<(), RepositoryError> {
            team_store_is_down()
        }
        async fn find_by_id(&self, _: &TeamId) -> Result<Option<Team>, RepositoryError> {
            team_store_is_down()
        }
        async fn find_by_slug(&self, _: &TeamSlug) -> Result<Option<Team>, RepositoryError> {
            team_store_is_down()
        }
        async fn find_by_owner(&self, _: &str) -> Result<Vec<Team>, RepositoryError> {
            team_store_is_down()
        }
        async fn find_by_tenant_id(&self, _: &TenantId) -> Result<Option<Team>, RepositoryError> {
            team_store_is_down()
        }
        async fn delete(&self, _: &TeamId) -> Result<(), RepositoryError> {
            team_store_is_down()
        }
    }

    /// In-memory [`MembershipRepository`] for middleware tests.
    #[derive(Default)]
    pub(crate) struct InMemoryMembershipRepo {
        memberships: Mutex<Vec<Membership>>,
    }

    impl InMemoryMembershipRepo {
        pub(crate) fn insert(&self, m: Membership) {
            self.memberships.lock().unwrap().push(m);
        }
    }

    #[async_trait]
    impl MembershipRepository for InMemoryMembershipRepo {
        async fn save(&self, m: &Membership) -> Result<(), RepositoryError> {
            self.insert(m.clone());
            Ok(())
        }
        async fn find_by_team(&self, team_id: &TeamId) -> Result<Vec<Membership>, RepositoryError> {
            Ok(self
                .memberships
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m.team_id == *team_id)
                .cloned()
                .collect())
        }
        async fn find_by_user(&self, user_id: &str) -> Result<Vec<Membership>, RepositoryError> {
            Ok(self
                .memberships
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
                .memberships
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
            Ok(self
                .memberships
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m.user_id == user_id && m.status == MembershipStatus::Active)
                .map(|m| {
                    crate::domain::team::TeamSlug::new(m.team_id)
                        .as_str()
                        .to_string()
                })
                .collect())
        }
        async fn is_active_member(
            &self,
            user_id: &str,
            team_id: &TeamId,
        ) -> Result<bool, RepositoryError> {
            Ok(self.memberships.lock().unwrap().iter().any(|m| {
                m.user_id == user_id
                    && m.team_id == *team_id
                    && m.status == MembershipStatus::Active
            }))
        }
        async fn count_active(&self, team_id: &TeamId) -> Result<u32, RepositoryError> {
            Ok(self
                .memberships
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m.team_id == *team_id && m.status == MembershipStatus::Active)
                .count() as u32)
        }
        async fn revoke(&self, team_id: &TeamId, user_id: &str) -> Result<(), RepositoryError> {
            for m in self.memberships.lock().unwrap().iter_mut() {
                if m.team_id == *team_id && m.user_id == user_id {
                    m.status = MembershipStatus::Revoked;
                }
            }
            Ok(())
        }
    }

    /// Unused-in-middleware invitation repo — kept here so the in-memory
    /// fixtures mirror the full Team aggregate trio for future reuse.
    #[allow(dead_code)]
    struct InMemoryInvitationRepo;

    #[async_trait]
    impl TeamInvitationRepository for InMemoryInvitationRepo {
        async fn save(&self, _i: &TeamInvitation) -> Result<(), RepositoryError> {
            Ok(())
        }
        async fn find_by_id(
            &self,
            _id: &TeamInvitationId,
        ) -> Result<Option<TeamInvitation>, RepositoryError> {
            Ok(None)
        }
        async fn find_by_token_hash(
            &self,
            _t: &crate::domain::team::InvitationTokenDigest,
        ) -> Result<Option<TeamInvitation>, RepositoryError> {
            Ok(None)
        }
        async fn find_pending_by_team(
            &self,
            _id: &TeamId,
        ) -> Result<Vec<TeamInvitation>, RepositoryError> {
            Ok(Vec::new())
        }
        async fn accept(
            &self,
            _id: &TeamInvitationId,
            _membership: &Membership,
        ) -> Result<Option<Membership>, RepositoryError> {
            Ok(None)
        }
        async fn cancel(&self, _id: &TeamInvitationId) -> Result<bool, RepositoryError> {
            Ok(false)
        }
    }

    // ----- Middleware integration tests -----

    pub(crate) fn consumer_identity(sub: &str) -> UserIdentity {
        UserIdentity {
            sub: sub.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Free,
                tenant_id: TenantId::consumer(),
            },
        }
    }

    fn operator_identity() -> UserIdentity {
        UserIdentity {
            sub: "op-1".into(),
            realm_slug: "aegis-system".into(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::Operator {
                aegis_role: AegisRole::Admin,
            },
        }
    }

    fn service_account_identity() -> UserIdentity {
        UserIdentity {
            sub: "svc-1".into(),
            realm_slug: "aegis-system".into(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ServiceAccount {
                client_id: "aegis-temporal-worker".into(),
            },
        }
    }

    /// Build a minimal axum app with the middleware mounted. The inner
    /// handler extracts the resolved [`TenantId`] and echoes it back as the
    /// response body, which the test asserts against.
    fn build_app(state: TenantMiddlewareState, identity: Option<UserIdentity>) -> Router {
        let router = Router::new().route(
            "/v1/agents",
            get(|req: Request| async move {
                let tid = req
                    .extensions()
                    .get::<TenantId>()
                    .cloned()
                    .unwrap_or_else(TenantId::default);
                tid.as_str().to_string()
            }),
        );
        let router = router.route(OWN_ACCOUNT_PATH, get(|| async { "the account" }));

        // Apply the tenant middleware first so it sits INSIDE the identity
        // injector (axum applies layers bottom-up — the last `.layer()` call
        // is the outermost). The injector must run first to populate
        // `UserIdentity` into request extensions before tenant_context_middleware
        // reads them, mirroring iam_auth_middleware's contract.
        let router = router.layer(axum::middleware::from_fn_with_state(
            state,
            tenant_context_middleware,
        ));

        if let Some(identity) = identity {
            router.layer(axum::middleware::from_fn(
                move |mut req: Request, next: Next| {
                    let identity = identity.clone();
                    async move {
                        req.extensions_mut().insert(identity);
                        next.run(req).await
                    }
                },
            ))
        } else {
            router
        }
    }

    fn state_with_repos(
        team_repo: Arc<dyn TeamRepository>,
        membership_repo: Arc<dyn MembershipRepository>,
    ) -> TenantMiddlewareState {
        TenantMiddlewareState {
            team_repo: Some(team_repo),
            membership_repo: Some(membership_repo),
            event_bus: Arc::new(EventBus::new(64)),
            team_access: Default::default(),
            tenant_repo: None,
        }
    }

    /// A tenant registry; one that cannot be read when `None`.
    struct Tenants(Option<Vec<Tenant>>);

    #[async_trait]
    impl TenantRepository for Tenants {
        async fn find_by_slug(&self, slug: &TenantId) -> Result<Option<Tenant>, RepositoryError> {
            match &self.0 {
                Some(tenants) => Ok(tenants.iter().find(|t| &t.slug == slug).cloned()),
                None => Err(RepositoryError::Database("unreachable".into())),
            }
        }
        async fn find_all_active(&self) -> Result<Vec<Tenant>, RepositoryError> {
            unimplemented!("not read here")
        }
        async fn insert(&self, _: &Tenant) -> Result<(), RepositoryError> {
            unimplemented!("not written here")
        }
        async fn update_status(
            &self,
            _: &TenantId,
            _: &TenantStatus,
        ) -> Result<(), RepositoryError> {
            unimplemented!("not written here")
        }
    }

    fn registry(tenants: &[(&str, TenantStatus)]) -> Option<Arc<dyn TenantRepository>> {
        let tenants = tenants.iter().map(|(slug, status)| {
            let id = TenantId::from_realm_slug(*slug).unwrap();
            let mut tenant = Tenant::new(id, slug.to_string(), slug.to_string(), slug.to_string());
            tenant.status = status.clone();
            tenant
        });
        Some(Arc::new(Tenants(Some(tenants.collect()))))
    }

    async fn call(app: Router, req: HttpRequest<Body>) -> (StatusCode, String) {
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    /// A request refused for a malformed tenant slug is logged with the
    /// matched route template, never the path (the invitation accept route
    /// carries the invitation token) or its query string.
    #[test]
    fn a_refused_tenant_is_logged_with_the_route_template_not_the_path() {
        use crate::presentation::test_log_capture::capture_logs;
        let identity = UserIdentity {
            sub: "tu-bad".to_string(),
            realm_slug: "tenant-Bad Slug!".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::TenantUser {
                tenant_slug: "Bad Slug!".to_string(),
            },
        };
        let state = TenantMiddlewareState {
            team_repo: None,
            membership_repo: None,
            event_bus: Arc::new(EventBus::new(8)),
            team_access: Default::default(),
            tenant_repo: None,
        };
        let app = Router::new()
            .route(
                "/v1/colony/invitations/{token}/accept",
                axum::routing::post(|| async { "accepted" }),
            )
            .layer(axum::middleware::from_fn_with_state(
                state,
                tenant_context_middleware,
            ))
            .layer(axum::middleware::from_fn(
                move |mut req: Request, next: Next| {
                    let identity = identity.clone();
                    async move {
                        req.extensions_mut().insert(identity);
                        next.run(req).await
                    }
                },
            ));
        let request = HttpRequest::builder()
            .method("POST")
            .uri("/v1/colony/invitations/Mk7-tenant-path-token-marker/accept?q=Mk7-tenant-query-marker")
            .body(Body::empty())
            .unwrap();

        let (status, logs) =
            capture_logs(async move { app.oneshot(request).await.unwrap().status() });

        assert_eq!(status, StatusCode::UNAUTHORIZED);
        for marker in ["Mk7-tenant-path-token-marker", "Mk7-tenant-query-marker"] {
            assert!(
                !logs.contains(marker),
                "the request path reached the log:\n{logs}"
            );
        }
        assert!(
            logs.contains("/v1/colony/invitations/{token}/accept"),
            "the log does not name the route:\n{logs}"
        );
    }

    /// ADR-081, Update of 2026-12-13 (DEC-81 clause 8): only an allowing
    /// answer is remembered. A suspended team is read again on the next
    /// request, so its members are let in as soon as it is active again.
    #[tokio::test]
    async fn a_suspended_team_is_read_again_on_the_next_request() {
        let (team_repo, _, state, mut team) = member_of_a_team();
        team.suspend().unwrap();
        team_repo.insert(team.clone());
        let (status, body) = switch_into(&state, &team).await;
        assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{body}");

        team.status = TeamStatus::Active;
        team_repo.insert(team.clone());
        let (status, body) = switch_into(&state, &team).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn consumer_without_header_falls_back_to_jwt_tenant() {
        let team_repo = Arc::new(InMemoryTeamRepo::default());
        let membership_repo = Arc::new(InMemoryMembershipRepo::default());
        let state = state_with_repos(team_repo, membership_repo);
        let app = build_app(state, Some(consumer_identity("user-1")));

        let req = HttpRequest::builder()
            .uri("/v1/agents")
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(app, req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, TenantId::consumer().as_str());
    }

    #[tokio::test]
    async fn consumer_with_header_for_active_team_overrides_tenant() {
        let team_repo = Arc::new(InMemoryTeamRepo::default());
        let membership_repo = Arc::new(InMemoryMembershipRepo::default());

        let team = Team::provision(
            "Acme".into(),
            "user-1".into(),
            crate::domain::tenancy::TenantTier::Pro,
        )
        .unwrap();
        let slug = team.slug.as_str().to_string();
        let expected_tenant = team.tenant_id.as_str().to_string();
        let team_id = team.id;
        team_repo.insert(team);
        membership_repo.insert(Membership::new_active(
            team_id,
            "user-1".into(),
            MembershipRole::Owner,
        ));

        let state = state_with_repos(team_repo.clone(), membership_repo.clone());
        let app = build_app(state, Some(consumer_identity("user-1")));

        let req = HttpRequest::builder()
            .uri("/v1/agents")
            .header("x-tenant-id", slug)
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(app, req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, expected_tenant);
    }

    #[tokio::test]
    async fn consumer_with_header_for_unrelated_team_is_forbidden() {
        let team_repo = Arc::new(InMemoryTeamRepo::default());
        let membership_repo = Arc::new(InMemoryMembershipRepo::default());

        let team = Team::provision(
            "Someone else's team".into(),
            "other-user".into(),
            crate::domain::tenancy::TenantTier::Pro,
        )
        .unwrap();
        let slug = team.slug.as_str().to_string();
        team_repo.insert(team);

        let state = state_with_repos(team_repo, membership_repo);
        let app = build_app(state, Some(consumer_identity("user-1")));

        let req = HttpRequest::builder()
            .uri("/v1/agents")
            .header("x-tenant-id", slug)
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(app, req).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.contains("not_a_team_member"));
    }

    #[tokio::test]
    async fn consumer_with_header_for_revoked_membership_is_forbidden() {
        // Regression: previously-active membership that has been revoked must
        // not allow tenant-context switching.
        let team_repo = Arc::new(InMemoryTeamRepo::default());
        let membership_repo = Arc::new(InMemoryMembershipRepo::default());

        let team = Team::provision(
            "Acme".into(),
            "owner".into(),
            crate::domain::tenancy::TenantTier::Pro,
        )
        .unwrap();
        let slug = team.slug.as_str().to_string();
        let team_id = team.id;
        team_repo.insert(team);

        let mut m = Membership::new_active(team_id, "user-1".into(), MembershipRole::Member);
        m.status = MembershipStatus::Revoked;
        membership_repo.insert(m);

        let state = state_with_repos(team_repo, membership_repo);
        let app = build_app(state, Some(consumer_identity("user-1")));

        let req = HttpRequest::builder()
            .uri("/v1/agents")
            .header("x-tenant-id", slug)
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(app, req).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.contains("not_a_team_member"));
    }

    /// A team, its member `user-1`, and the middleware over them.
    fn member_of_a_team() -> (
        Arc<InMemoryTeamRepo>,
        Arc<InMemoryMembershipRepo>,
        TenantMiddlewareState,
        Team,
    ) {
        let team_repo = Arc::new(InMemoryTeamRepo::default());
        let membership_repo = Arc::new(InMemoryMembershipRepo::default());
        let team = Team::provision(
            "Acme".into(),
            "owner".into(),
            crate::domain::tenancy::TenantTier::Business,
        )
        .unwrap();
        team_repo.insert(team.clone());
        membership_repo.insert(Membership::new_active(
            team.id,
            "user-1".into(),
            MembershipRole::Member,
        ));
        let mut state = state_with_repos(team_repo.clone(), membership_repo.clone());
        state.tenant_repo = registry(&[(team.tenant_id.as_str(), TenantStatus::Active)]);
        (team_repo, membership_repo, state, team)
    }

    async fn switch_into(state: &TenantMiddlewareState, team: &Team) -> (StatusCode, String) {
        let app = build_app(state.clone(), Some(consumer_identity("user-1")));
        let req = HttpRequest::builder()
            .uri("/v1/agents")
            .header("x-tenant-id", team.slug.as_str())
            .body(Body::empty())
            .unwrap();
        call(app, req).await
    }

    /// The membership and the colony's status are read once per TTL
    /// (measured 2026-12-13: several round trips per request, 25 ms idle and
    /// up to 370 ms under load), and read again once forgotten.
    #[tokio::test]
    async fn a_team_switch_is_remembered_until_its_membership_is_forgotten() {
        let (_, membership_repo, state, team) = member_of_a_team();
        let (status, body) = switch_into(&state, &team).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, team.tenant_id.as_str());

        membership_repo.revoke(&team.id, "user-1").await.unwrap();
        let (status, _) = switch_into(&state, &team).await;
        assert_eq!(status, StatusCode::OK, "the membership was read again");

        state.team_access.forget_member("user-1", &team.id);
        let (status, body) = switch_into(&state, &team).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.contains("not_a_team_member"));
    }

    /// A refusal is never remembered: a person who has just joined is let in.
    #[tokio::test]
    async fn a_refused_team_switch_is_read_again() {
        let (_, membership_repo, state, team) = member_of_a_team();
        membership_repo.revoke(&team.id, "user-1").await.unwrap();
        let (status, _) = switch_into(&state, &team).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        membership_repo.insert(Membership::new_active(
            team.id,
            "user-1".into(),
            MembershipRole::Member,
        ));
        let (status, _) = switch_into(&state, &team).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_colony_suspended_after_it_was_read_is_gated_once_forgotten() {
        let (team_repo, _, state, mut team) = member_of_a_team();
        let (status, _) = switch_into(&state, &team).await;
        assert_eq!(status, StatusCode::OK);

        team.suspend().unwrap();
        team_repo.insert(team.clone());
        let (status, _) = switch_into(&state, &team).await;
        assert_eq!(status, StatusCode::OK, "the colony's status was read again");

        state.team_access.forget_team(&team.id);
        let (status, body) = switch_into(&state, &team).await;
        assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
        assert!(body.contains("colony_suspended"));
    }

    /// A team whose status cannot be read is answered 500, not remembered,
    /// and read again on the next request.
    #[tokio::test]
    async fn a_team_whose_status_cannot_be_read_is_answered_500_until_it_can() {
        let (team_repo, _, state, team) = member_of_a_team();
        team_repo
            .tenant_reads_fail
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let (status, body) = switch_into(&state, &team).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert!(body.contains("internal"), "{body}");
        assert!(!body.contains("down"), "{body}");

        team_repo
            .tenant_reads_fail
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let (status, body) = switch_into(&state, &team).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, team.tenant_id.as_str());
    }

    /// An active status that is remembered holds while the store cannot be
    /// read, and no longer: once it is forgotten the answer is 500. A
    /// suspended team is let in at no time.
    #[tokio::test]
    async fn a_remembered_status_holds_until_it_is_forgotten_while_the_store_fails() {
        let (team_repo, _, state, team) = member_of_a_team();
        let (status, body) = switch_into(&state, &team).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        team_repo
            .tenant_reads_fail
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let (status, body) = switch_into(&state, &team).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        state.team_access.forget_team(&team.id);
        let (status, body) = switch_into(&state, &team).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");

        let (team_repo, _, state, mut team) = member_of_a_team();
        team.suspend().unwrap();
        team_repo.insert(team.clone());
        let (status, body) = switch_into(&state, &team).await;
        assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{body}");
        team_repo
            .tenant_reads_fail
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let (status, body) = switch_into(&state, &team).await;
        assert_ne!(status, StatusCode::OK, "{body}");
    }

    /// A session's call in a team whose status cannot be read is refused as
    /// unavailable, not as suspended. The membership is remembered, so the
    /// status is the only read.
    #[tokio::test]
    async fn a_sessions_call_is_unavailable_when_the_teams_status_cannot_be_read() {
        const PERSON: &str = "a-remembered-member";
        let (team_repo, _, state, team) = member_of_a_team();
        state.team_access.remember_member(
            PERSON,
            team.slug.as_str(),
            TeamAccess {
                team_id: team.id,
                tenant_id: team.tenant_id.clone(),
            },
            state.team_access.generation(),
        );
        team_repo
            .tenant_reads_fail
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            state.session_refusal(PERSON, &team.tenant_id).await,
            Some(TeamSessionRefusal::Unavailable)
        );

        team_repo
            .tenant_reads_fail
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(state.session_refusal(PERSON, &team.tenant_id).await, None);
    }

    /// `identity`'s request for `path`, naming `tenant` in `X-Tenant-Id`.
    async fn requested_by(
        state: &TenantMiddlewareState,
        identity: UserIdentity,
        tenant: Option<&str>,
    ) -> (StatusCode, String) {
        let app = build_app(state.clone(), Some(identity));
        let mut req = HttpRequest::builder().uri("/v1/agents");
        if let Some(tenant) = tenant {
            req = req.header("x-tenant-id", tenant);
        }
        call(app, req.body(Body::empty()).unwrap()).await
    }

    fn acme_user() -> UserIdentity {
        UserIdentity {
            sub: "tu-1".into(),
            realm_slug: "tenant-acme".into(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::TenantUser {
                tenant_slug: "acme".into(),
            },
        }
    }

    fn with_registry(tenants: Option<Arc<dyn TenantRepository>>) -> TenantMiddlewareState {
        let mut state = state_with_repos(
            Arc::new(InMemoryTeamRepo::default()),
            Arc::new(InMemoryMembershipRepo::default()),
        );
        state.tenant_repo = tenants;
        state
    }

    /// ADR-073 §6: a suspended tenant's own requests are refused 403, the
    /// platform's service accounts acting in it included, and it is open
    /// again as soon as its status is active.
    #[tokio::test]
    async fn a_suspended_tenant_is_closed_until_it_is_active_again() {
        let mut state = with_registry(registry(&[("acme", TenantStatus::Suspended)]));
        for (identity, named) in [
            (acme_user(), None),
            (service_account_identity(), Some("acme")),
        ] {
            let (status, body) = requested_by(&state, identity, named).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert!(body.contains("tenant_suspended"), "{body}");
        }

        state.tenant_repo = registry(&[("acme", TenantStatus::Active)]);
        let (status, body) = requested_by(&state, acme_user(), None).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "acme"));
    }

    /// Nothing acts in a deleted tenant, the platform's service accounts
    /// included. The person whose own tenant it is still reaches their
    /// account, where they can keep it; in a suspended one they do not.
    #[tokio::test]
    async fn a_deleted_tenant_is_closed_but_for_its_persons_account() {
        let mut state = with_registry(registry(&[("acme", TenantStatus::Deleted)]));
        for (identity, named) in [
            (acme_user(), None),
            (service_account_identity(), Some("acme")),
        ] {
            let (status, body) = requested_by(&state, identity, named).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert!(body.contains("tenant_deleted"), "{body}");
        }

        let account = |state: &TenantMiddlewareState| {
            let request = HttpRequest::builder().uri(OWN_ACCOUNT_PATH);
            call(
                build_app(state.clone(), Some(acme_user())),
                request.body(Body::empty()).unwrap(),
            )
        };
        let (status, body) = account(&state).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "the account"));
        state.tenant_repo = registry(&[("acme", TenantStatus::Suspended)]);
        let (status, _) = account(&state).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// A team's registry status is an operator's and its team status is its
    /// plan's: either closes it, whatever the other says.
    #[tokio::test]
    async fn a_team_suspended_in_the_registry_is_closed_though_its_plan_is_paid() {
        let (_, _, mut state, team) = member_of_a_team();
        state.tenant_repo = registry(&[(team.tenant_id.as_str(), TenantStatus::Suspended)]);
        let (status, body) = switch_into(&state, &team).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(body.contains("tenant_suspended"), "{body}");
    }

    /// An active status is remembered until it is forgotten. A registry that
    /// cannot be read is answered 500, not remembered, and never as if the
    /// tenant were active.
    #[tokio::test]
    async fn a_tenants_status_is_remembered_until_forgotten_and_unread_is_500() {
        let mut state = with_registry(registry(&[("acme", TenantStatus::Active)]));
        let (status, _) = requested_by(&state, acme_user(), None).await;
        assert_eq!(status, StatusCode::OK);
        state.tenant_repo = Some(Arc::new(Tenants(None)));
        let (status, _) = requested_by(&state, acme_user(), None).await;
        assert_eq!(status, StatusCode::OK, "the status was read again");

        let acme = TenantId::from_realm_slug("acme").unwrap();
        state.team_access.forget_tenant(&acme);
        let (status, body) = requested_by(&state, acme_user(), None).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert!(!body.contains("unreachable"), "{body}");
    }

    /// The worker still reads and cancels a run of a suspended tenant, which
    /// is how the run comes to its end; a person does not.
    #[test]
    fn only_a_runs_own_record_and_its_cancel_stay_open_to_the_platforms_services() {
        for (method, path) in [
            (Method::GET, "/v1/executions/abc"),
            (Method::POST, "/v1/executions/abc/cancel"),
        ] {
            assert!(brings_a_run_to_its_end(&method, path), "{method} {path}");
        }
        for (method, path) in [
            (Method::GET, "/v1/executions"),
            (Method::GET, "/v1/executions/"),
            (Method::GET, "/v1/executions/abc/files"),
            (Method::POST, "/v1/executions"),
            (Method::POST, "/v1/executions/abc"),
            (Method::POST, "/v1/executions/a/b/cancel"),
            (Method::DELETE, "/v1/executions/abc"),
            (Method::GET, "/v1/agents/abc"),
        ] {
            assert!(!brings_a_run_to_its_end(&method, path), "{method} {path}");
        }
    }

    /// A session's call in a team with no person's switch into it reads the
    /// colony's status alone: let through while the team is active, refused
    /// as suspended once it is, and as unavailable while the status cannot
    /// be read. A tenant that is no team is not read.
    #[tokio::test]
    async fn a_sessions_call_with_no_switch_reads_the_colonys_status_alone() {
        let (team_repo, _, state, mut team) = member_of_a_team();
        assert_eq!(state.status_refusal(&team.tenant_id).await, None);

        team.suspend().unwrap();
        team_repo.insert(team.clone());
        state.team_access.forget_team(&team.id);
        assert_eq!(
            state.status_refusal(&team.tenant_id).await,
            Some(TeamSessionRefusal::Suspended)
        );

        team_repo
            .tenant_reads_fail
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            state.status_refusal(&team.tenant_id).await,
            Some(TeamSessionRefusal::Unavailable)
        );
        assert_eq!(state.status_refusal(&TenantId::consumer()).await, None);
    }

    #[tokio::test]
    async fn consumer_with_non_team_shaped_header_is_forbidden_tenant_switch() {
        let team_repo = Arc::new(InMemoryTeamRepo::default());
        let membership_repo = Arc::new(InMemoryMembershipRepo::default());
        let state = state_with_repos(team_repo, membership_repo);
        let app = build_app(state, Some(consumer_identity("user-1")));

        let req = HttpRequest::builder()
            .uri("/v1/agents")
            .header("x-tenant-id", "u-some-other-user")
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(app, req).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.contains("forbidden_tenant_switch"));
    }

    #[tokio::test]
    async fn service_account_with_x_tenant_id_preserves_adr_100_behavior() {
        // Regression guard: adding the consumer branch MUST NOT affect the
        // service-account delegation path (ADR-100).
        let team_repo = Arc::new(InMemoryTeamRepo::default());
        let membership_repo = Arc::new(InMemoryMembershipRepo::default());
        let state = state_with_repos(team_repo, membership_repo);
        let app = build_app(state, Some(service_account_identity()));

        let req = HttpRequest::builder()
            .uri("/v1/agents")
            .header("x-tenant-id", "u-some-tenant")
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(app, req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "u-some-tenant");
    }

    /// aegis-architecture ITEM-344: a request enters a team by
    /// [`consumer_team_tenant`] or [`key_workspace_tenant`], which hold it to
    /// the team's suspension. A way in that asks for the membership itself
    /// would miss that, so no other file of the presentation layer does.
    #[test]
    fn no_other_way_into_a_team_reads_a_membership() {
        fn read(dir: &std::path::Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    read(&path, found);
                } else if path.extension().is_some_and(|e| e == "rs")
                    && std::fs::read_to_string(&path)
                        .unwrap()
                        .contains(concat!(".is_active_", "member("))
                {
                    found.push(path.file_name().unwrap().to_string_lossy().into_owned());
                }
            }
        }
        let presentation =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/presentation");
        let mut found = Vec::new();
        read(&presentation, &mut found);
        assert_eq!(found, ["tenant_middleware.rs"]);
    }

    // ----- ADR-111 Phase 4 colony suspension gate -----

    /// Build a team that is Active on the Business tier with `user-1` as the
    /// sole active owner-member. Returns (repo, membership_repo, team_slug,
    /// team_id, tenant_id).
    fn suspended_team_fixture() -> (
        Arc<InMemoryTeamRepo>,
        Arc<InMemoryMembershipRepo>,
        String,
        TeamId,
        TenantId,
    ) {
        let team_repo = Arc::new(InMemoryTeamRepo::default());
        let membership_repo = Arc::new(InMemoryMembershipRepo::default());

        let mut team = Team::provision(
            "Acme".into(),
            "user-1".into(),
            crate::domain::tenancy::TenantTier::Business,
        )
        .unwrap();
        team.suspend().unwrap();
        let _ = team.take_events();
        let slug = team.slug.as_str().to_string();
        let team_id = team.id;
        let tenant_id = team.tenant_id.clone();
        team_repo.insert(team);
        membership_repo.insert(Membership::new_active(
            team_id,
            "user-1".into(),
            MembershipRole::Owner,
        ));
        (team_repo, membership_repo, slug, team_id, tenant_id)
    }

    /// Build a router whose test handler accepts arbitrary method + path,
    /// so we can exercise the suspension gate against billing / team /
    /// other routes.
    fn build_suspension_app(
        state: TenantMiddlewareState,
        identity: Option<UserIdentity>,
    ) -> Router {
        let handler = |req: Request| async move {
            let tid = req
                .extensions()
                .get::<TenantId>()
                .cloned()
                .unwrap_or_else(TenantId::default);
            tid.as_str().to_string()
        };

        let router = Router::new()
            .route("/v1/agents", get(handler))
            .route("/v1/billing/portal", axum::routing::post(handler))
            .fallback(handler)
            .layer(axum::middleware::from_fn_with_state(
                state,
                tenant_context_middleware,
            ));

        if let Some(identity) = identity {
            router.layer(axum::middleware::from_fn(
                move |mut req: Request, next: Next| {
                    let identity = identity.clone();
                    async move {
                        req.extensions_mut().insert(identity);
                        next.run(req).await
                    }
                },
            ))
        } else {
            router
        }
    }

    #[tokio::test]
    async fn suspended_team_tenant_request_returns_402() {
        let (team_repo, membership_repo, slug, _team_id, _tenant_id) = suspended_team_fixture();
        let state = state_with_repos(team_repo, membership_repo);
        let app = build_suspension_app(state, Some(consumer_identity("user-1")));

        let req = HttpRequest::builder()
            .uri("/v1/agents")
            .header("x-tenant-id", slug)
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(app, req).await;
        assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
        assert!(
            body.contains("colony_suspended"),
            "expected colony_suspended in body, got: {body}"
        );
        assert!(body.contains("owner_subscription_below_business"));
    }

    #[tokio::test]
    async fn suspended_team_tenant_allows_billing_portal() {
        // Recovery allowlist: POST /v1/billing/portal must remain reachable
        // so the owner can restore a Business subscription.
        let (team_repo, membership_repo, slug, _team_id, tenant_id) = suspended_team_fixture();
        let state = state_with_repos(team_repo, membership_repo);
        let app = build_suspension_app(state, Some(consumer_identity("user-1")));

        let req = HttpRequest::builder()
            .method(Method::POST)
            .uri("/v1/billing/portal")
            .header("x-tenant-id", slug)
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(app, req).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "billing portal must bypass suspension gate, got {status} body={body}"
        );
        assert_eq!(body, tenant_id.as_str());
    }

    /// The worker's call for a due time is let in to a suspended workspace,
    /// where the time is recorded as skipped (ADR-111, Update
    /// `a-plan-ends-2026-12-23`, E4). Nothing else of the worker's is, and no
    /// person's call is.
    #[tokio::test]
    async fn only_the_call_for_a_due_time_reaches_a_suspended_workspace() {
        let fire = "/v1/internal/schedules/abc/fire";
        for (who, method, uri, open) in [
            (service_account_identity(), Method::POST, fire, true),
            (service_account_identity(), Method::GET, fire, false),
            (
                service_account_identity(),
                Method::POST,
                "/v1/internal/schedules/a/b/fire",
                false,
            ),
            (
                service_account_identity(),
                Method::POST,
                "/v1/schedules/abc/run",
                false,
            ),
            (consumer_identity("user-1"), Method::POST, fire, false),
        ] {
            for by_an_operator in [false, true] {
                let (team_repo, membership_repo, slug, _, _) = suspended_team_fixture();
                let mut state = state_with_repos(team_repo, membership_repo);
                if by_an_operator {
                    state.tenant_repo = registry(&[(slug.as_str(), TenantStatus::Suspended)]);
                }
                let app = build_suspension_app(state, Some(who.clone()));
                let req = HttpRequest::builder()
                    .method(method.clone())
                    .uri(uri)
                    .header("x-tenant-id", slug)
                    .body(Body::empty())
                    .unwrap();
                let (status, body) = call(app, req).await;
                assert_eq!(
                    status == StatusCode::OK,
                    open,
                    "{method} {uri} by {}: {status} {body}",
                    who.sub
                );
            }
        }
    }

    /// aegis-architecture ITEM-33: a suspended team's people list their teams,
    /// which says why the team is closed, and reach billing. They read its
    /// webhook sources, each shown as paused (ITEM-402). Its members, its
    /// invitations, its settings and every write stay closed.
    #[tokio::test]
    async fn a_suspended_team_opens_its_teams_its_sources_and_billing_alone() {
        for (method, uri, open) in [
            (Method::GET, "/v1/webhook-sources", true),
            (Method::POST, "/v1/webhook-sources", false),
            (Method::DELETE, "/v1/webhook-sources/ci", false),
            (Method::GET, "/v1/colony/teams", true),
            (Method::GET, "/v1/billing/subscription", true),
            (Method::POST, "/v1/billing/checkout", true),
            (Method::POST, "/v1/colony/teams", false),
            (Method::GET, "/v1/colony/members", false),
            (Method::GET, "/v1/colony/invitations", false),
            (Method::GET, "/v1/colony/saml", false),
            (Method::DELETE, "/v1/colony/teams/some-team", false),
            (Method::GET, "/v1/colony/teams/some-team", false),
            (Method::GET, "/v1/billingx", false),
        ] {
            let (team_repo, membership_repo, slug, _team_id, _tenant_id) = suspended_team_fixture();
            let state = state_with_repos(team_repo, membership_repo);
            let app = build_suspension_app(state, Some(consumer_identity("user-1")));
            let req = HttpRequest::builder()
                .method(method.clone())
                .uri(uri)
                .header("x-tenant-id", slug)
                .body(Body::empty())
                .unwrap();
            let (status, _body) = call(app, req).await;
            let expected = if open {
                StatusCode::OK
            } else {
                StatusCode::PAYMENT_REQUIRED
            };
            assert_eq!(status, expected, "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn active_team_tenant_request_passes_gate() {
        // Regression guard: gate must only fire for Suspended teams —
        // Active teams pass through untouched.
        let team_repo = Arc::new(InMemoryTeamRepo::default());
        let membership_repo = Arc::new(InMemoryMembershipRepo::default());
        let mut team = Team::provision(
            "Acme".into(),
            "user-1".into(),
            crate::domain::tenancy::TenantTier::Business,
        )
        .unwrap();
        let _ = team.take_events();
        let slug = team.slug.as_str().to_string();
        let tenant_id = team.tenant_id.clone();
        let team_id = team.id;
        team.status = TeamStatus::Active;
        team_repo.insert(team);
        membership_repo.insert(Membership::new_active(
            team_id,
            "user-1".into(),
            MembershipRole::Owner,
        ));

        let state = state_with_repos(team_repo, membership_repo);
        let app = build_suspension_app(state, Some(consumer_identity("user-1")));

        let req = HttpRequest::builder()
            .uri("/v1/agents")
            .header("x-tenant-id", slug)
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(app, req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, tenant_id.as_str());
    }

    /// What each caller is answered in `team`'s workspace, by status and
    /// body: the resolved tenant when let in. The four ways in through the
    /// middleware, and a call on an API key stored in the team.
    async fn every_caller_in(
        state: &TenantMiddlewareState,
        team: &Team,
    ) -> HashMap<&'static str, (StatusCode, String)> {
        let slug = team.slug.as_str();
        let own_realm = UserIdentity {
            sub: "realm-user".into(),
            realm_slug: format!("team-{slug}"),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::TenantUser {
                tenant_slug: slug.to_string(),
            },
        };
        let mut answers = HashMap::new();
        for (who, identity, header) in [
            ("member", consumer_identity("user-1"), Some("x-tenant-id")),
            (
                "service account",
                service_account_identity(),
                Some("x-tenant-id"),
            ),
            ("operator", operator_identity(), Some("x-aegis-tenant")),
            ("own realm", own_realm, None),
        ] {
            let mut request = HttpRequest::builder().uri("/v1/agents");
            if let Some(header) = header {
                request = request.header(header, slug);
            }
            let app = build_app(state.clone(), Some(identity));
            let answer = call(app, request.body(Body::empty()).unwrap()).await;
            answers.insert(who, answer);
        }
        let key = key_workspace_tenant(
            state,
            &consumer_identity("user-1"),
            &TenantId::consumer(),
            slug,
            None,
            &Method::POST,
            "/v1/seal/attest",
        )
        .await;
        let answer = match key {
            Ok(tenant) => (
                StatusCode::OK,
                tenant.expect("a team workspace").as_str().to_string(),
            ),
            Err(refusal) => {
                let response = refusal.into_response();
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap();
                (status, String::from_utf8(body.to_vec()).unwrap())
            }
        };
        answers.insert("key", answer);
        answers
    }

    const EVERY_CALLER: [&str; 5] = ["member", "service account", "operator", "own realm", "key"];

    /// ADR-111: whoever acts in a team is answered 500 while the team's
    /// status cannot be read, before any handler runs, and is let in once it
    /// can be read again.
    #[tokio::test]
    async fn every_caller_is_answered_500_while_a_teams_status_cannot_be_read() {
        let (team_repo, _, state, team) = member_of_a_team();
        team_repo
            .tenant_reads_fail
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let answers = every_caller_in(&state, &team).await;
        for who in EVERY_CALLER {
            let (status, body) = &answers[who];
            assert_eq!(*status, StatusCode::INTERNAL_SERVER_ERROR, "{who}: {body}");
            assert_eq!(body, r#"{"error":"internal"}"#, "{who}");
        }

        team_repo
            .tenant_reads_fail
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let answers = every_caller_in(&state, &team).await;
        for who in EVERY_CALLER {
            let (status, body) = &answers[who];
            assert_eq!(*status, StatusCode::OK, "{who}: {body}");
            assert_eq!(body, team.tenant_id.as_str(), "{who}");
        }
    }

    /// The recovery routes are not gated, so they do not depend on the
    /// team's status being readable.
    #[tokio::test]
    async fn a_recovery_route_answers_while_a_teams_status_cannot_be_read() {
        let (team_repo, _, state, team) = member_of_a_team();
        team_repo
            .tenant_reads_fail
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let app = build_suspension_app(state, Some(consumer_identity("user-1")));
        let req = HttpRequest::builder()
            .method(Method::POST)
            .uri("/v1/billing/portal")
            .header("x-tenant-id", team.slug.as_str())
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(app, req).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, team.tenant_id.as_str());
    }

    /// A node with no team store cannot read any team's status: 500 for
    /// whoever reaches the gate. A member's switch and a key are refused
    /// before it, as not a member. A tenant that is no team is not asked.
    #[tokio::test]
    async fn a_node_with_no_team_store_answers_500_in_a_team() {
        let (_, _, state, team) = member_of_a_team();
        let state = TenantMiddlewareState {
            team_repo: None,
            membership_repo: None,
            ..state
        };
        let answers = every_caller_in(&state, &team).await;
        for who in ["service account", "operator", "own realm"] {
            let (status, body) = &answers[who];
            assert_eq!(*status, StatusCode::INTERNAL_SERVER_ERROR, "{who}: {body}");
            assert_eq!(body, r#"{"error":"internal"}"#, "{who}");
        }
        for who in ["member", "key"] {
            let (status, body) = &answers[who];
            assert_eq!(*status, StatusCode::FORBIDDEN, "{who}: {body}");
        }

        let app = build_app(state, Some(service_account_identity()));
        let req = HttpRequest::builder()
            .uri("/v1/agents")
            .header("x-tenant-id", "u-some-tenant")
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(app, req).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, "u-some-tenant");
    }

    /// A team tenant the store answers has no team was read, and is not
    /// suspended: an operator, while the registry holds the tenant as active,
    /// and a service account still reach what is left in it. A person's switch
    /// and a key are refused.
    #[tokio::test]
    async fn a_tenant_whose_team_is_gone_stays_open_to_operators_and_services() {
        let (team_repo, _, state, team) = member_of_a_team();
        team_repo.delete(&team.id).await.unwrap();
        let answers = every_caller_in(&state, &team).await;
        for who in ["service account", "operator"] {
            let (status, body) = &answers[who];
            assert_eq!(*status, StatusCode::OK, "{who}: {body}");
            assert_eq!(body, team.tenant_id.as_str(), "{who}");
        }
        for who in ["member", "key"] {
            let (status, body) = &answers[who];
            assert_eq!(*status, StatusCode::FORBIDDEN, "{who}: {body}");
        }
    }

    /// AEGIS ADR-100 D3: a service account naming a tenant that does not
    /// exist, a team's among them, is let through to that tenant like any
    /// other. No answer here says whether the tenant exists.
    #[tokio::test]
    async fn a_service_account_naming_an_unknown_tenant_is_not_told_so() {
        for unknown in [
            "u-nobody".to_string(),
            format!("t-{}", uuid::Uuid::new_v4()),
        ] {
            let state = state_with_repos(
                Arc::new(InMemoryTeamRepo::default()),
                Arc::new(InMemoryMembershipRepo::default()),
            );
            let app = build_app(state, Some(service_account_identity()));

            let req = HttpRequest::builder()
                .uri("/v1/agents")
                .header("x-tenant-id", &unknown)
                .body(Body::empty())
                .unwrap();
            let (status, body) = call(app, req).await;
            assert_eq!(status, StatusCode::OK, "{unknown}: {body}");
            assert_eq!(body, unknown);
        }
    }

    #[tokio::test]
    async fn operator_with_x_aegis_tenant_still_overrides() {
        // Regression guard: the admin cross-tenant path must still function.
        let team_repo = Arc::new(InMemoryTeamRepo::default());
        let membership_repo = Arc::new(InMemoryMembershipRepo::default());
        let mut state = state_with_repos(team_repo, membership_repo);
        state.tenant_repo = registry(&[("u-target", TenantStatus::Active)]);

        let (status, body) = an_administrator_naming(&state, Some("u-target")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "u-target");
    }

    /// What an administrator is answered who names `named` in
    /// `X-Aegis-Tenant`: the resolved tenant when the request goes on.
    async fn an_administrator_naming(
        state: &TenantMiddlewareState,
        named: Option<&str>,
    ) -> (StatusCode, String) {
        let mut request = HttpRequest::builder().uri("/v1/agents");
        if let Some(named) = named {
            request = request.header("x-aegis-tenant", named);
        }
        let app = build_app(state.clone(), Some(operator_identity()));
        call(app, request.body(Body::empty()).unwrap()).await
    }

    /// ADR-056 §Admin Cross-Tenant Access: the tenant an administrator names
    /// exists and is active. Any other is answered 400 with the reason, and
    /// the request is not served in their own tenant instead.
    #[tokio::test]
    async fn an_administrator_names_a_tenant_that_exists_and_is_active() {
        let mut state = state_with_repos(
            Arc::new(InMemoryTeamRepo::default()),
            Arc::new(InMemoryMembershipRepo::default()),
        );
        state.tenant_repo = registry(&[
            ("u-active", TenantStatus::Active),
            ("u-suspended", TenantStatus::Suspended),
            ("u-deleted", TenantStatus::Deleted),
        ]);

        let (status, body) = an_administrator_naming(&state, Some("u-active")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, "u-active");

        for (named, reason) in [
            ("u-suspended", "unknown_or_inactive_tenant"),
            ("u-deleted", "unknown_or_inactive_tenant"),
            ("u-unknown", "unknown_or_inactive_tenant"),
            ("Bad Slug!", "invalid_tenant_slug"),
        ] {
            let (status, body) = an_administrator_naming(&state, Some(named)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{named}: {body}");
            assert!(body.contains(reason), "{named}: {body}");
        }
    }

    /// A registry that cannot be read is a fault of this node; a node that
    /// has none answers that it cannot look the tenant up. Without the header
    /// an administrator acts in their own tenant either way.
    #[tokio::test]
    async fn an_administrators_tenant_is_looked_up_or_the_answer_says_why_not() {
        let mut state = state_with_repos(
            Arc::new(InMemoryTeamRepo::default()),
            Arc::new(InMemoryMembershipRepo::default()),
        );
        let (status, body) = an_administrator_naming(&state, Some("u-target")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(body.contains("tenant_registry_unavailable"), "{body}");

        let (status, body) = an_administrator_naming(&state, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, TenantId::system().as_str());

        state.tenant_repo = Some(Arc::new(Tenants(None)));
        let (status, body) = an_administrator_naming(&state, Some("u-target")).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert!(body.contains("tenant_lookup_failed"), "{body}");
    }
}

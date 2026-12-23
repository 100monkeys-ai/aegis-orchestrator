// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `/v1/workspace-secrets/{path}` (AEGIS ADR-157 D4): store a secret a
//! workflow's container step names as `((secret.PATH#FIELD))`. Values are
//! write-only: a read answers field names alone.
//!
//! Who may write: in a person's workspace, that person; in a team's
//! workspace, the team's owner or an admin. A Member writes a team secret
//! only through the approval card of `aegis.secret.write` (AEGIS ADR-166),
//! never by this route, which would let them replace a secret the team's
//! admins rely on (aegis-architecture ITEM-40). Any member may list a
//! secret's field names. Every write, answered or refused, writes a vault
//! audit row (`vault.secret_written`, ADR-150 V7).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use axum::{
    extract::{Extension, Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;

use aegis_orchestrator_core::domain::iam::UserIdentity;
use aegis_orchestrator_core::domain::secrets::{AccessContext, SecretsError, SensitiveString};
use aegis_orchestrator_core::domain::shared_kernel::TenantId;
use aegis_orchestrator_core::domain::team::{
    MembershipRepository, MembershipRole, MembershipStatus, TeamRepository,
};
use aegis_orchestrator_core::domain::vault_audit::{
    append_after_act, BindingAuditState, VaultAction, VaultAuditRow, VaultAuditSink, VaultCaller,
    OUTCOME_ANSWERED,
};
use aegis_orchestrator_core::domain::workspace_secrets::SecretRef;
use aegis_orchestrator_core::infrastructure::secrets_manager::SecretsManager;

/// The state of `/v1/workspace-secrets/{path}`.
#[derive(Clone)]
pub(crate) struct WorkspaceSecretsState {
    pub(crate) secrets_manager: Arc<SecretsManager>,
    /// Where the vault's audit rows go (AEGIS ADR-150 V7).
    pub(crate) audit: Arc<dyn VaultAuditSink>,
    /// The teams, to find the one the request acts in.
    pub(crate) teams: Option<Arc<dyn TeamRepository>>,
    /// The memberships, for the caller's role in that team.
    pub(crate) memberships: Option<Arc<dyn MembershipRepository>>,
}

/// `/v1/workspace-secrets/{path}`, over its own narrow state; merged by
/// `router::create_router` beneath the authentication layers.
pub(crate) fn workspace_secrets_router(state: WorkspaceSecretsState) -> Router {
    Router::new()
        .route(
            "/v1/workspace-secrets/{*path}",
            get(get_workspace_secret_handler).put(put_workspace_secret_handler),
        )
        .with_state(state)
}

/// The actor of a request that came with no identity.
const ANONYMOUS: &str = "anonymous";

type Answer = (StatusCode, Json<serde_json::Value>);

fn bad(message: impl Into<String>) -> Answer {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": "workspace_secret", "message": message.into() })),
    )
}

/// The location of `path` in the workspace's own store, refusing a tenant
/// that is no workspace's and a path outside `secrets/`.
fn location(
    tenant: &TenantId,
    path: &str,
) -> Result<aegis_orchestrator_core::domain::secrets::SecretPath, Answer> {
    if !(tenant.is_team() || tenant.as_str().starts_with("u-")) {
        return Err(bad(
            "workspace secrets belong to a person's or a team's workspace",
        ));
    }
    let r = SecretRef::parse(&format!("{path}#f")).ok_or_else(|| {
        bad(format!(
            "{path:?} must be segments of letters, digits, '-', '_' or '.', with no '..'"
        ))
    })?;
    Ok(r.location(tenant))
}

#[derive(Debug, Deserialize)]
pub(crate) struct PutBody {
    fields: BTreeMap<String, String>,
}

/// Refuse a caller who is not the team's owner or an admin. Fails closed
/// when the team or the membership cannot be read.
async fn require_owner_or_admin(
    state: &WorkspaceSecretsState,
    team: &TenantId,
    sub: &str,
) -> Result<(), (&'static str, Answer)> {
    let unavailable = || {
        (
            "membership_unavailable",
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "error": "membership_unavailable",
                    "message": "Your role in this team could not be read, so the secret was not written."
                })),
            ),
        )
    };
    let refused = || {
        (
            "workspace_secret_role",
            (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": "workspace_secret_role",
                    "message": "Only the team's owner or an admin can write a team secret here; a member asks for it through the approval card."
                })),
            ),
        )
    };
    let (Some(teams), Some(memberships)) = (state.teams.as_ref(), state.memberships.as_ref())
    else {
        return Err(unavailable());
    };
    let team = match teams.find_by_tenant_id(team).await {
        Ok(Some(team)) => team,
        Ok(None) => return Err(refused()),
        Err(_) => return Err(unavailable()),
    };
    let role = memberships
        .find_by_team(&team.id)
        .await
        .map_err(|_| unavailable())?
        .into_iter()
        .find(|m| m.user_id == sub && m.status == MembershipStatus::Active)
        .map(|m| m.role);
    match role {
        Some(MembershipRole::Owner | MembershipRole::Admin) => Ok(()),
        Some(MembershipRole::Member) | None => Err(refused()),
    }
}

/// Write the audit row of one write: who, where (the secret's path in the
/// workspace's store; the bare path when it has none) and its outcome.
async fn audit_write(
    state: &WorkspaceSecretsState,
    actor: &str,
    tenant: Option<&TenantId>,
    path: &str,
    outcome: &str,
) {
    let (mount, at) = match tenant.and_then(|t| location(t, path).ok()) {
        Some(at) => (at.effective_mount(), at.path().to_string()),
        None => (String::new(), path.to_string()),
    };
    append_after_act(
        state.audit.as_ref(),
        VaultAuditRow::secret_path(
            actor,
            VaultAction::SecretWritten,
            &mount,
            &at,
            &BindingAuditState {
                caller: VaultCaller::Session,
                tenant_id: tenant.map(|t| t.as_str().to_string()),
                provider: None,
                binding_type: None,
                purpose: None,
                outcome: outcome.to_string(),
                execution_id: None,
            },
        ),
    )
    .await;
}

pub(crate) async fn put_workspace_secret_handler(
    State(state): State<WorkspaceSecretsState>,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
    Path(path): Path<String>,
    Json(body): Json<PutBody>,
) -> Result<impl IntoResponse, Answer> {
    let tenant = tenant.map(|t| t.0);
    let identity = match super::require_identity(identity.as_ref().map(|e| &e.0)) {
        Ok(identity) => identity.clone(),
        Err(refusal) => {
            audit_write(
                &state,
                ANONYMOUS,
                tenant.as_ref(),
                &path,
                "authentication_required",
            )
            .await;
            return Err(refusal);
        }
    };
    let answer = write(&state, &identity.sub, tenant.as_ref(), &path, body).await;
    let outcome = match &answer {
        Ok(()) => OUTCOME_ANSWERED,
        Err((code, _)) => *code,
    };
    audit_write(&state, &identity.sub, tenant.as_ref(), &path, outcome).await;
    answer
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(|(_, refusal)| refusal)
}

/// Write `body` at `path` in the request's workspace as `sub`, or the
/// refusal's code and answer.
async fn write(
    state: &WorkspaceSecretsState,
    sub: &str,
    tenant: Option<&TenantId>,
    path: &str,
    body: PutBody,
) -> Result<(), (&'static str, Answer)> {
    let Some(tenant) = tenant else {
        return Err((
            "bad_request",
            bad("workspace secrets belong to a person's or a team's workspace"),
        ));
    };
    let at = location(tenant, path).map_err(|a| ("bad_request", a))?;
    if tenant.is_team() {
        require_owner_or_admin(state, tenant, sub).await?;
    }
    if body.fields.is_empty() {
        return Err(("bad_request", bad("a secret needs at least one field")));
    }
    for name in body.fields.keys() {
        if SecretRef::parse(&format!("x#{name}")).is_none() {
            return Err((
                "bad_request",
                bad(format!(
                    "field {name:?} must be letters, digits, '-' or '_'"
                )),
            ));
        }
    }
    let fields: HashMap<String, SensitiveString> = body
        .fields
        .into_iter()
        .map(|(k, v)| (k, SensitiveString::new(v)))
        .collect();
    state
        .secrets_manager
        .write_secret(&at.effective_mount(), at.path(), fields, &AccessContext::system("aegis-workspace-secrets"))
        .await
        .map_err(|_| {
            (
                "store_unavailable",
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({ "error": "workspace_secret", "message": format!("secrets/{path} could not be written") })),
                ),
            )
        })
}

/// The field names stored at `path`, never their values.
pub(crate) async fn get_workspace_secret_handler(
    State(state): State<WorkspaceSecretsState>,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
    Path(path): Path<String>,
) -> Result<impl IntoResponse, Answer> {
    super::require_identity(identity.as_ref().map(|e| &e.0))?;
    let Some(Extension(tenant)) = tenant else {
        return Err(bad(
            "workspace secrets belong to a person's or a team's workspace",
        ));
    };
    let at = location(&tenant, &path)?;
    match state
        .secrets_manager
        .read_secret(
            &at.effective_mount(),
            at.path(),
            &AccessContext::system("aegis-workspace-secrets"),
        )
        .await
    {
        Ok(fields) => Ok(Json(
            json!({ "path": path, "fields": fields.into_keys().collect::<Vec<_>>() }),
        )),
        Err(SecretsError::SecretNotFound { .. }) => Err((
            StatusCode::NOT_FOUND,
            Json(
                json!({ "error": "workspace_secret", "message": format!("no secret at secrets/{path}") }),
            ),
        )),
        Err(_) => Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(
                json!({ "error": "workspace_secret", "message": format!("secrets/{path} could not be read") }),
            ),
        )),
    }
}

#[cfg(test)]
#[path = "workspace_secrets_tests.rs"]
mod workspace_secrets_tests;

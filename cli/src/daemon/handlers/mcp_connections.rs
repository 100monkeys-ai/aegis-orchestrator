// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! MCP clients connected to Zaru by OAuth through Keycloak (Zaru ADR-0088
//! O5, O6, O7; migration 075).
//!
//! Routes:
//!   GET    /v1/mcp-connections           — the person's connections
//!   PATCH  /v1/mcp-connections/{id}      — change a connection's workspace or profile
//!   DELETE /v1/mcp-connections/{id}      — revoke a connection
//!   POST   /v1/mcp-connections/resolve   — the connection a call is on (MCP server)
//!
//! A connection is a person (`sub`) and a client (`azp`) that registered
//! itself with Keycloak and was consented to there. Its first call records
//! it in the person's own workspace with no profile, so it reaches none of
//! their connections until they choose a workspace and a profile under
//! Settings › Connected clients. Every call is resolved again: the person
//! must still be an active member of a team workspace (refused, never moved
//! to another), and a revoked connection is refused even while its access
//! token lives. Revoking also deletes the person's Keycloak consent for the
//! client, which ends its offline session, so its refresh token stops too.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::{Extension, Json};
use chrono::{DateTime, Utc};
use uuid::Uuid;

use aegis_orchestrator_core::domain::events::IamEvent;
use aegis_orchestrator_core::domain::iam::{resolve_effective_tenant, UserIdentity};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::iam::keycloak_admin_client::KeycloakAdminClient;
use aegis_orchestrator_core::infrastructure::repositories::postgres_mcp_connection::{
    McpConnectionRow, PostgresMcpConnectionRepository,
};
use aegis_orchestrator_core::presentation::keycloak_auth::{
    is_connection_scope, ScopeGuard, TokenClaims,
};
use aegis_orchestrator_core::presentation::tenant_middleware::{
    key_workspace_team, KeyWorkspaceRefusal, TenantMiddlewareState,
};

use crate::daemon::handlers::api_keys::{
    checked_profile, profile_names, workspace_refused, KeyProfiles, PROFILE_REFUSAL,
    WORKSPACE_REFUSAL,
};
use crate::daemon::state::AppState;

/// How long a dynamically registered client may stand unused before the
/// purge deletes it (Zaru ADR-0088 O3).
pub(crate) const PURGE_AFTER_HOURS: i64 = 24;

/// The sentence a call on a connection is refused with when its person is
/// no longer an active member of its team workspace.
pub(crate) fn not_member_sentence(team: &str) -> String {
    format!(
        "This connection acts in the team workspace {team}, which you are no longer a member of. Choose another workspace for it on the Connected clients page in Zaru."
    )
}

// ── The caller of a connection ───────────────────────────────────────────────

/// The person and client a connection token names: its `sub`, the realm
/// that signed it, its `azp`, when it was issued, and the person's own
/// workspace.
#[derive(Debug, Clone)]
pub(crate) struct ConnectionCaller {
    pub(crate) sub: String,
    pub(crate) realm: String,
    pub(crate) client_id: String,
    pub(crate) issued_at: DateTime<Utc>,
    pub(crate) personal: TenantId,
}

impl ConnectionCaller {
    /// The caller, when `claims` are a connection token's (its `scope`
    /// holds `zaru-mcp`, and it names a client and its time of issue).
    pub(crate) fn from_claims(identity: &UserIdentity, claims: &serde_json::Value) -> Option<Self> {
        let scope = claims.get("scope").and_then(|v| v.as_str()).unwrap_or("");
        if !is_connection_scope(scope) {
            return None;
        }
        let client_id = claims.get("azp").and_then(|v| v.as_str())?.to_string();
        let issued_at = DateTime::from_timestamp(claims.get("iat").and_then(|v| v.as_i64())?, 0)?;
        Some(Self {
            sub: identity.sub.clone(),
            realm: identity.realm_slug.clone(),
            client_id,
            issued_at,
            personal: resolve_effective_tenant(Some(identity), None),
        })
    }
}

// ── The stores ───────────────────────────────────────────────────────────────

/// The `mcp_connections` and `mcp_registered_clients` queries; implemented
/// by [`PostgresMcpConnectionRepository`], substituted in tests.
#[async_trait::async_trait]
pub(crate) trait McpConnectionStore: Send + Sync {
    async fn list_for_user(&self, user_id: &str) -> Result<Vec<McpConnectionRow>, String>;
    async fn latest(
        &self,
        user_id: &str,
        client_id: &str,
    ) -> Result<Option<McpConnectionRow>, String>;
    async fn record(&self, row: &McpConnectionRow) -> Result<McpConnectionRow, String>;
    async fn touch(&self, id: Uuid) -> Result<(), String>;
    async fn set_choice(
        &self,
        id: Uuid,
        user_id: &str,
        workspace: &str,
        profile_id: Option<Uuid>,
    ) -> Result<bool, String>;
    async fn revoke(&self, id: Uuid, user_id: &str) -> Result<Option<McpConnectionRow>, String>;
    async fn client_in_use(&self, client_id: &str) -> Result<bool, String>;
    async fn first_seen(&self, realm: &str, client_id: &str) -> Result<DateTime<Utc>, String>;
    async fn forget_client(&self, realm: &str, client_id: &str) -> Result<(), String>;
}

#[async_trait::async_trait]
impl McpConnectionStore for PostgresMcpConnectionRepository {
    async fn list_for_user(&self, user_id: &str) -> Result<Vec<McpConnectionRow>, String> {
        PostgresMcpConnectionRepository::list_for_user(self, user_id)
            .await
            .map_err(|e| e.to_string())
    }
    async fn latest(
        &self,
        user_id: &str,
        client_id: &str,
    ) -> Result<Option<McpConnectionRow>, String> {
        PostgresMcpConnectionRepository::latest(self, user_id, client_id)
            .await
            .map_err(|e| e.to_string())
    }
    async fn record(&self, row: &McpConnectionRow) -> Result<McpConnectionRow, String> {
        PostgresMcpConnectionRepository::record(self, row)
            .await
            .map_err(|e| e.to_string())
    }
    async fn touch(&self, id: Uuid) -> Result<(), String> {
        PostgresMcpConnectionRepository::touch(self, id)
            .await
            .map_err(|e| e.to_string())
    }
    async fn set_choice(
        &self,
        id: Uuid,
        user_id: &str,
        workspace: &str,
        profile_id: Option<Uuid>,
    ) -> Result<bool, String> {
        PostgresMcpConnectionRepository::set_choice(self, id, user_id, workspace, profile_id)
            .await
            .map_err(|e| e.to_string())
    }
    async fn revoke(&self, id: Uuid, user_id: &str) -> Result<Option<McpConnectionRow>, String> {
        PostgresMcpConnectionRepository::revoke(self, id, user_id)
            .await
            .map_err(|e| e.to_string())
    }
    async fn client_in_use(&self, client_id: &str) -> Result<bool, String> {
        PostgresMcpConnectionRepository::client_in_use(self, client_id)
            .await
            .map_err(|e| e.to_string())
    }
    async fn first_seen(&self, realm: &str, client_id: &str) -> Result<DateTime<Utc>, String> {
        PostgresMcpConnectionRepository::first_seen(self, realm, client_id)
            .await
            .map_err(|e| e.to_string())
    }
    async fn forget_client(&self, realm: &str, client_id: &str) -> Result<(), String> {
        PostgresMcpConnectionRepository::forget_client(self, realm, client_id)
            .await
            .map_err(|e| e.to_string())
    }
}

/// What the connection routes ask of Keycloak's admin API; implemented by
/// [`KeycloakAdminClient`], substituted in tests.
#[async_trait::async_trait]
pub(crate) trait ConnectionKeycloak: Send + Sync {
    /// The client's display name, by `clientId`.
    async fn client_name(&self, realm: &str, client_id: &str) -> Result<Option<String>, String>;
    /// Delete the person's consent for the client, ending its offline
    /// sessions.
    async fn delete_consent(
        &self,
        realm: &str,
        user_id: &str,
        client_id: &str,
    ) -> Result<(), String>;
    /// The realm's clients: (internal id, `clientId`, name).
    async fn clients(&self, realm: &str) -> Result<Vec<(String, String, Option<String>)>, String>;
    async fn has_sessions(&self, realm: &str, internal_id: &str) -> Result<bool, String>;
    async fn delete_client(&self, realm: &str, internal_id: &str) -> Result<(), String>;
    /// Whether the realm holds the user and lets them sign in: a tenant's
    /// or team's realm user is a member while the realm holds them.
    async fn user_active(&self, realm: &str, user_id: &str) -> Result<bool, String>;
}

#[async_trait::async_trait]
impl ConnectionKeycloak for KeycloakAdminClient {
    async fn client_name(&self, realm: &str, client_id: &str) -> Result<Option<String>, String> {
        let clients = self.list_clients(realm).await.map_err(|e| e.to_string())?;
        Ok(clients
            .into_iter()
            .find(|(_, id, _)| id == client_id)
            .and_then(|(_, _, name)| name))
    }
    async fn delete_consent(
        &self,
        realm: &str,
        user_id: &str,
        client_id: &str,
    ) -> Result<(), String> {
        self.delete_user_consent(realm, user_id, client_id)
            .await
            .map_err(|e| e.to_string())
    }
    async fn clients(&self, realm: &str) -> Result<Vec<(String, String, Option<String>)>, String> {
        self.list_clients(realm).await.map_err(|e| e.to_string())
    }
    async fn has_sessions(&self, realm: &str, internal_id: &str) -> Result<bool, String> {
        self.client_has_sessions(realm, internal_id)
            .await
            .map_err(|e| e.to_string())
    }
    async fn delete_client(&self, realm: &str, internal_id: &str) -> Result<(), String> {
        KeycloakAdminClient::delete_client(self, realm, internal_id)
            .await
            .map_err(|e| e.to_string())
    }
    async fn user_active(&self, realm: &str, user_id: &str) -> Result<bool, String> {
        Ok(self
            .get_user(realm, user_id)
            .await
            .map_err(|e| e.to_string())?
            .is_some_and(|user| user.enabled != Some(false)))
    }
}

// ── The answers ──────────────────────────────────────────────────────────────

/// The connection a call is on.
#[derive(Debug, PartialEq)]
pub(crate) enum ConnectionLookup {
    Active(McpConnectionRow),
    /// Revoked in Zaru after its token was issued.
    Revoked,
    /// A tenant's or team's realm user the realm no longer holds, or holds
    /// disabled.
    NotAMember,
}

/// The connection `caller` is on: the active one, or a new one recorded in
/// the person's own workspace with no profile when there is none or the
/// last was revoked before this token was issued.
pub(crate) async fn connection_for_call(
    store: &dyn McpConnectionStore,
    keycloak: Option<&dyn ConnectionKeycloak>,
    caller: &ConnectionCaller,
) -> Result<ConnectionLookup, String> {
    // A tenant's or team's realm user is a member of its workspace while
    // the realm holds them, enabled: asked of Keycloak on every call.
    if caller.realm.starts_with("tenant-") || caller.realm.starts_with("team-") {
        let keycloak =
            keycloak.ok_or("a realm user's membership cannot be confirmed: no Keycloak admin")?;
        if !keycloak.user_active(&caller.realm, &caller.sub).await? {
            return Ok(ConnectionLookup::NotAMember);
        }
    }
    match store.latest(&caller.sub, &caller.client_id).await? {
        Some(row) if row.revoked_at.is_none() => return Ok(ConnectionLookup::Active(row)),
        Some(row) if row.revoked_at.is_some_and(|at| caller.issued_at <= at) => {
            return Ok(ConnectionLookup::Revoked)
        }
        _ => {}
    }
    let client_name = match keycloak {
        Some(keycloak) => keycloak
            .client_name(&caller.realm, &caller.client_id)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "a connected client's name could not be read");
                None
            }),
        None => None,
    }
    .unwrap_or_else(|| caller.client_id.clone());
    let row = McpConnectionRow {
        id: Uuid::new_v4(),
        user_id: caller.sub.clone(),
        realm: caller.realm.clone(),
        client_id: caller.client_id.clone(),
        client_name,
        workspace_tenant_id: caller.personal.as_str().to_string(),
        profile_id: None,
        created_at: Utc::now(),
        last_used_at: None,
        revoked_at: None,
    };
    store.record(&row).await.map(ConnectionLookup::Active)
}

/// `POST /v1/mcp-connections/resolve`'s answer.
pub(crate) async fn resolve_answer(
    store: &dyn McpConnectionStore,
    keycloak: Option<&dyn ConnectionKeycloak>,
    teams: &TenantMiddlewareState,
    caller: Option<&ConnectionCaller>,
) -> (StatusCode, serde_json::Value) {
    let Some(caller) = caller else {
        return (
            StatusCode::FORBIDDEN,
            serde_json::json!({"error": "not_a_connection_token"}),
        );
    };
    let internal = |e: String| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({"error": e}),
        )
    };
    let row = match connection_for_call(store, keycloak, caller).await {
        Ok(ConnectionLookup::Active(row)) => row,
        Ok(ConnectionLookup::Revoked) => {
            return (
                StatusCode::UNAUTHORIZED,
                serde_json::json!({"error": "connection_revoked"}),
            )
        }
        Ok(ConnectionLookup::NotAMember) => {
            return (
                StatusCode::FORBIDDEN,
                serde_json::json!({
                    "error": "connection_workspace_not_member",
                    "message": not_member_sentence(caller.personal.as_str()),
                }),
            )
        }
        Err(e) => return internal(e),
    };
    match key_workspace_team(
        teams,
        &caller.sub,
        &caller.personal,
        &row.workspace_tenant_id,
    )
    .await
    {
        Ok(_) => {}
        Err(KeyWorkspaceRefusal::Internal) => return internal("internal".into()),
        Err(KeyWorkspaceRefusal::NotAMember(team)) => {
            return (
                StatusCode::FORBIDDEN,
                serde_json::json!({
                    "error": "connection_workspace_not_member",
                    "message": not_member_sentence(&team),
                }),
            )
        }
        Err(other) => {
            return (
                StatusCode::FORBIDDEN,
                serde_json::json!({"error": "connection_workspace_refused", "message": other.sentence()}),
            )
        }
    }
    if let Err(e) = store.touch(row.id).await {
        tracing::warn!(error = %e, "a connection's last use could not be noted");
    }
    (
        StatusCode::OK,
        serde_json::json!({
            "connection_id": row.id,
            "user_id": row.user_id,
            "client_id": row.client_id,
            "client_name": row.client_name,
            "workspace": row.workspace_tenant_id,
            "profile": row.profile_id,
        }),
    )
}

/// `GET /v1/mcp-connections`'s answer.
pub(crate) async fn list_answer(
    store: &dyn McpConnectionStore,
    profiles: Option<&dyn KeyProfiles>,
    owner: &UserIdentity,
) -> (StatusCode, serde_json::Value) {
    let rows = match store.list_for_user(&owner.sub).await {
        Ok(rows) => rows,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": e}),
            )
        }
    };
    let mut by_workspace: HashMap<String, HashMap<Uuid, String>> = HashMap::new();
    let mut list = Vec::new();
    for row in rows.iter().filter(|r| r.revoked_at.is_none()) {
        if !by_workspace.contains_key(&row.workspace_tenant_id) {
            match profile_names(profiles, owner, &row.workspace_tenant_id).await {
                Ok(names) => {
                    by_workspace.insert(row.workspace_tenant_id.clone(), names);
                }
                Err(answer) => return answer,
            }
        }
        list.push(connection_view(
            row,
            &by_workspace[&row.workspace_tenant_id],
        ));
    }
    let personal = resolve_effective_tenant(Some(owner), None);
    (
        StatusCode::OK,
        serde_json::json!({ "mcp_connections": list, "personal_workspace": personal.as_str() }),
    )
}

/// A connection as `GET /v1/mcp-connections` lists it.
fn connection_view(row: &McpConnectionRow, names: &HashMap<Uuid, String>) -> serde_json::Value {
    serde_json::json!({
        "id": row.id,
        "client_id": row.client_id,
        "client_name": row.client_name,
        "workspace": row.workspace_tenant_id,
        "profile": row.profile_id,
        "profile_name": row.profile_id.and_then(|id| names.get(&id).cloned()),
        "created_at": row.created_at,
        "last_used_at": row.last_used_at,
    })
}

/// `PATCH /v1/mcp-connections/{id}`'s answer.
pub(crate) async fn update_answer(
    store: &dyn McpConnectionStore,
    profiles: Option<&dyn KeyProfiles>,
    teams: &TenantMiddlewareState,
    identity: &UserIdentity,
    id: Uuid,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let refused = |error: &str| (StatusCode::BAD_REQUEST, serde_json::json!({"error": error}));
    let profile = match body.get("profile") {
        None => None,
        Some(serde_json::Value::Null) => Some(None),
        Some(serde_json::Value::String(raw)) => match Uuid::parse_str(raw) {
            Ok(id) => Some(Some(id)),
            Err(_) => return refused(PROFILE_REFUSAL),
        },
        Some(_) => return refused(PROFILE_REFUSAL),
    };
    let workspace = match body.get("workspace") {
        None => None,
        Some(serde_json::Value::String(named)) => Some(named.clone()),
        Some(_) => return refused(WORKSPACE_REFUSAL),
    };
    if profile.is_none() && workspace.is_none() {
        return refused(PROFILE_REFUSAL);
    }
    let not_found = || {
        (
            StatusCode::NOT_FOUND,
            serde_json::json!({"error": "Connection not found or already revoked"}),
        )
    };
    let internal = |e: String| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({"error": e}),
        )
    };
    let before = match store.list_for_user(&identity.sub).await {
        Ok(rows) => match rows
            .into_iter()
            .find(|r| r.id == id && r.revoked_at.is_none())
        {
            Some(row) => row,
            None => return not_found(),
        },
        Err(e) => return internal(e),
    };
    let target = match workspace {
        Some(workspace) => {
            let own = resolve_effective_tenant(Some(identity), None);
            if let Err(refusal) = key_workspace_team(teams, &identity.sub, &own, &workspace).await {
                return workspace_refused(refusal);
            }
            workspace
        }
        None => before.workspace_tenant_id.clone(),
    };
    let names = match profile_names(profiles, identity, &target).await {
        Ok(names) => names,
        Err(answer) => return answer,
    };
    // A workspace changed with no profile named clears the profile; a
    // profile alone keeps the workspace.
    let chosen = match profile {
        Some(chosen) => chosen,
        None if target == before.workspace_tenant_id => before.profile_id,
        None => None,
    };
    let chosen = match checked_profile(chosen, &names) {
        Ok(chosen) => chosen,
        Err(answer) => return answer,
    };
    match store.set_choice(id, &identity.sub, &target, chosen).await {
        Ok(true) => {}
        Ok(false) => return not_found(),
        Err(e) => return internal(e),
    }
    let mut after = before.clone();
    after.workspace_tenant_id = target;
    after.profile_id = chosen;
    if (&before.workspace_tenant_id, before.profile_id)
        != (&after.workspace_tenant_id, after.profile_id)
    {
        teams
            .event_bus
            .publish_iam_event(IamEvent::McpConnectionChanged {
                connection_id: id,
                user_id: identity.sub.clone(),
                client_id: before.client_id.clone(),
                from_workspace: before.workspace_tenant_id.clone(),
                to_workspace: after.workspace_tenant_id.clone(),
                from_profile: before.profile_id,
                to_profile: after.profile_id,
                changed_at: Utc::now(),
            });
    }
    (StatusCode::OK, connection_view(&after, &names))
}

/// `DELETE /v1/mcp-connections/{id}`'s answer.
pub(crate) async fn revoke_answer(
    store: &dyn McpConnectionStore,
    keycloak: Option<&dyn ConnectionKeycloak>,
    identity: &UserIdentity,
    id: Uuid,
) -> (StatusCode, serde_json::Value) {
    let row = match store.revoke(id, &identity.sub).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                serde_json::json!({"error": "Connection not found or already revoked"}),
            )
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": e}),
            )
        }
    };
    // The revoke holds from the next call whatever Keycloak answers; the
    // consent's deletion ends the client's offline session, so its refresh
    // token stops too.
    let signed_out = match keycloak {
        Some(keycloak) => match keycloak
            .delete_consent(&row.realm, &row.user_id, &row.client_id)
            .await
        {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(connection_id = %id, error = %e, "a revoked connection's Keycloak consent could not be deleted");
                false
            }
        },
        None => false,
    };
    (
        StatusCode::OK,
        serde_json::json!({"message": "Connection revoked", "signed_out": signed_out}),
    )
}

/// Delete each dynamically registered client of `realms` (a `clientId`
/// that is a UUID) first seen at least [`PURGE_AFTER_HOURS`] before `now`,
/// holding no session and no active connection. Answers the `clientId`s
/// deleted.
pub(crate) async fn purge_unused_clients(
    store: &dyn McpConnectionStore,
    keycloak: &dyn ConnectionKeycloak,
    realms: &[String],
    now: DateTime<Utc>,
) -> Result<Vec<String>, String> {
    let mut purged = Vec::new();
    for realm in realms {
        for (internal_id, client_id, _) in keycloak.clients(realm).await? {
            if Uuid::parse_str(&client_id).is_err() {
                continue;
            }
            let first_seen = store.first_seen(realm, &client_id).await?;
            if now - first_seen < chrono::Duration::hours(PURGE_AFTER_HOURS)
                || store.client_in_use(&client_id).await?
                || keycloak.has_sessions(realm, &internal_id).await?
            {
                continue;
            }
            keycloak.delete_client(realm, &internal_id).await?;
            store.forget_client(realm, &client_id).await?;
            purged.push(client_id);
        }
    }
    Ok(purged)
}

// ── Handlers ─────────────────────────────────────────────────────────────────

fn unavailable() -> axum::response::Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({"error": "MCP connection store not configured"})),
    )
        .into_response()
}

fn profiles_of(state: &AppState) -> Option<&dyn KeyProfiles> {
    state
        .profile_service
        .as_deref()
        .map(|p| p as &dyn KeyProfiles)
}

fn keycloak_of(state: &AppState) -> Option<&dyn ConnectionKeycloak> {
    state
        .keycloak_admin
        .as_deref()
        .map(|k| k as &dyn ConnectionKeycloak)
}

/// `GET /v1/mcp-connections`.
pub(crate) async fn list_mcp_connections_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    Extension(identity): Extension<UserIdentity>,
) -> Result<axum::response::Response, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("key:list")?;
    let Some(store) = state.mcp_connections.clone() else {
        return Ok(unavailable());
    };
    let (status, body) = list_answer(store.as_ref(), profiles_of(&state), &identity).await;
    Ok((status, Json(body)).into_response())
}

/// `PATCH /v1/mcp-connections/{id}`: choosing what a connection reaches is
/// the authority that makes a key, so the route asks `key:create`.
pub(crate) async fn update_mcp_connection_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    Extension(identity): Extension<UserIdentity>,
    Path(id): Path<Uuid>,
    Json(body): Json<serde_json::Value>,
) -> Result<axum::response::Response, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("key:create")?;
    let Some(store) = state.mcp_connections.clone() else {
        return Ok(unavailable());
    };
    let teams = state.tenant_middleware_state();
    let (status, body) = update_answer(
        store.as_ref(),
        profiles_of(&state),
        &teams,
        &identity,
        id,
        body,
    )
    .await;
    Ok((status, Json(body)).into_response())
}

/// `DELETE /v1/mcp-connections/{id}`.
pub(crate) async fn revoke_mcp_connection_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    Extension(identity): Extension<UserIdentity>,
    Path(id): Path<Uuid>,
) -> Result<axum::response::Response, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("key:revoke")?;
    let Some(store) = state.mcp_connections.clone() else {
        return Ok(unavailable());
    };
    let (status, body) = revoke_answer(store.as_ref(), keycloak_of(&state), &identity, id).await;
    Ok((status, Json(body)).into_response())
}

/// `POST /v1/mcp-connections/resolve`: called by the Zaru MCP server on
/// every call, with the client's own token, which is the only route a
/// connection token reaches besides the SEAL routes.
pub(crate) async fn resolve_mcp_connection_handler(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<UserIdentity>,
    claims: Option<Extension<TokenClaims>>,
) -> axum::response::Response {
    let Some(store) = state.mcp_connections.clone() else {
        return unavailable();
    };
    let caller = claims
        .as_ref()
        .and_then(|Extension(claims)| ConnectionCaller::from_claims(&identity, &claims.0));
    let teams = state.tenant_middleware_state();
    let (status, body) =
        resolve_answer(store.as_ref(), keycloak_of(&state), &teams, caller.as_ref()).await;
    (status, Json(body)).into_response()
}

/// The realms whose dynamically registered clients the purge looks at: the
/// consumer realm and every `tenant-*` realm.
pub(crate) async fn purge_realms(
    keycloak: &KeycloakAdminClient,
    consumer_realm: &str,
) -> Result<Vec<String>, String> {
    let mut realms = vec![consumer_realm.to_string()];
    realms.extend(
        keycloak
            .list_realm_names()
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|r| r.starts_with("tenant-")),
    );
    Ok(realms)
}

#[cfg(test)]
#[path = "mcp_connections_tests.rs"]
mod mcp_connections_tests;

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

use aegis_orchestrator_core::domain::iam::UserIdentity;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::iam::keycloak_admin_client::KeycloakAdminClient;
use aegis_orchestrator_core::infrastructure::repositories::postgres_mcp_connection::{
    McpConnectionRow, PostgresMcpConnectionRepository,
};
use aegis_orchestrator_core::presentation::keycloak_auth::{ScopeGuard, TokenClaims};
use aegis_orchestrator_core::presentation::tenant_middleware::TenantMiddlewareState;

use crate::daemon::handlers::api_keys::KeyProfiles;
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
    pub(crate) fn from_claims(
        _identity: &UserIdentity,
        _claims: &serde_json::Value,
    ) -> Option<Self> {
        None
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
}

// ── The answers ──────────────────────────────────────────────────────────────

/// The connection a call is on.
#[derive(Debug, PartialEq)]
pub(crate) enum ConnectionLookup {
    Active(McpConnectionRow),
    /// Revoked in Zaru after its token was issued.
    Revoked,
}

/// The connection `caller` is on: the active one, or a new one recorded in
/// the person's own workspace with no profile when there is none or the
/// last was revoked before this token was issued.
pub(crate) async fn connection_for_call(
    _store: &dyn McpConnectionStore,
    _keycloak: Option<&dyn ConnectionKeycloak>,
    _caller: &ConnectionCaller,
) -> Result<ConnectionLookup, String> {
    Err("not built".into())
}

/// `POST /v1/mcp-connections/resolve`'s answer.
pub(crate) async fn resolve_answer(
    _store: &dyn McpConnectionStore,
    _keycloak: Option<&dyn ConnectionKeycloak>,
    _teams: &TenantMiddlewareState,
    _caller: Option<&ConnectionCaller>,
) -> (StatusCode, serde_json::Value) {
    (StatusCode::NOT_IMPLEMENTED, serde_json::json!({}))
}

/// `GET /v1/mcp-connections`'s answer.
pub(crate) async fn list_answer(
    _store: &dyn McpConnectionStore,
    _profiles: Option<&dyn KeyProfiles>,
    _owner: &UserIdentity,
) -> (StatusCode, serde_json::Value) {
    (StatusCode::NOT_IMPLEMENTED, serde_json::json!({}))
}

/// `PATCH /v1/mcp-connections/{id}`'s answer.
pub(crate) async fn update_answer(
    _store: &dyn McpConnectionStore,
    _profiles: Option<&dyn KeyProfiles>,
    _teams: &TenantMiddlewareState,
    _identity: &UserIdentity,
    _id: Uuid,
    _body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    (StatusCode::NOT_IMPLEMENTED, serde_json::json!({}))
}

/// `DELETE /v1/mcp-connections/{id}`'s answer.
pub(crate) async fn revoke_answer(
    _store: &dyn McpConnectionStore,
    _keycloak: Option<&dyn ConnectionKeycloak>,
    _identity: &UserIdentity,
    _id: Uuid,
) -> (StatusCode, serde_json::Value) {
    (StatusCode::NOT_IMPLEMENTED, serde_json::json!({}))
}

/// Delete each dynamically registered client of `realms` (a `clientId`
/// that is a UUID) first seen at least [`PURGE_AFTER_HOURS`] before `now`,
/// holding no session and no active connection. Answers the `clientId`s
/// deleted.
pub(crate) async fn purge_unused_clients(
    _store: &dyn McpConnectionStore,
    _keycloak: &dyn ConnectionKeycloak,
    _realms: &[String],
    _now: DateTime<Utc>,
) -> Result<Vec<String>, String> {
    Ok(Vec::new())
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

/// Unused here until the answers are built; keeps the import set stable.
#[allow(dead_code)]
fn _names(_: &HashMap<Uuid, String>) {}

#[cfg(test)]
#[path = "mcp_connections_tests.rs"]
mod mcp_connections_tests;

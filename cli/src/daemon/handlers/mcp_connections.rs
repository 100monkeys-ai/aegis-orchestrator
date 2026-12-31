// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! MCP clients connected to Zaru by OAuth through Keycloak (Zaru ADR-0088
//! O5, O6, O7; migration 076), and the CLI's browser sign-ins among them
//! (migration 099, security-audits/018).
//!
//! Routes:
//!   GET    /v1/mcp-connections               — the person's connections
//!   PATCH  /v1/mcp-connections/{id}          — change a connection's note, workspace or profile,
//!                                              or record its sign-in notice seen
//!   DELETE /v1/mcp-connections/{id}          — revoke a connection
//!   POST   /v1/mcp-connections/resolve       — the connection a call is on (MCP server)
//!   POST   /v1/mcp-connections/cli-sessions  — record the CLI's session with its note
//!
//! Every connection has a note saying what it is for, never blank: an MCP
//! connection's starts as "`<client name>`, `<date>`". An `aegis-cli` sign-in is
//! recorded by its Keycloak session (`sid`) as a connection of kind `cli`
//! with the note the CLI sends; it has no workspace and no profile, and
//! revoking it ends that Keycloak session.
//!
//! A connection is a person (`sub`) and a client (`azp`) that registered
//! itself with Keycloak and was consented to there. Its first call records
//! it pending, with no workspace and no profile: every call through it is
//! refused with [`pending_sentence`], naming the client, until the person
//! chooses a workspace under Settings › Connected clients, so nothing runs
//! in their own workspace by default (Zaru ADR-0088, Update of 2026-12-22,
//! amending O5). Every call is resolved again: Keycloak must hold the
//! session its token names as this person's with this client, the person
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
    ConnectionKind, McpConnectionRow, PostgresMcpConnectionRepository,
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

/// The CLI's Keycloak client: a token it signs in with names it as `azp`.
pub(crate) const CLI_CLIENT_ID: &str = "aegis-cli";

/// How a CLI connection is named in the list.
pub(crate) const CLI_CLIENT_NAME: &str = "aegis CLI";

/// The refusal of a note that is blank, or longer than [`NOTE_MAX_CHARS`].
pub(crate) const NOTE_REFUSAL: &str =
    "A connection's note says what it is for: give it 1 to 128 characters, not only spaces.";

/// The longest note, in characters.
pub(crate) const NOTE_MAX_CHARS: usize = 128;

/// The refusal of a `noticed` that is not `true`.
pub(crate) const NOTICED_REFUSAL: &str =
    "'noticed' is only ever true: a sign-in notice, once seen, stays seen.";

/// The refusal of a workspace or profile chosen for a CLI connection.
pub(crate) const CLI_HAS_NO_WORKSPACE: &str =
    "A CLI sign-in has no workspace or profile to choose: each command names where it acts.";

/// `raw` trimmed, when it is a note: 1 to [`NOTE_MAX_CHARS`] characters.
pub(crate) fn checked_note(raw: &str) -> Option<String> {
    let note = raw.trim();
    (!note.is_empty() && note.chars().count() <= NOTE_MAX_CHARS).then(|| note.to_string())
}

/// An MCP connection's first note: its client and the day it was made.
fn first_note(client_name: &str, made: DateTime<Utc>) -> String {
    format!("{client_name}, {}", made.format("%Y-%m-%d"))
}

/// The sentence a call on a connection is refused with when its person is
/// no longer an active member of its team workspace.
pub(crate) fn not_member_sentence(team: &str) -> String {
    format!(
        "This connection acts in the team workspace {team}, which you are no longer a member of. Choose another workspace for it on the Connected clients page in Zaru."
    )
}

/// The sentence every call through a pending connection is refused with,
/// naming its client: a client acts only in a workspace its person chose for
/// it (Zaru ADR-0088, Update of 2026-12-22, amending O5).
pub(crate) fn pending_sentence(client_name: &str) -> String {
    format!(
        "This client has no workspace yet: choose one in Zaru Web › Settings › Connected clients ({client_name})."
    )
}

/// What a call is told while Keycloak does not say whether it holds the
/// connection's session.
pub(crate) const CONNECTION_UNCONFIRMED: &str =
    "Zaru cannot check this connection at the moment. Try again shortly.";

/// How many seconds a call that could not be checked waits before it tries
/// again.
const CONNECTION_RETRY_AFTER_SECONDS: &str = "30";

fn connection_unconfirmed_body() -> serde_json::Value {
    serde_json::json!({
        "error": "connection_unconfirmed",
        "message": CONNECTION_UNCONFIRMED,
    })
}

/// The answer to a call whose connection could not be checked: 503 with
/// `Retry-After`, apart from every refusal, so the client keeps its sign-in.
pub(crate) fn connection_unconfirmed_response() -> axum::response::Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [("retry-after", CONNECTION_RETRY_AFTER_SECONDS)],
        Json(connection_unconfirmed_body()),
    )
        .into_response()
}

/// The refusal of a profile chosen for a pending connection before its
/// workspace.
pub(crate) const WORKSPACE_FIRST: &str =
    "This client has no workspace yet: choose its workspace before its profile.";

// ── The caller of a connection ───────────────────────────────────────────────

/// The person and client a connection token names: its `sub`, the realm
/// that signed it, its `azp`, the Keycloak session it was issued on (its
/// `sid`), when it was issued and when it ends, and the person's own
/// workspace.
#[derive(Debug, Clone)]
pub(crate) struct ConnectionCaller {
    pub(crate) sub: String,
    pub(crate) realm: String,
    pub(crate) client_id: String,
    pub(crate) session_id: Option<String>,
    pub(crate) issued_at: DateTime<Utc>,
    pub(crate) expires_at: DateTime<Utc>,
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
            session_id: claims.get("sid").and_then(|v| v.as_str()).map(String::from),
            issued_at,
            // A token that names no end is given none to come.
            expires_at: claims
                .get("exp")
                .and_then(|v| v.as_i64())
                .and_then(|exp| DateTime::from_timestamp(exp, 0))
                .unwrap_or(issued_at),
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
    async fn record_cli_session(&self, row: &McpConnectionRow) -> Result<McpConnectionRow, String>;
    async fn set_note(
        &self,
        id: Uuid,
        user_id: &str,
        note: &str,
    ) -> Result<Option<McpConnectionRow>, String>;
    async fn mark_noticed(
        &self,
        id: Uuid,
        user_id: &str,
    ) -> Result<Option<McpConnectionRow>, String>;
    /// Whether the CLI connection of the Keycloak session `session_id` was
    /// revoked; a session never recorded was not.
    async fn cli_session_revoked(&self, session_id: &str) -> Result<bool, String>;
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
    async fn record_cli_session(&self, row: &McpConnectionRow) -> Result<McpConnectionRow, String> {
        PostgresMcpConnectionRepository::record_cli_session(self, row)
            .await
            .map_err(|e| e.to_string())
    }
    async fn set_note(
        &self,
        id: Uuid,
        user_id: &str,
        note: &str,
    ) -> Result<Option<McpConnectionRow>, String> {
        PostgresMcpConnectionRepository::set_note(self, id, user_id, note)
            .await
            .map_err(|e| e.to_string())
    }
    async fn mark_noticed(
        &self,
        id: Uuid,
        user_id: &str,
    ) -> Result<Option<McpConnectionRow>, String> {
        PostgresMcpConnectionRepository::mark_noticed(self, id, user_id)
            .await
            .map_err(|e| e.to_string())
    }
    async fn cli_session_revoked(&self, session_id: &str) -> Result<bool, String> {
        PostgresMcpConnectionRepository::cli_session_revoked(self, session_id)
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
    /// End the Keycloak session `session_id` (a CLI sign-in's `sid`), with
    /// its refresh token.
    async fn delete_session(&self, realm: &str, session_id: &str) -> Result<(), String>;
    /// The realm's clients: (internal id, `clientId`, name).
    async fn clients(&self, realm: &str) -> Result<Vec<(String, String, Option<String>)>, String>;
    async fn has_sessions(&self, realm: &str, internal_id: &str) -> Result<bool, String>;
    async fn delete_client(&self, realm: &str, internal_id: &str) -> Result<(), String>;
    /// Whether the realm holds the user and lets them sign in: a tenant's
    /// or team's realm user is a member while the realm holds them.
    async fn user_active(&self, realm: &str, user_id: &str) -> Result<bool, String>;
    /// Whether the realm holds the session `session_id` as this person's,
    /// with this client (by `clientId`) signed in on it, for a token that
    /// ends at `token_ends`.
    async fn holds_session(
        &self,
        realm: &str,
        user_id: &str,
        client_id: &str,
        session_id: &str,
        token_ends: DateTime<Utc>,
    ) -> Result<bool, String>;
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
    async fn delete_session(&self, realm: &str, session_id: &str) -> Result<(), String> {
        KeycloakAdminClient::delete_session(self, realm, session_id)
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
    async fn holds_session(
        &self,
        realm: &str,
        user_id: &str,
        client_id: &str,
        session_id: &str,
        token_ends: DateTime<Utc>,
    ) -> Result<bool, String> {
        self.holds_client_session(realm, user_id, client_id, session_id, token_ends)
            .await
            .map_err(|e| e.to_string())
    }
}

// ── The answers ──────────────────────────────────────────────────────────────

/// The connection a call is on.
#[derive(Debug, PartialEq)]
pub(crate) enum ConnectionLookup {
    /// Boxed: a row is far larger than the other variants.
    Active(Box<McpConnectionRow>),
    /// Revoked in Zaru after its token was issued.
    Revoked,
    /// The token names no session, or one Keycloak does not hold for its
    /// person and client: ended, or not theirs.
    SessionNotHeld,
    /// Keycloak did not say: neither the connection nor a refusal of it.
    Unconfirmed,
    /// A tenant's or team's realm user the realm no longer holds, or holds
    /// disabled.
    NotAMember,
    /// Recorded, with no workspace chosen for it yet: every call through it
    /// is refused with [`pending_sentence`], and nothing acts in the person's
    /// own workspace (Zaru ADR-0088, Update of 2026-12-22). Boxed, as
    /// `Active` is.
    Pending(Box<McpConnectionRow>),
}

/// An unrevoked connection: active once its person chose a workspace for it,
/// pending until then.
fn lookup_of(row: McpConnectionRow) -> ConnectionLookup {
    if row.workspace_tenant_id.is_some() {
        ConnectionLookup::Active(Box::new(row))
    } else {
        ConnectionLookup::Pending(Box::new(row))
    }
}

/// Keycloak did not say, for the reason `error`.
fn unconfirmed(error: &str) -> ConnectionLookup {
    tracing::warn!(error, "a connection could not be confirmed with Keycloak");
    ConnectionLookup::Unconfirmed
}

/// The connection `caller` is on: its unrevoked one, active once its person
/// chose a workspace for it and pending until then, or a new one recorded
/// pending, with no workspace and no profile, when there is none or the last
/// was revoked before this token was issued (Zaru ADR-0088, Update of
/// 2026-12-22).
///
/// The token's person, client and session must be one sign-in that Keycloak
/// holds: asked of Keycloak, not read from the token. Without its answer
/// there is no connection, and no refusal either.
pub(crate) async fn connection_for_call(
    store: &dyn McpConnectionStore,
    keycloak: Option<&dyn ConnectionKeycloak>,
    caller: &ConnectionCaller,
) -> Result<ConnectionLookup, String> {
    let keycloak = keycloak.ok_or("a connection cannot be confirmed: no Keycloak admin")?;
    // A tenant's or team's realm user is a member of its workspace while
    // the realm holds them, enabled: asked of Keycloak on every call.
    if caller.realm.starts_with("tenant-") || caller.realm.starts_with("team-") {
        match keycloak.user_active(&caller.realm, &caller.sub).await {
            Ok(true) => {}
            Ok(false) => return Ok(ConnectionLookup::NotAMember),
            Err(e) => return Ok(unconfirmed(&e)),
        }
    }
    let latest = store.latest(&caller.sub, &caller.client_id).await?;
    if latest
        .as_ref()
        .and_then(|row| row.revoked_at)
        .is_some_and(|at| caller.issued_at <= at)
    {
        return Ok(ConnectionLookup::Revoked);
    }
    let Some(session_id) = caller.session_id.as_deref() else {
        return Ok(ConnectionLookup::SessionNotHeld);
    };
    let held = keycloak
        .holds_session(
            &caller.realm,
            &caller.sub,
            &caller.client_id,
            session_id,
            caller.expires_at,
        )
        .await;
    match held {
        Ok(true) => {}
        Ok(false) => return Ok(ConnectionLookup::SessionNotHeld),
        Err(e) => return Ok(unconfirmed(&e)),
    }
    if let Some(row) = latest.filter(|row| row.revoked_at.is_none()) {
        return Ok(lookup_of(row));
    }
    let client_name = keycloak
        .client_name(&caller.realm, &caller.client_id)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, "a connected client's name could not be read");
            None
        })
        .unwrap_or_else(|| caller.client_id.clone());
    let created_at = Utc::now();
    let row = McpConnectionRow {
        id: Uuid::new_v4(),
        user_id: caller.sub.clone(),
        realm: caller.realm.clone(),
        client_id: caller.client_id.clone(),
        note: first_note(&client_name, created_at),
        client_name,
        kind: ConnectionKind::Mcp,
        session_id: None,
        // Pending: no workspace until its person chooses one.
        workspace_tenant_id: None,
        profile_id: None,
        created_at,
        last_used_at: None,
        noticed_at: None,
        revoked_at: None,
    };
    store.record(&row).await.map(lookup_of)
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
        Ok(ConnectionLookup::Active(row)) => *row,
        Ok(ConnectionLookup::Revoked) => {
            return (
                StatusCode::UNAUTHORIZED,
                serde_json::json!({"error": "connection_revoked"}),
            )
        }
        // 401, as for a revoked one: the client signs in again.
        Ok(ConnectionLookup::SessionNotHeld) => {
            return (
                StatusCode::UNAUTHORIZED,
                serde_json::json!({"error": "connection_session_not_held"}),
            )
        }
        Ok(ConnectionLookup::Unconfirmed) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                connection_unconfirmed_body(),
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
        Ok(ConnectionLookup::Pending(row)) => {
            if let Err(e) = store.touch(row.id).await {
                tracing::warn!(error = %e, "a connection's last use could not be noted");
            }
            return (
                StatusCode::FORBIDDEN,
                serde_json::json!({
                    "error": "connection_workspace_not_chosen",
                    "message": pending_sentence(&row.client_name),
                    "connection_id": row.id,
                    "client_name": row.client_name,
                }),
            );
        }
        Err(e) => return internal(e),
    };
    // An active connection holds the workspace its person chose.
    let Some(workspace) = row.workspace_tenant_id.clone() else {
        return internal("an active connection holds no workspace".to_string());
    };
    match key_workspace_team(teams, &caller.sub, &caller.personal, &workspace).await {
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
            "workspace": workspace,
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
        let workspace = row.workspace_tenant_id.clone().unwrap_or_default();
        if !by_workspace.contains_key(&workspace) {
            let names = match &row.workspace_tenant_id {
                Some(workspace) => match profile_names(profiles, owner, workspace).await {
                    Ok(names) => names,
                    Err(answer) => return answer,
                },
                None => HashMap::new(),
            };
            by_workspace.insert(workspace.clone(), names);
        }
        list.push(connection_view(row, &by_workspace[&workspace]));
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
        "kind": row.kind.as_str(),
        "note": row.note,
        "workspace": row.workspace_tenant_id,
        "pending": row.kind == ConnectionKind::Mcp && row.workspace_tenant_id.is_none(),
        "profile": row.profile_id,
        "profile_name": row.profile_id.and_then(|id| names.get(&id).cloned()),
        "created_at": row.created_at,
        "last_used_at": row.last_used_at,
        "noticed": row.noticed_at.is_some(),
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
    let note = match body.get("note") {
        None => None,
        Some(serde_json::Value::String(raw)) => match checked_note(raw) {
            Some(note) => Some(note),
            None => return refused(NOTE_REFUSAL),
        },
        Some(_) => return refused(NOTE_REFUSAL),
    };
    let noticed = match body.get("noticed") {
        None => false,
        Some(serde_json::Value::Bool(true)) => true,
        Some(_) => return refused(NOTICED_REFUSAL),
    };
    if profile.is_none() && workspace.is_none() && note.is_none() && !noticed {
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
    let mut after = before.clone();
    let mut names = HashMap::new();
    if profile.is_some() || workspace.is_some() {
        if before.kind == ConnectionKind::Cli {
            return refused(CLI_HAS_NO_WORKSPACE);
        }
        let own = resolve_effective_tenant(Some(identity), None);
        // A pending connection has no workspace: one is chosen before, or
        // with, its profile (Zaru ADR-0088, Update of 2026-12-22).
        let current = before.workspace_tenant_id.clone();
        let target = match (workspace, &current) {
            (Some(workspace), _) => {
                if let Err(refusal) =
                    key_workspace_team(teams, &identity.sub, &own, &workspace).await
                {
                    return workspace_refused(refusal);
                }
                workspace
            }
            (None, Some(current)) => current.clone(),
            (None, None) => return refused(WORKSPACE_FIRST),
        };
        names = match profile_names(profiles, identity, &target).await {
            Ok(names) => names,
            Err(answer) => return answer,
        };
        // A workspace changed with no profile named clears the profile; a
        // profile alone keeps the workspace.
        let chosen = match profile {
            Some(chosen) => chosen,
            None if Some(&target) == current.as_ref() => before.profile_id,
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
        after.workspace_tenant_id = Some(target.clone());
        after.profile_id = chosen;
        if (current.as_deref(), before.profile_id) != (Some(target.as_str()), chosen) {
            teams
                .event_bus
                .publish_iam_event(IamEvent::McpConnectionChanged {
                    connection_id: id,
                    user_id: identity.sub.clone(),
                    client_id: before.client_id.clone(),
                    from_workspace: current,
                    to_workspace: target,
                    from_profile: before.profile_id,
                    to_profile: chosen,
                    changed_at: Utc::now(),
                });
        }
    } else if let Some(workspace) = &before.workspace_tenant_id {
        names = match profile_names(profiles, identity, workspace).await {
            Ok(names) => names,
            Err(answer) => return answer,
        };
    }
    if let Some(note) = note {
        match store.set_note(id, &identity.sub, &note).await {
            Ok(Some(_)) => after.note = note,
            Ok(None) => return not_found(),
            Err(e) => return internal(e),
        }
    }
    if noticed {
        match store.mark_noticed(id, &identity.sub).await {
            Ok(Some(row)) => after.noticed_at = row.noticed_at,
            Ok(None) => return not_found(),
            Err(e) => return internal(e),
        }
    }
    (StatusCode::OK, connection_view(&after, &names))
}

/// Whether `claims` are an `aegis-cli` token of a session revoked in Zaru:
/// such a token is refused on every call from the revoke on, as an MCP
/// connection's is, not only once it expires. Asked of the store on every
/// call, as the MCP check is.
pub(crate) async fn cli_session_revoked(
    store: &dyn McpConnectionStore,
    claims: &serde_json::Value,
) -> Result<bool, String> {
    if claims.get("azp").and_then(|v| v.as_str()) != Some(CLI_CLIENT_ID) {
        return Ok(false);
    }
    match claims.get("sid").and_then(|v| v.as_str()) {
        Some(sid) if !sid.is_empty() => store.cli_session_revoked(sid).await,
        _ => Ok(false),
    }
}

/// The refusal of a call on a revoked CLI sign-in.
pub(crate) const CLI_SESSION_REVOKED: &str =
    "This aegis CLI sign-in was revoked in Zaru. Run aegis auth login to sign in again.";

/// `POST /v1/mcp-connections/cli-sessions`'s answer: record the CLI's
/// session, the token's `sid`, as a CLI connection with `{"note"}`. Only a
/// token of the `aegis-cli` client with a session is answered; the same
/// session again keeps its connection and takes the new note.
pub(crate) async fn cli_session_answer(
    store: &dyn McpConnectionStore,
    identity: &UserIdentity,
    claims: &serde_json::Value,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let azp = claims.get("azp").and_then(|v| v.as_str());
    let sid = claims
        .get("sid")
        .and_then(|v| v.as_str())
        .filter(|sid| !sid.is_empty());
    let Some(sid) = sid.filter(|_| azp == Some(CLI_CLIENT_ID)) else {
        return (
            StatusCode::FORBIDDEN,
            serde_json::json!({"error": "not_a_cli_session",
                "message": "Only the aegis CLI records its own sign-in."}),
        );
    };
    let Some(note) = body
        .get("note")
        .and_then(|v| v.as_str())
        .and_then(checked_note)
    else {
        return (
            StatusCode::BAD_REQUEST,
            serde_json::json!({"error": NOTE_REFUSAL}),
        );
    };
    let now = Utc::now();
    let row = McpConnectionRow {
        id: Uuid::new_v4(),
        user_id: identity.sub.clone(),
        realm: identity.realm_slug.clone(),
        client_id: CLI_CLIENT_ID.to_string(),
        client_name: CLI_CLIENT_NAME.to_string(),
        kind: ConnectionKind::Cli,
        note,
        session_id: Some(sid.to_string()),
        workspace_tenant_id: None,
        profile_id: None,
        created_at: now,
        last_used_at: Some(now),
        noticed_at: None,
        revoked_at: None,
    };
    match store.record_cli_session(&row).await {
        Ok(recorded) => (StatusCode::OK, connection_view(&recorded, &HashMap::new())),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({"error": e}),
        ),
    }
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
    // consent's deletion ends an MCP client's offline session, so its
    // refresh token stops too. A CLI connection's own session is ended.
    let signed_out = match keycloak {
        Some(keycloak) => match match (row.kind, row.session_id.as_deref()) {
            (ConnectionKind::Cli, Some(sid)) => keycloak.delete_session(&row.realm, sid).await,
            _ => {
                keycloak
                    .delete_consent(&row.realm, &row.user_id, &row.client_id)
                    .await
            }
        } {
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
    if status == StatusCode::SERVICE_UNAVAILABLE {
        return connection_unconfirmed_response();
    }
    (status, Json(body)).into_response()
}

/// `POST /v1/mcp-connections/cli-sessions`: called by `aegis auth login`
/// with the token it has just signed in with.
pub(crate) async fn record_cli_session_handler(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<UserIdentity>,
    claims: Option<Extension<TokenClaims>>,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    let Some(store) = state.mcp_connections.clone() else {
        return unavailable();
    };
    let claims = claims
        .map(|Extension(claims)| claims.0)
        .unwrap_or(serde_json::Value::Null);
    let (status, body) = cli_session_answer(store.as_ref(), &identity, &claims, body).await;
    (status, Json(body)).into_response()
}

/// The realms whose dynamically registered clients the purge looks at:
/// [`purge_realm_names`] of the realms Keycloak holds.
pub(crate) async fn purge_realms(
    keycloak: &KeycloakAdminClient,
    consumer_realm: &str,
) -> Result<Vec<String>, String> {
    let names = keycloak
        .list_realm_names()
        .await
        .map_err(|e| e.to_string())?;
    Ok(purge_realm_names(consumer_realm, names))
}

/// The consumer realm, then each of `names` that is a `tenant-*` or `team-*`
/// realm: every realm an app may register a client in (ITEM-326).
pub(crate) fn purge_realm_names(consumer_realm: &str, names: Vec<String>) -> Vec<String> {
    let mut realms = vec![consumer_realm.to_string()];
    realms.extend(
        names
            .into_iter()
            .filter(|r| r.starts_with("tenant-") || r.starts_with("team-")),
    );
    realms
}

#[cfg(test)]
#[path = "mcp_connections_tests.rs"]
mod mcp_connections_tests;

#[cfg(test)]
#[path = "connection_notes_tests.rs"]
mod connection_notes_tests;

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Credential & Secrets REST Handlers (BC-11, ADR-078 Gap 078-4)
//!
//! HTTP handlers for `/v1/credentials/*` and `/v1/secrets/*` endpoints.
//!
//! ## Authorization model
//!
//! | Endpoint group | Required identity | Required scope |
//! |----------------|-------------------|----------------|
//! | `GET /v1/credentials` | ConsumerUser \| TenantUser | `CredentialList` |
//! | `POST /v1/credentials/api-keys` | ConsumerUser \| TenantUser | `CredentialCreate` |
//! | `POST /v1/credentials/mcp-servers` | ConsumerUser \| TenantUser | `CredentialCreate` |
//! | `POST /v1/credentials/mailboxes` | ConsumerUser \| TenantUser | `CredentialCreate` |
//! | `POST /v1/credentials/calendars` | ConsumerUser \| TenantUser | `CredentialCreate` |
//! | `POST /v1/credentials/apps` | ConsumerUser \| TenantUser, signed in on Zaru Web | `CredentialCreate` |
//! | `POST /v1/credentials/{id}/app` | its owner, signed in on Zaru Web | `CredentialRotate` |
//! | `GET /v1/credentials/{id}` | ConsumerUser \| TenantUser \| Operator | `CredentialRead` |
//! | `DELETE /v1/credentials/{id}` | ConsumerUser \| TenantUser \| Operator | `CredentialDelete` |
//! | `PATCH /v1/credentials/{id}` (own MCP server) | ConsumerUser \| TenantUser \| Operator | `CredentialRotate` |
//! | `GET /v1/credentials/{id}/tools` (own MCP server) | ConsumerUser \| TenantUser \| Operator | `CredentialRead` |
//! | `GET /v1/credentials/{id}/named-by` | its owner, in the team's workspace it is in | `CredentialRead` |
//! | `POST /v1/credentials/{id}/move-to-own` | its owner, in the team's workspace it is in | `CredentialRotate` |
//! | `POST /v1/credentials/{id}/value` | ConsumerUser \| TenantUser | `CredentialRead` |
//! | `POST /v1/credentials/{id}/rotate` | ConsumerUser \| TenantUser \| Operator | `CredentialRotate` |
//! | `POST /v1/credentials/{id}/introspect` | ConsumerUser \| TenantUser \| Operator | `CredentialRead` |
//! | `GET /v1/credentials/{id}/grants` | ConsumerUser \| TenantUser \| Operator | `CredentialRead` |
//! | `POST /v1/credentials/{id}/grants` | ConsumerUser \| TenantUser \| Operator | `CredentialGrant` |
//! | `DELETE /v1/credentials/{id}/grants/{grant_id}` | ConsumerUser \| TenantUser \| Operator | `CredentialGrant` |
//! | `POST /v1/credentials/oauth/initiate` | ConsumerUser \| TenantUser | `CredentialCreate` |
//! | `GET /v1/credentials/oauth/callback` | ConsumerUser \| TenantUser, the flow's owner in its tenant (ITEM-72) | `CredentialCreate` |
//! | `GET /v1/credentials/oauth/providers` | ConsumerUser \| TenantUser | `CredentialList` |
//! | `/v1/secrets/*` | Operator \| Admin | — |
//!
//! A person's token must carry the scope named; without it the route answers
//! 403 `insufficient_scope`. An operator reaches the by-id routes by role.
//!
//! The `{id}` routes additionally pass the caller to the service as a
//! [`CredentialActor`]; the service decides whether that caller may reach
//! the binding (owner, member of the team it is scoped to, operator) and
//! answers everyone else exactly as for a binding that does not exist.
//!
//! No business logic lives here — all work is delegated to
//! `CredentialManagementService` and `SecretsManager`.

use crate::daemon::state::AppState;
use aegis_orchestrator_core::application::credential_service::{
    AppKey, CreateCalDavCalendarCommand, CreateImapMailboxCommand, CredentialActor,
    CredentialError, CredentialManagementService, OwnerKeyValue, StoreApiKeyCommand,
    StoreAppConnection, StoreOwnMcpServer,
};
use aegis_orchestrator_core::application::stimulus_router::to_its_end;
use aegis_orchestrator_core::domain::api_scope::ApiScope;
use aegis_orchestrator_core::domain::credential::{
    CredentialBindingId, CredentialGrantId, CredentialProvider, CredentialScope, CredentialType,
    GrantTarget, MailSecurity, MailboxSettings,
};
use aegis_orchestrator_core::domain::iam::{AegisRole, IdentityKind, UserIdentity};
use aegis_orchestrator_core::domain::secrets::{
    is_path_segment, AccessContext, SecretsError, SensitiveString,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::vault_audit::{
    append_after_act, BindingAuditState, VaultAction, VaultAuditRow, VaultAuditSink, VaultCaller,
    OUTCOME_ANSWERED,
};
use aegis_orchestrator_core::infrastructure::secrets_manager::SecretsManager;
use aegis_orchestrator_core::presentation::keycloak_auth::{ScopeGuard, TokenClaims};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;

// ============================================================================
// Authorization helpers
// ============================================================================

/// Require `scope` among the scopes of the caller's token: 403
/// `insufficient_scope` without it.
#[allow(clippy::result_large_err)]
fn require_scope(extensions: &axum::http::Extensions, scope: ApiScope) -> Result<(), Response> {
    extensions
        .get::<ScopeGuard>()
        .cloned()
        .unwrap_or_default()
        .require(scope.as_str())
        .map_err(IntoResponse::into_response)
}

/// Require that the caller is a `ConsumerUser` or `TenantUser` AND holds the
/// given `scope`. Returns `(user_id, tenant_id)` on success, the tenant being
/// the one the tenant middleware resolved for this request (ADR-111): the
/// team's tenant when the person sent `X-Tenant-Id` of a team they are an
/// active member of, else their own. Without it a person working in a
/// team's workspace was always answered in their own tenant, so a
/// Tenant-scope MCP server was refused even to the tenant's administrator
/// (AEGIS ADR-158 R14). Who may act at which scope is still decided by the
/// service, against that tenant.
#[allow(clippy::result_large_err)]
fn require_credential_scope(
    extensions: &axum::http::Extensions,
    scope: ApiScope,
) -> Result<(String, TenantId), Response> {
    let identity = extensions.get::<UserIdentity>().cloned().ok_or_else(|| {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Authentication required"})),
        )
            .into_response()
    })?;

    if matches!(
        identity.identity_kind,
        IdentityKind::ConsumerUser { .. } | IdentityKind::TenantUser { .. }
    ) {
        require_scope(extensions, scope)?;
    }

    let effective = extensions.get::<TenantId>().cloned();
    match &identity.identity_kind {
        IdentityKind::ConsumerUser { tenant_id, .. } => Ok((
            identity.sub.clone(),
            effective.unwrap_or_else(|| tenant_id.clone()),
        )),
        IdentityKind::TenantUser { .. } if effective.is_some() => {
            Ok((identity.sub.clone(), effective.expect("checked above")))
        }
        IdentityKind::TenantUser { tenant_slug } => {
            let tenant_id = TenantId::from_realm_slug(tenant_slug).map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": "Invalid tenant slug in identity"})),
                )
                    .into_response()
            })?;
            Ok((identity.sub.clone(), tenant_id))
        }
        _ => Err((
            StatusCode::FORBIDDEN,
            Json(json!({"error": "Consumer or tenant user identity required"})),
        )
            .into_response()),
    }
}

/// Resolve the caller of a by-id credential route into the
/// [`CredentialActor`] the service authorises, with the caller's `sub`.
///
/// A missing identity is 401. Consumer and tenant users act as themselves
/// in their own tenant, with `scope` in their token; operators act as
/// operators, writing only when their role is `aegis:admin` or
/// `aegis:operator`; service accounts are refused as before.
#[allow(clippy::result_large_err)]
fn credential_actor(
    extensions: &axum::http::Extensions,
    scope: ApiScope,
) -> Result<(CredentialActor, String), Response> {
    let identity = extensions.get::<UserIdentity>().ok_or_else(|| {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Authentication required"})),
        )
            .into_response()
    })?;
    match &identity.identity_kind {
        IdentityKind::Operator { aegis_role } => Ok((
            CredentialActor::Operator {
                may_write: !matches!(aegis_role, AegisRole::Readonly),
            },
            identity.sub.clone(),
        )),
        _ => {
            let (user_id, tenant_id) = require_credential_scope(extensions, scope)?;
            Ok((
                CredentialActor::User {
                    user_id: user_id.clone(),
                    tenant_id,
                },
                user_id,
            ))
        }
    }
}

/// The answer for a refusal about a remote server's token's reach (AEGIS
/// ADR-132 (7a) S2), or `None` for any other error: 422
/// `binding_reach_unknown` with the gateway's code and the sentence when the
/// grounding was refused or reported no reach; 502 with the code when the
/// gateway could not be reached; 422 `not_a_remote_server_binding` for an
/// introspection of a binding that is not to a remote server; 403
/// `tier_limit` for a credential or connection the person's tier does not
/// allow (ADR-078 SD5); 403 `server_not_bindable` for a binding to the
/// platform's private server from another tenant (AEGIS DEC-132 clause 13);
/// 403 `scope_not_held` for one to be shared, or shared
/// already, with a team the person does not manage (ADR-158 R14); 409
/// `changed_meanwhile` for a change of a binding that was changed or deleted
/// since it was read, and for an App's key that was written without its App;
/// 422 `not_movable` and 409 `named_by_more`, with what names the binding as
/// `named_by`, for a move to the person's own workspace (Zaru ADR-0085 S9).
fn reach_refusal(e: &anyhow::Error) -> Option<Response> {
    if let Some(refusal) =
        e.downcast_ref::<aegis_orchestrator_core::domain::own_mcp::OwnMcpRefusal>()
    {
        return Some(own_mcp_refusal_answer(refusal));
    }
    let error = e.downcast_ref::<CredentialError>()?;
    let message = error.to_string();
    let (status, body) = match error {
        CredentialError::ReachRefused { code, .. } => (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "binding_reach_unknown", "code": code, "message": message}),
        ),
        CredentialError::ReachUnreachable { code, .. } => (
            StatusCode::BAD_GATEWAY,
            json!({"error": "binding_reach_unknown", "code": code, "message": message}),
        ),
        CredentialError::ReachNotReported { .. } | CredentialError::ReachesNoInstance { .. } => (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "binding_reach_unknown", "message": message}),
        ),
        CredentialError::LabelRefused => (
            StatusCode::BAD_REQUEST,
            json!({"error": "label_refused", "message": message}),
        ),
        CredentialError::NotARemoteServerBinding { .. } => (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "not_a_remote_server_binding", "message": message}),
        ),
        CredentialError::TierLimit(_) => (
            StatusCode::FORBIDDEN,
            json!({"error": "tier_limit", "message": message}),
        ),
        CredentialError::TenantMayNotBind { .. } => (
            StatusCode::FORBIDDEN,
            json!({"error": "server_not_bindable", "message": message}),
        ),
        CredentialError::ScopeNotHeld | CredentialError::TeamNotManaged => (
            StatusCode::FORBIDDEN,
            json!({"error": "scope_not_held", "message": message}),
        ),
        CredentialError::ChangedMeanwhile | CredentialError::KeyWithoutItsApp => (
            StatusCode::CONFLICT,
            json!({"error": "changed_meanwhile", "message": message}),
        ),
        CredentialError::NotMovable => (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "not_movable", "message": message}),
        ),
        CredentialError::NamedByMore(named) => (
            StatusCode::CONFLICT,
            json!({"error": "named_by_more", "message": message, "named_by": named}),
        ),
        CredentialError::AppConnectionOnly => (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "app_connection_only", "message": message}),
        ),
        CredentialError::InvalidAppConnection(_) => (
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid_app_connection", "message": message}),
        ),
        _ => return None,
    };
    Some((status, Json(body)).into_response())
}

/// State of the by-id credential sub-router.
#[derive(Clone)]
pub(crate) struct CredentialsByIdState {
    pub(crate) credential_service: Option<Arc<dyn CredentialManagementService>>,
    /// Where the vault's audit rows go (AEGIS ADR-150 V7).
    pub(crate) audit: Arc<dyn VaultAuditSink>,
}

/// The `/v1/credentials/{id}*` routes (ADR-078). Merged into the daemon
/// router by `router::create_router`, beneath the same authentication
/// layers as every other route.
pub(crate) fn credentials_by_id_router(state: CredentialsByIdState) -> Router {
    Router::new()
        .route(
            "/v1/credentials/{id}",
            get(get_credential_handler)
                .delete(revoke_credential_handler)
                .patch(update_own_mcp_server_handler),
        )
        .route("/v1/credentials/{id}/tools", get(own_mcp_tools_handler))
        .route("/v1/credentials/{id}/named-by", get(named_by_handler))
        .route(
            "/v1/credentials/{id}/move-to-own",
            post(move_to_own_handler),
        )
        .route(
            "/v1/credentials/{id}/rotate",
            post(rotate_credential_handler),
        )
        .route(
            "/v1/credentials/{id}/value",
            post(read_credential_value_handler),
        )
        .route(
            "/v1/credentials/{id}/introspect",
            post(introspect_credential_handler),
        )
        .route(
            "/v1/credentials/{id}/grants",
            get(list_grants_handler).post(add_grant_handler),
        )
        .route(
            "/v1/credentials/{id}/grants/{grant_id}",
            axum::routing::delete(revoke_grant_handler),
        )
        .with_state(state)
}

/// The state of `POST /v1/credentials/mailboxes` (AEGIS ADR-125 D1).
#[derive(Clone)]
pub(crate) struct CredentialsMailboxesState {
    pub(crate) credential_service: Option<Arc<dyn CredentialManagementService>>,
    /// Where the vault's audit rows go (AEGIS ADR-150 V7).
    pub(crate) audit: Arc<dyn VaultAuditSink>,
}

/// `POST /v1/credentials/mailboxes`, over its own narrow state. Merged into
/// the daemon router by `router::create_router`, beneath the same
/// authentication layers as `/v1/credentials/api-keys`.
pub(crate) fn credentials_mailboxes_router(state: CredentialsMailboxesState) -> Router {
    Router::new()
        .route("/v1/credentials/mailboxes", post(create_mailbox_handler))
        .with_state(state)
}

/// The state of `POST /v1/credentials/calendars` (AEGIS ADR-138 K10).
#[derive(Clone)]
pub(crate) struct CredentialsCalendarsState {
    pub(crate) credential_service: Option<Arc<dyn CredentialManagementService>>,
    /// Where the vault's audit rows go (AEGIS ADR-150 V7).
    pub(crate) audit: Arc<dyn VaultAuditSink>,
}

/// `POST /v1/credentials/calendars`, over its own narrow state. Merged into
/// the daemon router by `router::create_router`, beneath the same
/// authentication layers as `/v1/credentials/mailboxes`.
pub(crate) fn credentials_calendars_router(state: CredentialsCalendarsState) -> Router {
    Router::new()
        .route("/v1/credentials/calendars", post(create_calendar_handler))
        .with_state(state)
}

/// The state of the routes that take an App's key (AEGIS ADR-157, Update of
/// 2026-12-30, R12).
#[derive(Clone)]
pub(crate) struct CredentialsAppsState {
    pub(crate) credential_service: Option<Arc<dyn CredentialManagementService>>,
    /// Where the vault's audit rows go (AEGIS ADR-150 V7).
    pub(crate) audit: Arc<dyn VaultAuditSink>,
    /// `spec.zaru.web_client_id`: the client of a session on Zaru Web.
    pub(crate) web_client_id: String,
}

/// The routes that store and replace a connection holding an App's key, over
/// their own narrow state. Merged into the daemon router by
/// `router::create_router`, beneath the same authentication layers as
/// `/v1/credentials/api-keys`.
pub(crate) fn credentials_apps_router(state: CredentialsAppsState) -> Router {
    Router::new()
        .route("/v1/credentials/apps", post(store_app_handler))
        .route("/v1/credentials/{id}/app", post(replace_app_handler))
        .with_state(state)
}

/// The state of `POST /v1/credentials/api-keys`.
#[derive(Clone)]
pub(crate) struct CredentialsApiKeysState {
    pub(crate) credential_service: Option<Arc<dyn CredentialManagementService>>,
    /// Where the vault's audit rows go (AEGIS ADR-150 V7).
    pub(crate) audit: Arc<dyn VaultAuditSink>,
}

/// `POST /v1/credentials/api-keys`, over its own narrow state. Merged into
/// the daemon router by `router::create_router`, beneath the same
/// authentication layers as `GET /v1/credentials`.
pub(crate) fn credentials_api_keys_router(state: CredentialsApiKeysState) -> Router {
    Router::new()
        .route("/v1/credentials/api-keys", post(store_api_key_handler))
        .route(
            "/v1/credentials/mcp-servers",
            post(store_own_mcp_server_handler),
        )
        .with_state(state)
}

/// The state of `PUT` and `DELETE /v1/secrets/{path}`.
#[derive(Clone)]
pub(crate) struct SecretsByPathState {
    pub(crate) secrets_manager: Arc<SecretsManager>,
    /// Where the vault's audit rows go (AEGIS ADR-150 V7).
    pub(crate) audit: Arc<dyn VaultAuditSink>,
}

/// `PUT` and `DELETE /v1/secrets/{path}`, over their own narrow state.
/// Merged into the daemon router by `router::create_router` beside
/// `GET /v1/secrets/{path}`, beneath the same authentication layers.
pub(crate) fn secrets_by_path_router(state: SecretsByPathState) -> Router {
    Router::new()
        .route(
            "/v1/secrets/{path}",
            put(write_secret_handler).delete(delete_secret_handler),
        )
        .with_state(state)
}

/// `GET /v1/secrets`'s state (AEGIS ADR-150 V8): the secret store whose
/// platform paths it lists.
#[derive(Clone)]
pub(crate) struct SecretsListState {
    pub(crate) secrets_manager: Arc<SecretsManager>,
}

/// `GET /v1/secrets`, over its own narrow state. Merged into the daemon
/// router by `router::create_router` beside `GET /v1/secrets/{path}`,
/// beneath the same authentication layers.
pub(crate) fn secrets_list_router(state: SecretsListState) -> Router {
    Router::new()
        .route("/v1/secrets", get(list_secrets_handler))
        .with_state(state)
}

/// The caller kind a lifecycle row names for `actor`.
fn actor_caller(actor: &CredentialActor) -> VaultCaller {
    match actor {
        CredentialActor::User { .. } => VaultCaller::Session,
        CredentialActor::Operator { .. } => VaultCaller::Operator,
    }
}

/// The `after_state` of a lifecycle act on a binding that was carried out,
/// from the binding as it was read before the act (`None` when it could not
/// be read; the act itself decided who may reach it).
fn lifecycle_state(
    caller: VaultCaller,
    binding: Option<&aegis_orchestrator_core::domain::credential::UserCredentialBinding>,
) -> BindingAuditState {
    BindingAuditState {
        caller,
        tenant_id: binding.map(|b| b.tenant_id.as_str().to_string()),
        provider: binding.map(|b| b.provider.to_string()),
        binding_type: binding.map(|b| credential_type_name(&b.credential_type)),
        purpose: None,
        outcome: OUTCOME_ANSWERED.to_string(),
        execution_id: None,
    }
}

/// A credential type as the API spells it.
fn credential_type_name(t: &CredentialType) -> String {
    serde_json::to_value(t)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// The binding `binding_id` as `actor` may read it, for an audit row; a
/// binding that cannot be read gives a row with its fields null.
async fn binding_for_audit(
    svc: &Arc<dyn CredentialManagementService>,
    actor: &CredentialActor,
    binding_id: &CredentialBindingId,
) -> Option<aegis_orchestrator_core::domain::credential::UserCredentialBinding> {
    svc.get_binding(actor, binding_id).await.ok().flatten()
}

/// State of `GET /v1/credentials/oauth/providers`.
#[derive(Clone)]
pub(crate) struct CredentialsOAuthProvidersState {
    pub(crate) credential_service: Option<Arc<dyn CredentialManagementService>>,
}

/// `GET /v1/credentials/oauth/providers`, over its own narrow state. Merged
/// into the daemon router by `router::create_router`, beneath the same
/// authentication layers as `GET /v1/credentials`.
pub(crate) fn credentials_oauth_providers_router(state: CredentialsOAuthProvidersState) -> Router {
    Router::new()
        .route(
            "/v1/credentials/oauth/providers",
            get(list_oauth_providers_handler),
        )
        .with_state(state)
}

/// `GET /v1/credentials/oauth/providers` — the OAuth providers the node's
/// registry serves, each by its `provider` and display name, never a client
/// id or secret (AEGIS ADR-125, Update of 2026-10-04, clause 2), so that a
/// client lists what the registry serves.
async fn list_oauth_providers_handler(
    State(state): State<CredentialsOAuthProvidersState>,
    request: axum::extract::Request,
) -> Response {
    if let Err(r) = require_credential_scope(request.extensions(), ApiScope::CredentialList) {
        return r;
    }
    let Some(svc) = state.credential_service else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "Credential service not configured"})),
        )
            .into_response();
    };
    let providers = svc.oauth_providers();
    let count = providers.len();
    (
        StatusCode::OK,
        Json(json!({ "providers": providers, "count": count })),
    )
        .into_response()
}

/// Require that the caller holds `Operator` or `Admin` role.
#[allow(clippy::result_large_err)]
fn require_operator_or_admin(
    extensions: &axum::http::Extensions,
) -> Result<UserIdentity, Response> {
    let identity = extensions.get::<UserIdentity>().cloned().ok_or_else(|| {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Authentication required"})),
        )
            .into_response()
    })?;

    match &identity.identity_kind {
        IdentityKind::Operator {
            aegis_role: AegisRole::Operator | AegisRole::Admin,
        } => Ok(identity),
        _ => Err((
            StatusCode::FORBIDDEN,
            Json(json!({"error": "Operator or Admin role required"})),
        )
            .into_response()),
    }
}

// ============================================================================
// Request / Response types
// ============================================================================

#[derive(Debug, Deserialize)]
pub(crate) struct StoreApiKeyRequest {
    pub(crate) provider: String,
    pub(crate) label: String,
    /// "personal" | "team:\<uuid\>"
    pub(crate) scope: Option<String>,
    /// The raw API key value — treated as sensitive
    pub(crate) value: String,
    /// "secret" | "variable" | "service_account" | "oauth2"
    pub(crate) credential_type: String,
}

/// The body of `POST /v1/credentials/mailboxes`: ADR-125 D1's settings and
/// the password. `password` is a [`SensitiveString`], so the derived
/// `Debug` prints it redacted.
#[derive(Debug, Deserialize)]
pub(crate) struct CreateMailboxRequest {
    pub(crate) address: String,
    #[serde(default)]
    pub(crate) display_name: Option<String>,
    pub(crate) imap_host: String,
    pub(crate) imap_port: u16,
    pub(crate) imap_security: MailSecurity,
    pub(crate) smtp_host: String,
    pub(crate) smtp_port: u16,
    pub(crate) smtp_security: MailSecurity,
    pub(crate) username: String,
    pub(crate) password: SensitiveString,
    #[serde(default)]
    pub(crate) label: Option<String>,
    /// "personal" | "team:\<uuid\>"
    #[serde(default)]
    pub(crate) scope: Option<String>,
}

/// The body of `POST /v1/credentials/calendars` (AEGIS ADR-138 K10): the
/// server's URL, the user name and the password. `password` is a
/// [`SensitiveString`], so the derived `Debug` prints it redacted.
#[derive(Debug, Deserialize)]
pub(crate) struct CreateCalendarRequest {
    pub(crate) url: String,
    pub(crate) username: String,
    pub(crate) password: SensitiveString,
    #[serde(default)]
    pub(crate) label: Option<String>,
    /// "personal" | "team:\<uuid\>"
    #[serde(default)]
    pub(crate) scope: Option<String>,
}

/// Body for `POST /v1/credentials/apps`. It names no scope: the connection is
/// always the person's own. The key is a [`SensitiveString`], so the derived
/// `Debug` prints it redacted.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoreAppRequest {
    pub(crate) label: String,
    pub(crate) app_id: String,
    pub(crate) installation_id: String,
    pub(crate) private_key: SensitiveString,
}

/// Body for `POST /v1/credentials/{id}/app`: the key, and the App and the
/// installation it is for.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReplaceAppRequest {
    pub(crate) app_id: String,
    pub(crate) installation_id: String,
    pub(crate) private_key: SensitiveString,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AddGrantRequest {
    /// "agent" | "workflow" | "all_agents"
    pub(crate) target_type: String,
    /// Agent or workflow UUID string (required for "agent" and "workflow" targets)
    pub(crate) target_value: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct OAuthInitiateRequest {
    pub(crate) provider: String,
    pub(crate) redirect_uri: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct OAuthCallbackQuery {
    pub(crate) state: String,
    pub(crate) code: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WriteSecretRequest {
    pub(crate) data: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct RotateRequest {
    pub(crate) value: String,
}

// ============================================================================
// Parsing helpers
// ============================================================================

/// The 400 for a body that carries a value and could not be read: where it
/// went wrong and the fields expected. serde's message can quote the body,
/// so it is not answered.
fn body_refused(e: &serde_json::Error, fields: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error": format!(
                "Invalid JSON at line {} column {}: expected {fields}",
                e.line(),
                e.column()
            )
        })),
    )
        .into_response()
}

#[allow(clippy::result_large_err)]
/// A provider is the name the request gives, as given (AEGIS ADR-125,
/// Update of 2026-10-04, clause 1): no provider name is known here.
fn parse_provider(s: &str) -> Result<CredentialProvider, Response> {
    if s.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Provider name must not be empty"})),
        )
            .into_response());
    }
    Ok(CredentialProvider::new(s))
}

#[allow(clippy::result_large_err)]
fn parse_credential_scope(scope: Option<&str>) -> Result<CredentialScope, Response> {
    match scope {
        None | Some("personal") => Ok(CredentialScope::Personal),
        Some(s) if s.starts_with("team:") => {
            let team_str = &s["team:".len()..];
            let team_id = uuid::Uuid::parse_str(team_str).map_err(|_| {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": format!("Invalid team UUID in scope: {team_str}")})),
                )
                    .into_response()
            })?;
            Ok(CredentialScope::Team { team_id })
        }
        Some(other) => Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("Invalid scope: {other}. Expected 'personal' or 'team:<uuid>'")})),
        )
            .into_response()),
    }
}

#[allow(clippy::result_large_err)]
fn parse_grant_target(req: &AddGrantRequest) -> Result<GrantTarget, Response> {
    match req.target_type.as_str() {
        "all_agents" => Ok(GrantTarget::AllAgents),
        "agent" => {
            let val = req.target_value.as_deref().ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "target_value is required for agent grants"})),
                )
                    .into_response()
            })?;
            let id = uuid::Uuid::parse_str(val).map_err(|_| {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": format!("Invalid agent UUID: {val}")})),
                )
                    .into_response()
            })?;
            Ok(GrantTarget::Agent {
                agent_id: aegis_orchestrator_core::domain::agent::AgentId(id),
            })
        }
        "workflow" => {
            let val = req.target_value.as_deref().ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "target_value is required for workflow grants"})),
                )
                    .into_response()
            })?;
            let id = uuid::Uuid::parse_str(val).map_err(|_| {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": format!("Invalid workflow UUID: {val}")})),
                )
                    .into_response()
            })?;
            Ok(GrantTarget::Workflow { workflow_id: id })
        }
        other => Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("Invalid target_type: {other}. Expected 'agent', 'workflow', or 'all_agents'")})),
        )
            .into_response()),
    }
}

#[allow(clippy::result_large_err)]
fn parse_binding_id(id: &str) -> Result<CredentialBindingId, Response> {
    uuid::Uuid::parse_str(id)
        .map(CredentialBindingId)
        .map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("Invalid credential binding ID: {id}")})),
            )
                .into_response()
        })
}

#[allow(clippy::result_large_err)]
fn parse_grant_id(id: &str) -> Result<CredentialGrantId, Response> {
    uuid::Uuid::parse_str(id)
        .map(CredentialGrantId)
        .map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("Invalid grant ID: {id}")})),
            )
                .into_response()
        })
}

#[allow(clippy::result_large_err)]
fn parse_credential_type(s: &str) -> Result<CredentialType, Response> {
    match s {
        "secret" => Ok(CredentialType::Secret),
        "variable" => Ok(CredentialType::Variable),
        "service_account" => Ok(CredentialType::ServiceAccount),
        "oauth2" => Ok(CredentialType::OAuth2),
        _ => Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("Unknown credential type: {}", s)})),
        )
            .into_response()),
    }
}

// ============================================================================
// Credential Handlers
// ============================================================================

/// `GET /v1/credentials` — list all credential bindings owned by the caller.
pub(crate) async fn list_credentials_handler(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
) -> Response {
    list_credentials_answer(state.credential_service.clone(), request).await
}

/// The answer of `GET /v1/credentials` over `credential_service`.
pub(crate) async fn list_credentials_answer(
    credential_service: Option<Arc<dyn CredentialManagementService>>,
    request: axum::extract::Request,
) -> Response {
    let (user_id, tenant_id) =
        match require_credential_scope(request.extensions(), ApiScope::CredentialList) {
            Ok(v) => v,
            Err(r) => return r,
        };

    let svc = match &credential_service {
        Some(s) => s.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "Credential service not configured"})),
            )
                .into_response();
        }
    };

    match svc.list_bindings(&tenant_id, &user_id).await {
        Ok(bindings) => {
            let count = bindings.len();
            (
                StatusCode::OK,
                Json(json!({
                    "credentials": bindings,
                    "count": count,
                })),
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

/// `POST /v1/credentials/api-keys` — store a new API key credential. A key
/// whose provider names a remote server of this node is grounded there
/// first and stored with its `reach`, or refused and not stored (AEGIS
/// ADR-132 (7a) S2).
pub(crate) async fn store_api_key_handler(
    State(state): State<CredentialsApiKeysState>,
    request: axum::extract::Request,
) -> Response {
    store_api_key_answer(
        state.credential_service.clone(),
        state.audit.clone(),
        request,
    )
    .await
}

/// The answer of `POST /v1/credentials/api-keys` over `credential_service`;
/// a stored binding appends its `vault.binding_stored` row to `audit`.
pub(crate) async fn store_api_key_answer(
    credential_service: Option<Arc<dyn CredentialManagementService>>,
    audit: Arc<dyn VaultAuditSink>,
    request: axum::extract::Request,
) -> Response {
    let (user_id, tenant_id) =
        match require_credential_scope(request.extensions(), ApiScope::CredentialCreate) {
            Ok(v) => v,
            Err(r) => return r,
        };

    let body = match axum::body::to_bytes(request.into_body(), 1024 * 64).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "Invalid request body"})),
            )
                .into_response();
        }
    };

    let payload: StoreApiKeyRequest = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => {
            return body_refused(
                &e,
                "the fields provider, label, value and credential_type, and optionally scope",
            );
        }
    };

    let provider = match parse_provider(&payload.provider) {
        Ok(p) => p,
        Err(r) => return r,
    };

    let scope = match parse_credential_scope(payload.scope.as_deref()) {
        Ok(s) => s,
        Err(r) => return r,
    };

    let credential_type = match parse_credential_type(&payload.credential_type) {
        Ok(t) => t,
        Err(r) => return r,
    };

    let svc = match &credential_service {
        Some(s) => s.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "Credential service not configured"})),
            )
                .into_response();
        }
    };

    let row_state = BindingAuditState {
        caller: VaultCaller::Session,
        tenant_id: Some(tenant_id.as_str().to_string()),
        provider: Some(provider.to_string()),
        binding_type: Some(credential_type_name(&credential_type)),
        purpose: None,
        outcome: OUTCOME_ANSWERED.to_string(),
        execution_id: None,
    };
    let actor_id = user_id.clone();
    match svc
        .store_api_key(StoreApiKeyCommand {
            owner_user_id: user_id,
            tenant_id,
            provider,
            label: payload.label,
            scope,
            api_key_value: SensitiveString::new(&payload.value),
            credential_type,
        })
        .await
    {
        Ok(binding_id) => {
            append_after_act(
                audit.as_ref(),
                VaultAuditRow::binding(
                    actor_id,
                    VaultAction::BindingStored,
                    binding_id,
                    &row_state,
                ),
            )
            .await;
            (
                StatusCode::CREATED,
                Json(json!({"id": binding_id.to_string()})),
            )
                .into_response()
        }
        Err(e) => reach_refusal(&e).unwrap_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": e.to_string()})),
            )
                .into_response()
        }),
    }
}

/// The body `POST /v1/credentials/mcp-servers` accepts. A personal server
/// with no template sends `token`. A template sends `credential_template`
/// and `secret` and omits `token`. `team_id` is set only for `scope: team`.
#[derive(Debug, Deserialize)]
struct StoreOwnMcpRequest {
    name: String,
    label: String,
    url: String,
    scope: String,
    #[serde(default)]
    team_id: Option<uuid::Uuid>,
    #[serde(default)]
    token: Option<SensitiveString>,
    #[serde(default)]
    credential_template: Option<aegis_orchestrator_core::domain::own_mcp::CredentialTemplate>,
    #[serde(default)]
    secret: Option<serde_json::Map<String, serde_json::Value>>,
}

/// `POST /v1/credentials/mcp-servers` (AEGIS ADR-137 R1, ADR-158 R14).
pub(crate) async fn store_own_mcp_server_handler(
    State(state): State<CredentialsApiKeysState>,
    request: axum::extract::Request,
) -> Response {
    let (user_id, tenant_id) =
        match require_credential_scope(request.extensions(), ApiScope::CredentialCreate) {
            Ok(v) => v,
            Err(r) => return r,
        };
    let body = match axum::body::to_bytes(request.into_body(), 1024 * 64).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "Invalid request body"})),
            )
                .into_response();
        }
    };
    let payload: StoreOwnMcpRequest = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => {
            return body_refused(
                &e,
                "the fields name, label, url and scope, and token, or credential_template and secret",
            );
        }
    };
    let scope = match own_mcp_scope(&payload.scope, payload.team_id) {
        Ok(scope) => scope,
        Err(answer) => return answer,
    };
    let svc = match &state.credential_service {
        Some(s) => s.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "Credential service not configured"})),
            )
                .into_response();
        }
    };
    let provider_name = payload.name.clone();
    let actor_id = user_id.clone();
    let tenant_for_audit = tenant_id.as_str().to_string();
    match svc
        .store_own_mcp_server(StoreOwnMcpServer {
            owner_user_id: user_id,
            tenant_id,
            name: payload.name,
            label: payload.label,
            url: payload.url,
            scope,
            token: payload.token,
            template: payload.credential_template,
            secret: payload.secret,
        })
        .await
    {
        Ok(binding) => {
            append_after_act(
                state.audit.as_ref(),
                VaultAuditRow::binding(
                    actor_id,
                    VaultAction::BindingStored,
                    binding.id,
                    &BindingAuditState {
                        caller: VaultCaller::Session,
                        tenant_id: Some(tenant_for_audit),
                        provider: Some(provider_name),
                        binding_type: Some("secret".to_string()),
                        purpose: None,
                        outcome: OUTCOME_ANSWERED.to_string(),
                        execution_id: None,
                    },
                ),
            )
            .await;
            (StatusCode::CREATED, Json(own_mcp_binding_body(&binding))).into_response()
        }
        Err(refusal) => own_mcp_refusal_answer(&refusal),
    }
}

/// The scope an own server's body names (ADR-158 R14), or the 422 that
/// refuses it.
#[allow(clippy::result_large_err)]
fn own_mcp_scope(scope: &str, team_id: Option<uuid::Uuid>) -> Result<CredentialScope, Response> {
    match scope {
        "personal" => Ok(CredentialScope::Personal),
        "tenant" => Ok(CredentialScope::Tenant),
        "team" => match team_id {
            Some(team_id) => Ok(CredentialScope::Team { team_id }),
            None => Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"message": "A server for a team names that team."})),
            )
                .into_response()),
        },
        _ => Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"message": "The server's scope must be personal, team, or tenant."})),
        )
            .into_response()),
    }
}

/// The answer of an own server's refusal: 422, 403, 409, 502 or 503 with its
/// sentence as `message` (a tier refusal also carries `error: tier_limit`, and
/// a change that lost to another one `error: changed_meanwhile`); a binding
/// the caller may not reach is answered as the other by-id routes answer one
/// that does not exist.
fn own_mcp_refusal_answer(
    refusal: &aegis_orchestrator_core::domain::own_mcp::OwnMcpRefusal,
) -> Response {
    use aegis_orchestrator_core::domain::own_mcp::OwnMcpRefusal;
    let status = match refusal {
        OwnMcpRefusal::Forbidden => StatusCode::FORBIDDEN,
        OwnMcpRefusal::GatewayUnreachable(_) => StatusCode::BAD_GATEWAY,
        OwnMcpRefusal::Unprocessable(_) => StatusCode::UNPROCESSABLE_ENTITY,
        // AEGIS ADR-137 R6, R7 (own-servers-antifragile (c)): the gateway's
        // code travels with the sentence to the vault.
        OwnMcpRefusal::ListingRefused { code, .. } => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "error": "binding_reach_unknown",
                    "code": code,
                    "message": refusal.sentence(),
                })),
            )
                .into_response();
        }
        OwnMcpRefusal::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        OwnMcpRefusal::ChangedMeanwhile => {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error": "changed_meanwhile", "message": refusal.sentence()})),
            )
                .into_response();
        }
        // ADR-078 SD5: answered as every other tier refusal is.
        OwnMcpRefusal::TierLimit(_) => {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({"error": "tier_limit", "message": refusal.sentence()})),
            )
                .into_response();
        }
        OwnMcpRefusal::NotFound => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "Credential binding not found"})),
            )
                .into_response();
        }
    };
    (status, Json(json!({"message": refusal.sentence()}))).into_response()
}

/// The body `PATCH /v1/credentials/{id}` accepts for an own MCP server: the
/// settings to change; a field left out keeps its stored value. `team_id`
/// goes with `scope: team`. The token and the secret JSON are replaced
/// through `/rotate`, never here.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateOwnMcpRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    team_id: Option<uuid::Uuid>,
    #[serde(default)]
    credential_template: Option<aegis_orchestrator_core::domain::own_mcp::CredentialTemplate>,
}

/// `PATCH /v1/credentials/{id}` — edit an own MCP server's settings (AEGIS
/// ADR-137 R1, R2, R7; ADR-158 R14, R15). 200 with the binding as the store
/// answers it; a refusal as the store's, with nothing changed.
pub(crate) async fn update_own_mcp_server_handler(
    State(state): State<CredentialsByIdState>,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let (actor, sub) = match credential_actor(request.extensions(), ApiScope::CredentialRotate) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let binding_id = match parse_binding_id(&id) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let body = match axum::body::to_bytes(request.into_body(), 1024 * 64).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "Invalid request body"})),
            )
                .into_response();
        }
    };
    let payload: UpdateOwnMcpRequest = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => {
            return body_refused(
                &e,
                "the fields name, label, url, scope, team_id and credential_template, each optional",
            );
        }
    };
    let scope = match payload.scope.as_deref() {
        None => None,
        Some(scope) => match own_mcp_scope(scope, payload.team_id) {
            Ok(scope) => Some(scope),
            Err(answer) => return answer,
        },
    };
    let svc = match &state.credential_service {
        Some(s) => s.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "Credential service not configured"})),
            )
                .into_response();
        }
    };
    // A label alone renames a binding of any type; an own MCP server's is
    // checked with its other settings.
    let label_only = payload.name.is_none()
        && payload.url.is_none()
        && scope.is_none()
        && payload.credential_template.is_none();
    let new_label = payload.label.clone();
    // A changed scope can move the server; the row then names both tenants,
    // so nothing is changed while the one it is in cannot be read.
    let before = match scope {
        Some(_) => match svc.get_binding(&actor, &binding_id).await {
            Ok(before) => before,
            Err(_) => {
                return own_mcp_refusal_answer(
                    &aegis_orchestrator_core::domain::own_mcp::OwnMcpRefusal::Unavailable,
                )
            }
        },
        None => None,
    };
    match svc
        .update_own_mcp_server(
            &actor,
            &binding_id,
            aegis_orchestrator_core::application::credential_service::UpdateOwnMcpServer {
                name: payload.name,
                label: payload.label,
                url: payload.url,
                scope,
                template: payload.credential_template,
            },
        )
        .await
    {
        Ok(binding) => {
            let mut row = VaultAuditRow::binding(
                sub,
                VaultAction::BindingStored,
                binding.id,
                &lifecycle_state(actor_caller(&actor), Some(&binding)),
            );
            if let Some(before) = before.filter(|b| b.tenant_id != binding.tenant_id) {
                row = row.moved_from(before.tenant_id.as_str());
            }
            append_after_act(state.audit.as_ref(), row).await;
            (StatusCode::OK, Json(own_mcp_binding_body(&binding))).into_response()
        }
        Err(aegis_orchestrator_core::domain::own_mcp::OwnMcpRefusal::Unprocessable(sentence))
            if label_only
                && sentence == aegis_orchestrator_core::domain::own_mcp::NOT_AN_OWN_SERVER =>
        {
            let Some(label) = new_label else {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "label_refused",
                        "message": aegis_orchestrator_core::domain::credential::LABEL_REFUSAL})),
                )
                    .into_response();
            };
            match svc.relabel_binding(&actor, &binding_id, &label).await {
                Ok(binding) => {
                    append_after_act(
                        state.audit.as_ref(),
                        VaultAuditRow::binding(
                            sub,
                            VaultAction::BindingStored,
                            binding.id,
                            &lifecycle_state(actor_caller(&actor), Some(&binding)),
                        ),
                    )
                    .await;
                    (StatusCode::OK, Json(json!({"credential": binding}))).into_response()
                }
                Err(e) => reach_refusal(&e).unwrap_or_else(|| {
                    (
                        StatusCode::NOT_FOUND,
                        Json(json!({"error": "Credential binding not found"})),
                    )
                        .into_response()
                }),
            }
        }
        Err(refusal) => own_mcp_refusal_answer(&refusal),
    }
}

/// `GET /v1/credentials/{id}/tools` — the tools an own MCP server lists now,
/// by name and description, through the gateway with the stored credential
/// (AEGIS ADR-137 R6, R7). Nothing is kept; the credential is not answered.
pub(crate) async fn own_mcp_tools_handler(
    State(state): State<CredentialsByIdState>,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let (actor, _sub) = match credential_actor(request.extensions(), ApiScope::CredentialRead) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let binding_id = match parse_binding_id(&id) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let svc = match &state.credential_service {
        Some(s) => s.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "Credential service not configured"})),
            )
                .into_response();
        }
    };
    match svc.own_mcp_tools(&actor, &binding_id).await {
        Ok(tools) => {
            let count = tools.len();
            (
                StatusCode::OK,
                Json(json!({"tools": tools, "count": count})),
            )
                .into_response()
        }
        Err(refusal) => own_mcp_refusal_answer(&refusal),
    }
}

/// The stored binding the vault form reads. The token, the secret JSON,
/// `value` and any password are not in it.
fn own_mcp_binding_body(
    binding: &aegis_orchestrator_core::domain::credential::UserCredentialBinding,
) -> serde_json::Value {
    let (scope, team_id) = match &binding.scope {
        CredentialScope::Personal => ("personal", None),
        CredentialScope::Tenant => ("tenant", None),
        CredentialScope::Team { team_id } => ("team", Some(team_id.to_string())),
    };
    let mut metadata = serde_json::Map::new();
    metadata.insert(
        "label".to_string(),
        serde_json::Value::String(binding.metadata.label.clone()),
    );
    if let Some(url) = &binding.metadata.service_url {
        metadata.insert(
            "service_url".to_string(),
            serde_json::Value::String(url.clone()),
        );
    }
    if let Some(reach) = &binding.metadata.reach {
        if let Ok(value) = serde_json::to_value(reach) {
            metadata.insert("reach".to_string(), value);
        }
    }
    if let Some(template) = &binding.metadata.credential_template {
        if let Ok(value) = serde_json::to_value(template) {
            metadata.insert("credential_template".to_string(), value);
        }
    }
    let mut body = serde_json::Map::new();
    body.insert(
        "id".to_string(),
        serde_json::Value::String(binding.id.to_string()),
    );
    // AEGIS ADR-137 Update 2026-12-05 N1: `name` is the name the person
    // gave it; `family` prefixes its tools (the name and its scope's short
    // id), as the model calls them.
    body.insert(
        "name".to_string(),
        serde_json::Value::String(aegis_orchestrator_core::domain::own_mcp::binding_own_name(
            binding,
        )),
    );
    body.insert(
        "family".to_string(),
        serde_json::Value::String(binding.provider.as_str().to_string()),
    );
    body.insert(
        "scope".to_string(),
        serde_json::Value::String(scope.to_string()),
    );
    if let Some(team_id) = team_id {
        body.insert("team_id".to_string(), serde_json::Value::String(team_id));
    }
    // The workspace the server is in now (Zaru ADR-0085 S4).
    body.insert(
        "tenant_id".to_string(),
        serde_json::Value::String(binding.tenant_id.as_str().to_string()),
    );
    body.insert("metadata".to_string(), serde_json::Value::Object(metadata));
    serde_json::Value::Object(body)
}

/// `POST /v1/credentials/mailboxes` — create an SMTP-with-IMAP mailbox
/// (AEGIS ADR-125 D1). The service checks both servers before it stores
/// anything: 201 with the binding's metadata when both accept, 422
/// `mailbox_unreachable` with the refusing server's reply otherwise, and 422
/// `mailbox_host_not_allowed` naming the field when a host or port is
/// outside the rule (mail ports, public addresses), with no connection
/// made. The password is never in a response or a log line.
pub(crate) async fn create_mailbox_handler(
    State(state): State<CredentialsMailboxesState>,
    request: axum::extract::Request,
) -> Response {
    let (user_id, tenant_id) =
        match require_credential_scope(request.extensions(), ApiScope::CredentialCreate) {
            Ok(v) => v,
            Err(r) => return r,
        };

    let body = match axum::body::to_bytes(request.into_body(), 1024 * 64).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "Invalid request body"})),
            )
                .into_response();
        }
    };

    // serde's message can quote the offending value, which may be the
    // password, so only its position is answered.
    let payload: CreateMailboxRequest = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": format!(
                        "Invalid mailbox body at line {} column {}: expected the fields address, imap_host, imap_port, imap_security (tls or starttls), smtp_host, smtp_port, smtp_security, username and password",
                        e.line(),
                        e.column()
                    )
                })),
            )
                .into_response();
        }
    };

    let scope = match parse_credential_scope(payload.scope.as_deref()) {
        Ok(s) => s,
        Err(r) => return r,
    };

    let svc = match &state.credential_service {
        Some(s) => s.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "Credential service not configured"})),
            )
                .into_response();
        }
    };

    let command = CreateImapMailboxCommand {
        owner_user_id: user_id,
        tenant_id,
        label: payload.label,
        scope,
        settings: MailboxSettings {
            address: payload.address,
            display_name: payload.display_name,
            imap_host: payload.imap_host,
            imap_port: payload.imap_port,
            imap_security: payload.imap_security,
            smtp_host: payload.smtp_host,
            smtp_port: payload.smtp_port,
            smtp_security: payload.smtp_security,
            username: payload.username,
        },
        password: payload.password,
    };

    match svc.create_imap_mailbox(command).await {
        Ok(binding) => {
            append_after_act(
                state.audit.as_ref(),
                VaultAuditRow::binding(
                    binding.owner_user_id.clone(),
                    VaultAction::BindingStored,
                    binding.id,
                    &lifecycle_state(VaultCaller::Session, Some(&binding)),
                ),
            )
            .await;
            (
                StatusCode::CREATED,
                Json(json!({"id": binding.id.to_string(), "credential": binding})),
            )
                .into_response()
        }
        Err(e) => match e.downcast_ref::<CredentialError>() {
            Some(CredentialError::MailboxUnreachable { protocol, reply }) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "error": "mailbox_unreachable",
                    "protocol": protocol,
                    "reply": reply,
                })),
            )
                .into_response(),
            Some(CredentialError::MailboxHostNotAllowed { field, reason }) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "error": "mailbox_host_not_allowed",
                    "field": field,
                    "message": reason,
                })),
            )
                .into_response(),
            Some(CredentialError::InvalidMailboxSettings(detail)) => (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("Invalid mailbox settings: {detail}")})),
            )
                .into_response(),
            // ADR-078 SD5 and ADR-158 R14: past the tier, or a team the person
            // does not manage.
            _ => reach_refusal(&e).unwrap_or_else(|| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": e.to_string()})),
                )
                    .into_response()
            }),
        },
    }
}

/// `POST /v1/credentials/calendars` — connect a calendar account by
/// password (AEGIS ADR-138 K10). The service holds the server to the address
/// rule and checks it by a `PROPFIND` with HTTP Basic before it stores
/// anything: 201 with the binding's metadata when the server names a
/// calendar home set, 422 `calendar_host_not_allowed` naming the field when
/// the URL is outside the rule (nothing dialled), and 422
/// `calendar_unreachable` with the server's status and reply otherwise. The
/// password is never in a response or a log line.
pub(crate) async fn create_calendar_handler(
    State(state): State<CredentialsCalendarsState>,
    request: axum::extract::Request,
) -> Response {
    let (user_id, tenant_id) =
        match require_credential_scope(request.extensions(), ApiScope::CredentialCreate) {
            Ok(v) => v,
            Err(r) => return r,
        };

    let body = match axum::body::to_bytes(request.into_body(), 1024 * 64).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "Invalid request body"})),
            )
                .into_response();
        }
    };

    // serde's message can quote the offending value, which may be the
    // password, so only its position is answered.
    let payload: CreateCalendarRequest = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": format!(
                        "Invalid calendar body at line {} column {}: expected the fields url, username and password",
                        e.line(),
                        e.column()
                    )
                })),
            )
                .into_response();
        }
    };

    let scope = match parse_credential_scope(payload.scope.as_deref()) {
        Ok(s) => s,
        Err(r) => return r,
    };

    let svc = match &state.credential_service {
        Some(s) => s.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "Credential service not configured"})),
            )
                .into_response();
        }
    };

    let command = CreateCalDavCalendarCommand {
        owner_user_id: user_id,
        tenant_id,
        label: payload.label,
        scope,
        url: payload.url,
        username: payload.username,
        password: payload.password,
    };

    match svc.create_caldav_calendar(command).await {
        Ok(binding) => {
            append_after_act(
                state.audit.as_ref(),
                VaultAuditRow::binding(
                    binding.owner_user_id.clone(),
                    VaultAction::BindingStored,
                    binding.id,
                    &lifecycle_state(VaultCaller::Session, Some(&binding)),
                ),
            )
            .await;
            (
                StatusCode::CREATED,
                Json(json!({"id": binding.id.to_string(), "credential": binding})),
            )
                .into_response()
        }
        Err(e) => match e.downcast_ref::<CredentialError>() {
            Some(CredentialError::CalendarUnreachable { status, reply }) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "error": "calendar_unreachable",
                    "status": status,
                    "reply": reply,
                })),
            )
                .into_response(),
            Some(CredentialError::CalendarHostNotAllowed { field, reason }) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "error": "calendar_host_not_allowed",
                    "field": field,
                    "message": reason,
                })),
            )
                .into_response(),
            Some(CredentialError::InvalidCalendarSettings(detail)) => (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("Invalid calendar settings: {detail}")})),
            )
                .into_response(),
            // ADR-078 SD5 and ADR-158 R14: past the tier, or a team the person
            // does not manage.
            _ => reach_refusal(&e).unwrap_or_else(|| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": e.to_string()})),
                )
                    .into_response()
            }),
        },
    }
}

/// Who asks, the service and the body of a route that takes an App's key: a
/// person with `scope`, signed in on Zaru Web. A key of the platform or a
/// client's token is refused with 403 `web_only`. A body that does not read is
/// answered by its position alone, since serde's message can quote the key.
#[allow(clippy::result_large_err)]
async fn app_form<T: serde::de::DeserializeOwned>(
    state: &CredentialsAppsState,
    scope: ApiScope,
    request: axum::extract::Request,
) -> Result<(String, TenantId, Arc<dyn CredentialManagementService>, T), Response> {
    let refused =
        |status: StatusCode, body: serde_json::Value| (status, Json(body)).into_response();
    let (user_id, tenant_id) = require_credential_scope(request.extensions(), scope)?;
    let client = request
        .extensions()
        .get::<TokenClaims>()
        .and_then(|claims| claims.str_claim("azp"));
    if client != Some(state.web_client_id.as_str()) {
        return Err(refused(
            StatusCode::FORBIDDEN,
            json!({
                "error": "web_only",
                "message": "An App's key is given signed in on the web, in the vault's own form.",
            }),
        ));
    }
    let body = axum::body::to_bytes(request.into_body(), 1024 * 64)
        .await
        .map_err(|_| {
            refused(
                StatusCode::BAD_REQUEST,
                json!({"error": "Invalid request body"}),
            )
        })?;
    let payload = serde_json::from_slice(&body).map_err(|e| {
        refused(
            StatusCode::BAD_REQUEST,
            json!({
                "error": format!(
                    "Invalid App connection body at line {} column {}: expected the texts app_id, installation_id and private_key, and label for a new one",
                    e.line(),
                    e.column()
                )
            }),
        )
    })?;
    let service = state.credential_service.clone().ok_or_else(|| {
        refused(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "Credential service not configured"}),
        )
    })?;
    Ok((user_id, tenant_id, service, payload))
}

fn app_failure(e: anyhow::Error) -> Response {
    reach_refusal(&e).unwrap_or_else(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response()
    })
}

/// `POST /v1/credentials/apps` — store a person's own connection that holds an
/// App's key (AEGIS ADR-157, Update of 2026-12-30, R12): 201 with its
/// metadata, 400 `invalid_app_connection` for an id that is no number or a key
/// that is none. The key is sent nowhere to be checked, and no answer and no
/// log line holds it. It is stored to the end, with its audit row, though the
/// person stops waiting.
pub(crate) async fn store_app_handler(
    State(state): State<CredentialsAppsState>,
    request: axum::extract::Request,
) -> Response {
    let form = app_form::<StoreAppRequest>(&state, ApiScope::CredentialCreate, request).await;
    let (owner_user_id, tenant_id, service, payload) = match form {
        Ok(form) => form,
        Err(refused) => return refused,
    };
    let command = StoreAppConnection {
        owner_user_id,
        tenant_id,
        label: payload.label,
        key: AppKey {
            app_id: payload.app_id,
            installation_id: payload.installation_id,
            private_key: payload.private_key,
        },
    };
    let stored = to_its_end(async move {
        let binding = service.store_app_connection(command).await?;
        append_after_act(
            state.audit.as_ref(),
            VaultAuditRow::binding(
                binding.owner_user_id.clone(),
                VaultAction::BindingStored,
                binding.id,
                &lifecycle_state(VaultCaller::Session, Some(&binding)),
            ),
        )
        .await;
        anyhow::Ok(binding)
    });
    let binding = match stored.await {
        Ok(binding) => binding,
        Err(e) => return app_failure(e),
    };
    (
        StatusCode::CREATED,
        Json(json!({"id": binding.id.to_string(), "credential": binding})),
    )
        .into_response()
}

/// `POST /v1/credentials/{id}/app` — replace the key of the person's own
/// connection, with the App and the installation it is for. Another person's
/// reads as one that does not exist, to a team's manager and an operator too.
/// The service writes the audit row, with the key itself: a refusal can come
/// after that. It is replaced to the end though the person stops waiting.
pub(crate) async fn replace_app_handler(
    State(state): State<CredentialsAppsState>,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let form = app_form::<ReplaceAppRequest>(&state, ApiScope::CredentialRotate, request).await;
    let (user_id, tenant_id, service, payload) = match form {
        Ok(form) => form,
        Err(refused) => return refused,
    };
    let binding_id = match parse_binding_id(&id) {
        Ok(id) => id,
        Err(refused) => return refused,
    };
    let key = AppKey {
        app_id: payload.app_id,
        installation_id: payload.installation_id,
        private_key: payload.private_key,
    };
    let replaced = to_its_end(async move {
        service
            .replace_app_connection(&user_id, &tenant_id, &binding_id, key)
            .await
    });
    let binding = match replaced.await {
        Ok(Some(binding)) => binding,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "Credential binding not found"})),
            )
                .into_response();
        }
        Err(e) => return app_failure(e),
    };
    (StatusCode::OK, Json(json!({"credential": binding}))).into_response()
}

/// `GET /v1/credentials/{id}` — fetch a single credential binding.
pub(crate) async fn get_credential_handler(
    State(state): State<CredentialsByIdState>,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let (actor, _sub) = match credential_actor(request.extensions(), ApiScope::CredentialRead) {
        Ok(v) => v,
        Err(r) => return r,
    };

    let binding_id = match parse_binding_id(&id) {
        Ok(b) => b,
        Err(r) => return r,
    };

    let svc = match &state.credential_service {
        Some(s) => s.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "Credential service not configured"})),
            )
                .into_response();
        }
    };

    match svc.get_binding(&actor, &binding_id).await {
        Ok(Some(binding)) => (StatusCode::OK, Json(json!({"credential": binding}))).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Credential binding not found"})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

/// `DELETE /v1/credentials/{id}` — revoke a credential binding.
pub(crate) async fn revoke_credential_handler(
    State(state): State<CredentialsByIdState>,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let (actor, sub) = match credential_actor(request.extensions(), ApiScope::CredentialDelete) {
        Ok(v) => v,
        Err(r) => return r,
    };

    let binding_id = match parse_binding_id(&id) {
        Ok(b) => b,
        Err(r) => return r,
    };

    let svc = match &state.credential_service {
        Some(s) => s.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "Credential service not configured"})),
            )
                .into_response();
        }
    };

    // Read before the act: a revoke deletes the binding's row.
    let before = binding_for_audit(&svc, &actor, &binding_id).await;
    match svc.revoke_binding(&actor, &binding_id).await {
        Ok(()) => {
            append_after_act(
                state.audit.as_ref(),
                VaultAuditRow::binding(
                    sub,
                    VaultAction::BindingRevoked,
                    binding_id,
                    &lifecycle_state(actor_caller(&actor), before.as_ref()),
                ),
            )
            .await;
            (StatusCode::OK, Json(json!({"status": "revoked", "id": id}))).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

/// `POST /v1/credentials/{id}/rotate` — rotate the underlying secret value.
pub(crate) async fn rotate_credential_handler(
    State(state): State<CredentialsByIdState>,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let (actor, sub) = match credential_actor(request.extensions(), ApiScope::CredentialRotate) {
        Ok(v) => v,
        Err(r) => return r,
    };

    let binding_id = match parse_binding_id(&id) {
        Ok(b) => b,
        Err(r) => return r,
    };

    let body = match axum::body::to_bytes(request.into_body(), 1024 * 64).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "Invalid request body"})),
            )
                .into_response();
        }
    };

    let payload: RotateRequest = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => return body_refused(&e, "the field value"),
    };

    let svc = match &state.credential_service {
        Some(s) => s.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "Credential service not configured"})),
            )
                .into_response();
        }
    };

    let before = binding_for_audit(&svc, &actor, &binding_id).await;
    match svc
        .rotate_credential(&actor, &binding_id, SensitiveString::new(&payload.value))
        .await
    {
        Ok(()) => {
            append_after_act(
                state.audit.as_ref(),
                VaultAuditRow::binding(
                    sub,
                    VaultAction::BindingRotated,
                    binding_id,
                    &lifecycle_state(actor_caller(&actor), before.as_ref()),
                ),
            )
            .await;
            (StatusCode::OK, Json(json!({"status": "rotated", "id": id}))).into_response()
        }
        Err(e) => reach_refusal(&e).unwrap_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": e.to_string()})),
            )
                .into_response()
        }),
    }
}

// Refusal codes and sentences of the value reads (AEGIS ADR-150 V3, V10).
// They name no decision record: they are text a person or a client reads.
pub(crate) const VAULT_VALUE_OWNER_ONLY: &str = "vault_value_owner_only";
const VAULT_VALUE_OWNER_ONLY_SENTENCE: &str =
    "A key's value is answered only to the person who owns it.";
pub(crate) const VAULT_VALUE_NOT_READABLE: &str = "vault_value_not_readable";
const VAULT_VALUE_NOT_READABLE_SENTENCE: &str =
    "This connection's value is not answered by the vault; it is used only inside the platform.";
pub(crate) const VAULT_PURPOSE_REQUIRED: &str = "vault_purpose_required";
const VAULT_PURPOSE_REQUIRED_SENTENCE: &str =
    "Name the purpose of this read: lowercase letters, digits and dashes, at most 64 characters.";
/// The audited outcome of a read whose token lacks the scope; its answer is
/// [`require_scope`]'s.
const VAULT_INSUFFICIENT_SCOPE: &str = "insufficient_scope";
pub(crate) const VAULT_UNAVAILABLE: &str = "vault_unavailable";
const VAULT_UNAVAILABLE_SENTENCE: &str =
    "The vault could not be read right now. Try again in a moment.";
/// The outcome a refused value read records for a binding that does not
/// exist or is not the caller's own; its answer carries no code.
const OUTCOME_NOT_FOUND: &str = "not_found";

/// A refusal of a value read: its status, its code and its sentence.
pub(crate) fn vault_refusal(status: StatusCode, code: &str) -> Response {
    let message = match code {
        VAULT_VALUE_OWNER_ONLY => VAULT_VALUE_OWNER_ONLY_SENTENCE,
        VAULT_VALUE_NOT_READABLE => VAULT_VALUE_NOT_READABLE_SENTENCE,
        VAULT_PURPOSE_REQUIRED => VAULT_PURPOSE_REQUIRED_SENTENCE,
        _ => VAULT_UNAVAILABLE_SENTENCE,
    };
    (status, Json(json!({"error": code, "message": message}))).into_response()
}

/// The purpose a value read names (AEGIS ADR-150 V3): 1 to 64 characters of
/// lowercase letters, digits and dashes, read from the body's `purpose`.
/// `None` for a body that is not JSON, a missing purpose, or one outside
/// the rule; an invalid purpose is never recorded.
pub(crate) fn read_purpose(body: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let purpose = value.get("purpose")?.as_str()?;
    let valid = (1..=64).contains(&purpose.len())
        && purpose
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    valid.then(|| purpose.to_string())
}

/// `POST /v1/credentials/{id}/value` — answer a key binding's value to the
/// person who owns it, from their own session, for a named purpose (AEGIS
/// ADR-150 V3), in the request's workspace: the team's tenant when the
/// person sent `X-Tenant-Id` of a team they are an active member of, else
/// their own (ADR-111). A key is read in the workspace it was stored in.
/// 200 `{id, provider, value}` with `Cache-Control: no-store` for the
/// caller's own personal, active `secret` binding with no reach, in that
/// workspace's tenant;
/// 403 `vault_value_owner_only` to an operator or any identity that is not
/// a person; 400 `vault_purpose_required`; 404 as the by-id routes answer
/// for a binding that does not exist, is in another workspace, is another
/// person's, or is a team binding of which the caller is a member; 422
/// `vault_value_not_readable` for the caller's own binding of another type,
/// scope, status or with a reach; 503 `vault_unavailable` when the store cannot be read or the
/// audit row cannot be written. Every answer writes one row (V7), the
/// value's before it is answered; no row, log line or error carries the
/// value.
pub(crate) async fn read_credential_value_handler(
    State(state): State<CredentialsByIdState>,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let Some(identity) = request.extensions().get::<UserIdentity>().cloned() else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Authentication required"})),
        )
            .into_response();
    };
    let audit = state.audit.clone();
    let refuse =
        |caller: VaultCaller,
         tenant_id: Option<String>,
         binding: Option<&aegis_orchestrator_core::domain::credential::UserCredentialBinding>,
         purpose: Option<String>,
         outcome: &str| {
            VaultAuditRow::binding(
                identity.sub.clone(),
                VaultAction::ValueRefused,
                &id,
                &BindingAuditState {
                    caller,
                    tenant_id: binding
                        .map(|b| b.tenant_id.as_str().to_string())
                        .or(tenant_id),
                    provider: binding.map(|b| b.provider.to_string()),
                    binding_type: binding.map(|b| credential_type_name(&b.credential_type)),
                    purpose,
                    outcome: outcome.to_string(),
                    execution_id: None,
                },
            )
        };

    // Only a person's own session: never an operator, a service account or
    // any other identity. It acts in the request's workspace, as the
    // tenant middleware resolved it after its membership check: the team's
    // tenant for `X-Tenant-Id` of a team the person is an active member
    // of, else their own; a key is read in the workspace it was stored in.
    let effective = request.extensions().get::<TenantId>().cloned();
    let tenant_id = match &identity.identity_kind {
        IdentityKind::ConsumerUser { tenant_id, .. } => {
            effective.unwrap_or_else(|| tenant_id.clone())
        }
        IdentityKind::TenantUser { .. } if effective.is_some() => effective.expect("checked above"),
        IdentityKind::TenantUser { tenant_slug } => match TenantId::from_realm_slug(tenant_slug) {
            Ok(t) => t,
            Err(_) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": "Invalid tenant slug in identity"})),
                )
                    .into_response();
            }
        },
        kind => {
            let caller = if matches!(kind, IdentityKind::Operator { .. }) {
                VaultCaller::Operator
            } else {
                VaultCaller::Other
            };
            append_after_act(
                audit.as_ref(),
                refuse(caller, None, None, None, VAULT_VALUE_OWNER_ONLY),
            )
            .await;
            return vault_refusal(StatusCode::FORBIDDEN, VAULT_VALUE_OWNER_ONLY);
        }
    };
    let tenant = Some(tenant_id.as_str().to_string());

    let scoped = require_scope(request.extensions(), ApiScope::CredentialRead);
    if let Err(refusal) = scoped {
        append_after_act(
            audit.as_ref(),
            refuse(
                VaultCaller::Session,
                tenant,
                None,
                None,
                VAULT_INSUFFICIENT_SCOPE,
            ),
        )
        .await;
        return refusal;
    }

    let body = axum::body::to_bytes(request.into_body(), 1024 * 64)
        .await
        .unwrap_or_default();
    let Some(purpose) = read_purpose(&body) else {
        append_after_act(
            audit.as_ref(),
            refuse(
                VaultCaller::Session,
                tenant,
                None,
                None,
                VAULT_PURPOSE_REQUIRED,
            ),
        )
        .await;
        return vault_refusal(StatusCode::BAD_REQUEST, VAULT_PURPOSE_REQUIRED);
    };

    let binding_id = match parse_binding_id(&id) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let unavailable =
        |binding: Option<&aegis_orchestrator_core::domain::credential::UserCredentialBinding>| {
            refuse(
                VaultCaller::Session,
                tenant.clone(),
                binding,
                Some(purpose.clone()),
                VAULT_UNAVAILABLE,
            )
        };
    let Some(svc) = state.credential_service.clone() else {
        append_after_act(audit.as_ref(), unavailable(None)).await;
        return vault_refusal(StatusCode::SERVICE_UNAVAILABLE, VAULT_UNAVAILABLE);
    };

    match svc
        .owner_key_value(&identity.sub, &tenant_id, &binding_id)
        .await
    {
        Ok(OwnerKeyValue::Value { binding, value }) => {
            let row = VaultAuditRow::binding(
                identity.sub.clone(),
                VaultAction::ValueRead,
                &id,
                &BindingAuditState {
                    caller: VaultCaller::Session,
                    tenant_id: Some(binding.tenant_id.as_str().to_string()),
                    provider: Some(binding.provider.to_string()),
                    binding_type: Some(credential_type_name(&binding.credential_type)),
                    purpose: Some(purpose.clone()),
                    outcome: OUTCOME_ANSWERED.to_string(),
                    execution_id: None,
                },
            );
            // A value is never answered without its row.
            if audit.append(&row).await.is_err() {
                drop(value);
                tracing::error!(
                    action = %VaultAction::ValueRead,
                    target = %row.target_resource,
                    "the vault audit row was not written; the value read is refused"
                );
                return vault_refusal(StatusCode::SERVICE_UNAVAILABLE, VAULT_UNAVAILABLE);
            }
            (
                StatusCode::OK,
                [(axum::http::header::CACHE_CONTROL, "no-store")],
                Json(json!({
                    "id": binding.id.to_string(),
                    "provider": binding.provider.to_string(),
                    "value": value.expose(),
                })),
            )
                .into_response()
        }
        Ok(OwnerKeyValue::NotReadable(binding)) => {
            append_after_act(
                audit.as_ref(),
                refuse(
                    VaultCaller::Session,
                    tenant,
                    Some(&binding),
                    Some(purpose.clone()),
                    VAULT_VALUE_NOT_READABLE,
                ),
            )
            .await;
            vault_refusal(StatusCode::UNPROCESSABLE_ENTITY, VAULT_VALUE_NOT_READABLE)
        }
        Ok(OwnerKeyValue::NotFound) => {
            append_after_act(
                audit.as_ref(),
                refuse(
                    VaultCaller::Session,
                    tenant,
                    None,
                    Some(purpose.clone()),
                    OUTCOME_NOT_FOUND,
                ),
            )
            .await;
            (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "Credential binding not found"})),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!(
                target_binding = %binding_id,
                error = %e,
                "a key binding's value could not be read from the vault"
            );
            append_after_act(audit.as_ref(), unavailable(None)).await;
            vault_refusal(StatusCode::SERVICE_UNAVAILABLE, VAULT_UNAVAILABLE)
        }
    }
}

/// The body of `POST /v1/credentials/{id}/move-to-own`: the ids of what the
/// person was told names the connection.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveToOwnRequest {
    named_by: Vec<uuid::Uuid>,
}

/// The answer of a refused or failed move, or look at what names a binding.
fn move_refusal(e: &anyhow::Error) -> Response {
    if let Some(answer) = reach_refusal(e) {
        return answer;
    }
    if e.to_string().starts_with("Credential binding not found") {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Credential binding not found"})),
        )
            .into_response();
    }
    tracing::warn!(error = %e, "a connection could not be moved to its person's own workspace");
    own_mcp_refusal_answer(&aegis_orchestrator_core::domain::own_mcp::OwnMcpRefusal::Unavailable)
}

/// `GET /v1/credentials/{id}/named-by` — what names a connection that the
/// caller keeps for themselves in a team's workspace, and stops working when
/// they move it: 200 with `named_by`, its `profiles`, `repositories` and
/// `schedules` each `{id, name}`.
pub(crate) async fn named_by_handler(
    State(state): State<CredentialsByIdState>,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let (actor, _sub) = match credential_actor(request.extensions(), ApiScope::CredentialRead) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let binding_id = match parse_binding_id(&id) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let Some(svc) = state.credential_service.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "Credential service not configured"})),
        )
            .into_response();
    };
    match svc.named_by(&actor, &binding_id).await {
        Ok(named) => (StatusCode::OK, Json(json!({"named_by": named}))).into_response(),
        Err(e) => move_refusal(&e),
    }
}

/// `POST /v1/credentials/{id}/move-to-own` — move a connection that the
/// caller keeps for themselves in a team's workspace to their own (Zaru
/// ADR-0085 S9): 200 with the binding as it is stored now. A refusal changes
/// nothing; 409 `named_by_more` when the body leaves out something that names
/// it.
pub(crate) async fn move_to_own_handler(
    State(state): State<CredentialsByIdState>,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let (actor, sub) = match credential_actor(request.extensions(), ApiScope::CredentialRotate) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let binding_id = match parse_binding_id(&id) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let body = match axum::body::to_bytes(request.into_body(), 1024 * 64).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "Invalid request body"})),
            )
                .into_response();
        }
    };
    let payload: MoveToOwnRequest = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => return body_refused(&e, "the field named_by, a list of ids"),
    };
    let Some(svc) = state.credential_service.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "Credential service not configured"})),
        )
            .into_response();
    };
    // Carried through when the caller hangs up, so that no move stands
    // without its audit row.
    let audit = state.audit.clone();
    let moving = async move {
        let moved = svc
            .move_to_own_workspace(&actor, &binding_id, &payload.named_by)
            .await?;
        let row = VaultAuditRow::binding(
            sub,
            VaultAction::BindingStored,
            moved.binding.id,
            &lifecycle_state(actor_caller(&actor), Some(&moved.binding)),
        )
        .moved_from(moved.moved_from.as_str());
        append_after_act(audit.as_ref(), row).await;
        anyhow::Ok(moved.binding)
    };
    match to_its_end(moving).await {
        Ok(binding) => (StatusCode::OK, Json(json!({"credential": binding}))).into_response(),
        Err(e) => move_refusal(&e),
    }
}

/// `POST /v1/credentials/{id}/introspect` — ground the binding's token at
/// the remote server its provider names again and rewrite its `reach`
/// (AEGIS ADR-132 (7a) S2, "and on demand"): 200 with the binding; 422 or
/// 502 `binding_reach_unknown` when the grounding gives no reach, the
/// stored reach unchanged; 422 `not_a_remote_server_binding` for a binding
/// that is not to a remote server; 404 for a binding the caller may not
/// manage, as for one that does not exist.
pub(crate) async fn introspect_credential_handler(
    State(state): State<CredentialsByIdState>,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let (actor, _sub) = match credential_actor(request.extensions(), ApiScope::CredentialRead) {
        Ok(v) => v,
        Err(r) => return r,
    };

    let binding_id = match parse_binding_id(&id) {
        Ok(b) => b,
        Err(r) => return r,
    };

    let svc = match &state.credential_service {
        Some(s) => s.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "Credential service not configured"})),
            )
                .into_response();
        }
    };

    match svc.introspect_binding(&actor, &binding_id).await {
        Ok(binding) => (StatusCode::OK, Json(json!({"credential": binding}))).into_response(),
        Err(e) => {
            if let Some(answer) = reach_refusal(&e) {
                return answer;
            }
            if e.to_string().starts_with("Credential binding not found") {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"error": "Credential binding not found"})),
                )
                    .into_response();
            }
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": e.to_string()})),
            )
                .into_response()
        }
    }
}

/// `GET /v1/credentials/{id}/grants` — list grants for a binding.
pub(crate) async fn list_grants_handler(
    State(state): State<CredentialsByIdState>,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let (actor, _sub) = match credential_actor(request.extensions(), ApiScope::CredentialRead) {
        Ok(v) => v,
        Err(r) => return r,
    };

    let binding_id = match parse_binding_id(&id) {
        Ok(b) => b,
        Err(r) => return r,
    };

    let svc = match &state.credential_service {
        Some(s) => s.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "Credential service not configured"})),
            )
                .into_response();
        }
    };

    match svc.get_binding(&actor, &binding_id).await {
        Ok(Some(binding)) => {
            let count = binding.grants.len();
            (
                StatusCode::OK,
                Json(json!({
                    "grants": binding.grants,
                    "count": count,
                })),
            )
                .into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Credential binding not found"})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

/// `POST /v1/credentials/{id}/grants` — add a grant to a binding.
pub(crate) async fn add_grant_handler(
    State(state): State<CredentialsByIdState>,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let (actor, user_id) = match credential_actor(request.extensions(), ApiScope::CredentialGrant) {
        Ok(v) => v,
        Err(r) => return r,
    };

    let binding_id = match parse_binding_id(&id) {
        Ok(b) => b,
        Err(r) => return r,
    };

    let body = match axum::body::to_bytes(request.into_body(), 1024 * 64).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "Invalid request body"})),
            )
                .into_response();
        }
    };

    let payload: AddGrantRequest = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("Invalid JSON: {e}")})),
            )
                .into_response();
        }
    };

    let target = match parse_grant_target(&payload) {
        Ok(t) => t,
        Err(r) => return r,
    };

    let svc = match &state.credential_service {
        Some(s) => s.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "Credential service not configured"})),
            )
                .into_response();
        }
    };

    let before = binding_for_audit(&svc, &actor, &binding_id).await;
    let actor_id = user_id.clone();
    match svc.add_grant(&actor, &binding_id, target, user_id).await {
        Ok(grant_id) => {
            append_after_act(
                state.audit.as_ref(),
                VaultAuditRow::binding(
                    actor_id,
                    VaultAction::GrantAdded,
                    binding_id,
                    &lifecycle_state(actor_caller(&actor), before.as_ref()),
                ),
            )
            .await;
            (
                StatusCode::CREATED,
                Json(json!({"grant_id": grant_id.to_string()})),
            )
                .into_response()
        }
        Err(e) => reach_refusal(&e).unwrap_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": e.to_string()})),
            )
                .into_response()
        }),
    }
}

/// `DELETE /v1/credentials/{id}/grants/{grant_id}` — revoke a single grant.
pub(crate) async fn revoke_grant_handler(
    State(state): State<CredentialsByIdState>,
    Path((id, grant_id_str)): Path<(String, String)>,
    request: axum::extract::Request,
) -> Response {
    let (actor, sub) = match credential_actor(request.extensions(), ApiScope::CredentialGrant) {
        Ok(v) => v,
        Err(r) => return r,
    };

    let binding_id = match parse_binding_id(&id) {
        Ok(b) => b,
        Err(r) => return r,
    };

    let grant_id = match parse_grant_id(&grant_id_str) {
        Ok(g) => g,
        Err(r) => return r,
    };

    let svc = match &state.credential_service {
        Some(s) => s.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "Credential service not configured"})),
            )
                .into_response();
        }
    };

    let before = binding_for_audit(&svc, &actor, &binding_id).await;
    match svc.revoke_grant(&actor, &binding_id, &grant_id).await {
        Ok(()) => {
            append_after_act(
                state.audit.as_ref(),
                VaultAuditRow::binding(
                    sub,
                    VaultAction::GrantRevoked,
                    binding_id,
                    &lifecycle_state(actor_caller(&actor), before.as_ref()),
                ),
            )
            .await;
            (
                StatusCode::OK,
                Json(json!({"status": "revoked", "grant_id": grant_id_str})),
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

/// `POST /v1/credentials/oauth/initiate` — begin an OAuth2 PKCE flow.
pub(crate) async fn oauth_initiate_handler(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
) -> Response {
    let (user_id, tenant_id) =
        match require_credential_scope(request.extensions(), ApiScope::CredentialCreate) {
            Ok(v) => v,
            Err(r) => return r,
        };

    let body = match axum::body::to_bytes(request.into_body(), 1024 * 64).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "Invalid request body"})),
            )
                .into_response();
        }
    };

    let payload: OAuthInitiateRequest = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("Invalid JSON: {e}")})),
            )
                .into_response();
        }
    };

    let provider = match parse_provider(&payload.provider) {
        Ok(p) => p,
        Err(r) => return r,
    };

    let svc = match &state.credential_service {
        Some(s) => s.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "Credential service not configured"})),
            )
                .into_response();
        }
    };

    match svc
        .initiate_oauth_connection(&user_id, &tenant_id, provider, payload.redirect_uri)
        .await
    {
        Ok(initiation) => (
            StatusCode::OK,
            Json(json!({
                "authorization_url": initiation.authorization_url,
                "state": initiation.state,
            })),
        )
            .into_response(),
        Err(e) => reach_refusal(&e).unwrap_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": e.to_string()})),
            )
                .into_response()
        }),
    }
}

/// `GET /v1/credentials/oauth/callback` — complete an OAuth2 PKCE flow.
///
/// The provider redirects here with `?state=...&code=...` query parameters.
/// The state token links this request back to the pending binding created
/// during `oauth/initiate`. The request carries the caller's identity (the
/// client's callback page forwards the person's session), and only the
/// person who started the flow, in the tenant they started it in, completes
/// it (ITEM-72).
pub(crate) async fn oauth_callback_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<OAuthCallbackQuery>,
    request: axum::extract::Request,
) -> Response {
    let extensions = request.into_parts().0.extensions;
    oauth_callback(state.credential_service.clone(), &extensions, &query).await
}

/// The callback over `credential_service` for the caller the authentication
/// layers attached to `extensions`: 401 without an identity, and
/// [`CredentialError::OAuthStateNotOwned`] (403) when the caller is not the
/// flow's owner in its tenant, with nothing stored (ITEM-72).
pub(crate) async fn oauth_callback(
    credential_service: Option<Arc<dyn CredentialManagementService>>,
    extensions: &axum::http::Extensions,
    query: &OAuthCallbackQuery,
) -> Response {
    let (user_id, tenant_id) =
        match require_credential_scope(extensions, ApiScope::CredentialCreate) {
            Ok(v) => v,
            Err(r) => return r,
        };
    let Some(svc) = credential_service else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "Credential service not configured"})),
        )
            .into_response();
    };

    oauth_callback_answer(
        svc.complete_oauth_connection(&user_id, &tenant_id, &query.state, &query.code)
            .await,
    )
}

/// The callback's answer for what `complete_oauth_connection` returned.
fn oauth_callback_answer(result: anyhow::Result<CredentialBindingId>) -> Response {
    // AEGIS ADR-132 (7a) S2: a remote server's token whose grounding gave
    // no reach stored nothing, answered as the credential routes answer it.
    if let Err(e) = &result {
        if let Some(answer) = reach_refusal(e) {
            return answer;
        }
    }
    match result {
        Ok(binding_id) => (
            StatusCode::OK,
            Json(json!({"id": binding_id.to_string(), "status": "active"})),
        )
            .into_response(),
        Err(e) => match e.downcast_ref::<CredentialError>() {
            // ITEM-72: the caller did not start this flow; nothing stored.
            Some(CredentialError::OAuthStateNotOwned) => (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": "oauth_state_not_owned",
                    "message": e.to_string(),
                })),
            )
                .into_response(),
            // AEGIS ADR-125's Update of 2026-10-07 clause 10, 8a: a connect
            // granted Google's mail scope whose IMAP or SMTP check refused
            // its token stored nothing, answered as the mailbox route
            // answers.
            Some(CredentialError::MailboxUnreachable { protocol, reply }) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "error": "mailbox_unreachable",
                    "protocol": protocol,
                    "reply": reply,
                })),
            )
                .into_response(),
            Some(CredentialError::MailboxHostNotAllowed { field, reason }) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "error": "mailbox_host_not_allowed",
                    "field": field,
                    "message": reason,
                })),
            )
                .into_response(),
            // AEGIS ADR-138 K5: a connect granted the calendar scope whose
            // principal refused the PROPFIND, or named no calendar home set,
            // stored nothing.
            Some(CredentialError::CalendarUnreachable { status, reply }) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "error": "calendar_unreachable",
                    "status": status,
                    "reply": reply,
                })),
            )
                .into_response(),
            _ => {
                let msg = e.to_string();
                if msg.contains("invalid or expired") || msg.contains("not found") {
                    (StatusCode::BAD_REQUEST, Json(json!({"error": msg}))).into_response()
                } else {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"error": msg})),
                    )
                        .into_response()
                }
            }
        },
    }
}

// ============================================================================
// Secrets Handlers
// ============================================================================

/// The engine the platform's secret paths live in (AEGIS ADR-150 V1, V13):
/// the system mount, which the deployed secret-store policy admits for read,
/// write, delete and list.
const PLATFORM_SECRETS_ENGINE: &str = "aegis-system/kv";

/// `GET /v1/secrets?prefix=<prefix>`'s query: the folder to list, the
/// engine's root when absent.
#[derive(Debug, Deserialize)]
pub(crate) struct ListSecretsQuery {
    #[serde(default)]
    prefix: String,
}

/// Whether `prefix` names a folder of the engine: the root (empty), or names
/// ([`is_path_segment`]) separated by `/`, with at most one trailing `/`.
///
/// The store's own rule (`check_store_path`) is wider: it also takes `:`,
/// `@`, `+`, `=`, `,` and `~`. A path with one of these is read, written and
/// deleted at `/v1/secrets/{path}`, but a folder with one is not listed by
/// its own prefix.
fn is_secret_prefix(prefix: &str) -> bool {
    prefix.is_empty()
        || prefix
            .strip_suffix('/')
            .unwrap_or(prefix)
            .split('/')
            .all(is_path_segment)
}

/// The answer to a `/v1/secrets` call the secret store did not carry out: 400
/// for a path it does not take, else 500.
fn secret_failure_answer(error: SecretsError) -> Response {
    let status = match &error {
        SecretsError::InvalidPath(_) => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, Json(json!({"error": error.to_string()}))).into_response()
}

/// `GET /v1/secrets?prefix=<prefix>` — the platform's secret paths directly
/// under `prefix` (AEGIS ADR-150 V8), in the engine the secret-path routes
/// read and write: `{"paths": [...], "count": n}`, a path ending in `/`
/// being a folder. Paths only: never a value or a field name. Answered to an
/// `aegis:admin` or `aegis:operator` session; any other identity is refused.
pub(crate) async fn list_secrets_handler(
    State(state): State<SecretsListState>,
    Query(query): Query<ListSecretsQuery>,
    request: axum::extract::Request,
) -> Response {
    let identity = match require_operator_or_admin(request.extensions()) {
        Ok(id) => id,
        Err(r) => return r,
    };
    if !is_secret_prefix(&query.prefix) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "The prefix is not a secret path."})),
        )
            .into_response();
    }

    let ctx = AccessContext::system(&identity.sub);
    match state
        .secrets_manager
        .list_secrets(PLATFORM_SECRETS_ENGINE, &query.prefix, &ctx)
        .await
    {
        Ok(paths) => {
            let count = paths.len();
            (
                StatusCode::OK,
                Json(json!({"paths": paths, "count": count})),
            )
                .into_response()
        }
        Err(e) => secret_failure_answer(e),
    }
}

/// `GET /v1/secrets/{path}` — read a secret's field names by path.
///
/// Returns the field keys present in the secret; raw values are never surfaced
/// through this endpoint to avoid leaking sensitive material over the API.
pub(crate) async fn get_secret_handler(
    State(state): State<Arc<AppState>>,
    Path(path): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let identity = match require_operator_or_admin(request.extensions()) {
        Ok(id) => id,
        Err(r) => return r,
    };

    let ctx = AccessContext::system(&identity.sub);
    secret_fields_answer(&state.secrets_manager, &path, &ctx).await
}

/// What `GET /v1/secrets/{path}` answers an operator: the field names at
/// `path`.
async fn secret_fields_answer(sm: &SecretsManager, path: &str, ctx: &AccessContext) -> Response {
    match sm.read_secret(PLATFORM_SECRETS_ENGINE, path, ctx).await {
        Ok(data) => {
            // Return field keys only — never expose raw secret values over REST.
            let fields: Vec<&String> = data.keys().collect();
            (
                StatusCode::OK,
                Json(json!({
                    "path": path,
                    "fields": fields,
                })),
            )
                .into_response()
        }
        Err(SecretsError::SecretNotFound { .. }) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Secret not found", "path": path})),
        )
            .into_response(),
        Err(e) => secret_failure_answer(e),
    }
}

/// `PUT /v1/secrets/{path}` — write (create or update) a secret.
pub(crate) async fn write_secret_handler(
    State(state): State<SecretsByPathState>,
    Path(path): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let identity = match require_operator_or_admin(request.extensions()) {
        Ok(id) => id,
        Err(r) => return r,
    };

    let body = match axum::body::to_bytes(request.into_body(), 1024 * 256).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "Invalid request body"})),
            )
                .into_response();
        }
    };

    let payload: WriteSecretRequest = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => return body_refused(&e, "the field data"),
    };

    let data_obj = match payload.data.as_object() {
        Some(m) => m,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "'data' must be a JSON object"})),
            )
                .into_response();
        }
    };

    let secret_data: HashMap<String, SensitiveString> = data_obj
        .iter()
        .map(|(k, v)| {
            let s = match v {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            (k.clone(), SensitiveString::new(&s))
        })
        .collect();

    let sm = &state.secrets_manager;
    let ctx = AccessContext::system(&identity.sub);

    match sm
        .write_secret(PLATFORM_SECRETS_ENGINE, &path, secret_data, &ctx)
        .await
    {
        Ok(()) => {
            append_after_act(
                state.audit.as_ref(),
                VaultAuditRow::secret_path(
                    identity.sub.clone(),
                    VaultAction::SecretWritten,
                    PLATFORM_SECRETS_ENGINE,
                    &path,
                    &lifecycle_state(VaultCaller::Operator, None),
                ),
            )
            .await;
            (
                StatusCode::OK,
                Json(json!({"status": "written", "path": path})),
            )
                .into_response()
        }
        Err(e) => secret_failure_answer(e),
    }
}

/// `DELETE /v1/secrets/{path}` — delete a secret by path.
pub(crate) async fn delete_secret_handler(
    State(state): State<SecretsByPathState>,
    Path(path): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let identity = match require_operator_or_admin(request.extensions()) {
        Ok(id) => id,
        Err(r) => return r,
    };

    let sm = &state.secrets_manager;
    let ctx = AccessContext::system(&identity.sub);

    match sm.delete_secret(PLATFORM_SECRETS_ENGINE, &path, &ctx).await {
        Ok(()) => {
            append_after_act(
                state.audit.as_ref(),
                VaultAuditRow::secret_path(
                    identity.sub.clone(),
                    VaultAction::SecretDeleted,
                    PLATFORM_SECRETS_ENGINE,
                    &path,
                    &lifecycle_state(VaultCaller::Operator, None),
                ),
            )
            .await;
            (
                StatusCode::OK,
                Json(json!({"status": "deleted", "path": path})),
            )
                .into_response()
        }
        Err(e) => secret_failure_answer(e),
    }
}

#[cfg(test)]
#[path = "binding_labels_tests.rs"]
mod binding_labels_tests;

#[cfg(test)]
#[path = "credential_scope_tests.rs"]
mod credential_scope_tests;

#[cfg(test)]
#[path = "credential_values_tests.rs"]
mod credential_values_tests;

#[cfg(test)]
mod tests {
    //! Who may reach a credential binding by id (ADR-078; security audit
    //! 003 F-1): its owner; for a `team:<uuid>` binding, an active member of
    //! that team to read and an active owner or admin of it to manage; an
    //! operator, reading at every role and writing only as `aegis:admin` or
    //! `aegis:operator`. Everyone else is answered exactly as for a binding
    //! that does not exist. Driven through the daemon's real authentication
    //! stack against the real `StandardCredentialManagementService`, with
    //! in-memory binding and membership stores.

    use super::{credentials_by_id_router, CredentialsByIdState};
    use crate::daemon::handlers::test_support::{
        consumer, identity_provider, operator, send, serve, tenant_user,
    };
    use aegis_orchestrator_core::application::credential_service::{
        CredentialActor, CredentialManagementService, OAuthProviderRegistry,
        StandardCredentialManagementService, StoreApiKeyCommand,
    };
    use aegis_orchestrator_core::domain::credential::{
        CredentialBindingId, CredentialBindingRepository, CredentialGrant, CredentialProvider,
        CredentialScope, CredentialType, GrantTarget, OAuthPendingState, UserCredentialBinding,
    };
    use aegis_orchestrator_core::domain::iam::{AegisRole, UserIdentity};
    use aegis_orchestrator_core::domain::repository::RepositoryError;
    use aegis_orchestrator_core::domain::secrets::SensitiveString;
    use aegis_orchestrator_core::domain::team::{
        Membership, MembershipRepository, MembershipRole, MembershipStatus, TeamId,
    };
    use aegis_orchestrator_core::domain::tenant::TenantId;
    use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
    use aegis_orchestrator_core::infrastructure::secrets_manager::{
        SecretsManager, TestSecretStore,
    };
    use chrono::{DateTime, Utc};
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::sync::RwLock;

    #[derive(Default)]
    pub(super) struct InMemoryBindings {
        /// The next read by id fails.
        pub(super) unreadable: std::sync::atomic::AtomicBool,
        /// The paths in the vault whose delete is owed.
        pub(super) owed: RwLock<Vec<String>>,
        /// What names any binding.
        pub(super) named: RwLock<aegis_orchestrator_core::domain::credential::NamedBy>,
        rows: RwLock<HashMap<CredentialBindingId, UserCredentialBinding>>,
    }

    #[async_trait::async_trait]
    impl CredentialBindingRepository for InMemoryBindings {
        async fn named_by(
            &self,
            _: &UserCredentialBinding,
        ) -> anyhow::Result<aegis_orchestrator_core::domain::credential::NamedBy> {
            Ok(self.named.read().await.clone())
        }
        async fn prepare_secret(
            &self,
            at: &aegis_orchestrator_core::domain::secrets::SecretPath,
            _due: DateTime<Utc>,
        ) -> anyhow::Result<bool> {
            self.owed.write().await.push(at.path().to_string());
            Ok(true)
        }
        async fn add(&self, binding: &UserCredentialBinding) -> anyhow::Result<()> {
            self.save(binding).await?;
            let mut owed = self.owed.write().await;
            owed.retain(|path| path != binding.secret_path.path());
            Ok(())
        }
        async fn owe_unnamed(
            &self,
            id: &CredentialBindingId,
            at: &aegis_orchestrator_core::domain::secrets::SecretPath,
        ) -> anyhow::Result<bool> {
            let rows = self.rows.read().await;
            let named = rows
                .get(id)
                .is_some_and(|row| row.secret_path.path() == at.path());
            if !named {
                self.owed.write().await.push(at.path().to_string());
            }
            Ok(!named)
        }
        async fn prepare_move(
            &self,
            _from: &UserCredentialBinding,
            _to: &aegis_orchestrator_core::domain::secrets::SecretPath,
            _due: DateTime<Utc>,
        ) -> anyhow::Result<bool> {
            Ok(true)
        }
        async fn move_binding(
            &self,
            _from: &UserCredentialBinding,
            moved: &UserCredentialBinding,
            _right: &aegis_orchestrator_core::domain::credential::MoveRight,
        ) -> anyhow::Result<aegis_orchestrator_core::domain::credential::MoveAnswer> {
            self.rows.write().await.insert(moved.id, moved.clone());
            Ok(aegis_orchestrator_core::domain::credential::MoveAnswer::Moved)
        }
        async fn save(&self, binding: &UserCredentialBinding) -> anyhow::Result<()> {
            self.rows.write().await.insert(binding.id, binding.clone());
            Ok(())
        }
        async fn find_by_id(
            &self,
            id: &CredentialBindingId,
        ) -> anyhow::Result<Option<UserCredentialBinding>> {
            let unreadable = self
                .unreadable
                .swap(false, std::sync::atomic::Ordering::SeqCst);
            anyhow::ensure!(!unreadable, "no database");
            Ok(self.rows.read().await.get(id).cloned())
        }
        async fn find_by_owner(
            &self,
            tenant_id: &TenantId,
            owner_user_id: &str,
        ) -> anyhow::Result<Vec<UserCredentialBinding>> {
            Ok(self
                .rows
                .read()
                .await
                .values()
                .filter(|b| &b.tenant_id == tenant_id && b.owner_user_id == owner_user_id)
                .cloned()
                .collect())
        }
        async fn find_active_grants_for_target(
            &self,
            _tenant_id: &TenantId,
            _owner_user_id: &str,
            _provider: &CredentialProvider,
            _target: &GrantTarget,
        ) -> anyhow::Result<Vec<CredentialGrant>> {
            Ok(Vec::new())
        }
        async fn delete(&self, id: &CredentialBindingId) -> anyhow::Result<()> {
            self.rows.write().await.remove(id);
            Ok(())
        }
        async fn save_oauth_state(
            &self,
            _state: &str,
            _binding_id: &CredentialBindingId,
            _pkce_verifier: &str,
            _redirect_uri: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn find_oauth_state(
            &self,
            _state: &str,
        ) -> anyhow::Result<Option<OAuthPendingState>> {
            Ok(None)
        }
        async fn delete_oauth_state(&self, _state: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn delete_expired_oauth_states(
            &self,
            _older_than: DateTime<Utc>,
        ) -> anyhow::Result<u64> {
            Ok(0)
        }
    }

    #[derive(Default)]
    pub(super) struct InMemoryMemberships {
        rows: RwLock<Vec<Membership>>,
    }

    #[async_trait::async_trait]
    impl MembershipRepository for InMemoryMemberships {
        async fn save(&self, membership: &Membership) -> Result<(), RepositoryError> {
            self.rows.write().await.push(membership.clone());
            Ok(())
        }
        async fn find_by_team(&self, team_id: &TeamId) -> Result<Vec<Membership>, RepositoryError> {
            Ok(self
                .rows
                .read()
                .await
                .iter()
                .filter(|m| &m.team_id == team_id)
                .cloned()
                .collect())
        }
        async fn find_by_user(&self, user_id: &str) -> Result<Vec<Membership>, RepositoryError> {
            Ok(self
                .rows
                .read()
                .await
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
                .find_by_user(user_id)
                .await?
                .into_iter()
                .filter(|m| m.status == MembershipStatus::Active)
                .collect())
        }
        async fn find_active_team_tenants_for_user(
            &self,
            _user_id: &str,
        ) -> Result<Vec<String>, RepositoryError> {
            Ok(Vec::new())
        }
        async fn is_active_member(
            &self,
            user_id: &str,
            team_id: &TeamId,
        ) -> Result<bool, RepositoryError> {
            Ok(self
                .find_by_team(team_id)
                .await?
                .iter()
                .any(|m| m.user_id == user_id && m.status == MembershipStatus::Active))
        }
        async fn count_active(&self, team_id: &TeamId) -> Result<u32, RepositoryError> {
            Ok(self
                .find_by_team(team_id)
                .await?
                .iter()
                .filter(|m| m.status == MembershipStatus::Active)
                .count() as u32)
        }
        async fn revoke(&self, _team_id: &TeamId, _user_id: &str) -> Result<(), RepositoryError> {
            Ok(())
        }
    }

    const OWNER: &str = "binding-owner-sub";
    const SCOPES: &str = "credential:read credential:delete credential:rotate credential:grant";

    struct Fixture {
        base: String,
        bindings: Arc<InMemoryBindings>,
        binding_id: CredentialBindingId,
        grant_id: String,
    }

    /// One binding owned by `OWNER`, scoped as `scope`, carrying one grant;
    /// the team (when there is one) has an active member and an active admin.
    async fn fixture(scope: CredentialScope, callers: &[(&str, UserIdentity)]) -> Fixture {
        let bindings = Arc::new(InMemoryBindings::default());
        let memberships = Arc::new(InMemoryMemberships::default());
        if let CredentialScope::Team { team_id } = scope {
            for (user, role) in [
                (OWNER, MembershipRole::Owner),
                ("team-member-sub", MembershipRole::Member),
                ("team-admin-sub", MembershipRole::Admin),
            ] {
                memberships
                    .save(&Membership::new_active(TeamId(team_id), user.into(), role))
                    .await
                    .expect("seed membership");
            }
        }
        let event_bus = Arc::new(EventBus::new(16));
        let service = Arc::new(
            StandardCredentialManagementService::new(
                bindings.clone(),
                Arc::new(SecretsManager::from_store(
                    Arc::new(TestSecretStore::new()),
                    event_bus.clone(),
                )),
                event_bus,
                Arc::new(OAuthProviderRegistry::new()),
            )
            .with_membership_repo(memberships),
        );
        let owner_tenant = TenantId::for_consumer_user(OWNER).expect("owner tenant");
        let binding_id = service
            .store_api_key(StoreApiKeyCommand {
                owner_user_id: OWNER.into(),
                tenant_id: owner_tenant.clone(),
                provider: CredentialProvider::new("openai"),
                label: "owner's key".into(),
                scope,
                api_key_value: SensitiveString::new("sk-original"),
                credential_type: CredentialType::Secret,
            })
            .await
            .expect("seed binding");
        let grant_id = service
            .add_grant(
                &CredentialActor::User {
                    user_id: OWNER.into(),
                    tenant_id: owner_tenant,
                },
                &binding_id,
                GrantTarget::AllAgents,
                OWNER.into(),
            )
            .await
            .expect("seed grant")
            .to_string();
        let rows: Vec<(&str, UserIdentity, &str)> = callers
            .iter()
            .map(|(token, id)| (*token, id.clone(), SCOPES))
            .collect();
        let base = serve(
            credentials_by_id_router(CredentialsByIdState {
                credential_service: Some(service as Arc<dyn CredentialManagementService>),
                audit: std::sync::Arc::new(aegis_orchestrator_core::infrastructure::repositories::postgres_vault_audit::InMemoryVaultAuditSink::new()),
            }),
            Some(identity_provider(&rows)),
            None,
        )
        .await;
        Fixture {
            base,
            bindings,
            binding_id,
            grant_id,
        }
    }

    /// The six by-id operations: (label, manages?, method, path suffix, body).
    fn operations() -> Vec<(
        &'static str,
        bool,
        reqwest::Method,
        String,
        Option<serde_json::Value>,
    )> {
        vec![
            (
                "read binding",
                false,
                reqwest::Method::GET,
                String::new(),
                None,
            ),
            (
                "list grants",
                false,
                reqwest::Method::GET,
                "/grants".into(),
                None,
            ),
            (
                "rotate",
                true,
                reqwest::Method::POST,
                "/rotate".into(),
                Some(serde_json::json!({ "value": "sk-attacker" })),
            ),
            (
                "add grant",
                true,
                reqwest::Method::POST,
                "/grants".into(),
                Some(serde_json::json!({ "target_type": "all_agents" })),
            ),
            (
                "revoke grant",
                true,
                reqwest::Method::DELETE,
                "/grants/{grant}".to_string(),
                None,
            ),
            (
                "revoke binding",
                true,
                reqwest::Method::DELETE,
                String::new(),
                None,
            ),
        ]
    }

    /// Run every operation as every caller on a fresh fixture and compare
    /// the answer with `expect(caller, manages)`: `true` means served,
    /// `false` means answered as for a binding that does not exist.
    async fn check(
        scope: CredentialScope,
        callers: &[(&str, UserIdentity, bool, bool)],
    ) -> Vec<String> {
        let mut failures = Vec::new();
        let tokens: Vec<(&str, UserIdentity)> = callers
            .iter()
            .map(|(t, id, _, _)| (*t, id.clone()))
            .collect();
        for (token, _, may_read, may_manage) in callers {
            for (label, manages, method, suffix, body) in operations() {
                let fx = fixture(scope.clone(), &tokens).await;
                let suffix = suffix.replace("{grant}", &fx.grant_id);
                let (status, answer) = send(
                    &fx.base,
                    &method,
                    &format!("/v1/credentials/{}{suffix}", fx.binding_id.0),
                    &body,
                    Some(token),
                )
                .await;
                let allowed = if manages { *may_manage } else { *may_read };
                let after = fx
                    .bindings
                    .find_by_id(&fx.binding_id)
                    .await
                    .expect("read store");
                if allowed {
                    if !(200..300).contains(&status) {
                        failures.push(format!(
                            "{label} by {token} answered {status} {answer}; expected success"
                        ));
                    }
                    continue;
                }
                // Refused: the same answer as for an id that was never issued,
                // and the binding untouched.
                let missing = uuid::Uuid::new_v4();
                let (m_status, m_answer) = send(
                    &fx.base,
                    &method,
                    &format!("/v1/credentials/{missing}{}", suffix),
                    &body,
                    Some(token),
                )
                .await;
                let normalise = |v: &serde_json::Value, id: &str| v.to_string().replace(id, "<id>");
                if status != m_status
                    || normalise(&answer, &fx.binding_id.0.to_string())
                        != normalise(&m_answer, &missing.to_string())
                {
                    failures.push(format!(
                        "{label} by {token} answered {status} {answer}, but a missing binding answers {m_status} {m_answer}"
                    ));
                }
                match after {
                    Some(b) if b.grants.len() == 1 => {}
                    other => failures.push(format!(
                        "{label} by {token} changed the binding: now {:?}",
                        other.map(|b| b.grants.len())
                    )),
                }
            }
        }
        failures
    }

    #[tokio::test]
    async fn credential_bindings_by_id_answer_outsiders_as_missing() {
        let personal = check(
            CredentialScope::Personal,
            &[
                ("another-consumer", consumer("other-sub"), false, false),
                (
                    "acme-tenant-user",
                    tenant_user("acme-sub", "acme"),
                    false,
                    false,
                ),
                (
                    "readonly-operator",
                    operator(AegisRole::Readonly),
                    true,
                    false,
                ),
            ],
        )
        .await;
        let team = check(
            CredentialScope::Team {
                team_id: uuid::Uuid::new_v4(),
            },
            // Each caller acts in their own workspace here, where a team's
            // binding is not reached by its id, by a member or an
            // administrator of the team either (Zaru ADR-0085 S5).
            &[
                ("non-member", consumer("outsider-sub"), false, false),
                ("team-member", consumer("team-member-sub"), false, false),
                ("team-admin", consumer("team-admin-sub"), false, false),
            ],
        )
        .await;
        let failures: Vec<String> = personal.into_iter().chain(team).collect();
        assert!(
            failures.is_empty(),
            "a caller reached a credential binding it does not own:\n{}",
            failures.join("\n")
        );
    }

    /// The team's binding lies in its owner's own workspace in this fixture,
    /// where its owner reaches it; the team's members reach a team's binding
    /// in the team's workspace (`own_mcp_route_tests`).
    #[tokio::test]
    async fn credential_bindings_by_id_serve_the_owner_and_writing_operators() {
        let personal = check(
            CredentialScope::Personal,
            &[
                ("owner", consumer(OWNER), true, true),
                ("admin-operator", operator(AegisRole::Admin), true, true),
                (
                    "operator-operator",
                    operator(AegisRole::Operator),
                    true,
                    true,
                ),
            ],
        )
        .await;
        let team = check(
            CredentialScope::Team {
                team_id: uuid::Uuid::new_v4(),
            },
            &[("owner", consumer(OWNER), true, true)],
        )
        .await;
        let failures: Vec<String> = personal.into_iter().chain(team).collect();
        assert!(
            failures.is_empty(),
            "a caller entitled to a credential binding was refused:\n{}",
            failures.join("\n")
        );
    }
}

/// The loopback IMAP and SMTP stand-ins shared with the core crate's tests.
#[cfg(test)]
#[path = "../../../../orchestrator/core/tests/support/mail_standins.rs"]
mod mail_standins;

/// The loopback CalDAV stand-in shared with the core crate's tests.
#[cfg(test)]
#[path = "../../../../orchestrator/core/tests/support/caldav_standins.rs"]
mod caldav_standins;

#[cfg(test)]
mod mailbox_route_tests {
    //! `POST /v1/credentials/mailboxes` (AEGIS ADR-125 D1), driven through
    //! the daemon's real authentication stack against the real
    //! `StandardCredentialManagementService`, whose mailbox check talks to
    //! the loopback IMAP and SMTP stand-ins. Every log line the request
    //! produces is captured and searched for the password.

    use super::mail_standins::{
        imap_standin, smtp_standin, smtp_submitted_a_message, PlainConnector, IMAP_REFUSAL,
        SMTP_REFUSAL,
    };
    use super::{credentials_mailboxes_router, CredentialsMailboxesState};
    use crate::daemon::handlers::test_support::{
        consumer, identity_provider, operator, send, serve,
    };
    use aegis_orchestrator_core::application::credential_service::{
        CredentialManagementService, OAuthProviderRegistry, StandardCredentialManagementService,
    };
    use aegis_orchestrator_core::domain::credential::{
        CredentialBindingId, CredentialBindingRepository, CredentialGrant, CredentialProvider,
        GrantTarget, OAuthPendingState, UserCredentialBinding,
    };
    use aegis_orchestrator_core::domain::iam::AegisRole;
    use aegis_orchestrator_core::domain::secrets::AccessContext;
    use aegis_orchestrator_core::domain::tenant::TenantId;
    use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
    use aegis_orchestrator_core::infrastructure::mail::SessionMailboxProbe;
    use aegis_orchestrator_core::infrastructure::secrets_manager::{
        SecretsManager, TestSecretStore,
    };
    use chrono::{DateTime, Utc};
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::sync::RwLock;

    const OWNER: &str = "mailbox-owner-sub";
    const PASSWORD: &str = "Mk7-route-mailbox-password";
    const SCOPES: &str = "credential:create credential:list";

    #[derive(Default)]
    struct Bindings {
        rows: RwLock<HashMap<CredentialBindingId, UserCredentialBinding>>,
    }

    #[async_trait::async_trait]
    impl CredentialBindingRepository for Bindings {
        async fn save(&self, binding: &UserCredentialBinding) -> anyhow::Result<()> {
            self.rows.write().await.insert(binding.id, binding.clone());
            Ok(())
        }
        async fn find_by_id(
            &self,
            id: &CredentialBindingId,
        ) -> anyhow::Result<Option<UserCredentialBinding>> {
            Ok(self.rows.read().await.get(id).cloned())
        }
        async fn find_by_owner(
            &self,
            _t: &TenantId,
            _o: &str,
        ) -> anyhow::Result<Vec<UserCredentialBinding>> {
            Ok(self.rows.read().await.values().cloned().collect())
        }
        async fn find_active_grants_for_target(
            &self,
            _t: &TenantId,
            _o: &str,
            _p: &CredentialProvider,
            _g: &GrantTarget,
        ) -> anyhow::Result<Vec<CredentialGrant>> {
            Ok(Vec::new())
        }
        async fn delete(&self, id: &CredentialBindingId) -> anyhow::Result<()> {
            self.rows.write().await.remove(id);
            Ok(())
        }
        async fn save_oauth_state(
            &self,
            _s: &str,
            _b: &CredentialBindingId,
            _v: &str,
            _r: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn find_oauth_state(&self, _s: &str) -> anyhow::Result<Option<OAuthPendingState>> {
            Ok(None)
        }
        async fn delete_oauth_state(&self, _s: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn delete_expired_oauth_states(&self, _o: DateTime<Utc>) -> anyhow::Result<u64> {
            Ok(0)
        }
    }

    struct Route {
        base: String,
        bindings: Arc<Bindings>,
        secrets: Arc<SecretsManager>,
    }

    async fn route() -> Route {
        let bindings = Arc::new(Bindings::default());
        let event_bus = Arc::new(EventBus::new(64));
        let secrets = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            event_bus.clone(),
        ));
        let service = StandardCredentialManagementService::new(
            bindings.clone(),
            secrets.clone(),
            event_bus,
            Arc::new(OAuthProviderRegistry::new()),
        )
        .with_mailbox_probe(Arc::new(SessionMailboxProbe::new(Arc::new(PlainConnector))));
        let base = serve(
            credentials_mailboxes_router(CredentialsMailboxesState {
                credential_service: Some(Arc::new(service) as Arc<dyn CredentialManagementService>),
                audit: std::sync::Arc::new(aegis_orchestrator_core::infrastructure::repositories::postgres_vault_audit::InMemoryVaultAuditSink::new()),
            }),
            Some(identity_provider(&[
                ("owner-token", consumer(OWNER), SCOPES),
                ("operator-token", operator(AegisRole::Admin), SCOPES),
            ])),
            None,
        )
        .await;
        Route {
            base,
            bindings,
            secrets,
        }
    }

    fn body(imap_port: u16, smtp_port: u16) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "address": "outreach@example.test",
            "display_name": "Outreach",
            "imap_host": "127.0.0.1",
            "imap_port": imap_port,
            "imap_security": "starttls",
            "smtp_host": "127.0.0.1",
            "smtp_port": smtp_port,
            "smtp_security": "tls",
            "username": "outreach@example.test",
            "password": PASSWORD,
        }))
    }

    #[tokio::test]
    async fn a_mailbox_both_standins_accept_is_created_201_and_its_password_is_nowhere_but_openbao()
    {
        let logs = crate::daemon::test_log_capture::capture();

        let imap = imap_standin("outreach@example.test", PASSWORD).await;
        let smtp = smtp_standin("outreach@example.test", PASSWORD).await;
        let r = route().await;
        let (status, answer) = send(
            &r.base,
            &reqwest::Method::POST,
            "/v1/credentials/mailboxes",
            &body(imap.port(), smtp.port()),
            Some("owner-token"),
        )
        .await;

        assert_eq!(status, 201, "{answer}");
        let credential = &answer["credential"];
        assert_eq!(credential["credential_type"], "mailbox");
        assert_eq!(credential["provider"], "imap");
        assert_eq!(credential["status"], "active");
        assert_eq!(credential["metadata"]["mailbox"]["imap_port"], imap.port());
        assert_eq!(credential["metadata"]["mailbox"]["smtp_security"], "tls");
        assert!(!answer.to_string().contains(PASSWORD), "{answer}");

        let id = answer["id"].as_str().expect("id").to_string();
        let rows = r.bindings.rows.read().await;
        let stored = rows
            .values()
            .find(|b| b.id.0.to_string() == id)
            .expect("binding saved");
        let secret = r
            .secrets
            .read_secret(
                &stored.secret_path.effective_mount(),
                stored.secret_path.path(),
                &AccessContext::system("test"),
            )
            .await
            .expect("secret written");
        assert_eq!(secret.get("password").map(|s| s.expose()), Some(PASSWORD));
        assert!(!smtp_submitted_a_message(&smtp.commands()));

        let captured = logs.text();
        assert!(
            captured.contains("outreach@example.test"),
            "the capture saw none of the request's log lines: {captured}"
        );
        assert!(
            !captured.contains(PASSWORD),
            "a log line carried the password: {captured}"
        );
    }

    #[tokio::test]
    async fn an_imap_refusal_answers_422_mailbox_unreachable_with_the_reply() {
        let imap = imap_standin("outreach@example.test", "another-password").await;
        let smtp = smtp_standin("outreach@example.test", PASSWORD).await;
        let r = route().await;
        let (status, answer) = send(
            &r.base,
            &reqwest::Method::POST,
            "/v1/credentials/mailboxes",
            &body(imap.port(), smtp.port()),
            Some("owner-token"),
        )
        .await;
        assert_eq!(status, 422, "{answer}");
        assert_eq!(answer["error"], "mailbox_unreachable");
        assert_eq!(answer["protocol"], "imap");
        assert!(
            answer["reply"]
                .as_str()
                .unwrap_or("")
                .contains(IMAP_REFUSAL),
            "{answer}"
        );
        assert!(!answer.to_string().contains(PASSWORD));
        assert!(r.bindings.rows.read().await.is_empty());
    }

    #[tokio::test]
    async fn an_smtp_refusal_answers_422_mailbox_unreachable_with_the_reply() {
        let imap = imap_standin("outreach@example.test", PASSWORD).await;
        let smtp = smtp_standin("outreach@example.test", "another-password").await;
        let r = route().await;
        let (status, answer) = send(
            &r.base,
            &reqwest::Method::POST,
            "/v1/credentials/mailboxes",
            &body(imap.port(), smtp.port()),
            Some("owner-token"),
        )
        .await;
        assert_eq!(status, 422, "{answer}");
        assert_eq!(answer["error"], "mailbox_unreachable");
        assert_eq!(answer["protocol"], "smtp");
        assert!(
            answer["reply"]
                .as_str()
                .unwrap_or("")
                .contains(SMTP_REFUSAL),
            "{answer}"
        );
        assert!(r.bindings.rows.read().await.is_empty());
    }

    #[tokio::test]
    async fn the_route_answers_as_the_api_keys_route_does_to_the_unauthenticated_and_operators() {
        let r = route().await;
        let b = body(1, 1);
        let (status, _) = send(
            &r.base,
            &reqwest::Method::POST,
            "/v1/credentials/mailboxes",
            &b,
            None,
        )
        .await;
        assert_eq!(status, 401);
        let (status, _) = send(
            &r.base,
            &reqwest::Method::POST,
            "/v1/credentials/mailboxes",
            &b,
            Some("operator-token"),
        )
        .await;
        assert_eq!(status, 403);
        assert!(r.bindings.rows.read().await.is_empty());
    }

    /// The route over the production mailbox check, as the daemon builds it.
    async fn production_route() -> Route {
        let bindings = Arc::new(Bindings::default());
        let event_bus = Arc::new(EventBus::new(64));
        let secrets = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            event_bus.clone(),
        ));
        let service = StandardCredentialManagementService::new(
            bindings.clone(),
            secrets.clone(),
            event_bus,
            Arc::new(OAuthProviderRegistry::new()),
        );
        let base = serve(
            credentials_mailboxes_router(CredentialsMailboxesState {
                credential_service: Some(Arc::new(service) as Arc<dyn CredentialManagementService>),
                audit: std::sync::Arc::new(aegis_orchestrator_core::infrastructure::repositories::postgres_vault_audit::InMemoryVaultAuditSink::new()),
            }),
            Some(identity_provider(&[(
                "owner-token",
                consumer(OWNER),
                SCOPES,
            )])),
            None,
        )
        .await;
        Route {
            base,
            bindings,
            secrets,
        }
    }

    #[tokio::test]
    async fn a_host_or_port_outside_the_rule_is_422_mailbox_host_not_allowed_and_opens_no_connection(
    ) {
        // Stand-ins on loopback: the production rule refuses both their
        // address and their port, so neither may see a connection.
        let imap = imap_standin("outreach@example.test", PASSWORD).await;
        let smtp = smtp_standin("outreach@example.test", PASSWORD).await;
        let r = production_route().await;
        let mut cases = Vec::new();
        let mut b = body(imap.port(), smtp.port()).unwrap();
        cases.push((b.clone(), "imap_port"));
        b["imap_port"] = serde_json::json!(993);
        cases.push((b.clone(), "imap_host"));
        b["imap_host"] = serde_json::json!("203.0.113.10");
        cases.push((b.clone(), "smtp_port"));
        b["smtp_port"] = serde_json::json!(465);
        cases.push((b.clone(), "smtp_host"));
        for (case, field) in cases {
            let (status, answer) = send(
                &r.base,
                &reqwest::Method::POST,
                "/v1/credentials/mailboxes",
                &Some(case),
                Some("owner-token"),
            )
            .await;
            assert_eq!(status, 422, "{field}: {answer}");
            assert_eq!(answer["error"], "mailbox_host_not_allowed", "{answer}");
            assert_eq!(answer["field"], field, "{answer}");
            let message = answer["message"].as_str().unwrap_or("");
            assert!(message.contains(field), "{message}");
            assert!(!answer.to_string().contains(PASSWORD));
        }
        assert_eq!(imap.connections(), 0, "the IMAP stand-in was reached");
        assert_eq!(smtp.connections(), 0, "the SMTP stand-in was reached");
        assert!(r.bindings.rows.read().await.is_empty());
    }

    #[tokio::test]
    async fn a_body_that_is_not_a_mailbox_is_400_and_does_not_echo_the_password() {
        let r = route().await;
        let mut b = body(1, 1).unwrap();
        b["imap_port"] = serde_json::json!(PASSWORD);
        let (status, answer) = send(
            &r.base,
            &reqwest::Method::POST,
            "/v1/credentials/mailboxes",
            &Some(b),
            Some("owner-token"),
        )
        .await;
        assert_eq!(status, 400, "{answer}");
        assert!(!answer.to_string().contains(PASSWORD), "{answer}");
    }
    mod calendars_route {
        //! `POST /v1/credentials/calendars` (AEGIS ADR-138 K10), driven
        //! through the daemon's real authentication stack against the real
        //! `StandardCredentialManagementService`, whose calendar check talks
        //! to the loopback CalDAV stand-in. Every log line the request
        //! produces, at every level, is captured and searched for the
        //! password.

        use super::super::caldav_standins::{CalDavStandIn, StandInCalendar, StandInConfig};
        use super::super::{credentials_calendars_router, CredentialsCalendarsState};
        use super::{consumer, identity_provider, send, serve, Bindings, OWNER, SCOPES};
        use aegis_orchestrator_core::application::credential_service::{
            CredentialManagementService, OAuthProviderRegistry, StandardCredentialManagementService,
        };
        use aegis_orchestrator_core::domain::secrets::AccessContext;
        use aegis_orchestrator_core::infrastructure::calendar::{CalDavProbe, ReqwestTransport};
        use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
        use aegis_orchestrator_core::infrastructure::secrets_manager::{
            SecretsManager, TestSecretStore,
        };
        use base64::Engine as _;
        use std::sync::Arc;

        const PASSWORD: &str = "Mk7-route-calendar-password";
        const USERNAME: &str = "alice";
        const URL: &str = "https://caldav.example.test/dav/";

        struct Route {
            base: String,
            bindings: Arc<Bindings>,
            secrets: Arc<SecretsManager>,
        }

        /// The route over the service; its calendar check over `transport`,
        /// or the production one when `None`.
        async fn route(transport: Option<ReqwestTransport>) -> Route {
            let bindings = Arc::new(Bindings::default());
            let event_bus = Arc::new(EventBus::new(64));
            let secrets = Arc::new(SecretsManager::from_store(
                Arc::new(TestSecretStore::new()),
                event_bus.clone(),
            ));
            let mut service = StandardCredentialManagementService::new(
                bindings.clone(),
                secrets.clone(),
                event_bus,
                Arc::new(OAuthProviderRegistry::new()),
            );
            if let Some(transport) = transport {
                service =
                    service.with_calendar_probe(Arc::new(CalDavProbe::new(Arc::new(transport))));
            }
            let base = serve(
                credentials_calendars_router(CredentialsCalendarsState {
                    credential_service: Some(
                        Arc::new(service) as Arc<dyn CredentialManagementService>
                    ),
                    audit: std::sync::Arc::new(aegis_orchestrator_core::infrastructure::repositories::postgres_vault_audit::InMemoryVaultAuditSink::new()),
                }),
                Some(identity_provider(&[(
                    "owner-token",
                    consumer(OWNER),
                    SCOPES,
                )])),
                None,
            )
            .await;
            Route {
                base,
                bindings,
                secrets,
            }
        }

        /// A stand-in serving one calendar, its root naming the principal,
        /// accepting the form's user name and password by Basic.
        async fn standin() -> CalDavStandIn {
            let standin = CalDavStandIn::start(StandInConfig {
                accepted_token: "no-token-is-used-here".to_string(),
                principal: "/dav/principals/alice/".to_string(),
                home_set: Some("/dav/calendars/alice/".to_string()),
                calendars: vec![StandInCalendar {
                    href: "/dav/calendars/alice/work/".to_string(),
                    name: "Work".to_string(),
                    description: None,
                    color: None,
                    writable: true,
                    events: Vec::new(),
                }],
            })
            .await;
            standin.accept_basic(USERNAME, PASSWORD);
            standin.serve_root("/dav/");
            standin.serve_address("mailto:alice@example.test");
            standin
        }

        fn body(url: &str, password: &str) -> Option<serde_json::Value> {
            Some(serde_json::json!({
                "url": url,
                "username": USERNAME,
                "password": password,
            }))
        }

        fn encoded(password: &str) -> String {
            base64::engine::general_purpose::STANDARD.encode(format!("{USERNAME}:{password}"))
        }

        #[tokio::test]
        async fn a_calendar_the_server_accepts_by_basic_is_created_201_and_its_password_is_nowhere_but_openbao(
        ) {
            let logs = crate::daemon::test_log_capture::capture();

            let standin = standin().await;
            let r = route(Some(ReqwestTransport::to_origin(standin.origin()))).await;
            let (status, answer) = send(
                &r.base,
                &reqwest::Method::POST,
                "/v1/credentials/calendars",
                &body(URL, PASSWORD),
                Some("owner-token"),
            )
            .await;

            assert_eq!(status, 201, "{answer}");
            let credential = &answer["credential"];
            let mut wrong = Vec::new();
            for (field, want) in [
                (&credential["credential_type"], "calendar"),
                (&credential["provider"], "caldav"),
                (&credential["status"], "active"),
                (&credential["metadata"]["calendar"]["server"], URL),
                (
                    &credential["metadata"]["calendar"]["principal"],
                    "/dav/principals/alice/",
                ),
                (
                    &credential["metadata"]["calendar"]["address"],
                    "alice@example.test",
                ),
                (&credential["metadata"]["label"], "alice@example.test"),
            ] {
                if field != want {
                    wrong.push(format!("{field} is not {want}"));
                }
            }
            let text = answer.to_string();
            if text.contains(PASSWORD) || text.contains(&encoded(PASSWORD)) {
                wrong.push(format!("the answer carries the password: {text}"));
            }
            let rows = r.bindings.rows.read().await;
            let stored = rows.values().next().expect("binding saved");
            let secret = r
                .secrets
                .read_secret(
                    &stored.secret_path.effective_mount(),
                    stored.secret_path.path(),
                    &AccessContext::system("test"),
                )
                .await
                .expect("secret written");
            if secret.get("password").map(|s| s.expose()) != Some(PASSWORD)
                || secret.get("username").map(|s| s.expose()) != Some(USERNAME)
            {
                wrong.push("OpenBao does not hold the user name and password".to_string());
            }
            let captured = logs.text();
            if !captured.contains("alice@example.test") {
                wrong.push(format!(
                    "the capture saw none of the request's log lines: {captured}"
                ));
            }
            if captured.contains(PASSWORD) || captured.contains(&encoded(PASSWORD)) {
                wrong.push(format!("a log line carried the password: {captured}"));
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        }

        #[tokio::test]
        async fn a_url_outside_the_rule_is_422_calendar_host_not_allowed_and_dials_nothing() {
            // The production check: the stand-in's own loopback address and
            // port, and plain http to it, are each refused before a
            // connection.
            let standin = standin().await;
            let r = route(None).await;
            let port = standin.addr.port();
            let mut wrong = Vec::new();
            for url in [
                format!("http://127.0.0.1:{port}/dav/"),
                format!("https://127.0.0.1:{port}/dav/"),
                "https://caldav.example.test:8443/dav/".to_string(),
                "https://127.0.0.1/dav/".to_string(),
                "https://10.20.30.40/dav/".to_string(),
            ] {
                let (status, answer) = send(
                    &r.base,
                    &reqwest::Method::POST,
                    "/v1/credentials/calendars",
                    &body(&url, PASSWORD),
                    Some("owner-token"),
                )
                .await;
                if status != 422
                    || answer["error"] != "calendar_host_not_allowed"
                    || answer["field"] != "url"
                    || answer.to_string().contains(PASSWORD)
                {
                    wrong.push(format!("{url}: {status} {answer}"));
                }
            }
            if !standin.requests().is_empty() {
                wrong.push("the stand-in was reached".to_string());
            }
            if !r.bindings.rows.read().await.is_empty() {
                wrong.push("a binding was stored".to_string());
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        }

        #[tokio::test]
        async fn a_refused_password_is_422_calendar_unreachable_with_no_password_in_the_answer_or_a_log(
        ) {
            let logs = crate::daemon::test_log_capture::capture();

            let wrong_password = "Mk7-route-calendar-wrong";
            let standin = standin().await;
            let r = route(Some(ReqwestTransport::to_origin(standin.origin()))).await;
            let (status, answer) = send(
                &r.base,
                &reqwest::Method::POST,
                "/v1/credentials/calendars",
                &body(URL, wrong_password),
                Some("owner-token"),
            )
            .await;
            assert_eq!(status, 422, "{answer}");
            assert_eq!(answer["error"], "calendar_unreachable", "{answer}");
            assert_eq!(answer["status"], 401, "{answer}");
            let text = answer.to_string();
            assert!(
                !text.contains(wrong_password) && !text.contains(&encoded(wrong_password)),
                "the answer carries the password: {text}"
            );
            assert!(
                r.bindings.rows.read().await.is_empty(),
                "a binding was stored"
            );
            let captured = logs.text();
            assert!(
                captured.contains("Calendar check failed"),
                "the capture saw none of the request's log lines: {captured}"
            );
            assert!(
                !captured.contains(wrong_password) && !captured.contains(&encoded(wrong_password)),
                "a log line carried the password: {captured}"
            );
        }

        #[tokio::test]
        async fn a_body_that_is_not_a_calendar_is_400_and_does_not_echo_the_password() {
            let r = route(None).await;
            let (status, answer) = send(
                &r.base,
                &reqwest::Method::POST,
                "/v1/credentials/calendars",
                &Some(serde_json::json!({ "url": 7, "username": USERNAME, "password": PASSWORD })),
                Some("owner-token"),
            )
            .await;
            assert_eq!(status, 400, "{answer}");
            assert!(!answer.to_string().contains(PASSWORD), "{answer}");
        }
    }
}

#[cfg(test)]
mod oauth_providers_route_tests {
    //! `GET /v1/credentials/oauth/providers` (AEGIS ADR-125, Update of
    //! 2026-10-04, clause 2), driven through the daemon's real
    //! authentication stack against the real
    //! `StandardCredentialManagementService` over a registry built from a
    //! node configuration's `spec.oauth_providers`. Test (f): the body
    //! holds each provider and its display name and never a client id, a
    //! client secret or an endpoint.

    use super::{credentials_oauth_providers_router, CredentialsOAuthProvidersState};
    use crate::daemon::handlers::test_support::{consumer, identity_provider, send, serve};
    use aegis_orchestrator_core::application::credential_service::{
        oauth_provider_registry_from_config, CredentialManagementService,
        StandardCredentialManagementService,
    };
    use aegis_orchestrator_core::domain::node_config::NodeConfigManifest;
    use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
    use aegis_orchestrator_core::infrastructure::repositories::PostgresCredentialBindingRepository;
    use aegis_orchestrator_core::infrastructure::secrets_manager::{
        SecretsManager, TestSecretStore,
    };
    use std::sync::Arc;

    const CLIENT_ID: &str = "Mk7-listing-client-id";
    const CLIENT_SECRET: &str = "Mk7-listing-client-secret";

    const BLOCK: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: NodeConfig
metadata:
  name: listing-route-test
spec:
  node:
    id: "node-1"
    type: orchestrator
  oauth_providers:
    - provider: google
      display_name: "Google"
      authorization_url: "https://accounts.example/o/oauth2/v2/auth"
      token_url: "https://oauth2.example/token"
      client_id: "env:LISTING_ROUTE_CLIENT_ID"
      client_secret: "env:LISTING_ROUTE_CLIENT_SECRET"
      redirect_uri_allowlist:
        - "https://ask.example/vault/connections/callback"
    - provider: slack
      authorization_url: "https://slack.example/oauth/v2/authorize"
      token_url: "https://slack.example/api/oauth.v2.access"
      client_id: "plain-slack-client"
      redirect_uri_allowlist:
        - "https://ask.example/vault/connections/callback"
"#;

    async fn route() -> String {
        std::env::set_var("LISTING_ROUTE_CLIENT_ID", CLIENT_ID);
        std::env::set_var("LISTING_ROUTE_CLIENT_SECRET", CLIENT_SECRET);
        let entries = NodeConfigManifest::from_yaml_str(BLOCK)
            .expect("the block parses")
            .spec
            .oauth_providers;
        let registry = oauth_provider_registry_from_config(&entries).expect("registry builds");
        let event_bus = Arc::new(EventBus::new(16));
        // The listing reads the registry only; the repository is never
        // reached, so its pool never connects.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused@127.0.0.1:1/unused")
            .expect("a lazy pool");
        let service = StandardCredentialManagementService::new(
            Arc::new(PostgresCredentialBindingRepository::new(pool)),
            Arc::new(SecretsManager::from_store(
                Arc::new(TestSecretStore::new()),
                event_bus.clone(),
            )),
            event_bus,
            Arc::new(registry),
        );
        serve(
            credentials_oauth_providers_router(CredentialsOAuthProvidersState {
                credential_service: Some(Arc::new(service) as Arc<dyn CredentialManagementService>),
            }),
            Some(identity_provider(&[(
                "owner-token",
                consumer("listing-owner"),
                "credential:list",
            )])),
            None,
        )
        .await
    }

    #[tokio::test]
    async fn the_listing_answers_providers_and_display_names_and_never_a_client_credential() {
        let base = route().await;
        let (status, body) = send(
            &base,
            &reqwest::Method::GET,
            "/v1/credentials/oauth/providers",
            &None,
            Some("owner-token"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            body,
            serde_json::json!({
                "providers": [
                    {"provider": "google", "display_name": "Google"},
                    {"provider": "slack", "display_name": "slack"},
                ],
                "count": 2,
            })
        );
        let text = body.to_string();
        for absent in [
            CLIENT_ID,
            CLIENT_SECRET,
            "plain-slack-client",
            "client_id",
            "client_secret",
            "oauth2.example",
            "accounts.example",
            "redirect_uri",
        ] {
            assert!(!text.contains(absent), "the listing holds {absent}: {text}");
        }
    }

    #[tokio::test]
    async fn the_listing_refuses_an_unauthenticated_caller() {
        let base = route().await;
        let (status, body) = send(
            &base,
            &reqwest::Method::GET,
            "/v1/credentials/oauth/providers",
            &None,
            None,
        )
        .await;
        assert_eq!(status, 401, "{body}");
        assert!(!body.to_string().contains(CLIENT_SECRET));
    }
}

#[cfg(test)]
mod reach_route_tests {
    //! A remote server's token's reach on the routes (AEGIS ADR-132 (7a)
    //! S2; the coordinator's B1 to B5): `POST /v1/credentials/api-keys`,
    //! `GET /v1/credentials/{id}`, `POST /v1/credentials/{id}/rotate` and
    //! `POST /v1/credentials/{id}/introspect`, driven through the daemon's
    //! authentication stack against the real
    //! `StandardCredentialManagementService`, with a fake grounding where
    //! the daemon hands it the SEAL gateway's `InvokeTool` of `cortex.ground`.

    use super::{credentials_by_id_router, store_api_key_answer, CredentialsByIdState};
    use crate::daemon::handlers::test_support::{consumer, identity_provider, send, serve};
    use aegis_orchestrator_core::application::credential_service::{
        CredentialManagementService, GroundingRefusal, OAuthProviderRegistry,
        RemoteServerGrounding, StandardCredentialManagementService,
    };
    use aegis_orchestrator_core::domain::credential::{
        CredentialBindingId, CredentialBindingRepository, CredentialGrant, CredentialProvider,
        GrantTarget, OAuthPendingState, UserCredentialBinding,
    };
    use aegis_orchestrator_core::domain::node_config::RemoteServer;
    use aegis_orchestrator_core::domain::secrets::SensitiveString;
    use aegis_orchestrator_core::domain::tenant::TenantId;
    use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
    use aegis_orchestrator_core::infrastructure::secrets_manager::{
        SecretsManager, TestSecretStore,
    };
    use axum::routing::post;
    use chrono::{DateTime, Utc};
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, Weak};
    use tokio::sync::RwLock;

    const OWNER: &str = "reach-route-owner";
    const SERVER: &str = "nuclear-notes";
    const TOKEN: &str = "Mk12-route-nn_mcp-token";
    const SCOPES: &str = "credential:create credential:list credential:read credential:rotate";

    #[derive(Default)]
    struct Bindings {
        rows: RwLock<HashMap<CredentialBindingId, UserCredentialBinding>>,
    }

    #[async_trait::async_trait]
    impl CredentialBindingRepository for Bindings {
        async fn save(&self, binding: &UserCredentialBinding) -> anyhow::Result<()> {
            self.rows.write().await.insert(binding.id, binding.clone());
            Ok(())
        }
        async fn find_by_id(
            &self,
            id: &CredentialBindingId,
        ) -> anyhow::Result<Option<UserCredentialBinding>> {
            Ok(self.rows.read().await.get(id).cloned())
        }
        async fn find_by_owner(
            &self,
            _t: &TenantId,
            _o: &str,
        ) -> anyhow::Result<Vec<UserCredentialBinding>> {
            Ok(self.rows.read().await.values().cloned().collect())
        }
        async fn find_active_grants_for_target(
            &self,
            _t: &TenantId,
            _o: &str,
            _p: &CredentialProvider,
            _g: &GrantTarget,
        ) -> anyhow::Result<Vec<CredentialGrant>> {
            Ok(Vec::new())
        }
        async fn delete(&self, id: &CredentialBindingId) -> anyhow::Result<()> {
            self.rows.write().await.remove(id);
            Ok(())
        }
        async fn save_oauth_state(
            &self,
            _s: &str,
            _b: &CredentialBindingId,
            _v: &str,
            _r: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn find_oauth_state(&self, _s: &str) -> anyhow::Result<Option<OAuthPendingState>> {
            Ok(None)
        }
        async fn delete_oauth_state(&self, _s: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn delete_expired_oauth_states(&self, _o: DateTime<Utc>) -> anyhow::Result<u64> {
            Ok(0)
        }
    }

    /// Answers every grounding with its current answer and counts calls.
    struct Grounding {
        answer: Mutex<Result<Value, GroundingRefusal>>,
        tokens: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl RemoteServerGrounding for Grounding {
        async fn ground_token(
            &self,
            _tenant_id: &TenantId,
            _user_id: &str,
            _server: &str,
            _tool: &str,
            token: &SensitiveString,
        ) -> Result<Value, GroundingRefusal> {
            self.tokens.lock().unwrap().push(token.expose().to_string());
            self.answer.lock().unwrap().clone()
        }
    }

    fn payload(instances: &[(&str, &str)]) -> Value {
        json!({"you": {"instances": instances
            .iter()
            .map(|(id, slug)| json!({"id": id, "slug": slug, "name": slug, "role": "admin"}))
            .collect::<Vec<_>>()}})
    }

    struct Route {
        base: String,
        bindings: Arc<Bindings>,
        grounding: Arc<Grounding>,
    }

    async fn route(answer: Result<Value, GroundingRefusal>) -> Route {
        let bindings = Arc::new(Bindings::default());
        let event_bus = Arc::new(EventBus::new(64));
        let secrets = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            event_bus.clone(),
        ));
        let service = StandardCredentialManagementService::new(
            bindings.clone(),
            secrets,
            event_bus,
            Arc::new(OAuthProviderRegistry::new()),
        );
        let grounding = Arc::new(Grounding {
            answer: Mutex::new(answer),
            tokens: Mutex::new(Vec::new()),
        });
        let weak: Weak<Grounding> = Arc::downgrade(&grounding);
        let weak: Weak<dyn RemoteServerGrounding> = weak;
        assert!(service.set_remote_grounding(
            weak,
            vec![RemoteServer::grounded_with(SERVER, "cortex.ground")]
        ));
        let service = Arc::new(service) as Arc<dyn CredentialManagementService>;
        let store_service = service.clone();
        let router = credentials_by_id_router(CredentialsByIdState {
            credential_service: Some(service),
            audit: std::sync::Arc::new(aegis_orchestrator_core::infrastructure::repositories::postgres_vault_audit::InMemoryVaultAuditSink::new()),
        })
        .route(
            "/v1/credentials/api-keys",
            post(move |request: axum::extract::Request| {
                store_api_key_answer(
                    Some(store_service.clone()),
                    std::sync::Arc::new(aegis_orchestrator_core::infrastructure::repositories::postgres_vault_audit::InMemoryVaultAuditSink::new()),
                    request,
                )
            }),
        );
        let base = serve(
            router,
            Some(identity_provider(&[(
                "owner-token",
                consumer(OWNER),
                SCOPES,
            )])),
            None,
        )
        .await;
        Route {
            base,
            bindings,
            grounding,
        }
    }

    fn key(provider: &str, value: &str) -> Option<Value> {
        Some(json!({
            "provider": provider,
            "label": "Work instance",
            "value": value,
            "credential_type": "secret",
        }))
    }

    async fn store(r: &Route, provider: &str) -> (u16, Value) {
        send(
            &r.base,
            &reqwest::Method::POST,
            "/v1/credentials/api-keys",
            &key(provider, TOKEN),
            Some("owner-token"),
        )
        .await
    }

    async fn get(r: &Route, id: &str) -> (u16, Value) {
        send(
            &r.base,
            &reqwest::Method::GET,
            &format!("/v1/credentials/{id}"),
            &None,
            Some("owner-token"),
        )
        .await
    }

    #[tokio::test]
    async fn a_stored_instance_token_answers_its_reach_on_get() {
        let r = route(Ok(payload(&[("inst-play2-id", "play2")]))).await;
        let (status, answer) = store(&r, SERVER).await;
        assert_eq!(status, 201, "{answer}");
        let id = answer["id"].as_str().expect("id").to_string();

        let (status, answer) = get(&r, &id).await;
        assert_eq!(status, 200, "{answer}");
        let reach = &answer["credential"]["metadata"]["reach"];
        println!("GET reach {reach}");
        assert_eq!(reach["kind"], "instance");
        assert_eq!(reach["instance_slug"], "play2");
        assert_eq!(reach["instance_id"], "inst-play2-id");
        assert!(reach["grounded_at"].is_string(), "{reach}");
        assert!(!answer.to_string().contains(TOKEN), "{answer}");
    }

    #[tokio::test]
    async fn a_stored_apex_token_answers_apex_on_get() {
        let r = route(Ok(payload(&[
            ("inst-100m-id", "100monkeys-ai"),
            ("inst-main-id", "main"),
        ])))
        .await;
        let (status, answer) = store(&r, SERVER).await;
        assert_eq!(status, 201, "{answer}");
        let (_, answer) = get(&r, answer["id"].as_str().unwrap()).await;
        let reach = &answer["credential"]["metadata"]["reach"];
        println!("GET reach {reach}");
        assert_eq!(reach["kind"], "apex");
        assert!(reach.get("instance_slug").is_none(), "{reach}");
    }

    #[tokio::test]
    async fn a_refused_grounding_answers_422_with_the_code_and_sentence_and_stores_nothing() {
        let r = route(Err(GroundingRefusal::Refused {
            code: "CREDENTIAL_REJECTED".to_string(),
            message: "The 'nuclear-notes' server refused your stored credential.".to_string(),
        }))
        .await;
        let (status, answer) = store(&r, SERVER).await;
        println!("{status} {answer}");
        assert_eq!(status, 422, "{answer}");
        assert_eq!(
            answer,
            json!({
                "error": "binding_reach_unknown",
                "code": "CREDENTIAL_REJECTED",
                "message": "The token was not stored: grounding it at the remote server \
                            'nuclear-notes' was refused (CREDENTIAL_REJECTED): The \
                            'nuclear-notes' server refused your stored credential.",
            })
        );
        assert!(
            r.bindings.rows.read().await.is_empty(),
            "a binding was stored"
        );
    }

    #[tokio::test]
    async fn an_unreachable_gateway_answers_502_and_a_payload_without_instances_422() {
        let r = route(Err(GroundingRefusal::Unreachable {
            code: "UPSTREAM_UNAVAILABLE".to_string(),
            detail: "connect refused".to_string(),
        }))
        .await;
        let (status, answer) = store(&r, SERVER).await;
        println!("{status} {answer}");
        assert_eq!(status, 502, "{answer}");
        assert_eq!(answer["error"], "binding_reach_unknown");
        assert_eq!(answer["code"], "UPSTREAM_UNAVAILABLE");
        assert!(!answer.to_string().contains("connect refused"), "{answer}");

        *r.grounding.answer.lock().unwrap() = Ok(json!({"you": {}}));
        let (status, answer) = store(&r, SERVER).await;
        println!("{status} {answer}");
        assert_eq!(status, 422, "{answer}");
        assert_eq!(
            answer["message"],
            "The token was not stored: the grounding 'nuclear-notes' answered did not say which \
             instances the token reaches."
        );
        assert!(
            r.bindings.rows.read().await.is_empty(),
            "a binding was stored"
        );
    }

    #[tokio::test]
    async fn introspect_rewrites_the_reach_after_the_payload_changes() {
        let r = route(Ok(payload(&[("inst-play2-id", "play2")]))).await;
        let (_, answer) = store(&r, SERVER).await;
        let id = answer["id"].as_str().expect("id").to_string();

        *r.grounding.answer.lock().unwrap() = Ok(payload(&[
            ("inst-play2-id", "play2"),
            ("inst-main-id", "main"),
        ]));
        let (status, answer) = send(
            &r.base,
            &reqwest::Method::POST,
            &format!("/v1/credentials/{id}/introspect"),
            &None,
            Some("owner-token"),
        )
        .await;
        assert_eq!(status, 200, "{answer}");
        println!(
            "introspect reach {}",
            answer["credential"]["metadata"]["reach"]
        );
        assert_eq!(answer["credential"]["metadata"]["reach"]["kind"], "apex");
        let (_, answer) = get(&r, &id).await;
        println!("GET reach {}", answer["credential"]["metadata"]["reach"]);
        assert_eq!(answer["credential"]["metadata"]["reach"]["kind"], "apex");
        assert_eq!(*r.grounding.tokens.lock().unwrap(), vec![TOKEN, TOKEN]);
    }

    #[tokio::test]
    async fn a_binding_to_no_remote_server_is_never_grounded_and_has_no_reach() {
        let r = route(Ok(payload(&[("inst-play2-id", "play2")]))).await;
        let (status, answer) = store(&r, "openai").await;
        assert_eq!(status, 201, "{answer}");
        let id = answer["id"].as_str().expect("id").to_string();
        let (_, answer) = get(&r, &id).await;
        println!(
            "grounding calls {}, reach {}",
            r.grounding.tokens.lock().unwrap().len(),
            answer["credential"]["metadata"]["reach"]
        );
        assert!(
            answer["credential"]["metadata"].get("reach").is_none(),
            "{answer}"
        );
        assert!(
            r.grounding.tokens.lock().unwrap().is_empty(),
            "a grounding was made"
        );

        let (status, answer) = send(
            &r.base,
            &reqwest::Method::POST,
            &format!("/v1/credentials/{id}/introspect"),
            &None,
            Some("owner-token"),
        )
        .await;
        println!("{status} {answer}");
        assert_eq!(status, 422, "{answer}");
        assert_eq!(answer["error"], "not_a_remote_server_binding");
        assert!(
            r.grounding.tokens.lock().unwrap().is_empty(),
            "a grounding was made"
        );
    }

    #[tokio::test]
    async fn a_rotation_grounds_the_new_token_first() {
        let r = route(Ok(payload(&[("inst-play2-id", "play2")]))).await;
        let (_, answer) = store(&r, SERVER).await;
        let id = answer["id"].as_str().expect("id").to_string();

        *r.grounding.answer.lock().unwrap() = Ok(payload(&[("inst-100m-id", "100monkeys-ai")]));
        let (status, answer) = send(
            &r.base,
            &reqwest::Method::POST,
            &format!("/v1/credentials/{id}/rotate"),
            &Some(json!({"value": "Mk12-rotated"})),
            Some("owner-token"),
        )
        .await;
        assert_eq!(status, 200, "{answer}");
        let tokens = r.grounding.tokens.lock().unwrap().clone();
        println!("grounding calls {}", tokens.len());
        assert_eq!(tokens, vec![TOKEN, "Mk12-rotated"]);
        let (_, answer) = get(&r, &id).await;
        assert_eq!(
            answer["credential"]["metadata"]["reach"]["instance_slug"],
            "100monkeys-ai"
        );
    }
}

#[cfg(test)]
mod oauth_callback_answer_tests {
    //! The OAuth callback's answer when a connect granted Google's mail
    //! scope fails its IMAP or SMTP check (AEGIS ADR-125's Update of
    //! 2026-10-07 clause 10, 8a): 422, as the mailbox route answers.

    use super::oauth_callback_answer;
    use aegis_orchestrator_core::application::credential_service::CredentialError;
    use axum::http::StatusCode;

    async fn answered(error: CredentialError) -> (StatusCode, serde_json::Value) {
        let response = oauth_callback_answer(Err(error.into()));
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        (status, serde_json::from_slice(&bytes).expect("json"))
    }

    #[tokio::test]
    async fn a_refused_mailbox_check_at_the_callback_answers_422_mailbox_unreachable() {
        let (status, body) = answered(CredentialError::MailboxUnreachable {
            protocol: "imap".to_string(),
            reply: "NO [AUTHENTICATIONFAILED] Invalid credentials (Failure)".to_string(),
        })
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "mailbox_unreachable");
        assert_eq!(body["protocol"], "imap");
        assert_eq!(
            body["reply"],
            "NO [AUTHENTICATIONFAILED] Invalid credentials (Failure)"
        );
    }

    #[tokio::test]
    async fn a_mail_host_the_guard_refuses_at_the_callback_answers_422_mailbox_host_not_allowed() {
        let (status, body) = answered(CredentialError::MailboxHostNotAllowed {
            field: "imap_host".to_string(),
            reason: "imap_host resolves to a private address".to_string(),
        })
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "mailbox_host_not_allowed");
        assert_eq!(body["field"], "imap_host");
    }

    /// AEGIS ADR-138 K5: a calendar connect whose principal refused the
    /// PROPFIND answers 422 `calendar_unreachable` with the server's status
    /// and reply, and nothing else: no token, no binding id.
    #[tokio::test]
    async fn a_refused_calendar_check_at_the_callback_answers_422_calendar_unreachable() {
        let (status, body) = answered(CredentialError::CalendarUnreachable {
            status: Some(401),
            reply: "Unauthorized: Bearer [REDACTED] is not valid".to_string(),
        })
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body,
            serde_json::json!({
                "error": "calendar_unreachable",
                "status": 401,
                "reply": "Unauthorized: Bearer [REDACTED] is not valid",
            })
        );
        let (status, body) = answered(CredentialError::CalendarUnreachable {
            status: None,
            reply: "the calendar server could not be reached".to_string(),
        })
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "calendar_unreachable");
        assert_eq!(body["status"], serde_json::Value::Null);
    }

    /// ADR-132 (7a) S2 at the callback: a remote server's token whose
    /// grounding was refused, or reported no account, answers as the
    /// credential routes answer it (422 `binding_reach_unknown` with the
    /// sentence), and an unreachable gateway 502; never a 500.
    #[tokio::test]
    async fn a_refused_grounding_at_the_callback_answers_binding_reach_unknown() {
        use aegis_orchestrator_core::application::credential_service::{ReachStage, ReachSubject};
        let (status, body) = answered(CredentialError::ReachRefused {
            stage: ReachStage::Store,
            server: "cloudflare".to_string(),
            code: "REMOTE_TOOL_ERROR".to_string(),
            message: "This credential has no Cloudflare user or account ID.".to_string(),
        })
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "binding_reach_unknown");
        assert_eq!(body["code"], "REMOTE_TOOL_ERROR");
        assert!(body["message"]
            .as_str()
            .unwrap()
            .contains("This credential has no Cloudflare user or account ID."));
        let (status, body) = answered(CredentialError::ReachNotReported {
            stage: ReachStage::Store,
            server: "cloudflare".to_string(),
            missing: ReachSubject::Account,
        })
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "binding_reach_unknown");
        let (status, body) = answered(CredentialError::ReachUnreachable {
            stage: ReachStage::Store,
            server: "cloudflare".to_string(),
            code: "SERVICE_UNAVAILABLE".to_string(),
        })
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert_eq!(body["error"], "binding_reach_unknown");
    }

    /// ITEM-72: a callback whose caller is not the person (and tenant) that
    /// started the flow is refused 403 `oauth_state_not_owned`, never 400
    /// or 500, and carries no binding id.
    #[tokio::test]
    async fn a_callback_by_someone_other_than_the_flows_owner_answers_403() {
        let (status, body) = answered(CredentialError::OAuthStateNotOwned).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "oauth_state_not_owned");
        assert!(body.get("id").is_none(), "{body}");
    }

    /// ITEM-72: the callback takes the caller's identity. Without one it
    /// answers 401 before the credential service is reached (here there is
    /// none, which would otherwise answer 503).
    #[tokio::test]
    async fn the_callback_without_an_identity_answers_401() {
        let query = super::OAuthCallbackQuery {
            state: "a-state".to_string(),
            code: "a-code".to_string(),
        };
        let response = super::oauth_callback(None, &axum::http::Extensions::new(), &query).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
}

#[cfg(test)]
mod secret_prefix_tests {
    use super::is_secret_prefix;

    /// A prefix is a folder of the engine: segments of letters, digits, `_`,
    /// `-` and `.`, as a `secret:` reference names them. Anything else is
    /// answered 400 at `GET /v1/secrets?prefix=`.
    #[test]
    fn a_prefix_names_a_folder_in_plain_segments() {
        for prefix in [
            "%2e%2e/x/",
            "a/%2E%2E/",
            "a/%2e/",
            "a%2fb/",
            "a\\..\\b/",
            "../a/",
            "./",
            "/a/",
            "/",
            "a//b/",
            "a//",
            ".\t./",
            ".\n./",
            ".\r./",
            "\t../",
            "..\t/",
            ".\t/",
            "a/.\t./b/",
            "a\0b/",
            "a\u{7f}b/",
            "a\u{85}b/",
            "a b/",
            "a?b/",
            "a#b/",
            "a\u{ff0e}\u{ff0e}/",
            // The store takes these two in a path; a folder to list does not.
            "repo:org/",
            "org@host/",
        ] {
            assert!(!is_secret_prefix(prefix), "{prefix:?} was admitted");
        }
        for prefix in [
            "",
            "mcp-tools",
            "mcp-tools/",
            "mcp-tools/gmail/",
            "a.b/c-d_e/",
            "...",
            ".a/a./",
        ] {
            assert!(is_secret_prefix(prefix), "{prefix:?} was refused");
        }
    }
}

#[cfg(test)]
mod vault_value_route_tests {
    //! `POST /v1/credentials/{id}/value` (AEGIS ADR-150 V3) and the vault's
    //! audit rows (V7), driven through the daemon's real authentication
    //! stack against the real `StandardCredentialManagementService`, with
    //! in-memory binding, membership and audit stores.

    use super::tests::{InMemoryBindings, InMemoryMemberships};
    use super::{
        credentials_api_keys_router, credentials_by_id_router, secret_fields_answer,
        secrets_by_path_router, secrets_list_router, CredentialsApiKeysState, CredentialsByIdState,
        SecretsByPathState, SecretsListState, PLATFORM_SECRETS_ENGINE,
    };
    use crate::daemon::handlers::test_support::{
        consumer, identity_provider, operator, send, send_with_headers, serve, service_account,
    };
    use aegis_orchestrator_core::application::credential_service::{
        CredentialManagementService, OAuthProviderRegistry, StandardCredentialManagementService,
        StoreApiKeyCommand,
    };
    use aegis_orchestrator_core::domain::credential::{
        BindingReach, CredentialBindingId, CredentialBindingRepository, CredentialProvider,
        CredentialScope, CredentialStatus, CredentialType, ReachKind,
    };
    use aegis_orchestrator_core::domain::iam::AegisRole;
    use aegis_orchestrator_core::domain::secrets::SensitiveString;
    use aegis_orchestrator_core::domain::team::{
        Membership, MembershipRepository, MembershipRole, TeamId,
    };
    use aegis_orchestrator_core::domain::tenant::TenantId;
    use aegis_orchestrator_core::domain::vault_audit::{VaultAction, VaultAuditRow};
    use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
    use aegis_orchestrator_core::infrastructure::repositories::postgres_vault_audit::InMemoryVaultAuditSink;
    use aegis_orchestrator_core::infrastructure::secrets_manager::{
        SecretsManager, TestSecretStore,
    };
    use axum::routing::get;
    use reqwest::Method;
    use serde_json::{json, Value};
    use std::sync::Arc;

    const OWNER: &str = "vault-owner-sub";
    const OTHER: &str = "vault-other-sub";
    const MEMBER: &str = "vault-team-member-sub";
    const TEAM: uuid::Uuid = uuid::Uuid::from_u128(0x5eed_0000_0000_4000_8000_0000_0000_0150);
    /// The fixture key's value. Its appearance in any row or log line is the
    /// leak.
    const VALUE: &str = "sk-vault-fixture-7Qx2-value";
    const SCOPES: &str =
        "credential:read credential:create credential:delete credential:rotate credential:grant";

    struct Vault {
        base: String,
        bindings: Arc<InMemoryBindings>,
        service: Arc<StandardCredentialManagementService>,
        audit: Arc<InMemoryVaultAuditSink>,
    }

    fn tokens() -> Vec<(
        &'static str,
        aegis_orchestrator_core::domain::iam::UserIdentity,
    )> {
        vec![
            ("owner-token", consumer(OWNER)),
            ("other-token", consumer(OTHER)),
            ("member-token", consumer(MEMBER)),
            ("admin-token", operator(AegisRole::Admin)),
            ("operator-token", operator(AegisRole::Operator)),
            ("readonly-token", operator(AegisRole::Readonly)),
            ("service-token", service_account()),
        ]
    }

    /// The value route, the api-keys route and the by-id routes over one
    /// service and one audit sink.
    async fn vault(audit: InMemoryVaultAuditSink) -> Vault {
        let bindings = Arc::new(InMemoryBindings::default());
        let memberships = Arc::new(InMemoryMemberships::default());
        for (user, role) in [
            (OWNER, MembershipRole::Owner),
            (MEMBER, MembershipRole::Member),
        ] {
            memberships
                .save(&Membership::new_active(TeamId(TEAM), user.into(), role))
                .await
                .expect("seed membership");
        }
        let event_bus = Arc::new(EventBus::new(16));
        let service = Arc::new(
            StandardCredentialManagementService::new(
                bindings.clone(),
                Arc::new(SecretsManager::from_store(
                    Arc::new(TestSecretStore::new()),
                    event_bus.clone(),
                )),
                event_bus,
                Arc::new(OAuthProviderRegistry::new()),
            )
            .with_membership_repo(memberships),
        );
        let audit = Arc::new(audit);
        let dyn_service = service.clone() as Arc<dyn CredentialManagementService>;
        let router = credentials_by_id_router(CredentialsByIdState {
            credential_service: Some(dyn_service.clone()),
            audit: audit.clone(),
        })
        .merge(credentials_api_keys_router(CredentialsApiKeysState {
            credential_service: Some(dyn_service),
            audit: audit.clone(),
        }));
        let rows: Vec<_> = tokens()
            .into_iter()
            .map(|(token, id)| (token, id, SCOPES))
            .collect();
        let base = serve(router, Some(identity_provider(&rows)), None).await;
        Vault {
            base,
            bindings,
            service,
            audit,
        }
    }

    impl Vault {
        /// A binding of `OWNER` holding `VALUE`.
        async fn store(
            &self,
            provider: &str,
            credential_type: CredentialType,
            scope: CredentialScope,
        ) -> CredentialBindingId {
            self.service
                .store_api_key(StoreApiKeyCommand {
                    owner_user_id: OWNER.into(),
                    tenant_id: TenantId::for_consumer_user(OWNER).expect("owner tenant"),
                    provider: CredentialProvider::new(provider),
                    label: "the owner's key".into(),
                    scope,
                    api_key_value: SensitiveString::new(VALUE),
                    credential_type,
                })
                .await
                .expect("seed binding")
        }

        async fn secret(&self) -> CredentialBindingId {
            self.store("openai", CredentialType::Secret, CredentialScope::Personal)
                .await
        }

        async fn edit(
            &self,
            id: &CredentialBindingId,
            change: impl FnOnce(&mut aegis_orchestrator_core::domain::credential::UserCredentialBinding),
        ) {
            let mut b = self
                .bindings
                .find_by_id(id)
                .await
                .unwrap()
                .expect("the binding");
            change(&mut b);
            self.bindings.save(&b).await.unwrap();
        }

        async fn read(&self, id: &str, token: &str, body: Option<Value>) -> (u16, Value) {
            send(
                &self.base,
                &Method::POST,
                &format!("/v1/credentials/{id}/value"),
                &body,
                Some(token),
            )
            .await
        }

        async fn read_for(&self, id: &str, token: &str) -> (u16, Value) {
            self.read(id, token, Some(json!({"purpose": "chat-turn"})))
                .await
        }

        async fn rows(&self, action: VaultAction) -> Vec<VaultAuditRow> {
            self.audit
                .rows()
                .await
                .into_iter()
                .filter(|r| r.action == action)
                .collect()
        }
    }

    #[tokio::test]
    async fn the_owner_reads_their_personal_active_secret_binding() {
        let v = vault(InMemoryVaultAuditSink::new()).await;
        let id = v.secret().await;
        let (status, headers, body) = send_with_headers(
            &v.base,
            &Method::POST,
            &format!("/v1/credentials/{id}/value"),
            &Some(json!({"purpose": "chat-turn"})),
            Some("owner-token"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            body,
            json!({"id": id.to_string(), "provider": "openai", "value": VALUE})
        );
        assert_eq!(
            headers
                .get(reqwest::header::CACHE_CONTROL)
                .and_then(|h| h.to_str().ok()),
            Some("no-store")
        );
    }

    #[tokio::test]
    async fn another_person_a_team_member_and_a_nonexistent_id_get_the_identical_404() {
        let v = vault(InMemoryVaultAuditSink::new()).await;
        let personal = v.secret().await;
        let team = v
            .store(
                "openai",
                CredentialType::Secret,
                CredentialScope::Team { team_id: TEAM },
            )
            .await;
        let missing = CredentialBindingId::new();
        let answers = [
            v.read_for(&personal.to_string(), "other-token").await,
            v.read_for(&team.to_string(), "member-token").await,
            v.read_for(&missing.to_string(), "owner-token").await,
        ];
        for (status, body) in &answers {
            assert_eq!(
                (*status, body),
                (404, &json!({"error": "Credential binding not found"}))
            );
        }
    }

    #[tokio::test]
    async fn an_operator_of_each_role_and_a_service_account_get_403_owner_only() {
        let v = vault(InMemoryVaultAuditSink::new()).await;
        let id = v.secret().await.to_string();
        for token in [
            "admin-token",
            "operator-token",
            "readonly-token",
            "service-token",
        ] {
            let (status, body) = v.read_for(&id, token).await;
            assert_eq!(status, 403, "{token}: {body}");
            assert_eq!(
                body,
                json!({
                    "error": "vault_value_owner_only",
                    "message": "A key's value is answered only to the person who owns it.",
                }),
                "{token}"
            );
        }
    }

    #[tokio::test]
    async fn an_aegis_api_key_gets_401() {
        let v = vault(InMemoryVaultAuditSink::new()).await;
        let id = v.secret().await.to_string();
        let (status, body) = v.read_for(&id, "aegis_live_0123456789abcdef").await;
        assert_eq!(status, 401, "{body}");
        assert!(
            !body.to_string().contains(VALUE),
            "the refusal carries the value"
        );
    }

    #[tokio::test]
    async fn bindings_the_vault_does_not_answer_get_422_not_readable() {
        let v = vault(InMemoryVaultAuditSink::new()).await;
        let mut cases = vec![
            (
                "oauth2",
                v.store("google", CredentialType::OAuth2, CredentialScope::Personal)
                    .await,
            ),
            (
                "mailbox",
                v.store("imap", CredentialType::Mailbox, CredentialScope::Personal)
                    .await,
            ),
            (
                "caldav",
                v.store(
                    "caldav",
                    CredentialType::Calendar,
                    CredentialScope::Personal,
                )
                .await,
            ),
            (
                "team",
                v.store(
                    "openai",
                    CredentialType::Secret,
                    CredentialScope::Team { team_id: TEAM },
                )
                .await,
            ),
        ];
        let reach = v.secret().await;
        v.edit(&reach, |b| {
            b.metadata.reach = Some(BindingReach {
                kind: ReachKind::Apex,
                instance_slug: None,
                instance_id: None,
                workspace_id: None,
                login: None,
                grounded_at: chrono::Utc::now(),
                host: None,
                tool_count: None,
            })
        })
        .await;
        cases.push(("reach", reach));
        let expired = v.secret().await;
        v.edit(&expired, |b| b.status = CredentialStatus::Expired)
            .await;
        cases.push(("expired", expired));

        let mut failures = Vec::new();
        for (name, id) in cases {
            let (status, body) = v.read_for(&id.to_string(), "owner-token").await;
            let expected = json!({
                "error": "vault_value_not_readable",
                "message": "This connection's value is not answered by the vault; it is used only inside the platform.",
            });
            if (status, &body) != (422, &expected) {
                failures.push(format!("{name}: {status} {body}"));
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[tokio::test]
    async fn a_missing_or_malformed_purpose_gets_400() {
        let v = vault(InMemoryVaultAuditSink::new()).await;
        let id = v.secret().await.to_string();
        let mut failures = Vec::new();
        for (name, body) in [
            ("missing", Some(json!({}))),
            ("no body", None),
            ("empty", Some(json!({"purpose": ""}))),
            ("65 characters", Some(json!({"purpose": "a".repeat(65)}))),
            ("uppercase", Some(json!({"purpose": "Chat-turn"}))),
        ] {
            let (status, answer) = v.read(&id, "owner-token", body).await;
            let expected = json!({
                "error": "vault_purpose_required",
                "message": "Name the purpose of this read: lowercase letters, digits and dashes, at most 64 characters.",
            });
            if (status, &answer) != (400, &expected) {
                failures.push(format!("{name}: {status} {answer}"));
            }
        }
        let (status, _) = v
            .read(&id, "owner-token", Some(json!({"purpose": "a".repeat(64)})))
            .await;
        if status != 200 {
            failures.push(format!("64 characters: {status}"));
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[tokio::test]
    async fn each_answer_writes_one_value_read_row_and_each_refusal_one_value_refused_row() {
        let v = vault(InMemoryVaultAuditSink::new()).await;
        let id = v.secret().await;
        let ids = id.to_string();
        let tenant = TenantId::for_consumer_user(OWNER).unwrap();
        v.read_for(&ids, "owner-token").await;
        v.read_for(&ids, "owner-token").await;
        v.read_for(&ids, "other-token").await;
        v.read_for(&ids, "admin-token").await;
        v.read(&ids, "owner-token", Some(json!({"purpose": "NOPE"})))
            .await;

        let read = v.rows(VaultAction::ValueRead).await;
        assert_eq!(read.len(), 2, "{read:#?}");
        assert_eq!(read[0].actor_id, OWNER);
        assert_eq!(read[0].target_resource, format!("credential:{ids}"));
        assert_eq!(
            read[0].after_state,
            json!({
                "caller": "session",
                "tenant_id": tenant.as_str(),
                "provider": "openai",
                "credential_type": "secret",
                "purpose": "chat-turn",
                "outcome": "answered",
            })
        );
        let refused = v.rows(VaultAction::ValueRefused).await;
        let outcomes: Vec<_> = refused
            .iter()
            .map(|r| {
                (
                    r.actor_id.as_str(),
                    r.after_state["caller"].clone(),
                    r.after_state["outcome"].clone(),
                )
            })
            .collect();
        assert_eq!(
            outcomes,
            vec![
                (OTHER, json!("session"), json!("not_found")),
                (
                    "op-aegis:admin",
                    json!("operator"),
                    json!("vault_value_owner_only")
                ),
                (OWNER, json!("session"), json!("vault_purpose_required")),
            ]
        );
        assert_eq!(
            refused[0].after_state["purpose"],
            json!("chat-turn"),
            "a valid purpose is recorded"
        );
        assert_eq!(
            refused[2].after_state.get("purpose"),
            None,
            "an invalid purpose is never recorded"
        );
        assert_eq!(v.audit.rows().await.len(), 5);
    }

    #[tokio::test]
    async fn a_failing_audit_sink_refuses_the_read_with_503_and_no_value() {
        let v = vault(InMemoryVaultAuditSink::failing()).await;
        let id = v.secret().await.to_string();
        let (status, body) = v.read_for(&id, "owner-token").await;
        assert_eq!(status, 503, "{body}");
        assert_eq!(
            body,
            json!({
                "error": "vault_unavailable",
                "message": "The vault could not be read right now. Try again in a moment.",
            })
        );
    }

    /// No audit row, and no log line emitted at any level while values are
    /// read, answered or refused, carries the value.
    #[tokio::test]
    async fn no_audit_row_and_no_log_line_carries_the_value() {
        let captured = crate::daemon::test_log_capture::capture();

        let v = vault(InMemoryVaultAuditSink::new()).await;
        let id = v.secret().await.to_string();
        let (status, _) = v.read_for(&id, "owner-token").await;
        assert_eq!(status, 200);
        v.read_for(&id, "other-token").await;
        v.read_for(&id, "admin-token").await;
        let failing = vault(InMemoryVaultAuditSink::failing()).await;
        let failing_id = failing.secret().await.to_string();
        let (status, _) = failing.read_for(&failing_id, "owner-token").await;
        assert_eq!(status, 503);

        let log = captured.text();
        assert!(
            log.contains("the vault audit row was not written; the value read is refused"),
            "precondition: the refusal's log line was not captured, so nothing was tested:\n{log}"
        );
        assert!(!log.contains(VALUE), "a log line carries the value:\n{log}");
        for row in v.audit.rows().await {
            let text = format!("{row:?} {}", row.after_state);
            assert!(
                !text.contains(VALUE),
                "an audit row carries the value: {text}"
            );
        }
        assert_eq!(v.audit.rows().await.len(), 3);
    }

    /// Store, rotate, grant added, grant revoked and revoke each write one
    /// row, after the act, with the binding's fields and no value.
    #[tokio::test]
    async fn each_lifecycle_act_writes_one_row() {
        let v = vault(InMemoryVaultAuditSink::new()).await;
        let (status, body) = send(
            &v.base,
            &Method::POST,
            "/v1/credentials/api-keys",
            &Some(json!({
                "provider": "openai",
                "label": "a key",
                "value": VALUE,
                "credential_type": "secret",
            })),
            Some("owner-token"),
        )
        .await;
        assert_eq!(status, 201, "{body}");
        let id = body["id"].as_str().expect("the id").to_string();
        let (status, body) = send(
            &v.base,
            &Method::POST,
            &format!("/v1/credentials/{id}/rotate"),
            &Some(json!({"value": "sk-vault-fixture-rotated"})),
            Some("owner-token"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let (status, body) = send(
            &v.base,
            &Method::POST,
            &format!("/v1/credentials/{id}/grants"),
            &Some(json!({"target_type": "all_agents"})),
            Some("owner-token"),
        )
        .await;
        assert_eq!(status, 201, "{body}");
        let grant = body["grant_id"].as_str().expect("the grant id").to_string();
        let (status, body) = send(
            &v.base,
            &Method::DELETE,
            &format!("/v1/credentials/{id}/grants/{grant}"),
            &None,
            Some("owner-token"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let (status, body) = send(
            &v.base,
            &Method::DELETE,
            &format!("/v1/credentials/{id}"),
            &None,
            Some("owner-token"),
        )
        .await;
        assert_eq!(status, 200, "{body}");

        let rows = v.audit.rows().await;
        let actions: Vec<_> = rows.iter().map(|r| r.action).collect();
        assert_eq!(
            actions,
            vec![
                VaultAction::BindingStored,
                VaultAction::BindingRotated,
                VaultAction::GrantAdded,
                VaultAction::GrantRevoked,
                VaultAction::BindingRevoked,
            ]
        );
        let tenant = TenantId::for_consumer_user(OWNER).unwrap();
        for row in &rows {
            assert_eq!(row.actor_id, OWNER, "{row:?}");
            assert_eq!(row.target_resource, format!("credential:{id}"), "{row:?}");
            assert_eq!(
                row.after_state,
                json!({
                    "caller": "session",
                    "tenant_id": tenant.as_str(),
                    "provider": "openai",
                    "credential_type": "secret",
                    "outcome": "answered",
                }),
                "{row:?}"
            );
            assert!(!format!("{row:?}").contains(VALUE));
        }
    }

    /// `POST /v1/credentials/api-keys` over its narrow state answers as it
    /// did over the daemon's state: 201 `{id}`.
    #[tokio::test]
    async fn the_api_keys_route_answers_as_before() {
        let v = vault(InMemoryVaultAuditSink::new()).await;
        let (status, body) = send(
            &v.base,
            &Method::POST,
            "/v1/credentials/api-keys",
            &Some(json!({
                "provider": "openai",
                "label": "a key",
                "value": VALUE,
                "credential_type": "secret",
            })),
            Some("owner-token"),
        )
        .await;
        assert_eq!(status, 201, "{body}");
        let id = body["id"].as_str().expect("the id");
        assert_eq!(body, json!({"id": id}));
        let (status, body) = send(
            &v.base,
            &Method::POST,
            "/v1/credentials/api-keys",
            &Some(json!({"provider": "openai"})),
            Some("owner-token"),
        )
        .await;
        assert_eq!(status, 400, "{body}");
        let (status, body) = send(
            &v.base,
            &Method::POST,
            "/v1/credentials/api-keys",
            &Some(json!({
                "provider": "openai",
                "label": "a key",
                "value": VALUE,
                "credential_type": "secret",
            })),
            Some("admin-token"),
        )
        .await;
        assert_eq!(
            (status, body),
            (
                403,
                json!({"error": "Consumer or tenant user identity required"})
            )
        );
    }

    /// `PUT` and `DELETE /v1/secrets/{path}` over their narrow state answer
    /// as they did, beside `GET /v1/secrets/{path}` still on its own router,
    /// merged the way `create_router` merges them; each act writes its row.
    #[tokio::test]
    async fn the_secret_path_routes_answer_as_before_and_write_their_rows() {
        let event_bus = Arc::new(EventBus::new(16));
        let sm = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            event_bus,
        ));
        let audit = Arc::new(InMemoryVaultAuditSink::new());
        let router = axum::Router::new()
            .route(
                "/v1/secrets/{path}",
                get(|| async { (axum::http::StatusCode::OK, "the get route") }),
            )
            .merge(secrets_by_path_router(SecretsByPathState {
                secrets_manager: sm,
                audit: audit.clone(),
            }));
        let rows: Vec<_> = tokens()
            .into_iter()
            .map(|(token, id)| (token, id, SCOPES))
            .collect();
        let base = serve(router, Some(identity_provider(&rows)), None).await;

        let (status, body) = send(
            &base,
            &Method::PUT,
            "/v1/secrets/platform-key",
            &Some(json!({"data": {"field": VALUE}})),
            Some("admin-token"),
        )
        .await;
        assert_eq!(
            (status, body),
            (200, json!({"status": "written", "path": "platform-key"}))
        );
        let (status, body) = send(
            &base,
            &Method::DELETE,
            "/v1/secrets/platform-key",
            &None,
            Some("operator-token"),
        )
        .await;
        assert_eq!(
            (status, body),
            (200, json!({"status": "deleted", "path": "platform-key"}))
        );
        let (status, body) = send(
            &base,
            &Method::PUT,
            "/v1/secrets/platform-key",
            &Some(json!({"data": {"field": VALUE}})),
            Some("owner-token"),
        )
        .await;
        assert_eq!(
            (status, body),
            (403, json!({"error": "Operator or Admin role required"}))
        );
        let (status, _) = send(
            &base,
            &Method::GET,
            "/v1/secrets/platform-key",
            &None,
            Some("admin-token"),
        )
        .await;
        assert_eq!(status, 200, "the GET route was lost in the merge");

        let rows = audit.rows().await;
        let got: Vec<_> = rows
            .iter()
            .map(|r| (r.action, r.actor_id.as_str(), r.target_resource.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                (
                    VaultAction::SecretWritten,
                    "op-aegis:admin",
                    "secret:aegis-system/kv/platform-key"
                ),
                (
                    VaultAction::SecretDeleted,
                    "op-aegis:operator",
                    "secret:aegis-system/kv/platform-key"
                ),
            ]
        );
        for row in &rows {
            assert_eq!(row.after_state["caller"], json!("operator"));
            assert!(!format!("{row:?}").contains(VALUE));
        }
    }

    /// A path that is not made of names is the caller's mistake: `GET`, `PUT`
    /// and `DELETE /v1/secrets/{path}` answer 400 without repeating it, as
    /// the listing does for its prefix, and no row is written. A path the
    /// store takes is written, read and deleted as before.
    #[tokio::test]
    async fn a_secret_path_that_is_not_names_is_answered_400() {
        let sm = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            Arc::new(EventBus::new(16)),
        ));
        let audit = Arc::new(InMemoryVaultAuditSink::new());
        let router = secrets_by_path_router(SecretsByPathState {
            secrets_manager: sm.clone(),
            audit: audit.clone(),
        });
        let rows: Vec<_> = tokens()
            .into_iter()
            .map(|(token, id)| (token, id, SCOPES))
            .collect();
        let base = serve(router, Some(identity_provider(&rows)), None).await;
        let ctx = aegis_orchestrator_core::domain::secrets::AccessContext::system("test");
        let write = Some(json!({"data": {"field": VALUE}}));

        for (sent, path) in [
            ("odd%20name", "odd name"),
            ("folder%2F%2Fname", "folder//name"),
            ("folder%2F", "folder/"),
            ("50%25", "50%"),
        ] {
            let route = format!("/v1/secrets/{sent}");
            for (method, body) in [(Method::PUT, &write), (Method::DELETE, &None)] {
                let (status, body) = send(&base, &method, &route, body, Some("admin-token")).await;
                assert_eq!(status, 400, "{method} {path:?}: {body}");
                let error = body["error"].as_str().expect("a sentence");
                assert!(!error.contains(path), "{method} repeats it: {error}");
            }
            let read = secret_fields_answer(&sm, path, &ctx).await;
            assert_eq!(read.status(), 400, "GET {path:?}");
        }
        assert!(audit.rows().await.is_empty(), "a refused act wrote a row");

        let route = "/v1/secrets/repo:org@host";
        let (status, body) = send(&base, &Method::PUT, route, &write, Some("admin-token")).await;
        assert_eq!(status, 200, "{body}");
        let read = secret_fields_answer(&sm, "repo:org@host", &ctx).await;
        assert_eq!(read.status(), 200);
        let (status, body) = send(&base, &Method::DELETE, route, &None, Some("admin-token")).await;
        assert_eq!(status, 200, "{body}");
    }

    /// `GET /v1/secrets?prefix=` (AEGIS ADR-150 V8), merged the way
    /// `create_router` merges it beside `GET /v1/secrets/{path}`: the paths
    /// one level under the prefix and their count to an `aegis:admin` and an
    /// `aegis:operator` session, the engine's root without a prefix, an empty
    /// list under a prefix nothing is under; paths only, never a value or a
    /// field name; no longer 501. A read-only operator, a consumer and a
    /// service account are refused 403, an `aegis_` key 401, a prefix that
    /// would leave the engine 400.
    #[tokio::test]
    async fn the_secret_listing_answers_paths_to_an_operator_and_refuses_everyone_else() {
        let event_bus = Arc::new(EventBus::new(16));
        let sm = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            event_bus,
        ));
        let ctx = aegis_orchestrator_core::domain::secrets::AccessContext::system("test");
        for path in ["platform/stripe", "platform/hooks/github", "other"] {
            let fields = std::collections::HashMap::from([(
                "field".to_string(),
                SensitiveString::new(VALUE),
            )]);
            sm.write_secret(PLATFORM_SECRETS_ENGINE, path, fields, &ctx)
                .await
                .expect("seed path");
        }
        let router = axum::Router::new()
            .route(
                "/v1/secrets/{path}",
                get(|| async { (axum::http::StatusCode::OK, "the get route") }),
            )
            .merge(secrets_list_router(SecretsListState {
                secrets_manager: sm,
            }));
        let rows: Vec<_> = tokens()
            .into_iter()
            .map(|(token, id)| (token, id, SCOPES))
            .collect();
        let base = serve(router, Some(identity_provider(&rows)), None).await;

        for token in ["admin-token", "operator-token"] {
            let (status, body) = send(
                &base,
                &Method::GET,
                "/v1/secrets?prefix=platform",
                &None,
                Some(token),
            )
            .await;
            assert_eq!(
                (status, &body),
                (
                    200,
                    &json!({"paths": ["platform/hooks/", "platform/stripe"], "count": 2})
                ),
                "{token}"
            );
            assert!(!body.to_string().contains(VALUE), "{token}: a value listed");
            assert!(
                !body.to_string().contains("field"),
                "{token}: a field listed"
            );
        }
        let (status, body) = send(
            &base,
            &Method::GET,
            "/v1/secrets",
            &None,
            Some("admin-token"),
        )
        .await;
        assert_eq!(
            (status, body),
            (200, json!({"paths": ["other", "platform/"], "count": 2}))
        );
        let (status, body) = send(
            &base,
            &Method::GET,
            "/v1/secrets?prefix=absent",
            &None,
            Some("operator-token"),
        )
        .await;
        assert_eq!((status, body), (200, json!({"paths": [], "count": 0})));
        let (status, body) = send(
            &base,
            &Method::GET,
            "/v1/secrets?prefix=platform/../other",
            &None,
            Some("admin-token"),
        )
        .await;
        assert_eq!(
            (status, body),
            (400, json!({"error": "The prefix is not a secret path."}))
        );

        for token in ["readonly-token", "owner-token", "service-token"] {
            let (status, body) = send(
                &base,
                &Method::GET,
                "/v1/secrets?prefix=platform",
                &None,
                Some(token),
            )
            .await;
            assert_eq!(
                (status, body),
                (403, json!({"error": "Operator or Admin role required"})),
                "{token}"
            );
        }
        let (status, body) = send(
            &base,
            &Method::GET,
            "/v1/secrets?prefix=platform",
            &None,
            Some("aegis_live_0123456789abcdef"),
        )
        .await;
        assert_eq!(status, 401, "{body}");
        assert!(!body.to_string().contains("platform/"), "{body}");

        let (status, _) = send(
            &base,
            &Method::GET,
            "/v1/secrets/platform-key",
            &None,
            Some("admin-token"),
        )
        .await;
        assert_eq!(status, 200, "the GET route was lost in the merge");
    }
}

#[cfg(test)]
mod own_mcp_route_tests {
    //! An own MCP server's routes (AEGIS ADR-137 R1, R2, R7; ADR-158 R14,
    //! R15), driven through the daemon's real authentication stack and its
    //! tenant middleware, against the real
    //! `StandardCredentialManagementService` with in-memory binding,
    //! membership and team stores and a stand-in for the gateway's listing.
    //! A person working in a team's workspace sends that workspace as
    //! `X-Tenant-Id` (ADR-111), and the routes act in its tenant.

    use super::tests::{InMemoryBindings, InMemoryMemberships};
    use super::{
        credentials_api_keys_router, credentials_by_id_router, CredentialsApiKeysState,
        CredentialsByIdState,
    };
    use crate::daemon::handlers::test_support::{consumer, identity_provider, serve_with_teams};
    use aegis_orchestrator_core::application::credential_service::{
        CredentialManagementService, OAuthProviderRegistry, StandardCredentialManagementService,
        StoreApiKeyCommand,
    };
    use aegis_orchestrator_core::domain::credential::{
        CredentialBindingId, CredentialBindingRepository, CredentialProvider, CredentialScope,
        CredentialType,
    };
    use aegis_orchestrator_core::domain::own_mcp::{
        OwnMcpListFailure, OwnMcpListRequest, OwnMcpListing, OwnMcpTool, FORBIDDEN, URL_REFUSAL,
    };
    use aegis_orchestrator_core::domain::repository::RepositoryError;
    use aegis_orchestrator_core::domain::secrets::SensitiveString;
    use aegis_orchestrator_core::domain::team::{
        Membership, MembershipRepository, MembershipRole, Team, TeamId, TeamRepository, TeamSlug,
    };
    use aegis_orchestrator_core::domain::tenancy::TenantTier;
    use aegis_orchestrator_core::domain::tenant::TenantId;
    use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
    use aegis_orchestrator_core::infrastructure::repositories::postgres_vault_audit::InMemoryVaultAuditSink;
    use aegis_orchestrator_core::infrastructure::secrets_manager::{
        SecretsManager, TestSecretStore,
    };
    use reqwest::Method;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    const ADMIN: &str = "own-mcp-route-admin";
    const MEMBER: &str = "own-mcp-route-member";
    const OUTSIDER: &str = "own-mcp-route-outsider";
    /// Another administrator of the team, who sends no request.
    const KEY_OWNER: &str = "tenant-key-owner-sub";
    const SCOPES: &str =
        "credential:read credential:create credential:delete credential:rotate credential:grant";
    const URL: &str = "https://mcp.example.com/mcp";

    struct InMemoryTeams(Vec<Team>);

    #[async_trait::async_trait]
    impl TeamRepository for InMemoryTeams {
        async fn save(&self, _: &Team) -> Result<(), RepositoryError> {
            Ok(())
        }
        async fn find_by_id(&self, id: &TeamId) -> Result<Option<Team>, RepositoryError> {
            Ok(self.0.iter().find(|t| &t.id == id).cloned())
        }
        async fn find_by_slug(&self, slug: &TeamSlug) -> Result<Option<Team>, RepositoryError> {
            Ok(self.0.iter().find(|t| &t.slug == slug).cloned())
        }
        async fn find_by_owner(&self, owner: &str) -> Result<Vec<Team>, RepositoryError> {
            Ok(self
                .0
                .iter()
                .filter(|t| t.owner_user_id == owner)
                .cloned()
                .collect())
        }
        async fn find_by_tenant_id(
            &self,
            tenant_id: &TenantId,
        ) -> Result<Option<Team>, RepositoryError> {
            Ok(self.0.iter().find(|t| &t.tenant_id == tenant_id).cloned())
        }
        async fn delete(&self, _: &TeamId) -> Result<(), RepositoryError> {
            Ok(())
        }
    }

    /// The gateway's listing: answers `answer` and keeps each request.
    struct Listing {
        answer: Mutex<Result<Vec<OwnMcpTool>, OwnMcpListFailure>>,
        seen: Mutex<Vec<OwnMcpListRequest>>,
    }

    fn tools(count: usize) -> Vec<OwnMcpTool> {
        (0..count)
            .map(|n| OwnMcpTool {
                name: format!("acme.tool-{n}"),
                description: format!("Tool {n}"),
            })
            .collect()
    }

    #[async_trait::async_trait]
    impl OwnMcpListing for Listing {
        async fn list_own_server(
            &self,
            request: &OwnMcpListRequest,
        ) -> Result<Vec<OwnMcpTool>, OwnMcpListFailure> {
            self.seen.lock().unwrap().push(request.clone());
            self.answer.lock().unwrap().clone()
        }
    }

    struct Vault {
        base: String,
        bindings: Arc<InMemoryBindings>,
        service: Arc<StandardCredentialManagementService>,
        listing: Arc<Listing>,
        /// Holds the listing the service keeps only weakly.
        _listing: Arc<dyn OwnMcpListing>,
        team: Team,
        audit: Arc<InMemoryVaultAuditSink>,
    }

    /// One team, `ADMIN` its admin and `MEMBER` a member; `OUTSIDER`
    /// belongs to no team.
    async fn vault() -> Vault {
        let team =
            Team::provision("Platform".into(), ADMIN.into(), TenantTier::Pro).expect("a team");
        let memberships = Arc::new(InMemoryMemberships::default());
        for (user, role) in [
            (ADMIN, MembershipRole::Admin),
            (KEY_OWNER, MembershipRole::Admin),
            (MEMBER, MembershipRole::Member),
        ] {
            memberships
                .save(&Membership::new_active(team.id, user.into(), role))
                .await
                .expect("seed membership");
        }
        let teams: Arc<dyn TeamRepository> = Arc::new(InMemoryTeams(vec![team.clone()]));
        let bindings = Arc::new(InMemoryBindings::default());
        let event_bus = Arc::new(EventBus::new(16));
        let service = Arc::new(
            StandardCredentialManagementService::new(
                bindings.clone(),
                Arc::new(SecretsManager::from_store(
                    Arc::new(TestSecretStore::new()),
                    event_bus.clone(),
                )),
                event_bus,
                Arc::new(OAuthProviderRegistry::new()),
            )
            .with_membership_repo(memberships.clone())
            .with_team_repo(teams.clone()),
        );
        let listing = Arc::new(Listing {
            answer: Mutex::new(Ok(tools(2))),
            seen: Mutex::new(Vec::new()),
        });
        let listing_dyn: Arc<dyn OwnMcpListing> = listing.clone();
        assert!(service.set_own_mcp_listing(Arc::downgrade(&listing_dyn)));
        let audit = Arc::new(InMemoryVaultAuditSink::new());
        let dyn_service = service.clone() as Arc<dyn CredentialManagementService>;
        let router = credentials_by_id_router(CredentialsByIdState {
            credential_service: Some(dyn_service.clone()),
            audit: audit.clone(),
        })
        .merge(credentials_api_keys_router(CredentialsApiKeysState {
            credential_service: Some(dyn_service),
            audit: audit.clone(),
        }));
        let rows = vec![
            ("admin-token", consumer(ADMIN), SCOPES),
            ("member-token", consumer(MEMBER), SCOPES),
            ("outsider-token", consumer(OUTSIDER), SCOPES),
        ];
        let base = serve_with_teams(
            router,
            Some(identity_provider(&rows)),
            Some(memberships as Arc<dyn MembershipRepository>),
            Some(teams),
        )
        .await;
        Vault {
            base,
            bindings,
            service,
            listing,
            _listing: listing_dyn,
            team,
            audit,
        }
    }

    /// One request as `token`, in the workspace `tenant` when given.
    async fn call(
        vault: &Vault,
        method: Method,
        path: &str,
        body: Option<Value>,
        token: &str,
        tenant: Option<&str>,
    ) -> (u16, Value) {
        let mut req = reqwest::Client::new()
            .request(method, format!("{}{path}", vault.base))
            .bearer_auth(token);
        if let Some(tenant) = tenant {
            req = req.header("X-Tenant-Id", tenant);
        }
        if let Some(body) = body {
            req = req.json(&body);
        }
        let resp = req.send().await.expect("loopback request");
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    fn workspace(vault: &Vault) -> String {
        vault.team.slug.as_str().to_string()
    }

    /// `token` adds `name` with a token at `URL`, scoped `scope`.
    async fn add(
        vault: &Vault,
        token: &str,
        tenant: Option<&str>,
        name: &str,
        scope: &str,
    ) -> (u16, Value) {
        call(
            vault,
            Method::POST,
            "/v1/credentials/mcp-servers",
            Some(json!({
                "name": name, "label": "Notes", "url": URL, "scope": scope, "token": "sekret"
            })),
            token,
            tenant,
        )
        .await
    }

    async fn added(vault: &Vault, token: &str, tenant: Option<&str>, name: &str) -> String {
        let (status, body) = add(vault, token, tenant, name, "personal").await;
        assert_eq!(status, 201, "the server was not added: {body}");
        body["id"].as_str().expect("an id").to_string()
    }

    async fn row(
        vault: &Vault,
        id: &str,
    ) -> aegis_orchestrator_core::domain::credential::UserCredentialBinding {
        vault
            .bindings
            .find_by_id(&CredentialBindingId(uuid::Uuid::parse_str(id).unwrap()))
            .await
            .unwrap()
            .expect("the binding is stored")
    }

    // ---------------------------------------------------------------- (c)

    #[tokio::test]
    async fn a_tenant_administrator_in_the_team_workspace_stores_a_tenant_server() {
        let vault = vault().await;
        let ws = workspace(&vault);
        let (status, body) = add(&vault, "admin-token", Some(&ws), "tenant-notes", "tenant").await;
        assert_eq!(
            status, 201,
            "a tenant administrator sending the team's workspace was refused: {body}"
        );
        let stored = row(&vault, body["id"].as_str().unwrap()).await;
        assert_eq!(stored.scope, CredentialScope::Tenant);
        assert_eq!(
            stored.tenant_id, vault.team.tenant_id,
            "the tenant server was not stored in the workspace's tenant"
        );
    }

    #[tokio::test]
    async fn a_member_who_does_not_administer_the_tenant_is_refused_and_nothing_is_stored() {
        let vault = vault().await;
        let ws = workspace(&vault);
        let (status, body) = add(&vault, "member-token", Some(&ws), "tenant-notes", "tenant").await;
        assert_eq!(status, 403, "{body}");
        assert_eq!(body["message"], FORBIDDEN);
        let (status, _) = add(&vault, "admin-token", None, "tenant-notes", "tenant").await;
        assert_eq!(
            status, 403,
            "an administrator outside the team's workspace stored a tenant server in their own tenant"
        );
        assert!(vault
            .bindings
            .find_by_tenant(&vault.team.tenant_id)
            .await
            .unwrap()
            .is_empty());
    }

    // ---------------------------------------------------------------- (a)

    #[tokio::test]
    async fn an_own_servers_settings_are_edited_and_a_new_address_is_listed_before_it_is_saved() {
        let vault = vault().await;
        let id = added(&vault, "admin-token", None, "acme").await;
        let listed = vault.listing.seen.lock().unwrap().len();

        let (status, body) = call(
            &vault,
            Method::PATCH,
            &format!("/v1/credentials/{id}"),
            Some(json!({"label": "Renamed"})),
            "admin-token",
            None,
        )
        .await;
        assert_eq!(status, 200, "the label was not edited: {body}");
        assert_eq!(body["metadata"]["label"], "Renamed");
        assert_eq!(
            vault.listing.seen.lock().unwrap().len(),
            listed,
            "a label edit dialled the server"
        );

        *vault.listing.answer.lock().unwrap() = Ok(tools(4));
        let (status, body) = call(
            &vault,
            Method::PATCH,
            &format!("/v1/credentials/{id}"),
            Some(json!({"name": "acme-two", "url": "https://other.example.com/mcp"})),
            "admin-token",
            None,
        )
        .await;
        assert_eq!(status, 200, "the address was not edited: {body}");
        assert_eq!(body["name"], "acme-two");
        let family = body["family"].as_str().expect("a family").to_string();
        assert!(
            family.starts_with("acme-two-") && family.len() == "acme-two-".len() + 8,
            "the family is not the name and the scope's short id: {family}"
        );
        assert_eq!(
            body["metadata"]["service_url"],
            "https://other.example.com/mcp"
        );
        assert_eq!(body["metadata"]["reach"]["host"], "other.example.com");
        assert_eq!(body["metadata"]["reach"]["tool_count"], 4);
        let seen = vault.listing.seen.lock().unwrap().last().cloned().unwrap();
        assert_eq!(seen.server_url, "https://other.example.com/mcp");
        assert_eq!(seen.server, family);
        assert_eq!(
            seen.headers,
            vec![("Authorization".to_string(), "Bearer sekret".to_string())],
            "the new address was not listed with the stored token"
        );
        let stored = row(&vault, &id).await;
        assert_eq!(stored.provider.as_str(), family);
        assert_eq!(stored.metadata.label, "Renamed");
    }

    #[tokio::test]
    async fn an_edit_is_refused_as_the_add_is_and_the_server_is_unchanged() {
        let vault = vault().await;
        let id = added(&vault, "admin-token", None, "acme").await;
        let path = format!("/v1/credentials/{id}");
        let cases = [
            (
                json!({"url": "http://mcp.example.com/mcp"}),
                URL_REFUSAL.to_string(),
            ),
            (
                json!({"url": "https://10.0.0.1:8443/mcp"}),
                URL_REFUSAL.to_string(),
            ),
            (
                json!({"name": "aegis"}),
                "'aegis' is already the name of a tool family on this platform; choose another."
                    .to_string(),
            ),
            (
                json!({"label": "  "}),
                "Give the server a label you will recognise in the context list.".to_string(),
            ),
        ];
        for (body, sentence) in cases {
            let (status, answer) = call(
                &vault,
                Method::PATCH,
                &path,
                Some(body.clone()),
                "admin-token",
                None,
            )
            .await;
            assert_eq!(status, 422, "{body} answered {status} {answer}");
            assert_eq!(answer["message"], sentence.as_str(), "{body}");
        }

        *vault.listing.answer.lock().unwrap() = Err(OwnMcpListFailure::Refused {
            code: "CREDENTIAL_REJECTED".to_string(),
            text: "401 Unauthorized".to_string(),
        });
        let (status, answer) = call(
            &vault,
            Method::PATCH,
            &path,
            Some(json!({"url": "https://other.example.com/mcp"})),
            "admin-token",
            None,
        )
        .await;
        assert_eq!(status, 422, "{answer}");
        assert_eq!(
            answer["message"],
            "The server's settings were not saved: listing its tools at other.example.com was refused (CREDENTIAL_REJECTED): 401 Unauthorized"
        );

        let stored = row(&vault, &id).await;
        assert!(
            stored.provider.as_str().starts_with("acme-"),
            "{}",
            stored.provider.as_str()
        );
        assert_eq!(stored.metadata.label, "Notes");
        assert_eq!(stored.metadata.service_url.as_deref(), Some(URL));
    }

    #[tokio::test]
    async fn only_an_administrator_widens_a_server_to_the_tenant() {
        let vault = vault().await;
        let ws = workspace(&vault);
        let mine = added(&vault, "member-token", Some(&ws), "member-notes").await;
        let (status, answer) = call(
            &vault,
            Method::PATCH,
            &format!("/v1/credentials/{mine}"),
            Some(json!({"scope": "tenant"})),
            "member-token",
            Some(&ws),
        )
        .await;
        assert_eq!(status, 403, "{answer}");
        assert_eq!(answer["message"], FORBIDDEN);
        assert_eq!(row(&vault, &mine).await.scope, CredentialScope::Personal);

        let admins = added(&vault, "admin-token", Some(&ws), "admin-notes").await;
        let (status, answer) = call(
            &vault,
            Method::PATCH,
            &format!("/v1/credentials/{admins}"),
            Some(json!({"scope": "tenant"})),
            "admin-token",
            Some(&ws),
        )
        .await;
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["scope"], "tenant");
        assert_eq!(row(&vault, &admins).await.scope, CredentialScope::Tenant);
    }

    /// aegis-architecture ITEM-588: a changed scope moves the server, and
    /// the row of that edit names both workspaces.
    #[tokio::test]
    async fn a_moved_servers_audit_row_names_the_workspace_it_came_from() {
        let vault = vault().await;
        let id = added(&vault, "admin-token", None, "acme").await;
        let path = format!("/v1/credentials/{id}");
        let own = TenantId::for_consumer_user(ADMIN).unwrap();

        let edits = [
            (json!({"label": "Renamed"}), &own, None),
            (
                json!({"scope": "team", "team_id": vault.team.id.0}),
                &vault.team.tenant_id,
                Some(own.as_str()),
            ),
        ];
        for (body, tenant, moved_from) in edits {
            let (status, answer) = call(
                &vault,
                Method::PATCH,
                &path,
                Some(body.clone()),
                "admin-token",
                None,
            )
            .await;
            assert_eq!(status, 200, "{body}: {answer}");
            assert_eq!(&row(&vault, &id).await.tenant_id, tenant, "{body}");
            let rows = vault.audit.rows().await;
            let state = &rows.last().expect("an audit row").after_state;
            assert_eq!(state["tenant_id"], tenant.as_str(), "{body}");
            assert_eq!(
                state.get("moved_from_tenant_id").and_then(Value::as_str),
                moved_from,
                "{body}"
            );
        }
    }

    /// aegis-architecture ITEM-596: who keeps a connection for themselves in
    /// a team is told what names it, moves it to their own workspace, and the
    /// row names both workspaces.
    #[tokio::test]
    async fn a_connection_is_moved_to_its_owners_workspace_once_they_know_what_names_it() {
        use aegis_orchestrator_core::domain::credential::{Named, NamedBy};
        let vault = vault().await;
        let ws = workspace(&vault);
        let id = added(&vault, "member-token", Some(&ws), "acme").await;
        let profile = uuid::Uuid::new_v4();
        *vault.bindings.named.write().await = NamedBy {
            profiles: vec![Named {
                id: profile,
                name: "Research".into(),
            }],
            ..Default::default()
        };
        let named = json!({
            "profiles": [{"id": profile, "name": "Research"}],
            "repositories": [],
            "schedules": [],
        });
        let path = format!("/v1/credentials/{id}/named-by");
        let (status, answer) =
            call(&vault, Method::GET, &path, None, "member-token", Some(&ws)).await;
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["named_by"], named);
        // The team's administrator learns nothing of it.
        let (status, _) = call(&vault, Method::GET, &path, None, "admin-token", Some(&ws)).await;
        assert_eq!(status, 404);

        let path = format!("/v1/credentials/{id}/move-to-own");
        let rows = vault.audit.rows().await.len();
        let (status, answer) = call(
            &vault,
            Method::POST,
            &path,
            Some(json!({"named_by": []})),
            "member-token",
            Some(&ws),
        )
        .await;
        assert_eq!(status, 409, "{answer}");
        assert_eq!(answer["error"], "named_by_more");
        assert_eq!(answer["named_by"], named);
        assert_eq!(vault.audit.rows().await.len(), rows);

        let told = Some(json!({"named_by": [profile]}));
        let (status, _) = call(
            &vault,
            Method::POST,
            &path,
            told.clone(),
            "admin-token",
            Some(&ws),
        )
        .await;
        assert_eq!(status, 404, "an administrator moved a member's connection");
        let (status, answer) =
            call(&vault, Method::POST, &path, told, "member-token", Some(&ws)).await;
        assert_eq!(status, 200, "{answer}");
        let own = TenantId::for_consumer_user(MEMBER).unwrap();
        assert_eq!(answer["credential"]["tenant_id"], own.as_str());
        assert_eq!(row(&vault, &id).await.tenant_id, own);
        let rows = vault.audit.rows().await;
        let state = &rows.last().expect("an audit row").after_state;
        assert_eq!(state["tenant_id"], own.as_str());
        assert_eq!(
            state["moved_from_tenant_id"],
            vault.team.tenant_id.as_str()
        );
    }

    /// The answer says where the server is, so that a client need not infer
    /// it from what it sent.
    #[tokio::test]
    async fn an_edit_answers_the_workspace_the_server_is_in() {
        let vault = vault().await;
        let id = added(&vault, "admin-token", None, "acme").await;
        let own = TenantId::for_consumer_user(ADMIN).unwrap();
        for (body, tenant) in [
            (json!({"label": "Renamed"}), &own),
            (
                json!({"scope": "team", "team_id": vault.team.id.0}),
                &vault.team.tenant_id,
            ),
        ] {
            let (status, answer) = call(
                &vault,
                Method::PATCH,
                &format!("/v1/credentials/{id}"),
                Some(body.clone()),
                "admin-token",
                None,
            )
            .await;
            assert_eq!(status, 200, "{body}: {answer}");
            assert_eq!(answer["tenant_id"], tenant.as_str(), "{body}");
        }
    }

    /// A change of scope whose audit row could not say where the server came
    /// from is not begun.
    #[tokio::test]
    async fn a_scope_is_not_changed_while_the_servers_workspace_cannot_be_read() {
        let vault = vault().await;
        let id = added(&vault, "admin-token", None, "acme").await;
        let own = TenantId::for_consumer_user(ADMIN).unwrap();
        let rows = vault.audit.rows().await.len();
        vault
            .bindings
            .unreadable
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let (status, answer) = call(
            &vault,
            Method::PATCH,
            &format!("/v1/credentials/{id}"),
            Some(json!({"scope": "team", "team_id": vault.team.id.0})),
            "admin-token",
            None,
        )
        .await;

        assert_eq!(status, 503, "{answer}");
        assert_eq!(row(&vault, &id).await.tenant_id, own);
        assert_eq!(vault.audit.rows().await.len(), rows);
    }

    /// A key scoped to the team's whole tenant, held by neither caller: a
    /// member of the tenant reads it, an administrator of its team manages
    /// it, and every other request is answered as for a binding that does not
    /// exist (ADR-078; ADR-158 R14).
    #[tokio::test]
    async fn a_tenants_credential_is_read_by_its_members_and_managed_by_its_administrators() {
        let vault = vault().await;
        let ws = workspace(&vault);
        let id = vault
            .service
            .store_api_key(StoreApiKeyCommand {
                owner_user_id: KEY_OWNER.into(),
                tenant_id: vault.team.tenant_id.clone(),
                provider: CredentialProvider::new("openai"),
                label: "the tenant's key".into(),
                scope: CredentialScope::Tenant,
                api_key_value: SensitiveString::new("sk-tenant"),
                credential_type: CredentialType::Secret,
            })
            .await
            .expect("stored")
            .0
            .to_string();
        let missing = uuid::Uuid::new_v4().to_string();
        let rotation = Some(json!({"value": "sk-other"}));

        for (token, tenant) in [
            ("member-token", None),
            ("outsider-token", None),
            ("admin-token", None),
        ] {
            let (status, answer) = call(
                &vault,
                Method::GET,
                &format!("/v1/credentials/{id}"),
                None,
                token,
                tenant,
            )
            .await;
            let refused = call(
                &vault,
                Method::GET,
                &format!("/v1/credentials/{missing}"),
                None,
                token,
                tenant,
            )
            .await;
            assert_eq!(
                (status, answer.to_string().replace(&id, "<id>")),
                (refused.0, refused.1.to_string().replace(&missing, "<id>")),
                "{token} outside the tenant's workspace"
            );
            assert_ne!(status, 200, "{token} outside the tenant's workspace");
        }

        for token in ["member-token", "admin-token"] {
            let (status, answer) = call(
                &vault,
                Method::GET,
                &format!("/v1/credentials/{id}"),
                None,
                token,
                Some(&ws),
            )
            .await;
            assert_eq!(status, 200, "{token} reads the tenant's key: {answer}");
            assert!(!answer.to_string().contains("sk-tenant"), "{answer}");
        }

        for (method, suffix, body) in [
            (Method::POST, "/rotate", rotation.clone()),
            (
                Method::POST,
                "/grants",
                Some(json!({"target_type": "all_agents"})),
            ),
            (Method::DELETE, "", None),
        ] {
            let (status, answer) = call(
                &vault,
                method.clone(),
                &format!("/v1/credentials/{id}{suffix}"),
                body.clone(),
                "member-token",
                Some(&ws),
            )
            .await;
            let refused = call(
                &vault,
                method.clone(),
                &format!("/v1/credentials/{missing}{suffix}"),
                body,
                "member-token",
                Some(&ws),
            )
            .await;
            assert_eq!(
                (status, answer.to_string().replace(&id, "<id>")),
                (refused.0, refused.1.to_string().replace(&missing, "<id>")),
                "a member's {method} {suffix}"
            );
            assert!(
                !(200..300).contains(&status),
                "a member's {method} {suffix}"
            );
        }
        assert!(row(&vault, &id).await.grants.is_empty());

        for (method, suffix, body) in [
            (Method::POST, "/rotate", rotation),
            (Method::DELETE, "", None),
        ] {
            let (status, answer) = call(
                &vault,
                method.clone(),
                &format!("/v1/credentials/{id}{suffix}"),
                body,
                "admin-token",
                Some(&ws),
            )
            .await;
            assert!(
                (200..300).contains(&status),
                "an administrator's {method} {suffix} answered {status} {answer}"
            );
        }
    }

    /// A server shared with a team is read, edited and listed in the team's
    /// workspace. In their own workspace its members, the administrator who
    /// added it included, are answered as for an id that does not exist, and
    /// the server is not dialled (Zaru ADR-0085 S5).
    #[tokio::test]
    async fn a_teams_server_is_answered_by_its_id_only_in_the_teams_workspace() {
        let vault = vault().await;
        let ws = workspace(&vault);
        let id = added(&vault, "admin-token", None, "acme").await;
        let (status, answer) = call(
            &vault,
            Method::PATCH,
            &format!("/v1/credentials/{id}"),
            Some(json!({"scope": "team", "team_id": vault.team.id.0})),
            "admin-token",
            None,
        )
        .await;
        assert_eq!(status, 200, "the server was not shared: {answer}");
        assert_eq!(row(&vault, &id).await.tenant_id, vault.team.tenant_id);
        let missing = uuid::Uuid::new_v4().to_string();
        let dialled = vault.listing.seen.lock().unwrap().len();

        for token in ["admin-token", "member-token"] {
            for (method, suffix, body) in [
                (Method::GET, "", None),
                (Method::GET, "/tools", None),
                (Method::GET, "/grants", None),
                (Method::PATCH, "", Some(json!({"label": "Mine now"}))),
                (Method::POST, "/rotate", Some(json!({"value": "other"}))),
                (
                    Method::POST,
                    "/grants",
                    Some(json!({"target_type": "all_agents"})),
                ),
                (Method::DELETE, "", None),
            ] {
                let (status, answer) = call(
                    &vault,
                    method.clone(),
                    &format!("/v1/credentials/{id}{suffix}"),
                    body.clone(),
                    token,
                    None,
                )
                .await;
                let refused = call(
                    &vault,
                    method.clone(),
                    &format!("/v1/credentials/{missing}{suffix}"),
                    body,
                    token,
                    None,
                )
                .await;
                assert_eq!(
                    (status, answer.to_string().replace(&id, "<id>")),
                    (refused.0, refused.1.to_string().replace(&missing, "<id>")),
                    "{token}: {method} {suffix} in their own workspace"
                );
                assert!(
                    !(200..300).contains(&status),
                    "{token}: {method} {suffix} in their own workspace"
                );
            }
        }
        assert_eq!(
            vault.listing.seen.lock().unwrap().len(),
            dialled,
            "the team's server was dialled for a call outside its workspace"
        );
        let kept = row(&vault, &id).await;
        assert_eq!(kept.metadata.label, "Notes");
        assert!(kept.grants.is_empty());

        for suffix in ["", "/tools"] {
            let (status, answer) = call(
                &vault,
                Method::GET,
                &format!("/v1/credentials/{id}{suffix}"),
                None,
                "member-token",
                Some(&ws),
            )
            .await;
            assert_eq!(
                status, 200,
                "a member's GET {suffix} in the team's workspace: {answer}"
            );
        }
        let (status, answer) = call(
            &vault,
            Method::PATCH,
            &format!("/v1/credentials/{id}"),
            Some(json!({"label": "Renamed"})),
            "admin-token",
            Some(&ws),
        )
        .await;
        assert_eq!(
            status, 200,
            "an administrator's edit in the team's workspace: {answer}"
        );
        assert_eq!(row(&vault, &id).await.metadata.label, "Renamed");
    }

    #[tokio::test]
    async fn another_persons_server_is_answered_as_missing() {
        let vault = vault().await;
        let id = added(&vault, "admin-token", None, "acme").await;
        let missing = uuid::Uuid::new_v4();
        for (method, suffix, body) in [
            (Method::PATCH, "", Some(json!({"label": "Mine now"}))),
            (Method::GET, "/tools", None),
        ] {
            let (status, answer) = call(
                &vault,
                method.clone(),
                &format!("/v1/credentials/{id}{suffix}"),
                body.clone(),
                "outsider-token",
                None,
            )
            .await;
            let (m_status, m_answer) = call(
                &vault,
                method.clone(),
                &format!("/v1/credentials/{missing}{suffix}"),
                body,
                "outsider-token",
                None,
            )
            .await;
            assert_eq!(status, 404, "{method} {suffix}: {answer}");
            assert_eq!((status, answer), (m_status, m_answer), "{method} {suffix}");
        }
        assert_eq!(row(&vault, &id).await.metadata.label, "Notes");
    }

    #[tokio::test]
    async fn a_binding_that_is_not_an_own_server_has_only_its_label_edited_here() {
        let vault = vault().await;
        let id = vault
            .service
            .store_api_key(StoreApiKeyCommand {
                owner_user_id: ADMIN.into(),
                tenant_id: TenantId::for_consumer_user(ADMIN).unwrap(),
                provider: CredentialProvider::new("openai"),
                label: "key".into(),
                scope: CredentialScope::Personal,
                api_key_value: SensitiveString::new("sk-x"),
                credential_type: CredentialType::Secret,
            })
            .await
            .expect("stored");
        let (status, answer) = call(
            &vault,
            Method::PATCH,
            &format!("/v1/credentials/{}", id.0),
            Some(json!({"url": "https://mcp.example.com/mcp"})),
            "admin-token",
            None,
        )
        .await;
        assert_eq!(status, 422, "{answer}");
        assert_eq!(
            answer["message"],
            "This credential is not an MCP server of your own; only an MCP server's settings are edited here."
        );
    }

    // ---------------------------------------------------------------- (b)

    #[tokio::test]
    async fn a_servers_tools_are_listed_by_name_through_the_gateway() {
        let vault = vault().await;
        let id = added(&vault, "admin-token", None, "acme").await;
        *vault.listing.answer.lock().unwrap() = Ok(tools(3));
        let (status, body) = call(
            &vault,
            Method::GET,
            &format!("/v1/credentials/{id}/tools"),
            None,
            "admin-token",
            None,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            body,
            json!({
                "tools": [
                    {"name": "acme.tool-0", "description": "Tool 0"},
                    {"name": "acme.tool-1", "description": "Tool 1"},
                    {"name": "acme.tool-2", "description": "Tool 2"}
                ],
                "count": 3
            })
        );
        let seen = vault.listing.seen.lock().unwrap().last().cloned().unwrap();
        assert_eq!(seen.server_url, URL);
        assert_eq!(
            seen.headers,
            vec![("Authorization".to_string(), "Bearer sekret".to_string())]
        );
        assert!(!body.to_string().contains("sekret"));

        *vault.listing.answer.lock().unwrap() = Err(OwnMcpListFailure::Refused {
            code: "CREDENTIAL_REJECTED".to_string(),
            text: "401 Unauthorized".to_string(),
        });
        let (status, body) = call(
            &vault,
            Method::GET,
            &format!("/v1/credentials/{id}/tools"),
            None,
            "admin-token",
            None,
        )
        .await;
        assert_eq!(status, 422, "{body}");
        assert_eq!(
            body["message"],
            "The server's tools were not listed: listing its tools at mcp.example.com was refused (CREDENTIAL_REJECTED): 401 Unauthorized"
        );
    }

    // ---------------------------------------------------------------- (d)

    #[tokio::test]
    async fn a_replacement_the_server_refuses_answers_422_with_its_sentence() {
        let vault = vault().await;
        let id = added(&vault, "admin-token", None, "acme").await;
        *vault.listing.answer.lock().unwrap() = Err(OwnMcpListFailure::Refused {
            code: "CREDENTIAL_REJECTED".to_string(),
            text: "401 Unauthorized".to_string(),
        });
        let (status, body) = call(
            &vault,
            Method::POST,
            &format!("/v1/credentials/{id}/rotate"),
            Some(json!({"value": "wrong"})),
            "admin-token",
            None,
        )
        .await;
        assert_eq!(status, 422, "a token the server refused was kept: {body}");
        assert_eq!(
            body["message"],
            "The credential was not replaced: listing its tools at mcp.example.com was refused (CREDENTIAL_REJECTED): 401 Unauthorized"
        );
    }

    // ------------------------------------- a key's value, in its workspace

    /// `token` stores a personal API key in the workspace `tenant`, as Zaru
    /// Web's LLM Providers form does, and answers its id.
    async fn key_in(vault: &Vault, token: &str, tenant: Option<&str>) -> String {
        let (status, body) = call(
            vault,
            Method::POST,
            "/v1/credentials/api-keys",
            Some(json!({
                "provider": "groq", "label": "Groq", "scope": "personal",
                "value": "gsk-workspace-fixture", "credential_type": "secret"
            })),
            token,
            tenant,
        )
        .await;
        assert_eq!(status, 201, "the key was not stored: {body}");
        body["id"].as_str().expect("an id").to_string()
    }

    async fn value(vault: &Vault, id: &str, token: &str, tenant: Option<&str>) -> (u16, Value) {
        call(
            vault,
            Method::POST,
            &format!("/v1/credentials/{id}/value"),
            Some(json!({"purpose": "chat-turn"})),
            token,
            tenant,
        )
        .await
    }

    #[tokio::test]
    async fn a_key_stored_in_the_team_workspace_is_read_by_its_owner_in_that_workspace() {
        let vault = vault().await;
        let ws = workspace(&vault);
        let id = key_in(&vault, "member-token", Some(&ws)).await;
        assert_eq!(row(&vault, &id).await.tenant_id, vault.team.tenant_id);
        let (status, body) = value(&vault, &id, "member-token", Some(&ws)).await;
        assert_eq!(
            status, 200,
            "the owner's key in the team workspace was not answered: {body}"
        );
        assert_eq!(body["value"], "gsk-workspace-fixture");
        assert_eq!(body["provider"], "groq");
    }

    #[tokio::test]
    async fn a_key_is_read_only_in_the_workspace_it_lives_in() {
        let vault = vault().await;
        let ws = workspace(&vault);
        let in_team = key_in(&vault, "member-token", Some(&ws)).await;
        let own = key_in(&vault, "member-token", None).await;
        for (id, tenant) in [(&in_team, None), (&own, Some(ws.as_str()))] {
            let (status, body) = value(&vault, id, "member-token", tenant).await;
            assert_eq!(
                (status, &body),
                (404, &json!({"error": "Credential binding not found"})),
                "{tenant:?}"
            );
        }
        let (status, body) = value(&vault, &own, "member-token", None).await;
        assert_eq!(
            status, 200,
            "the owner's own key in their own workspace: {body}"
        );
    }

    #[tokio::test]
    async fn another_member_of_the_workspace_never_reads_a_persons_key_there() {
        let vault = vault().await;
        let ws = workspace(&vault);
        let id = key_in(&vault, "member-token", Some(&ws)).await;
        let (status, body) = value(&vault, &id, "admin-token", Some(&ws)).await;
        assert_eq!(
            (status, &body),
            (404, &json!({"error": "Credential binding not found"}))
        );
        let (status, _) = value(&vault, &id, "outsider-token", Some(&ws)).await;
        assert_ne!(status, 200, "a person outside the team read a member's key");
    }
}

#[cfg(test)]
mod own_mcp_listing_refusal_tests {
    //! own-servers-antifragile (c), AEGIS ADR-137 R6, R7: the vault's
    //! listing of an own server (its tools, Check reach, the store and edit
    //! checks) answers the gateway's refusal with the gateway's code beside
    //! its sentence; it was answered as an unreachable gateway, 502, with
    //! no code, whatever the server said.

    use super::{own_mcp_refusal_answer, reach_refusal};
    use aegis_orchestrator_core::application::credential_service::CredentialError;
    use aegis_orchestrator_core::domain::own_mcp::OwnMcpRefusal;
    use axum::http::StatusCode;

    #[tokio::test]
    async fn a_listing_the_gateway_refused_is_answered_422_with_its_code_and_sentence() {
        let sentence = "The 'acme' server is limiting requests, retry after 30s.";
        let answer = own_mcp_refusal_answer(&OwnMcpRefusal::ListingRefused {
            sentence: sentence.to_string(),
            code: "RATE_LIMIT_EXCEEDED".to_string(),
        });
        assert_eq!(answer.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = axum::body::to_bytes(answer.into_body(), 1024 * 64)
            .await
            .expect("the body");
        let body: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
        assert_eq!(
            body,
            serde_json::json!({
                "error": "binding_reach_unknown",
                "code": "RATE_LIMIT_EXCEEDED",
                "message": sentence,
            })
        );
    }

    /// As every other route answers a change that lost to another one.
    #[tokio::test]
    async fn an_edit_that_lost_to_another_change_is_answered_409() {
        let without_app = reach_refusal(&CredentialError::KeyWithoutItsApp.into());
        assert_eq!(without_app.expect("told").status(), StatusCode::CONFLICT);
        let answer = own_mcp_refusal_answer(&OwnMcpRefusal::ChangedMeanwhile);
        assert_eq!(answer.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(answer.into_body(), 1024 * 64)
            .await
            .expect("the body");
        let body: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
        assert_eq!(body["error"], "changed_meanwhile");
    }
}

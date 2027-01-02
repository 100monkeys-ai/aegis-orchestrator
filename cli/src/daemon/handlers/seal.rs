// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! SEAL attestation, invocation, and tool listing handlers.

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::header;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::Json;

use aegis_orchestrator_core::application::attestation_service::ContextNotEntitled;
use aegis_orchestrator_core::application::ports::ContainerNotOfExecution;
use aegis_orchestrator_core::domain::iam::{IdentityKind, RealmKind, UserIdentity, ZaruTier};
use aegis_orchestrator_core::domain::repository::{ExecutionRepository, OperatorRead};
use aegis_orchestrator_core::domain::shared_kernel::ExecutionId;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::presentation::tenant_middleware::{
    consumer_team_tenant, key_workspace_tenant, session_colony_refusal, tenant_refusal,
    ColonyRefusal, TeamTenantRefusal, TenantMiddlewareState,
};

use aegis_orchestrator_core::domain::operator_escalation::OperatorEscalation;
use aegis_orchestrator_core::domain::seal_session::{
    AttestingCredential, CallerAnswer, SealOperatorEscalation, SealSessionError,
};

use crate::daemon::api_key_identity::{
    key_hash_prefix, left_workspace, lookup_from_repo, resolve_api_key, ResolvedApiKey,
};
use crate::daemon::handlers::mcp_connections::connection_unconfirmed_response;
use crate::daemon::state::AppState;
use aegis_orchestrator_core::domain::security_context::security_context::attested_context_name;

#[derive(serde::Deserialize)]
pub struct HttpAttestationRequest {
    pub agent_id: Option<String>,
    pub execution_id: Option<String>,
    pub container_id: Option<String>,
    #[serde(alias = "public_key_pem", alias = "agent_public_key")]
    pub public_key: String,
    pub security_context: Option<String>,
    pub principal_subject: Option<String>,
    // No `user_id`: the session's user is the authenticated caller's own
    // subject, never a value the body names (AEGIS ADR-035 — Updates, S1). A
    // body that still sends one is ignored.
    pub workload_id: Option<String>,
    // No `zaru_tier`: the session's tier is the verified identity's, never
    // a value the body names (AEGIS ADR-035 — Updates, the attest-authority
    // clauses). A body that still sends one is ignored.
    pub tenant_id: Option<String>,
    pub task_summary: Option<String>,
}

pub use aegis_orchestrator_core::api::rest::sealed::HttpSealEnvelope;

#[derive(serde::Deserialize, Default)]
pub(crate) struct SealToolsQuery {
    security_context: Option<String>,
}

/// Errors that may arise while resolving the canonical attestation tenant.
///
/// The handler maps these onto HTTP status codes; the variants are exposed for
/// targeted unit testing of [`resolve_attest_tenant`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AttestTenantError {
    /// No authenticated identity was available to derive a tenant from.
    Unauthenticated,
    /// The caller supplied an explicit `tenant_id` that does not match its
    /// identity, and the caller is not allowed to delegate.
    TenantMismatch { expected: String, got: String },
    /// The execution referenced by `request.execution_id` could not be
    /// loaded, or belongs to a tenant the caller does not attest in: the
    /// same answer either way, naming no tenant (DEC-83 CLAUSE-1040).
    ExecutionNotFound,
    /// `request.execution_id` is present and non-empty but is not an
    /// execution id (AEGIS ADR-035 Updates, volume 2, the Update of
    /// 2026-10-21, E1).
    InvalidExecutionId,
    /// A system operator submitted a request without specifying a target
    /// tenant or execution. Operators must always specify what they are
    /// attesting against.
    OperatorMissingTarget,
}

impl AttestTenantError {
    fn http_status(&self) -> StatusCode {
        match self {
            AttestTenantError::Unauthenticated => StatusCode::UNAUTHORIZED,
            AttestTenantError::TenantMismatch { .. } => StatusCode::FORBIDDEN,
            AttestTenantError::ExecutionNotFound => StatusCode::NOT_FOUND,
            AttestTenantError::InvalidExecutionId => StatusCode::BAD_REQUEST,
            AttestTenantError::OperatorMissingTarget => StatusCode::BAD_REQUEST,
        }
    }

    fn message(&self) -> String {
        match self {
            AttestTenantError::Unauthenticated => "unauthorized".to_string(),
            AttestTenantError::TenantMismatch { expected, got } => format!(
                "permission_denied: tenant mismatch (identity tenant: {expected}, requested: {got})"
            ),
            AttestTenantError::ExecutionNotFound => "execution_not_found".to_string(),
            AttestTenantError::InvalidExecutionId => {
                "invalid_request: invalid execution_id".to_string()
            }
            AttestTenantError::OperatorMissingTarget => {
                "bad_request: operators must specify tenant_id or execution_id".to_string()
            }
        }
    }
}

impl AttestTenantError {
    /// The refusal's stable code.
    fn code(&self) -> &'static str {
        match self {
            AttestTenantError::Unauthenticated => "unauthenticated",
            AttestTenantError::TenantMismatch { .. } => "tenant_mismatch",
            AttestTenantError::ExecutionNotFound => "execution_not_found",
            AttestTenantError::InvalidExecutionId => "invalid_execution_id",
            AttestTenantError::OperatorMissingTarget => "attest_target_missing",
        }
    }
}

impl IntoResponse for AttestTenantError {
    fn into_response(self) -> axum::response::Response {
        attest_refusal(self.http_status(), self.code(), &self.message())
    }
}

/// A refusal of `/v1/seal/attest`: its status, its sentence and its code.
/// [`refusal_completed`] adds whether the same call can succeed later.
pub(crate) fn attest_refusal(
    status: StatusCode,
    code: &str,
    sentence: &str,
) -> axum::response::Response {
    (
        status,
        Json(serde_json::json!({ "error": sentence, "code": code })),
    )
        .into_response()
}

/// Whether an attestation refused with `code` can succeed when the same call
/// is sent again with nothing changed (AEGIS ADR-173, Update
/// `retryable-2026-12-23`, X1 and X2). Any other code answers false.
fn attest_retryable(code: &str) -> bool {
    matches!(
        code,
        "connection_unconfirmed" | "binding_unavailable" | "session_not_recorded"
    )
}

/// `/v1/seal/attest`'s answer `response`, a refusal completed with its
/// `code` and `retryable` (AEGIS ADR-173, Update `retryable-2026-12-23`,
/// X1). The refusals of the parts this route shares with others name
/// themselves as `error`, or as `error.code` in ADR-035's shape; that word
/// is their code. Status, headers and every other field stay as they were.
async fn refusal_completed(response: axum::response::Response) -> axum::response::Response {
    use serde_json::Value;
    if response.status().is_success() {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::warn!(target: "aegis::seal::attest", error = %e, "a refusal's body could not be read");
            return parts.status.into_response();
        }
    };
    let Ok(mut answer) = serde_json::from_slice::<serde_json::Map<String, Value>>(&bytes) else {
        return axum::response::Response::from_parts(parts, axum::body::Body::from(bytes));
    };
    let named = |value: Option<&Value>| value.and_then(Value::as_str).map(str::to_string);
    let error = answer.get("error");
    let code = named(answer.get("code"))
        .or_else(|| named(error))
        .or_else(|| named(error.and_then(|error| error.get("code"))))
        .unwrap_or_else(|| "attestation_failed".to_string());
    answer.insert("retryable".to_string(), attest_retryable(&code).into());
    answer.insert("code".to_string(), code.into());
    parts.headers.remove(header::CONTENT_LENGTH);
    let body = axum::body::Body::from(Value::Object(answer).to_string());
    axum::response::Response::from_parts(parts, body)
}

/// True if the identity is allowed to delegate to an arbitrary tenant
/// (system operators and service accounts per ADR-100).
fn may_delegate(identity: &UserIdentity) -> bool {
    matches!(
        identity.identity_kind,
        IdentityKind::Operator { .. } | IdentityKind::ServiceAccount { .. }
    )
}

/// Derive the canonical tenant from an authenticated identity's claims.
///
/// Mirrors `derive_tenant_id` (in `aegis_orchestrator_core::domain::iam::delegation`)
/// but is local to this handler so we can reason about it deterministically. `ConsumerUser`
/// carries its per-user tenant directly per ADR-097; `TenantUser` resolves
/// from the realm slug; `Operator` and `ServiceAccount` resolve to
/// `TenantId::system()` (and only honor explicit overrides via the
/// delegation gate below).
fn identity_tenant(identity: &UserIdentity) -> TenantId {
    match &identity.identity_kind {
        IdentityKind::ConsumerUser { tenant_id, .. } => tenant_id.clone(),
        IdentityKind::TenantUser { tenant_slug } => {
            // Fail closed: an unparseable tenant slug on an authenticated
            // TenantUser indicates a misconfigured realm. Returning
            // TenantId::system() is harmless here because `may_delegate`
            // is false for this kind, so the mismatch path will reject
            // any attempt to attest against a different tenant.
            TenantId::from_realm_slug(tenant_slug).unwrap_or_else(|_| TenantId::system())
        }
        IdentityKind::Operator { .. } | IdentityKind::ServiceAccount { .. } => TenantId::system(),
        IdentityKind::Workload { tenant_id, .. } => tenant_id.clone(),
    }
}

/// How `/v1/seal/attest` reads a body's `execution_id` (DEC-83 CLAUSE-1040:
/// an unscoped lookup never takes an id from a request).
#[derive(Debug)]
pub(crate) enum ExecutionLookup {
    /// In this tenant only: another tenant's execution is not found.
    InTenant(TenantId),
    /// An operator's read in whatever tenant holds it, through the audited
    /// operator lookup (`find_by_id_for_operator`, AEGIS DEC-83 c7, ITEM-219).
    Operator(OperatorRead),
    /// No read: the execution is answered as not found.
    Refused,
}

/// The read [`attest_seal_handler`] makes of a body's `execution_id`:
/// - an escalated key, in its home tenant (AEGIS ADR-129 D7, the escalation
///   changes the role, not the person's reach);
/// - an operator identity, through the audited operator lookup (ADR-097);
/// - a service account, in the tenant it delegates to (ADR-100):
///   `delegation`, the `X-Tenant-Id` header, else the body's `tenant_id`; its
///   own tenant (`system`) with none; nothing when it names no tenant slug;
/// - any other identity, in `acting` (the team the request switched to) or
///   its own tenant, whatever the request names;
/// - no caller, nothing (it is refused before any read).
pub(crate) fn execution_lookup(
    caller: Option<&AttestCaller>,
    acting: Option<&TenantId>,
    delegation: Option<&str>,
) -> ExecutionLookup {
    let Some(caller) = caller else {
        return ExecutionLookup::Refused;
    };
    if let Some((_, home_tenant)) = &caller.escalation {
        return match TenantId::from_realm_slug(home_tenant) {
            Ok(home) => ExecutionLookup::InTenant(home),
            Err(_) => ExecutionLookup::Refused,
        };
    }
    if let Some(operator) = OperatorRead::of_identity(Some(&caller.identity)) {
        return ExecutionLookup::Operator(operator);
    }
    if let IdentityKind::ServiceAccount { .. } = caller.identity.identity_kind {
        return match delegation.filter(|slug| !slug.is_empty()) {
            Some(slug) => match TenantId::from_realm_slug(slug) {
                Ok(delegated) => ExecutionLookup::InTenant(delegated),
                Err(_) => ExecutionLookup::Refused,
            },
            None => ExecutionLookup::InTenant(TenantId::system()),
        };
    }
    ExecutionLookup::InTenant(
        acting
            .cloned()
            .unwrap_or_else(|| identity_tenant(&caller.identity)),
    )
}

/// The tenant of execution `id` as `lookup` reads it; `Err` when it is not
/// found there, or the read fails, or there is no read.
pub(crate) async fn execution_tenant(
    executions: &dyn ExecutionRepository,
    lookup: &ExecutionLookup,
    id: ExecutionId,
) -> Result<TenantId, ()> {
    let read = match lookup {
        ExecutionLookup::InTenant(tenant) => executions.find_by_id_for_tenant(tenant, id).await,
        ExecutionLookup::Operator(operator) => {
            executions.find_by_id_for_operator(operator, id).await
        }
        ExecutionLookup::Refused => return Err(()),
    };
    match read {
        Ok(Some(execution)) => Ok(execution.tenant_id),
        _ => Err(()),
    }
}

/// Resolve the canonical [`TenantId`] for an attestation request given the
/// authenticated caller identity. This is the post-fix replacement for the
/// pre-`397ef55` `TenantId::consumer()` fallback that caused the cross-tenant
/// leak in `aegis.task.list`.
///
/// # Resolution rules
///
/// The caller's canonical tenant is `acting` when the request switched to a
/// team tenant ([`attest_team_tenant`], ADR-111), else the identity's own.
///
/// 1. No identity → [`AttestTenantError::Unauthenticated`] (fail closed).
/// 2. `request.execution_id` present and non-empty (an empty string is read
///    as absent):
///    - Not an execution id → [`AttestTenantError::InvalidExecutionId`],
///      never a fall-through to the branches below.
///    - Load the execution; verify its tenant matches the identity's tenant
///      OR the caller may delegate (operator / service account).
///    - Mismatch, or lookup failure → [`AttestTenantError::ExecutionNotFound`]:
///      another tenant's execution is answered as an unknown one, so the
///      answer tells neither that it exists nor whose it is (DEC-83
///      CLAUSE-1040). Which tenants differed goes only to the log.
/// 3. `request.tenant_id` present:
///    - If caller may delegate → honor the explicit slug.
///    - Otherwise → must equal identity's canonical tenant; mismatch is
///      tolerated-but-warned (deploy-order safety) when the caller is a
///      consumer/tenant user supplying their own tenant. Any *other*
///      mismatch is a [`AttestTenantError::TenantMismatch`].
/// 4. Neither set:
///    - Operators must specify a target → [`AttestTenantError::OperatorMissingTarget`].
///    - All other identities → identity's canonical tenant.
pub(crate) async fn resolve_attest_tenant<F, Fut>(
    lookup_execution_tenant: F,
    identity: Option<&UserIdentity>,
    acting: Option<&TenantId>,
    request: &HttpAttestationRequest,
) -> Result<TenantId, AttestTenantError>
where
    F: FnOnce(ExecutionId) -> Fut,
    Fut: std::future::Future<Output = Result<TenantId, ()>>,
{
    let identity = match identity {
        Some(i) => i,
        None => {
            tracing::warn!(
                target: "aegis::seal::attest",
                variant = "Unauthenticated",
                "tenant resolution rejected: no authenticated identity"
            );
            return Err(AttestTenantError::Unauthenticated);
        }
    };
    let canonical = acting.cloned().unwrap_or_else(|| identity_tenant(identity));
    let delegating = may_delegate(identity);

    // (2) execution_id branch — verify the execution's tenant matches. A
    // named execution id that does not parse is refused here, never read as
    // absent (ADR-035 Updates, volume 2, the Update of 2026-10-21, E1).
    if let Some(named) = request.execution_id.as_deref().filter(|s| !s.is_empty()) {
        let exec_id = ExecutionId::from_string(named).map_err(|_| {
            tracing::warn!(
                target: "aegis::seal::attest",
                variant = "InvalidExecutionId",
                branch = "execution_id",
                identity_tenant = %canonical.as_str(),
                "tenant resolution rejected: execution_id is not an execution id"
            );
            AttestTenantError::InvalidExecutionId
        })?;
        tracing::info!(
            target: "aegis::seal::attest",
            branch = "execution_id",
            identity_tenant = %canonical.as_str(),
            delegating,
            "resolving tenant from execution_id"
        );
        let exec_tenant = match lookup_execution_tenant(exec_id).await {
            Ok(t) => t,
            Err(_) => {
                tracing::warn!(
                    target: "aegis::seal::attest",
                    variant = "ExecutionNotFound",
                    "tenant resolution rejected: execution lookup failed"
                );
                return Err(AttestTenantError::ExecutionNotFound);
            }
        };
        if exec_tenant == canonical || delegating {
            return Ok(exec_tenant);
        }
        tracing::warn!(
            target: "aegis::seal::attest",
            variant = "ExecutionNotFound",
            branch = "execution_id",
            identity_tenant = %canonical.as_str(),
            execution_tenant = %exec_tenant.as_str(),
            identity_sub = %identity.sub,
            "tenant resolution rejected: execution belongs to a different tenant and caller cannot delegate; answered as not found"
        );
        return Err(AttestTenantError::ExecutionNotFound);
    }

    // (3) explicit tenant_id branch.
    if let Some(explicit_slug) = request.tenant_id.as_deref().filter(|s| !s.is_empty()) {
        tracing::info!(
            target: "aegis::seal::attest",
            branch = "explicit_tenant_id",
            identity_tenant = %canonical.as_str(),
            requested_tenant = %explicit_slug,
            delegating,
            "resolving tenant from explicit tenant_id"
        );
        let explicit = match TenantId::from_realm_slug(explicit_slug) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(
                    target: "aegis::seal::attest",
                    variant = "TenantMismatch",
                    branch = "explicit_tenant_id",
                    identity_tenant = %canonical.as_str(),
                    requested_tenant = %explicit_slug,
                    error = %e,
                    "tenant resolution rejected: explicit tenant_id is not a valid realm slug"
                );
                return Err(AttestTenantError::TenantMismatch {
                    expected: canonical.as_str().to_string(),
                    got: explicit_slug.to_string(),
                });
            }
        };
        if delegating {
            return Ok(explicit);
        }
        if explicit == canonical {
            return Ok(canonical);
        }
        // Tolerate-but-ignore for non-delegating callers (deploy-order
        // safety per the migration plan): the body field is going away on
        // the MCP server side; we log a warning and use the JWT-derived
        // tenant instead of rejecting outright. The real defense against
        // LLM-supplied tenant args lives in `enforce_tenant_arg` on the
        // SEAL tool-call path, not here.
        tracing::warn!(
            target: "aegis::seal::attest",
            identity_tenant = %canonical.as_str(),
            requested_tenant = %explicit_slug,
            identity_sub = %identity.sub,
            "ignoring body-supplied tenant_id from non-delegating caller; using JWT-derived tenant"
        );
        return Ok(canonical);
    }

    // (4) neither set.
    if matches!(identity.identity_kind, IdentityKind::Operator { .. }) {
        tracing::warn!(
            target: "aegis::seal::attest",
            variant = "OperatorMissingTarget",
            identity_sub = %identity.sub,
            "tenant resolution rejected: operator must specify tenant_id or execution_id"
        );
        return Err(AttestTenantError::OperatorMissingTarget);
    }
    tracing::info!(
        target: "aegis::seal::attest",
        branch = "canonical",
        identity_tenant = %canonical.as_str(),
        "resolved tenant from identity canonical claim"
    );
    Ok(canonical)
}

/// Authenticate the caller of `/v1/seal/attest` from the `Authorization`
/// header. Accepts both JWTs (validated against the configured IAM
/// service) and `aegis_*` API keys (validated against `api_key_repo`).
///
/// Refuses [`AttestAuthRefusal::Unauthenticated`] if the header is
/// missing/malformed or if validation fails — the handler maps this to
/// `AttestTenantError::Unauthenticated` — and
/// [`AttestAuthRefusal::WorkspaceNotChosen`] for a connection whose person
/// has chosen no workspace for it yet (Zaru ADR-0088, Update of 2026-12-22).
///
/// With a person's own token comes the client they signed in with
/// ([`sign_in_client`]); with any other credential, none. Last come the
/// scopes stored for an `aegis_*` key (AEGIS DEC-93 clause 7), and `None`
/// for any other credential.
async fn authenticate_attest_request(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<
    (
        AttestCaller,
        AttestingCredential,
        Option<String>,
        Option<Vec<String>>,
    ),
    AttestAuthRefusal,
> {
    let raw_header = match headers.get("authorization").and_then(|v| v.to_str().ok()) {
        Some(v) => v,
        None => {
            tracing::warn!(
                target: "aegis::seal::attest",
                "no Authorization header on attestation request"
            );
            return Err(AttestAuthRefusal::Unauthenticated);
        }
    };
    let raw = match raw_header.strip_prefix("Bearer ") {
        Some(s) => s.trim(),
        None => {
            tracing::warn!(
                target: "aegis::seal::attest",
                "Authorization header lacks Bearer prefix"
            );
            return Err(AttestAuthRefusal::Unauthenticated);
        }
    };
    if raw.is_empty() {
        tracing::warn!(
            target: "aegis::seal::attest",
            "Authorization Bearer value empty"
        );
        return Err(AttestAuthRefusal::Unauthenticated);
    }
    if raw.starts_with("aegis_") {
        tracing::info!(
            target: "aegis::seal::attest",
            auth_method = "api_key",
            key_prefix = %key_hash_prefix(raw),
            "attempting API key validation"
        );
        let resolved = resolve_api_key(
            lookup_from_repo(
                state.api_key_repo.as_ref(),
                state.operator_escalations.as_ref(),
                state.person_tiers.as_ref(),
            )
            .as_deref(),
            raw,
        )
        .await
        .ok_or(AttestAuthRefusal::Unauthenticated)?;
        let credential = key_credential(&resolved);
        return Ok((
            AttestCaller {
                identity: resolved.identity,
                escalation: resolved
                    .escalation
                    .map(|escalation| (escalation, resolved.home_tenant)),
                key_workspace: resolved.workspace,
            },
            credential,
            None,
            Some(resolved.scopes),
        ));
    }
    tracing::info!(
        target: "aegis::seal::attest",
        auth_method = "jwt",
        "attempting JWT validation"
    );
    let iam = match state.iam_service.as_ref() {
        Some(i) => i,
        None => {
            tracing::warn!(
                target: "aegis::seal::attest",
                "iam_service not configured; cannot validate JWT"
            );
            return Err(AttestAuthRefusal::Unauthenticated);
        }
    };
    let mut validated = match iam.validate_token(raw).await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                target: "aegis::seal::attest",
                error = %e,
                "JWT validation failed"
            );
            return Err(AttestAuthRefusal::Unauthenticated);
        }
    };
    // The person's tier, not the token's claim (AEGIS ADR-081, Update of
    // 2026-12-12).
    if let Some(tiers) = state.person_tiers.as_deref() {
        if let Err(e) = aegis_orchestrator_core::application::person_tier::hold_to_person_tier(
            tiers,
            &mut validated.identity,
        )
        .await
        {
            tracing::warn!(
                target: "aegis::seal::attest",
                error = %e,
                "the caller's tier could not be read; refusing the attestation"
            );
            return Err(AttestAuthRefusal::Unauthenticated);
        }
    }
    tracing::info!(
        target: "aegis::seal::attest",
        sub_prefix = %validated.identity.sub.chars().take(8).collect::<String>(),
        realm = %validated.identity.realm_slug,
        "JWT validated successfully"
    );
    match connection_attest(
        state.mcp_connections.as_deref(),
        state
            .keycloak_admin
            .as_deref()
            .map(|k| k as &dyn crate::daemon::handlers::mcp_connections::ConnectionKeycloak),
        &validated.identity,
        &validated.raw_claims,
    )
    .await
    {
        ConnectionAttest::NotAConnection => {}
        ConnectionAttest::Refused => return Err(AttestAuthRefusal::Unauthenticated),
        ConnectionAttest::Unconfirmed => return Err(AttestAuthRefusal::Unconfirmed),
        ConnectionAttest::Pending(sentence) => {
            return Err(AttestAuthRefusal::WorkspaceNotChosen(sentence))
        }
        ConnectionAttest::Caller(caller, credential) => {
            return Ok((*caller, credential, None, None))
        }
    }
    let client = sign_in_client(&validated.raw_claims);
    Ok((
        AttestCaller {
            identity: validated.identity,
            escalation: None,
            key_workspace: None,
        },
        AttestingCredential::Interactive,
        client,
        None,
    ))
}

/// The client a person signed in with: their verified token's `azp`. `None`
/// for a token that names none.
pub(crate) fn sign_in_client(claims: &serde_json::Value) -> Option<String> {
    claims.get("azp")?.as_str().map(str::to_string)
}

/// What a validated JWT attests as when it may be an MCP connection's
/// (Zaru ADR-0088 O6).
pub(crate) enum ConnectionAttest {
    /// Not a connection's token: the person's own session.
    NotAConnection,
    /// A connection's token that may not attest: revoked in Zaru after it
    /// was issued, on a session Keycloak does not hold, or no store to
    /// resolve it in.
    Refused,
    /// A connection's token whose connection has no workspace chosen yet:
    /// refused with the sentence naming the client, attesting nothing (Zaru
    /// ADR-0088, Update of 2026-12-22).
    Pending(String),
    /// A connection's token that Keycloak did not confirm: neither attested
    /// nor refused, to be tried again.
    Unconfirmed,
    /// A connection's token: the session acts in the connection's
    /// workspace, as an API key's does, with its profile. Boxed: the
    /// caller is far larger than the other variants.
    Caller(Box<AttestCaller>, AttestingCredential),
}

/// Resolve a validated JWT's connection, as `/v1/mcp-connections/resolve`
/// does, for `/v1/seal/attest` and `/v1/seal/tools`.
pub(crate) async fn connection_attest(
    store: Option<&dyn crate::daemon::handlers::mcp_connections::McpConnectionStore>,
    keycloak: Option<&dyn crate::daemon::handlers::mcp_connections::ConnectionKeycloak>,
    identity: &UserIdentity,
    claims: &serde_json::Value,
) -> ConnectionAttest {
    use crate::daemon::handlers::mcp_connections::{
        connection_for_call, pending_sentence, ConnectionCaller, ConnectionLookup,
    };
    let Some(caller) = ConnectionCaller::from_claims(identity, claims) else {
        // An aegis-cli sign-in revoked in Zaru attests nothing from the
        // revoke on (security-audits/018).
        if let Some(store) = store {
            match crate::daemon::handlers::mcp_connections::cli_session_revoked(store, claims).await
            {
                Ok(false) => {}
                Ok(true) => return ConnectionAttest::Refused,
                Err(e) => {
                    tracing::warn!(target: "aegis::seal::attest", error = %e, "a CLI sign-in's revocation could not be read");
                    return ConnectionAttest::Refused;
                }
            }
        }
        return ConnectionAttest::NotAConnection;
    };
    let Some(store) = store else {
        tracing::warn!(
            target: "aegis::seal::attest",
            "a connection token cannot attest: no connection store"
        );
        return ConnectionAttest::Refused;
    };
    match connection_for_call(store, keycloak, &caller).await {
        Ok(ConnectionLookup::Active(row)) => {
            if let Err(e) = store.touch(row.id).await {
                tracing::warn!(error = %e, "a connection's last use could not be noted");
            }
            ConnectionAttest::Caller(
                Box::new(AttestCaller {
                    identity: identity.clone(),
                    escalation: None,
                    // An active connection holds the workspace its person
                    // chose.
                    key_workspace: row.workspace_tenant_id,
                }),
                AttestingCredential::ApiKey {
                    profile: row.profile_id,
                },
            )
        }
        Ok(ConnectionLookup::Pending(row)) => {
            if let Err(e) = store.touch(row.id).await {
                tracing::warn!(error = %e, "a connection's last use could not be noted");
            }
            ConnectionAttest::Pending(pending_sentence(&row.client_name))
        }
        Ok(
            ConnectionLookup::Revoked
            | ConnectionLookup::SessionNotHeld
            | ConnectionLookup::NotAMember,
        ) => ConnectionAttest::Refused,
        Ok(ConnectionLookup::Unconfirmed) => ConnectionAttest::Unconfirmed,
        Err(e) => {
            tracing::warn!(target: "aegis::seal::attest", error = %e, "a connection could not be resolved");
            ConnectionAttest::Refused
        }
    }
}

/// Why `/v1/seal/attest` or `/v1/seal/tools` authenticated no caller.
pub(crate) enum AttestAuthRefusal {
    /// No credential, or one that does not verify or may not attest.
    Unauthenticated,
    /// A connection with no workspace chosen yet: the sentence naming its
    /// client (Zaru ADR-0088, Update of 2026-12-22).
    WorkspaceNotChosen(String),
    /// A connection that Keycloak did not confirm: to be tried again.
    Unconfirmed,
}

/// The answer to a call through a connection with no workspace chosen yet
/// (Zaru ADR-0088, Update of 2026-12-22): 403 with the sentence naming the
/// client. Nothing is attested, and nothing acts in the person's own
/// workspace.
pub(crate) fn workspace_not_chosen_response(sentence: &str) -> axum::response::Response {
    (
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({
            "error": "connection_workspace_not_chosen",
            "message": sentence,
        })),
    )
        .into_response()
}

/// `/v1/seal/attest`'s answer: the session, and the tenant it acts in, so
/// every attest names where its calls will act (SEAT-1's ruling on Zaru
/// ITEM-1306, 2026-12-22).
pub(crate) fn attest_answer(
    status: impl serde::Serialize,
    security_token: impl serde::Serialize,
    expires_at: impl serde::Serialize,
    session_id: impl serde::Serialize,
    tenant: &str,
) -> serde_json::Value {
    serde_json::json!({
        "status": status,
        "security_token": security_token,
        "expires_at": expires_at,
        "session_id": session_id,
        "tenant": tenant,
    })
}

/// The credential an `aegis_*` key attests a session as (Zaru ADR-0071
/// D1 (c), D3): an API key carrying the profile stored for it, or none.
pub(crate) fn key_credential(resolved: &ResolvedApiKey) -> AttestingCredential {
    AttestingCredential::ApiKey {
        profile: resolved.profile_id,
    }
}

/// The authenticated caller of `/v1/seal/attest`: its identity and, for an
/// `aegis_*` key holding an active operator escalation, the escalation with
/// the key's home tenant (AEGIS ADR-129 D14; the Update's U1).
pub(crate) struct AttestCaller {
    pub(crate) identity: UserIdentity,
    pub(crate) escalation: Option<(OperatorEscalation, String)>,
    /// For an `aegis_*` key with no stored role, the workspace stored for it:
    /// the session acts there and nowhere else (AEGIS ADR-111's entry of
    /// 2026-12-07), but under an escalation in the key's home tenant, and the
    /// session then knows what it left (ADR-129 — Updates, Y1 and Y3).
    pub(crate) key_workspace: Option<String>,
}

/// What a session is attested as: its tenant, realm and user, and the
/// escalation it is bound to.
#[derive(Debug, PartialEq)]
pub(crate) struct AttestBinding {
    pub(crate) tenant_id: TenantId,
    pub(crate) realm: RealmKind,
    pub(crate) user_id: Option<String>,
    /// The tier of the verified identity: a consumer's person's tier (AEGIS
    /// ADR-081, Update of 2026-12-12), whatever credential it attested
    /// with; none for any other identity, an escalated key included. The body's
    /// `zaru_tier` is never read (AEGIS ADR-035 — Updates, the
    /// attest-authority clauses).
    pub(crate) zaru_tier: Option<ZaruTier>,
    pub(crate) escalation: Option<SealOperatorEscalation>,
    /// The identity kind of the authenticated caller, recorded on the session
    /// (AEGIS security-audits/014 §5, B's caveat): the verified identity's,
    /// never a value the body names.
    pub(crate) caller_identity_kind: Option<IdentityKind>,
}

/// The team tenant a consumer's or tenant user's request acts in when it
/// names one in `X-Tenant-Id` (AEGIS ADR-111; Zaru ADR-0085 W3): the tenant
/// middleware's own decision, [`consumer_team_tenant`], since this route and
/// `/v1/seal/tools` are exempt from that middleware. An Active member of the
/// team acts in its tenant and the switch is audited; any other value, and a
/// suspended colony, is refused as the middleware refuses it (the same
/// status and body), never attested in the caller's own tenant. `Ok(None)`
/// with no header, no authenticated caller (refused later), a key holding an
/// operator escalation (bound to its home tenant, ADR-129 D14), or a service
/// account or operator (who name a tenant in the body, ADR-100).
pub(crate) async fn attest_team_tenant(
    switch: &TenantMiddlewareState,
    caller: Option<&AttestCaller>,
    method: &axum::http::Method,
    path: &str,
    headers: &HeaderMap,
) -> Result<Option<TenantId>, TeamTenantRefusal> {
    let Some(caller) = caller.filter(|caller| caller.escalation.is_none()) else {
        return Ok(None);
    };
    let requested = headers.get("x-tenant-id").and_then(|v| v.to_str().ok());
    if let Some(workspace) = caller.key_workspace.as_deref() {
        return key_workspace_tenant(
            switch,
            &caller.identity,
            &identity_tenant(&caller.identity),
            workspace,
            requested,
            method,
            path,
        )
        .await
        .map_err(TeamTenantRefusal::Key);
    }
    let Some(requested) = requested else {
        return Ok(None);
    };
    match caller.identity.identity_kind {
        IdentityKind::ConsumerUser { .. } | IdentityKind::TenantUser { .. } => {
            consumer_team_tenant(
                switch,
                &caller.identity,
                &identity_tenant(&caller.identity),
                requested,
                method,
                path,
            )
            .await
            .map(Some)
        }
        IdentityKind::Operator { .. }
        | IdentityKind::ServiceAccount { .. }
        | IdentityKind::Workload { .. } => Ok(None),
    }
}

/// Resolve what the session is attested as (AEGIS ADR-129 D14). An escalated
/// key attests on its home tenant, as its consumer `sub`, in the system realm
/// (so `aegis-system-operator` is admitted by the context ownership check),
/// bound to the escalation, whatever the body names. Every other caller
/// resolves as [`resolve_attest_tenant`] says, in `acting` (the team tenant
/// [`attest_team_tenant`] switched to) or its own tenant, in its own realm: a key with
/// no stored role and no escalation stays a consumer and is refused the
/// operator context; a role-bearing key is unchanged (D15).
///
/// The session's user is the authenticated caller's own subject, for every
/// caller (AEGIS ADR-035 — Updates, S1): the escalation's `consumer_sub`,
/// which equals the key's `user_id` (ADR-129 D10), or the identity's `sub`.
/// The body never names it.
///
/// `lookup_execution_tenant` reads the body's `execution_id`; the route
/// reads it as [`execution_lookup`] says.
pub(crate) async fn attest_binding<F, Fut>(
    lookup_execution_tenant: F,
    caller: Option<&AttestCaller>,
    acting: Option<&TenantId>,
    request: &HttpAttestationRequest,
) -> Result<AttestBinding, AttestTenantError>
where
    F: FnOnce(ExecutionId) -> Fut,
    Fut: std::future::Future<Output = Result<TenantId, ()>>,
{
    if let Some(AttestCaller {
        escalation: Some((escalation, home_tenant)),
        key_workspace,
        ..
    }) = caller
    {
        let tenant_id = TenantId::from_realm_slug(home_tenant).map_err(|_| {
            tracing::warn!(
                target: "aegis::seal::attest",
                stored_tenant_id = %home_tenant,
                "escalated key's home tenant is not a valid realm slug"
            );
            AttestTenantError::Unauthenticated
        })?;
        // AEGIS ADR-129 D7: the escalation changes the role, not the
        // person's reach. An execution the body names is the session's only
        // when it is in the home tenant the session is pinned to; any other
        // is answered as an unknown one (DEC-83 CLAUSE-1040).
        if let Some(named) = request.execution_id.as_deref().filter(|s| !s.is_empty()) {
            let exec_id = ExecutionId::from_string(named)
                .map_err(|_| AttestTenantError::InvalidExecutionId)?;
            match lookup_execution_tenant(exec_id).await {
                Ok(exec_tenant) if exec_tenant == tenant_id => {}
                _ => {
                    tracing::warn!(
                        target: "aegis::seal::attest",
                        variant = "ExecutionNotFound",
                        branch = "escalation",
                        home_tenant = %tenant_id.as_str(),
                        "escalated attestation rejected: the named execution is not in the key's home tenant"
                    );
                    return Err(AttestTenantError::ExecutionNotFound);
                }
            }
        }
        return Ok(AttestBinding {
            tenant_id,
            realm: RealmKind::System,
            user_id: Some(escalation.consumer_sub.clone()),
            zaru_tier: None,
            escalation: Some(SealOperatorEscalation {
                escalation_id: escalation.id,
                aegis_role: escalation.aegis_role.clone(),
                left_workspace: left_workspace(key_workspace.as_deref(), home_tenant)
                    .map(str::to_string),
            }),
            // No kind: the key's identity is an operator only for as long
            // as its escalation, which the session carries and re-checks on
            // every call (D19). Recording it would outlive the escalation.
            caller_identity_kind: None,
        });
    }
    let identity = caller.map(|c| &c.identity);
    let tenant_id =
        resolve_attest_tenant(lookup_execution_tenant, identity, acting, request).await?;
    // `resolve_attest_tenant` refuses a caller with no identity, so one is
    // present here.
    let identity = identity.ok_or(AttestTenantError::Unauthenticated)?;
    Ok(AttestBinding {
        tenant_id,
        realm: identity.realm_kind(),
        user_id: Some(identity.sub.clone()),
        zaru_tier: match &identity.identity_kind {
            IdentityKind::ConsumerUser { zaru_tier, .. } => Some(zaru_tier.clone()),
            _ => None,
        },
        escalation: None,
        caller_identity_kind: Some(identity.identity_kind.clone()),
    })
}

/// Whether `binding` is an operator's, or a key's under an operator
/// escalation: operators open a suspended tenant or team again, so neither
/// suspension refuses them.
fn is_operators(binding: &AttestBinding) -> bool {
    binding.escalation.is_some()
        || matches!(
            binding.caller_identity_kind,
            Some(IdentityKind::Operator { .. })
        )
}

/// The refusal of a session in a tenant that an operator suspended (AEGIS
/// ADR-073 §6), as the tenant middleware answers it, since the SEAL routes
/// are exempt from it. `None` for an active tenant, and for an operator and
/// a key under an operator escalation, who open a tenant again.
pub(crate) async fn suspended_tenant_refusal(
    tenants: &TenantMiddlewareState,
    binding: &AttestBinding,
) -> Option<axum::response::Response> {
    if is_operators(binding) {
        return None;
    }
    tenant_refusal(tenants, &binding.tenant_id)
        .await
        .map(IntoResponse::into_response)
}

/// Why no session is attested as `binding` now (ADR-111): the tenant it
/// would act in is a team colony that is suspended, or one whose status
/// cannot be read. Asked of every caller, with or without a switch into the
/// team: a member who named it, a user of the team's own realm, a key
/// stored in it, and a service account. Answered as the suspension gate
/// answers a request. An operator, and a key bound to an operator
/// escalation, are not asked.
pub(crate) async fn attest_colony_refusal(
    switch: &TenantMiddlewareState,
    binding: &AttestBinding,
) -> Option<ColonyRefusal> {
    if is_operators(binding) {
        return None;
    }
    session_colony_refusal(switch, &binding.tenant_id).await
}

/// The attestation service's request for one call of `/v1/seal/attest`:
/// the body's key, workload and requested context, and what the session is
/// attested as from the binding. The tier is the binding's, the verified
/// identity's: the body's `zaru_tier` is not read, so neither the context the
/// service admits nor the tier the session's rate limits follow is a value
/// the caller wrote.
pub(crate) fn attestation_request(
    request: &HttpAttestationRequest,
    binding: &AttestBinding,
) -> aegis_orchestrator_core::infrastructure::seal::attestation::AttestationRequest {
    aegis_orchestrator_core::infrastructure::seal::attestation::AttestationRequest {
        workload: None,
        agent_id: request.agent_id.clone(),
        execution_id: request.execution_id.clone(),
        container_id: request.container_id.clone(),
        public_key_pem: request.public_key.clone(),
        security_context: request.security_context.clone(),
        principal_subject: request.principal_subject.clone(),
        user_id: binding.user_id.clone(),
        caller_identity_kind: binding.caller_identity_kind.clone(),
        workload_id: request.workload_id.clone(),
        zaru_tier: binding
            .zaru_tier
            .as_ref()
            .map(|tier| tier.to_claim_str().to_string()),
        tenant_id: binding.tenant_id.clone(),
        realm: binding.realm.clone(),
        task_summary: request.task_summary.clone(),
        // Until the route names the credential it authenticated
        // ([`attested_request`]): an API key with no profile, which reaches
        // no connection.
        attested_by: AttestingCredential::ApiKey { profile: None },
        sign_in_client: None,
        // Set by the route from the key it authenticated.
        key_scopes: None,
    }
}

/// [`attestation_request`], attested by `credential`: the one the route
/// authenticated (Zaru ADR-0071 D1 (c)), which the attestation service
/// records on the session with the client the person signed in with.
pub(crate) fn attested_request(
    request: &HttpAttestationRequest,
    binding: &AttestBinding,
    credential: AttestingCredential,
    client: Option<String>,
) -> aegis_orchestrator_core::infrastructure::seal::attestation::AttestationRequest {
    let mut sent = attestation_request(request, binding);
    sent.attested_by = credential;
    sent.sign_in_client = client;
    sent
}

pub(crate) async fn attest_seal_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<HttpAttestationRequest>,
) -> impl IntoResponse {
    refusal_completed(attest_session(state, headers, request).await).await
}

/// [`attest_seal_handler`]'s answer, before a refusal is completed.
async fn attest_session(
    state: Arc<AppState>,
    headers: HeaderMap,
    request: HttpAttestationRequest,
) -> axum::response::Response {
    tracing::info!(
        target: "aegis::seal::attest",
        has_explicit_tenant_id = request.tenant_id.is_some(),
        has_execution_id = request.execution_id.is_some(),
        has_authorization_header = headers.get("authorization").is_some(),
        "attestation request received"
    );

    // AEGIS ADR-164 W6: a machine token attests its workload's session, and
    // nothing else; every other credential goes on as before.
    if let Some(token) = machine_bearer(&headers) {
        return attest_workload(&state, token, &request).await;
    }

    // Authenticate the caller. /v1/seal/attest is exempt from the global
    // `iam_auth_middleware` because the orchestrator must accept BOTH
    // JWTs (Zaru consumer flow) and `aegis_*` API keys (SDK flow). The
    // global middleware only knows JWTs, so we authenticate in-handler
    // and derive a `UserIdentity` from whichever credential was supplied.
    let (caller, credential, client, key_scopes) =
        match authenticate_attest_request(&state, &headers).await {
            Ok((caller, credential, client, key_scopes)) => {
                (Some(caller), credential, client, key_scopes)
            }
            // Zaru ADR-0088, Update of 2026-12-22: a connection with no
            // workspace chosen attests nothing, anywhere.
            Err(AttestAuthRefusal::WorkspaceNotChosen(sentence)) => {
                return workspace_not_chosen_response(&sentence)
            }
            Err(AttestAuthRefusal::Unconfirmed) => return connection_unconfirmed_response(),
            Err(AttestAuthRefusal::Unauthenticated) => (
                None,
                AttestingCredential::ApiKey { profile: None },
                None,
                None,
            ),
        };

    let acting = match attest_team_tenant(
        &state.tenant_middleware_state(),
        caller.as_ref(),
        &axum::http::Method::POST,
        "/v1/seal/attest",
        &headers,
    )
    .await
    {
        Ok(acting) => acting,
        Err(refusal) => return refusal.into_response(),
    };

    // DEC-83 CLAUSE-1040: the body's execution id is read in the caller's
    // own tenant, an operator's through the audited operator lookup; never
    // unscoped.
    let delegation = headers
        .get(crate::daemon::handlers::TENANT_DELEGATION_HEADER)
        .and_then(|v| v.to_str().ok())
        .or(request.tenant_id.as_deref());
    let read = execution_lookup(caller.as_ref(), acting.as_ref(), delegation);
    let lookup = |exec_id: ExecutionId| {
        let executions = state.execution_repo.clone();
        async move { execution_tenant(executions.as_ref(), &read, exec_id).await }
    };
    let binding = match attest_binding(lookup, caller.as_ref(), acting.as_ref(), &request).await {
        Ok(b) => b,
        Err(refusal) => return refusal.into_response(),
    };
    if let Some(refused) =
        suspended_tenant_refusal(&state.tenant_middleware_state(), &binding).await
    {
        return refused;
    }
    // ADR-111: no session is attested in a team colony that is suspended or
    // whose status cannot be read, an operator's excepted.
    if let Some(refusal) = attest_colony_refusal(&state.tenant_middleware_state(), &binding).await
    {
        return refusal.into_response();
    }

    // The realm is derived from the authenticated identity rather than
    // defaulting to Consumer (`attest_binding`); this preserves the
    // strongly-typed classification per ADR-097 and ensures
    // `aegis-system-*` SecurityContext ownership checks see the right realm
    // for operator-issued attestations.

    let mut internal_req = attested_request(&request, &binding, credential, client);
    internal_req.key_scopes = key_scopes;

    let tenant_for_log = internal_req.tenant_id.as_str().to_string();
    match state
        .attestation_service
        .attest_with_escalation(internal_req, binding.escalation)
        .await
    {
        Ok(res) => {
            tracing::info!(
                target: "aegis::seal::attest",
                tenant_id = %tenant_for_log,
                "attestation completed successfully"
            );
            (
                StatusCode::OK,
                Json(attest_answer(
                    &res.status,
                    &res.security_token,
                    &res.expires_at,
                    &res.session_id,
                    &tenant_for_log,
                )),
            )
                .into_response()
        }
        Err(e) => attest_failure_response(&e, &tenant_for_log),
    }
}

/// The Bearer value of `headers` when it is a machine token
/// (`typ` `aegis-machine+jwt`), read before anything is verified.
fn machine_bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|token| {
            aegis_orchestrator_core::application::workload_attest::is_machine_token(token)
        })
}

/// `/v1/seal/attest` for a machine token (AEGIS ADR-164 W6, W8): the
/// token verified and its binding read as it stands; the session attested
/// in the binding's workspace under the binding's security context only,
/// ending no later than the token; then its `identity.session_attested`
/// row. A context other than the binding's is refused as any context the
/// caller may not attest; a workspace other than the binding's, 403. The
/// body's agent, execution and container are not read: a workload's session
/// is no container's. When the row cannot be written the session's token is
/// never answered, so the session is never used.
async fn attest_workload(
    state: &AppState,
    token: &str,
    request: &HttpAttestationRequest,
) -> axum::response::Response {
    use aegis_orchestrator_core::application::workload_attest::WorkloadAttestRefusal;
    let unauthenticated = || {
        attest_refusal(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "The credential presented could not be authenticated.",
        )
    };
    let Some(attestor) = state.workload_attestor.as_ref() else {
        return unauthenticated();
    };
    let admitted = match attestor.admit(token).await {
        Ok(admitted) => admitted,
        Err(WorkloadAttestRefusal::Invalid(why)) => {
            tracing::info!(target: "aegis::seal::attest", why, "machine token refused");
            return unauthenticated();
        }
        Err(WorkloadAttestRefusal::Withdrawn) => {
            return attest_refusal(
                StatusCode::UNAUTHORIZED,
                "binding_withdrawn",
                aegis_orchestrator_core::application::workload_session::BINDING_WITHDRAWN,
            );
        }
        Err(WorkloadAttestRefusal::TierExceeded(sentence)) => {
            return attest_refusal(StatusCode::FORBIDDEN, "tier_exceeded", &sentence);
        }
        Err(WorkloadAttestRefusal::Unavailable(e)) => {
            tracing::warn!(target: "aegis::seal::attest", error = %e, "a machine token could not be checked");
            return attest_refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                "binding_unavailable",
                "The workload's binding could not be read; try again.",
            );
        }
    };
    let tenant_for_log = admitted.tenant.as_str().to_string();
    if let Some(refusal) = tenant_refusal(&state.tenant_middleware_state(), &admitted.tenant).await
    {
        return refusal.into_response();
    }
    // ADR-111: a workload is attested in its binding's workspace only while
    // that team's colony is not suspended and its status can be read.
    if let Some(refusal) =
        session_colony_refusal(&state.tenant_middleware_state(), &admitted.tenant).await
    {
        return refusal.into_response();
    }
    if let Some(named) = request.tenant_id.as_deref() {
        if named != admitted.tenant.as_str() {
            return attest_refusal(
                StatusCode::FORBIDDEN,
                "workspace_mismatch",
                "A workload attests only in its binding's workspace.",
            );
        }
    }
    if let Some(named) = request.security_context.as_deref() {
        if named != admitted.security_context() {
            let refused = anyhow::Error::new(ContextNotEntitled {
                reason: format!(
                    "workload binding {} attests only '{}', not '{named}'",
                    admitted.binding.id,
                    admitted.security_context()
                ),
            });
            return attest_failure_response(&refused, &tenant_for_log);
        }
    }
    let internal_req = admitted.attestation_request(
        request.public_key.clone(),
        request.workload_id.clone(),
        request.task_summary.clone(),
    );
    let res = match state
        .attestation_service
        .attest_with_escalation(internal_req, None)
        .await
    {
        Ok(res) => res,
        Err(e) => return attest_failure_response(&e, &tenant_for_log),
    };
    if let Err(e) = attestor.record(&admitted, res.session_id.as_deref()).await {
        tracing::error!(
            target: "aegis::seal::attest",
            tenant_id = %tenant_for_log,
            error = %e,
            "a workload's session could not be recorded; its token is withheld"
        );
        return attest_refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "session_not_recorded",
            "The workload's session could not be recorded; try again.",
        );
    }
    (
        StatusCode::OK,
        Json(attest_answer(
            &res.status,
            &res.security_token,
            &res.expires_at,
            &res.session_id,
            &tenant_for_log,
        )),
    )
        .into_response()
}

/// The answer of `/v1/seal/attest` to a failed attestation. A context the
/// caller's identity is not entitled to is refused 403 `CONTEXT_NOT_ALLOWED`
/// in AEGIS ADR-035's shape (Update of 2026-10-04, R1), with a fixed message
/// that names no context; which context was asked and which is the
/// caller's go only to the log, under the body's `request_id`. Every other
/// failure is answered as before.
pub(crate) fn attest_failure_response(
    e: &anyhow::Error,
    tenant_for_log: &str,
) -> axum::response::Response {
    if let Some(not_its_own) = e.downcast_ref::<ContainerNotOfExecution>() {
        return workload_not_of_execution_response(not_its_own, tenant_for_log);
    }
    if let Some(not_entitled) = e.downcast_ref::<ContextNotEntitled>() {
        let refusal = SealSessionError::InvalidArguments(not_entitled.reason.clone())
            .answered(CallerAnswer::ContextNotAllowed)
            .refusal();
        let request_id = uuid::Uuid::new_v4().to_string();
        tracing::info!(
            target: "aegis::seal::attest",
            request_id = %request_id,
            code = refusal.code,
            tenant_id = %tenant_for_log,
            error = %e,
            "attestation refused"
        );
        let status = StatusCode::from_u16(refusal.http_status).unwrap_or(StatusCode::FORBIDDEN);
        return (
            status,
            Json(serde_json::json!({
                "protocol": "seal/v1",
                "request_id": request_id,
                "status": refusal.status,
                "error": {
                    "code": refusal.code,
                    "message": refusal.message,
                    "context": serde_json::Value::Null,
                    "tool": serde_json::Value::Null,
                },
            })),
        )
            .into_response();
    }
    tracing::warn!(
        target: "aegis::seal::attest",
        tenant_id = %tenant_for_log,
        error = %e,
        "attestation_service.attest failed"
    );
    attest_refusal(
        StatusCode::UNAUTHORIZED,
        "attestation_failed",
        &e.to_string(),
    )
}

/// The answer to an attestation whose container is not the claimed
/// execution's own (ADR-035 Updates, volume 2, the Update of 2026-10-21,
/// E2): 403 `WORKLOAD_NOT_OF_EXECUTION` in the record's refusal shape, with a
/// fixed sentence that names neither the container nor either execution;
/// those go only to the log, under the body's `request_id`.
fn workload_not_of_execution_response(
    refused: &ContainerNotOfExecution,
    tenant_for_log: &str,
) -> axum::response::Response {
    let request_id = uuid::Uuid::new_v4().to_string();
    tracing::info!(
        target: "aegis::seal::attest",
        request_id = %request_id,
        code = "WORKLOAD_NOT_OF_EXECUTION",
        tenant_id = %tenant_for_log,
        container_id = %refused.container_id,
        claimed_execution_id = %refused.claimed,
        label_execution_id = ?refused.found,
        "attestation refused: the container is not the claimed execution's"
    );
    (
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({
            "protocol": "seal/v1",
            "request_id": request_id,
            "status": "error",
            "error": {
                "code": "WORKLOAD_NOT_OF_EXECUTION",
                "message": "The container this attestation names does not belong to the execution it claims.",
                "context": serde_json::Value::Null,
                "tool": serde_json::Value::Null,
            },
        })),
    )
        .into_response()
}

/// The SEAL envelope a sealed route reads from its JSON body, or the route's
/// refusal (AEGIS ADR-035, Update of 2026-10-04, R1; zaru ITEM-1655). A body
/// that is not JSON, or lacks `security_token`, `signature` or `payload`, is
/// 400 MALFORMED_ENVELOPE in the one refusal shape with its request_id, never
/// the framework's rejection text; so is an envelope with no `protocol` or no
/// `timestamp`. A body that could not be read whole, as one over the size
/// limit, keeps its own status in that shape. `/v1/seal/invoke` and
/// `/v1/seal/context-tools` read with it.
pub(crate) fn read_seal_envelope(
    body: Result<Json<HttpSealEnvelope>, axum::extract::rejection::JsonRejection>,
) -> Result<
    aegis_orchestrator_core::infrastructure::seal::envelope::SealEnvelope,
    Box<axum::response::Response>,
> {
    use axum::extract::rejection::JsonRejection;
    let request = match body {
        Ok(Json(request)) => request,
        Err(JsonRejection::BytesRejection(unread)) => {
            let mut refusal = invoke_refusal_response(
                &SealSessionError::MalformedPayload(
                    "the request body could not be read whole".to_string(),
                ),
                &serde_json::Value::Null,
            );
            *refusal.status_mut() = unread.status();
            return Err(Box::new(refusal));
        }
        Err(_) => {
            return Err(Box::new(invoke_refusal_response(
                &SealSessionError::MalformedPayload(
                    "the body is not a SEAL envelope with 'security_token', 'signature' and 'payload'"
                        .to_string(),
                ),
                &serde_json::Value::Null,
            )));
        }
    };
    let (protocol, timestamp) = match (request.protocol, request.timestamp) {
        (Some(p), Some(t)) => (p, t),
        _ => {
            return Err(Box::new(invoke_refusal_response(
                &SealSessionError::MalformedPayload(
                    "SEAL envelope requires both 'protocol' and 'timestamp' fields".to_string(),
                ),
                &request.payload,
            )));
        }
    };
    Ok(
        aegis_orchestrator_core::infrastructure::seal::envelope::SealEnvelope {
            protocol,
            security_token: request.security_token,
            signature: request.signature,
            payload: request.payload,
            timestamp,
        },
    )
}

pub(crate) async fn invoke_seal_handler(
    State(state): State<Arc<AppState>>,
    body: Result<Json<HttpSealEnvelope>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    let envelope = match read_seal_envelope(body) {
        Ok(envelope) => envelope,
        Err(refusal) => return *refusal,
    };

    // The ToolInvocationService is responsible for validating the security_token
    // and extracting any required claims (such as agent_id) from it as appropriate.
    // The signed payload's `params._meta` carries a conversation's choice of
    // a binding per remote server (AEGIS ADR-132 S7); it never reaches the
    // remote server.
    let meta = payload_meta(&envelope.payload);
    let service = state.tool_invocation_service.clone();
    let invoked = if starts_a_run(&envelope.payload) {
        // A start holds its idempotency key until it ends, so it ends
        // whether or not the caller still waits (zaru ITEM-1781).
        let envelope = envelope.clone();
        aegis_orchestrator_core::application::stimulus_router::to_its_end(async move {
            service
                .invoke_tool_with_meta(&envelope, meta.as_ref())
                .await
        })
        .await
    } else {
        service
            .invoke_tool_with_meta(&envelope, meta.as_ref())
            .await
    };
    match invoked {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(e) => invoke_refusal_response(&e, &envelope.payload),
    }
}

/// Whether the signed payload calls `aegis.workflow.run`.
fn starts_a_run(payload: &serde_json::Value) -> bool {
    payload
        .pointer("/params/name")
        .and_then(serde_json::Value::as_str)
        == Some("aegis.workflow.run")
}

/// The payload's `params._meta`, if any.
fn payload_meta(payload: &serde_json::Value) -> Option<serde_json::Value> {
    payload
        .get("params")
        .and_then(|params| params.get("_meta"))
        .cloned()
}

/// `POST /v1/seal/context-tools` (AEGIS ADR-132 S8): a SEAL envelope whose
/// payload is `tools/list` with `params._meta.contexts`, verified as
/// `/v1/seal/invoke` verifies a call; answers the tools of each remote server
/// the conversation chose a binding for, listed with that binding, as
/// `{"protocol": "seal/v1", "tools": [...], "unlisted": [...]}`, or a refusal
/// in the invoke route's shape. `unlisted` names each chosen own server whose
/// tools could not be listed, `{server, binding_id, code, message}` (AEGIS
/// ADR-137 R6, R8), so the caller can say why they are absent.
pub(crate) async fn context_tools_seal_handler(
    State(state): State<Arc<AppState>>,
    body: Result<Json<HttpSealEnvelope>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    let envelope = match read_seal_envelope(body) {
        Ok(envelope) => envelope,
        Err(refusal) => return *refusal,
    };
    let meta = payload_meta(&envelope.payload);
    match state
        .tool_invocation_service
        .list_context_tools(&envelope, meta.as_ref())
        .await
    {
        Ok(listing) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "protocol": "seal/v1",
                "tools": listing.tools,
                "unlisted": listing.unlisted,
                "stale": listing.stale,
            })),
        )
            .into_response(),
        Err(e) => invoke_refusal_response(&e, &envelope.payload),
    }
}

/// The answer of `POST /v1/seal/invoke` to a refusal: the one shape every
/// SEAL route answers a refusal with, sealed REST routes included.
pub(crate) use aegis_orchestrator_core::api::rest::sealed::invoke_refusal_response;

/// Whom a listing of `GET /v1/seal/tools` is for, when the caller presents
/// its credential (Zaru ADR-0069 D1, D7): the session's binding as
/// `/v1/seal/attest` would make it, admitted to `security_context` by the
/// same entitlement check, its tenant, its user, its plan tier and whether
/// its key holds an operator escalation. Refused with the entitlement's
/// reason when the context is not one the caller may attest.
#[derive(Debug, PartialEq)]
pub(crate) struct ListingPerson {
    /// The context listed: the one named, or for a consumer naming a tier's
    /// context, their own tier's ([`attested_context_name`]).
    pub(crate) context: String,
    pub(crate) tenant_id: TenantId,
    pub(crate) user_id: String,
    pub(crate) tier: Option<String>,
    pub(crate) escalated: bool,
}

pub(crate) fn listing_person(
    binding: &AttestBinding,
    security_context: &str,
) -> Result<ListingPerson, String> {
    let context = attested_context_name(security_context, binding.zaru_tier.as_ref());
    aegis_orchestrator_core::domain::security_context::security_context::validate_context_entitlement(
        &context,
        &binding.tenant_id,
        &binding.realm,
        binding.zaru_tier.as_ref(),
    )?;
    let user_id = binding
        .user_id
        .clone()
        .ok_or_else(|| "the caller has no subject".to_string())?;
    Ok(ListingPerson {
        context,
        tenant_id: binding.tenant_id.clone(),
        user_id,
        tier: binding
            .zaru_tier
            .as_ref()
            .map(|tier| tier.to_claim_str().to_string()),
        escalated: binding.escalation.is_some(),
    })
}

/// The header a listing names the profile it is for by (Zaru ADR-0071 D3:
/// a key's request may name one), one profile id.
pub(crate) const PROFILE_HEADER: &str = "X-Zaru-Profile";

/// What attested a listing's credential (Zaru ADR-0071 D1 (c), D3), and
/// the profile the listing names beside it: an `aegis_*` key is an API key
/// on `stored`, the profile chosen for the key, and the profile the request
/// names in [`PROFILE_HEADER`] only narrows it, as a call's `_meta.profile`
/// does (AEGIS ADR-140 Updates, 2026-12-13, D-b revised item 4 (d)); any
/// other bearer is the person's own session token, naming none. A header
/// that is not one profile id is refused with the start's sentence.
pub(crate) fn listing_credential(
    headers: &HeaderMap,
    stored: Option<uuid::Uuid>,
) -> Result<(AttestingCredential, Option<uuid::Uuid>), &'static str> {
    let bearer = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .unwrap_or_default();
    if !bearer.starts_with("aegis_") {
        return Ok((AttestingCredential::Interactive, None));
    }
    let named = match headers.get(PROFILE_HEADER) {
        None => None,
        Some(value) => Some(
            value
                .to_str()
                .ok()
                .map(str::trim)
                .and_then(|id| uuid::Uuid::parse_str(id).ok())
                .ok_or(aegis_orchestrator_core::domain::execution::PROFILE_SHAPE)?,
        ),
    };
    Ok((AttestingCredential::ApiKey { profile: stored }, named))
}

/// `GET /v1/seal/tools`: the tools of the security context the request
/// names (`X-Zaru-Security-Context`, or the `security_context` query). A
/// request that presents its credential (`Authorization: Bearer`, an
/// `aegis_*` key or a consumer JWT, as `/v1/seal/attest` takes it) is
/// answered its person's callable set (Zaru ADR-0069 D1, D7): the context's
/// tools, with the person's plan context's under an operator escalation,
/// less every connection family the person has not connected, with the
/// tools of each remote server they have; for an `aegis_*` key, only the
/// families the profile it names in `X-Zaru-Profile` names, and with none
/// no family (Zaru ADR-0071 D3); a credential that does not authenticate
/// is answered 401, a context the caller may not attest 403, a profile
/// header that is not one profile id 400.
pub(crate) async fn list_seal_tools_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<SealToolsQuery>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let security_context = headers
        .get("X-Zaru-Security-Context")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .or(query.security_context);

    let tools_result = match (&security_context, headers.contains_key("authorization")) {
        (Some(security_context), true) => {
            let (caller, attested, _, _) = match authenticate_attest_request(&state, &headers).await
            {
                Ok(authenticated) => authenticated,
                Err(AttestAuthRefusal::WorkspaceNotChosen(sentence)) => {
                    return workspace_not_chosen_response(&sentence)
                }
                Err(AttestAuthRefusal::Unconfirmed) => return connection_unconfirmed_response(),
                Err(AttestAuthRefusal::Unauthenticated) => {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(serde_json::json!({
                            "error": "The credential presented could not be authenticated.",
                        })),
                    )
                        .into_response();
                }
            };
            // Zaru ADR-0071 D3: a key's listing naming no profile is for the
            // one chosen for the key.
            let stored = match attested {
                AttestingCredential::ApiKey { profile } => profile,
                // A machine token is no listing's credential: it attests
                // only (AEGIS ADR-164 W5). An issued container token is not
                // one either.
                AttestingCredential::Interactive
                | AttestingCredential::Issued
                | AttestingCredential::Workload { .. } => None,
            };
            let (credential, narrowed_by) = match listing_credential(&headers, stored) {
                Ok(listing) => listing,
                Err(sentence) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({ "error": sentence })),
                    )
                        .into_response();
                }
            };
            let request = HttpAttestationRequest {
                agent_id: None,
                execution_id: None,
                container_id: None,
                public_key: String::new(),
                security_context: Some(security_context.clone()),
                principal_subject: None,
                workload_id: None,
                tenant_id: None,
                task_summary: None,
            };
            let acting = match attest_team_tenant(
                &state.tenant_middleware_state(),
                Some(&caller),
                &axum::http::Method::GET,
                "/v1/seal/tools",
                &headers,
            )
            .await
            {
                Ok(acting) => acting,
                Err(refusal) => return refusal.into_response(),
            };
            let no_execution = |_: ExecutionId| async { Err::<TenantId, ()>(()) };
            let binding =
                attest_binding(no_execution, Some(&caller), acting.as_ref(), &request).await;
            if let Ok(binding) = &binding {
                let tenants = state.tenant_middleware_state();
                if let Some(refused) = suspended_tenant_refusal(&tenants, binding).await {
                    return refused;
                }
            }
            let person = match binding {
                Ok(binding) => listing_person(&binding, security_context),
                Err(err) => Err(err.message()),
            };
            let person = match person {
                Ok(person) => person,
                Err(reason) => {
                    tracing::info!(
                        target: "aegis::seal::tools",
                        reason = %reason,
                        "tool listing refused: the context is not the caller's"
                    );
                    return (
                        StatusCode::FORBIDDEN,
                        Json(serde_json::json!({
                            "error": "This security context is not one your credential may use.",
                        })),
                    )
                        .into_response();
                }
            };
            state
                .tool_invocation_service
                .get_available_tools_for_person(
                    &person.context,
                    &person.tenant_id,
                    &person.user_id,
                    person.tier.as_deref(),
                    person.escalated,
                    credential,
                    narrowed_by,
                )
                .await
        }
        (Some(security_context), false) => {
            state
                .tool_invocation_service
                .get_available_tools_for_context(security_context)
                .await
        }
        (None, _) => state.tool_invocation_service.get_available_tools().await,
    };

    match tools_result {
        Ok(tools) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "protocol": "seal/v1",
                "attestation_endpoint": "/v1/seal/attest",
                "invoke_endpoint": "/v1/seal/invoke",
                "security_context": security_context,
                "tools": tools,
            })),
        )
            .into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": error.to_string(),
            })),
        )
            .into_response(),
    }
}

// ── Regression tests ─────────────────────────────────────────────────────────
//
// Cross-tenant leak fix: pre-`397ef55`, the attestation handler defaulted
// to `TenantId::consumer()` (a global singleton) when no explicit
// `tenant_id`/`execution_id` was supplied. Every consumer Zaru MCP session
// landed on the same singleton tenant, so subsequent `enforce_tenant_arg`
// comparisons leaked one user's executions to another. These tests cover
// the new resolution rules in `resolve_attest_tenant`, including the
// no-identity (auth-bypassed) fail-closed branch.
#[cfg(test)]
mod attest_tenant_resolution_tests {
    use super::*;
    use aegis_orchestrator_core::domain::iam::{AegisRole, IdentityKind, UserIdentity, ZaruTier};

    // ── helpers ──

    fn req() -> HttpAttestationRequest {
        HttpAttestationRequest {
            agent_id: None,
            execution_id: None,
            container_id: None,
            public_key: "k".to_string(),
            security_context: None,
            principal_subject: None,
            workload_id: None,
            tenant_id: None,
            task_summary: None,
        }
    }

    fn consumer_identity(sub: &str) -> UserIdentity {
        let tenant = TenantId::for_consumer_user(sub).unwrap();
        UserIdentity {
            sub: sub.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Free,
                tenant_id: tenant,
            },
        }
    }

    fn operator_identity() -> UserIdentity {
        UserIdentity {
            sub: "op-1".to_string(),
            realm_slug: "aegis-system".to_string(),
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
            sub: "svc-1".to_string(),
            realm_slug: "aegis-system".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ServiceAccount {
                client_id: "aegis-sdk".to_string(),
            },
        }
    }

    /// `lookup_execution_tenant` stub that returns `Ok(tenant)` for any
    /// execution_id. Use [`lookup_missing`] to test the not-found path.
    fn lookup_returning(
        tenant: TenantId,
    ) -> impl FnOnce(
        ExecutionId,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<TenantId, ()>> + Send>,
    > {
        move |_| {
            let t = tenant.clone();
            Box::pin(async move { Ok(t) })
        }
    }

    fn lookup_missing() -> impl FnOnce(
        ExecutionId,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<TenantId, ()>> + Send>,
    > {
        move |_| Box::pin(async move { Err(()) })
    }

    /// Lookup that PANICS if invoked — used to assert that the resolver
    /// short-circuited before consulting the execution service.
    fn lookup_unused() -> impl FnOnce(
        ExecutionId,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<TenantId, ()>> + Send>,
    > {
        move |_| Box::pin(async move { panic!("execution lookup must not run on this branch") })
    }

    // ── tests ──

    /// Pre-fix, this case fell through to `TenantId::consumer()` (the
    /// global singleton), causing the leak. Post-fix it must resolve to
    /// the user's own per-user tenant.
    #[tokio::test]
    async fn consumer_user_with_no_explicit_args_resolves_to_personal_tenant() {
        let identity = consumer_identity("user-alpha");
        let expected = TenantId::for_consumer_user("user-alpha").unwrap();
        let result = resolve_attest_tenant(lookup_unused(), Some(&identity), None, &req())
            .await
            .unwrap();
        assert_eq!(result, expected);
        assert_ne!(
            result,
            TenantId::consumer(),
            "must NOT default to the global zaru-consumer singleton"
        );
    }

    /// A consumer user supplying somebody else's tenant_id in the body is
    /// tolerated-but-ignored (deploy-order safety); the JWT-derived tenant
    /// wins. The real defense against LLM-supplied tenant args is in
    /// `enforce_tenant_arg` on the SEAL tool-call path.
    #[tokio::test]
    async fn consumer_user_explicit_other_tenant_is_ignored_and_warns() {
        let identity = consumer_identity("user-alpha");
        let mut request = req();
        request.tenant_id = Some(
            TenantId::for_consumer_user("user-victim")
                .unwrap()
                .as_str()
                .to_string(),
        );
        let result = resolve_attest_tenant(lookup_unused(), Some(&identity), None, &request)
            .await
            .unwrap();
        let expected = TenantId::for_consumer_user("user-alpha").unwrap();
        assert_eq!(result, expected);
    }

    #[tokio::test]
    async fn service_account_with_explicit_tenant_is_honored() {
        let identity = service_account_identity();
        let mut request = req();
        let target = TenantId::for_consumer_user("user-target").unwrap();
        request.tenant_id = Some(target.as_str().to_string());
        let result = resolve_attest_tenant(lookup_unused(), Some(&identity), None, &request)
            .await
            .unwrap();
        assert_eq!(result, target);
    }

    /// Service accounts may delegate; this means an explicit tenant_id is
    /// honored *unconditionally* (ADR-100). A "mismatch" with the
    /// canonical service-account tenant is the entire point of delegation
    /// — not a violation. This test pins that contract: if delegation
    /// were ever silently downgraded to "must match own tenant", every
    /// SDK service account would be reduced to system-only operations.
    #[tokio::test]
    async fn service_account_delegation_returns_target_tenant_not_system() {
        let identity = service_account_identity();
        let mut request = req();
        let target = TenantId::for_consumer_user("user-target").unwrap();
        request.tenant_id = Some(target.as_str().to_string());
        let result = resolve_attest_tenant(lookup_unused(), Some(&identity), None, &request)
            .await
            .unwrap();
        assert_ne!(result, TenantId::system());
        assert_eq!(result, target);
    }

    #[tokio::test]
    async fn consumer_user_with_own_execution_resolves_to_own_tenant() {
        let identity = consumer_identity("user-alpha");
        let own_tenant = TenantId::for_consumer_user("user-alpha").unwrap();
        let mut request = req();
        request.execution_id = Some(uuid::Uuid::new_v4().to_string());
        let result = resolve_attest_tenant(
            lookup_returning(own_tenant.clone()),
            Some(&identity),
            None,
            &request,
        )
        .await
        .unwrap();
        assert_eq!(result, own_tenant);
    }

    /// This is a smaller, separate leak in the same handler: pre-fix, a
    /// consumer attesting against another consumer's execution_id silently
    /// adopted the victim's tenant. Post-fix it must reject.
    #[tokio::test]
    async fn consumer_user_attesting_other_users_execution_is_rejected() {
        let identity = consumer_identity("user-alpha");
        let victim_tenant = TenantId::for_consumer_user("user-victim").unwrap();
        let mut request = req();
        request.execution_id = Some(uuid::Uuid::new_v4().to_string());
        let err = resolve_attest_tenant(
            lookup_returning(victim_tenant),
            Some(&identity),
            None,
            &request,
        )
        .await
        .unwrap_err();
        assert_eq!(err, AttestTenantError::ExecutionNotFound);
    }

    #[tokio::test]
    async fn execution_lookup_failure_is_not_found() {
        let identity = consumer_identity("user-alpha");
        let mut request = req();
        request.execution_id = Some(uuid::Uuid::new_v4().to_string());
        let err = resolve_attest_tenant(lookup_missing(), Some(&identity), None, &request)
            .await
            .unwrap_err();
        assert_eq!(err, AttestTenantError::ExecutionNotFound);
    }

    /// DEC-83 CLAUSE-1040: a body's execution id is never an oracle. Another
    /// tenant's execution is answered as an unknown one, the same status and
    /// the same words, and the answer names no tenant.
    #[tokio::test]
    async fn another_tenants_execution_is_answered_as_unknown_naming_no_tenant() {
        let identity = consumer_identity("user-alpha");
        let victim_tenant = TenantId::for_consumer_user("user-victim").unwrap();
        let mut request = req();
        request.execution_id = Some(uuid::Uuid::new_v4().to_string());
        let foreign = resolve_attest_tenant(
            lookup_returning(victim_tenant.clone()),
            Some(&identity),
            None,
            &request,
        )
        .await
        .unwrap_err();
        let unknown = resolve_attest_tenant(lookup_missing(), Some(&identity), None, &request)
            .await
            .unwrap_err();
        assert_eq!(foreign, unknown);
        assert_eq!(foreign.http_status(), unknown.http_status());
        assert_eq!(foreign.message(), unknown.message());
        assert!(
            !foreign.message().contains(victim_tenant.as_str()),
            "the answer names the execution's tenant: {}",
            foreign.message()
        );
    }

    #[tokio::test]
    async fn operator_with_explicit_tenant_is_honored() {
        let identity = operator_identity();
        let mut request = req();
        let target = TenantId::for_consumer_user("user-target").unwrap();
        request.tenant_id = Some(target.as_str().to_string());
        let result = resolve_attest_tenant(lookup_unused(), Some(&identity), None, &request)
            .await
            .unwrap();
        assert_eq!(result, target);
    }

    #[tokio::test]
    async fn operator_without_target_is_rejected() {
        let identity = operator_identity();
        let err = resolve_attest_tenant(lookup_unused(), Some(&identity), None, &req())
            .await
            .unwrap_err();
        assert_eq!(err, AttestTenantError::OperatorMissingTarget);
    }

    /// Fail-closed regression: if the auth path is ever bypassed (or the
    /// authentication helper short-circuits), the handler must NOT silently
    /// fall back to a default tenant. Pre-fix this branch quietly returned
    /// `TenantId::consumer()`; post-fix it returns an Unauthenticated error.
    #[tokio::test]
    async fn no_identity_fails_closed_unauthenticated() {
        let err = resolve_attest_tenant(lookup_unused(), None, None, &req())
            .await
            .unwrap_err();
        assert_eq!(err, AttestTenantError::Unauthenticated);
    }

    #[test]
    fn may_delegate_classifies_correctly() {
        assert!(may_delegate(&operator_identity()));
        assert!(may_delegate(&service_account_identity()));
        assert!(!may_delegate(&consumer_identity("user-1")));
    }
}

#[cfg(test)]
mod operator_escalation_attest_tests {
    //! AEGIS ADR-129 D14: what a session is attested as when its key holds
    //! an operator escalation, and when it does not.
    use super::*;
    use aegis_orchestrator_core::domain::iam::{AegisRole, IdentityKind, ZaruTier};

    const CONSUMER_SUB: &str = "7c3d0000-consumer";

    fn req(security_context: &str) -> HttpAttestationRequest {
        HttpAttestationRequest {
            agent_id: None,
            execution_id: None,
            container_id: None,
            public_key: "k".to_string(),
            security_context: Some(security_context.to_string()),
            principal_subject: None,
            workload_id: Some("zaru:u:s".to_string()),
            // The body naming another tenant changes nothing for an
            // escalated key.
            tenant_id: Some("u-someoneelse".to_string()),
            task_summary: None,
        }
    }

    fn home() -> TenantId {
        TenantId::for_consumer_user(CONSUMER_SUB).unwrap()
    }

    fn no_lookup() -> impl FnOnce(
        ExecutionId,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<TenantId, ()>> + Send>,
    > {
        |_| Box::pin(async { Err(()) })
    }

    fn escalation(role: AegisRole) -> OperatorEscalation {
        let now = chrono::Utc::now();
        OperatorEscalation {
            id: uuid::Uuid::new_v4(),
            api_key_id: uuid::Uuid::new_v4(),
            consumer_sub: CONSUMER_SUB.to_string(),
            system_sub: "system-sub".to_string(),
            aegis_role: role,
            code_id: uuid::Uuid::new_v4(),
            started_at: now,
            expires_at: now + chrono::Duration::seconds(1800),
            ended_at: None,
            end_reason: None,
        }
    }

    #[tokio::test]
    async fn escalated_key_attests_operator_context_on_home_tenant() {
        let e = escalation(AegisRole::Operator);
        let caller = AttestCaller {
            identity: UserIdentity {
                sub: CONSUMER_SUB.to_string(),
                realm_slug: "aegis-system".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::Operator {
                    aegis_role: AegisRole::Operator,
                },
            },
            escalation: Some((e.clone(), home().as_str().to_string())),
            key_workspace: None,
        };
        let binding = attest_binding(
            no_lookup(),
            Some(&caller),
            None,
            &req("aegis-system-operator"),
        )
        .await
        .expect("an escalated key attests; no OperatorMissingTarget");
        assert_eq!(
            binding,
            AttestBinding {
                tenant_id: home(),
                realm: RealmKind::System,
                user_id: Some(CONSUMER_SUB.to_string()),
                zaru_tier: None,
                escalation: Some(SealOperatorEscalation {
                    escalation_id: e.id,
                    aegis_role: AegisRole::Operator,
                    left_workspace: None,
                }),
                caller_identity_kind: None,
            }
        );
        assert!(
            aegis_orchestrator_core::domain::security_context::validate_context_ownership(
                "aegis-system-operator",
                &binding.tenant_id,
                &binding.realm,
            )
            .is_ok(),
            "the operator context is admitted to the escalated session"
        );
    }

    /// AEGIS security-audits/014 §5, B's caveat: the kind recorded on the
    /// session is the authenticated caller's, never one the body names. A
    /// consumer whose body claims an operator's kind is recorded a consumer;
    /// an operator (a role-bearing key or a system-realm token) is recorded an
    /// operator whatever the body says.
    #[tokio::test]
    async fn the_recorded_kind_is_never_taken_from_the_request() {
        let claimed_operator = serde_json::json!({ "Operator": { "aegis_role": "Admin" } });
        let body: HttpAttestationRequest = serde_json::from_value(serde_json::json!({
            "public_key": "k",
            "security_context": "aegis-system-operator",
            "tenant_id": home().as_str(),
            "identity_kind": claimed_operator,
            "caller_identity_kind": claimed_operator,
            "realm": "System",
        }))
        .expect("a body naming a kind still parses; the field is ignored");
        let consumer_kind = IdentityKind::ConsumerUser {
            zaru_tier: ZaruTier::Pro,
            tenant_id: home(),
        };
        let operator_kind = IdentityKind::Operator {
            aegis_role: AegisRole::Readonly,
        };
        for (realm_slug, kind) in [
            ("zaru-consumer", consumer_kind),
            ("aegis-system", operator_kind),
        ] {
            let caller = AttestCaller {
                identity: UserIdentity {
                    sub: CONSUMER_SUB.to_string(),
                    realm_slug: realm_slug.to_string(),
                    email: None,
                    email_verified: false,
                    name: None,
                    identity_kind: kind.clone(),
                },
                escalation: None,
                key_workspace: None,
            };
            let binding = attest_binding(no_lookup(), Some(&caller), None, &body)
                .await
                .unwrap();
            assert_eq!(binding.caller_identity_kind, Some(kind.clone()));
            let sent = attestation_request(&body, &binding);
            assert_eq!(sent.caller_identity_kind, Some(kind));
        }
    }

    /// An escalated key's identity is an operator only for as long as its
    /// escalation, which the session carries and re-checks on every call
    /// (ADR-129 D14, D19): no kind is recorded for it, so the session never
    /// outlives the escalation as an operator.
    #[tokio::test]
    async fn an_escalated_keys_session_records_no_kind() {
        let e = escalation(AegisRole::Admin);
        let caller = AttestCaller {
            identity: UserIdentity {
                sub: CONSUMER_SUB.to_string(),
                realm_slug: "aegis-system".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::Operator {
                    aegis_role: AegisRole::Admin,
                },
            },
            escalation: Some((e, home().as_str().to_string())),
            key_workspace: None,
        };
        let binding = attest_binding(
            no_lookup(),
            Some(&caller),
            None,
            &req("aegis-system-operator"),
        )
        .await
        .unwrap();
        assert!(binding.escalation.is_some());
        assert_eq!(binding.caller_identity_kind, None);
    }

    #[tokio::test]
    async fn unescalated_consumer_key_refused_operator_context() {
        let caller = AttestCaller {
            identity: UserIdentity {
                sub: CONSUMER_SUB.to_string(),
                realm_slug: "zaru-consumer".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::ConsumerUser {
                    zaru_tier: ZaruTier::Pro,
                    tenant_id: home(),
                },
            },
            escalation: None,
            key_workspace: None,
        };
        let binding = attest_binding(
            no_lookup(),
            Some(&caller),
            None,
            &req("aegis-system-operator"),
        )
        .await
        .unwrap();
        assert_eq!(binding.realm, RealmKind::Consumer);
        assert_eq!(binding.tenant_id, home());
        assert!(binding.escalation.is_none());
        assert!(
            aegis_orchestrator_core::domain::security_context::validate_context_ownership(
                "aegis-system-operator",
                &binding.tenant_id,
                &binding.realm,
            )
            .is_err(),
            "whatever the body claims, a consumer key gets no operator context"
        );
    }

    fn escalated_caller() -> AttestCaller {
        AttestCaller {
            identity: UserIdentity {
                sub: CONSUMER_SUB.to_string(),
                realm_slug: "aegis-system".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::Operator {
                    aegis_role: AegisRole::Operator,
                },
            },
            escalation: Some((escalation(AegisRole::Operator), home().as_str().to_string())),
            key_workspace: None,
        }
    }

    /// ADR-129 — Updates, Y1 and Y3: an escalated key kept in a team attests
    /// in its owner's own tenant, and its session knows the team it left; one
    /// kept in its owner's own workspace left nothing.
    #[tokio::test]
    async fn an_escalated_keys_session_knows_the_workspace_it_left() {
        for (kept_in, left) in [
            ("t-platform".to_string(), Some("t-platform".to_string())),
            (home().as_str().to_string(), None),
        ] {
            let caller = AttestCaller {
                key_workspace: Some(kept_in),
                ..escalated_caller()
            };
            let binding = attest_binding(
                no_lookup(),
                Some(&caller),
                None,
                &req("aegis-system-operator"),
            )
            .await
            .unwrap();
            assert_eq!(binding.tenant_id, home());
            assert_eq!(binding.escalation.unwrap().left_workspace, left);
        }
    }

    /// AEGIS ADR-129 D7 ("the escalation changes the role, not the person's
    /// reach") and DEC-83 CLAUSE-1040: an escalated key's session is pinned
    /// to its home tenant, so an execution the body names outside it is
    /// refused as an unknown one, never bound to the session.
    #[tokio::test]
    async fn escalated_key_refuses_an_execution_outside_its_home_tenant() {
        let mut body = req("aegis-system-operator");
        body.execution_id = Some(uuid::Uuid::new_v4().to_string());
        let elsewhere = TenantId::for_consumer_user("7c3d0000-someoneelse").unwrap();
        let err = attest_binding(
            move |_: ExecutionId| async move { Ok::<TenantId, ()>(elsewhere) },
            Some(&escalated_caller()),
            None,
            &body,
        )
        .await
        .unwrap_err();
        assert_eq!(err, AttestTenantError::ExecutionNotFound);

        let unknown = attest_binding(no_lookup(), Some(&escalated_caller()), None, &body)
            .await
            .unwrap_err();
        assert_eq!(unknown, AttestTenantError::ExecutionNotFound);

        let own = attest_binding(
            move |_: ExecutionId| async move { Ok::<TenantId, ()>(home()) },
            Some(&escalated_caller()),
            None,
            &body,
        )
        .await
        .expect("an execution in the home tenant attests");
        assert_eq!(own.tenant_id, home());

        body.execution_id = Some("not-an-id".to_string());
        let malformed = attest_binding(no_lookup(), Some(&escalated_caller()), None, &body)
            .await
            .unwrap_err();
        assert_eq!(malformed, AttestTenantError::InvalidExecutionId);
    }

    /// DEC-83 CLAUSE-1040: the route reads a body's execution id in the
    /// caller's own tenant: an escalated key's home, the team it switched
    /// to, or its identity's own, whatever the request names. An operator
    /// reads through the audited operator lookup (ITEM-219's
    /// `find_by_id_for_operator`), never unscoped; no caller reads nothing.
    #[test]
    fn a_body_execution_is_read_in_the_callers_own_tenant() {
        let in_tenant = |lookup: ExecutionLookup| match lookup {
            ExecutionLookup::InTenant(tenant) => Some(tenant),
            _ => None,
        };
        assert_eq!(
            in_tenant(execution_lookup(Some(&escalated_caller()), None, None)),
            Some(home())
        );
        let consumer = AttestCaller {
            identity: UserIdentity {
                sub: CONSUMER_SUB.to_string(),
                realm_slug: "zaru-consumer".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::ConsumerUser {
                    zaru_tier: ZaruTier::Pro,
                    tenant_id: home(),
                },
            },
            escalation: None,
            key_workspace: None,
        };
        assert_eq!(
            in_tenant(execution_lookup(Some(&consumer), None, None)),
            Some(home())
        );
        let team = TenantId::for_consumer_user("7c3d0000-team").unwrap();
        assert_eq!(
            in_tenant(execution_lookup(Some(&consumer), Some(&team), None)),
            Some(team.clone())
        );
        // A consumer delegates nothing: a named tenant changes no read.
        assert_eq!(
            in_tenant(execution_lookup(Some(&consumer), None, Some(team.as_str()))),
            Some(home())
        );
        let operator = AttestCaller {
            escalation: None,
            ..escalated_caller()
        };
        match execution_lookup(Some(&operator), None, Some(team.as_str())) {
            ExecutionLookup::Operator(read) => {
                assert_eq!(read.operator(), format!("operator:{CONSUMER_SUB}"))
            }
            other => panic!("an operator reads through the audited lookup, not {other:?}"),
        }
        assert!(matches!(
            execution_lookup(None, None, None),
            ExecutionLookup::Refused
        ));
    }

    /// ADR-100 and DEC-83 CLAUSE-1040: a service account reads a body's
    /// execution only in the tenant it delegates to (`X-Tenant-Id`, else the
    /// body's `tenant_id`), so an execution of any other tenant is answered
    /// as unknown; with no delegation it reads in its own tenant, `system`;
    /// a delegation that is no tenant slug reads nothing.
    #[test]
    fn a_service_account_reads_only_in_the_tenant_it_delegates_to() {
        let service_account = AttestCaller {
            identity: UserIdentity {
                sub: "svc-1".to_string(),
                realm_slug: "aegis-system".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::ServiceAccount {
                    client_id: "aegis-sdk".to_string(),
                },
            },
            escalation: None,
            key_workspace: None,
        };
        match execution_lookup(Some(&service_account), None, Some(home().as_str())) {
            ExecutionLookup::InTenant(tenant) => assert_eq!(tenant, home()),
            other => panic!("a delegated read is a read in that tenant, not {other:?}"),
        }
        match execution_lookup(Some(&service_account), None, None) {
            ExecutionLookup::InTenant(tenant) => assert_eq!(tenant, TenantId::system()),
            other => panic!("an undelegated read is in the account's own tenant, not {other:?}"),
        }
        assert!(matches!(
            execution_lookup(Some(&service_account), None, Some("not a slug!")),
            ExecutionLookup::Refused
        ));
    }
}

#[cfg(test)]
#[path = "seal_attest_invoke_tests.rs"]
mod attest_invoke_tests;

#[cfg(test)]
#[path = "seal_attest_execution_binding_tests.rs"]
mod attest_execution_binding_tests;

#[cfg(test)]
#[path = "seal_attest_refusal_tests.rs"]
mod seal_attest_refusal_tests;

#[cfg(test)]
#[path = "seal_attest_team_tests.rs"]
mod seal_attest_team_tests;

#[cfg(test)]
#[path = "seal_attest_connection_tests.rs"]
mod seal_attest_connection_tests;

#[cfg(test)]
#[path = "key_workspace_seal_tests.rs"]
mod key_workspace_seal_tests;

#[cfg(test)]
mod envelope_wire_tests {
    use super::*;

    /// An envelope as an agent posts it to `/v1/seal/invoke`. Captured while
    /// `security_token` was a `String`.
    const HTTP_ENVELOPE_FIXTURE: &str = r#"{"protocol":"seal/v1","security_token":"Mk7-http-envelope-token-marker","signature":"c2lnbmF0dXJl","payload":{"method":"tools/call"},"timestamp":"2026-09-28T00:00:00.000Z"}"#;

    #[test]
    fn http_seal_envelope_reads_the_same_wire_form() {
        let request: HttpSealEnvelope = serde_json::from_str(HTTP_ENVELOPE_FIXTURE).unwrap();
        let envelope = aegis_orchestrator_core::infrastructure::seal::envelope::SealEnvelope {
            protocol: request.protocol.unwrap(),
            security_token: request.security_token,
            signature: request.signature,
            payload: request.payload,
            timestamp: request.timestamp.unwrap(),
        };
        assert_eq!(
            serde_json::to_string(&envelope).unwrap(),
            HTTP_ENVELOPE_FIXTURE
        );
    }

    /// AEGIS ADR-132 S7, S8: the routes hand the service the signed
    /// payload's `params._meta` whole, and nothing when it carries none.
    #[test]
    fn the_routes_read_the_payloads_meta() {
        let meta = serde_json::json!({"contexts": {"notes-1": null}});
        let mut complaints = Vec::new();
        let read = payload_meta(&serde_json::json!({
            "method": "tools/call",
            "params": {"name": "notes-1.pages.read", "arguments": {}, "_meta": meta.clone()}
        }));
        if read.as_ref() != Some(&meta) {
            complaints.push(format!("a call's _meta was read as {read:?}"));
        }
        let read = payload_meta(
            &serde_json::json!({"method": "tools/list", "params": {"_meta": meta.clone()}}),
        );
        if read.as_ref() != Some(&meta) {
            complaints.push(format!("a listing's _meta was read as {read:?}"));
        }
        let read =
            payload_meta(&serde_json::json!({"method": "tools/call", "params": {"name": "x"}}));
        if read.is_some() {
            complaints.push(format!("a payload with no _meta was read as {read:?}"));
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }
}

#[cfg(test)]
mod listing_person_tests {
    //! Zaru ADR-0069 D1, D7: whom `GET /v1/seal/tools` lists for, from the
    //! binding `/v1/seal/attest` would make.
    use super::*;

    fn binding(tier: Option<ZaruTier>, escalated: bool) -> AttestBinding {
        AttestBinding {
            tenant_id: TenantId::for_consumer_user("7c3d0000-person").unwrap(),
            realm: if escalated {
                RealmKind::System
            } else {
                RealmKind::Consumer
            },
            user_id: Some("7c3d0000-person".to_string()),
            zaru_tier: tier,
            escalation: escalated.then(|| SealOperatorEscalation {
                escalation_id: uuid::Uuid::new_v4(),
                aegis_role: aegis_orchestrator_core::domain::iam::AegisRole::Operator,
                left_workspace: None,
            }),
            caller_identity_kind: None,
        }
    }

    #[test]
    fn a_consumer_is_listed_as_itself_on_its_own_tier_context() {
        let consumer = binding(Some(ZaruTier::Pro), false);
        assert_eq!(
            listing_person(&consumer, "zaru-pro"),
            Ok(ListingPerson {
                context: "zaru-pro".to_string(),
                tenant_id: consumer.tenant_id.clone(),
                user_id: "7c3d0000-person".to_string(),
                tier: Some("pro".to_string()),
                escalated: false,
            })
        );
        assert!(listing_person(&consumer, "aegis-system-operator").is_err());
    }

    /// A person whose plan changed since their token: the listing for the
    /// tier their client names is their plan's tier's.
    #[test]
    fn a_consumer_naming_another_tiers_context_is_listed_on_its_own() {
        let consumer = binding(Some(ZaruTier::Business), false);
        let person = listing_person(&consumer, "zaru-free").expect("listed");
        assert_eq!(person.context, "zaru-business");
        assert_eq!(person.tier.as_deref(), Some("business"));
    }

    #[test]
    fn an_escalated_key_is_listed_as_its_person_on_the_operator_context() {
        let escalated = binding(None, true);
        let person = listing_person(&escalated, "aegis-system-operator")
            .expect("the operator context is the escalated key's");
        assert!(person.escalated);
        assert_eq!(person.user_id, "7c3d0000-person");
        assert_eq!(person.tier, None);
    }
}

/// zaru ITEM-1781: a run's start outlives the request that asked for it.
#[cfg(test)]
mod run_start_tests {
    use super::*;

    #[test]
    fn only_a_run_start_outlives_its_caller() {
        let call = |tool: &str| serde_json::json!({"params": {"name": tool}});
        assert!(starts_a_run(&call("aegis.workflow.run")));
        assert!(!starts_a_run(&call("aegis.workflow.status")));
        assert!(!starts_a_run(&serde_json::json!({})));
    }

    #[test]
    fn the_invoke_route_runs_a_start_to_its_end() {
        let src = include_str!("seal.rs");
        let start = src
            .find("pub(crate) async fn invoke_seal_handler(")
            .unwrap();
        let end = start + src[start..].find("\n}\n").unwrap();
        let body = &src[start..end];
        assert!(
            body.contains("starts_a_run(") && body.contains("to_its_end("),
            "a caller that hangs up must not drop aegis.workflow.run half way"
        );
    }
}

#[cfg(test)]
mod refusal_needs_tests {
    //! Zaru ADR-0070 D1 (a), D5; AEGIS ADR-035's Update
    //! `error-needs-2026-10-15`: the invoke route's body carries `error.needs`
    //! beside `code` and `message` when the refusal has one, and no `needs`
    //! otherwise.
    use super::*;
    use aegis_orchestrator_core::domain::seal_session::RefusalNeeds;

    async fn body_of(e: &SealSessionError, tool: &str) -> (u16, serde_json::Value) {
        let payload = serde_json::json!({"params": {"name": tool}});
        let response = invoke_refusal_response(e, &payload);
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    /// (a) A calendar the person has not connected: 403, the code, the
    /// sentence, and `needs` naming the calendar and the Connections page.
    #[tokio::test]
    async fn a_missing_calendar_is_answered_with_its_needs() {
        let sentence = "You have not connected a calendar to Zaru. Connect it on the Connections page in Zaru Web (ask.myzaru.com/vault/connections), then try again.";
        let e = SealSessionError::NotFound(sentence.to_string()).answered(
            CallerAnswer::CredentialBindingRequired {
                message: sentence.to_string(),
            }
            .needing(RefusalNeeds::connection("calendar")),
        );
        let (status, body) = body_of(&e, "calendar.list").await;
        println!("(a) {body}");
        assert_eq!(status, 403);
        assert_eq!(body["status"], "policy_violation");
        assert_eq!(
            body["error"],
            serde_json::json!({
                "code": "CREDENTIAL_BINDING_REQUIRED",
                "message": sentence,
                "context": null,
                "tool": "calendar.list",
                "needs": {"family": "calendar", "page": "/vault/connections"},
            })
        );
    }

    /// (c) A tool the conversation's profile does not admit: 403
    /// `TOOL_NOT_IN_PROFILE`, the sentence alone, `needs` naming the profile.
    #[tokio::test]
    async fn c_a_tool_not_in_the_profile_is_answered_with_its_needs() {
        let sentence = "This tool is not in the profile chosen for this conversation.";
        let id = uuid::Uuid::parse_str("5b0c1d2e-3f40-4152-8364-758697a8b9ca").unwrap();
        let e = SealSessionError::InvalidArguments(sentence.to_string()).answered(
            CallerAnswer::ToolNotInProfile(sentence.to_string())
                .needing(RefusalNeeds::profile(Some(id))),
        );
        let (status, body) = body_of(&e, "mail.send").await;
        println!("(c) {body}");
        assert_eq!(status, 403);
        assert_eq!(body["status"], "policy_violation");
        assert_eq!(
            body["error"],
            serde_json::json!({
                "code": "TOOL_NOT_IN_PROFILE",
                "message": sentence,
                "context": null,
                "tool": "mail.send",
                "needs": {"family": "profile", "page": format!("/vault/profiles/{id}")},
            })
        );
    }

    /// (d) A refusal with no `needs` keeps ADR-035's shape with no `needs`
    /// member.
    #[tokio::test]
    async fn d_a_refusal_without_needs_has_no_needs_member() {
        let sentence = "This tool needs your own credential for 'github', and no person is recorded for this run.";
        let e = SealSessionError::NotFound(sentence.to_string()).answered(
            CallerAnswer::CredentialBindingRequired {
                message: sentence.to_string(),
            },
        );
        let (_, body) = body_of(&e, "github.list_issues").await;
        assert!(body["error"].get("needs").is_none(), "{body}");
    }
}

/// What `GET /v1/seal/tools` lists a credential as (Zaru ADR-0071 D1 (c),
/// D3, Trigger 1 (c), the route's half): an `aegis_*` key is an API key
/// whose profile is the one `X-Zaru-Profile` names, or none; any other
/// bearer is the person's own session token; a profile header that is not
/// one profile id is refused.
#[cfg(test)]
mod listing_credential_tests {
    use super::*;
    use aegis_orchestrator_core::domain::seal_session::AttestingCredential;

    fn headers(bearer: &str, profile: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {bearer}").parse().unwrap());
        if let Some(profile) = profile {
            headers.insert(PROFILE_HEADER, profile.parse().unwrap());
        }
        headers
    }

    /// A key's listing is on the key's own profile, and a profile named in
    /// the header only narrows it (AEGIS ADR-140 Updates, 2026-12-13, D-b
    /// revised item 4 (d)): the header never replaces the key's profile.
    #[test]
    fn c_a_keys_header_profile_narrows_its_own_and_a_session_token_is_the_person() {
        let (stored, named) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        assert_eq!(
            listing_credential(&headers("aegis_k1", None), Some(stored)),
            Ok((
                AttestingCredential::ApiKey {
                    profile: Some(stored)
                },
                None
            ))
        );
        assert_eq!(
            listing_credential(&headers("aegis_k1", Some(&named.to_string())), Some(stored)),
            Ok((
                AttestingCredential::ApiKey {
                    profile: Some(stored)
                },
                Some(named)
            )),
            "the header's profile replaced the key's instead of narrowing it"
        );
        assert_eq!(
            listing_credential(&headers("aegis_k1", Some(&named.to_string())), None),
            Ok((AttestingCredential::ApiKey { profile: None }, Some(named)))
        );
        assert_eq!(
            listing_credential(&headers("aegis_k1", Some("two, profiles")), None),
            Err("'profile' must be one profile id")
        );
        assert_eq!(
            listing_credential(
                &headers("eyJhbGciOi.jwt.sig", Some(&named.to_string())),
                None
            ),
            Ok((AttestingCredential::Interactive, None))
        );
    }
}

#[cfg(test)]
#[path = "deny_by_default_orchestrator_2_seal_tests.rs"]
mod deny_by_default_orchestrator_2_seal_tests;

/// `GET /v1/seal/jwks`: the key this node signs SEAL security tokens with,
/// as a JWKS (the JWKS roll). Unauthenticated: public keys, read by the SEAL
/// gateway and by every service that verifies this deployment's tokens. The
/// key statement an edge reads goes with it (zaru ITEM-2138).
pub(crate) async fn seal_jwks_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    seal_jwks_answer(&state.seal_issuer, chrono::Utc::now().timestamp()).await
}

/// [`seal_jwks_handler`]'s answer at `now`, seconds since the Unix epoch.
async fn seal_jwks_answer(
    issuer: &aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer,
    now: i64,
) -> axum::response::Response {
    let document = issuer.published_jwks(now).await.unwrap_or_else(|e| {
        tracing::error!(error = %e, "the key statement could not be signed");
        issuer.jwks()
    });
    (
        [(header::CACHE_CONTROL, "public, max-age=300")],
        Json(document),
    )
        .into_response()
}

#[cfg(test)]
mod seal_jwks_tests {
    //! What `GET /v1/seal/jwks` answers (zaru ITEM-2138).
    use super::*;
    use aegis_orchestrator_core::infrastructure::seal::key_statement::{
        take_key_statement, KEY_STATEMENT_MEMBER,
    };
    use aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer;

    /// The issuer's keys, and beside them a statement of these keys that one
    /// who holds them takes.
    #[tokio::test]
    async fn the_jwks_answer_carries_a_key_statement_its_own_keys_verify() {
        use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
        let pem = rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048)
            .unwrap()
            .to_pkcs1_pem(LineEnding::LF)
            .unwrap();
        let issuer = SecurityTokenIssuer::new(
            &pem,
            "https://controller.example.test",
            &aegis_orchestrator_core::domain::node_config::SealConfig::default(),
        )
        .unwrap();
        let now = chrono::Utc::now().timestamp();

        let answer = seal_jwks_answer(&issuer, now).await;
        assert_eq!(answer.status(), StatusCode::OK);
        assert_eq!(
            answer.headers()[header::CACHE_CONTROL],
            "public, max-age=300"
        );
        let body = axum::body::to_bytes(answer.into_body(), usize::MAX)
            .await
            .unwrap();
        let document: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(document["keys"], issuer.jwks()["keys"]);

        let mut held = issuer.jwks();
        held["iss"] = serde_json::json!(issuer.issuer());
        let statement = document[KEY_STATEMENT_MEMBER]
            .as_str()
            .expect("the statement");
        let taken = take_key_statement(&held.to_string(), statement, now).expect("it is taken");
        let taken: serde_json::Value = serde_json::from_str(&taken).unwrap();
        assert_eq!(taken["keys"], issuer.jwks()["keys"]);
    }
}

#[cfg(test)]
mod workload_branch_tests {
    //! AEGIS ADR-164 W6: which credentials `/v1/seal/attest` hands to the
    //! workload branch. Only a machine token's; an `aegis_` key and a
    //! person's JWT go on to the branches they always took.
    use super::*;
    use base64::Engine;

    fn bearer(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {value}").parse().unwrap());
        headers
    }

    fn jwt_of_typ(typ: &str) -> String {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::json!({ "alg": "RS256", "typ": typ }).to_string());
        format!("{header}.e30.c2ln")
    }

    #[test]
    fn only_a_machine_token_takes_the_workload_branch() {
        let machine = jwt_of_typ("aegis-machine+jwt");
        assert_eq!(machine_bearer(&bearer(&machine)), Some(machine.as_str()));
        assert_eq!(machine_bearer(&bearer(&jwt_of_typ("JWT"))), None);
        assert_eq!(machine_bearer(&bearer("aegis_0123456789abcdef")), None);
        assert_eq!(machine_bearer(&HeaderMap::new()), None);
    }
}

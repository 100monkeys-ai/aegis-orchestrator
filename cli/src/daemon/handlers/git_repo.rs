// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Git Repository Binding REST Handlers (BC-7, ADR-081 Wave A2 + ADR-106 Wave B2)
//!
//! HTTP handlers for the `/v1/storage/git/*` surface.
//!
//! | Endpoint | Scope | Notes |
//! |---|---|---|
//! | `POST   /v1/storage/git` | `volume:write` | Create binding + spawn background clone |
//! | `GET    /v1/storage/git` | `volume:read`  | List caller's bindings (redacted) |
//! | `GET    /v1/storage/git/:id` | `volume:read` | Binding detail (redacted, 404 on non-owner) |
//! | `DELETE /v1/storage/git/:id` | `volume:write` | Cascade delete binding + volume |
//! | `POST   /v1/storage/git/:id/refresh` | `volume:write` | Fetch + checkout pinned ref |
//! | `POST   /v1/storage/git/:id/commit` | `volume:write` | **B2** — stage + commit workdir changes |
//! | `POST   /v1/storage/git/:id/push` | `volume:write` | **B2** — push current branch to remote |
//! | `GET    /v1/storage/git/:id/diff` | `volume:read` | **B2** — unified diff (staged or workdir) |
//! | `POST   /v1/webhooks/git` | HMAC-only (`X-Aegis-Webhook-Secret` header) | Inbound git push webhook |
//!
//! The routes act in the workspace the request names: the team's whose
//! `X-Tenant-Id` the tenant middleware admitted (ADR-111), otherwise the
//! caller's own. A repository is found only in the workspace it is kept in.
//!
//! All JSON endpoints require Keycloak JWT. The webhook endpoint
//! is exempt from JWT middleware (see
//! `presentation::keycloak_auth::EXEMPT_PATH_PREFIXES`) and is
//! authenticated **only** by HMAC signature verification against the
//! binding's `webhook_secret`. The handlers themselves do no business
//! logic — they translate JSON into command structs and defer to
//! [`GitRepoService`].

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Extension, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use uuid::Uuid;

use aegis_orchestrator_core::application::git_clone_executor::address_for_log;
use aegis_orchestrator_core::application::git_repo_service::{
    repository_deletion_answer, CreateGitRepoCommand, GitRepoError, GitRepoService, WebhookAuth,
    WebhookProvider,
};
use aegis_orchestrator_core::application::volume_manager::VolumeDeletion;
use aegis_orchestrator_core::domain::credential::CredentialBindingId;
use aegis_orchestrator_core::domain::git_repo::{GitRef, GitRepoBinding, GitRepoBindingId};
use aegis_orchestrator_core::domain::iam::UserIdentity;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::presentation::keycloak_auth::ScopeGuard;
use aegis_orchestrator_core::presentation::webhook_guard::MAX_WEBHOOK_BODY_BYTES;

use crate::daemon::fault_answer::for_people;
use crate::daemon::handlers::{owner_of, require_identity, tenant_for_request, zaru_tier_of};

// ============================================================================
// Request / response types
// ============================================================================

#[derive(Debug, serde::Deserialize)]
pub(crate) struct CreateGitRepoRequest {
    /// May carry a token as user info; prints redacted.
    pub(crate) repo_url: aegis_orchestrator_core::domain::secrets::SensitiveUrl,
    #[serde(default)]
    pub(crate) credential_binding_id: Option<Uuid>,
    #[serde(default)]
    pub(crate) git_ref: Option<GitRefDto>,
    #[serde(default)]
    pub(crate) sparse_paths: Option<Vec<String>>,
    pub(crate) label: String,
    #[serde(default)]
    pub(crate) auto_refresh: bool,
    #[serde(default = "default_shallow")]
    pub(crate) shallow: bool,
    /// The SSH host keys of the remote, as public key lines
    /// (`ssh-ed25519 AAAA…`). Required for an SSH remote on a host other
    /// than GitHub, GitLab or Bitbucket.
    #[serde(default)]
    pub(crate) ssh_host_keys: Vec<String>,
    /// What the repository is for, in its owner's words.
    #[serde(default)]
    pub(crate) note: Option<String>,
}

/// The body of `PATCH /v1/storage/git/{id}`: the binding's note; a blank
/// or `null` note clears it.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateGitRepoRequest {
    pub(crate) note: Option<String>,
}

fn default_shallow() -> bool {
    true
}

/// DTO for [`GitRef`] — matches the shape `{ "type": "branch", "value": "main" }`.
#[derive(Debug, serde::Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(crate) enum GitRefDto {
    Branch { value: String },
    Tag { value: String },
    Commit { value: String },
}

impl From<GitRefDto> for GitRef {
    fn from(dto: GitRefDto) -> Self {
        match dto {
            GitRefDto::Branch { value } => GitRef::Branch(value),
            GitRefDto::Tag { value } => GitRef::Tag(value),
            GitRefDto::Commit { value } => GitRef::Commit(value),
        }
    }
}

// B2 — Canvas git-write request bodies
// -----------------------------------------------------------------------

#[derive(Debug, serde::Deserialize)]
pub(crate) struct CommitGitRepoRequest {
    pub(crate) message: String,
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct PushGitRepoRequest {
    #[serde(default)]
    pub(crate) remote: Option<String>,
    /// Branch ref to push. Alias `ref_name` for callers that can't use
    /// the bare word `ref` (which is also accepted via serde).
    #[serde(default, rename = "ref", alias = "ref_name")]
    pub(crate) ref_name: Option<String>,
}

#[derive(Debug, serde::Deserialize, Default)]
pub(crate) struct DiffGitRepoQuery {
    #[serde(default)]
    pub(crate) staged: bool,
}

// ============================================================================
// Error mapping
// ============================================================================

fn git_repo_error_response(e: GitRepoError) -> (StatusCode, Json<serde_json::Value>) {
    let (status, message) = match &e {
        GitRepoError::BindingNotFound | GitRepoError::NotOwned => {
            (StatusCode::NOT_FOUND, e.to_string())
        }
        GitRepoError::TierLimitExceeded { .. } => (StatusCode::UNPROCESSABLE_ENTITY, e.to_string()),
        GitRepoError::TierFeatureNotIncluded { .. } => {
            (StatusCode::UNPROCESSABLE_ENTITY, e.to_string())
        }
        GitRepoError::UrlValidationFailed(_) | GitRepoError::SshHostKeys(_) => {
            (StatusCode::BAD_REQUEST, e.to_string())
        }
        GitRepoError::CredentialNotYours
        | GitRepoError::GitHubCredentialElsewhere
        | GitRepoError::CredentialInAnotherWorkspace
        | GitRepoError::LabelNotMountable(_) => (StatusCode::UNPROCESSABLE_ENTITY, e.to_string()),
        GitRepoError::NotUsableNow => (StatusCode::CONFLICT, e.to_string()),
        GitRepoError::NotYetImplemented(_) => (StatusCode::NOT_IMPLEMENTED, e.to_string()),
        GitRepoError::CloneFailed(_) | GitRepoError::GitFailed(_) => {
            (StatusCode::BAD_GATEWAY, e.to_string())
        }
        GitRepoError::VolumeProvisioningFailed(_) => {
            (StatusCode::UNPROCESSABLE_ENTITY, e.to_string())
        }
        GitRepoError::SecretResolutionFailed(_)
        | GitRepoError::NotForGit(_)
        | GitRepoError::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        GitRepoError::WebhookRejected(_) => (StatusCode::UNAUTHORIZED, e.to_string()),
        GitRepoError::Repository(_) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        // B2 — Canvas git-write
        GitRepoError::NothingToCommit | GitRepoError::BindingBusy(_) => {
            (StatusCode::CONFLICT, e.to_string())
        }
        GitRepoError::NoHeadBranch => (StatusCode::BAD_REQUEST, e.to_string()),
        // AEGIS ADR-136 G4a: a binding a run holds.
        GitRepoError::HeldByRun { .. } => (StatusCode::CONFLICT, e.to_string()),
        GitRepoError::DoneThenRemoved(_) => (StatusCode::CONFLICT, e.to_string()),
        GitRepoError::VolumeAttached | GitRepoError::VolumeHeld(_) => {
            (StatusCode::CONFLICT, e.to_string())
        }
        // AEGIS ADR-136 G8a: the remote refused the push as not a fast-forward.
        GitRepoError::RemoteAhead { .. } => (StatusCode::CONFLICT, e.to_string()),
        // AEGIS ADR-151: the branch is no longer the one its person was shown.
        GitRepoError::ChangedSinceShown => (StatusCode::CONFLICT, e.to_string()),
        // AEGIS ADR-141 F8: a landing's ref moved, or is not a branch.
        GitRepoError::RefAhead { .. } | GitRepoError::NotABranch { .. } => {
            (StatusCode::CONFLICT, e.to_string())
        }
    };
    (status, Json(json!({ "error": message })))
}

/// [`git_repo_error_response`], marked where the sentence is for its person.
fn git_repo_failure(e: GitRepoError) -> Response {
    let is_for_people = matches!(e, GitRepoError::NotForGit(_));
    let answer = git_repo_error_response(e);
    if is_for_people {
        for_people(answer)
    } else {
        answer.into_response()
    }
}

// ============================================================================
// Identity helpers
// ============================================================================

/// Resolve `(author_name, author_email)` for a canvas commit.
///
/// [`UserIdentity`] exposes only `sub` and `email` (no display name).
/// For the commit signature we fall back to the local-part of the
/// email as the name. Missing email → `"user@aegis.local"` paired
/// with `"User"` so the commit still records a valid RFC-5322 address
/// (libgit2's `Signature::now` rejects empty strings).
fn commit_author(identity: Option<&UserIdentity>) -> (String, String) {
    let email = identity
        .and_then(|i| i.email.clone())
        .unwrap_or_else(|| "user@aegis.local".to_string());
    let name = email
        .split('@')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("User")
        .to_string();
    (name, email)
}

// ============================================================================
// Redaction
// ============================================================================

/// Serialize a [`GitRepoBinding`] for the REST surface.
///
/// **Redacts** the `webhook_secret` field to prevent leaking it through
/// GET responses (ADR-081 §Security). Callers that need the secret must
/// retrieve it through a dedicated, separately-authenticated endpoint
/// (added in A3 alongside the webhook implementation).
///
/// The repository's address is answered by its host and path alone: a user
/// part, a query and a fragment can hold a credential, and the clone takes
/// them from the stored binding.
fn redacted_binding(b: &GitRepoBinding) -> serde_json::Value {
    json!({
        "id": b.id.0,
        "tenant_id": b.tenant_id,
        "credential_binding_id": b.credential_binding_id.map(|c| c.0),
        "repo_url": address_for_log(b.repo_url.expose()),
        "git_ref": b.git_ref,
        "sparse_paths": b.sparse_paths,
        "volume_id": b.volume_id.0,
        "label": b.label,
        // A binding made before create checked its label is kept as it
        // is; one whose label no run can mount is answered so.
        "mountable": aegis_orchestrator_core::domain::git_repo::is_mountable_label(&b.label),
        "note": b.note,
        "status": b.status,
        "clone_strategy": b.clone_strategy,
        "last_cloned_at": b.last_cloned_at,
        "last_commit_sha": b.last_commit_sha,
        "auto_refresh": b.auto_refresh,
        // Audit 002 §4.37.13 — `webhook_secret` is transient (cleartext is
        // never stored). Probe the persisted ciphertext column instead.
        "webhook_secret_set": b.webhook_secret_ciphertext.is_some(),
        "created_at": b.created_at,
        "updated_at": b.updated_at,
    })
}

// ============================================================================
// Service access
// ============================================================================

/// The repository routes' own narrow state: the service, or `None` on a node
/// with no git repository service.
#[derive(Clone)]
pub(crate) struct GitReposState {
    pub(crate) service: Option<Arc<GitRepoService>>,
}

/// The routes a signed-in person manages their repositories by (ADR-081,
/// ADR-106), merged into the daemon router by `router::create_router` beneath
/// the same layers as every other route.
pub(crate) fn git_repos_router(state: GitReposState) -> Router {
    Router::new()
        .route("/v1/storage/git", post(create_git_repo).get(list_git_repos))
        .route(
            "/v1/storage/git/{id}",
            get(get_git_repo)
                .patch(update_git_repo)
                .delete(delete_git_repo),
        )
        .route("/v1/storage/git/{id}/refresh", post(refresh_git_repo))
        .route("/v1/storage/git/{id}/commit", post(commit_git_repo))
        .route("/v1/storage/git/{id}/push", post(push_git_repo))
        .route("/v1/storage/git/{id}/diff", get(diff_git_repo))
        .with_state(state)
}

fn git_repo_service(
    state: &GitReposState,
) -> Result<Arc<GitRepoService>, (StatusCode, Json<serde_json::Value>)> {
    state.service.clone().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error": "git repo service not configured"})),
    ))
}

// ============================================================================
// Handlers
// ============================================================================

/// `POST /v1/storage/git` — create a new binding and spawn the clone.
pub(crate) async fn create_git_repo(
    State(state): State<GitReposState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Json(body): Json<CreateGitRepoRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:write")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let tier = zaru_tier_of(identity);
    let svc = git_repo_service(&state)?;

    let cmd = CreateGitRepoCommand {
        tenant_id,
        owner,
        zaru_tier: tier,
        credential_binding_id: body.credential_binding_id.map(CredentialBindingId),
        repo_url: body.repo_url,
        git_ref: body.git_ref.map(Into::into).unwrap_or_default(),
        sparse_paths: body.sparse_paths,
        label: body.label,
        auto_refresh: body.auto_refresh,
        shallow: body.shallow,
        ssh_host_keys: body.ssh_host_keys,
        note: body.note,
    };

    // The clone goes on in a task of its own — the HTTP response returns
    // immediately with the Pending binding. Errors are surfaced to the
    // client by polling GET /v1/storage/git/:id.
    let (binding, _clone) = svc
        .create_and_clone(cmd)
        .await
        .map_err(git_repo_error_response)?;

    Ok((StatusCode::CREATED, Json(redacted_binding(&binding))))
}

/// `PATCH /v1/storage/git/{id}` — set or clear the binding's note.
pub(crate) async fn update_git_repo(
    State(state): State<GitReposState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id): Path<Uuid>,
    Json(body): Json<UpdateGitRepoRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:write")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let svc = git_repo_service(&state)?;
    let binding = svc
        .set_note(&GitRepoBindingId(id), &tenant_id, &owner, body.note)
        .await
        .map_err(git_repo_error_response)?;
    Ok(Json(redacted_binding(&binding)))
}

/// `GET /v1/storage/git` — list caller's bindings.
pub(crate) async fn list_git_repos(
    State(state): State<GitReposState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:read")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let svc = git_repo_service(&state)?;

    let bindings = svc
        .list_bindings(&tenant_id, &owner)
        .await
        .map_err(git_repo_error_response)?;

    Ok(Json(
        bindings.iter().map(redacted_binding).collect::<Vec<_>>(),
    ))
}

/// `GET /v1/storage/git/:id` — binding detail.
///
/// Returns `404 Not Found` when the binding exists but is not owned by
/// the caller (avoids leaking existence to other users — ADR-081
/// §Security).
pub(crate) async fn get_git_repo(
    State(state): State<GitReposState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:read")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let svc = git_repo_service(&state)?;

    let binding = svc
        .get_binding(&GitRepoBindingId(id), &tenant_id, &owner)
        .await
        .map_err(git_repo_error_response)?;

    Ok(Json(redacted_binding(&binding)))
}

/// The answer to a removal: 200 once the cloned files are deleted, 202 while
/// their deletion is owed.
fn deletion_response(deletion: VolumeDeletion) -> (StatusCode, Json<serde_json::Value>) {
    let status = match deletion {
        VolumeDeletion::Deleted => StatusCode::OK,
        VolumeDeletion::Owed => StatusCode::ACCEPTED,
    };
    (status, Json(repository_deletion_answer(deletion)))
}

/// `DELETE /v1/storage/git/:id` — cascade delete.
pub(crate) async fn delete_git_repo(
    State(state): State<GitReposState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:write")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let svc = git_repo_service(&state)?;

    svc.delete_binding(&GitRepoBindingId(id), &tenant_id, &owner)
        .await
        .map(deletion_response)
        .map_err(git_repo_error_response)
}

/// `POST /v1/storage/git/:id/refresh` — fetch + checkout the binding's
/// pinned [`GitRef`] and update `last_commit_sha`.
pub(crate) async fn refresh_git_repo(
    State(state): State<GitReposState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:write")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let svc = git_repo_service(&state)?;

    let refreshed = svc
        .refresh_repo(&GitRepoBindingId(id), &tenant_id, &owner)
        .await;
    Ok(match refreshed {
        Ok(_) => Json(json!({ "success": true })).into_response(),
        Err(e) => git_repo_failure(e),
    })
}

// ============================================================================
// Webhook endpoint
// ============================================================================

/// What `POST /v1/webhooks/git` hands a request that carries a secret and a
/// signature header: the binding's HMAC check and, on a push, the refresh
/// (ADR-081 SD3). The daemon's is its [`GitRepoService`]; the route holds
/// this one call rather than the whole `AppState` (aegis-architecture
/// ITEM-98).
#[async_trait::async_trait]
pub(crate) trait GitWebhookReceiver: Send + Sync {
    async fn handle_webhook(
        &self,
        secret: &str,
        auth: &WebhookAuth,
        event: Option<&str>,
        payload: &[u8],
    ) -> Result<(), GitRepoError>;
}

#[async_trait::async_trait]
impl GitWebhookReceiver for GitRepoService {
    async fn handle_webhook(
        &self,
        secret: &str,
        auth: &WebhookAuth,
        event: Option<&str>,
        payload: &[u8],
    ) -> Result<(), GitRepoError> {
        GitRepoService::handle_webhook(self, secret, auth, event, payload).await
    }
}

/// The git webhook route's own narrow state: the receiver, or `None` on a
/// node with no git repository service.
#[derive(Clone)]
pub(crate) struct GitWebhookState {
    pub(crate) receiver: Option<Arc<dyn GitWebhookReceiver>>,
}

/// `POST /v1/webhooks/git` (ADR-081 Wave A3), merged into the daemon router
/// by `router::create_router` beneath the same layers as every other route.
/// HMAC-authenticated and exempt from the Keycloak JWT check via
/// `EXEMPT_PATH_PREFIXES` ("/v1/webhooks"). Audit 002 §4.21: the body is
/// capped at `MAX_WEBHOOK_BODY_BYTES`.
pub(crate) fn git_webhook_router(state: GitWebhookState) -> Router {
    Router::new()
        .route(
            "/v1/webhooks/git",
            post(webhook_git_repo).layer(DefaultBodyLimit::max(MAX_WEBHOOK_BODY_BYTES)),
        )
        .with_state(state)
}

/// `POST /v1/webhooks/git` — inbound git push webhook.
///
/// Authentication: HMAC signature verified against the binding's stored
/// `webhook_secret`. Supports GitHub (`X-Hub-Signature-256`), GitLab
/// (`X-Gitlab-Token`), and Bitbucket (`X-Hub-Signature`) formats.
/// **No JWT is required** — the path is exempt via
/// `EXEMPT_PATH_PREFIXES` in the keycloak middleware.
///
/// Audit 002 §4.13: the per-binding `webhook_secret` MUST be supplied
/// via the `X-Aegis-Webhook-Secret` header — never in the URL path.
/// URL paths leak through proxy access logs, OTLP spans, and tracing
/// middleware, turning the secret into a bearer token observable to
/// any log reader.
///
/// The headers are checked first: a request with no secret or no
/// recognised signature header is answered 401 whether or not this node
/// has a git repository service, and only then is the service looked up
/// (ADR-081 SD3; aegis-architecture ITEM-98).
pub(crate) async fn webhook_git_repo(
    State(state): State<GitWebhookState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let request = webhook_request(&headers)?;
    let receiver = state.receiver.clone().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error": "git repo service not configured"})),
    ))?;

    match receiver
        .handle_webhook(
            &request.secret,
            &request.auth,
            request.event.as_deref(),
            &body,
        )
        .await
    {
        Ok(()) => Ok((StatusCode::ACCEPTED, Json(json!({ "received": true })))),
        Err(e) => Err(git_repo_error_response(e)),
    }
}

/// What a webhook request presents: the binding's secret, the signature and
/// the provider it names, and the event it reports (`X-GitHub-Event`,
/// `X-Gitlab-Event`, `X-Event-Key`).
pub(crate) struct WebhookRequest {
    pub(crate) secret: String,
    pub(crate) auth: WebhookAuth,
    pub(crate) event: Option<String>,
}

/// The [`WebhookRequest`] `headers` carry. A request with no secret or no
/// recognised signature header is answered 401 before any binding is
/// looked up (ADR-081 SD3).
fn webhook_request(
    headers: &HeaderMap,
) -> Result<WebhookRequest, (StatusCode, Json<serde_json::Value>)> {
    let secret = headers
        .get("x-aegis-webhook-secret")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "error": "missing X-Aegis-Webhook-Secret header"
                })),
            )
        })?;

    let auth = match detect_webhook_auth(headers) {
        Some(a) => a,
        None => {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "error": "missing or unrecognized webhook signature header"
                })),
            ));
        }
    };

    let event = ["x-github-event", "x-gitlab-event", "x-event-key"]
        .iter()
        .find_map(|name| headers.get(*name).and_then(|v| v.to_str().ok()))
        .map(str::to_string);
    Ok(WebhookRequest {
        secret,
        auth,
        event,
    })
}

fn detect_webhook_auth(headers: &HeaderMap) -> Option<WebhookAuth> {
    if let Some(v) = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok())
    {
        return Some(WebhookAuth {
            provider: WebhookProvider::GitHub,
            signature: v.to_string(),
        });
    }
    if let Some(v) = headers.get("x-gitlab-token").and_then(|v| v.to_str().ok()) {
        return Some(WebhookAuth {
            provider: WebhookProvider::GitLab,
            signature: v.to_string(),
        });
    }
    if let Some(v) = headers.get("x-hub-signature").and_then(|v| v.to_str().ok()) {
        return Some(WebhookAuth {
            provider: WebhookProvider::Bitbucket,
            signature: v.to_string(),
        });
    }
    None
}

// ============================================================================
// B2 — Canvas git-write handlers (ADR-106 Wave B2)
// ============================================================================

/// `POST /v1/storage/git/:id/commit` — stage workdir + commit on HEAD.
///
/// Body: `{ "message": string }`. Author identity is resolved from the
/// JWT (email → name via local-part fallback — see [`commit_author`]).
/// Response: `200 OK` with `{ "commit_sha": "..." }`.
pub(crate) async fn commit_git_repo(
    State(state): State<GitReposState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id): Path<Uuid>,
    Json(body): Json<CommitGitRepoRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:write")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let (author_name, author_email) = commit_author(Some(identity));
    let svc = git_repo_service(&state)?;

    let commit_sha = svc
        .commit(
            &GitRepoBindingId(id),
            &tenant_id,
            &owner,
            &body.message,
            &author_name,
            &author_email,
        )
        .await
        .map_err(git_repo_error_response)?;

    Ok(Json(json!({ "commit_sha": commit_sha })))
}

/// `POST /v1/storage/git/:id/push` — push current branch to remote.
///
/// Body: `{ "remote"?: string, "ref"?: string }` (defaults: `"origin"`
/// and the binding's current branch). Response: `204 No Content`.
pub(crate) async fn push_git_repo(
    State(state): State<GitReposState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id): Path<Uuid>,
    body: Option<Json<PushGitRepoRequest>>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:write")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let svc = git_repo_service(&state)?;

    let (remote, ref_name) = match body {
        Some(Json(b)) => (b.remote, b.ref_name),
        None => (None, None),
    };

    let pushed = svc
        .push(
            &GitRepoBindingId(id),
            &tenant_id,
            &owner,
            remote.as_deref(),
            ref_name.as_deref(),
        )
        .await;
    Ok(match pushed {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => git_repo_failure(e),
    })
}

/// `GET /v1/storage/git/:id/diff?staged=bool` — unified diff.
///
/// `staged=true` → HEAD-tree vs index; `staged=false` (default) →
/// index vs workdir. Response: `200 OK` with JSON body `{"diff": "..."}`.
/// The JSON envelope is required because downstream consumers (SEAL
/// gateway's `HttpClient`) JSON-parse every orchestrator response.
pub(crate) async fn diff_git_repo(
    State(state): State<GitReposState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id): Path<Uuid>,
    Query(query): Query<DiffGitRepoQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("volume:read")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant_id = tenant_for_request(Some(identity), workspace.as_ref().map(|w| &w.0));
    let owner = owner_of(identity);
    let svc = git_repo_service(&state)?;

    let diff_text = svc
        .diff(&GitRepoBindingId(id), &tenant_id, &owner, query.staged)
        .await
        .map_err(git_repo_error_response)?;

    Ok((
        StatusCode::OK,
        Json(serde_json::json!({ "diff": diff_text })),
    ))
}

#[cfg(test)]
mod request_tests {
    use super::*;

    #[test]
    fn create_git_repo_request_debug_does_not_print_the_url_credential() {
        let request: CreateGitRepoRequest = serde_json::from_str(
            r#"{"repo_url":"https://user:Mk7-create-request-pat-marker@github.com/o/r.git","label":"l"}"#,
        )
        .unwrap();
        let printed = format!("{request:?}");
        assert!(
            !printed.contains("Mk7-create-request-pat-marker"),
            "CreateGitRepoRequest's Debug printed the repository URL's credential: {printed}"
        );
        assert!(
            printed.contains("github.com"),
            "Debug lost the repository host: {printed}"
        );
    }

    fn binding_labelled(label: &str) -> GitRepoBinding {
        binding_of("https://github.com/example/site.git", label)
    }

    fn binding_of(address: &str, label: &str) -> GitRepoBinding {
        GitRepoBinding::new(
            aegis_orchestrator_core::domain::tenant::TenantId::consumer(),
            None,
            address.to_string(),
            Default::default(),
            None,
            aegis_orchestrator_core::domain::shared_kernel::VolumeId::new(),
            label.to_string(),
            aegis_orchestrator_core::domain::git_repo::CloneStrategy::Libgit2,
            false,
            None,
            None,
            None,
        )
    }

    /// A binding is answered with its note and whether its label can be
    /// mounted: one made before create checked the label is kept as it
    /// is, and answered `mountable: false` so the person can replace it.
    #[test]
    fn a_binding_is_answered_with_its_note_and_whether_its_label_mounts() {
        let mut binding = binding_labelled("site");
        binding.note = Some("docs site".into());
        let view = redacted_binding(&binding);
        assert_eq!(view["note"], serde_json::json!("docs site"), "{view}");
        assert_eq!(view["mountable"], serde_json::json!(true), "{view}");

        let view = redacted_binding(&binding_labelled("my site"));
        assert_eq!(view["mountable"], serde_json::json!(false), "{view}");
        assert_eq!(view["note"], serde_json::Value::Null, "{view}");
    }

    /// The answer says where the repository is, by its host and path. The
    /// binding keeps the whole address, which the clone uses.
    #[test]
    fn a_binding_is_answered_with_the_host_and_path_of_its_address() {
        for (stored, shown) in [
            (
                "https://mark-1:mark-2@git.example.invalid/o/r.git",
                "https://git.example.invalid/o/r.git",
            ),
            (
                "https://git.example.invalid/o/r.git?any=mark-3#mark-4",
                "https://git.example.invalid/o/r.git",
            ),
            (
                "git@git.example.invalid:o/r.git",
                "git@git.example.invalid:o/r.git",
            ),
            (
                "https://mark-5?x@git.example.invalid/o/r.git",
                "[unparseable-url]",
            ),
        ] {
            let binding = binding_of(stored, "site");
            let view = redacted_binding(&binding);
            assert_eq!(view["repo_url"], serde_json::json!(shown), "{view}");
            assert!(!view.to_string().contains("mark-"), "{view}");
            assert_eq!(binding.repo_url.expose(), stored);
        }
    }

    /// A removal whose cloned files are not deleted yet answers 202 and says
    /// so; one whose files are gone answers 200.
    #[test]
    fn a_removal_answers_202_while_the_cloned_files_are_not_deleted() {
        let (status, Json(body)) = deletion_response(VolumeDeletion::Owed);
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(
            body,
            serde_json::json!({
                "success": true,
                "status": "deleting",
                "message": "The cloned files are being deleted, with any work in them that was not pushed.",
            })
        );

        let (status, Json(body)) = deletion_response(VolumeDeletion::Deleted);
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({"success": true}));
    }

    /// The removal of a repository whose volume is attached answers 409 and
    /// the sentence.
    #[test]
    fn a_removal_answers_409_while_the_volume_is_attached() {
        let (status, Json(body)) = git_repo_error_response(GitRepoError::VolumeAttached);
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("try again"),
            "{body}"
        );
    }

    /// The removal of a repository whose volume work mounts answers 409 and
    /// the sentence that names the work.
    #[test]
    fn a_removal_answers_409_while_work_mounts_the_volume() {
        let held = GitRepoError::VolumeHeld("it is held by a step".to_string());
        let (status, Json(body)) = git_repo_error_response(held);
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "it is held by a step" }));
    }

    /// The person can name another credential, so they are told; a fault's
    /// own words are not.
    #[test]
    fn a_credential_git_cannot_use_is_told_to_its_person() {
        use crate::daemon::fault_answer::is_for_people;
        let told = git_repo_failure(GitRepoError::NotForGit(
            "mailbox credentials cannot be used for git authentication",
        ));
        assert_eq!(told.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(is_for_people(&told));
        let fault = git_repo_failure(GitRepoError::SecretResolutionFailed("pool-7f".into()));
        assert_eq!(fault.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!is_for_people(&fault));
    }

    /// A label that cannot be mounted is refused at create with 422 and
    /// the sentence.
    #[test]
    fn an_unmountable_label_is_answered_422() {
        let (status, Json(body)) =
            git_repo_error_response(GitRepoError::LabelNotMountable("my site".into()));
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("my site"),
            "{body}"
        );
    }

    /// A repository that is not used now is answered 409 with its sentence.
    #[test]
    fn a_repository_not_usable_now_is_answered_409_with_the_sentence() {
        let (status, Json(body)) = git_repo_error_response(GitRepoError::NotUsableNow);
        assert_eq!(
            (status, body),
            (
                StatusCode::CONFLICT,
                serde_json::json!({
                    "error": "This repository cannot be used in this workspace now."
                })
            )
        );
    }

    /// What was done although its repository has gone is answered 409 with
    /// its sentence, not as a repository that was never there.
    #[test]
    fn what_was_done_in_a_repository_that_has_gone_is_answered_409_with_the_sentence() {
        let (status, Json(body)) =
            git_repo_error_response(GitRepoError::DoneThenRemoved("The commit was made"));
        assert_eq!(
            (status, body),
            (
                StatusCode::CONFLICT,
                serde_json::json!({
                    "error": "The commit was made, but this repository has since been removed from this workspace."
                })
            )
        );
    }

    /// A git binding naming a credential that is not the caller's active
    /// one is answered 422 with the sentence (AEGIS ADR-136 G2a).
    #[test]
    fn a_credential_not_the_callers_is_answered_422_with_the_sentence() {
        let (status, Json(body)) = git_repo_error_response(GitRepoError::CredentialNotYours);
        assert_eq!(
            (status, body),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                serde_json::json!({
                    "error": "The credential named for this repository is not an active credential of yours."
                })
            ),
            "a credential not the caller's was not answered 422 with the sentence"
        );
    }

    /// The caller's own credential of another workspace is answered 422 with
    /// the sentence that says to add it here too (AEGIS ADR-136 G2, Update
    /// of 2026-12-30).
    #[test]
    fn a_credential_of_another_workspace_is_answered_422_with_what_to_do() {
        let (status, Json(body)) =
            git_repo_error_response(GitRepoError::CredentialInAnotherWorkspace);
        assert_eq!(
            (status, body),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                serde_json::json!({
                    "error": "The credential named for this repository was added in another workspace. Add it in this workspace too to use it here."
                })
            )
        );
    }

    /// A webhook with no signature header is answered 401 before any
    /// binding is looked up (ADR-081 SD3; aegis-architecture ITEM-98), and
    /// a signed one carries its provider and its event.
    #[test]
    fn a_webhook_without_a_signature_header_is_answered_401() {
        let mut headers = HeaderMap::new();
        headers.insert("x-aegis-webhook-secret", "s3cr3t".parse().unwrap());
        headers.insert("x-github-event", "push".parse().unwrap());
        let Err((status, Json(body))) = webhook_request(&headers) else {
            panic!("an unsigned webhook was admitted");
        };
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

        headers.insert("x-hub-signature-256", "sha256=00".parse().unwrap());
        let request = webhook_request(&headers).expect("a signed webhook");
        assert_eq!(request.auth.provider, WebhookProvider::GitHub);
        assert_eq!(request.event.as_deref(), Some("push"));
        assert_eq!(request.secret, "s3cr3t");
    }
}

#[cfg(test)]
#[path = "git_repo_workspace_tests.rs"]
mod git_repo_workspace_tests;

/// `POST /v1/webhooks/git` driven over HTTP through [`git_webhook_router`],
/// beneath the daemon's authentication stack and with no `AppState`
/// (ADR-081 SD3; aegis-architecture ITEM-98).
#[cfg(test)]
mod webhook_route_tests {
    use std::sync::Mutex;

    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    use super::*;
    use crate::daemon::handlers::test_support::{identity_provider, serve};

    const SECRET: &str = "Wr9-binding-webhook-secret";

    /// One binding's webhook as the service checks it: the presented secret
    /// must be the binding's and the signature must verify over the body.
    /// Each event it accepts is recorded.
    #[derive(Default)]
    struct OneBinding {
        accepted: Mutex<Vec<Option<String>>>,
    }

    #[async_trait::async_trait]
    impl GitWebhookReceiver for OneBinding {
        async fn handle_webhook(
            &self,
            secret: &str,
            auth: &WebhookAuth,
            event: Option<&str>,
            payload: &[u8],
        ) -> Result<(), GitRepoError> {
            if secret != SECRET {
                return Err(GitRepoError::WebhookRejected(
                    "unknown webhook secret".into(),
                ));
            }
            if !aegis_orchestrator_core::application::git_repo_service::verify_webhook(
                auth,
                payload,
                SECRET.as_bytes(),
            ) {
                return Err(GitRepoError::WebhookRejected(
                    "hmac signature verification failed".into(),
                ));
            }
            self.accepted
                .lock()
                .unwrap()
                .push(event.map(str::to_string));
            Ok(())
        }
    }

    /// GitHub's `X-Hub-Signature-256` over `body` with the binding's secret.
    fn github_signature(body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
        mac.update(body);
        format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
    }

    /// Serve the webhook route over `receiver` beneath the daemon's
    /// authentication stack, whose IAM layer knows no token: the route is
    /// reached only because `/v1/webhooks` is exempt from it.
    async fn serve_webhook(receiver: Option<Arc<dyn GitWebhookReceiver>>) -> String {
        serve(
            git_webhook_router(GitWebhookState { receiver }),
            Some(identity_provider(&[])),
            None,
        )
        .await
    }

    /// POST `body` to the webhook route with `headers`; the status and the
    /// JSON body (`Null` when not JSON).
    async fn post_webhook(
        base: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> (u16, serde_json::Value) {
        let mut request = reqwest::Client::new()
            .post(format!("{base}/v1/webhooks/git"))
            .body(body.to_vec());
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = request.send().await.expect("send the webhook");
        let status = response.status().as_u16();
        let body = response.json().await.unwrap_or(serde_json::Value::Null);
        (status, body)
    }

    const PUSH: &[u8] = br#"{"ref":"refs/heads/main"}"#;

    /// An unsigned webhook is answered 401 on a node with no git repository
    /// service, as on one with: its headers are checked before the service
    /// is looked up, so the node's configuration is not disclosed to an
    /// unauthenticated sender.
    #[tokio::test]
    async fn an_unsigned_webhook_is_answered_401_on_a_node_with_no_git_service() {
        let base = serve_webhook(None).await;
        let (status, body) = post_webhook(
            &base,
            &[
                ("x-aegis-webhook-secret", SECRET),
                ("x-github-event", "push"),
            ],
            PUSH,
        )
        .await;
        assert_eq!(
            status, 401,
            "an unsigned webhook was answered {status}: {body}"
        );
        let (status, body) = post_webhook(&base, &[("x-github-event", "push")], PUSH).await;
        assert_eq!(
            status, 401,
            "a webhook with no secret was answered {status}: {body}"
        );
    }

    /// An unsigned webhook is answered 401 and reaches no binding.
    #[tokio::test]
    async fn an_unsigned_webhook_is_answered_401_and_reaches_no_binding() {
        let binding = Arc::new(OneBinding::default());
        let base = serve_webhook(Some(binding.clone() as Arc<dyn GitWebhookReceiver>)).await;
        let (status, body) = post_webhook(
            &base,
            &[
                ("x-aegis-webhook-secret", SECRET),
                ("x-github-event", "push"),
            ],
            PUSH,
        )
        .await;
        assert_eq!(status, 401, "{body}");
        assert!(binding.accepted.lock().unwrap().is_empty());
    }

    /// A webhook whose signature does not verify over its body is answered
    /// 401 and refreshes nothing.
    #[tokio::test]
    async fn a_webhook_with_a_bad_signature_is_answered_401() {
        let binding = Arc::new(OneBinding::default());
        let base = serve_webhook(Some(binding.clone() as Arc<dyn GitWebhookReceiver>)).await;
        let signature = github_signature(br#"{"ref":"refs/heads/other"}"#);
        let (status, body) = post_webhook(
            &base,
            &[
                ("x-aegis-webhook-secret", SECRET),
                ("x-hub-signature-256", signature.as_str()),
                ("x-github-event", "push"),
            ],
            PUSH,
        )
        .await;
        assert_eq!(status, 401, "{body}");
        assert!(binding.accepted.lock().unwrap().is_empty());
    }

    /// A webhook signed over its body with the binding's secret reaches the
    /// service with its event and is answered 202.
    #[tokio::test]
    async fn a_signed_webhook_reaches_the_service() {
        let binding = Arc::new(OneBinding::default());
        let base = serve_webhook(Some(binding.clone() as Arc<dyn GitWebhookReceiver>)).await;
        let signature = github_signature(PUSH);
        let (status, body) = post_webhook(
            &base,
            &[
                ("x-aegis-webhook-secret", SECRET),
                ("x-hub-signature-256", signature.as_str()),
                ("x-github-event", "push"),
            ],
            PUSH,
        )
        .await;
        assert_eq!(status, 202, "{body}");
        assert_eq!(
            *binding.accepted.lock().unwrap(),
            vec![Some("push".to_string())]
        );
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Webhook HTTP Handler (BC-8 — ADR-021)
//!
//! | Method | Path | Auth | Handler |
//! |--------|------|------|---------|
//! | `POST` | `/v1/webhooks/{source}` | Stripe's signature, or the registered source's HMAC | [`webhook_handler`] |
//!
//! A source no workspace registered is refused with `401 secret_not_found`.

use axum::{
    extract::{Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;
use std::sync::Arc;
use tracing::{error, info, warn};

use crate::daemon::handlers::billing::{process_stripe_event, Unfinished};
use crate::daemon::state::AppState;
use aegis_orchestrator_core::presentation::webhook_guard::{WebhookAuthError, WebhookHmacGuard};

// ──────────────────────────────────────────────────────────────────────────────
// Request body types
// ──────────────────────────────────────────────────────────────────────────────

// ──────────────────────────────────────────────────────────────────────────────
// Helpers
// ──────────────────────────────────────────────────────────────────────────────

/// Maximum allowed clock skew between the Stripe webhook timestamp and our clock.
/// Matches Stripe's recommended 5-minute tolerance (see Finding 4.12).
pub(crate) const STRIPE_SIGNATURE_TOLERANCE_SECS: i64 = 300;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StripeSigError {
    /// Header missing required `t=` or `v1=` components, or t was not a valid integer.
    Malformed,
    /// HMAC could not be initialised with the provided secret.
    InvalidSecret,
    /// `|now - t| > STRIPE_SIGNATURE_TOLERANCE_SECS` — replay window exceeded.
    OutsideTolerance,
    /// Constant-time signature comparison failed.
    Mismatch,
}

/// Verify a Stripe webhook signature header against `body` using `secret`.
///
/// Implements Stripe's `Stripe-Signature` scheme:
///   `t=<unix-ts>,v1=<hex-hmac>`  — HMAC-SHA256 over `"<t>.<body>"`.
///
/// Hardening applied here (Findings 4.12 / 4.32):
/// 1. Signature compare uses [`subtle::ConstantTimeEq`] (no timing oracle).
/// 2. Timestamp must be within [`STRIPE_SIGNATURE_TOLERANCE_SECS`] of `now_unix`
///    (replay protection).
pub(crate) fn verify_stripe_signature(
    header: &str,
    body: &[u8],
    secret: &str,
    now_unix: i64,
) -> Result<(), StripeSigError> {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    use subtle::ConstantTimeEq;
    type HmacSha256 = Hmac<Sha256>;

    let mut timestamp = "";
    let mut sig_v1 = "";
    for part in header.split(',') {
        if let Some(t) = part.strip_prefix("t=") {
            timestamp = t;
        } else if let Some(v) = part.strip_prefix("v1=") {
            sig_v1 = v;
        }
    }

    if timestamp.is_empty() || sig_v1.is_empty() {
        return Err(StripeSigError::Malformed);
    }

    let ts: i64 = timestamp.parse().map_err(|_| StripeSigError::Malformed)?;

    if (now_unix - ts).abs() > STRIPE_SIGNATURE_TOLERANCE_SECS {
        return Err(StripeSigError::OutsideTolerance);
    }

    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).map_err(|_| StripeSigError::InvalidSecret)?;
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body);
    let expected = hex::encode(mac.finalize().into_bytes());

    // Constant-time compare on the hex bytes. Length mismatch yields ct_eq == 0.
    if expected.as_bytes().ct_eq(sig_v1.as_bytes()).into() {
        Ok(())
    } else {
        Err(StripeSigError::Mismatch)
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Handlers
// ──────────────────────────────────────────────────────────────────────────────

/// What Stripe is told of an event. On anything but a success it sends the
/// event again, for up to three days; why is for our log.
fn stripe_answer(event_type: &str, event_id: &str, outcome: Result<(), Unfinished>) -> Response {
    match outcome {
        Ok(()) => (StatusCode::OK, Json(json!({ "received": true }))).into_response(),
        Err(e) => {
            error!(
                error = %e,
                event_type,
                event_id,
                "A Stripe event was not finished; it is to be sent again"
            );
            let again = "Not processed. Please send the event again.";
            crate::daemon::fault_answer::for_people((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": again })),
            ))
        }
    }
}

/// `POST /v1/webhooks/{source}` — HMAC-SHA256 verified
///
/// Accepts a raw webhook payload from an external system. The `source` path
/// parameter identifies the webhook source (e.g. `"github"`, `"stripe"`).
///
/// `stripe` is verified with Stripe's signature. Any other source is served
/// only if a tenant registered it (`/v1/webhook-sources`): the delivery is
/// verified by [`WebhookHmacGuard::from_request`] (`X-Aegis-Signature:
/// sha256=<hex>`) against that registration's secret and starts the
/// registration's workflow. A source nobody registered is answered 401
/// `secret_not_found`, and the refusal is logged.
pub(crate) async fn webhook_handler(
    State(state): State<Arc<AppState>>,
    req: Request,
) -> impl IntoResponse {
    // Extract source from the URI path: /v1/webhooks/{source}
    let source = req
        .uri()
        .path()
        .strip_prefix("/v1/webhooks/")
        .unwrap_or("")
        .to_string();

    let headers = req.headers().clone();

    // ── Stripe webhook: use Stripe signature verification ────────────────────
    // Stripe sends `Stripe-Signature` header, not `X-Aegis-Signature`.
    // Verify using HMAC-SHA256 with the Stripe webhook secret from BillingConfig.
    if source == "stripe" {
        let stripe_sig = match headers
            .get("stripe-signature")
            .and_then(|v| v.to_str().ok())
        {
            Some(s) => s.to_string(),
            None => {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({ "error": "Missing Stripe-Signature header" })),
                )
                    .into_response();
            }
        };

        let body_bytes = match axum::body::to_bytes(req.into_body(), 1_048_576).await {
            Ok(b) => b,
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "Failed to read request body" })),
                )
                    .into_response();
            }
        };

        // Verify Stripe signature: extract timestamp and v1 signature from header
        let webhook_secret = state.billing_config.as_ref().and_then(|c| {
            use aegis_orchestrator_core::domain::node_config::resolve_env_value;
            c.stripe_webhook_secret
                .as_ref()
                .and_then(|s| resolve_env_value(s.expose()).ok())
        });

        let webhook_secret = match webhook_secret {
            Some(s) if !s.is_empty() => s,
            _ => {
                warn!("Stripe webhook secret not configured");
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({ "error": "Stripe webhook secret not configured" })),
                )
                    .into_response();
            }
        };

        // Verify Stripe signature with constant-time compare and replay tolerance.
        let now_unix = chrono::Utc::now().timestamp();
        match verify_stripe_signature(&stripe_sig, &body_bytes, &webhook_secret, now_unix) {
            Ok(()) => {}
            Err(StripeSigError::Malformed) => {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({ "error": "Malformed Stripe-Signature header" })),
                )
                    .into_response();
            }
            Err(StripeSigError::InvalidSecret) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "Invalid webhook secret" })),
                )
                    .into_response();
            }
            Err(StripeSigError::OutsideTolerance) => {
                warn!("Stripe webhook timestamp outside tolerance window — possible replay");
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({ "error": "Stripe signature timestamp outside tolerance" })),
                )
                    .into_response();
            }
            Err(StripeSigError::Mismatch) => {
                warn!("Stripe webhook signature mismatch");
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({ "error": "Invalid Stripe signature" })),
                )
                    .into_response();
            }
        }

        // Signature verified — process Stripe event
        let body_str = String::from_utf8_lossy(&body_bytes).to_string();
        let event = match serde_json::from_str::<serde_json::Value>(&body_str) {
            Ok(event) => event,
            Err(e) => {
                warn!(error = %e, "A signed Stripe event is not JSON; nothing is changed");
                return stripe_answer("unknown", "unknown", Ok(()));
            }
        };
        let event_type = event
            .get("type")
            .and_then(|t| t.as_str())
            .unwrap_or("unknown");
        let data = event
            .get("data")
            .and_then(|d| d.get("object"))
            .cloned()
            .unwrap_or_default();
        let event_id = event
            .get("id")
            .and_then(|id| id.as_str())
            .unwrap_or("unknown");
        info!(event_type, event_id, "Processing Stripe webhook event");

        let outcome = process_stripe_event(&state, event_type, &data).await;
        return stripe_answer(event_type, event_id, outcome);
    }

    // ── HMAC verification (non-Stripe webhooks) ─────────────────────────────
    //
    // Audit 002 §4.1 / §4.2: webhooks are unauthenticated, so the
    // owning tenant comes from the registration table — never from
    // caller-supplied headers. Enumerate every tenant that has
    // registered this source name and let the guard try each
    // `(tenant, source)` secret with constant-time compare.
    // AEGIS ADR-157 D4: a source a tenant registered (/v1/webhook-sources)
    // is verified with its stored secret and starts its own workflow.
    if let Some(sources) = state.webhook_sources.clone() {
        let tenants = sources.tenants_for(&source).await;
        if !tenants.is_empty() {
            return registered_delivery(
                &DeliveryState::of(&state),
                sources,
                &source,
                &tenants,
                &headers,
                req,
            )
            .await;
        }
    }

    // No tenant registered this source, so no sender can be verified: the
    // delivery is refused as unauthenticated, and logged.
    unregistered_source(&source).into_response()
}

/// POST /v1/stimuli, the stimulus router's deterministic route (ADR-021).
///
/// The run acts as the token's person in the token's tenant; the body names
/// no person. 202 for a stimulus that started its run, 200 with the first
/// answer for a repeated key, 4xx or 5xx `{error, reason, retryable}` for a
/// refusal.
pub(crate) async fn ingest_stimulus_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: aegis_orchestrator_core::presentation::keycloak_auth::ScopeGuard,
    identity: Option<axum::extract::Extension<aegis_orchestrator_core::domain::iam::UserIdentity>>,
    workspace: Option<axum::extract::Extension<aegis_orchestrator_core::domain::tenant::TenantId>>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    ingest_stimulus(
        &state.stimulus_router,
        scope_guard,
        identity,
        workspace,
        body,
    )
    .await
}

/// [`ingest_stimulus_handler`]'s answer over the stimulus router alone, so a
/// test drives the route beneath the daemon's request-authentication stack
/// without a whole `AppState` (aegis-architecture ITEM-63).
pub(crate) async fn ingest_stimulus(
    router: &aegis_orchestrator_core::application::stimulus_router::StimulusRouter,
    scope_guard: aegis_orchestrator_core::presentation::keycloak_auth::ScopeGuard,
    identity: Option<axum::extract::Extension<aegis_orchestrator_core::domain::iam::UserIdentity>>,
    workspace: Option<axum::extract::Extension<aegis_orchestrator_core::domain::tenant::TenantId>>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use aegis_orchestrator_core::application::stimulus_router::{
        retryable, StimulusAnswer, StimulusRequest,
    };
    let refuse = |status: StatusCode, error: &str, reason: String| {
        let body = json!({ "error": error, "reason": reason, "retryable": retryable(error) });
        (status, Json(body)).into_response()
    };
    if let Err((status, _)) = scope_guard.require("stimulus:ingest") {
        return refuse(
            status,
            "insufficient_scope",
            "This token may not send stimuli (scope `stimulus:ingest`).".to_string(),
        );
    }
    let Some(axum::extract::Extension(person)) = identity else {
        return refuse(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "A stimulus is sent with a person's token; this request names none.".to_string(),
        );
    };
    let request: StimulusRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(e) => {
            return refuse(
                StatusCode::BAD_REQUEST,
                "invalid_stimulus",
                format!("The body is not a stimulus: {e}"),
            )
        }
    };
    let tenant = crate::daemon::handlers::tenant_for_request(
        Some(&person),
        workspace.as_ref().map(|w| &w.0),
    );
    match router.route(&tenant, &person, request).await {
        Ok(StimulusAnswer::Accepted(receipt)) => {
            info!(tenant = %tenant, stimulus = %receipt.stimulus_id,
                execution = %receipt.workflow_execution_id, "a stimulus started its workflow");
            let location = format!("/v1/workflows/executions/{}", receipt.workflow_execution_id);
            (
                StatusCode::ACCEPTED,
                [(axum::http::header::LOCATION, location)],
                Json(receipt),
            )
                .into_response()
        }
        Ok(StimulusAnswer::Repeated(receipt)) => (StatusCode::OK, Json(receipt)).into_response(),
        Err(refusal) => {
            let mut body = json!({
                "error": refusal.error,
                "reason": refusal.reason,
                "retryable": refusal.retryable(),
            });
            if let Some(run) = refusal.run {
                body["workflow_execution_id"] = json!(run.workflow_execution_id);
                body["html_url"] = json!(run.html_url);
            }
            let status = StatusCode::from_u16(refusal.status).unwrap_or(StatusCode::BAD_REQUEST);
            (status, Json(body)).into_response()
        }
    }
}

/// The answer to a delivery for a source no tenant registered: 401
/// `secret_not_found`, logged by the webhook guard's refusal (the source's
/// name, never the body or a signature).
fn unregistered_source(source: &str) -> axum::response::Response {
    WebhookAuthError::SecretNotFound {
        source: source.to_string(),
    }
    .into_response()
}

// ──────────────────────────────────────────────────────────────────────────────
// Regression tests — Findings 4.12 / 4.32 (security-audits/002 §4.12, §4.32)
// ──────────────────────────────────────────────────────────────────────────────
/// What a delivery to a registered source is decided with, apart from the
/// source itself: the daemon's own state, borrowed, so a test drives the
/// whole path without an `AppState`.
struct DeliveryState<'a> {
    webhook_digests:
        &'a Arc<dyn aegis_orchestrator_core::infrastructure::seal::nonce_store::NonceStore>,
    webhook_deliveries:
        &'a Arc<dyn aegis_orchestrator_core::infrastructure::seal::nonce_store::NonceStore>,
    person_tiers:
        &'a Option<Arc<dyn aegis_orchestrator_core::application::person_tier::PersonTiers>>,
    start_workflow_execution_use_case:
        &'a dyn aegis_orchestrator_core::application::start_workflow_execution::StartWorkflowExecutionUseCase,
}

impl<'a> DeliveryState<'a> {
    fn of(state: &'a AppState) -> Self {
        Self {
            webhook_digests: &state.webhook_digests,
            webhook_deliveries: &state.webhook_deliveries,
            person_tiers: &state.person_tiers,
            start_workflow_execution_use_case: &*state.start_workflow_execution_use_case,
        }
    }
}

/// AEGIS ADR-157 D4: a delivery is accepted once. GitHub names each one in
/// X-GitHub-Delivery; a source that names none is not checked. `Ok` carries
/// the key a named delivery was recorded by, so a delivery that is then not
/// accepted can release it (aegis-architecture ITEM-14); `Err` is the
/// refusal to answer.
#[allow(clippy::result_large_err)]
async fn accept_once(
    state: &DeliveryState<'_>,
    source: &str,
    tenant: &aegis_orchestrator_core::domain::shared_kernel::TenantId,
    headers: &HeaderMap,
) -> Result<Option<String>, axum::response::Response> {
    let Some(delivery) = headers
        .get("x-github-delivery")
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
    else {
        return Ok(None);
    };
    use aegis_orchestrator_core::infrastructure::seal::nonce_store::NonceOutcome;
    let key = format!("webhook:{source}:{}:{delivery}", tenant.as_str());
    match state.webhook_deliveries.record(&key).await {
        Ok(NonceOutcome::Fresh) => Ok(Some(key)),
        Ok(NonceOutcome::Replay) => Err(
            (
                StatusCode::CONFLICT,
                Json(json!({ "error": "replayed_delivery", "message": "this delivery was already accepted" })),
            )
                .into_response(),
        ),
        Err(e) => {
            tracing::warn!(error = %e, "could not record a webhook delivery; refusing it");
            Err(
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({ "error": "delivery_store_unavailable" })),
                )
                    .into_response(),
            )
        }
    }
}

/// A delivery to a registered source (AEGIS ADR-157 D4): verified against the
/// stored secret of each tenant that registered the name, accepted once,
/// then the source's event filter and input map decide what it starts. The
/// run acts as the source's owner in the source's tenant, as a schedule's
/// does, so a gated step waits for that person's approval.
async fn registered_delivery(
    state: &DeliveryState<'_>,
    sources: Arc<
        aegis_orchestrator_core::application::webhook_source_service::WebhookSourceService,
    >,
    source: &str,
    tenants: &[aegis_orchestrator_core::domain::shared_kernel::TenantId],
    headers: &HeaderMap,
    req: Request,
) -> axum::response::Response {
    let read = aegis_orchestrator_core::application::webhook_source_service::DeliverySources::new(
        sources.as_ref(),
    );
    let guard = match WebhookHmacGuard::from_request(req, &read, tenants).await {
        Ok(g) => g,
        Err(e) => return e.into_response(),
    };
    // Before anything of the delivery is recorded, and after its signature,
    // so that only the source's own sender is told.
    if let Some(refused) = refused_while_suspended(sources.as_ref(), &guard).await {
        return refused;
    }
    // The same signed body is accepted once per (tenant, source) for 24
    // hours, whatever unsigned headers it carries (aegis-architecture
    // ITEM-14): a replay answers 409 and starts nothing.
    if let Err(replayed) = guard.accept_once(state.webhook_digests.as_ref()).await {
        return replayed.into_response();
    }
    let delivery = match accept_once(state, source, &guard.tenant_id, headers).await {
        Ok(delivery) => delivery,
        Err(refused) => {
            guard.release(state.webhook_digests.as_ref()).await;
            return refused;
        }
    };
    let answer =
        start_registered_delivery(state, sources.as_ref(), &read, source, &guard, headers).await;
    settle_delivery(
        answer,
        &guard,
        state.webhook_digests.as_ref(),
        state.webhook_deliveries.as_ref(),
        delivery.as_deref(),
    )
    .await
}

/// The answer to a delivery while its source's workspace is suspended, so
/// that the sender can see why nothing starts (ADR-111, Update
/// `a-plan-ends-2026-12-23`, E4): 402 `colony_suspended` for a team nothing
/// pays for, and for a workspace an operator suspended what every way in
/// answers, 403 `tenant_suspended`. `None` while the workspace is open.
async fn refused_while_suspended(
    sources: &aegis_orchestrator_core::application::webhook_source_service::WebhookSourceService,
    guard: &WebhookHmacGuard,
) -> Option<axum::response::Response> {
    use aegis_orchestrator_core::application::tenant_standing::TenantRefusal;
    use aegis_orchestrator_core::application::workspace_suspension::SuspendedBy;
    let suspension = match sources.suspension(&guard.tenant_id).await {
        Ok(suspension) => suspension?,
        Err(e) => {
            error!(source = %guard.source, tenant = %guard.tenant_id, error = %e,
                "whether a webhook source's workspace is suspended could not be read");
            let body = json!({ "error": "unavailable",
                "message": "the webhook source's workspace could not be read; send the delivery again" });
            return Some((StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response());
        }
    };
    info!(source = %guard.source, tenant = %guard.tenant_id, reason = suspension.sentence(),
        "webhook delivery refused: its source's workspace is suspended");
    Some(match suspension.by {
        SuspendedBy::Operator => TenantRefusal::Suspended.into_response(),
        SuspendedBy::Plan => {
            let body = json!({
                "error": "colony_suspended",
                "message": suspension.sentence(),
                "reason": aegis_orchestrator_core::domain::team::SUSPENSION_REASON,
            });
            (StatusCode::PAYMENT_REQUIRED, Json(body)).into_response()
        }
    })
}

/// Settles a delivery's records with its answer (aegis-architecture
/// ITEM-14): a delivery answered with anything but success was not
/// accepted, so its body digest and its delivery id are released and the
/// sender's retry of the same signed body is taken as new. An accepted
/// delivery (202, or 200 when its source ignores it) stays recorded.
async fn settle_delivery(
    answer: axum::response::Response,
    guard: &WebhookHmacGuard,
    digests: &dyn aegis_orchestrator_core::infrastructure::seal::nonce_store::NonceStore,
    deliveries: &dyn aegis_orchestrator_core::infrastructure::seal::nonce_store::NonceStore,
    delivery: Option<&str>,
) -> axum::response::Response {
    if answer.status().is_success() {
        return answer;
    }
    guard.release(digests).await;
    if let Some(key) = delivery {
        if let Err(e) = deliveries.forget(key).await {
            warn!(error = %e, "could not release a webhook delivery id that was not accepted");
        }
    }
    answer
}

/// What a registered delivery that passed its replay checks starts: the
/// source's event filter and input map decide, and the run acts as the
/// source's owner in the source's tenant. `read` is what the delivery was
/// verified with: a source that has another secret by now starts nothing
/// (aegis-architecture ITEM-506).
async fn start_registered_delivery(
    state: &DeliveryState<'_>,
    sources: &aegis_orchestrator_core::application::webhook_source_service::WebhookSourceService,
    read: &aegis_orchestrator_core::application::webhook_source_service::DeliverySources<'_>,
    source: &str,
    guard: &WebhookHmacGuard,
    headers: &HeaderMap,
) -> axum::response::Response {
    use aegis_orchestrator_core::application::webhook_source_service::WebhookSourceError;
    use aegis_orchestrator_core::domain::webhook_source::Delivery;
    let verified = read.verified(&guard.tenant_id, source, guard.key_version);
    let registered = match verified.await {
        Ok(s) => s,
        Err(e @ WebhookSourceError::ChangedMeanwhile(_)) => {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": "source_changed", "message": e.to_string() })),
            )
                .into_response()
        }
        Err(WebhookSourceError::Unavailable(_) | WebhookSourceError::Repository(_)) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "unavailable",
                    "message": "the webhook source could not be read; send the delivery again" })),
            )
                .into_response()
        }
        Err(e) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "unknown_source", "message": e.to_string() })),
            )
                .into_response()
        }
    };
    // The run acts as the source's owner, so an owner who has left the
    // source's team starts nothing more in it, as a schedule's fire does
    // (aegis-architecture ITEM-329). The refusal is not success, so the
    // delivery's records are released (`settle_delivery`).
    if let Some(sentence) = sources.owner_left(&registered).await {
        warn!(source = %source, tenant = %guard.tenant_id, reason = %sentence,
            "webhook delivery refused: its source's owner may not act in its workspace");
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "source_owner_left", "message": sentence })),
        )
            .into_response();
    }
    let names: std::collections::BTreeMap<String, String> = headers
        .iter()
        .filter_map(|(k, v)| {
            Some((
                k.as_str().to_ascii_lowercase(),
                v.to_str().ok()?.to_string(),
            ))
        })
        .collect();
    let payload: serde_json::Value =
        serde_json::from_slice(&guard.body).unwrap_or(serde_json::Value::Null);
    match registered.spec.delivery(&names, &payload) {
        Delivery::Ignored(why) => {
            info!(source = %source, tenant = %guard.tenant_id, reason = %why, "webhook delivery ignored by its source");
            (StatusCode::OK, Json(json!({ "ignored": why }))).into_response()
        }
        Delivery::Start { workflow, input } => {
            // The owner acts at their tier now (AEGIS ADR-081, Update of
            // 2026-12-12).
            let tier =
                match (state.person_tiers.as_deref(), registered.owner.kind) {
                    (
                        Some(tiers),
                        aegis_orchestrator_core::domain::schedule::OwnerKind::ConsumerUser,
                    ) => match tiers.tier_of(&registered.owner.sub).await {
                        Ok(tier) => tier,
                        Err(e) => return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({ "error": "source_owner_tier", "message": e.to_string() })),
                        )
                            .into_response(),
                    },
                    _ => aegis_orchestrator_core::domain::iam::ZaruTier::Free,
                };
            let owner = match registered.owner.to_identity(&guard.tenant_id, tier) {
                Ok(o) => o,
                Err(e) => {
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({ "error": "source_owner", "message": e })),
                    )
                        .into_response()
                }
            };
            let request = webhook_start_request(workflow.clone(), input, &guard.tenant_id);
            match state
                .start_workflow_execution_use_case
                .start_execution_for_tenant(&guard.tenant_id, request, Some(&owner))
                .await
            {
                Ok(started) => {
                    info!(source = %source, tenant = %guard.tenant_id, workflow = %workflow,
                        execution = %started.execution_id, "webhook delivery started its workflow");
                    (
                        StatusCode::ACCEPTED,
                        Json(json!({ "workflow": workflow, "workflow_execution_id": started.execution_id })),
                    )
                        .into_response()
                }
                Err(e) => (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({ "error": "workflow_not_started", "message": e.to_string() })),
                )
                    .into_response(),
            }
        }
    }
}

/// The start a registered webhook delivery asks for: the source's workflow in
/// the source's tenant, its agent states in the agent runtime's context, as
/// a schedule's are (AEGIS security-audits/015, F). The run acts as the
/// source's owner, the identity it is started with; the context is never
/// derived from that owner.
fn webhook_start_request(
    workflow: String,
    input: serde_json::Value,
    tenant_id: &aegis_orchestrator_core::domain::tenant::TenantId,
) -> aegis_orchestrator_core::application::start_workflow_execution::StartWorkflowExecutionRequest {
    aegis_orchestrator_core::application::start_workflow_execution::StartWorkflowExecutionRequest {
        key_scopes: None,
        // A webhook's start carries no workload initiator (AEGIS ADR-164 W9).
        workload_initiator: None,
        seal_attestation: None,
        workflow_id: workflow,
        input,
        // Its input counts as the owner's, who registered what it starts and
        // holds its secret, as a schedule's does (AEGIS ADR-164, zaru Q-127).
        blackboard: None,
        version: None,
        tenant_id: Some(tenant_id.clone()),
        security_context_name: Some("aegis-system-agent-runtime".to_string()),
        intent: None,
    }
}

#[cfg(test)]
mod webhook_start_tests {
    use super::*;

    /// AEGIS security-audits/015, F: a webhook-started workflow's agent
    /// states run in the agent runtime's context, not the operator's.
    #[test]
    fn a_webhook_started_workflows_agent_states_run_as_the_owner_in_agent_runtime_not_operator() {
        let tenant = aegis_orchestrator_core::domain::tenant::TenantId::consumer();
        let request = webhook_start_request("triage".to_string(), serde_json::json!({}), &tenant);
        assert_eq!(
            request.security_context_name.as_deref(),
            Some("aegis-system-agent-runtime")
        );
        assert_eq!(request.tenant_id, Some(tenant));
        // Nothing on its record keeps the run from counting as its owner's.
        assert_eq!(request.blackboard, None);
    }
}

#[cfg(test)]
mod stripe_answer_tests {
    use super::*;

    async fn told(outcome: Result<(), Unfinished>) -> (u16, String) {
        let answer = stripe_answer("customer.subscription.updated", "evt_1", outcome);
        let status = answer.status().as_u16();
        let body = axum::body::to_bytes(answer.into_body(), usize::MAX)
            .await
            .expect("read the answer");
        (status, String::from_utf8(body.to_vec()).expect("text"))
    }

    /// Stripe sends an event again unless it is answered with success. What
    /// went wrong is for the log.
    #[tokio::test]
    async fn an_event_that_was_not_finished_is_asked_for_again() {
        assert_eq!(told(Ok(())).await.0, 200);

        let cause = "connection to db-1:5432 refused";
        let (status, body) = told(Err(Unfinished::at("storing the plan")(cause))).await;
        assert_eq!(status, 500);
        assert!(!body.contains("db-1") && !body.contains("plan"), "{body}");
    }
}

#[cfg(test)]
mod stripe_signature_tests {
    use super::*;
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    type HmacSha256 = Hmac<Sha256>;

    const SECRET: &str = "whsec_test_signing_key";

    fn sign(ts: i64, body: &[u8], secret: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(ts.to_string().as_bytes());
        mac.update(b".");
        mac.update(body);
        let v1 = hex::encode(mac.finalize().into_bytes());
        format!("t={ts},v1={v1}")
    }

    /// A correctly-signed envelope inside the tolerance window must verify.
    #[test]
    fn valid_signature_inside_window_is_accepted() {
        let now = 1_700_000_000;
        let body = br#"{"type":"checkout.session.completed"}"#;
        let header = sign(now, body, SECRET);
        assert_eq!(verify_stripe_signature(&header, body, SECRET, now), Ok(()));
    }

    /// 4.12 regression: an envelope older than `STRIPE_SIGNATURE_TOLERANCE_SECS`
    /// must be rejected even though the HMAC is still arithmetically valid.
    /// Before the fix this returned Ok and enabled webhook replay.
    #[test]
    fn replay_outside_tolerance_window_is_rejected() {
        let signed_at = 1_700_000_000;
        let body = br#"{"type":"customer.subscription.updated"}"#;
        let header = sign(signed_at, body, SECRET);
        let now = signed_at + STRIPE_SIGNATURE_TOLERANCE_SECS + 1;
        assert_eq!(
            verify_stripe_signature(&header, body, SECRET, now),
            Err(StripeSigError::OutsideTolerance)
        );
        let now_future = signed_at - STRIPE_SIGNATURE_TOLERANCE_SECS - 1;
        assert_eq!(
            verify_stripe_signature(&header, body, SECRET, now_future),
            Err(StripeSigError::OutsideTolerance)
        );
    }

    /// 4.12 regression: a captured (header, body) pair re-sent inside the
    /// tolerance window verifies successfully (idempotency is the downstream
    /// handler's responsibility); but **outside** the window it is rejected.
    #[test]
    fn replay_inside_window_verifies_outside_window_does_not() {
        let signed_at = 1_700_000_000;
        let body = br#"{"type":"checkout.session.completed","id":"evt_1"}"#;
        let header = sign(signed_at, body, SECRET);

        assert_eq!(
            verify_stripe_signature(&header, body, SECRET, signed_at + 30),
            Ok(())
        );

        assert_eq!(
            verify_stripe_signature(&header, body, SECRET, signed_at + 600),
            Err(StripeSigError::OutsideTolerance)
        );
    }

    /// 4.12 regression: tampering with the body invalidates the signature even
    /// when the original `(t, v1)` header is replayed inside the window.
    #[test]
    fn tampered_body_with_valid_old_signature_is_rejected() {
        let signed_at = 1_700_000_000;
        let original = br#"{"amount":1000}"#;
        let header = sign(signed_at, original, SECRET);
        let tampered = br#"{"amount":9999}"#;
        assert_eq!(
            verify_stripe_signature(&header, tampered, SECRET, signed_at),
            Err(StripeSigError::Mismatch)
        );
    }

    /// 4.32 regression: a signature differing by a single trailing character
    /// must be rejected. Constant-time compare handles this; this test pins
    /// behaviour against a tampered v1.
    #[test]
    fn tampered_signature_is_rejected_constant_time() {
        let signed_at = 1_700_000_000;
        let body = b"payload";
        let valid = sign(signed_at, body, SECRET);
        let mut bytes: Vec<u8> = valid.into_bytes();
        let last = bytes.last_mut().unwrap();
        *last = if *last == b'0' { b'1' } else { b'0' };
        let tampered = String::from_utf8(bytes).unwrap();
        assert_eq!(
            verify_stripe_signature(&tampered, body, SECRET, signed_at),
            Err(StripeSigError::Mismatch)
        );
    }

    /// 4.32 regression: signatures of the wrong length must be rejected
    /// (and must not panic in the constant-time compare).
    #[test]
    fn wrong_length_signature_is_rejected() {
        let signed_at = 1_700_000_000;
        let body = b"payload";
        let header_short = format!("t={signed_at},v1=deadbeef");
        let header_long = format!("t={signed_at},v1={}", "a".repeat(128));
        assert_eq!(
            verify_stripe_signature(&header_short, body, SECRET, signed_at),
            Err(StripeSigError::Mismatch)
        );
        assert_eq!(
            verify_stripe_signature(&header_long, body, SECRET, signed_at),
            Err(StripeSigError::Mismatch)
        );
    }

    /// Malformed headers (no `t=`, no `v1=`, non-numeric `t=`) are rejected
    /// without crashing.
    #[test]
    fn malformed_header_is_rejected() {
        let body = b"payload";
        assert_eq!(
            verify_stripe_signature("v1=deadbeef", body, SECRET, 0),
            Err(StripeSigError::Malformed)
        );
        assert_eq!(
            verify_stripe_signature("t=1700000000", body, SECRET, 1_700_000_000),
            Err(StripeSigError::Malformed)
        );
        assert_eq!(
            verify_stripe_signature("t=not-a-number,v1=deadbeef", body, SECRET, 0),
            Err(StripeSigError::Malformed)
        );
    }

    /// 4.32 CI gate: the Stripe verification path MUST NOT use raw `==` / `!=`
    /// on signature byte sequences. Grep our own source as a guard against
    /// future regressions.
    #[test]
    fn no_raw_eq_compare_in_stripe_verify_path() {
        let src = include_str!("stimulus.rs");
        let fn_start = src
            .find("pub(crate) fn verify_stripe_signature")
            .expect("verify_stripe_signature must exist");
        let fn_body = &src[fn_start..];
        // The function ends at the first closing brace in column 0.
        let fn_end = fn_body.find("\n}\n").expect("verify_stripe_signature ends");
        let fn_body = &fn_body[..fn_end];
        assert!(
            fn_body.contains("ct_eq("),
            "verify_stripe_signature must use ConstantTimeEq::ct_eq for signature compare"
        );
        assert!(
            !fn_body.contains("expected != sig_v1") && !fn_body.contains("expected == sig_v1"),
            "verify_stripe_signature must NOT use raw == / != on signature bytes"
        );
    }
}

#[cfg(test)]
mod unregistered_source_tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A delivery to a source no tenant registered has no sender to verify
    /// it against: it is refused as unauthenticated, and the refusal is
    /// logged (the source's name; never the body or a signature).
    #[test]
    fn a_delivery_to_an_unregistered_source_is_refused_and_logged() {
        let buf = Buf::default();
        let writer = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        let response =
            tracing::subscriber::with_default(subscriber, || unregistered_source("keycloak"));
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let logged = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(logged.contains("WARN"), "{logged}");
        assert!(logged.contains("secret_not_found"), "{logged}");
    }

    /// The handler reaches the refusal for every source that is neither
    /// Stripe nor registered: nothing between the registered-source branch
    /// and the refusal can answer first (a 503 there once preceded any
    /// signature check, from a stimulus service no build configures).
    #[test]
    fn webhook_handler_refuses_unregistered_sources_after_the_registered_branch() {
        let src = include_str!("stimulus.rs");
        let start = src.find("pub(crate) async fn webhook_handler(").unwrap();
        let end = start + src[start..].find("\n}\n").unwrap();
        let body = &src[start..end];
        let registered = body
            .find("registered_delivery(")
            .expect("registered branch");
        let tail = &body[registered..];
        assert!(
            !tail.contains("stimulus_service"),
            "webhook_handler consults the stimulus service after the registered branch"
        );
        let tail = tail.trim_end();
        assert!(
            tail.ends_with("unregistered_source(&source).into_response()"),
            "webhook_handler must end by refusing an unregistered source"
        );
    }

    /// aegis-architecture ITEM-14: a registered delivery is checked against
    /// the 24-hour record of the bodies already accepted for its (tenant,
    /// source), keyed on the verified HMAC, before it can start anything;
    /// a replay answers 409 and starts nothing.
    #[test]
    fn a_registered_delivery_is_accepted_once_by_its_body_before_it_starts_anything() {
        let src = include_str!("stimulus.rs");
        let start = src.find("async fn registered_delivery(").unwrap();
        let body = &src[start..];
        let once = body
            .find("guard.accept_once(state.webhook_digests.as_ref())")
            .expect("the record of accepted bodies is consulted");
        let started = body.find(".start_execution_for_tenant(").unwrap();
        assert!(
            once < started,
            "the replay check must come before the workflow starts"
        );
    }

    /// aegis-architecture ITEM-329: a delivery to a source in a team's
    /// workspace whose owner has left the team starts nothing: the owner's
    /// membership is read after the source and before the workflow starts,
    /// as a schedule's fire reads it.
    #[test]
    fn a_registered_delivery_reads_its_owners_membership_before_it_starts_anything() {
        let src = include_str!("stimulus.rs");
        let start = src.find("async fn start_registered_delivery(").unwrap();
        let body = &src[start..];
        let read = body
            .find("read.verified(&guard.tenant_id, source, ")
            .expect("the source is read");
        let left = body
            .find("sources.owner_left(&registered)")
            .expect("the owner's membership is read");
        let started = body.find(".start_execution_for_tenant(").unwrap();
        assert!(
            read < left && left < started,
            "the owner's membership must be read after the source and before the workflow starts"
        );
    }

    /// aegis-architecture ITEM-14 (s05's note of 2026-12-22): a delivery
    /// that passed the replay checks and was then not accepted (an unknown
    /// source, an owner who cannot act, a workflow that did not start) has
    /// its body digest and its delivery id released, so the sender's retry
    /// of the same signed body is taken as new; an accepted one stays
    /// recorded.
    #[tokio::test]
    async fn a_delivery_that_was_not_accepted_is_released_so_its_retry_is_new() {
        use aegis_orchestrator_core::infrastructure::seal::nonce_store::{
            InMemoryNonceStore, NonceOutcome,
        };
        let digests = InMemoryNonceStore::with_ttl(std::time::Duration::from_secs(3600));
        let deliveries = InMemoryNonceStore::with_ttl(std::time::Duration::from_secs(3600));
        let guard = WebhookHmacGuard {
            source: "ci".to_string(),
            tenant_id: aegis_orchestrator_core::domain::tenant::TenantId::consumer(),
            body: axum::body::Bytes::from_static(b"{}"),
            digest: "ab12".to_string(),
            key_version: 1,
        };
        let id = "webhook:ci:consumer:d-1";
        for failed in [
            StatusCode::NOT_FOUND,
            StatusCode::CONFLICT,
            StatusCode::UNPROCESSABLE_ENTITY,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert!(
                guard.accept_once(&digests).await.is_ok(),
                "the body is fresh before a {failed} answer"
            );
            assert_eq!(deliveries.record_now(id), NonceOutcome::Fresh);
            let answer = settle_delivery(
                failed.into_response(),
                &guard,
                &digests,
                &deliveries,
                Some(id),
            )
            .await;
            assert_eq!(answer.status(), failed);
        }
        assert!(guard.accept_once(&digests).await.is_ok());
        assert_eq!(deliveries.record_now(id), NonceOutcome::Fresh);
        let answer = settle_delivery(
            StatusCode::ACCEPTED.into_response(),
            &guard,
            &digests,
            &deliveries,
            Some(id),
        )
        .await;
        assert_eq!(answer.status(), StatusCode::ACCEPTED);
        assert!(
            matches!(
                guard.accept_once(&digests).await,
                Err(WebhookAuthError::ReplayedDelivery)
            ),
            "an accepted delivery stays recorded"
        );
        assert_eq!(deliveries.record_now(id), NonceOutcome::Replay);
    }

    /// aegis-architecture ITEM-14: every answer a registered delivery gives
    /// after its replay checks is settled against them.
    #[test]
    fn a_registered_delivery_settles_its_records_with_its_answer() {
        let src = include_str!("stimulus.rs");
        let start = src.find("async fn registered_delivery(").unwrap();
        let end = start + src[start..].find("\n}\n").unwrap();
        let body = &src[start..end];
        assert!(
            body.contains("settle_delivery("),
            "registered_delivery must settle its records with its answer"
        );
    }
}

/// aegis-architecture ITEM-63 (AEGIS ADR-021 clause 4): `POST /v1/stimuli`
/// driven over HTTP beneath the daemon's request-authentication stack
/// (`router::apply_request_auth_layers`, through `test_support::serve`):
/// no token and an invalid token are 401, a token without
/// `stimulus:ingest` is 403 `insufficient_scope`, and neither starts a run;
/// a token with it is 202 and starts the run in the token's tenant.
#[cfg(test)]
mod request_auth_tests {
    use std::sync::Arc;

    use aegis_orchestrator_core::application::start_workflow_execution::{
        StartWorkflowExecutionRequest, StartWorkflowExecutionUseCase, StartedWorkflowExecution,
    };
    use aegis_orchestrator_core::application::stimulus_router::{
        EphemeralRefusal, EphemeralVersion, EphemeralWorkflowVersions, Holder,
        InMemoryStimulusReceipts, ReceiptKey, StimulusReceipts, StimulusRouter,
    };
    use aegis_orchestrator_core::domain::iam::UserIdentity;
    use aegis_orchestrator_core::domain::tenant::TenantId;
    use aegis_orchestrator_core::presentation::keycloak_auth::ScopeGuard;
    use axum::extract::{Extension, State};
    use axum::routing::post;
    use axum::Router;

    use crate::daemon::handlers::test_support::{consumer, identity_provider, send, serve};

    /// Starts every run it is asked to, recording the tenant and workflow.
    #[derive(Default)]
    pub(super) struct Starts(pub(super) std::sync::Mutex<Vec<(TenantId, String)>>);

    #[async_trait::async_trait]
    impl StartWorkflowExecutionUseCase for Starts {
        async fn start_execution_for_tenant(
            &self,
            tenant_id: &TenantId,
            request: StartWorkflowExecutionRequest,
            _identity: Option<&UserIdentity>,
        ) -> anyhow::Result<StartedWorkflowExecution> {
            self.0
                .lock()
                .unwrap()
                .push((tenant_id.clone(), request.workflow_id.clone()));
            Ok(StartedWorkflowExecution {
                execution_id: "11111111-1111-4111-8111-111111111111".to_string(),
                workflow_id: request.workflow_id,
                workflow: "triage@1.0.0".to_string(),
                temporal_run_id: "run-1".to_string(),
                status: "running".to_string(),
                started_at: chrono::Utc::now(),
            })
        }
    }

    /// A route naming a registered workflow registers no inline spec.
    struct NoInlineSpecs;

    #[async_trait::async_trait]
    impl EphemeralWorkflowVersions for NoInlineSpecs {
        async fn register_ephemeral(
            &self,
            _tenant: &TenantId,
            _person: &UserIdentity,
            _spec: &str,
            _name: &str,
            _version: &str,
        ) -> Result<EphemeralVersion, EphemeralRefusal> {
            unreachable!("a named route registers no inline spec")
        }
    }

    async fn stimuli_route(
        State(router): State<Arc<StimulusRouter>>,
        scope_guard: ScopeGuard,
        identity: Option<Extension<UserIdentity>>,
        workspace: Option<Extension<TenantId>>,
        body: axum::body::Bytes,
    ) -> axum::response::Response {
        super::ingest_stimulus(&router, scope_guard, identity, workspace, body).await
    }

    async fn served(starts: Arc<Starts>, receipts: Arc<InMemoryStimulusReceipts>) -> String {
        let router = Arc::new(StimulusRouter::new(
            receipts,
            starts,
            Arc::new(NoInlineSpecs),
            None,
        ));
        let app = Router::new()
            .route("/v1/stimuli", post(stimuli_route))
            .with_state(router);
        serve(
            app,
            Some(identity_provider(&[
                ("sender", consumer("alice"), "openid stimulus:ingest"),
                ("reader", consumer("alice"), "openid workflow:list"),
            ])),
            None,
        )
        .await
    }

    fn stimulus() -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "source": "github",
            "idempotency_key": "delivery-1",
            "route": { "workflow": "triage" },
        }))
    }

    /// zaru ITEM-1781: a key whose run is still starting is 409, and the
    /// answer names that run.
    #[tokio::test]
    async fn post_stimuli_names_the_run_a_key_is_still_starting() {
        let receipts = Arc::new(InMemoryStimulusReceipts::default());
        let holder = Holder::new();
        let key = ReceiptKey {
            tenant_id: TenantId::for_consumer_user("alice").expect("per-user tenant id"),
            source: "github".to_string(),
            idempotency_key: "delivery-1".to_string(),
        };
        receipts.reserve(&key, holder).await.unwrap();
        let base = served(Arc::new(Starts::default()), receipts).await;
        let post = reqwest::Method::POST;
        let (status, body) = send(&base, &post, "/v1/stimuli", &stimulus(), Some("sender")).await;
        assert_eq!(status, 409, "{body}");
        assert_eq!(body["error"], "in_flight", "{body}");
        assert_eq!(body["retryable"], true, "{body}");
        assert_eq!(
            body["workflow_execution_id"],
            holder.execution_id.0.to_string(),
            "{body}"
        );
    }

    #[tokio::test]
    async fn post_stimuli_needs_a_bearer_token_with_stimulus_ingest() {
        let starts = Arc::new(Starts::default());
        let base = served(starts.clone(), Arc::default()).await;
        let post = reqwest::Method::POST;
        let mut complaints = Vec::new();

        let (status, _) = send(&base, &post, "/v1/stimuli", &stimulus(), None).await;
        if status != 401 {
            complaints.push(format!(
                "no Authorization header answered {status}, not 401"
            ));
        }
        let (status, _) = send(&base, &post, "/v1/stimuli", &stimulus(), Some("forged")).await;
        if status != 401 {
            complaints.push(format!(
                "a token that does not validate answered {status}, not 401"
            ));
        }
        let (status, body) = send(&base, &post, "/v1/stimuli", &stimulus(), Some("reader")).await;
        if status != 403 || body["error"] != "insufficient_scope" || body["retryable"] != false {
            complaints.push(format!(
                "a token without stimulus:ingest answered {status} {body}, not a final 403 insufficient_scope"
            ));
        }
        if !starts.0.lock().unwrap().is_empty() {
            complaints.push("a refused stimulus started a run".to_string());
        }

        let (status, body) = send(&base, &post, "/v1/stimuli", &stimulus(), Some("sender")).await;
        if status != 202 {
            complaints.push(format!(
                "a token with stimulus:ingest answered {status} {body}, not 202"
            ));
        }
        let started = starts.0.lock().unwrap().clone();
        let alice = TenantId::for_consumer_user("alice").expect("per-user tenant id");
        if started.len() != 1 || started[0].0 != alice {
            complaints.push(format!(
                "the accepted stimulus started {started:?}, not one run in alice's tenant {alice}"
            ));
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }
}

/// AEGIS ADR-157 clause 13: what a delivery to a registered source starts.
/// The source, its stored secret, the signature check and the two records of
/// accepted deliveries are the daemon's own; only the workflow start is
/// recorded in place of a run.
#[cfg(test)]
mod registered_delivery_tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use aegis_orchestrator_core::application::person_tier::PersonTiers;
    use aegis_orchestrator_core::application::webhook_source_service::WebhookSourceService;
    use aegis_orchestrator_core::domain::repository::RepositoryError;
    use aegis_orchestrator_core::domain::tenant::TenantId;
    use aegis_orchestrator_core::domain::webhook_source::{
        WebhookSource, WebhookSourceRepository, WebhookSourceSpec,
    };
    use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
    use aegis_orchestrator_core::infrastructure::seal::nonce_store::{
        InMemoryNonceStore, NonceStore,
    };
    use aegis_orchestrator_core::infrastructure::secrets_manager::{
        SecretsManager, TestSecretStore,
    };
    use hmac::{Hmac, Mac};
    use serde_json::{json, Value};
    use sha2::Sha256;

    use aegis_orchestrator_core::application::workspace_suspension::Suspensions;
    use aegis_orchestrator_core::domain::team::Team;
    use aegis_orchestrator_core::domain::tenancy::TenantTier;

    use super::request_auth_tests::Starts;
    use super::{registered_delivery, DeliveryState};
    use crate::daemon::handlers::test_support::{consumer, Teams};

    const SOURCE: &str = "ci";
    const BODY: &str = r#"{"ref":"refs/heads/main"}"#;

    /// The registry, holding at most one source.
    #[derive(Default)]
    struct OneSource(Mutex<Option<WebhookSource>>);

    impl OneSource {
        fn held(&self, name: &str) -> Option<WebhookSource> {
            let source = self.0.lock().unwrap().clone();
            source.filter(|source| source.name == name)
        }
    }

    #[async_trait::async_trait]
    impl WebhookSourceRepository for OneSource {
        async fn prepare_secret(
            &self,
            _: &TenantId,
            _: &str,
            _: uuid::Uuid,
            _: chrono::DateTime<chrono::Utc>,
        ) -> Result<(), RepositoryError> {
            Ok(())
        }
        async fn save(
            &self,
            source: &WebhookSource,
            _: Option<&WebhookSource>,
        ) -> Result<bool, RepositoryError> {
            *self.0.lock().unwrap() = Some(source.clone());
            Ok(true)
        }
        async fn get(
            &self,
            tenant: &TenantId,
            name: &str,
        ) -> Result<Option<WebhookSource>, RepositoryError> {
            Ok(self.held(name).filter(|source| source.tenant_id == *tenant))
        }
        async fn list(&self, _: &TenantId) -> Result<Vec<WebhookSource>, RepositoryError> {
            unreachable!("a delivery lists no sources")
        }
        async fn delete(&self, _: &WebhookSource) -> Result<bool, RepositoryError> {
            unreachable!("a delivery deletes no source")
        }
        async fn tenants_for(&self, name: &str) -> Result<Vec<TenantId>, RepositoryError> {
            Ok(self.held(name).map(|s| s.tenant_id).into_iter().collect())
        }
    }

    /// A node on which alice registered [`SOURCE`] for the workflow `triage`.
    struct Node {
        registry: Arc<OneSource>,
        secrets: Arc<SecretsManager>,
        sources: Arc<WebhookSourceService>,
        secret: String,
        digests: Arc<dyn NonceStore>,
        deliveries: Arc<dyn NonceStore>,
        person_tiers: Option<Arc<dyn PersonTiers>>,
        starts: Starts,
    }

    impl Node {
        async fn with_a_source() -> Self {
            let alice = TenantId::for_consumer_user("alice").expect("per-user tenant id");
            Self::with_a_source_in(&alice).await
        }

        async fn with_a_source_in(workspace: &TenantId) -> Self {
            let registry = Arc::new(OneSource::default());
            let secrets = Arc::new(SecretsManager::from_store(
                Arc::new(TestSecretStore::new()),
                Arc::new(EventBus::new(16)),
            ));
            let sources = Arc::new(WebhookSourceService::new(registry.clone(), secrets.clone()));
            let spec: WebhookSourceSpec =
                serde_json::from_value(json!({ "workflow": "triage" })).unwrap();
            let (_, secret) = sources
                .register(workspace, SOURCE, spec, &consumer("alice"))
                .await
                .expect("alice registers the source");
            let day = Duration::from_secs(24 * 3600);
            Self {
                registry,
                secrets,
                sources,
                secret: secret.expect("a new source's secret is answered once"),
                digests: Arc::new(InMemoryNonceStore::with_ttl(day)),
                deliveries: Arc::new(InMemoryNonceStore::with_ttl(day)),
                person_tiers: None,
                starts: Starts::default(),
            }
        }

        /// The node reads `team` as it is given from now on.
        fn reads(&mut self, team: &Team) {
            let teams = Arc::new(Teams(vec![team.clone()]));
            self.sources = Arc::new(
                WebhookSourceService::new(self.registry.clone(), self.secrets.clone())
                    .with_suspensions(Suspensions::new(None, Some(teams))),
            );
        }

        /// Sends `body` signed with `secret`, named `id` in
        /// X-GitHub-Delivery when there is one; the answer's status and its
        /// JSON.
        async fn deliver(&self, secret: &str, body: &str, id: Option<&str>) -> (u16, Value) {
            let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
            mac.update(body.as_bytes());
            let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
            let mut request = axum::extract::Request::builder()
                .method("POST")
                .uri(format!("/v1/webhooks/{SOURCE}"))
                .header("X-Hub-Signature-256", signature);
            if let Some(id) = id {
                request = request.header("X-GitHub-Delivery", id);
            }
            let request = request
                .body(axum::body::Body::from(body.to_string()))
                .unwrap();
            let headers = request.headers().clone();
            let state = DeliveryState {
                webhook_digests: &self.digests,
                webhook_deliveries: &self.deliveries,
                person_tiers: &self.person_tiers,
                start_workflow_execution_use_case: &self.starts,
            };
            let tenants = self.sources.tenants_for(SOURCE).await;
            let answer = registered_delivery(
                &state,
                self.sources.clone(),
                SOURCE,
                &tenants,
                &headers,
                request,
            )
            .await;
            let status = answer.status().as_u16();
            let bytes = axum::body::to_bytes(answer.into_body(), 65_536)
                .await
                .unwrap();
            (
                status,
                serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            )
        }

        fn started(&self) -> Vec<(TenantId, String)> {
            self.starts.0.lock().unwrap().clone()
        }
    }

    /// A signed delivery starts its source's workflow in the source's
    /// workspace. Sent again it answers 409 and starts nothing: under the
    /// same delivery id, under another, under none, and when the id comes
    /// back on another signed body.
    #[tokio::test]
    async fn a_delivery_sent_again_starts_no_second_run() {
        let node = Node::with_a_source().await;
        let alice = TenantId::for_consumer_user("alice").expect("per-user tenant id");
        let first = vec![(alice, "triage".to_string())];

        let (status, answer) = node.deliver(&node.secret, BODY, Some("d-1")).await;
        assert_eq!(status, 202, "{answer}");
        assert_eq!(answer["workflow"], "triage");
        assert_eq!(node.started(), first);

        let another = r#"{"ref":"refs/heads/other"}"#;
        for (case, body, id) in [
            ("the same delivery", BODY, Some("d-1")),
            ("the same body under another id", BODY, Some("d-2")),
            ("the same body under no id", BODY, None),
            ("the same id on another body", another, Some("d-1")),
        ] {
            let (status, answer) = node.deliver(&node.secret, body, id).await;
            assert_eq!(status, 409, "{case}: {answer}");
            assert_eq!(answer["error"], "replayed_delivery", "{case}");
            assert_eq!(node.started(), first, "{case} started a run");
        }

        // What is new still starts: the records hold deliveries, not sources.
        let (status, answer) = node.deliver(&node.secret, another, Some("d-3")).await;
        assert_eq!(status, 202, "{answer}");
        assert_eq!(node.started().len(), 2);
    }

    /// A delivery to a suspended team's source answers its sender 402
    /// `colony_suspended`, starts nothing and is not stored: sent again once
    /// the team goes on, it is taken as new. Who cannot sign is not told of
    /// the suspension (ADR-111, Update `a-plan-ends-2026-12-23`, E4).
    #[tokio::test]
    async fn a_delivery_to_a_suspended_team_is_answered_402_and_not_stored() {
        let mut team =
            Team::provision("Night Shift".into(), "alice".into(), TenantTier::Business).unwrap();
        let mut node = Node::with_a_source_in(&team.tenant_id).await;
        team.suspend().unwrap();
        node.reads(&team);

        for _ in 0..2 {
            let (status, answer) = node.deliver(&node.secret, BODY, Some("d-1")).await;
            assert_eq!(status, 402, "{answer}");
            assert_eq!(answer["error"], "colony_suspended");
        }
        let (status, answer) = node.deliver("another-secret", BODY, Some("d-1")).await;
        assert_eq!(status, 401, "{answer}");
        assert!(node.started().is_empty(), "a suspended team started a run");

        team.resume().unwrap();
        node.reads(&team);
        assert!(node.started().is_empty(), "a missed delivery was run");
        let (status, answer) = node.deliver(&node.secret, BODY, Some("d-1")).await;
        assert_eq!(status, 202, "{answer}");
        assert_eq!(node.started().len(), 1);
    }

    /// A delivery signed with another secret answers 401 and starts nothing.
    /// It is not recorded either, so the sender's own delivery of the same
    /// body and id is taken as new.
    #[tokio::test]
    async fn a_delivery_signed_with_another_secret_starts_no_run() {
        let node = Node::with_a_source().await;

        let (status, answer) = node.deliver("another-secret", BODY, Some("d-1")).await;
        assert_eq!(status, 401, "{answer}");
        assert_eq!(answer["error"], "invalid_signature");
        assert!(
            node.started().is_empty(),
            "a refused delivery started a run"
        );

        let (status, answer) = node.deliver(&node.secret, BODY, Some("d-1")).await;
        assert_eq!(status, 202, "{answer}");
        assert_eq!(node.started().len(), 1);
    }
}

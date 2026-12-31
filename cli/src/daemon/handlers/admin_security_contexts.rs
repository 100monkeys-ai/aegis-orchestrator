// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `GET /v1/admin/security-contexts` and `/{name}` (AEGIS ADR-073 §14, clause
//! 13; ADR-035): the security contexts, for operators to read.
//!
//! - `GET /v1/admin/security-contexts` answers a JSON array of the contexts
//!   that all tenants share, by name: `name`, `description`, `capabilities`,
//!   `deny_list`, `metadata`. A tenant's own contexts are not among them, nor
//!   is a context that is closed on this node.
//! - `GET /v1/admin/security-contexts/{name}` answers one context so; 404 for
//!   a name no shared context has, 409 `context_closed` with the reason for
//!   one that is configured and cannot be read here.
//! - Every operator role reads (ADR-073 §3e); a caller of any other kind is
//!   refused 403, one with no identity 401.
//! - Both routes only read. The contexts are those of the configuration file
//!   and the global configuration layer (DEC-168 C2), and each start of a node
//!   makes the store equal to them, so a context is changed there
//!   (`handlers::config_layers`).

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use serde_json::{json, Value};

use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity};
use aegis_orchestrator_core::domain::node_config::ClosedContext;
use aegis_orchestrator_core::domain::security_context::SecurityContextRepository;

#[derive(Clone)]
pub(crate) struct AdminSecurityContextsState {
    pub(crate) contexts: Arc<dyn SecurityContextRepository>,
}

pub(crate) fn admin_security_contexts_router(state: AdminSecurityContextsState) -> Router {
    Router::new()
        .route("/v1/admin/security-contexts", get(list_contexts_handler))
        .route(
            "/v1/admin/security-contexts/{name}",
            get(read_context_handler),
        )
        .with_state(state)
}

fn refusal(status: StatusCode, error: &str, message: &str) -> Response {
    (status, Json(json!({ "error": error, "message": message }))).into_response()
}

fn store_failed(error: anyhow::Error) -> Response {
    tracing::error!(error = %error, "Reading the security contexts failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": "The security contexts could not be read."})),
    )
        .into_response()
}

fn no_store(body: Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

/// The refusal of a caller who is no operator.
#[allow(clippy::result_large_err)]
fn require_operator(identity: Option<&UserIdentity>) -> Result<(), Response> {
    match identity.map(|identity| &identity.identity_kind) {
        Some(IdentityKind::Operator { .. }) => Ok(()),
        Some(_) => Err(refusal(
            StatusCode::FORBIDDEN,
            "operator_required",
            "The security contexts govern every tenant and are restricted to operators.",
        )),
        None => Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Authentication required"})),
        )
            .into_response()),
    }
}

pub(crate) async fn list_contexts_handler(
    State(state): State<AdminSecurityContextsState>,
    identity: Option<Extension<UserIdentity>>,
) -> Response {
    if let Err(refusal) = require_operator(identity.as_deref()) {
        return refusal;
    }
    match state.contexts.list_all().await {
        Ok(mut contexts) => {
            contexts.sort_by(|a, b| a.name.cmp(&b.name));
            no_store(json!(contexts))
        }
        Err(e) => store_failed(e),
    }
}

pub(crate) async fn read_context_handler(
    State(state): State<AdminSecurityContextsState>,
    identity: Option<Extension<UserIdentity>>,
    Path(name): Path<String>,
) -> Response {
    if let Err(refusal) = require_operator(identity.as_deref()) {
        return refusal;
    }
    match state.contexts.find_by_name(&name).await {
        Ok(Some(context)) => no_store(json!(context)),
        Ok(None) => refusal(
            StatusCode::NOT_FOUND,
            "not_found",
            "No shared security context has this name.",
        ),
        Err(e) => match e.downcast_ref::<ClosedContext>() {
            Some(closed) => refusal(StatusCode::CONFLICT, "context_closed", &closed.to_string()),
            None => store_failed(e),
        },
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `/v1/workspace-secrets/{path}` (AEGIS ADR-157 D4): store a secret a
//! workflow's container step names as `((secret.PATH#FIELD))`. Values are
//! write-only: a read answers field names alone.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use axum::{
    extract::{Extension, Path, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::Deserialize;
use serde_json::json;

use crate::daemon::state::AppState;
use aegis_orchestrator_core::domain::secrets::{AccessContext, SecretsError, SensitiveString};
use aegis_orchestrator_core::domain::shared_kernel::TenantId;
use aegis_orchestrator_core::domain::workspace_secrets::SecretRef;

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

pub(crate) async fn put_workspace_secret_handler(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<TenantId>,
    Path(path): Path<String>,
    Json(body): Json<PutBody>,
) -> Result<impl IntoResponse, Answer> {
    let at = location(&tenant, &path)?;
    if body.fields.is_empty() {
        return Err(bad("a secret needs at least one field"));
    }
    for name in body.fields.keys() {
        if SecretRef::parse(&format!("x#{name}")).is_none() {
            return Err(bad(format!(
                "field {name:?} must be letters, digits, '-' or '_'"
            )));
        }
    }
    let fields: HashMap<String, SensitiveString> = body
        .fields
        .into_iter()
        .map(|(k, v)| (k, SensitiveString::new(v)))
        .collect();
    state
        .secrets_manager
        .write_secret(&at.effective_mount(), &at.path, fields, &AccessContext::system("aegis-workspace-secrets"))
        .await
        .map_err(|_| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "workspace_secret", "message": format!("secrets/{path} could not be written") })),
            )
        })?;
    Ok(StatusCode::NO_CONTENT)
}

/// The field names stored at `path`, never their values.
pub(crate) async fn get_workspace_secret_handler(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<TenantId>,
    Path(path): Path<String>,
) -> Result<impl IntoResponse, Answer> {
    let at = location(&tenant, &path)?;
    match state
        .secrets_manager
        .read_secret(
            &at.effective_mount(),
            &at.path,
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

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `GET /v1/admin/audit-log` (AEGIS ADR-073, clauses 10 and 13): the audit
//! log, for the operators' page at `/admin/audit`.
//!
//! - Every operator role reads it, `aegis:readonly` too (ADR-073 §3e); a
//!   caller of any other kind is refused 403, one with no identity 401. The
//!   log spans every tenant.
//! - It answers a JSON array of entries, newest first: `id`, `actor_id`,
//!   `action`, `target_resource`, `before_state`, `after_state`,
//!   `created_at`. An export is the entries a request answers.
//! - `actor`, `action` and `target` each name entries that contain the text.
//!   `from` and `to` are each a day (UTC, `to` through its end) or an RFC
//!   3339 moment (`to` excluded).
//! - `limit` is 50 unless given and at most [`MAX_LIMIT`]; `offset` is at
//!   most [`MAX_OFFSET`]. More is refused 400, as is a parameter the route
//!   does not know, rather than answered with other entries than asked for.
//! - A platform secret's path is shown to the roles that may list one,
//!   `aegis:admin` and `aegis:operator` (ADR-150 V8), and hidden from
//!   `aegis:readonly`.

use std::sync::Arc;

use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use serde_json::json;

use aegis_orchestrator_core::domain::admin_audit_log::{AuditLogQuery, AuditLogReader};
use aegis_orchestrator_core::domain::iam::{AegisRole, IdentityKind, UserIdentity};

const DEFAULT_LIMIT: i64 = 50;
/// The most entries one request answers, and so the largest export.
const MAX_LIMIT: i64 = 1_000;
const MAX_OFFSET: i64 = 100_000;

#[derive(Clone)]
pub(crate) struct AdminAuditLogState {
    /// `None` when the node has no Postgres pool; the route then answers 503
    /// to an authorised caller.
    pub(crate) log: Option<Arc<dyn AuditLogReader>>,
}

pub(crate) fn admin_audit_log_router(state: AdminAuditLogState) -> Router {
    Router::new()
        .route("/v1/admin/audit-log", get(read_audit_log_handler))
        .with_state(state)
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AuditLogParams {
    actor: Option<String>,
    action: Option<String>,
    target: Option<String>,
    from: Option<String>,
    to: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

/// The operator role a request reads as, or its refusal.
#[allow(clippy::result_large_err)]
fn authorize(identity: Option<&UserIdentity>) -> Result<&AegisRole, Response> {
    let Some(identity) = identity else {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Authentication required"})),
        )
            .into_response());
    };
    match &identity.identity_kind {
        IdentityKind::Operator { aegis_role } => Ok(aegis_role),
        _ => Err((
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": "operator_required",
                "message": "The audit log spans every tenant and is restricted to operators.",
            })),
        )
            .into_response()),
    }
}

/// The start of the day `text` names, or of the day after it when
/// `through` is set; or the RFC 3339 moment it names.
fn moment(text: &str, through: bool) -> Option<DateTime<Utc>> {
    if let Ok(day) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        let day = if through { day.succ_opt()? } else { day };
        return Some(day.and_time(NaiveTime::MIN).and_utc());
    }
    let moment = DateTime::parse_from_rfc3339(text).ok()?;
    Some(moment.with_timezone(&Utc))
}

impl AuditLogParams {
    /// The query these parameters ask for as `role`, or what is wrong.
    fn query(self, role: &AegisRole) -> Result<AuditLogQuery, String> {
        let limit = self.limit.unwrap_or(DEFAULT_LIMIT);
        if !(1..=MAX_LIMIT).contains(&limit) {
            return Err(format!("limit must be from 1 to {MAX_LIMIT}"));
        }
        let offset = self.offset.unwrap_or(0);
        if !(0..=MAX_OFFSET).contains(&offset) {
            return Err(format!(
                "offset must be from 0 to {MAX_OFFSET}; use from and to to reach older entries"
            ));
        }
        let bound = |name: &str, text: Option<String>, through: bool| match text {
            None => Ok(None),
            Some(text) => moment(&text, through)
                .map(Some)
                .ok_or_else(|| format!("{name} must be a day (2026-12-25) or an RFC 3339 time")),
        };
        Ok(AuditLogQuery {
            from: bound("from", self.from, false)?,
            before: bound("to", self.to, true)?,
            actor: self.actor,
            action: self.action,
            target: self.target,
            limit,
            offset,
            hide_secret_paths: !matches!(role, AegisRole::Admin | AegisRole::Operator),
        })
    }
}

fn bad_request(message: String) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": "bad_request", "message": message})),
    )
        .into_response()
}

pub(crate) async fn read_audit_log_handler(
    State(state): State<AdminAuditLogState>,
    identity: Option<Extension<UserIdentity>>,
    params: Result<Query<AuditLogParams>, QueryRejection>,
) -> Response {
    let role = match authorize(identity.as_ref().map(|Extension(id)| id)) {
        Ok(role) => role,
        Err(refusal) => return refusal,
    };
    let query = match params {
        Ok(Query(params)) => params.query(role),
        Err(rejection) => Err(rejection.body_text()),
    };
    let query = match query {
        Ok(query) => query,
        Err(message) => return bad_request(message),
    };
    let Some(log) = &state.log else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "This node keeps no audit log: it has no database"})),
        )
            .into_response();
    };
    match log.read(&query).await {
        Ok(entries) => ([(header::CACHE_CONTROL, "no-store")], Json(entries)).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "Reading the audit log failed");
            crate::daemon::fault_answer::for_people((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "error": "The audit log could not be read. A search over fewer days may succeed.",
                })),
            ))
        }
    }
}

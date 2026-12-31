// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The operator's view of the per-workflow `any_public_host` grants (AEGIS
//! ADR-169 D2, Update of 2026-12-19 on where the grants live).
//!
//! A grant is a row of `network_any_public_host_grants` pairing a security
//! context with a workflow. An operator narrows one by deleting its row;
//! each deletion leaves one `admin_audit_log` row naming the operator who made
//! it (AEGIS ADR-073, clause 10). The routes:
//!
//! - `GET /v1/admin/network/any-public-host-grants`: every grant, for any
//!   operator;
//! - `DELETE /v1/admin/network/any-public-host-grants/{context}/{workflow_id}`:
//!   delete one grant, for an operator of the `Admin` or `Operator` role.

use std::sync::Arc;

use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{delete, get};
use axum::{Extension, Json, Router};
use sqlx::{PgPool, Row};

use aegis_orchestrator_core::domain::iam::{AegisRole, IdentityKind, UserIdentity};
use aegis_orchestrator_core::infrastructure::admin_audit::append_admin_audit;

/// One grant, as the routes answer it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct GrantRow {
    pub(crate) context_name: String,
    pub(crate) workflow_id: uuid::Uuid,
    pub(crate) granted_at: chrono::DateTime<chrono::Utc>,
    pub(crate) granted_by: String,
}

/// Where the grants are kept.
#[async_trait::async_trait]
pub(crate) trait AnyPublicHostGrantStore: Send + Sync {
    async fn list(&self) -> Result<Vec<GrantRow>, sqlx::Error>;
    /// Delete the grant pairing `context` with `workflow_id`, recording that
    /// `deleted_by` deleted it. `None` when no such grant exists.
    async fn delete(
        &self,
        context: &str,
        workflow_id: uuid::Uuid,
        deleted_by: &str,
    ) -> Result<Option<GrantRow>, sqlx::Error>;
}

/// The grants in the daemon's Postgres.
pub(crate) struct PostgresAnyPublicHostGrants {
    pool: PgPool,
}

impl PostgresAnyPublicHostGrants {
    pub(crate) fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn grant_of(row: &sqlx::postgres::PgRow) -> GrantRow {
    GrantRow {
        context_name: row.get("context_name"),
        workflow_id: row.get("workflow_id"),
        granted_at: row.get("granted_at"),
        granted_by: row.get("granted_by"),
    }
}

#[async_trait::async_trait]
impl AnyPublicHostGrantStore for PostgresAnyPublicHostGrants {
    async fn list(&self) -> Result<Vec<GrantRow>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT context_name, workflow_id, granted_at, granted_by \
             FROM network_any_public_host_grants ORDER BY context_name, workflow_id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(grant_of).collect())
    }

    async fn delete(
        &self,
        context: &str,
        workflow_id: uuid::Uuid,
        deleted_by: &str,
    ) -> Result<Option<GrantRow>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "DELETE FROM network_any_public_host_grants \
             WHERE context_name = $1 AND workflow_id = $2 \
             RETURNING context_name, workflow_id, granted_at, granted_by",
        )
        .bind(context)
        .bind(workflow_id)
        .fetch_optional(&mut *tx)
        .await?;
        let deleted = row.as_ref().map(grant_of);
        if let Some(grant) = &deleted {
            append_admin_audit(
                &mut tx,
                deleted_by,
                "network_any_public_host_grant.delete",
                &format!(
                    "network_any_public_host_grant:{}/{}",
                    grant.context_name, grant.workflow_id
                ),
                Some(serde_json::to_value(grant).map_err(|e| sqlx::Error::Encode(Box::new(e)))?),
                None,
            )
            .await?;
            tx.commit().await?;
            tracing::warn!(
                context = %grant.context_name,
                workflow_id = %grant.workflow_id,
                granted_by = %grant.granted_by,
                deleted_by,
                "Operator {deleted_by} deleted the any_public_host grant of workflow {} on security context {}",
                grant.workflow_id,
                grant.context_name
            );
        }
        Ok(deleted)
    }
}

#[derive(Clone)]
pub(crate) struct AdminNetworkGrantsState {
    /// `None` when the node has no Postgres pool; every route then answers
    /// 503 to an authorised caller.
    pub(crate) store: Option<Arc<dyn AnyPublicHostGrantStore>>,
}

pub(crate) fn admin_network_grants_router(state: AdminNetworkGrantsState) -> Router {
    Router::new()
        .route(
            "/v1/admin/network/any-public-host-grants",
            get(list_grants_handler),
        )
        .route(
            "/v1/admin/network/any-public-host-grants/{context}/{workflow_id}",
            delete(delete_grant_handler),
        )
        .with_state(state)
}

#[derive(Clone, Copy)]
enum Access {
    Read,
    Write,
}

/// The operator a request acts as, or its refusal: any operator may read,
/// only an `Admin` or an `Operator` may delete.
#[allow(clippy::result_large_err)]
fn authorize(
    identity: Option<&UserIdentity>,
    access: Access,
) -> Result<&UserIdentity, axum::response::Response> {
    let Some(identity) = identity else {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "Authentication required"})),
        )
            .into_response());
    };
    match (&identity.identity_kind, access) {
        (IdentityKind::Operator { .. }, Access::Read) => Ok(identity),
        (
            IdentityKind::Operator {
                aegis_role: AegisRole::Admin | AegisRole::Operator,
            },
            Access::Write,
        ) => Ok(identity),
        (IdentityKind::Operator { .. }, Access::Write) => Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": "Operator or Admin role required"})),
        )
            .into_response()),
        _ => Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "operator_required",
                "message": "The any-public-host grants span every tenant and are restricted to operators.",
            })),
        )
            .into_response()),
    }
}

fn store_not_configured() -> axum::response::Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({"error": "This node keeps no any-public-host grants: it has no database"})),
    )
        .into_response()
}

fn internal_error(e: sqlx::Error) -> axum::response::Response {
    tracing::error!(error = %e, "reading or writing the any_public_host grants failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(
            serde_json::json!({"error": "The any-public-host grants could not be read or written"}),
        ),
    )
        .into_response()
}

pub(crate) async fn list_grants_handler(
    State(state): State<AdminNetworkGrantsState>,
    identity: Option<Extension<UserIdentity>>,
) -> axum::response::Response {
    if let Err(refusal) = authorize(identity.as_ref().map(|Extension(id)| id), Access::Read) {
        return refusal;
    }
    let Some(store) = state.store.clone() else {
        return store_not_configured();
    };
    match store.list().await {
        Ok(grants) => (
            StatusCode::OK,
            Json(serde_json::json!({ "grants": grants })),
        )
            .into_response(),
        Err(e) => internal_error(e),
    }
}

pub(crate) async fn delete_grant_handler(
    State(state): State<AdminNetworkGrantsState>,
    identity: Option<Extension<UserIdentity>>,
    path: Result<Path<(String, uuid::Uuid)>, PathRejection>,
) -> axum::response::Response {
    let operator = match authorize(identity.as_ref().map(|Extension(id)| id), Access::Write) {
        Ok(operator) => operator,
        Err(refusal) => return refusal,
    };
    let Path((context, workflow_id)) = match path {
        Ok(path) => path,
        Err(rejection) => return rejection.into_response(),
    };
    let Some(store) = state.store.clone() else {
        return store_not_configured();
    };
    match store.delete(&context, workflow_id, &operator.sub).await {
        Ok(Some(grant)) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "status": "deleted",
                "grant": grant,
                "deleted_by": operator.sub,
            })),
        )
            .into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": format!(
                    "no any-public-host grant pairs security context {context} with workflow {workflow_id}"
                ),
            })),
        )
            .into_response(),
        Err(e) => internal_error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::handlers::test_support::{
        consumer, identity_provider, operator, send, service_account, tenant_user,
    };
    use aegis_orchestrator_core::domain::iam::IdentityProvider;
    use std::sync::Mutex;

    /// Every call that reaches the store, and who each deletion names.
    #[derive(Default)]
    struct RecordingStore {
        calls: Mutex<Vec<String>>,
    }

    impl RecordingStore {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    fn a_grant(context: &str, workflow_id: uuid::Uuid) -> GrantRow {
        GrantRow {
            context_name: context.to_string(),
            workflow_id,
            granted_at: chrono::Utc::now(),
            granted_by: "migration:adr-169-d10".to_string(),
        }
    }

    #[async_trait::async_trait]
    impl AnyPublicHostGrantStore for RecordingStore {
        async fn list(&self) -> Result<Vec<GrantRow>, sqlx::Error> {
            self.calls.lock().unwrap().push("list".to_string());
            Ok(vec![a_grant("zaru-pro", uuid::Uuid::nil())])
        }
        async fn delete(
            &self,
            context: &str,
            workflow_id: uuid::Uuid,
            deleted_by: &str,
        ) -> Result<Option<GrantRow>, sqlx::Error> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("delete {context} {workflow_id} by {deleted_by}"));
            Ok((context == "zaru-pro").then(|| a_grant(context, workflow_id)))
        }
    }

    async fn serve(store: Arc<RecordingStore>, iam: Arc<dyn IdentityProvider>) -> String {
        crate::daemon::handlers::test_support::serve(
            admin_network_grants_router(AdminNetworkGrantsState {
                store: Some(store as Arc<dyn AnyPublicHostGrantStore>),
            }),
            Some(iam),
            None,
        )
        .await
    }

    fn provider(callers: &[(&str, UserIdentity)]) -> Arc<dyn IdentityProvider> {
        let rows: Vec<(&str, UserIdentity, &str)> =
            callers.iter().map(|(t, id)| (*t, id.clone(), "")).collect();
        identity_provider(&rows)
    }

    fn delete_path(context: &str, workflow_id: uuid::Uuid) -> String {
        format!("/v1/admin/network/any-public-host-grants/{context}/{workflow_id}")
    }

    #[tokio::test]
    async fn an_operator_deletes_a_grant_and_the_deletion_names_them() {
        let admin = operator(AegisRole::Admin);
        let callers = [("admin-token", admin.clone())];
        let store = Arc::new(RecordingStore::default());
        let base = serve(store.clone(), provider(&callers)).await;
        let workflow_id = uuid::Uuid::new_v4();

        let (status, body) = send(
            &base,
            &reqwest::Method::DELETE,
            &delete_path("zaru-pro", workflow_id),
            &None,
            Some("admin-token"),
        )
        .await;

        assert_eq!(status, 200, "{body}");
        assert_eq!(body["deleted_by"], admin.sub);
        assert_eq!(body["grant"]["context_name"], "zaru-pro");
        assert_eq!(
            store.calls(),
            vec![format!("delete zaru-pro {workflow_id} by {}", admin.sub)]
        );
    }

    #[tokio::test]
    async fn deleting_a_grant_that_does_not_exist_answers_not_found() {
        let callers = [("admin-token", operator(AegisRole::Admin))];
        let store = Arc::new(RecordingStore::default());
        let base = serve(store.clone(), provider(&callers)).await;

        let (status, body) = send(
            &base,
            &reqwest::Method::DELETE,
            &delete_path("zaru-free", uuid::Uuid::new_v4()),
            &None,
            Some("admin-token"),
        )
        .await;

        assert_eq!(status, 404, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("zaru-free"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn any_operator_lists_the_grants() {
        let callers = [("readonly-token", operator(AegisRole::Readonly))];
        let store = Arc::new(RecordingStore::default());
        let base = serve(store.clone(), provider(&callers)).await;

        let (status, body) = send(
            &base,
            &reqwest::Method::GET,
            "/v1/admin/network/any-public-host-grants",
            &None,
            Some("readonly-token"),
        )
        .await;

        assert_eq!(status, 200, "{body}");
        assert_eq!(body["grants"][0]["context_name"], "zaru-pro");
    }

    #[tokio::test]
    async fn only_an_admin_or_operator_role_deletes_a_grant() {
        let callers = [("readonly-token", operator(AegisRole::Readonly))];
        let store = Arc::new(RecordingStore::default());
        let base = serve(store.clone(), provider(&callers)).await;

        let (status, _) = send(
            &base,
            &reqwest::Method::DELETE,
            &delete_path("zaru-pro", uuid::Uuid::new_v4()),
            &None,
            Some("readonly-token"),
        )
        .await;

        assert_eq!(status, 403);
        assert!(store.calls().is_empty());
    }

    #[tokio::test]
    async fn no_one_but_an_operator_reaches_the_grants() {
        let callers = [
            ("consumer-token", consumer("consumer-sub")),
            ("tenant-user-token", tenant_user("tenant-user-sub", "acme")),
            ("service-account-token", service_account()),
        ];
        let routes = [
            (
                reqwest::Method::GET,
                "/v1/admin/network/any-public-host-grants".to_string(),
            ),
            (
                reqwest::Method::DELETE,
                delete_path("zaru-pro", uuid::Uuid::new_v4()),
            ),
        ];
        let mut failures = Vec::new();
        for (token, _) in &callers {
            for (method, path) in &routes {
                let store = Arc::new(RecordingStore::default());
                let base = serve(store.clone(), provider(&callers)).await;
                let (status, _) = send(&base, method, path, &None, Some(token)).await;
                if status != 403 || !store.calls().is_empty() {
                    failures.push(format!("{method} {path} as {token} answered {status}"));
                }
            }
            let store = Arc::new(RecordingStore::default());
            let base = serve(store.clone(), provider(&callers)).await;
            let (status, _) = send(
                &base,
                &reqwest::Method::GET,
                "/v1/admin/network/any-public-host-grants",
                &None,
                None,
            )
            .await;
            if status != 401 || !store.calls().is_empty() {
                failures.push(format!("an unauthenticated GET answered {status}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}

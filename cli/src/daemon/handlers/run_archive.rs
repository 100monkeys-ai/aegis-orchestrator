// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The routes of archived runs
//!
//! | Route | Scope |
//! |-------|-------|
//! | `POST /v1/executions/{execution_id}/archive`, `.../unarchive` | `execution:remove` |
//! | `POST /v1/workflows/executions/{execution_id}/archive`, `.../unarchive` | `workflow:cancel` |
//! | `GET /v1/archived-runs?kind=agent\|workflow&limit=&offset=` | `execution:list` or `workflow:list` |
//!
//! Who may archive a run is the service's to say
//! ([`RunArchiveService`]), and who is shown which archived runs. Who sees a
//! run and may not archive it is answered 403. A run the caller does not see,
//! another workspace's among them, is answered 404, exactly as one that does
//! not exist.

use std::sync::Arc;

use aegis_orchestrator_core::application::run_archive_service::{
    RunArchiveError, RunArchiveService,
};
use aegis_orchestrator_core::domain::iam::UserIdentity;
use aegis_orchestrator_core::domain::run_archive::RunKind;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::presentation::keycloak_auth::ScopeGuard;
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::daemon::handlers::tenant_for_request;

type Refusal = (StatusCode, Json<Value>);

/// State of the sub-router.
#[derive(Clone)]
pub(crate) struct RunArchiveState {
    /// `None` on a node with no database: every route answers 503.
    pub(crate) service: Option<Arc<RunArchiveService>>,
}

/// The routes, merged into the daemon router by `router::create_router`
/// beneath the same authentication layers as every other route.
pub(crate) fn run_archive_router(state: RunArchiveState) -> Router {
    Router::new()
        .route(
            "/v1/executions/{execution_id}/archive",
            post(archive_execution_handler),
        )
        .route(
            "/v1/executions/{execution_id}/unarchive",
            post(unarchive_execution_handler),
        )
        .route(
            "/v1/workflows/executions/{execution_id}/archive",
            post(archive_workflow_execution_handler),
        )
        .route(
            "/v1/workflows/executions/{execution_id}/unarchive",
            post(unarchive_workflow_execution_handler),
        )
        .route("/v1/archived-runs", get(list_archived_runs_handler))
        .with_state(state)
}

fn refusal(status: StatusCode, error: &str) -> Refusal {
    (status, Json(json!({ "error": error })))
}

fn service(state: &RunArchiveState) -> Result<&Arc<RunArchiveService>, Refusal> {
    state.service.as_ref().ok_or_else(|| {
        refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "This node has no database, so it archives no runs.",
        )
    })
}

fn from_service_error(e: RunArchiveError) -> Refusal {
    let status = match &e {
        RunArchiveError::NotFound => StatusCode::NOT_FOUND,
        RunArchiveError::NotAllowed => StatusCode::FORBIDDEN,
        RunArchiveError::NotEnded => StatusCode::CONFLICT,
        RunArchiveError::Store(detail) => {
            tracing::error!(error = %detail, "the archive of runs failed");
            return refusal(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The archive of runs did not answer. Try again.",
            );
        }
    };
    refusal(status, &e.to_string())
}

async fn change(
    state: &RunArchiveState,
    identity: Option<&UserIdentity>,
    workspace: Option<&TenantId>,
    kind: RunKind,
    id: &str,
    archive: bool,
) -> Result<Json<Value>, Refusal> {
    let caller =
        identity.ok_or_else(|| refusal(StatusCode::UNAUTHORIZED, "Authentication required"))?;
    let service = service(state)?;
    let id = Uuid::parse_str(id).map_err(|_| from_service_error(RunArchiveError::NotFound))?;
    let tenant_id = tenant_for_request(identity, workspace);
    let changed = service
        .set(&tenant_id, caller, kind, id, archive)
        .await
        .map_err(from_service_error)?;
    Ok(Json(json!({
        "execution_id": id,
        "archived": archive,
        "changed": changed,
    })))
}

/// `POST /v1/executions/{execution_id}/archive`.
pub(crate) async fn archive_execution_handler(
    State(state): State<RunArchiveState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, Refusal> {
    scope_guard.require("execution:remove")?;
    let (caller, workspace) = (identity.as_deref(), tenant.as_deref());
    change(&state, caller, workspace, RunKind::Agent, &id, true).await
}

/// `POST /v1/executions/{execution_id}/unarchive`.
pub(crate) async fn unarchive_execution_handler(
    State(state): State<RunArchiveState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, Refusal> {
    scope_guard.require("execution:remove")?;
    let (caller, workspace) = (identity.as_deref(), tenant.as_deref());
    change(&state, caller, workspace, RunKind::Agent, &id, false).await
}

/// `POST /v1/workflows/executions/{execution_id}/archive`.
pub(crate) async fn archive_workflow_execution_handler(
    State(state): State<RunArchiveState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, Refusal> {
    scope_guard.require("workflow:cancel")?;
    let (caller, workspace) = (identity.as_deref(), tenant.as_deref());
    change(&state, caller, workspace, RunKind::Workflow, &id, true).await
}

/// `POST /v1/workflows/executions/{execution_id}/unarchive`.
pub(crate) async fn unarchive_workflow_execution_handler(
    State(state): State<RunArchiveState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, Refusal> {
    scope_guard.require("workflow:cancel")?;
    let (caller, workspace) = (identity.as_deref(), tenant.as_deref());
    change(&state, caller, workspace, RunKind::Workflow, &id, false).await
}

#[derive(Debug, Deserialize)]
pub(crate) struct ArchivedRunsQuery {
    kind: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

/// `GET /v1/archived-runs`: the last archived first, 1 to 100, default 20.
pub(crate) async fn list_archived_runs_handler(
    State(state): State<RunArchiveState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
    Query(query): Query<ArchivedRunsQuery>,
) -> Result<Json<Value>, Refusal> {
    let Some(kind) = query.kind.as_deref().and_then(RunKind::parse) else {
        return Err(refusal(
            StatusCode::BAD_REQUEST,
            "'kind' must be 'agent' or 'workflow'.",
        ));
    };
    scope_guard.require(match kind {
        RunKind::Agent => "execution:list",
        RunKind::Workflow => "workflow:list",
    })?;
    if identity.is_none() {
        return Err(refusal(StatusCode::UNAUTHORIZED, "Authentication required"));
    }
    let limit = query.limit.unwrap_or(20);
    if !(1..=100).contains(&limit) {
        return Err(refusal(
            StatusCode::BAD_REQUEST,
            "'limit' must be between 1 and 100.",
        ));
    }
    let tenant_id = tenant_for_request(identity.as_deref(), tenant.as_deref());
    let runs = service(&state)?
        .list(
            &tenant_id,
            identity.as_deref(),
            kind,
            limit,
            query.offset.unwrap_or(0),
        )
        .await
        .map_err(from_service_error)?;
    Ok(Json(json!({ "count": runs.len(), "runs": runs })))
}

#[cfg(test)]
mod tests {
    //! Driven through the daemon's real authentication stack against the
    //! real service, over one run held in memory.

    use super::*;
    use crate::daemon::handlers::test_support::{consumer, identity_provider, send, serve};
    use aegis_orchestrator_core::domain::repository::RepositoryError;
    use aegis_orchestrator_core::domain::run_archive::{
        ArchiveChange, ArchivedRun, RunArchive, RunRecord, SetArchived,
    };
    use aegis_orchestrator_core::domain::workspace_secrets::TeamRoles;
    use reqwest::Method;
    use std::sync::Mutex;

    const SCOPES: &str = "execution:remove workflow:cancel execution:list workflow:list";

    /// One run of `ada`'s own workspace.
    struct OneRun {
        kind: RunKind,
        id: Uuid,
        ended: bool,
        archived_by: Mutex<Option<String>>,
    }

    impl OneRun {
        fn holds(&self, tenant_id: &TenantId, kind: RunKind) -> bool {
            kind == self.kind && *tenant_id == TenantId::for_consumer_user("ada").unwrap()
        }
    }

    #[async_trait::async_trait]
    impl RunArchive for OneRun {
        async fn find(
            &self,
            tenant_id: &TenantId,
            kind: RunKind,
            id: Uuid,
        ) -> Result<Option<RunRecord>, RepositoryError> {
            let found = self.holds(tenant_id, kind) && id == self.id;
            Ok(found.then(|| RunRecord {
                started_by: Some("ada".to_string()),
            }))
        }

        async fn set(&self, change: &ArchiveChange) -> Result<SetArchived, RepositoryError> {
            let mut archived_by = self.archived_by.lock().unwrap();
            if archived_by.is_some() == change.archive {
                return Ok(SetArchived::Already);
            }
            if change.archive && !self.ended {
                return Ok(SetArchived::NotEnded);
            }
            *archived_by = change.archive.then(|| change.by.clone());
            Ok(SetArchived::Done)
        }

        async fn list(
            &self,
            tenant_id: &TenantId,
            kind: RunKind,
            started_by: Option<&str>,
            _: usize,
            _: usize,
        ) -> Result<Vec<ArchivedRun>, RepositoryError> {
            let by = self.archived_by.lock().unwrap().clone();
            let theirs = matches!(started_by, None | Some("ada"));
            let shown = by.filter(|_| theirs && self.holds(tenant_id, kind));
            Ok(shown
                .map(|by| ArchivedRun {
                    execution_id: self.id,
                    target_id: Uuid::nil(),
                    status: "completed".to_string(),
                    started_at: chrono::Utc::now(),
                    started_by: Some("ada".to_string()),
                    archived_at: chrono::Utc::now(),
                    archived_by: Some(by),
                })
                .into_iter()
                .collect())
        }
    }

    struct NoTeams;

    #[async_trait::async_trait]
    impl TeamRoles for NoTeams {
        async fn is_owner_or_admin(&self, _: &TenantId, _: &str) -> anyhow::Result<bool> {
            Ok(false)
        }
    }

    async fn serve_run(service: Option<Arc<RunArchiveService>>) -> String {
        serve(
            run_archive_router(RunArchiveState { service }),
            Some(identity_provider(&[
                ("ada", consumer("ada"), SCOPES),
                ("bob", consumer("bob"), SCOPES),
                ("unscoped", consumer("ada"), "execution:read"),
            ])),
            None,
        )
        .await
    }

    async fn one_run(kind: RunKind, ended: bool) -> (String, Uuid) {
        let id = Uuid::new_v4();
        let run = OneRun {
            kind,
            id,
            ended,
            archived_by: Mutex::default(),
        };
        let service = RunArchiveService::new(Arc::new(run), Arc::new(NoTeams));
        (serve_run(Some(Arc::new(service))).await, id)
    }

    async fn post_to(base: &str, path: &str, token: Option<&str>) -> (u16, Value) {
        send(base, &Method::POST, path, &None, token).await
    }

    async fn listed(base: &str, kind: &str, token: &str) -> Value {
        let path = format!("/v1/archived-runs?kind={kind}");
        let (status, body) = send(base, &Method::GET, &path, &None, Some(token)).await;
        assert_eq!(status, 200, "{body}");
        body["runs"].clone()
    }

    #[tokio::test]
    async fn a_run_is_archived_listed_and_brought_back() {
        for (kind, name, runs, other) in [
            (RunKind::Agent, "agent", "executions", "workflow"),
            (
                RunKind::Workflow,
                "workflow",
                "workflows/executions",
                "agent",
            ),
        ] {
            let (base, id) = one_run(kind, true).await;
            let archive = format!("/v1/{runs}/{id}/archive");
            for changed in [true, false] {
                let (status, body) = post_to(&base, &archive, Some("ada")).await;
                assert_eq!(status, 200, "{body}");
                assert_eq!(body["archived"], true, "{body}");
                assert_eq!(body["changed"], changed, "{body}");
            }
            let shown = listed(&base, name, "ada").await;
            assert_eq!(shown[0]["execution_id"], id.to_string(), "{shown}");
            assert_eq!(shown[0]["archived_by"], "ada", "{shown}");
            assert_eq!(listed(&base, other, "ada").await, json!([]));
            assert_eq!(listed(&base, name, "bob").await, json!([]));

            let back = format!("/v1/{runs}/{id}/unarchive");
            let (status, body) = post_to(&base, &back, Some("ada")).await;
            assert_eq!(status, 200, "{body}");
            assert_eq!(listed(&base, name, "ada").await, json!([]));
        }
    }

    #[tokio::test]
    async fn a_run_that_has_not_ended_is_answered_to_cancel_it_first() {
        let (base, id) = one_run(RunKind::Agent, false).await;
        let path = format!("/v1/executions/{id}/archive");
        let (status, body) = post_to(&base, &path, Some("ada")).await;
        assert_eq!(status, 409, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("Cancel it first"),
            "{body}"
        );
        assert_eq!(listed(&base, "agent", "ada").await, json!([]));
    }

    #[tokio::test]
    async fn a_run_is_archived_by_no_one_who_may_not() {
        let (base, id) = one_run(RunKind::Agent, true).await;
        let path = format!("/v1/executions/{id}/archive");
        for (token, expected) in [
            // Another person's run reads as one that does not exist.
            (Some("bob"), 404),
            (Some("unscoped"), 403),
            (None, 401),
        ] {
            let (status, body) = post_to(&base, &path, token).await;
            assert_eq!(status, expected, "{token:?}: {body}");
        }
        let (status, _) = post_to(&base, "/v1/executions/no-id/archive", Some("ada")).await;
        assert_eq!(status, 404);
        assert_eq!(listed(&base, "agent", "ada").await, json!([]));
    }

    #[tokio::test]
    async fn a_list_names_its_kind_and_a_limit_in_range() {
        let (base, _) = one_run(RunKind::Agent, true).await;
        for query in [
            "",
            "?kind=swarm",
            "?kind=agent&limit=0",
            "?kind=agent&limit=101",
        ] {
            let path = format!("/v1/archived-runs{query}");
            let (status, body) = send(&base, &Method::GET, &path, &None, Some("ada")).await;
            assert_eq!(status, 400, "{query}: {body}");
        }
    }

    #[tokio::test]
    async fn a_node_with_no_database_says_so() {
        let base = serve_run(None).await;
        let path = format!("/v1/executions/{}/archive", Uuid::new_v4());
        let (status, body) = post_to(&base, &path, Some("ada")).await;
        assert_eq!(status, 503, "{body}");
    }
}

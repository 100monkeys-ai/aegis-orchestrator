// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A team's repositories whose person is no longer a member
//!
//! AEGIS ADR-136, second Update of 2026-12-30. Both routes act in the
//! workspace the request is in (`X-Tenant-Id`, ADR-111), for an active owner
//! or admin of that team.
//!
//! | Endpoint | Scope | Notes |
//! |---|---|---|
//! | `GET    /v1/storage/git-left-behind` | `volume:read` | Label, address, who added it, when, state |
//! | `DELETE /v1/storage/git-left-behind/{id}` | `volume:write` | Its entry and its cloned files, work not pushed included; 202 while the files are still to be deleted |

use std::sync::Arc;

use aegis_orchestrator_core::application::git_repo_service::{
    GitRepoService, LeftBehindError, LeftBehindRepository,
};
use aegis_orchestrator_core::domain::git_repo::GitRepoBindingId;
use aegis_orchestrator_core::domain::iam::UserIdentity;
use aegis_orchestrator_core::domain::shared_kernel::TenantId;
use aegis_orchestrator_core::presentation::keycloak_auth::ScopeGuard;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get};
use axum::{Json, Router};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::daemon::handlers::{owner_of, require_identity, tenant_for_request};

type Refusal = (StatusCode, Json<Value>);

/// What a removal answers while files are still to be deleted.
const FILES_GO: &str =
    "The cloned files are being deleted, with any work in them that was not pushed.";

/// What the two routes ask of the git repository service.
#[async_trait::async_trait]
pub(crate) trait LeftBehindRepositories: Send + Sync {
    async fn list(
        &self,
        tenant: &TenantId,
        person: &str,
    ) -> Result<Vec<LeftBehindRepository>, LeftBehindError>;
    async fn remove(
        &self,
        id: &GitRepoBindingId,
        tenant: &TenantId,
        person: &str,
    ) -> Result<bool, LeftBehindError>;
}

#[async_trait::async_trait]
impl LeftBehindRepositories for GitRepoService {
    async fn list(
        &self,
        tenant: &TenantId,
        person: &str,
    ) -> Result<Vec<LeftBehindRepository>, LeftBehindError> {
        self.left_behind(tenant, person).await
    }
    async fn remove(
        &self,
        id: &GitRepoBindingId,
        tenant: &TenantId,
        person: &str,
    ) -> Result<bool, LeftBehindError> {
        self.remove_left_behind(id, tenant, person).await
    }
}

/// The routes' own narrow state; `None` on a node with no git repository
/// service.
#[derive(Clone)]
pub(crate) struct GitLeftBehindState {
    pub(crate) repositories: Option<Arc<dyn LeftBehindRepositories>>,
}

/// Merged into the daemon router by `router::create_router` beneath the same
/// layers as every other route.
pub(crate) fn git_left_behind_router(state: GitLeftBehindState) -> Router {
    Router::new()
        .route("/v1/storage/git-left-behind", get(list_left_behind))
        .route(
            "/v1/storage/git-left-behind/{id}",
            delete(remove_left_behind),
        )
        .with_state(state)
}

async fn list_left_behind(
    State(state): State<GitLeftBehindState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
) -> Result<Json<Value>, Refusal> {
    scope_guard.require("volume:read")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant = tenant_for_request(Some(identity), workspace.as_ref().map(|e| &e.0));
    let found = repositories(&state)?
        .list(&tenant, &owner_of(identity))
        .await
        .map_err(refusal)?;
    Ok(Json(
        found
            .iter()
            .map(|repository| {
                json!({
                    "id": repository.id.0,
                    "label": repository.label,
                    "address": repository.address,
                    "added_by": repository.added_by,
                    "added_at": repository.added_at,
                    "state": repository.state,
                })
            })
            .collect(),
    ))
}

async fn remove_left_behind(
    State(state): State<GitLeftBehindState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id): Path<Uuid>,
) -> Result<(StatusCode, Json<Value>), Refusal> {
    scope_guard.require("volume:write")?;
    let identity = require_identity(identity.as_ref().map(|e| &e.0))?;
    let tenant = tenant_for_request(Some(identity), workspace.as_ref().map(|e| &e.0));
    let files_to_go = repositories(&state)?
        .remove(&GitRepoBindingId(id), &tenant, &owner_of(identity))
        .await
        .map_err(refusal)?;
    Ok(match files_to_go {
        true => (
            StatusCode::ACCEPTED,
            Json(json!({ "success": true, "status": "deleting", "message": FILES_GO })),
        ),
        false => (StatusCode::OK, Json(json!({ "success": true }))),
    })
}

fn repositories(state: &GitLeftBehindState) -> Result<&dyn LeftBehindRepositories, Refusal> {
    state.repositories.as_deref().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error": "git repo service not configured"})),
    ))
}

fn refusal(error: LeftBehindError) -> Refusal {
    let status = match error {
        LeftBehindError::NotTeamManager => StatusCode::FORBIDDEN,
        LeftBehindError::NotFound => StatusCode::NOT_FOUND,
        LeftBehindError::InUse => StatusCode::CONFLICT,
        LeftBehindError::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
    };
    (status, Json(json!({ "error": error.to_string() })))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use aegis_orchestrator_core::domain::team::{
        Membership, MembershipRepository, MembershipRole, Team, TeamRepository,
    };
    use aegis_orchestrator_core::domain::tenancy::TenantTier;
    use reqwest::Method;

    use super::*;
    use crate::daemon::handlers::test_support::{
        consumer, identity_provider, serve_with_teams, Memberships, Teams,
    };

    const MANAGER: &str = "5b0c1f0e-5d0a-4a52-9d6d-3a1f0f6c2b11";

    /// Answers one repository in a team's workspace, and keeps who asked for
    /// what and where.
    #[derive(Default)]
    struct OneRepository {
        id: Uuid,
        /// Its cloned files are deleted already.
        files_gone: bool,
        asked: Mutex<Vec<(String, TenantId, String)>>,
    }

    impl OneRepository {
        fn note(&self, what: &str, tenant: &TenantId, person: &str) -> Result<(), LeftBehindError> {
            self.asked.lock().unwrap().push((
                what.to_string(),
                tenant.clone(),
                person.to_string(),
            ));
            match tenant.is_team() {
                true => Ok(()),
                false => Err(LeftBehindError::NotTeamManager),
            }
        }
    }

    #[async_trait::async_trait]
    impl LeftBehindRepositories for OneRepository {
        async fn list(
            &self,
            tenant: &TenantId,
            person: &str,
        ) -> Result<Vec<LeftBehindRepository>, LeftBehindError> {
            self.note("list", tenant, person)?;
            Ok(vec![LeftBehindRepository {
                id: GitRepoBindingId(self.id),
                label: "repo".into(),
                address: "https://git.example.test/org/repo.git".into(),
                added_by: "former-member".into(),
                added_at: chrono::DateTime::UNIX_EPOCH,
                state: "ready",
            }])
        }
        async fn remove(
            &self,
            id: &GitRepoBindingId,
            tenant: &TenantId,
            person: &str,
        ) -> Result<bool, LeftBehindError> {
            self.note(&format!("remove {}", id.0), tenant, person)?;
            Ok(!self.files_gone)
        }
    }

    /// The routes beneath the daemon's authentication, with a team the
    /// manager is an admin of; answers the base URL and the team's workspace.
    async fn served(repositories: Arc<OneRepository>) -> (String, TenantId) {
        let team = Team::provision(
            "Platform".into(),
            "owner-sub".into(),
            TenantTier::Business,
        )
        .expect("a team");
        let tenant = team.tenant_id.clone();
        let admin = Membership::new_active(team.id, MANAGER.into(), MembershipRole::Admin);
        let base = serve_with_teams(
            git_left_behind_router(GitLeftBehindState {
                repositories: Some(repositories as Arc<dyn LeftBehindRepositories>),
            }),
            Some(identity_provider(&[
                ("both", consumer(MANAGER), "volume:read volume:write"),
                ("reads", consumer(MANAGER), "volume:read"),
                ("neither", consumer(MANAGER), ""),
            ])),
            Some(Arc::new(Memberships(vec![admin])) as Arc<dyn MembershipRepository>),
            Some(Arc::new(Teams(vec![team])) as Arc<dyn TeamRepository>),
        )
        .await;
        (base, tenant)
    }

    async fn call(
        base: &str,
        method: Method,
        path: &str,
        token: &str,
        team: Option<&TenantId>,
    ) -> (u16, Value) {
        let mut request = reqwest::Client::new()
            .request(method, format!("{base}{path}"))
            .bearer_auth(token);
        if let Some(team) = team {
            request = request.header("x-tenant-id", team.as_str());
        }
        let response = request.send().await.expect("loopback request");
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    /// The list is asked in the team the request is in, for its caller, and
    /// answers these six fields and no other.
    #[tokio::test]
    async fn the_list_acts_in_the_requests_team_and_answers_six_fields() {
        let repositories = Arc::new(OneRepository::default());
        let (base, team) = served(repositories.clone()).await;

        let (status, body) = call(
            &base,
            Method::GET,
            "/v1/storage/git-left-behind",
            "both",
            Some(&team),
        )
        .await;

        assert_eq!(status, 200, "{body}");
        assert_eq!(
            body,
            json!([{
                "id": repositories.id,
                "label": "repo",
                "address": "https://git.example.test/org/repo.git",
                "added_by": "former-member",
                "added_at": chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
                "state": "ready",
            }])
        );
        assert_eq!(
            *repositories.asked.lock().unwrap(),
            vec![("list".to_string(), team, MANAGER.to_string())]
        );
    }

    #[tokio::test]
    async fn a_removal_acts_in_the_requests_team() {
        let repositories = Arc::new(OneRepository::default());
        let (base, team) = served(repositories.clone()).await;
        let id = Uuid::new_v4();

        let (status, body) = call(
            &base,
            Method::DELETE,
            &format!("/v1/storage/git-left-behind/{id}"),
            "both",
            Some(&team),
        )
        .await;

        assert_eq!(
            (status, body),
            (
                202,
                json!({ "success": true, "status": "deleting", "message": FILES_GO })
            )
        );
        assert_eq!(
            *repositories.asked.lock().unwrap(),
            vec![(format!("remove {id}"), team, MANAGER.to_string())]
        );
    }

    #[tokio::test]
    async fn a_removal_with_no_files_left_to_delete_says_nothing_of_them() {
        let repositories = Arc::new(OneRepository {
            files_gone: true,
            ..OneRepository::default()
        });
        let (base, team) = served(repositories).await;

        let (status, body) = call(
            &base,
            Method::DELETE,
            &format!("/v1/storage/git-left-behind/{}", Uuid::new_v4()),
            "both",
            Some(&team),
        )
        .await;

        assert_eq!((status, body), (200, json!({ "success": true })));
    }

    /// Without a team the request is in the caller's own workspace, and
    /// without its scope it does not reach the service.
    #[tokio::test]
    async fn no_team_or_no_scope_is_refused() {
        let repositories = Arc::new(OneRepository::default());
        let (base, team) = served(repositories.clone()).await;
        let one = format!("/v1/storage/git-left-behind/{}", Uuid::new_v4());

        for (method, path, token) in [
            (Method::GET, "/v1/storage/git-left-behind", "neither"),
            (Method::DELETE, one.as_str(), "reads"),
        ] {
            let (status, body) = call(&base, method, path, token, Some(&team)).await;
            assert_eq!(status, 403, "{body}");
        }
        assert!(repositories.asked.lock().unwrap().is_empty());

        let (status, body) = call(
            &base,
            Method::GET,
            "/v1/storage/git-left-behind",
            "both",
            None,
        )
        .await;
        assert_eq!(
            (status, body),
            (
                403,
                json!({ "error": LeftBehindError::NotTeamManager.to_string() })
            )
        );
    }
}

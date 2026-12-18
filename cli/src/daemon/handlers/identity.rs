// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Workload identity routes (AEGIS ADR-164 W2): read only
//!
//! | Route | Caller |
//! |-------|--------|
//! | `GET /v1/identity/issuers` | a person, in the tenant the request resolves to |
//! | `GET /v1/identity/bindings` | a person, in the tenant the request resolves to |
//!
//! The tenant is the one the tenant middleware resolved: the person's own,
//! or a team they are an active member of. Every member reads the team's
//! registry; nothing here writes it. Changes are the approval-gated
//! `aegis.identity.*` tools. An operator or a service account is refused.

use std::sync::Arc;

use aegis_orchestrator_core::application::workload_identity_service::WorkloadIdentityService;
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity};
use aegis_orchestrator_core::domain::tenant::TenantId;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::daemon::handlers::tenant_id_from_identity;

type Refusal = (StatusCode, Json<Value>);

/// State of the workload identity sub-router.
#[derive(Clone)]
pub(crate) struct IdentityState {
    /// `None` when the node has no registry: every route answers 503.
    pub(crate) service: Option<Arc<WorkloadIdentityService>>,
}

/// The `/v1/identity/*` list routes, merged into the daemon router beneath
/// the same authentication layers as every other route.
pub(crate) fn identity_router(state: IdentityState) -> Router {
    Router::new()
        .route("/v1/identity/issuers", get(list_issuers_handler))
        .route("/v1/identity/bindings", get(list_bindings_handler))
        .with_state(state)
}

fn refusal(status: StatusCode, error: &str) -> Refusal {
    (status, Json(json!({ "error": error })))
}

/// The tenant a person asks in; an operator or a service account is
/// refused.
fn member_tenant(
    identity: Option<&UserIdentity>,
    tenant: Option<&TenantId>,
) -> Result<TenantId, Refusal> {
    let identity =
        identity.ok_or_else(|| refusal(StatusCode::UNAUTHORIZED, "Authentication required"))?;
    match &identity.identity_kind {
        IdentityKind::ConsumerUser { .. } | IdentityKind::TenantUser { .. } => Ok(tenant
            .cloned()
            .unwrap_or_else(|| tenant_id_from_identity(Some(identity)))),
        IdentityKind::Operator { .. } | IdentityKind::ServiceAccount { .. } => Err(refusal(
            StatusCode::FORBIDDEN,
            "A workspace's workload identities are read by its members.",
        )),
    }
}

fn service(state: &IdentityState) -> Result<&Arc<WorkloadIdentityService>, Refusal> {
    state.service.as_ref().ok_or_else(|| {
        refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "Workload identity is not available on this node.",
        )
    })
}

fn failed(sentence: String) -> Refusal {
    refusal(StatusCode::INTERNAL_SERVER_ERROR, &sentence)
}

/// `GET /v1/identity/issuers`.
pub(crate) async fn list_issuers_handler(
    State(state): State<IdentityState>,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
) -> Result<Json<Value>, Refusal> {
    let tenant = member_tenant(identity.as_deref(), tenant.as_deref())?;
    let issuers = service(&state)?.issuers(&tenant).await.map_err(failed)?;
    Ok(Json(json!({ "count": issuers.len(), "issuers": issuers })))
}

/// `GET /v1/identity/bindings`.
pub(crate) async fn list_bindings_handler(
    State(state): State<IdentityState>,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
) -> Result<Json<Value>, Refusal> {
    let tenant = member_tenant(identity.as_deref(), tenant.as_deref())?;
    let bindings = service(&state)?.bindings(&tenant).await.map_err(failed)?;
    Ok(Json(
        json!({ "count": bindings.len(), "bindings": bindings }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aegis_orchestrator_core::application::workload_identity_service::TeamManagers;
    use aegis_orchestrator_core::domain::iam::AegisRole;
    use aegis_orchestrator_core::domain::workload_identity::{
        InMemoryWorkloadIdentityRepository, IssuerKind, IssuerSpec, RegistryStatus,
        WorkloadIdentityRepository,
    };
    use aegis_orchestrator_core::infrastructure::repositories::postgres_profile::InMemoryProfileRepository;
    use reqwest::Method;

    use crate::daemon::handlers::test_support::{
        consumer, identity_provider, operator, send, serve, service_account,
    };

    struct NoManagers;

    #[async_trait::async_trait]
    impl TeamManagers for NoManagers {
        async fn manages(&self, _: &TenantId, _: &str) -> anyhow::Result<bool> {
            Ok(false)
        }
    }

    const OWNER: &str = "owner-sub";
    const OTHER: &str = "other-sub";

    async fn base() -> String {
        let repo = Arc::new(InMemoryWorkloadIdentityRepository::new());
        let tenant = TenantId::for_consumer_user(OWNER).unwrap();
        repo.put_issuer(
            &tenant,
            &IssuerSpec {
                name: "forge".into(),
                issuer: "https://forge.test.example".into(),
                jwks_url: "https://forge.test.example/jwks.json".into(),
                kind: IssuerKind::Generic,
                audience: format!("https://api.test.example/tenants/{}", tenant.as_str()),
                algorithms: vec!["ES256".into()],
                max_token_lifetime_seconds: 300,
                run_url_template: None,
                status: RegistryStatus::Active,
            },
            OWNER,
        )
        .await
        .unwrap();
        let service = WorkloadIdentityService::new(
            repo,
            Arc::new(InMemoryProfileRepository::new()),
            Arc::new(NoManagers),
            Some("https://api.test.example".into()),
        );
        let iam = identity_provider(&[
            ("owner", consumer(OWNER), ""),
            ("other", consumer(OTHER), ""),
            ("operator", operator(AegisRole::Admin), ""),
            ("service", service_account(), ""),
        ]);
        serve(
            identity_router(IdentityState {
                service: Some(Arc::new(service)),
            }),
            Some(iam),
            None,
        )
        .await
    }

    #[tokio::test]
    async fn a_member_lists_their_workspaces_issuers_and_bindings_and_no_one_elses() {
        let base = base().await;
        let (status, body) = send(
            &base,
            &Method::GET,
            "/v1/identity/issuers",
            &None,
            Some("owner"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["count"], 1, "{body}");
        assert_eq!(body["issuers"][0]["issuer"], "https://forge.test.example");
        let (status, body) = send(
            &base,
            &Method::GET,
            "/v1/identity/bindings",
            &None,
            Some("owner"),
        )
        .await;
        assert_eq!((status, body["count"].clone()), (200, json!(0)), "{body}");

        let (status, body) = send(
            &base,
            &Method::GET,
            "/v1/identity/issuers",
            &None,
            Some("other"),
        )
        .await;
        assert_eq!((status, body["count"].clone()), (200, json!(0)), "{body}");
    }

    #[tokio::test]
    async fn the_routes_are_read_only_and_refuse_operators_services_and_strangers() {
        let base = base().await;
        for path in ["/v1/identity/issuers", "/v1/identity/bindings"] {
            let (status, _) = send(&base, &Method::GET, path, &None, None).await;
            assert_eq!(status, 401, "{path} unauthenticated");
            for who in ["operator", "service"] {
                let (status, body) = send(&base, &Method::GET, path, &None, Some(who)).await;
                assert_eq!(status, 403, "{path} as {who}: {body}");
            }
            for method in [Method::POST, Method::PUT, Method::DELETE] {
                let (status, _) = send(&base, &method, path, &Some(json!({})), Some("owner")).await;
                assert_eq!(status, 405, "{method} {path}");
            }
        }
    }
}

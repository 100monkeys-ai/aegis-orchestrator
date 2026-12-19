// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Workload identity routes (AEGIS ADR-164 W2, W3)
//!
//! | Route | Caller |
//! |-------|--------|
//! | `GET /v1/identity/issuers` | a person, in the tenant the request resolves to |
//! | `GET /v1/identity/bindings` | a person, in the tenant the request resolves to |
//! | `POST /v1/identity/token` | anyone holding a subject token (RFC 8693) |
//!
//! The token exchange is exempt from the Keycloak middleware: its subject
//! token, a CI job's OIDC JWT, is its only credential. Its refusals are
//! limited per client address, the one core can trust: `CF-Connecting-IP`
//! from a trusted proxy, else the socket peer, never `X-Forwarded-For`.
//!
//! The tenant is the one the tenant middleware resolved: the person's own,
//! or a team they are an active member of. Every member reads the team's
//! registry; nothing here writes it. Changes are the approval-gated
//! `aegis.identity.*` tools. An operator or a service account is refused.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use aegis_orchestrator_core::application::workload_identity_exchange::TokenExchangeService;
use aegis_orchestrator_core::application::workload_identity_service::WorkloadIdentityService;
use aegis_orchestrator_core::domain::client_address::{trusted_client_address, Cidr};
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workload_identity_exchange::{
    ExchangeRefusal, RefusalReason, MAX_EXCHANGE_BODY_BYTES,
};
use axum::extract::connect_info::ConnectInfo;
use axum::extract::{Extension, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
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

/// State of the token exchange route.
#[derive(Clone)]
pub(crate) struct ExchangeState {
    /// `None` when the node has no exchange: the route answers 503.
    pub(crate) service: Option<Arc<TokenExchangeService>>,
    /// `spec.workload_identity.trusted_proxies`.
    pub(crate) trusted_proxies: Arc<Vec<Cidr>>,
}

/// `POST /v1/identity/token`, merged beneath the same layers as every other
/// route and exempt from the Keycloak middleware.
pub(crate) fn token_exchange_router(state: ExchangeState) -> Router {
    Router::new()
        .route("/v1/identity/token", post(token_exchange_handler))
        .with_state(state)
}

/// The address core trusts for a request: `CF-Connecting-IP` when the
/// socket peer is a trusted proxy, else the peer. A server mounted without
/// connection info keys every request on one address.
fn client_address(request: &Request, trusted: &[Cidr]) -> IpAddr {
    let Some(ConnectInfo(peer)) = request.extensions().get::<ConnectInfo<SocketAddr>>() else {
        tracing::warn!("the token exchange has no socket peer; every request shares one key");
        return IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    };
    let edge = request
        .headers()
        .get("cf-connecting-ip")
        .and_then(|v| v.to_str().ok());
    trusted_client_address(peer.ip(), edge, trusted)
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn exchange_refused(refusal: ExchangeRefusal) -> Response {
    let status =
        StatusCode::from_u16(refusal.reason.status()).unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
    no_store((status, Json(refusal.body())).into_response())
}

/// `POST /v1/identity/token`: RFC 8693's token exchange.
pub(crate) async fn token_exchange_handler(
    State(state): State<ExchangeState>,
    request: Request,
) -> Response {
    let Some(service) = state.service.clone() else {
        return exchange_refused(ExchangeRefusal::new(RefusalReason::ExchangeUnavailable));
    };
    let client = client_address(&request, &state.trusted_proxies);
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    // A body past the cap is read as empty, which no exchange accepts.
    let body = axum::body::to_bytes(request.into_body(), MAX_EXCHANGE_BODY_BYTES)
        .await
        .unwrap_or_default();
    match service
        .exchange(content_type.as_deref(), &body, client)
        .await
    {
        Ok(grant) => no_store((StatusCode::OK, Json(grant.body())).into_response()),
        Err(refusal) => exchange_refused(refusal),
    }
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
        IdentityKind::Operator { .. }
        | IdentityKind::ServiceAccount { .. }
        | IdentityKind::Workload { .. } => Err(refusal(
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

#[cfg(test)]
mod exchange_tests {
    //! `POST /v1/identity/token` over HTTP, beneath the daemon's layers.
    use std::collections::HashMap;

    use super::*;
    use aegis_orchestrator_core::application::workload_identity_exchange::MachineTokenVerifier;
    use aegis_orchestrator_core::domain::node_config::{IamConfig, IamRealmConfig};
    use aegis_orchestrator_core::domain::secrets::{
        DomainDynamicSecret, SecretStore, SecretsError, SensitiveString,
    };
    use aegis_orchestrator_core::domain::workload_identity::{
        tenant_audience, BindingSpec, InMemoryWorkloadIdentityRepository, IssuerKind, IssuerSpec,
        RegistryStatus, WorkloadIdentityRepository, GITHUB_ACTIONS_ISSUER,
    };
    use aegis_orchestrator_core::domain::workload_identity_exchange::{
        InMemorySubjectJtiStore, InMemoryWorkloadAuditLog, GRANT_TYPE_TOKEN_EXCHANGE,
        TOKEN_TYPE_JWT,
    };
    use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
    use aegis_orchestrator_core::infrastructure::iam::StandardIamService;
    use aegis_orchestrator_core::infrastructure::rate_limit::exchange_limits::ExchangeRateLimits;
    use aegis_orchestrator_core::infrastructure::workload_identity_jwks::{
        IssuerKeyCache, JwksFetchError, JwksSource,
    };
    use base64::Engine;
    use sha2::{Digest, Sha256};
    use uuid::Uuid;

    use crate::daemon::handlers::test_support::serve_connected;

    const ORIGIN: &str = "https://api.test.example";
    const TENANT: &str = "t-465fa94f-36a6-464b-b82d-88f2bc07b03e";
    const GH_JWKS: &str = "https://token.actions.githubusercontent.com/.well-known/jwks";
    const RSA_PEM: &str = "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEAmWtpvUNARl+B9DenjbtDMcwfwkX4k7xYgkbLBJ7ON2VUPEfx\nHfOe50KqxX6AJzvHIaEWyOPM/J4YYIzO12nNzjKRElPSp5PDDigKYJePhxPl1bQn\nrY2A/L1GaVWx2rDjZqtldjJiuOI6CdsDT+GF+Twd1O4H2OMhYk6iATQqGzJQxKnd\nHEMdQqFa2NhDpuyEl9xhcUUVUboQR0+a8hfdoNTqhedK2ImTQ0JDFwt5e1c/XCLT\nj5PWfKJeHxqBYrt2hPgo8fjE0S6BX2fCOqUQ//4kPyI0ik5AZAOZ0o2RSEZn0Gei\nW3HiUl0kIMDuIMD12AMjzN5ePcHcl39zq96syQIDAQABAoIBAAEnNkNJUYPRDSzj\n6N6BEZeAp5WrVdIEhQLiR0dJXqhJ/4qD+CkWzpr2J0Lv6qmXIqYaLub+UzqqJBgp\nFdGIsFyK9T6egbTnilWcitSEXqM0zMdltix03/PQE4y+5bo/FkAvT3EEe5Kx4o8/\n64SDhqjwM3e/eRGRAJQVzOuiAIB5oy2JdDxa0JZXHU8ilKahu2GjpBAGajLD5T17\nZjHKsIfLJAQSqfxfCMnBIhqLVlUuWDoEIoBKv6bGHC7D6ElxvZRpb9JFuuigs/l5\n8rg+R7bv+7Uz9P0FVyyLFRt5puQJa1SuwgHhfK0KDnssWbeJhVXvmeSa3Z2cl0Wp\nbWT/XgECgYEA0iCyFhn3hnLlXBJHZGlTm/6qJpcSX9fIoLKMm1/GEXHJqSqyhWdE\nC7vJOkySHbNQ36sxxI+P2DteaEZMMwimzNFmw7Em1g334eTmXAhr/1qrFWzjysTN\nJWlsDfh7uDg/RO52P0kK723uvIrh82lf5Dva3wt99TH/R3TzLKXNbEsCgYEAuul/\nbE4glHKI9v4OZowrhBMnNCjpHMzS0aMLKpsu07ZVPn1HKnqxtt4IioiHQ9O0UcV6\nbXSYLhf42VxJYZ4xQ7uDGeB0Z84Pkd+d1S7ughV7QgweaIHmfAQAg+iSolOlcvyz\nM58zShVXiSaqzNp75Ai1tjkbuo/HWgLwvIDydrsCgYEAkwQXNYlzepkWykVrt+BN\nhD44lAls7KvQDkb+Q5NNxFTFkFt0TgwDOuZnEygRr0APnH5tsqXzMYnQMsrEc4xh\nD7qO2OowTuG1BlKdrdSioyWvv6zQ78Sj98H7vQaWoTyRX8wr5XlYck6LE1VkY2bd\nlZUfPKEQvqX9guRbY2iaAmMCgYA5Ptpv6V3BGXMpcpYmgjexs8wGBaGf2HuZCT6a\nRf0JioaBJQ1uzTUwtMAY7ce/1k8b3EeqzlLtixoEOGehJjogbIWynzQHtuy92KcW\na9FQthOSHvQRPffBc9hUjh6a6NN7bDnWTaP/xJmSv+z/4MqhBKnirYr4kKCVyODC\nWxvnkQKBgQDAL4bBoWRBtJJHLmMMgweY421W497kl4BvAiur36WT99fknp5ktqRU\nPxTp4+a+lU1gc393kfJvUeIVYX1vJs0tS+YkNVpCrC5hBmVaemd5Vav1q13+/sZ/\ncpc0iRy0EDCDXsAbf/guJdqShW1x1cB1moHFiM+8FsM80SsAZavjnQ==\n-----END RSA PRIVATE KEY-----";
    const RSA_N: &str = "mWtpvUNARl-B9DenjbtDMcwfwkX4k7xYgkbLBJ7ON2VUPEfxHfOe50KqxX6AJzvHIaEWyOPM_J4YYIzO12nNzjKRElPSp5PDDigKYJePhxPl1bQnrY2A_L1GaVWx2rDjZqtldjJiuOI6CdsDT-GF-Twd1O4H2OMhYk6iATQqGzJQxKndHEMdQqFa2NhDpuyEl9xhcUUVUboQR0-a8hfdoNTqhedK2ImTQ0JDFwt5e1c_XCLTj5PWfKJeHxqBYrt2hPgo8fjE0S6BX2fCOqUQ__4kPyI0ik5AZAOZ0o2RSEZn0GeiW3HiUl0kIMDuIMD12AMjzN5ePcHcl39zq96syQ";

    struct OneIssuer;

    #[async_trait::async_trait]
    impl JwksSource for OneIssuer {
        async fn fetch(&self, _: &str) -> Result<Vec<u8>, JwksFetchError> {
            Ok(serde_json::to_vec(&json!({ "keys": [
                { "kty": "RSA", "kid": "gh-1", "alg": "RS256", "use": "sig", "n": RSA_N, "e": "AQAB" }
            ] }))
            .unwrap())
        }
    }

    /// A Transit stand-in signing with a keyed digest under version 1.
    struct FakeTransit;

    #[async_trait::async_trait]
    impl SecretStore for FakeTransit {
        async fn read(
            &self,
            _: &str,
            _: &str,
        ) -> Result<HashMap<String, SensitiveString>, SecretsError> {
            unimplemented!()
        }
        async fn write(
            &self,
            _: &str,
            _: &str,
            _: HashMap<String, SensitiveString>,
        ) -> Result<(), SecretsError> {
            unimplemented!()
        }
        async fn generate_dynamic(
            &self,
            _: &str,
            _: &str,
        ) -> Result<DomainDynamicSecret, SecretsError> {
            unimplemented!()
        }
        async fn renew_lease(
            &self,
            _: &str,
            _: std::time::Duration,
        ) -> Result<std::time::Duration, SecretsError> {
            unimplemented!()
        }
        async fn revoke_lease(&self, _: &str) -> Result<(), SecretsError> {
            unimplemented!()
        }
        async fn transit_sign(&self, key: &str, data: &[u8]) -> Result<String, SecretsError> {
            let mac = Sha256::new()
                .chain_update(key)
                .chain_update(data)
                .finalize();
            Ok(format!(
                "vault:v1:{}",
                base64::engine::general_purpose::STANDARD.encode(mac)
            ))
        }
        async fn transit_verify(
            &self,
            key: &str,
            data: &[u8],
            sig: &str,
        ) -> Result<bool, SecretsError> {
            Ok(sig == self.transit_sign(key, data).await?)
        }
        async fn transit_encrypt(&self, _: &str, _: &[u8]) -> Result<String, SecretsError> {
            unimplemented!()
        }
        async fn transit_decrypt(&self, _: &str, _: &str) -> Result<Vec<u8>, SecretsError> {
            unimplemented!()
        }
    }

    fn tenant() -> TenantId {
        TenantId::new(TENANT).unwrap()
    }

    struct Node {
        base: String,
        verifier: MachineTokenVerifier,
    }

    /// A node with a GitHub issuer and one binding, its exchange mounted
    /// with the identity list routes beneath `iam` (if any), trusting
    /// `trusted` proxies.
    async fn node(
        trusted: &[&str],
        iam: Option<Arc<dyn aegis_orchestrator_core::domain::iam::IdentityProvider>>,
    ) -> Node {
        let registry = Arc::new(InMemoryWorkloadIdentityRepository::new());
        let gh = registry
            .put_issuer(
                &tenant(),
                &IssuerSpec {
                    name: "github".into(),
                    issuer: GITHUB_ACTIONS_ISSUER.into(),
                    jwks_url: GH_JWKS.into(),
                    kind: IssuerKind::Github,
                    audience: tenant_audience(ORIGIN, &tenant()),
                    algorithms: vec!["RS256".into()],
                    max_token_lifetime_seconds: 3600,
                    run_url_template: None,
                    status: RegistryStatus::Active,
                },
                "owner",
            )
            .await
            .unwrap()
            .after
            .unwrap();
        let spec: BindingSpec = serde_json::from_value(json!({
            "name": "deploy",
            "claim_matches": { "repository_id": "123", "repository_owner_id": "456",
                               "ref": "refs/heads/main" },
            "profile": Uuid::new_v4(),
            "security_context": "zaru-pro",
        }))
        .unwrap();
        registry
            .put_binding(&tenant(), gh.id, &spec, "owner")
            .await
            .unwrap();
        let transit: Arc<dyn SecretStore> = Arc::new(FakeTransit);
        let service = TokenExchangeService::new(
            registry.clone(),
            Arc::new(IssuerKeyCache::new(Arc::new(OneIssuer))),
            Arc::new(InMemorySubjectJtiStore::new()),
            Arc::new(InMemoryWorkloadAuditLog::new()),
            transit.clone(),
            ORIGIN.to_string(),
            Arc::new(ExchangeRateLimits::new()),
        );
        let trusted: Vec<Cidr> = trusted.iter().map(|c| c.parse().unwrap()).collect();
        let router = token_exchange_router(ExchangeState {
            service: Some(Arc::new(service)),
            trusted_proxies: Arc::new(trusted),
        })
        .merge(identity_router(IdentityState { service: None }));
        Node {
            base: serve_connected(router, iam).await,
            verifier: MachineTokenVerifier::new(transit, ORIGIN.to_string(), registry),
        }
    }

    fn subject_token() -> String {
        let now = chrono::Utc::now().timestamp();
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
        header.kid = Some("gh-1".into());
        jsonwebtoken::encode(
            &header,
            &json!({
                "iss": GITHUB_ACTIONS_ISSUER,
                "aud": tenant_audience(ORIGIN, &tenant()),
                "sub": "repo:acme/app:ref:refs/heads/main",
                "repository_id": "123", "repository_owner_id": "456",
                "ref": "refs/heads/main",
                "iat": now, "nbf": now, "exp": now + 300,
                "jti": Uuid::new_v4().to_string(),
            }),
            &jsonwebtoken::EncodingKey::from_rsa_pem(RSA_PEM.as_bytes()).unwrap(),
        )
        .unwrap()
    }

    /// POST an exchange of `token` with extra `headers`; the status, the
    /// `Cache-Control` header and the body.
    async fn exchange(
        base: &str,
        token: &str,
        headers: &[(&str, String)],
    ) -> (u16, Option<String>, Value) {
        let mut req = reqwest::Client::new()
            .post(format!("{base}/v1/identity/token"))
            .form(&[
                ("grant_type", GRANT_TYPE_TOKEN_EXCHANGE),
                ("subject_token", token),
                ("subject_token_type", TOKEN_TYPE_JWT),
                ("audience", TENANT),
            ]);
        for (name, value) in headers {
            req = req.header(*name, value);
        }
        let resp = req.send().await.expect("loopback request");
        let status = resp.status().as_u16();
        let cache = resp
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let body = resp.json().await.unwrap_or(Value::Null);
        (status, cache, body)
    }

    fn keycloak() -> Arc<dyn aegis_orchestrator_core::domain::iam::IdentityProvider> {
        let config = IamConfig {
            realms: vec![IamRealmConfig {
                slug: "zaru-consumer".into(),
                issuer_url: "https://auth.test.example/realms/zaru-consumer".into(),
                jwks_uri:
                    "https://auth.test.example/realms/zaru-consumer/protocol/openid-connect/certs"
                        .into(),
                audience: "aegis-orchestrator".into(),
                kind: "consumer".into(),
                first_party_clients: vec![],
            }],
            jwks_cache_ttl_seconds: 300,
            claims: Default::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        Arc::new(StandardIamService::new(&config, Arc::new(EventBus::new(16))).unwrap())
    }

    #[tokio::test]
    async fn the_exchange_answers_without_a_keycloak_token_and_is_never_cached() {
        let node = node(&[], Some(keycloak())).await;
        let (status, cache, body) = exchange(&node.base, &subject_token(), &[]).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert_eq!(body["token_type"], "Bearer");
        assert_eq!(
            body["issued_token_type"],
            "urn:ietf:params:oauth:token-type:access_token"
        );
        assert_eq!(body["expires_in"], 300);
        assert_eq!(body["scope"], "binding:deploy");
        let token = body["access_token"].as_str().unwrap();
        assert!(node.verifier.verify(token).await.is_ok());

        let (status, cache, body) = exchange(&node.base, "not-a-jwt", &[]).await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert_eq!(body["error"], "invalid_request");
        assert_eq!(body["reason"], "exchange_malformed");
        assert_eq!(
            body["error_description"],
            "The exchange request is missing a parameter or has one it does not accept."
        );
    }

    #[tokio::test]
    async fn the_issued_token_is_refused_on_a_keycloak_rest_route() {
        let node = node(&[], Some(keycloak())).await;
        let (status, _, body) = exchange(&node.base, &subject_token(), &[]).await;
        assert_eq!(status, 200, "{body}");
        let token = body["access_token"].as_str().unwrap().to_string();
        let resp = reqwest::Client::new()
            .get(format!("{}/v1/identity/issuers", node.base))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status().as_u16(),
            401,
            "a machine token is no Keycloak token"
        );
    }

    /// Twenty refusals from one address, then the next is held.
    async fn spend_refusals(base: &str, headers: impl Fn(usize) -> Vec<(&'static str, String)>) {
        for i in 0..20 {
            let (status, _, body) = exchange(base, "not-a-jwt", &headers(i)).await;
            assert_eq!(
                (status, body["reason"].clone()),
                (400, json!("exchange_malformed")),
                "refusal {i}"
            );
        }
    }

    #[tokio::test]
    async fn a_spoofed_x_forwarded_for_does_not_change_the_refusal_key() {
        let node = node(&["10.0.0.0/8"], None).await;
        spend_refusals(&node.base, |i| {
            vec![("x-forwarded-for", format!("203.0.113.{i}"))]
        })
        .await;
        let (status, _, body) = exchange(
            &node.base,
            "not-a-jwt",
            &[("x-forwarded-for", "198.51.100.77".to_string())],
        )
        .await;
        assert_eq!(
            (status, body["reason"].clone()),
            (429, json!("rate_limited")),
            "a fresh X-Forwarded-For must not buy a fresh budget: {body}"
        );
        assert_eq!(body["error"], "slow_down");
    }

    #[tokio::test]
    async fn an_untrusted_peer_is_keyed_on_itself_whatever_cf_connecting_ip_says() {
        // The loopback test client is no trusted proxy here.
        let node = node(&["10.0.0.0/8"], None).await;
        spend_refusals(&node.base, |i| {
            vec![("cf-connecting-ip", format!("203.0.113.{i}"))]
        })
        .await;
        let (status, _, body) = exchange(
            &node.base,
            "not-a-jwt",
            &[("cf-connecting-ip", "198.51.100.77".to_string())],
        )
        .await;
        assert_eq!(
            (status, body["reason"].clone()),
            (429, json!("rate_limited")),
            "{body}"
        );
    }

    #[tokio::test]
    async fn a_trusted_peer_is_keyed_on_cf_connecting_ip() {
        // The loopback test client stands for the edge proxy.
        let node = node(&["127.0.0.0/8"], None).await;
        let from = |ip: &str| vec![("cf-connecting-ip", ip.to_string())];
        spend_refusals(&node.base, |_| from("203.0.113.5")).await;
        let (status, _, body) = exchange(&node.base, "not-a-jwt", &from("203.0.113.5")).await;
        assert_eq!(
            (status, body["reason"].clone()),
            (429, json!("rate_limited")),
            "{body}"
        );
        let (status, _, body) = exchange(&node.base, "not-a-jwt", &from("203.0.113.6")).await;
        assert_eq!(
            (status, body["reason"].clone()),
            (400, json!("exchange_malformed")),
            "another client behind the edge has its own budget: {body}"
        );
    }
}

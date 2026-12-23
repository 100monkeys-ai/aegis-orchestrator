// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The machine read: `POST /v1/vault/machine-read` (AEGIS ADR-164 W7)
//!
//! The holder of an issued machine token reads one granted field of one
//! secret in its binding tenant's `secrets/` store, once per token. The
//! route is exempt from the Keycloak middleware: the machine token, verified
//! by the service with its binding re-read, is its only credential.
//!
//! Every answer carries `Cache-Control: no-store`. A refusal is the token
//! exchange's body shape (`error`, `error_description`, `reason`); a 401
//! also carries `WWW-Authenticate: Bearer error="invalid_token"`.

use std::sync::Arc;

use aegis_orchestrator_core::application::machine_read_service::MachineReadService;
use aegis_orchestrator_core::domain::machine_read::{
    MachineReadReason, MachineReadRefusal, MAX_MACHINE_READ_BODY_BYTES,
};
use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};

/// State of the machine read route.
#[derive(Clone)]
pub(crate) struct MachineReadState {
    /// `None` when the node has no machine read: the route answers 503.
    pub(crate) service: Option<Arc<MachineReadService>>,
}

/// `POST /v1/vault/machine-read`, merged beneath the same layers as every
/// other route and exempt from the Keycloak middleware.
pub(crate) fn machine_read_router(state: MachineReadState) -> Router {
    Router::new()
        .route("/v1/vault/machine-read", post(machine_read_handler))
        .with_state(state)
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn refused(refusal: MachineReadRefusal) -> Response {
    let status =
        StatusCode::from_u16(refusal.reason.status()).unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
    let mut response = no_store((status, Json(refusal.body())).into_response());
    if status == StatusCode::UNAUTHORIZED {
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer error=\"invalid_token\""),
        );
    }
    response
}

/// The machine token a request presents as `Authorization: Bearer`.
fn bearer(request: &Request) -> Option<String> {
    request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
}

/// `POST /v1/vault/machine-read`: `{"path", "field"}` with the machine
/// token as Bearer.
pub(crate) async fn machine_read_handler(
    State(state): State<MachineReadState>,
    request: Request,
) -> Response {
    let Some(service) = state.service.clone() else {
        return refused(MachineReadRefusal::new(MachineReadReason::VaultUnavailable));
    };
    let token = bearer(&request);
    // A body past the cap is read as empty, which no read accepts.
    let body = axum::body::to_bytes(request.into_body(), MAX_MACHINE_READ_BODY_BYTES)
        .await
        .unwrap_or_default();
    match service.read(token.as_deref(), &body).await {
        Ok(answer) => no_store((StatusCode::OK, Json(answer.body())).into_response()),
        Err(refusal) => refused(refusal),
    }
}

#[cfg(test)]
mod tests {
    //! `POST /v1/vault/machine-read` over HTTP, beneath the daemon's layers
    //! with the Keycloak middleware on.
    use std::collections::HashMap;

    use super::*;
    use aegis_orchestrator_core::application::cluster::NodeTokenIssuer;
    use aegis_orchestrator_core::application::secret_write_service::SecretStoreKind;
    use aegis_orchestrator_core::application::workload_identity_exchange::MachineTokenVerifier;
    use aegis_orchestrator_core::domain::iam::IdentityProvider;
    use aegis_orchestrator_core::domain::machine_read::InMemoryMachineTokenReadStore;
    use aegis_orchestrator_core::domain::node_config::{IamConfig, IamRealmConfig};
    use aegis_orchestrator_core::domain::secrets::{
        DomainDynamicSecret, SecretStore, SecretsError, SensitiveString, VersionedSecret,
    };
    use aegis_orchestrator_core::domain::tenant::TenantId;
    use aegis_orchestrator_core::domain::workload_identity::{
        tenant_audience, BindingSpec, InMemoryWorkloadIdentityRepository, IssuerKind, IssuerSpec,
        RegistryStatus, WorkloadIdentityRepository, GITHUB_ACTIONS_ISSUER,
    };
    use aegis_orchestrator_core::domain::workload_identity_exchange::{
        machine_subject, InMemoryWorkloadAuditLog, MachineTokenBinding, MachineTokenClaims,
        MACHINE_TOKEN_AUDIENCE, MACHINE_TOKEN_TRANSIT_KEY, MACHINE_TOKEN_TYP,
    };
    use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
    use aegis_orchestrator_core::infrastructure::iam::StandardIamService;
    use aegis_orchestrator_core::infrastructure::rate_limit::exchange_limits::MachineCallLimits;
    use aegis_orchestrator_core::infrastructure::secrets_manager::TestSecretStore;
    use base64::Engine;
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use uuid::Uuid;

    use crate::daemon::handlers::test_support::serve_connected;

    const ORIGIN: &str = "https://api.test.example";
    const TENANT: &str = "t-465fa94f-36a6-464b-b82d-88f2bc07b03e";
    const VALUE: &str = "cf-api-token-90f1e2d3";

    /// Transit signing with a keyed digest under version 1, over an
    /// in-memory KV store that keeps versions.
    #[derive(Default)]
    struct FakeVault {
        kv: TestSecretStore,
    }

    #[async_trait::async_trait]
    impl SecretStore for FakeVault {
        async fn read(
            &self,
            e: &str,
            p: &str,
        ) -> Result<HashMap<String, SensitiveString>, SecretsError> {
            self.kv.read(e, p).await
        }
        async fn write(
            &self,
            e: &str,
            p: &str,
            s: HashMap<String, SensitiveString>,
        ) -> Result<(), SecretsError> {
            self.kv.write(e, p, s).await
        }
        async fn read_versioned(&self, e: &str, p: &str) -> Result<VersionedSecret, SecretsError> {
            self.kv.read_versioned(e, p).await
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

    fn keycloak() -> Arc<dyn IdentityProvider> {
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

    /// A node with one GitHub issuer and a binding granting
    /// `deploy/cloudflare#token`, the secret stored, the route mounted under
    /// the Keycloak middleware; its base URL and a machine token.
    async fn node() -> (String, String) {
        let tenant = TenantId::new(TENANT).unwrap();
        let registry = Arc::new(InMemoryWorkloadIdentityRepository::new());
        let issuer = registry
            .put_issuer(
                &tenant,
                &IssuerSpec {
                    name: "github".into(),
                    issuer: GITHUB_ACTIONS_ISSUER.into(),
                    jwks_url: format!("{GITHUB_ACTIONS_ISSUER}/.well-known/jwks"),
                    kind: IssuerKind::Github,
                    audience: tenant_audience(ORIGIN, &tenant),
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
            "claim_matches": { "repository_id": "123", "repository_owner_id": "456" },
            "profile": Uuid::new_v4(),
            "security_context": "zaru-pro",
            "vault_paths": ["deploy/cloudflare#token"],
        }))
        .unwrap();
        let binding = registry
            .put_binding(&tenant, issuer.id, &spec, "owner")
            .await
            .unwrap()
            .after
            .unwrap();
        let vault = Arc::new(FakeVault::default());
        let at = SecretStoreKind::Workspace
            .location(&tenant, "deploy/cloudflare")
            .unwrap();
        let mut fields = HashMap::new();
        fields.insert("token".to_string(), SensitiveString::new(VALUE));
        vault
            .write(&at.effective_mount(), at.path(), fields)
            .await
            .unwrap();
        let service = MachineReadService::new(
            Arc::new(MachineTokenVerifier::new(
                vault.clone(),
                ORIGIN.to_string(),
                registry,
            )),
            Arc::new(InMemoryMachineTokenReadStore::new()),
            Arc::new(InMemoryWorkloadAuditLog::new()),
            vault.clone(),
            Arc::new(MachineCallLimits::new()),
        );
        let now = chrono::Utc::now().timestamp();
        let token = NodeTokenIssuer::new(vault, MACHINE_TOKEN_TRANSIT_KEY.into())
            .with_typ(MACHINE_TOKEN_TYP)
            .issue(&MachineTokenClaims {
                iss: ORIGIN.into(),
                aud: MACHINE_TOKEN_AUDIENCE.into(),
                sub: machine_subject(&tenant, issuer.id),
                tenant_id: TENANT.into(),
                binding: MachineTokenBinding {
                    id: binding.id,
                    revision: binding.revision,
                },
                jti: Uuid::new_v4().to_string(),
                iat: now,
                exp: now + 300,
                src: json!({}),
                src_fp: "ab".repeat(32),
            })
            .await
            .unwrap();
        // A Keycloak REST route beside it: one no machine token reaches
        // (AEGIS ADR-164 W6).
        let router = machine_read_router(MachineReadState {
            service: Some(Arc::new(service)),
        })
        .route(
            "/v1/executions",
            axum::routing::get(|| async { "a Keycloak route answered" }),
        );
        (serve_connected(router, Some(keycloak())).await, token)
    }

    /// POST a read with `bearer`; status, `Cache-Control`,
    /// `WWW-Authenticate` and body.
    async fn post_read(
        base: &str,
        bearer: Option<&str>,
    ) -> (u16, Option<String>, Option<String>, Value) {
        let mut req = reqwest::Client::new()
            .post(format!("{base}/v1/vault/machine-read"))
            .json(&json!({ "path": "deploy/cloudflare", "field": "token" }));
        if let Some(token) = bearer {
            req = req.bearer_auth(token);
        }
        let resp = req.send().await.expect("loopback request");
        let header = |name: &str| {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let (cache, challenge) = (header("cache-control"), header("www-authenticate"));
        let status = resp.status().as_u16();
        (
            status,
            cache,
            challenge,
            resp.json().await.unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn a_machine_token_reads_through_the_keycloak_layers_once_and_is_never_cached() {
        let (base, token) = node().await;
        let (status, cache, _, body) = post_read(&base, Some(&token)).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert_eq!(
            body,
            json!({ "path": "deploy/cloudflare", "field": "token", "version": 1, "value": VALUE })
        );
        let (status, cache, _, body) = post_read(&base, Some(&token)).await;
        assert_eq!(
            (status, body["reason"].clone()),
            (409, json!("already_read"))
        );
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert_eq!(
            body["error_description"],
            "This token has already read deploy/cloudflare#token. Exchange a fresh token."
        );
    }

    #[tokio::test]
    async fn a_read_with_no_valid_machine_token_is_401_with_a_bearer_challenge() {
        let (base, _) = node().await;
        for bearer in [None, Some("not-a-jwt")] {
            let (status, cache, challenge, body) = post_read(&base, bearer).await;
            assert_eq!(
                (status, body["reason"].clone()),
                (401, json!("machine_token_invalid")),
                "{bearer:?}: {body}"
            );
            assert_eq!(cache.as_deref(), Some("no-store"));
            assert_eq!(challenge.as_deref(), Some("Bearer error=\"invalid_token\""));
            assert_eq!(body["error"], "invalid_token");
        }
    }

    /// A machine token is no Keycloak token: a REST route behind the
    /// Keycloak middleware refuses it 401, and answers nothing of its own.
    #[tokio::test]
    async fn a_machine_token_is_refused_on_a_keycloak_rest_route() {
        let (base, token) = node().await;
        let resp = reqwest::Client::new()
            .get(format!("{base}/v1/executions"))
            .bearer_auth(&token)
            .send()
            .await
            .expect("loopback request");
        assert_eq!(resp.status().as_u16(), 401);
        let body = resp.text().await.unwrap_or_default();
        assert!(!body.contains("a Keycloak route answered"), "{body}");
    }
}

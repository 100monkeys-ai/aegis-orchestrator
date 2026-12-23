// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # IAM/OIDC HTTP Auth Middleware (ADR-041)
//!
//! Axum middleware layer that validates IAM/OIDC Bearer JWTs on incoming HTTP
//! requests. When authentication succeeds, the resolved [`crate::domain::iam::UserIdentity`] is
//! inserted into the request's extensions for use by downstream handlers.
//!
//! ## Exempt Paths
//!
//! The following paths are exempt from JWT validation (they use alternative
//! auth mechanisms):
//! - `/health` — health check
//! - `/v1/dispatch-gateway/*` — Dispatch Protocol (container ↔ orchestrator)
//! - `/v1/seal/attest` — SEAL attestation handshake
//! - `/v1/seal/invoke` — SEAL tool invocation (uses SecurityToken)
//! - `/v1/seal/tools` — SEAL tool discovery metadata
//! - `/v1/webhooks/*` — webhook ingestion (HMAC auth)
//!
//! Note: ALL `/v1/executions/*` endpoints require JWT auth — each handler
//! enforces a fine-grained scope via `scope_guard.require(...)`. These paths
//! are NOT exempt.
//!
//! Note: `/v1/temporal-events` is NOT exempt — it validates its own Bearer JWT
//! from the `aegis-temporal-worker` service account directly in the handler.

use crate::domain::iam::IdentityProvider;
use axum::{
    extract::Request,
    http::{header, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::sync::Arc;
use tracing::warn;

/// Scopes extracted from the validated JWT. Populated by `iam_auth_middleware`.
/// Use `scope_guard.require("agent:execute")?` in handlers for fine-grained enforcement.
#[derive(Clone, Debug, Default)]
pub struct ScopeGuard(pub Vec<String>);

impl ScopeGuard {
    pub fn require(
        &self,
        scope: &str,
    ) -> Result<(), (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
        if self.0.iter().any(|s| s == scope) {
            Ok(())
        } else {
            Err((
                axum::http::StatusCode::FORBIDDEN,
                axum::Json(serde_json::json!({
                    "error": "insufficient_scope",
                    "required": scope
                })),
            ))
        }
    }
}

impl<S> axum::extract::FromRequestParts<S> for ScopeGuard
where
    S: Send + Sync,
{
    type Rejection = (axum::http::StatusCode, axum::Json<serde_json::Value>);

    fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> impl std::future::Future<Output = Result<Self, Self::Rejection>> + Send {
        let guard = parts
            .extensions
            .get::<ScopeGuard>()
            .cloned()
            .unwrap_or_default();
        std::future::ready(Ok(guard))
    }
}

/// The validated JWT's full claims, inserted beside the identity wherever
/// the middleware attaches one. The operator escalation's routes read the
/// token's `azp` and `consumer_sub` from it (AEGIS ADR-129 D10, D13).
#[derive(Clone, Debug, Default)]
pub struct TokenClaims(pub serde_json::Value);

impl TokenClaims {
    /// A string claim, if present.
    pub fn str_claim(&self, name: &str) -> Option<&str> {
        self.0.get(name).and_then(|v| v.as_str())
    }
}
pub use crate::domain::iam::{is_connection_scope, CONNECTION_SCOPE};

/// The one route besides the SEAL routes a connection's token reaches.
pub const CONNECTION_RESOLVE_PATH: &str = "/v1/mcp-connections/resolve";

/// Whether this middleware refuses a valid token with `scope` on `path`: a
/// connection's token reaches its resolve route only (the SEAL routes are
/// exempt and authenticate it themselves), as an `aegis_*` key reaches
/// none of these routes.
pub fn refuses_connection_token(path: &str, scope: &str) -> bool {
    is_connection_scope(scope) && path != CONNECTION_RESOLVE_PATH
}

/// The routes on which a declared client keeps its own secrets (AEGIS
/// ADR-150 V10). Zaru Web's vault clients are no platform service accounts,
/// so their tokens are accepted here alone, and the routes' handlers refuse
/// every client `spec.vault.client_secret_clients` does not list.
const VAULT_CLIENT_SECRETS_PREFIX: &str = "/v1/vault/client-secrets/";

/// Paths exempt from IAM/OIDC JWT auth.
/// These endpoints use other auth mechanisms (SEAL attestation, HMAC, or are unauthenticated).
const EXEMPT_PATH_PREFIXES: &[&str] = &[
    "/health",
    "/v1/api-keys/validate",
    "/v1/billing/prices",
    "/v1/dispatch-gateway",
    // This node's own executable as an edge daemon release (ADR-157 D10,
    // Update of 2026-12-10): a hub fetches it with a plain GET and checks
    // its SHA-256 before installing it. Read-only; the public AGPL build.
    // `/v1/edge/daemon-releases` itself (an install) is not exempt.
    "/v1/edge/daemon-releases/self",
    // Authenticated by its own handler (`cli/src/daemon/handlers/llm.rs`):
    // a JWT, whose identity this middleware still attaches
    // (`JWT_IDENTITY_ON_EXEMPT_PATH_PREFIXES`), or an `aegis_*` API key by
    // the lookup `/v1/seal/attest` uses; anything else is 401 (Zaru ADR-0049
    // D4, AEGIS ADR-124's Update of 2026-10-01).
    "/v1/llm/aliases",
    // Authenticated by their own handlers
    // (`cli/src/daemon/handlers/operator_escalations.rs`, AEGIS ADR-129):
    // the operator web interface's routes take a JWT, whose identity and
    // claims this middleware still attaches, and answer 403 to anything
    // else, an `aegis_*` key included (D13); the redemption routes take an
    // `aegis_*` key and refuse everything else `escalation_requires_api_key`
    // (D11).
    "/v1/admin/operator-escalation",
    "/v1/operator-escalations",
    // The token exchange (AEGIS ADR-164 W3): authenticated by the subject
    // token it is given, a CI job's OIDC JWT of an issuer the named tenant
    // trusts, never by a Keycloak token. The registry's list routes beside
    // it, `/v1/identity/issuers` and `/v1/identity/bindings`, are not exempt.
    "/v1/identity/token",
    // The machine read (AEGIS ADR-164 W7) is authenticated by the issued
    // machine token, verified in its own handler with its binding re-read,
    // never by a Keycloak token. Every other `/v1/vault/` route is not exempt.
    "/v1/vault/machine-read",
    "/v1/seal/attest",
    // The SEAL signing keys as a JWKS (the JWKS roll): public keys, read by
    // the SEAL gateway and every verifier of this deployment's tokens.
    "/v1/seal/jwks",
    "/v1/seal/invoke",
    "/v1/seal/context-tools",
    "/v1/seal/tools",
    "/v1/webhooks",
];

/// Exempt paths on which the middleware still attaches the identity (and
/// scopes) of a valid JWT, but refuses nothing: a request with no token, an
/// `aegis_*` key or an invalid token passes with no identity, and the
/// path's handler decides.
const JWT_IDENTITY_ON_EXEMPT_PATH_PREFIXES: &[&str] =
    &["/v1/llm/aliases", "/v1/admin/operator-escalation"];

/// Whether an exempt path still receives a valid JWT's identity.
fn attaches_jwt_identity_when_exempt(path: &str) -> bool {
    JWT_IDENTITY_ON_EXEMPT_PATH_PREFIXES
        .iter()
        .any(|prefix| path.starts_with(prefix))
}

/// Check whether a request path is exempt from IAM/OIDC auth.
fn is_exempt(path: &str) -> bool {
    EXEMPT_PATH_PREFIXES
        .iter()
        .any(|prefix| path.starts_with(prefix))
}

/// On a path of `JWT_IDENTITY_ON_EXEMPT_PATH_PREFIXES`: attach the identity
/// and scopes of a valid Bearer JWT, as the authenticated branch below does.
/// A missing header, a non-Bearer header, an `aegis_*` API key (never a JWT)
/// or an invalid token attaches nothing and refuses nothing.
async fn attach_jwt_identity_if_valid(
    iam_service: &dyn IdentityProvider,
    request: &mut Request,
    route: &str,
) {
    let Some(token) = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(str::to_string)
    else {
        return;
    };
    if token.starts_with("aegis_") {
        return;
    }
    match iam_service.validate_token(&token).await {
        Ok(validated)
            if !is_connection_scope(
                validated
                    .raw_claims
                    .get("scope")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
            ) =>
        {
            request.extensions_mut().insert(validated.identity);
            let scope_str = validated
                .raw_claims
                .get("scope")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let scopes: Vec<String> = scope_str.split_whitespace().map(String::from).collect();
            request.extensions_mut().insert(ScopeGuard(scopes));
            request
                .extensions_mut()
                .insert(TokenClaims(validated.raw_claims));
        }
        Ok(_) => {
            warn!(route = %route, "an MCP connection's token attaches no identity here");
        }
        Err(e) => {
            warn!(route = %route, error = %e, "HTTP JWT validation failed");
        }
    }
}

/// Axum middleware function for IAM/OIDC JWT authentication.
///
/// Usage:
/// ```rust,ignore
/// use axum::middleware;
///
/// let iam_service: Arc<dyn IdentityProvider> = /* ... */;
/// let app = Router::new()
///     .route("/v1/stimuli", post(handle_stimulus))
///     .layer(middleware::from_fn_with_state(iam_service, iam_auth_middleware));
/// ```
pub async fn iam_auth_middleware(
    axum::extract::State(iam_service): axum::extract::State<Arc<dyn IdentityProvider>>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_string();
    // Logged in place of the path, which can carry a secret (the invitation
    // accept route carries the invitation token).
    let route = crate::presentation::matched_route(&request);

    // Skip auth for exempt paths
    if is_exempt(&path) {
        if attaches_jwt_identity_when_exempt(&path) {
            attach_jwt_identity_if_valid(iam_service.as_ref(), &mut request, &route).await;
        }
        return next.run(request).await;
    }

    // Extract Authorization header
    let auth_header = match request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        Some(h) => h.to_string(),
        None => {
            // The envelope is the credential on a sealed action route
            // (ADR-157 Updates, 2026-12-12): the route attests it.
            if let Some(request) = crate::api::rest::sealed::admit_envelope(request).await {
                return next.run(request).await;
            }
            warn!(route = %route, "HTTP request missing Authorization header");
            return (StatusCode::UNAUTHORIZED, "Missing Authorization header").into_response();
        }
    };

    // Strip "Bearer " prefix
    let token = match auth_header.strip_prefix("Bearer ") {
        Some(t) => t,
        None => {
            warn!(
                route = %route,
                "Invalid Authorization header format (expected Bearer)"
            );
            return (
                StatusCode::UNAUTHORIZED,
                "Invalid Authorization header format",
            )
                .into_response();
        }
    };

    // Validate JWT
    let checked = if path.starts_with(VAULT_CLIENT_SECRETS_PREFIX) {
        iam_service.validate_vault_client_token(token).await
    } else {
        iam_service.validate_token(token).await
    };
    match checked {
        Ok(validated) => {
            // Insert UserIdentity into request extensions for downstream handlers
            request.extensions_mut().insert(validated.identity);
            // Extract resource:action scopes from the JWT "scope" claim
            let scope_str = validated
                .raw_claims
                .get("scope")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if refuses_connection_token(&path, scope_str) {
                warn!(route = %route, "an MCP connection's token refused outside its routes");
                return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
            }
            let scopes: Vec<String> = scope_str.split_whitespace().map(String::from).collect();
            request.extensions_mut().insert(ScopeGuard(scopes));
            request
                .extensions_mut()
                .insert(TokenClaims(validated.raw_claims));
            next.run(request).await
        }
        Err(e) => {
            warn!(route = %route, error = %e, "HTTP JWT validation failed");
            // Return a static message — do not echo JWT error detail to the caller
            // to prevent leaking token contents or internal error paths.
            (StatusCode::UNAUTHORIZED, "Unauthorized").into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Zaru ADR-0088 O6: a connection's token is refused on every route
    /// this middleware guards but its resolve route; Zaru Web's is not.
    #[test]
    fn a_connection_token_reaches_its_resolve_route_only() {
        let conn = "openid zaru-mcp offline_access";
        assert!(is_connection_scope(conn));
        assert!(!is_connection_scope("openid profile agent:execute"));
        assert!(!is_connection_scope("zaru-mcpx"));
        assert!(!refuses_connection_token(CONNECTION_RESOLVE_PATH, conn));
        assert!(refuses_connection_token("/v1/agents", conn));
        assert!(refuses_connection_token("/v1/mcp-connections", conn));
        assert!(refuses_connection_token("/v1/api-keys", conn));
        assert!(!refuses_connection_token("/v1/agents", "openid agent:list"));
    }

    #[test]
    fn exempt_paths_recognized() {
        assert!(is_exempt("/health"));
        assert!(is_exempt("/v1/api-keys/validate"));
        assert!(is_exempt("/v1/dispatch-gateway/some-id"));
        assert!(is_exempt("/v1/seal/attest"));
        assert!(is_exempt("/v1/seal/invoke"));
        assert!(is_exempt("/v1/seal/context-tools"));
        assert!(is_exempt("/v1/seal/tools"));
        assert!(is_exempt("/v1/webhooks/github"));
        // The JWKS roll: the SEAL signing keys are public.
        assert!(is_exempt("/v1/seal/jwks"));
    }

    #[test]
    fn non_exempt_paths_require_auth() {
        assert!(!is_exempt("/v1/stimuli"));
        assert!(!is_exempt("/v1/agents"));
        assert!(!is_exempt("/v1/swarms"));
        // temporal-events authenticates via JWT in the handler itself
        assert!(!is_exempt("/v1/temporal-events"));
        // api-keys CRUD requires JWT; only /validate is exempt
        assert!(!is_exempt("/v1/api-keys"));
    }

    #[test]
    fn the_token_exchange_alone_of_the_identity_routes_is_exempt() {
        assert!(is_exempt("/v1/identity/token"));
        assert!(!is_exempt("/v1/identity/issuers"));
        assert!(!is_exempt("/v1/identity/bindings"));
    }

    #[test]
    fn the_machine_read_alone_of_the_vault_routes_is_exempt() {
        assert!(is_exempt("/v1/vault/machine-read"));
        assert!(!is_exempt("/v1/vault/client-secrets/user/x/value"));
        assert!(!is_exempt("/v1/vault/bindings"));
        assert!(!is_exempt("/v1/vault"));
    }

    /// ADR-157 D10 (Update of 2026-12-10): a hub fetches this node's own
    /// executable with a plain GET, so the self release is exempt; the
    /// daemon-release route that installs one is not.
    #[test]
    fn the_self_daemon_release_alone_is_exempt() {
        assert!(is_exempt("/v1/edge/daemon-releases/self"));
        assert!(is_exempt(
            "/v1/edge/daemon-releases/self/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        ));
        assert!(!is_exempt("/v1/edge/daemon-releases"));
        assert!(!is_exempt("/v1/edge/hosts"));
        assert!(!is_exempt("/v1/edge/spokes"));
    }

    /// Zaru ADR-0049 D4: the alias route authenticates itself (a JWT or an
    /// `aegis_*` key), and is the only `/v1/llm` path; the JWT-only routes
    /// an API key must not reach stay non-exempt.
    #[test]
    fn the_alias_route_alone_is_exempt_and_attaches_a_jwt_identity() {
        assert!(is_exempt("/v1/llm/aliases/zaru-chat"));
        assert!(attaches_jwt_identity_when_exempt(
            "/v1/llm/aliases/zaru-chat"
        ));
        for path in [
            "/v1/credentials",
            "/v1/credentials/some-id",
            "/v1/agents",
            "/v1/agents/some-id",
        ] {
            assert!(!is_exempt(path), "{path} must stay behind the JWT layer");
        }
        for path in ["/v1/seal/attest", "/v1/webhooks/github", "/health"] {
            assert!(
                !attaches_jwt_identity_when_exempt(path),
                "{path} keeps the exempt behaviour it had"
            );
        }
    }

    /// AEGIS ADR-129: the operator web interface's escalation routes are
    /// exempt and still receive a JWT's identity (their handler answers 403
    /// to an API key, D13); the redemption routes are exempt and receive no
    /// JWT identity (their handler takes an API key only, D11).
    #[test]
    fn operator_escalation_routes_authenticate_themselves() {
        for path in [
            "/v1/admin/operator-escalation-codes",
            "/v1/admin/operator-escalations",
            "/v1/admin/operator-escalations/some-id",
            "/v1/admin/operator-escalations/end-for-operator",
        ] {
            assert!(is_exempt(path), "{path}");
            assert!(attaches_jwt_identity_when_exempt(path), "{path}");
        }
        for path in [
            "/v1/operator-escalations",
            "/v1/operator-escalations/current",
        ] {
            assert!(is_exempt(path), "{path}");
            assert!(!attaches_jwt_identity_when_exempt(path), "{path}");
        }
        assert!(!is_exempt("/v1/admin/rate-limits/overrides"));
    }

    /// Regression: the broad `/v1/executions` prefix was previously exempt,
    /// causing all execution handlers' `scope_guard.require(...)` calls to
    /// always 403 because the middleware was skipped and ScopeGuard was empty.
    #[test]
    fn execution_paths_are_not_exempt() {
        assert!(!is_exempt("/v1/executions"));
        assert!(!is_exempt("/v1/executions/some-id"));
        assert!(!is_exempt("/v1/executions/some-id/cancel"));
        assert!(!is_exempt("/v1/executions/some-id/events"));
    }

    #[test]
    fn scope_guard_require_present() {
        let guard = ScopeGuard(vec!["agent:read".to_string()]);
        assert!(guard.require("agent:read").is_ok());
    }

    #[test]
    fn scope_guard_require_missing() {
        let guard = ScopeGuard(vec![]);
        let result = guard.require("agent:read");
        assert!(result.is_err());
        let (status, _) = result.unwrap_err();
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
    }

    #[test]
    fn scope_guard_require_wrong_scope() {
        let guard = ScopeGuard(vec!["agent:list".to_string()]);
        let result = guard.require("agent:execute");
        assert!(result.is_err());
        let (status, _) = result.unwrap_err();
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
    }
}

#[cfg(test)]
mod request_path_logging_tests {
    use super::*;
    use crate::domain::iam::{
        AegisRole, IamError, IdentityRealm, ValidatedIdentityToken, ZaruTier,
    };
    use crate::presentation::test_log_capture::capture_logs;
    use tower::util::ServiceExt;

    /// Refuses every token, so each request takes a refusal branch.
    struct RefusingProvider;

    #[async_trait::async_trait]
    impl IdentityProvider for RefusingProvider {
        async fn validate_token(&self, _: &str) -> Result<ValidatedIdentityToken, IamError> {
            Err(IamError::MissingClaim {
                claim: "sub".to_string(),
            })
        }
        fn resolve_tier(&self, _: &ValidatedIdentityToken) -> Result<ZaruTier, IamError> {
            Ok(ZaruTier::Free)
        }
        fn resolve_role(&self, _: &ValidatedIdentityToken) -> Result<AegisRole, IamError> {
            Err(IamError::MissingClaim {
                claim: "aegis_role".to_string(),
            })
        }
        fn known_realms(&self) -> Vec<IdentityRealm> {
            vec![]
        }
    }

    fn sealed_body() -> String {
        serde_json::json!({
            "protocol": "seal/v1",
            "security_token": "tok",
            "signature": "sig",
            "timestamp": "2026-12-12T00:00:00Z",
            "payload": {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "aegis.host_state.apply", "arguments": { "name": "web" } }
            }
        })
        .to_string()
    }

    /// The envelope is the credential on a sealed action route (ADR-157
    /// Updates, 2026-12-12): with no Authorization header, a request whose
    /// body is a SEAL envelope reaches the route, body whole, to be attested
    /// there. A plain body, or an envelope sent to a route that takes none,
    /// is refused as before.
    #[tokio::test]
    async fn an_envelope_is_the_credential_on_a_sealed_action_route() {
        let app = || {
            axum::Router::new()
                .route(
                    "/v1/host-states/{name}/apply",
                    axum::routing::post(|body: axum::body::Bytes| async move { body }),
                )
                .route("/v1/agents", axum::routing::post(|| async { "deployed" }))
                .layer(axum::middleware::from_fn_with_state(
                    Arc::new(RefusingProvider) as Arc<dyn IdentityProvider>,
                    iam_auth_middleware,
                ))
        };
        let send = |uri: &str, body: String| {
            axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body))
                .unwrap()
        };

        let response = app()
            .oneshot(send("/v1/host-states/web/apply", sealed_body()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let echoed = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(echoed, sealed_body().as_bytes());

        for (uri, body) in [
            ("/v1/host-states/web/apply", r#"{"name":"web"}"#.to_string()),
            ("/v1/host-states/web/apply", String::new()),
            ("/v1/agents", sealed_body()),
        ] {
            let status = app()
                .oneshot(send(uri, body.clone()))
                .await
                .unwrap()
                .status();
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri} {body}");
        }
    }

    /// A refused request to a route whose path carries a secret (the
    /// invitation accept route carries the invitation token) is logged with
    /// the matched route template, never the path or its query string. All
    /// three refusal branches: no Authorization header, a header that is not
    /// Bearer, and a token the provider refuses.
    #[test]
    fn a_refused_request_logs_the_route_template_not_the_path() {
        for authorization in [None, Some("Basic abc"), Some("Bearer abc")] {
            let app = axum::Router::new()
                .route(
                    "/v1/colony/invitations/{token}/accept",
                    axum::routing::post(|| async { "accepted" }),
                )
                .layer(axum::middleware::from_fn_with_state(
                    Arc::new(RefusingProvider) as Arc<dyn IdentityProvider>,
                    iam_auth_middleware,
                ));
            let mut request = axum::http::Request::builder().method("POST").uri(
                "/v1/colony/invitations/Mk7-path-invitation-token-marker/accept?q=Mk7-path-query-marker",
            );
            if let Some(value) = authorization {
                request = request.header("authorization", value);
            }
            let request = request.body(axum::body::Body::empty()).unwrap();

            let (status, logs) =
                capture_logs(async move { app.oneshot(request).await.unwrap().status() });

            assert_eq!(status, StatusCode::UNAUTHORIZED, "{authorization:?}");
            for marker in ["Mk7-path-invitation-token-marker", "Mk7-path-query-marker"] {
                assert!(
                    !logs.contains(marker),
                    "{authorization:?}: the request path reached the log:\n{logs}"
                );
            }
            assert!(
                logs.contains("/v1/colony/invitations/{token}/accept"),
                "{authorization:?}: the log does not name the route:\n{logs}"
            );
        }
    }
}

#[cfg(test)]
mod connection_resolve_route_tests {
    use super::*;
    use crate::domain::iam::{FamilyRealmOwner, RealmFamilyDirectory};
    use crate::domain::node_config::{IamClaimsConfig, IamConfig, IamRealmConfig};
    use crate::domain::repository::RepositoryError;
    use crate::infrastructure::event_bus::EventBus;
    use crate::infrastructure::iam::StandardIamService;
    use base64::Engine;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tower::util::ServiceExt;

    /// A deployment holding no tenant and no team.
    struct NoTenantsOrTeams;

    #[async_trait::async_trait]
    impl RealmFamilyDirectory for NoTenantsOrTeams {
        async fn holds(&self, _: FamilyRealmOwner<'_>) -> Result<bool, RepositoryError> {
            Ok(false)
        }
    }

    /// A connection-shaped token nobody signed, naming `iss`.
    fn forged(iss: &str) -> String {
        let part = |value: serde_json::Value| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.to_string())
        };
        format!(
            "{}.{}.{}",
            part(serde_json::json!({ "alg": "RS256", "typ": "JWT", "kid": "forged" })),
            part(serde_json::json!({
                "iss": iss,
                "sub": "anyone",
                "aud": "aegis-orchestrator",
                "iat": 1_700_000_000_i64,
                "exp": 4_102_444_800_i64,
                "azp": "any-client",
                "scope": "openid zaru-mcp",
            })),
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("not-a-signature"),
        )
    }

    /// The Zaru MCP server sends a token it has not verified to the
    /// connection resolve route. A forged token of a made-up tenant or team
    /// realm is refused there before any request to Keycloak, and the
    /// handler never runs (Zaru ADR-0088 Q4).
    #[tokio::test]
    async fn a_forged_family_token_on_the_resolve_route_reaches_neither_keycloak_nor_the_handler() {
        let mut keycloak = mockito::Server::new_async().await;
        let any_fetch = keycloak
            .mock("GET", mockito::Matcher::Any)
            .expect(0)
            .create_async()
            .await;
        let family = |prefix: &str| IamRealmConfig {
            slug: format!("{prefix}*"),
            issuer_url: format!("https://auth.example.com/realms/{prefix}*").into(),
            jwks_uri: format!(
                "{}/realms/{prefix}*/protocol/openid-connect/certs",
                keycloak.url()
            )
            .into(),
            audience: "aegis-orchestrator".to_string(),
            kind: "tenant".to_string(),
            first_party_clients: vec![],
        };
        let config = IamConfig {
            realms: vec![family("tenant-"), family("team-")],
            jwks_cache_ttl_seconds: 300,
            claims: IamClaimsConfig::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        let iam = StandardIamService::new(&config, Arc::new(EventBus::with_default_capacity()))
            .expect("the family config must build")
            .with_family_directory(Arc::new(NoTenantsOrTeams));
        let iam = Arc::new(iam) as Arc<dyn IdentityProvider>;

        let reached = Arc::new(AtomicUsize::new(0));
        let handler_reached = reached.clone();
        let app = axum::Router::new()
            .route(
                CONNECTION_RESOLVE_PATH,
                axum::routing::post(move || {
                    let reached = handler_reached.clone();
                    async move {
                        reached.fetch_add(1, Ordering::SeqCst);
                        "resolved"
                    }
                }),
            )
            .layer(axum::middleware::from_fn_with_state(
                iam,
                iam_auth_middleware,
            ));

        for i in 0..20 {
            for prefix in ["tenant", "team"] {
                let token = forged(&format!(
                    "https://auth.example.com/realms/{prefix}-made-up-{i}"
                ));
                let request = axum::http::Request::builder()
                    .method("POST")
                    .uri(CONNECTION_RESOLVE_PATH)
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from("{}"))
                    .unwrap();
                let status = app.clone().oneshot(request).await.unwrap().status();
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{prefix}-made-up-{i}");
            }
        }
        assert_eq!(reached.load(Ordering::SeqCst), 0, "the handler never ran");
        any_fetch.assert_async().await;
    }
}

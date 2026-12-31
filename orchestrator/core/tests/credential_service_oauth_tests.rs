// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Regression tests for the OAuth 2.0 authorization-code exchange path of
//! [`StandardCredentialManagementService`] (BC-11, ADR-078).
//!
//! These tests exist because `complete_oauth_connection` previously wrote the
//! literal string `"PENDING_REAL_TOKEN"` to OpenBao instead of calling the
//! provider's token endpoint. Every OAuth-connected credential was non-
//! functional. The tests stand up a mockito server impersonating the
//! provider's token endpoint and assert that the real token is stored and
//! that error paths surface a typed error.

use aegis_orchestrator_core::application::credential_service::{
    validate_oauth_provider_registry, CredentialError, CredentialManagementService,
    OAuthProviderConfig, OAuthProviderRegistry, OAuthRegistryError,
    StandardCredentialManagementService,
};
use aegis_orchestrator_core::domain::credential::{
    CredentialBindingId, CredentialBindingRepository, CredentialGrant, CredentialMetadata,
    CredentialProvider, CredentialScope, CredentialStatus, CredentialType, GrantTarget,
    OAuthPendingState, UserCredentialBinding,
};
use aegis_orchestrator_core::domain::secrets::{AccessContext, SecretPath, SensitiveString};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

// ---------------------------------------------------------------------------
// In-memory test repository
// ---------------------------------------------------------------------------

#[derive(Default)]
struct InMemoryCredentialRepo {
    bindings: RwLock<HashMap<CredentialBindingId, UserCredentialBinding>>,
    pending: RwLock<HashMap<String, OAuthPendingState>>,
}

#[async_trait]
impl CredentialBindingRepository for InMemoryCredentialRepo {
    async fn save(&self, binding: &UserCredentialBinding) -> anyhow::Result<()> {
        self.bindings
            .write()
            .await
            .insert(binding.id, binding.clone());
        Ok(())
    }

    async fn find_by_id(
        &self,
        id: &CredentialBindingId,
    ) -> anyhow::Result<Option<UserCredentialBinding>> {
        Ok(self.bindings.read().await.get(id).cloned())
    }

    async fn find_by_owner(
        &self,
        _tenant_id: &TenantId,
        _owner_user_id: &str,
    ) -> anyhow::Result<Vec<UserCredentialBinding>> {
        Ok(self.bindings.read().await.values().cloned().collect())
    }

    async fn find_active_grants_for_target(
        &self,
        _tenant_id: &TenantId,
        _owner_user_id: &str,
        _provider: &CredentialProvider,
        _target: &GrantTarget,
    ) -> anyhow::Result<Vec<CredentialGrant>> {
        Ok(Vec::new())
    }

    async fn delete(&self, id: &CredentialBindingId) -> anyhow::Result<()> {
        self.bindings.write().await.remove(id);
        Ok(())
    }

    async fn save_oauth_state(
        &self,
        state: &str,
        binding_id: &CredentialBindingId,
        pkce_verifier: &str,
        redirect_uri: &str,
    ) -> anyhow::Result<()> {
        self.pending.write().await.insert(
            state.to_string(),
            OAuthPendingState {
                state: state.to_string(),
                binding_id: *binding_id,
                pkce_verifier: pkce_verifier.to_string(),
                redirect_uri: redirect_uri.to_string(),
                created_at: Utc::now(),
            },
        );
        Ok(())
    }

    async fn find_oauth_state(&self, state: &str) -> anyhow::Result<Option<OAuthPendingState>> {
        Ok(self.pending.read().await.get(state).cloned())
    }

    async fn delete_oauth_state(&self, state: &str) -> anyhow::Result<()> {
        self.pending.write().await.remove(state);
        Ok(())
    }

    async fn delete_expired_oauth_states(&self, _older_than: DateTime<Utc>) -> anyhow::Result<u64> {
        Ok(0)
    }
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Harness {
    service: StandardCredentialManagementService,
    repo: Arc<InMemoryCredentialRepo>,
    secrets: Arc<SecretsManager>,
    binding_id: CredentialBindingId,
    state: String,
}

async fn setup_harness(token_url: String) -> Harness {
    setup_harness_with("https://github.com/login/oauth/authorize", token_url).await
}

async fn setup_harness_with(authorization_url: &str, token_url: String) -> Harness {
    let repo = Arc::new(InMemoryCredentialRepo::default());
    let event_bus = Arc::new(EventBus::new(64));
    let secret_store = Arc::new(TestSecretStore::new());
    let secrets = Arc::new(SecretsManager::from_store(
        secret_store.clone(),
        event_bus.clone(),
    ));

    let mut registry: OAuthProviderRegistry = HashMap::new();
    registry.insert(
        CredentialProvider::new("github"),
        OAuthProviderConfig {
            authorization_url: authorization_url.into(),
            token_url: token_url.into(),
            client_id: "test-client-id".to_string(),
            client_secret: Some(SensitiveString::new("test-client-secret")),
            redirect_uri_allowlist: vec!["https://app.example/oauth/callback".to_string()],
            scopes: Vec::new(),
            extra_authorization_params: Default::default(),
            display_name: None,
        },
    );
    let oauth_providers = Arc::new(registry);

    let tenant_id = TenantId::consumer();
    let binding_id = CredentialBindingId::new();
    let now = Utc::now();
    let binding = UserCredentialBinding {
        id: binding_id,
        owner_user_id: "user-sub-abc".to_string(),
        tenant_id: tenant_id.clone(),
        credential_type: CredentialType::OAuth2,
        provider: CredentialProvider::new("github"),
        secret_path: SecretPath::new("PENDING_OAUTH", "PENDING_OAUTH", "PENDING_OAUTH"),
        scope: CredentialScope::Personal,
        status: CredentialStatus::PendingOAuth,
        metadata: CredentialMetadata {
            label: "GitHub OAuth connection".to_string(),
            tags: None,
            service_url: None,
            external_account_id: None,
            oauth_scopes: None,
            mailbox: None,
            reach: None,
            calendar: None,
            credential_template: None,
            secret_replaced_at: None,
            app: None,
        },
        grants: Vec::new(),
        created_at: now,
        updated_at: now,
    };
    repo.save(&binding).await.unwrap();

    let state = "test-state-token".to_string();
    repo.save_oauth_state(
        &state,
        &binding_id,
        "test-pkce-verifier",
        "https://app.example/oauth/callback",
    )
    .await
    .unwrap();

    let service = StandardCredentialManagementService::with_http_client(
        repo.clone(),
        secrets.clone(),
        event_bus.clone(),
        oauth_providers,
        reqwest::Client::new(),
    );

    Harness {
        service,
        repo,
        secrets,
        binding_id,
        state,
    }
}

fn downcast_credential_error(err: &anyhow::Error) -> &CredentialError {
    err.downcast_ref::<CredentialError>()
        .expect("expected CredentialError variant at error chain root")
}

// ---------------------------------------------------------------------------
// Test 1 — Happy path: provider returns 200 with real token.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn oauth_exchange_happy_path_stores_real_access_token() {
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("POST", "/token")
        .match_header("content-type", "application/x-www-form-urlencoded")
        .match_body(mockito::Matcher::AllOf(vec![
            mockito::Matcher::UrlEncoded("grant_type".into(), "authorization_code".into()),
            mockito::Matcher::UrlEncoded("code".into(), "provider-auth-code-123".into()),
            mockito::Matcher::UrlEncoded(
                "redirect_uri".into(),
                "https://app.example/oauth/callback".into(),
            ),
            mockito::Matcher::UrlEncoded("client_id".into(), "test-client-id".into()),
            mockito::Matcher::UrlEncoded("client_secret".into(), "test-client-secret".into()),
            mockito::Matcher::UrlEncoded("code_verifier".into(), "test-pkce-verifier".into()),
        ]))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            r#"{
                "access_token": "gha_realAccessTokenFromProvider",
                "token_type": "Bearer",
                "expires_in": 3600,
                "refresh_token": "gha_realRefreshToken",
                "scope": "repo user:email"
            }"#,
        )
        .create_async()
        .await;

    let harness = setup_harness(format!("{}/token", server.url())).await;

    let binding_id = harness
        .service
        .complete_oauth_connection(
            OWNER,
            &TenantId::consumer(),
            &harness.state,
            "provider-auth-code-123",
        )
        .await
        .expect("exchange should succeed");

    mock.assert_async().await;
    assert_eq!(binding_id, harness.binding_id);

    // Binding transitioned to Active with real secret_path.
    let binding = harness
        .repo
        .find_by_id(&binding_id)
        .await
        .unwrap()
        .expect("binding present");
    assert_eq!(binding.status, CredentialStatus::Active);
    assert_ne!(binding.secret_path.path(), "PENDING_OAUTH");

    // Stored secret contains the real access token — NOT the placeholder.
    let stored = harness
        .secrets
        .read_secret(
            &binding.secret_path.effective_mount(),
            binding.secret_path.path(),
            &AccessContext::system("test"),
        )
        .await
        .expect("secret should be written");

    assert_eq!(
        stored.get("access_token").map(|s| s.expose()),
        Some("gha_realAccessTokenFromProvider")
    );
    assert_eq!(
        stored.get("refresh_token").map(|s| s.expose()),
        Some("gha_realRefreshToken")
    );
    assert_eq!(
        stored.get("scope").map(|s| s.expose()),
        Some("repo user:email")
    );
    assert!(
        stored.contains_key("expires_at"),
        "expires_at should be stored when expires_in is present"
    );

    // Pending state removed (PKCE verifier is single-use per RFC 7636 §4.6).
    assert!(harness
        .repo
        .find_oauth_state(&harness.state)
        .await
        .unwrap()
        .is_none());
}

// ---------------------------------------------------------------------------
// Test 2 — Error path: provider returns 400 invalid_grant.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn oauth_exchange_error_returns_typed_error_and_writes_no_secret() {
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("POST", "/token")
        .with_status(400)
        .with_header("content-type", "application/json")
        .with_body(r#"{"error": "invalid_grant", "error_description": "code expired"}"#)
        .create_async()
        .await;

    let harness = setup_harness(format!("{}/token", server.url())).await;

    let err = harness
        .service
        .complete_oauth_connection(OWNER, &TenantId::consumer(), &harness.state, "expired-code")
        .await
        .expect_err("exchange should fail");

    mock.assert_async().await;

    match downcast_credential_error(&err) {
        CredentialError::OAuthExchangeFailed { error, description } => {
            assert_eq!(error, "invalid_grant");
            assert_eq!(description.as_deref(), Some("code expired"));
        }
        other => panic!("unexpected error variant: {other:?}"),
    }

    // No secret should have been written — the binding's secret_path is still
    // the pre-exchange placeholder.
    let binding = harness
        .repo
        .find_by_id(&harness.binding_id)
        .await
        .unwrap()
        .expect("binding present");
    assert_eq!(binding.secret_path.path(), "PENDING_OAUTH");
    let read = harness
        .secrets
        .read_secret(
            &binding.secret_path.effective_mount(),
            binding.secret_path.path(),
            &AccessContext::system("test"),
        )
        .await;
    assert!(
        read.is_err(),
        "no secret should be written on exchange failure"
    );
}

// ---------------------------------------------------------------------------
// Test 3 — Regression: `PENDING_REAL_TOKEN` must never appear in the store.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn regression_pending_real_token_placeholder_is_never_stored() {
    let mut server = mockito::Server::new_async().await;
    let _mock = server
        .mock("POST", "/token")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            r#"{
                "access_token": "real-token-xyz",
                "token_type": "Bearer",
                "expires_in": 1800
            }"#,
        )
        .create_async()
        .await;

    let harness = setup_harness(format!("{}/token", server.url())).await;

    harness
        .service
        .complete_oauth_connection(OWNER, &TenantId::consumer(), &harness.state, "auth-code")
        .await
        .expect("exchange should succeed");

    let binding = harness
        .repo
        .find_by_id(&harness.binding_id)
        .await
        .unwrap()
        .expect("binding present");
    let stored = harness
        .secrets
        .read_secret(
            &binding.secret_path.effective_mount(),
            binding.secret_path.path(),
            &AccessContext::system("test"),
        )
        .await
        .expect("secret written");

    for (k, v) in stored.iter() {
        assert_ne!(
            v.expose(),
            "PENDING_REAL_TOKEN",
            "stored field {k} contains the placeholder — OAuth exchange regressed"
        );
    }
}

// ---------------------------------------------------------------------------
// Test 4 — HTTPS enforcement on the token_url.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn oauth_exchange_rejects_insecure_non_localhost_token_url() {
    // Use an http:// URL on a non-localhost host. The guard must reject this
    // before any HTTP call is issued.
    let harness = setup_harness("http://evil.example.com/token".to_string()).await;

    let err = harness
        .service
        .complete_oauth_connection(OWNER, &TenantId::consumer(), &harness.state, "auth-code")
        .await
        .expect_err("insecure token_url must be rejected");

    match downcast_credential_error(&err) {
        CredentialError::InsecureTokenUrl(url) => {
            assert!(url.redacted().contains("evil.example.com"));
        }
        other => panic!("expected InsecureTokenUrl, got: {other:?}"),
    }

    // No secret should have been written.
    let binding = harness
        .repo
        .find_by_id(&harness.binding_id)
        .await
        .unwrap()
        .expect("binding present");
    assert_eq!(binding.secret_path.path(), "PENDING_OAUTH");
}

// ---------------------------------------------------------------------------
// Security audit 002 §4.11 — registry validation
// ---------------------------------------------------------------------------

/// Regression for security audit 002 §4.11. Booting the service with the
/// historical `oauth.placeholder` host MUST fail validation, not silently
/// emit an authorization URL pointing at an attacker-controlled domain.
#[test]
fn registry_validation_rejects_placeholder_authorization_url() {
    let mut registry: OAuthProviderRegistry = HashMap::new();
    registry.insert(
        CredentialProvider::new("github"),
        OAuthProviderConfig {
            authorization_url: "https://oauth.placeholder/github/authorize".into(),
            token_url: "https://github.com/token".into(),
            client_id: "id".to_string(),
            client_secret: None,
            redirect_uri_allowlist: vec!["https://app.example/cb".to_string()],
            scopes: Vec::new(),
            extra_authorization_params: Default::default(),
            display_name: None,
        },
    );
    let err = validate_oauth_provider_registry(&registry).expect_err("must reject");
    match err {
        OAuthRegistryError::PlaceholderAuthorizationUrl { provider, url } => {
            assert_eq!(provider, "github");
            assert!(url.contains("placeholder"));
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn registry_validation_rejects_insecure_authorization_url() {
    let mut registry: OAuthProviderRegistry = HashMap::new();
    registry.insert(
        CredentialProvider::new("github"),
        OAuthProviderConfig {
            authorization_url: "http://github.com/login/oauth/authorize".into(),
            token_url: "https://github.com/token".into(),
            client_id: "id".to_string(),
            client_secret: None,
            redirect_uri_allowlist: vec!["https://app.example/cb".to_string()],
            scopes: Vec::new(),
            extra_authorization_params: Default::default(),
            display_name: None,
        },
    );
    assert!(matches!(
        validate_oauth_provider_registry(&registry),
        Err(OAuthRegistryError::InsecureAuthorizationUrl { .. })
    ));
}

#[test]
fn registry_validation_rejects_empty_redirect_allowlist() {
    let mut registry: OAuthProviderRegistry = HashMap::new();
    registry.insert(
        CredentialProvider::new("github"),
        OAuthProviderConfig {
            authorization_url: "https://github.com/login/oauth/authorize".into(),
            token_url: "https://github.com/token".into(),
            client_id: "id".to_string(),
            client_secret: None,
            redirect_uri_allowlist: vec![],
            scopes: Vec::new(),
            extra_authorization_params: Default::default(),
            display_name: None,
        },
    );
    assert!(matches!(
        validate_oauth_provider_registry(&registry),
        Err(OAuthRegistryError::EmptyRedirectAllowlist { .. })
    ));
}

#[test]
fn registry_validation_accepts_real_https_authorization_url() {
    let mut registry: OAuthProviderRegistry = HashMap::new();
    registry.insert(
        CredentialProvider::new("github"),
        OAuthProviderConfig {
            authorization_url: "https://github.com/login/oauth/authorize".into(),
            token_url: "https://github.com/login/oauth/access_token".into(),
            client_id: "id".to_string(),
            client_secret: Some(SensitiveString::new("secret")),
            redirect_uri_allowlist: vec!["https://app.example/oauth/callback".to_string()],
            scopes: Vec::new(),
            extra_authorization_params: Default::default(),
            display_name: None,
        },
    );
    assert!(validate_oauth_provider_registry(&registry).is_ok());
}

/// Regression for the original `oauth.placeholder` URL construction at
/// `credential_service.rs:563-566`. After the fix, the constructed
/// authorization URL MUST be derived from the configured
/// `authorization_url` and MUST NOT contain the literal "placeholder"
/// substring.
#[tokio::test]
async fn initiate_oauth_uses_configured_authorization_url_not_placeholder() {
    let harness = setup_harness("https://github.com/login/oauth/access_token".to_string()).await;
    let init = harness
        .service
        .initiate_oauth_connection(
            "user-sub-abc",
            &TenantId::consumer(),
            CredentialProvider::new("github"),
            "https://app.example/oauth/callback".to_string(),
        )
        .await
        .expect("initiate should succeed");
    assert!(
        init.authorization_url
            .expose()
            .starts_with("https://github.com/login/oauth/authorize?"),
        "authorization_url must derive from configured base, got: {}",
        init.authorization_url
    );
    assert!(
        !init.authorization_url.expose().contains("placeholder"),
        "authorization_url MUST NOT contain placeholder substring, got: {}",
        init.authorization_url
    );
    // redirect_uri MUST be percent-encoded (the `/` and `:` in the
    // callback are encoded by `url::Url::query_pairs_mut`).
    assert!(
        init.authorization_url
            .expose()
            .contains("redirect_uri=https%3A%2F%2Fapp.example%2Foauth%2Fcallback"),
        "redirect_uri must be URL-encoded, got: {}",
        init.authorization_url
    );
}

// ---------------------------------------------------------------------------
// Security audit 002 §4.18 — redirect_uri allowlist
// ---------------------------------------------------------------------------

#[tokio::test]
async fn initiate_oauth_rejects_redirect_uri_outside_allowlist() {
    let harness = setup_harness("https://github.com/login/oauth/access_token".to_string()).await;
    let err = harness
        .service
        .initiate_oauth_connection(
            "user-sub-abc",
            &TenantId::consumer(),
            CredentialProvider::new("github"),
            "https://attacker.example/steal".to_string(),
        )
        .await
        .expect_err("non-allowlisted redirect_uri must be rejected");
    match downcast_credential_error(&err) {
        CredentialError::RedirectUriNotAllowlisted => {}
        other => panic!("expected RedirectUriNotAllowlisted, got: {other:?}"),
    }
}

#[tokio::test]
async fn initiate_oauth_accepts_allowlisted_redirect_uri() {
    let harness = setup_harness("https://github.com/login/oauth/access_token".to_string()).await;
    harness
        .service
        .initiate_oauth_connection(
            "user-sub-abc",
            &TenantId::consumer(),
            CredentialProvider::new("github"),
            "https://app.example/oauth/callback".to_string(),
        )
        .await
        .expect("allowlisted redirect_uri must succeed");
}

/// The authorization-code exchange is posted to the token URL exactly as
/// configured: a marker in its query survives. A site that formats the URL
/// instead of reading it posts to the redacted form and misses the mock.
#[tokio::test]
async fn oauth_exchange_posts_to_the_token_url_as_configured() {
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("POST", "/token")
        .match_query(mockito::Matcher::UrlEncoded(
            "api_key".into(),
            "Mk7-oauth-token-url-marker".into(),
        ))
        .match_body(mockito::Matcher::UrlEncoded(
            "client_secret".into(),
            "test-client-secret".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"access_token":"at","token_type":"Bearer","expires_in":3600}"#)
        .create_async()
        .await;
    let harness = setup_harness(format!(
        "{}/token?api_key=Mk7-oauth-token-url-marker",
        server.url()
    ))
    .await;

    harness
        .service
        .complete_oauth_connection(
            OWNER,
            &TenantId::consumer(),
            &harness.state,
            "provider-auth-code-123",
        )
        .await
        .expect("the exchange reaches the configured token URL");

    mock.assert_async().await;
}

/// The redirect the client is sent to is built from the authorization URL
/// exactly as configured: a marker in its query survives, ahead of the
/// parameters the flow appends.
#[tokio::test]
async fn initiate_oauth_builds_the_redirect_from_the_authorization_url_as_configured() {
    let harness = setup_harness_with(
        "https://github.com/login/oauth/authorize?tenant_key=Mk7-authorization-url-marker",
        "https://github.com/login/oauth/access_token".to_string(),
    )
    .await;
    let init = harness
        .service
        .initiate_oauth_connection(
            "user-sub-abc",
            &TenantId::consumer(),
            CredentialProvider::new("github"),
            "https://app.example/oauth/callback".to_string(),
        )
        .await
        .expect("initiate should succeed");
    let url = init.authorization_url.expose();
    assert!(
        url.starts_with(
            "https://github.com/login/oauth/authorize?tenant_key=Mk7-authorization-url-marker&"
        ),
        "the redirect was not built from the configured authorization URL: {url}"
    );
}

// ---------------------------------------------------------------------------
// ITEM-72 — the callback completes only the flow its own caller started.
// ---------------------------------------------------------------------------

/// The person the harness's pending flow belongs to, and their tenant.
const OWNER: &str = "user-sub-abc";

/// A callback whose caller is not the person who started the flow is
/// refused before the code is exchanged: the provider's token endpoint is
/// never called, the owner's binding stays pending with nothing stored at
/// its path, and the pending state is gone, so the flow cannot be completed
/// later with that state. Before ITEM-72 the callback took no identity and
/// completed whichever binding the state named, storing the other person's
/// token in the owner's binding (OAuth login CSRF, RFC 9700 §4.7).
#[tokio::test]
async fn a_callback_by_another_person_is_refused_and_stores_nothing_in_the_owners_binding() {
    let mut server = mockito::Server::new_async().await;
    let exchange = server
        .mock("POST", "/token")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"access_token":"bobs-token","token_type":"Bearer","expires_in":3600}"#)
        .expect(0)
        .create_async()
        .await;
    let harness = setup_harness(format!("{}/token", server.url())).await;

    let err = harness
        .service
        .complete_oauth_connection(
            "user-sub-bob",
            &TenantId::consumer(),
            &harness.state,
            "bobs-code",
        )
        .await
        .expect_err("another person's callback must be refused");

    match downcast_credential_error(&err) {
        CredentialError::OAuthStateNotOwned => {}
        other => panic!("expected OAuthStateNotOwned, got: {other:?}"),
    }
    exchange.assert_async().await;

    let binding = harness
        .repo
        .find_by_id(&harness.binding_id)
        .await
        .unwrap()
        .expect("the owner's binding is kept");
    assert_eq!(binding.owner_user_id, OWNER);
    assert_eq!(binding.status, CredentialStatus::PendingOAuth);
    assert_eq!(binding.secret_path.path(), "PENDING_OAUTH");
    assert!(harness
        .secrets
        .read_secret(
            &binding.secret_path.effective_mount(),
            binding.secret_path.path(),
            &AccessContext::system("test"),
        )
        .await
        .is_err());
    assert!(
        harness
            .repo
            .find_oauth_state(&harness.state)
            .await
            .unwrap()
            .is_none(),
        "a refused state is deleted"
    );
}

/// The owner calling back from a tenant other than the one the flow was
/// started in is refused the same way: the state binds the person and the
/// tenant together.
#[tokio::test]
async fn a_callback_by_the_owner_from_another_tenant_is_refused() {
    let mut server = mockito::Server::new_async().await;
    let exchange = server
        .mock("POST", "/token")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"access_token":"at","token_type":"Bearer","expires_in":3600}"#)
        .expect(0)
        .create_async()
        .await;
    let harness = setup_harness(format!("{}/token", server.url())).await;

    let err = harness
        .service
        .complete_oauth_connection(
            OWNER,
            &TenantId::from_realm_slug("acme-corp").unwrap(),
            &harness.state,
            "auth-code",
        )
        .await
        .expect_err("a callback from another tenant must be refused");

    match downcast_credential_error(&err) {
        CredentialError::OAuthStateNotOwned => {}
        other => panic!("expected OAuthStateNotOwned, got: {other:?}"),
    }
    exchange.assert_async().await;
    let binding = harness
        .repo
        .find_by_id(&harness.binding_id)
        .await
        .unwrap()
        .expect("binding present");
    assert_eq!(binding.status, CredentialStatus::PendingOAuth);
    assert_eq!(binding.secret_path.path(), "PENDING_OAUTH");
}

/// The owner's own callback, from the tenant the flow was started in,
/// completes it.
#[tokio::test]
async fn the_owners_callback_from_the_flows_tenant_completes_it() {
    let mut server = mockito::Server::new_async().await;
    let exchange = server
        .mock("POST", "/token")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"access_token":"owners-token","token_type":"Bearer","expires_in":3600}"#)
        .expect(1)
        .create_async()
        .await;
    let harness = setup_harness(format!("{}/token", server.url())).await;

    let id = harness
        .service
        .complete_oauth_connection(OWNER, &TenantId::consumer(), &harness.state, "auth-code")
        .await
        .expect("the owner's callback completes");

    exchange.assert_async().await;
    assert_eq!(id, harness.binding_id);
    let binding = harness
        .repo
        .find_by_id(&id)
        .await
        .unwrap()
        .expect("binding present");
    assert_eq!(binding.status, CredentialStatus::Active);
}

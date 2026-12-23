// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Cloudflare connected by OAuth from Zaru's Connections page: the real
//! `StandardCredentialManagementService` over in-memory bindings and
//! secrets, a mockito server standing for `mcp.cloudflare.com/token`, and a
//! fake `RemoteServerGrounding` standing for the SEAL gateway's `InvokeTool`
//! of the server's grounding tool.
//!
//! - A `whoami` grounding (Cloudflare's MCP server) reports the account by
//!   its profile: `email`, else `name`, else `id` (AEGIS ADR-136 G14b, the
//!   reader chosen by the tool). A token stored by hand is grounded so too.
//! - The OAuth callback of a provider that is a remote server with a
//!   grounding tool grounds the access token before anything is stored, as
//!   a stored or rotated token is (ADR-132 (7a) S2): the binding records the
//!   reach and is labelled by the account; a refusal stores nothing.
//! - A public client whose `client_id` is a Client ID Metadata Document URL
//!   sends no secret, and the authorization request carries the configured
//!   `resource`.

use aegis_orchestrator_core::application::credential_service::{
    CredentialError, CredentialManagementService, GroundingRefusal, OAuthProviderConfig,
    OAuthProviderRegistry, RemoteServerGrounding, StandardCredentialManagementService,
    StoreApiKeyCommand,
};
use aegis_orchestrator_core::domain::credential::{
    CredentialBindingId, CredentialBindingRepository, CredentialGrant, CredentialProvider,
    CredentialScope, CredentialStatus, CredentialType, GrantTarget, OAuthPendingState, ReachKind,
    UserCredentialBinding,
};
use aegis_orchestrator_core::domain::node_config::RemoteServer;
use aegis_orchestrator_core::domain::secrets::{AccessContext, SensitiveString};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::RwLock;

const CLOUDFLARE: &str = "cloudflare";
const GOOGLE: &str = "google";
const OWNER: &str = "cf-owner-sub";
const CALLBACK: &str = "https://ask.myzaru.com/vault/connections/callback";
const CIMD_CLIENT_ID: &str = "https://ask.myzaru.com/api/vault/oauth/client-metadata";
const RESOURCE: &str = "https://mcp.cloudflare.com/mcp";
const ACCESS_TOKEN: &str = "Mk12-cf-mcp-access-token";

// ---------------------------------------------------------------------------
// In-memory bindings and OAuth states
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Bindings {
    bindings: RwLock<HashMap<CredentialBindingId, UserCredentialBinding>>,
    pending: RwLock<HashMap<String, OAuthPendingState>>,
}

#[async_trait]
impl CredentialBindingRepository for Bindings {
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
        tenant_id: &TenantId,
        owner_user_id: &str,
    ) -> anyhow::Result<Vec<UserCredentialBinding>> {
        Ok(self
            .bindings
            .read()
            .await
            .values()
            .filter(|b| &b.tenant_id == tenant_id && b.owner_user_id == owner_user_id)
            .cloned()
            .collect())
    }
    async fn find_active_grants_for_target(
        &self,
        _: &TenantId,
        _: &str,
        _: &CredentialProvider,
        _: &GrantTarget,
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
    async fn delete_expired_oauth_states(&self, _: DateTime<Utc>) -> anyhow::Result<u64> {
        Ok(0)
    }
}

// ---------------------------------------------------------------------------
// The fake grounding
// ---------------------------------------------------------------------------

/// One grounding call: (server, tool, token, user).
type Asked = (String, String, String, String);

struct FakeGrounding {
    answer: Mutex<Result<Value, GroundingRefusal>>,
    asked: Mutex<Vec<Asked>>,
}

impl FakeGrounding {
    fn answering(answer: Result<Value, GroundingRefusal>) -> Arc<Self> {
        Arc::new(Self {
            answer: Mutex::new(answer),
            asked: Mutex::new(Vec::new()),
        })
    }
    fn asked(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().clone()
    }
    fn answer(&self, answer: Result<Value, GroundingRefusal>) {
        *self.answer.lock().unwrap() = answer;
    }
}

#[async_trait]
impl RemoteServerGrounding for FakeGrounding {
    async fn ground_token(
        &self,
        _tenant_id: &TenantId,
        user_id: &str,
        server: &str,
        tool: &str,
        token: &SensitiveString,
    ) -> Result<Value, GroundingRefusal> {
        self.asked.lock().unwrap().push((
            server.to_string(),
            tool.to_string(),
            token.expose().to_string(),
            user_id.to_string(),
        ));
        self.answer.lock().unwrap().clone()
    }
}

// ---------------------------------------------------------------------------
// The vault
// ---------------------------------------------------------------------------

struct Vault {
    service: StandardCredentialManagementService,
    bindings: Arc<Bindings>,
    secrets: Arc<SecretsManager>,
    grounding: Arc<FakeGrounding>,
    tenant: TenantId,
}

/// The `cloudflare` entry as aegis-platform-deployment configures it: a
/// public client named by its Client ID Metadata Document, Cloudflare's
/// MCP server's endpoints (the token endpoint here `token_url`), and the
/// resource it protects.
fn cloudflare_entry(token_url: &str) -> OAuthProviderConfig {
    let mut extra = BTreeMap::new();
    extra.insert("resource".to_string(), RESOURCE.to_string());
    OAuthProviderConfig {
        authorization_url: "https://mcp.cloudflare.com/authorize".into(),
        token_url: token_url.into(),
        client_id: CIMD_CLIENT_ID.to_string(),
        client_secret: None,
        redirect_uri_allowlist: vec![CALLBACK.to_string()],
        scopes: vec![
            "offline_access".to_string(),
            "user:read".to_string(),
            "account:read".to_string(),
            "dns.write".to_string(),
            "load-balancers.write".to_string(),
        ],
        extra_authorization_params: extra,
        display_name: Some("Cloudflare".to_string()),
    }
}

fn google_entry(token_url: &str) -> OAuthProviderConfig {
    OAuthProviderConfig {
        authorization_url: "https://accounts.google.com/o/oauth2/v2/auth".into(),
        token_url: token_url.into(),
        client_id: "google-client".to_string(),
        client_secret: Some(SensitiveString::new("google-secret")),
        redirect_uri_allowlist: vec![CALLBACK.to_string()],
        scopes: vec!["openid".to_string()],
        extra_authorization_params: BTreeMap::new(),
        display_name: Some("Google".to_string()),
    }
}

/// The vault with `cloudflare` (grounded with `whoami`) as a remote server,
/// and the OAuth providers `cloudflare` and `google` at `token_url`.
fn vault(token_url: &str, answer: Result<Value, GroundingRefusal>) -> Vault {
    let bindings = Arc::new(Bindings::default());
    let event_bus = Arc::new(EventBus::new(64));
    let secrets = Arc::new(SecretsManager::from_store(
        Arc::new(TestSecretStore::new()),
        event_bus.clone(),
    ));
    let mut registry = OAuthProviderRegistry::new();
    registry.insert(
        CredentialProvider::new(CLOUDFLARE),
        cloudflare_entry(token_url),
    );
    registry.insert(CredentialProvider::new(GOOGLE), google_entry(token_url));
    let service = StandardCredentialManagementService::with_http_client(
        bindings.clone(),
        secrets.clone(),
        event_bus,
        Arc::new(registry),
        reqwest::Client::new(),
    );
    let grounding = FakeGrounding::answering(answer);
    let weak: Weak<FakeGrounding> = Arc::downgrade(&grounding);
    let weak: Weak<dyn RemoteServerGrounding> = weak;
    assert!(service.set_remote_grounding(
        weak,
        vec![RemoteServer::grounded_with(CLOUDFLARE, "whoami")]
    ));
    Vault {
        service,
        bindings,
        secrets,
        grounding,
        tenant: TenantId::for_consumer_user(OWNER).unwrap(),
    }
}

impl Vault {
    /// Starts a connect of `provider` and answers its state.
    async fn initiate(&self, provider: &str) -> (String, url::Url) {
        let started = self
            .service
            .initiate_oauth_connection(
                OWNER,
                &self.tenant,
                CredentialProvider::new(provider),
                CALLBACK.to_string(),
            )
            .await
            .expect("initiated");
        let url = url::Url::parse(started.authorization_url.expose()).expect("a URL");
        (started.state, url)
    }

    async fn only_binding(&self) -> UserCredentialBinding {
        let all: Vec<_> = self
            .bindings
            .bindings
            .read()
            .await
            .values()
            .cloned()
            .collect();
        assert_eq!(all.len(), 1, "one binding");
        all.into_iter().next().unwrap()
    }

    async fn stored(&self, binding: &UserCredentialBinding) -> Option<HashMap<String, String>> {
        self.secrets
            .read_secret(
                &binding.secret_path.effective_mount(),
                binding.secret_path.path(),
                &AccessContext::system("test"),
            )
            .await
            .ok()
            .map(|m| {
                m.into_iter()
                    .map(|(k, v)| (k, v.expose().to_string()))
                    .collect()
            })
    }

    async fn store_token(&self, value: &str) -> anyhow::Result<CredentialBindingId> {
        self.service
            .store_api_key(StoreApiKeyCommand {
                owner_user_id: OWNER.to_string(),
                tenant_id: self.tenant.clone(),
                provider: CredentialProvider::new(CLOUDFLARE),
                label: "Cloudflare token".to_string(),
                scope: CredentialScope::Personal,
                api_key_value: SensitiveString::new(value),
                credential_type: CredentialType::Secret,
            })
            .await
    }
}

fn credential_error(err: &anyhow::Error) -> &CredentialError {
    err.downcast_ref::<CredentialError>()
        .unwrap_or_else(|| panic!("not a CredentialError: {err}"))
}

/// What Cloudflare's token endpoint answers for an authorization code.
async fn token_endpoint(server: &mut mockito::ServerGuard) -> mockito::Mock {
    server
        .mock("POST", "/token")
        .match_body(mockito::Matcher::AllOf(vec![
            mockito::Matcher::UrlEncoded("grant_type".into(), "authorization_code".into()),
            mockito::Matcher::UrlEncoded("client_id".into(), CIMD_CLIENT_ID.into()),
            mockito::Matcher::UrlEncoded("redirect_uri".into(), CALLBACK.into()),
        ]))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "access_token": ACCESS_TOKEN,
                "token_type": "bearer",
                "expires_in": 3600,
                "refresh_token": "Mk12-cf-mcp-refresh-token",
                "scope": "offline_access user:read account:read dns.write load-balancers.write",
            })
            .to_string(),
        )
        .create_async()
        .await
}

// ---------------------------------------------------------------------------
// whoami: the account by its profile
// ---------------------------------------------------------------------------

/// G14b, the reader chosen by the tool: Cloudflare's `whoami` names a user
/// token's account by its email, an account token's by its name, and one
/// with neither by its id; a profile with no id is refused, nothing stored.
#[tokio::test]
async fn a_whoami_grounding_reports_the_account_by_its_profile() {
    let v = vault("http://127.0.0.1:9/token", Ok(Value::Null));
    for (profile, login) in [
        (
            json!({"id": "user:7c1d", "email": "jeshua@example.com"}),
            "jeshua@example.com",
        ),
        (
            json!({"id": "account:7f69", "name": "100monkeys"}),
            "100monkeys",
        ),
        (json!({"id": "user:7c1d"}), "user:7c1d"),
    ] {
        v.grounding.answer(Ok(profile.clone()));
        let id = v
            .store_token("Mk12-cf-api-token")
            .await
            .unwrap_or_else(|e| {
                panic!("{profile}: the token was refused: {e}");
            });
        let binding = v.bindings.find_by_id(&id).await.unwrap().unwrap();
        let reach = binding.metadata.reach.expect("a reach");
        assert_eq!(reach.kind, ReachKind::Account, "{profile}");
        assert_eq!(reach.login.as_deref(), Some(login), "{profile}");
    }
    assert!(v
        .grounding
        .asked()
        .iter()
        .all(|(server, tool, _, _)| server == CLOUDFLARE && tool == "whoami"));

    v.bindings.bindings.write().await.clear();
    for profile in [
        json!({"email": "x@example.com"}),
        json!({"id": ""}),
        Value::Null,
    ] {
        v.grounding.answer(Ok(profile.clone()));
        let err = v
            .store_token("Mk12-cf-api-token")
            .await
            .expect_err("refused");
        assert!(
            matches!(
                credential_error(&err),
                CredentialError::ReachNotReported { .. }
            ),
            "{profile}: {err}"
        );
    }
    assert!(v.bindings.bindings.read().await.is_empty());
}

// ---------------------------------------------------------------------------
// The OAuth connect
// ---------------------------------------------------------------------------

/// The authorization request names the public client by its metadata
/// document, the configured scopes and the resource; the code exchange
/// sends no client secret.
#[tokio::test]
async fn cloudflares_authorization_request_names_the_client_document_and_the_resource() {
    let mut server = mockito::Server::new_async().await;
    let token = server
        .mock("POST", "/token")
        .match_body(mockito::Matcher::Regex("client_secret".into()))
        .with_status(400)
        .expect(0)
        .create_async()
        .await;
    let ok = token_endpoint(&mut server).await;
    let v = vault(
        &format!("{}/token", server.url()),
        Ok(json!({"id": "user:7c1d", "email": "jeshua@example.com"})),
    );
    let (state, url) = v.initiate(CLOUDFLARE).await;
    let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
    assert_eq!(url.host_str(), Some("mcp.cloudflare.com"));
    assert_eq!(query["client_id"], CIMD_CLIENT_ID);
    assert_eq!(query["resource"], RESOURCE);
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(
        query["scope"],
        "offline_access user:read account:read dns.write load-balancers.write"
    );

    v.service
        .complete_oauth_connection(OWNER, &v.tenant, &state, "cf-code")
        .await
        .expect("connected");
    ok.assert_async().await;
    token.assert_async().await;
}

/// ADR-132 (7a) S2 at the callback: the access token is grounded with the
/// server's own tool, as the person, before anything is stored; the binding
/// is an active `oauth2` binding of `cloudflare` that records the account's
/// reach and is labelled by it.
#[tokio::test]
async fn a_cloudflare_connect_grounds_the_token_and_labels_the_binding_by_its_account() {
    let mut server = mockito::Server::new_async().await;
    let _token = token_endpoint(&mut server).await;
    let v = vault(
        &format!("{}/token", server.url()),
        Ok(json!({"id": "user:7c1d", "email": "jeshua@example.com"})),
    );
    let (state, _) = v.initiate(CLOUDFLARE).await;
    let id = v
        .service
        .complete_oauth_connection(OWNER, &v.tenant, &state, "cf-code")
        .await
        .expect("connected");

    assert_eq!(
        v.grounding.asked(),
        vec![(
            CLOUDFLARE.to_string(),
            "whoami".to_string(),
            ACCESS_TOKEN.to_string(),
            OWNER.to_string()
        )]
    );
    let binding = v.bindings.find_by_id(&id).await.unwrap().unwrap();
    assert_eq!(binding.provider.as_str(), CLOUDFLARE);
    assert_eq!(binding.credential_type, CredentialType::OAuth2);
    assert_eq!(binding.status, CredentialStatus::Active);
    assert_eq!(binding.metadata.label, "jeshua@example.com");
    let reach = binding.metadata.reach.clone().expect("a reach");
    assert_eq!(reach.kind, ReachKind::Account);
    assert_eq!(reach.login.as_deref(), Some("jeshua@example.com"));
    let stored = v.stored(&binding).await.expect("the tokens are stored");
    assert_eq!(stored["access_token"], ACCESS_TOKEN);
    assert_eq!(stored["refresh_token"], "Mk12-cf-mcp-refresh-token");
}

/// A grounding the gateway refuses stores nothing: the binding stays
/// pending, no secret is written, the state is spent, and the refusal says
/// the connection was not made.
#[tokio::test]
async fn a_refused_grounding_at_the_callback_stores_nothing() {
    let mut server = mockito::Server::new_async().await;
    let _token = token_endpoint(&mut server).await;
    let v = vault(
        &format!("{}/token", server.url()),
        Err(GroundingRefusal::Refused {
            code: "REMOTE_TOOL_ERROR".to_string(),
            message: "This credential has no Cloudflare user or account ID.".to_string(),
        }),
    );
    let (state, _) = v.initiate(CLOUDFLARE).await;
    let err = v
        .service
        .complete_oauth_connection(OWNER, &v.tenant, &state, "cf-code")
        .await
        .expect_err("refused");
    assert!(
        matches!(credential_error(&err), CredentialError::ReachRefused { .. }),
        "{err}"
    );
    assert!(
        err.to_string().starts_with("The connection was not made"),
        "{err}"
    );
    let binding = v.only_binding().await;
    assert_eq!(binding.status, CredentialStatus::PendingOAuth);
    assert!(v.stored(&binding).await.is_none(), "a secret was written");
    assert!(v.bindings.find_oauth_state(&state).await.unwrap().is_none());
}

/// A provider that is no remote server (Google) is never grounded.
#[tokio::test]
async fn a_provider_that_is_no_remote_server_is_not_grounded_at_the_callback() {
    let mut server = mockito::Server::new_async().await;
    let _token = server
        .mock("POST", "/token")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({"access_token": "g-token", "token_type": "Bearer", "expires_in": 3600})
                .to_string(),
        )
        .create_async()
        .await;
    let v = vault(&format!("{}/token", server.url()), Ok(Value::Null));
    let (state, _) = v.initiate(GOOGLE).await;
    v.service
        .complete_oauth_connection(OWNER, &v.tenant, &state, "g-code")
        .await
        .expect("connected");
    assert!(v.grounding.asked().is_empty(), "google was grounded");
    let binding = v.only_binding().await;
    assert_eq!(binding.status, CredentialStatus::Active);
    assert!(binding.metadata.reach.is_none());
}

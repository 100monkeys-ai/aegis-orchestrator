// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Each credential route requires the scope the module's table names for it,
//! read from the caller's token: a person's token without it is refused with
//! 403 `insufficient_scope`, and a token with that scope alone passes the
//! check. Driven through the daemon's real authentication stack against the
//! real `StandardCredentialManagementService` with in-memory stores.

use super::tests::InMemoryBindings;
use super::{
    credentials_api_keys_router, credentials_apps_router, credentials_by_id_router,
    credentials_calendars_router, credentials_mailboxes_router, credentials_oauth_providers_router,
    CredentialsApiKeysState, CredentialsAppsState, CredentialsByIdState, CredentialsCalendarsState,
    CredentialsMailboxesState, CredentialsOAuthProvidersState,
};
use crate::daemon::handlers::test_support::{
    consumer, identity_provider, identity_provider_with_claims, operator, send, serve,
};
use aegis_orchestrator_core::application::credential_service::{
    CredentialManagementService, OAuthProviderRegistry, StandardCredentialManagementService,
    StoreApiKeyCommand,
};
use aegis_orchestrator_core::domain::credential::{
    CredentialBindingId, CredentialBindingRepository, CredentialProvider, CredentialScope,
    CredentialType,
};
use aegis_orchestrator_core::domain::iam::AegisRole;
use aegis_orchestrator_core::domain::secrets::{
    DomainDynamicSecret, SecretStore, SecretsError, SensitiveString,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::vault_audit::VaultAction;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::postgres_vault_audit::InMemoryVaultAuditSink;
use aegis_orchestrator_core::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
use reqwest::Method;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const OWNER: &str = "credential-scope-owner";
const VALUE: &str = "sk-credential-scope-fixture";
const WEB: &str = "the-web";
const SCOPES: [&str; 6] = [
    "credential:read",
    "credential:list",
    "credential:create",
    "credential:delete",
    "credential:rotate",
    "credential:grant",
];

struct Vault {
    base: String,
    audit: Arc<InMemoryVaultAuditSink>,
    /// A binding of `OWNER`.
    id: String,
}

/// The credential routes with narrow states, over one service, and tokens of
/// `OWNER`: `only <scope>` with that scope alone, `without <scope>` with
/// every other one, `none` with no credential scope.
async fn vault() -> Vault {
    let event_bus = Arc::new(EventBus::new(16));
    let service = Arc::new(StandardCredentialManagementService::new(
        Arc::new(InMemoryBindings::default()),
        Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            event_bus.clone(),
        )),
        event_bus,
        Arc::new(OAuthProviderRegistry::new()),
    ));
    let id = service
        .store_api_key(StoreApiKeyCommand {
            owner_user_id: OWNER.into(),
            tenant_id: TenantId::for_consumer_user(OWNER).expect("owner tenant"),
            provider: CredentialProvider::new("openai"),
            label: "the owner's key".into(),
            scope: CredentialScope::Personal,
            api_key_value: SensitiveString::new(VALUE),
            credential_type: CredentialType::Secret,
        })
        .await
        .expect("seed binding")
        .to_string();
    let audit = Arc::new(InMemoryVaultAuditSink::new());
    let service = Some(service as Arc<dyn CredentialManagementService>);
    let router = credentials_by_id_router(CredentialsByIdState {
        credential_service: service.clone(),
        audit: audit.clone(),
    })
    .merge(credentials_api_keys_router(CredentialsApiKeysState {
        credential_service: service.clone(),
        audit: audit.clone(),
    }))
    .merge(credentials_mailboxes_router(CredentialsMailboxesState {
        credential_service: service.clone(),
        audit: audit.clone(),
    }))
    .merge(credentials_calendars_router(CredentialsCalendarsState {
        credential_service: service.clone(),
        audit: audit.clone(),
    }))
    .merge(credentials_apps_router(CredentialsAppsState {
        credential_service: service.clone(),
        audit: audit.clone(),
        web_client_id: WEB.into(),
    }))
    .merge(credentials_oauth_providers_router(
        CredentialsOAuthProvidersState {
            credential_service: service,
        },
    ));
    let mut tokens = vec![("none".to_string(), "openid agent:list".to_string())];
    for scope in SCOPES {
        let others: Vec<&str> = SCOPES.into_iter().filter(|s| *s != scope).collect();
        tokens.push((format!("only {scope}"), format!("openid {scope}")));
        tokens.push((format!("without {scope}"), others.join(" ")));
    }
    let mut rows: Vec<_> = tokens
        .iter()
        .map(|(token, scopes)| (token.as_str(), consumer(OWNER), scopes.as_str()))
        .collect();
    rows.push(("operator", operator(AegisRole::Admin), "openid"));
    let base = serve(router, Some(identity_provider(&rows)), None).await;
    Vault { base, audit, id }
}

/// Every route under test, with a body and the scope it requires.
fn routes(id: &str) -> Vec<(Method, String, Option<Value>, &'static str)> {
    let grant = uuid::Uuid::from_u128(7);
    let by_id = format!("/v1/credentials/{id}");
    vec![
        (Method::GET, by_id.clone(), None, "credential:read"),
        (
            Method::GET,
            format!("{by_id}/tools"),
            None,
            "credential:read",
        ),
        (
            Method::POST,
            format!("{by_id}/introspect"),
            None,
            "credential:read",
        ),
        (
            Method::GET,
            format!("{by_id}/grants"),
            None,
            "credential:read",
        ),
        (
            Method::POST,
            format!("{by_id}/value"),
            Some(json!({"purpose": "chat-turn"})),
            "credential:read",
        ),
        (
            Method::PATCH,
            by_id.clone(),
            Some(json!({"label": "renamed"})),
            "credential:rotate",
        ),
        (
            Method::GET,
            format!("{by_id}/named-by"),
            None,
            "credential:read",
        ),
        (
            Method::POST,
            format!("{by_id}/move-to-own"),
            Some(json!({})),
            "credential:rotate",
        ),
        (
            Method::POST,
            format!("{by_id}/rotate"),
            Some(json!({})),
            "credential:rotate",
        ),
        (
            Method::POST,
            format!("{by_id}/grants"),
            Some(json!({})),
            "credential:grant",
        ),
        (
            Method::DELETE,
            format!("{by_id}/grants/{grant}"),
            None,
            "credential:grant",
        ),
        (
            Method::POST,
            "/v1/credentials/api-keys".into(),
            Some(json!({})),
            "credential:create",
        ),
        (
            Method::POST,
            "/v1/credentials/mcp-servers".into(),
            Some(json!({})),
            "credential:create",
        ),
        (
            Method::POST,
            "/v1/credentials/mailboxes".into(),
            Some(json!({})),
            "credential:create",
        ),
        (
            Method::POST,
            "/v1/credentials/calendars".into(),
            Some(json!({})),
            "credential:create",
        ),
        (
            Method::POST,
            "/v1/credentials/apps".into(),
            Some(json!({})),
            "credential:create",
        ),
        (
            Method::POST,
            format!("{by_id}/app"),
            Some(json!({})),
            "credential:rotate",
        ),
        (
            Method::GET,
            "/v1/credentials/oauth/providers".into(),
            None,
            "credential:list",
        ),
        // Last: with its scope it revokes the binding.
        (Method::DELETE, by_id, None, "credential:delete"),
    ]
}

#[tokio::test]
async fn a_credential_route_refuses_a_token_without_the_scope_it_names() {
    let v = vault().await;
    for (method, path, body, scope) in routes(&v.id) {
        for token in ["none".to_string(), format!("without {scope}")] {
            let (status, answer) = send(&v.base, &method, &path, &body, Some(&token)).await;
            assert_eq!(status, 403, "{method} {path} as '{token}': {answer}");
            assert_eq!(
                answer,
                json!({"error": "insufficient_scope", "required": scope}),
                "{method} {path} as '{token}'"
            );
        }
    }
    let (status, answer) = send(
        &v.base,
        &Method::GET,
        &format!("/v1/credentials/{}", v.id),
        &None,
        Some("only credential:read"),
    )
    .await;
    assert_eq!(status, 200, "the binding is untouched: {answer}");
}

#[tokio::test]
async fn a_credential_route_admits_a_token_with_that_scope_alone() {
    let v = vault().await;
    for (method, path, body, scope) in routes(&v.id) {
        let token = format!("only {scope}");
        let (status, answer) = send(&v.base, &method, &path, &body, Some(&token)).await;
        assert_ne!(status, 401, "{method} {path} as '{token}': {answer}");
        assert_ne!(
            answer["error"],
            json!("insufficient_scope"),
            "{method} {path} as '{token}'"
        );
    }
}

fn an_apps_key() -> String {
    use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
    rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048)
        .unwrap()
        .to_pkcs1_pem(LineEnding::LF)
        .unwrap()
        .to_string()
}

/// A vault that answers each write only once it is let go.
struct Slow {
    kept: TestSecretStore,
    asked: tokio::sync::Notify,
    go: tokio::sync::Semaphore,
    /// Each write fails then.
    fails: AtomicBool,
}

#[async_trait::async_trait]
impl SecretStore for Slow {
    async fn read(
        &self,
        engine: &str,
        path: &str,
    ) -> Result<HashMap<String, SensitiveString>, SecretsError> {
        self.kept.read(engine, path).await
    }
    async fn write(
        &self,
        engine: &str,
        path: &str,
        secret: HashMap<String, SensitiveString>,
    ) -> Result<(), SecretsError> {
        self.asked.notify_one();
        self.go.acquire().await.expect("it is open").forget();
        if self.fails.load(Ordering::SeqCst) {
            return Err(SecretsError::ConnectionError("no answer in time".into()));
        }
        self.kept.write(engine, path, secret).await
    }
    async fn generate_dynamic(
        &self,
        engine: &str,
        role: &str,
    ) -> Result<DomainDynamicSecret, SecretsError> {
        self.kept.generate_dynamic(engine, role).await
    }
    async fn renew_lease(
        &self,
        lease: &str,
        increment: Duration,
    ) -> Result<Duration, SecretsError> {
        self.kept.renew_lease(lease, increment).await
    }
    async fn revoke_lease(&self, lease: &str) -> Result<(), SecretsError> {
        self.kept.revoke_lease(lease).await
    }
    async fn transit_sign(&self, key: &str, data: &[u8]) -> Result<String, SecretsError> {
        self.kept.transit_sign(key, data).await
    }
    async fn transit_verify(
        &self,
        key: &str,
        data: &[u8],
        signature: &str,
    ) -> Result<bool, SecretsError> {
        self.kept.transit_verify(key, data, signature).await
    }
    async fn transit_encrypt(&self, key: &str, data: &[u8]) -> Result<String, SecretsError> {
        self.kept.transit_encrypt(key, data).await
    }
    async fn transit_decrypt(&self, key: &str, data: &str) -> Result<Vec<u8>, SecretsError> {
        self.kept.transit_decrypt(key, data).await
    }
}

/// The routes for an App's key over a [`Slow`] vault.
struct SlowVault {
    base: String,
    slow: Arc<Slow>,
    bindings: Arc<InMemoryBindings>,
    audit: Arc<InMemoryVaultAuditSink>,
    service: Arc<StandardCredentialManagementService>,
}

impl SlowVault {
    async fn new() -> Self {
        let slow = Arc::new(Slow {
            kept: TestSecretStore::new(),
            asked: tokio::sync::Notify::new(),
            go: tokio::sync::Semaphore::new(0),
            fails: AtomicBool::new(false),
        });
        let bindings = Arc::new(InMemoryBindings::default());
        let event_bus = Arc::new(EventBus::new(16));
        let audit = Arc::new(InMemoryVaultAuditSink::new());
        let service = Arc::new(
            StandardCredentialManagementService::new(
                bindings.clone(),
                Arc::new(SecretsManager::from_store(slow.clone(), event_bus.clone())),
                event_bus,
                Arc::new(OAuthProviderRegistry::new()),
            )
            .with_vault_audit(audit.clone()),
        );
        let scopes = SCOPES.join(" ");
        let base = serve(
            credentials_apps_router(CredentialsAppsState {
                credential_service: Some(service.clone()),
                audit: audit.clone(),
                web_client_id: WEB.into(),
            }),
            Some(identity_provider_with_claims(&[(
                "web",
                consumer(OWNER),
                scopes.as_str(),
                json!({ "azp": WEB }),
            )])),
            None,
        )
        .await;
        Self {
            base,
            slow,
            bindings,
            audit,
            service,
        }
    }

    /// Send `form` to `path`, and close the connection once the vault was
    /// asked to write.
    async fn ask_and_leave(&self, path: &str, form: Value) {
        let form = Some(form);
        tokio::select! {
            answer = send(&self.base, &Method::POST, path, &form, Some("web")) => {
                panic!("{path} was answered before the vault did: {answer:?}")
            }
            () = self.slow.asked.notified() => {}
        }
        // The server has the time to see it.
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    /// The audit's rows for `action`, once there is one.
    async fn audited(&self, action: VaultAction) -> Vec<Value> {
        for _ in 0..100 {
            let rows = self.audit.rows().await;
            let of: Vec<Value> = rows
                .into_iter()
                .filter(|row| row.action == action)
                .map(|row| row.after_state)
                .collect();
            if !of.is_empty() {
                return of;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("no row says {action:?}");
    }

    /// The paths whose delete is owed, once there are `count`.
    async fn owed(&self, count: usize) -> Vec<String> {
        for _ in 0..100 {
            let owed = self.bindings.owed.read().await.clone();
            if owed.len() >= count {
                return owed;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("fewer than {count} deletes are owed");
    }
}

/// The whole of it at once: the person leaves, the connection is revoked, and
/// only then the vault fails.
#[tokio::test]
async fn an_apps_key_whose_write_fails_after_its_owner_left_is_owed_a_delete() {
    let v = SlowVault::new().await;
    let key = an_apps_key();
    let store = "/v1/credentials/apps";
    let form = |installation: &str| {
        json!({
            "app_id": "11", "installation_id": installation,
            "private_key": key,
        })
    };
    let mut new = form("22");
    new["label"] = json!("The App");
    v.slow.go.add_permits(1);
    let (status, stored) = send(
        &v.base,
        &Method::POST,
        store,
        &Some(new.clone()),
        Some("web"),
    )
    .await;
    assert_eq!(status, 201, "{stored}");
    v.slow.asked.notified().await;
    let id = stored["id"].as_str().unwrap();
    let id = CredentialBindingId(uuid::Uuid::parse_str(id).unwrap());
    let stored = v.bindings.find_by_id(&id).await.unwrap().unwrap();

    v.slow.fails.store(true, Ordering::SeqCst);
    let replace = format!("/v1/credentials/{id}/app");
    v.ask_and_leave(&replace, form("33")).await;
    v.bindings.delete(&id).await.unwrap();
    v.slow.go.add_permits(1);
    let rotated = v.audited(VaultAction::BindingRotated).await;
    assert_eq!(rotated.len(), 1, "{rotated:?}");
    assert_eq!(rotated[0]["outcome"], "unknown", "{rotated:?}");
    assert_eq!(v.owed(1).await, [stored.secret_path.path().to_string()]);

    // A first store has no connection yet, so nothing else names its key.
    v.ask_and_leave(store, new).await;
    v.slow.go.add_permits(1);
    let owed = v.owed(2).await;
    assert_eq!(owed.len(), 2, "{owed:?}");
    assert!(owed[1].contains(OWNER), "{owed:?}");
    assert_ne!(owed[0], owed[1]);
    let tenant = TenantId::for_consumer_user(OWNER).expect("owner tenant");
    let kept = v.service.list_bindings(&tenant, OWNER).await.unwrap();
    assert!(kept.is_empty());
}

/// Who gives a key may close the page before the vault answers: the key is
/// still stored or replaced as a whole, with its row in the audit.
#[tokio::test]
async fn an_apps_key_is_kept_whole_when_its_owner_does_not_wait() {
    let v = SlowVault::new().await;
    let key = an_apps_key();
    let mut path = "/v1/credentials/apps".to_string();
    for (installation, action) in [
        ("22", VaultAction::BindingStored),
        ("33", VaultAction::BindingRotated),
    ] {
        let mut form =
            json!({ "app_id": "11", "installation_id": installation, "private_key": key });
        if installation == "22" {
            form["label"] = json!("The App");
        }
        v.ask_and_leave(&path, form).await;
        v.slow.go.add_permits(1);
        assert_eq!(v.audited(action).await.len(), 1, "{path}");
        let tenant = TenantId::for_consumer_user(OWNER).expect("owner tenant");
        let mut installed = String::new();
        for _ in 0..100 {
            let kept = v.service.list_bindings(&tenant, OWNER).await.unwrap();
            assert_eq!(kept.len(), 1, "{path}");
            installed = kept[0].metadata.app.clone().unwrap().installation_id;
            path = format!("/v1/credentials/{}/app", kept[0].id);
            if installed == installation {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(installed, installation);
    }
}

/// An App's key is given by its owner, signed in on the web, and no answer
/// holds it again.
#[tokio::test]
async fn an_apps_key_is_stored_and_replaced_by_its_owner_on_the_web_alone() {
    let key = an_apps_key();
    let line = key.lines().nth(3).unwrap().to_string();
    let event_bus = Arc::new(EventBus::new(16));
    let service = StandardCredentialManagementService::new(
        Arc::new(InMemoryBindings::default()),
        Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            event_bus.clone(),
        )),
        event_bus,
        Arc::new(OAuthProviderRegistry::new()),
    );
    let audit = Arc::new(InMemoryVaultAuditSink::new());
    let service = service.with_vault_audit(audit.clone());
    let scopes = SCOPES.join(" ");
    let scopes = scopes.as_str();
    let base = serve(
        credentials_apps_router(CredentialsAppsState {
            credential_service: Some(Arc::new(service)),
            audit: audit.clone(),
            web_client_id: WEB.into(),
        }),
        Some(identity_provider_with_claims(&[
            ("web", consumer(OWNER), scopes, json!({ "azp": WEB })),
            (
                "cli",
                consumer(OWNER),
                scopes,
                json!({ "azp": "aegis-cli" }),
            ),
            ("unnamed", consumer(OWNER), scopes, json!({})),
            (
                "other",
                consumer("another-person"),
                scopes,
                json!({ "azp": WEB }),
            ),
        ])),
        None,
    )
    .await;
    let of = |installation: &str| json!({ "app_id": "11", "installation_id": installation, "private_key": key });
    let mut new = of("22");
    new["label"] = json!("The App");
    let store = "/v1/credentials/apps";
    for token in ["cli", "unnamed"] {
        let (status, answer) =
            send(&base, &Method::POST, store, &Some(new.clone()), Some(token)).await;
        assert_eq!(status, 403, "{token}: {answer}");
        assert_eq!(answer["error"], "web_only", "{token}: {answer}");
    }
    let (status, stored) = send(&base, &Method::POST, store, &Some(new.clone()), Some("web")).await;
    assert_eq!(status, 201, "{stored}");
    assert!(!stored.to_string().contains(&line));
    let replace = format!("/v1/credentials/{}/app", stored["id"].as_str().unwrap());
    for (token, wanted) in [("cli", 403), ("other", 404), ("web", 200)] {
        let (status, answer) =
            send(&base, &Method::POST, &replace, &Some(of("33")), Some(token)).await;
        assert_eq!(status, wanted, "{token}: {answer}");
        assert!(!answer.to_string().contains(&line));
    }
    // The one that was replaced has one row.
    let rows = audit.rows().await;
    let rotated: Vec<_> = rows
        .iter()
        .filter(|row| row.action == VaultAction::BindingRotated)
        .collect();
    assert_eq!(rotated.len(), 1, "{rows:?}");
    assert_eq!(rotated[0].actor_id, OWNER);
    assert_eq!(rotated[0].after_state["caller"], "session");

    // A body that is refused is not quoted, and it is never shared.
    let mut bad = new.clone();
    bad["private_key"] = json!(["a private word"]);
    let mut no_key = new.clone();
    no_key["private_key"] = json!("a private word");
    let mut shared = new;
    shared["scope"] = json!("tenant");
    for body in [bad, no_key, shared] {
        let (status, answer) = send(&base, &Method::POST, store, &Some(body), Some("web")).await;
        assert_eq!(status, 400, "{answer}");
        assert!(!answer.to_string().contains("private word"), "{answer}");
        assert!(!answer.to_string().contains(&line));
    }
}

/// Zaru Web offers its form for an App's key only where this answers 405: a
/// node without the route reads `apps` as a binding's id and answers 400.
#[tokio::test]
async fn a_get_of_the_route_that_stores_an_apps_key_answers_405() {
    let v = vault().await;
    for (path, wanted) in [("apps", 405), ("no-such-route", 400)] {
        let path = format!("/v1/credentials/{path}");
        let token = Some("only credential:read");
        let (status, answer) = send(&v.base, &Method::GET, &path, &None, token).await;
        assert_eq!(status, wanted, "{path}: {answer}");
    }
}

/// A value read refused for its scope answers no value and leaves its audit
/// row, as every other refusal of that route does (AEGIS ADR-150 V7).
#[tokio::test]
async fn a_value_read_without_its_scope_is_refused_and_audited() {
    let v = vault().await;
    let (status, answer) = send(
        &v.base,
        &Method::POST,
        &format!("/v1/credentials/{}/value", v.id),
        &Some(json!({"purpose": "chat-turn"})),
        Some("without credential:read"),
    )
    .await;
    assert_eq!(status, 403, "{answer}");
    assert!(!answer.to_string().contains(VALUE), "{answer}");
    let rows = v.audit.rows().await;
    assert_eq!(
        rows.iter()
            .filter(|r| r.action == VaultAction::ValueRefused)
            .count(),
        1,
        "{rows:?}"
    );
    assert!(
        !rows.iter().any(|r| r.action == VaultAction::ValueRead),
        "{rows:?}"
    );
}

/// An operator reaches the by-id routes by role, as before: these scopes are
/// a person's.
#[tokio::test]
async fn an_operator_reads_a_binding_by_role() {
    let v = vault().await;
    let (status, answer) = send(
        &v.base,
        &Method::GET,
        &format!("/v1/credentials/{}", v.id),
        &None,
        Some("operator"),
    )
    .await;
    assert_eq!(status, 200, "{answer}");
}

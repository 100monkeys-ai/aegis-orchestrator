// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Each credential route requires the scope the module's table names for it,
//! read from the caller's token: a person's token without it is refused with
//! 403 `insufficient_scope`, and a token with that scope alone passes the
//! check. Driven through the daemon's real authentication stack against the
//! real `StandardCredentialManagementService` with in-memory stores.

use super::tests::InMemoryBindings;
use super::{
    credentials_api_keys_router, credentials_by_id_router, credentials_calendars_router,
    credentials_mailboxes_router, credentials_oauth_providers_router, CredentialsApiKeysState,
    CredentialsByIdState, CredentialsCalendarsState, CredentialsMailboxesState,
    CredentialsOAuthProvidersState,
};
use crate::daemon::handlers::test_support::{consumer, identity_provider, operator, send, serve};
use aegis_orchestrator_core::application::credential_service::{
    CredentialManagementService, OAuthProviderRegistry, StandardCredentialManagementService,
    StoreApiKeyCommand,
};
use aegis_orchestrator_core::domain::credential::{
    CredentialProvider, CredentialScope, CredentialType,
};
use aegis_orchestrator_core::domain::iam::AegisRole;
use aegis_orchestrator_core::domain::secrets::SensitiveString;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::vault_audit::VaultAction;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::postgres_vault_audit::InMemoryVaultAuditSink;
use aegis_orchestrator_core::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
use reqwest::Method;
use serde_json::{json, Value};
use std::sync::Arc;

const OWNER: &str = "credential-scope-owner";
const VALUE: &str = "sk-credential-scope-fixture";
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

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A credential's label says what it is for: a binding of any type is
//! stored only with a label that is not blank, and its owner renames it
//! with `PATCH /v1/credentials/{id}` and `{"label"}`. Driven through the
//! daemon's real authentication stack against the real
//! `StandardCredentialManagementService` with in-memory stores.

use super::tests::InMemoryBindings;
use super::{
    credentials_api_keys_router, credentials_by_id_router, CredentialsApiKeysState,
    CredentialsByIdState,
};
use crate::daemon::handlers::test_support::{consumer, identity_provider, serve};
use aegis_orchestrator_core::application::credential_service::{
    CredentialManagementService, OAuthProviderRegistry, StandardCredentialManagementService,
    StoreApiKeyCommand,
};
use aegis_orchestrator_core::domain::credential::{
    CredentialBindingId, CredentialBindingRepository, CredentialProvider, CredentialScope,
    CredentialType,
};
use aegis_orchestrator_core::domain::secrets::SensitiveString;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::postgres_vault_audit::InMemoryVaultAuditSink;
use aegis_orchestrator_core::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
use reqwest::Method;
use serde_json::{json, Value};
use std::sync::Arc;

const OWNER: &str = "binding-label-owner";
const OTHER: &str = "binding-label-other";
const SCOPES: &str =
    "credential:read credential:create credential:delete credential:rotate credential:grant credential:list";

struct Vault {
    base: String,
    bindings: Arc<InMemoryBindings>,
    service: Arc<StandardCredentialManagementService>,
}

async fn vault() -> Vault {
    let bindings = Arc::new(InMemoryBindings::default());
    let event_bus = Arc::new(EventBus::new(16));
    let service = Arc::new(StandardCredentialManagementService::new(
        bindings.clone(),
        Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            event_bus.clone(),
        )),
        event_bus,
        Arc::new(OAuthProviderRegistry::new()),
    ));
    let audit = Arc::new(InMemoryVaultAuditSink::new());
    let dyn_service = service.clone() as Arc<dyn CredentialManagementService>;
    let router = credentials_by_id_router(CredentialsByIdState {
        credential_service: Some(dyn_service.clone()),
        audit: audit.clone(),
    })
    .merge(credentials_api_keys_router(CredentialsApiKeysState {
        credential_service: Some(dyn_service),
        audit,
    }));
    let base = serve(
        router,
        Some(identity_provider(&[
            ("owner-token", consumer(OWNER), SCOPES),
            ("other-token", consumer(OTHER), SCOPES),
        ])),
        None,
    )
    .await;
    Vault {
        base,
        bindings,
        service,
    }
}

async fn call(vault: &Vault, method: Method, path: &str, body: Value, token: &str) -> (u16, Value) {
    let resp = reqwest::Client::new()
        .request(method, format!("{}{path}", vault.base))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .expect("loopback request");
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

async fn seeded(vault: &Vault, credential_type: CredentialType) -> CredentialBindingId {
    vault
        .service
        .store_api_key(StoreApiKeyCommand {
            owner_user_id: OWNER.into(),
            tenant_id: TenantId::for_consumer_user(OWNER).unwrap(),
            provider: CredentialProvider::new("openai"),
            label: "Billing key".into(),
            scope: CredentialScope::Personal,
            api_key_value: SensitiveString::new("sk-example-value"),
            credential_type,
        })
        .await
        .expect("seed binding")
}

async fn label_of(vault: &Vault, id: &CredentialBindingId) -> String {
    vault
        .bindings
        .find_by_id(id)
        .await
        .unwrap()
        .expect("stored")
        .metadata
        .label
}

#[tokio::test]
async fn a_binding_with_a_blank_label_is_refused_and_nothing_is_stored() {
    let vault = vault().await;
    for blank in ["", "   "] {
        let (status, body) = call(
            &vault,
            Method::POST,
            "/v1/credentials/api-keys",
            json!({"provider": "openai", "label": blank, "value": "sk-example-value",
                   "credential_type": "secret"}),
            "owner-token",
        )
        .await;
        assert_eq!(status, 400, "{blank:?}: {body}");
    }
    let stored = vault
        .bindings
        .find_by_owner(&TenantId::for_consumer_user(OWNER).unwrap(), OWNER)
        .await
        .unwrap();
    assert!(stored.is_empty(), "a blank-labelled binding was stored");

    let refused = vault
        .service
        .store_api_key(StoreApiKeyCommand {
            owner_user_id: OWNER.into(),
            tenant_id: TenantId::for_consumer_user(OWNER).unwrap(),
            provider: CredentialProvider::new("openai"),
            label: " \t".into(),
            scope: CredentialScope::Personal,
            api_key_value: SensitiveString::new("sk-example-value"),
            credential_type: CredentialType::Variable,
        })
        .await;
    assert!(refused.is_err(), "the service stored a blank label");
}

#[tokio::test]
async fn the_owner_renames_a_binding_of_any_type() {
    let vault = vault().await;
    for credential_type in [
        CredentialType::Secret,
        CredentialType::Variable,
        CredentialType::OAuth2,
    ] {
        let id = seeded(&vault, credential_type.clone()).await;
        let (status, body) = call(
            &vault,
            Method::PATCH,
            &format!("/v1/credentials/{id}"),
            json!({"label": "  CI deploy key "}),
            "owner-token",
        )
        .await;
        assert_eq!(status, 200, "{credential_type:?}: {body}");
        assert_eq!(
            body["credential"]["metadata"]["label"],
            json!("CI deploy key"),
            "{body}"
        );
        assert_eq!(label_of(&vault, &id).await, "CI deploy key");
    }
}

#[tokio::test]
async fn a_blank_label_or_another_persons_binding_changes_nothing() {
    let vault = vault().await;
    let id = seeded(&vault, CredentialType::Secret).await;
    let (status, body) = call(
        &vault,
        Method::PATCH,
        &format!("/v1/credentials/{id}"),
        json!({"label": "   "}),
        "owner-token",
    )
    .await;
    assert_eq!(status, 400, "{body}");
    let (status, body) = call(
        &vault,
        Method::PATCH,
        &format!("/v1/credentials/{id}"),
        json!({"label": "mine now"}),
        "other-token",
    )
    .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(label_of(&vault, &id).await, "Billing key");
}

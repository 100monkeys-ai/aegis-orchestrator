// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Where a credential's value is (ADR-078 SD2): in the secret store, and in
//! the answer of `POST /v1/credentials/{id}/value`. PostgreSQL and every
//! other answer hold what the credential is, never its value. Driven through
//! the daemon's real authentication stack against the real
//! `StandardCredentialManagementService`, with the PostgreSQL binding store
//! and audit sink.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL`; elsewhere the
//! test that needs it says it was skipped.

use super::tests::InMemoryBindings;
use super::{
    credentials_api_keys_router, credentials_by_id_router, list_credentials_answer,
    secrets_by_path_router, CredentialsApiKeysState, CredentialsByIdState, SecretsByPathState,
};
use crate::daemon::handlers::test_support::{consumer, identity_provider, operator, serve};
use aegis_orchestrator_core::application::credential_service::{
    CredentialManagementService, OAuthProviderRegistry, StandardCredentialManagementService,
};
use aegis_orchestrator_core::domain::credential::CredentialBindingRepository;
use aegis_orchestrator_core::domain::iam::AegisRole;
use aegis_orchestrator_core::domain::vault_audit::VaultAuditSink;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::postgres_credential::PostgresCredentialBindingRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_vault_audit::{
    InMemoryVaultAuditSink, PostgresVaultAuditSink,
};
use aegis_orchestrator_core::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
use reqwest::Method;
use serde_json::{json, Value};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use std::sync::Arc;

const OWNER: &str = "credential-values-owner";
const SCOPES: &str = "credential:read credential:create credential:delete credential:rotate \
                      credential:grant credential:list";
/// Part of every value these tests send.
const MARK: &str = "4Tz9-kept-apart";
const FIRST: &str = "sk-4Tz9-kept-apart-1";
const SECOND: &str = "sk-4Tz9-kept-apart-2";
const LABEL: &str = "Billing key of the values test";

fn postgres_url() -> Option<String> {
    match std::env::var("AEGIS_TEST_POSTGRES_URL") {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var_os("CI").is_some() => {
            panic!("AEGIS_TEST_POSTGRES_URL is not set; in CI these tests must reach PostgreSQL")
        }
        _ => {
            eprintln!("skipped: AEGIS_TEST_POSTGRES_URL is not set");
            None
        }
    }
}

/// A database of its own on the test PostgreSQL, migrated as the daemon
/// migrates it, dropped at the end.
struct TestDb {
    server: PgPool,
    name: String,
    pool: PgPool,
}

impl TestDb {
    async fn create() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_cred_values_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let options: PgConnectOptions = url.parse::<PgConnectOptions>().unwrap().database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .expect("connect to the test database");
        crate::daemon::migrations::MIGRATOR
            .run(&pool)
            .await
            .expect("apply the migrations");
        Some(Self { server, name, pool })
    }

    /// The tables with a row that has `text` in any of its columns.
    async fn tables_with(&self, text: &str) -> Vec<String> {
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT format('%I.%I', schemaname, tablename) FROM pg_tables \
             WHERE schemaname NOT IN ('pg_catalog', 'information_schema') ORDER BY 1",
        )
        .fetch_all(&self.pool)
        .await
        .expect("list the tables");
        let mut found = Vec::new();
        for table in tables {
            let held: bool = sqlx::query_scalar(&format!(
                "SELECT EXISTS (SELECT 1 FROM {table} AS whole_row \
                 WHERE strpos(whole_row::text, $1) > 0)"
            ))
            .bind(text)
            .fetch_one(&self.pool)
            .await
            .expect("read the table");
            if held {
                found.push(table);
            }
        }
        found
    }

    async fn remove(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }
}

/// The credential routes, and the secret routes an operator writes to, over
/// `bindings` and `audit`.
async fn routes(
    bindings: Arc<dyn CredentialBindingRepository>,
    audit: Arc<dyn VaultAuditSink>,
) -> String {
    let event_bus = Arc::new(EventBus::new(16));
    let secrets = Arc::new(SecretsManager::from_store(
        Arc::new(TestSecretStore::new()),
        event_bus.clone(),
    ));
    let service: Arc<dyn CredentialManagementService> =
        Arc::new(StandardCredentialManagementService::new(
            bindings,
            secrets.clone(),
            event_bus,
            Arc::new(OAuthProviderRegistry::new()),
        ));
    let listed = service.clone();
    let router = axum::Router::new()
        .route(
            "/v1/credentials",
            axum::routing::get(move |request: axum::extract::Request| {
                list_credentials_answer(Some(listed.clone()), request)
            }),
        )
        .merge(credentials_by_id_router(CredentialsByIdState {
            credential_service: Some(service.clone()),
            audit: audit.clone(),
        }))
        .merge(credentials_api_keys_router(CredentialsApiKeysState {
            credential_service: Some(service),
            audit: audit.clone(),
        }))
        .merge(secrets_by_path_router(SecretsByPathState {
            secrets_manager: secrets,
            audit,
        }));
    serve(
        router,
        Some(identity_provider(&[
            ("owner-token", consumer(OWNER), SCOPES),
            ("admin-token", operator(AegisRole::Admin), SCOPES),
        ])),
        None,
    )
    .await
}

/// The status and the whole text of one answer.
async fn call(
    base: &str,
    token: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (u16, String) {
    let mut request = reqwest::Client::new()
        .request(method, format!("{base}{path}"))
        .bearer_auth(token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let answer = request.send().await.expect("loopback request");
    let status = answer.status().as_u16();
    (status, answer.text().await.expect("the answer's text"))
}

/// The field `name` of the JSON `text`.
fn field(text: &str, name: &str) -> String {
    serde_json::from_str::<Value>(text).expect("JSON")[name]
        .as_str()
        .expect("a string")
        .to_string()
}

/// The owner's key is stored, read, listed, renamed, granted, rotated and
/// revoked: its value is in no row of any table and in no answer but that of
/// the route that answers it.
#[tokio::test]
async fn a_credentials_value_is_in_no_row_and_in_no_other_answer() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let base = routes(
        Arc::new(PostgresCredentialBindingRepository::new(db.pool.clone())),
        Arc::new(PostgresVaultAuditSink::new(db.pool.clone())),
    )
    .await;

    let (status, stored) = call(
        &base,
        "owner-token",
        Method::POST,
        "/v1/credentials/api-keys",
        Some(json!({"provider": "openai", "label": LABEL, "value": FIRST,
                    "credential_type": "secret"})),
    )
    .await;
    assert_eq!(status, 201, "{stored}");
    assert!(!stored.contains(MARK), "the store's answer: {stored}");
    // What the search below reads: it finds what is in a row.
    let tables = db.tables_with(LABEL).await;
    assert!(
        tables.iter().any(|t| t == "public.credential_bindings"),
        "{tables:?}"
    );
    assert!(db.tables_with(MARK).await.is_empty());

    let id = field(&stored, "id");
    let binding = format!("/v1/credentials/{id}");
    let (status, granted) = call(
        &base,
        "owner-token",
        Method::POST,
        &format!("{binding}/grants"),
        Some(json!({"target_type": "all_agents"})),
    )
    .await;
    assert_eq!(status, 201, "{granted}");
    assert!(!granted.contains(MARK), "the grant's answer: {granted}");
    let grant = format!("{binding}/grants/{}", field(&granted, "grant_id"));

    let value = format!("{binding}/value");
    let purpose = || Some(json!({"purpose": "chat-turn"}));
    let (status, answer) = call(&base, "owner-token", Method::POST, &value, purpose()).await;
    assert_eq!(status, 200, "{answer}");
    assert!(answer.contains(FIRST), "the store took another value");

    for (method, path, body, expected) in [
        (Method::GET, "/v1/credentials".to_string(), None, 200),
        (Method::GET, binding.clone(), None, 200),
        (Method::GET, format!("{binding}/grants"), None, 200),
        (
            Method::PATCH,
            binding.clone(),
            Some(json!({"label": "Billing key, renamed"})),
            200,
        ),
        // Not a remote server's credential: both are refusals.
        (Method::POST, format!("{binding}/introspect"), None, 422),
        (Method::GET, format!("{binding}/tools"), None, 422),
        (
            Method::POST,
            format!("{binding}/rotate"),
            Some(json!({"value": SECOND})),
            200,
        ),
        (Method::DELETE, grant, None, 200),
        (Method::GET, "/v1/credentials".to_string(), None, 200),
        (Method::GET, binding.clone(), None, 200),
    ] {
        let (status, answer) = call(&base, "owner-token", method.clone(), &path, body).await;
        assert_eq!(status, expected, "{method} {path}: {answer}");
        assert!(!answer.contains(MARK), "{method} {path}: {answer}");
        let tables = db.tables_with(MARK).await;
        assert!(tables.is_empty(), "{method} {path}: {tables:?}");
    }

    let (status, answer) = call(&base, "owner-token", Method::POST, &value, purpose()).await;
    assert_eq!(status, 200, "{answer}");
    assert!(answer.contains(SECOND), "the rotation took another value");

    let (status, answer) = call(&base, "owner-token", Method::DELETE, &binding, None).await;
    assert_eq!(status, 200, "{answer}");
    assert!(!answer.contains(MARK), "the revocation's answer: {answer}");
    let tables = db.tables_with(MARK).await;
    assert!(tables.is_empty(), "after the revocation: {tables:?}");

    db.remove().await;
}

/// A body that is the bare value, where an object is expected, is a 400 that
/// says what is expected and does not repeat the body.
#[tokio::test]
async fn a_body_that_could_not_be_read_is_not_repeated() {
    let base = routes(
        Arc::new(InMemoryBindings::default()),
        Arc::new(InMemoryVaultAuditSink::new()),
    )
    .await;
    let missing = uuid::Uuid::new_v4();
    for (token, method, path) in [
        (
            "owner-token",
            Method::POST,
            "/v1/credentials/api-keys".to_string(),
        ),
        (
            "owner-token",
            Method::POST,
            "/v1/credentials/mcp-servers".to_string(),
        ),
        (
            "owner-token",
            Method::POST,
            format!("/v1/credentials/{missing}/rotate"),
        ),
        (
            "owner-token",
            Method::PATCH,
            format!("/v1/credentials/{missing}"),
        ),
        (
            "admin-token",
            Method::PUT,
            "/v1/secrets/platform-key".to_string(),
        ),
    ] {
        let (status, answer) = call(&base, token, method.clone(), &path, Some(json!(FIRST))).await;
        assert_eq!(status, 400, "{method} {path}: {answer}");
        assert!(
            answer.contains("expected the field"),
            "{method} {path}: {answer}"
        );
        assert!(!answer.contains(MARK), "{method} {path}: {answer}");
    }
}

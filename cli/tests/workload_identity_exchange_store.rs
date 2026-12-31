// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The token exchange's replay guard and audit (AEGIS ADR-164 W3, W8;
//! migration 092) against a real PostgreSQL, with two core instances.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.
//!
//! They cover: a subject token exchanged on one core member is refused as
//! replayed on another sharing the database; each exchange writes its
//! `admin_audit_log` row, carrying the token's fingerprint and never the
//! token; and the sweep deletes only the guard rows past their expiry.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;

use aegis_orchestrator_core::application::workload_identity_exchange::TokenExchangeService;
use aegis_orchestrator_core::domain::secrets::{
    DomainDynamicSecret, SecretStore, SecretsError, SensitiveString,
};
use aegis_orchestrator_core::domain::shared_kernel::TenantId;
use aegis_orchestrator_core::domain::workload_identity::{
    tenant_audience, BindingSpec, IssuerKind, IssuerSpec, RegistryStatus,
    WorkloadIdentityRepository, GITHUB_ACTIONS_ISSUER,
};
use aegis_orchestrator_core::domain::workload_identity_exchange::{
    SubjectJtiStore, GRANT_TYPE_TOKEN_EXCHANGE, TOKEN_TYPE_JWT,
};
use aegis_orchestrator_core::infrastructure::rate_limit::exchange_limits::ExchangeRateLimits;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workload_identity::PostgresWorkloadIdentityRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workload_identity_exchange::{
    PostgresSubjectJtiStore, PostgresWorkloadAuditLog,
};
use aegis_orchestrator_core::infrastructure::workload_identity_jwks::{
    IssuerKeyCache, JwksFetchError, JwksSource,
};
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::Row;
use uuid::Uuid;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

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
        let name = format!("aegis_wi_{}", Uuid::new_v4().simple());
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
        MIGRATOR.run(&pool).await.expect("apply every migration");
        Some(Self { server, name, pool })
    }

    async fn remove(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }
}

const RSA_PEM: &str = "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEAmWtpvUNARl+B9DenjbtDMcwfwkX4k7xYgkbLBJ7ON2VUPEfx\nHfOe50KqxX6AJzvHIaEWyOPM/J4YYIzO12nNzjKRElPSp5PDDigKYJePhxPl1bQn\nrY2A/L1GaVWx2rDjZqtldjJiuOI6CdsDT+GF+Twd1O4H2OMhYk6iATQqGzJQxKnd\nHEMdQqFa2NhDpuyEl9xhcUUVUboQR0+a8hfdoNTqhedK2ImTQ0JDFwt5e1c/XCLT\nj5PWfKJeHxqBYrt2hPgo8fjE0S6BX2fCOqUQ//4kPyI0ik5AZAOZ0o2RSEZn0Gei\nW3HiUl0kIMDuIMD12AMjzN5ePcHcl39zq96syQIDAQABAoIBAAEnNkNJUYPRDSzj\n6N6BEZeAp5WrVdIEhQLiR0dJXqhJ/4qD+CkWzpr2J0Lv6qmXIqYaLub+UzqqJBgp\nFdGIsFyK9T6egbTnilWcitSEXqM0zMdltix03/PQE4y+5bo/FkAvT3EEe5Kx4o8/\n64SDhqjwM3e/eRGRAJQVzOuiAIB5oy2JdDxa0JZXHU8ilKahu2GjpBAGajLD5T17\nZjHKsIfLJAQSqfxfCMnBIhqLVlUuWDoEIoBKv6bGHC7D6ElxvZRpb9JFuuigs/l5\n8rg+R7bv+7Uz9P0FVyyLFRt5puQJa1SuwgHhfK0KDnssWbeJhVXvmeSa3Z2cl0Wp\nbWT/XgECgYEA0iCyFhn3hnLlXBJHZGlTm/6qJpcSX9fIoLKMm1/GEXHJqSqyhWdE\nC7vJOkySHbNQ36sxxI+P2DteaEZMMwimzNFmw7Em1g334eTmXAhr/1qrFWzjysTN\nJWlsDfh7uDg/RO52P0kK723uvIrh82lf5Dva3wt99TH/R3TzLKXNbEsCgYEAuul/\nbE4glHKI9v4OZowrhBMnNCjpHMzS0aMLKpsu07ZVPn1HKnqxtt4IioiHQ9O0UcV6\nbXSYLhf42VxJYZ4xQ7uDGeB0Z84Pkd+d1S7ughV7QgweaIHmfAQAg+iSolOlcvyz\nM58zShVXiSaqzNp75Ai1tjkbuo/HWgLwvIDydrsCgYEAkwQXNYlzepkWykVrt+BN\nhD44lAls7KvQDkb+Q5NNxFTFkFt0TgwDOuZnEygRr0APnH5tsqXzMYnQMsrEc4xh\nD7qO2OowTuG1BlKdrdSioyWvv6zQ78Sj98H7vQaWoTyRX8wr5XlYck6LE1VkY2bd\nlZUfPKEQvqX9guRbY2iaAmMCgYA5Ptpv6V3BGXMpcpYmgjexs8wGBaGf2HuZCT6a\nRf0JioaBJQ1uzTUwtMAY7ce/1k8b3EeqzlLtixoEOGehJjogbIWynzQHtuy92KcW\na9FQthOSHvQRPffBc9hUjh6a6NN7bDnWTaP/xJmSv+z/4MqhBKnirYr4kKCVyODC\nWxvnkQKBgQDAL4bBoWRBtJJHLmMMgweY421W497kl4BvAiur36WT99fknp5ktqRU\nPxTp4+a+lU1gc393kfJvUeIVYX1vJs0tS+YkNVpCrC5hBmVaemd5Vav1q13+/sZ/\ncpc0iRy0EDCDXsAbf/guJdqShW1x1cB1moHFiM+8FsM80SsAZavjnQ==\n-----END RSA PRIVATE KEY-----";
const RSA_N: &str = "mWtpvUNARl-B9DenjbtDMcwfwkX4k7xYgkbLBJ7ON2VUPEfxHfOe50KqxX6AJzvHIaEWyOPM_J4YYIzO12nNzjKRElPSp5PDDigKYJePhxPl1bQnrY2A_L1GaVWx2rDjZqtldjJiuOI6CdsDT-GF-Twd1O4H2OMhYk6iATQqGzJQxKndHEMdQqFa2NhDpuyEl9xhcUUVUboQR0-a8hfdoNTqhedK2ImTQ0JDFwt5e1c_XCLTj5PWfKJeHxqBYrt2hPgo8fjE0S6BX2fCOqUQ__4kPyI0ik5AZAOZ0o2RSEZn0GeiW3HiUl0kIMDuIMD12AMjzN5ePcHcl39zq96syQ";

const ORIGIN: &str = "https://api.test.example";
const GH_JWKS: &str = "https://token.actions.githubusercontent.com/.well-known/jwks";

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

fn team() -> TenantId {
    TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap()
}

/// One core member: its own connection pool, key cache and limits, over
/// the shared database.
async fn member(db: &TestDb) -> TokenExchangeService {
    let options: PgConnectOptions = postgres_url()
        .unwrap()
        .parse::<PgConnectOptions>()
        .unwrap()
        .database(&db.name);
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .expect("a member's own pool");
    TokenExchangeService::new(
        Arc::new(PostgresWorkloadIdentityRepository::new(pool.clone())),
        Arc::new(IssuerKeyCache::new(Arc::new(OneIssuer))),
        Arc::new(PostgresSubjectJtiStore::new(pool.clone())),
        Arc::new(PostgresWorkloadAuditLog::new(pool)),
        Arc::new(FakeTransit),
        ORIGIN.to_string(),
        Arc::new(ExchangeRateLimits::new()),
    )
}

async fn register(db: &TestDb) -> Uuid {
    let registry = PostgresWorkloadIdentityRepository::new(db.pool.clone());
    let issuer = registry
        .put_issuer(
            &team(),
            &IssuerSpec {
                name: "github".into(),
                issuer: GITHUB_ACTIONS_ISSUER.into(),
                jwks_url: GH_JWKS.into(),
                kind: IssuerKind::Github,
                audience: tenant_audience(ORIGIN, &team()),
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
        .put_binding(&team(), issuer.id, &spec, "owner")
        .await
        .unwrap();
    issuer.id
}

fn subject_token() -> String {
    let now = chrono::Utc::now().timestamp();
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("gh-1".into());
    jsonwebtoken::encode(
        &header,
        &json!({
            "iss": GITHUB_ACTIONS_ISSUER,
            "aud": tenant_audience(ORIGIN, &team()),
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

fn form(token: &str) -> Vec<u8> {
    format!(
        "grant_type={}&subject_token={token}&subject_token_type={}&audience={}",
        urlencode(GRANT_TYPE_TOKEN_EXCHANGE),
        urlencode(TOKEN_TYPE_JWT),
        team().as_str()
    )
    .into_bytes()
}

fn urlencode(s: &str) -> String {
    s.replace(':', "%3A")
}

const FORM: Option<&str> = Some("application/x-www-form-urlencoded");

fn client() -> IpAddr {
    "198.51.100.7".parse().unwrap()
}

#[tokio::test]
async fn a_token_exchanged_on_one_member_is_refused_as_replayed_on_another() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    register(&db).await;
    let (a, b) = (member(&db).await, member(&db).await);
    let token = subject_token();

    let grant = a.exchange(FORM, &form(&token), client()).await;
    assert!(grant.is_ok(), "{grant:?}");
    let replay = b.exchange(FORM, &form(&token), client()).await;
    assert_eq!(
        replay.unwrap_err().reason.code(),
        "token_replayed",
        "the second member shares the first's guard"
    );
    // And a fresh token is taken by either.
    assert!(b
        .exchange(FORM, &form(&subject_token()), client())
        .await
        .is_ok());

    let rows = sqlx::query(
        "SELECT action, after_state FROM admin_audit_log \
         WHERE action LIKE 'identity.%exchange%' ORDER BY created_at, id",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    let actions: Vec<String> = rows.iter().map(|r| r.get("action")).collect();
    assert_eq!(
        actions,
        vec![
            "identity.token_exchanged",
            "identity.exchange_refused",
            "identity.token_exchanged"
        ]
    );
    let refused: Value = rows[1].get("after_state");
    assert_eq!(refused["outcome"], "token_replayed");
    assert_eq!(
        refused["src_fp"],
        hex::encode(Sha256::digest(token.as_bytes()))
    );
    for row in &rows {
        let state: Value = row.get("after_state");
        assert!(
            !state.to_string().contains(&token),
            "the token is never audited"
        );
    }
    db.remove().await;
}

/// A pair let go can be claimed again; the issuer's others stay claimed.
#[tokio::test]
async fn a_released_guard_row_can_be_claimed_again() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let issuer = register(&db).await;
    let store = PostgresSubjectJtiStore::new(db.pool.clone());
    let until = chrono::Utc::now() + chrono::Duration::seconds(300);
    for jti in ["let-go", "spent"] {
        assert!(store.claim(issuer, jti, until).await.unwrap());
    }
    store.release(issuer, "let-go").await.unwrap();
    assert!(store.claim(issuer, "let-go", until).await.unwrap());
    assert!(!store.claim(issuer, "spent", until).await.unwrap());
    db.remove().await;
}

#[tokio::test]
async fn the_sweep_deletes_only_expired_guard_rows() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let issuer = register(&db).await;
    let store = PostgresSubjectJtiStore::new(db.pool.clone());
    let now = chrono::Utc::now();
    assert!(store
        .claim(issuer, "old", now - chrono::Duration::seconds(1))
        .await
        .unwrap());
    assert!(store
        .claim(issuer, "live", now + chrono::Duration::seconds(300))
        .await
        .unwrap());
    assert!(!store
        .claim(issuer, "live", now + chrono::Duration::seconds(300))
        .await
        .unwrap());
    assert_eq!(store.delete_expired(now).await.unwrap(), 1);
    let left: Vec<String> = sqlx::query("SELECT jti FROM workload_identity_subject_jtis")
        .fetch_all(&db.pool)
        .await
        .unwrap()
        .iter()
        .map(|r| r.get("jti"))
        .collect();
    assert_eq!(left, vec!["live"]);
    db.remove().await;
}

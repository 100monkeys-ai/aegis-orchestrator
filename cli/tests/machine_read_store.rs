// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The machine read's once-per-token guard and audit (AEGIS ADR-164 W7, W8;
//! migration 093) against a real PostgreSQL, with two core instances.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.
//!
//! They cover: a field a token read on one core member is refused as
//! already read on another sharing the database; each read and refusal
//! writes its `admin_audit_log` row, carrying the KV version and never the
//! value; and the sweep deletes only the guard rows past their expiry.

use std::collections::HashMap;
use std::sync::Arc;

use aegis_orchestrator_core::application::cluster::NodeTokenIssuer;
use aegis_orchestrator_core::application::machine_read_service::MachineReadService;
use aegis_orchestrator_core::application::secret_write_service::SecretStoreKind;
use aegis_orchestrator_core::application::workload_identity_exchange::MachineTokenVerifier;
use aegis_orchestrator_core::domain::machine_read::MachineTokenReadStore;
use aegis_orchestrator_core::domain::secrets::{
    DomainDynamicSecret, SecretStore, SecretsError, SensitiveString, VersionedSecret,
};
use aegis_orchestrator_core::domain::shared_kernel::TenantId;
use aegis_orchestrator_core::domain::workload_identity::{
    tenant_audience, Binding, BindingSpec, Issuer, IssuerKind, IssuerSpec, RegistryStatus,
    WorkloadIdentityRepository, GITHUB_ACTIONS_ISSUER,
};
use aegis_orchestrator_core::domain::workload_identity_exchange::{
    machine_subject, MachineTokenBinding, MachineTokenClaims, MACHINE_TOKEN_AUDIENCE,
    MACHINE_TOKEN_TRANSIT_KEY, MACHINE_TOKEN_TYP,
};
use aegis_orchestrator_core::infrastructure::rate_limit::exchange_limits::MachineCallLimits;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workload_identity::PostgresWorkloadIdentityRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workload_identity_exchange::{
    PostgresMachineTokenReadStore, PostgresWorkloadAuditLog,
};
use aegis_orchestrator_core::infrastructure::secrets_manager::TestSecretStore;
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

const ORIGIN: &str = "https://api.test.example";
const VALUE: &str = "cf-api-token-5d7c19b2";

/// The vault both members read, as one OpenBao is: Transit signing with a
/// keyed digest under version 1, over an in-memory KV store that keeps
/// versions.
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

fn team() -> TenantId {
    TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap()
}

/// The issuer and the binding granting `deploy/cloudflare#token` and
/// `#account`, and the secret stored twice (KV version 2).
async fn register(db: &TestDb, vault: &FakeVault) -> (Issuer, Binding) {
    let registry = PostgresWorkloadIdentityRepository::new(db.pool.clone());
    let issuer = registry
        .put_issuer(
            &team(),
            &IssuerSpec {
                name: "github".into(),
                issuer: GITHUB_ACTIONS_ISSUER.into(),
                jwks_url: format!("{GITHUB_ACTIONS_ISSUER}/.well-known/jwks"),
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
        "claim_matches": { "repository_id": "123", "repository_owner_id": "456" },
        "profile": Uuid::new_v4(),
        "security_context": "zaru-pro",
        "vault_paths": ["deploy/cloudflare#token", "deploy/cloudflare#account"],
    }))
    .unwrap();
    let binding = registry
        .put_binding(&team(), issuer.id, &spec, "owner")
        .await
        .unwrap()
        .after
        .unwrap();
    let at = SecretStoreKind::Workspace
        .location(&team(), "deploy/cloudflare")
        .unwrap();
    for value in ["an-older-value", VALUE] {
        let mut fields = HashMap::new();
        fields.insert("token".to_string(), SensitiveString::new(value));
        fields.insert("account".to_string(), SensitiveString::new("acct-1"));
        vault
            .write(&at.effective_mount(), at.path(), fields)
            .await
            .unwrap();
    }
    (issuer, binding)
}

/// One core member: its own connection pool and limits, over the shared
/// database and vault.
async fn member(db: &TestDb, vault: Arc<FakeVault>) -> MachineReadService {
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
    MachineReadService::new(
        Arc::new(MachineTokenVerifier::new(
            vault.clone(),
            ORIGIN.to_string(),
            Arc::new(PostgresWorkloadIdentityRepository::new(pool.clone())),
        )),
        Arc::new(PostgresMachineTokenReadStore::new(pool.clone())),
        Arc::new(PostgresWorkloadAuditLog::new(pool)),
        vault,
        Arc::new(MachineCallLimits::new()),
    )
}

async fn machine_token(vault: Arc<FakeVault>, issuer: &Issuer, binding: &Binding) -> String {
    let now = chrono::Utc::now().timestamp();
    NodeTokenIssuer::new(vault, MACHINE_TOKEN_TRANSIT_KEY.into())
        .with_typ(MACHINE_TOKEN_TYP)
        .issue(&MachineTokenClaims {
            iss: ORIGIN.into(),
            aud: MACHINE_TOKEN_AUDIENCE.into(),
            sub: machine_subject(&team(), issuer.id),
            tenant_id: team().as_str().into(),
            binding: MachineTokenBinding {
                id: binding.id,
                revision: binding.revision,
            },
            jti: Uuid::new_v4().to_string(),
            iat: now,
            exp: now + 300,
            src: json!({ "repository": "acme/app", "sha": "0123abcd" }),
            src_fp: "cd".repeat(32),
        })
        .await
        .unwrap()
}

fn read_body(field: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({ "path": "deploy/cloudflare", "field": field })).unwrap()
}

#[tokio::test]
async fn a_field_read_on_one_member_is_already_read_on_another() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let vault = Arc::new(FakeVault::default());
    let (issuer, binding) = register(&db, &vault).await;
    let (a, b) = (
        member(&db, vault.clone()).await,
        member(&db, vault.clone()).await,
    );
    let token = machine_token(vault.clone(), &issuer, &binding).await;

    let answer = a.read(Some(&token), &read_body("token")).await;
    assert!(
        answer.is_ok(),
        "the first read: {:?}",
        answer.as_ref().err()
    );
    let answer = answer.unwrap();
    assert_eq!((answer.version, answer.value.expose()), (2, VALUE));
    let again = b.read(Some(&token), &read_body("token")).await;
    assert_eq!(
        again.unwrap_err().reason.code(),
        "already_read",
        "the second member shares the first's guard"
    );
    // Another granted field is its own read, on either member.
    assert!(b.read(Some(&token), &read_body("account")).await.is_ok());

    let rows = sqlx::query(
        "SELECT action, target_resource, after_state FROM admin_audit_log \
         WHERE action LIKE 'vault.machine_value_%' ORDER BY created_at, id",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    let actions: Vec<String> = rows.iter().map(|r| r.get("action")).collect();
    assert_eq!(
        actions,
        vec![
            "vault.machine_value_read",
            "vault.machine_value_refused",
            "vault.machine_value_read"
        ]
    );
    let read: Value = rows[0].get("after_state");
    assert_eq!(read["version"], 2);
    assert_eq!(read["src_fp"], "cd".repeat(32));
    assert_eq!(read["outcome"], "read");
    let refused: Value = rows[1].get("after_state");
    assert_eq!(refused["outcome"], "already_read");
    for row in &rows {
        let state: Value = row.get("after_state");
        assert!(
            !state.to_string().contains(VALUE),
            "the value is never audited"
        );
    }
    db.remove().await;
}

#[tokio::test]
async fn the_sweep_deletes_only_expired_read_rows() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = PostgresMachineTokenReadStore::new(db.pool.clone());
    let now = chrono::Utc::now();
    assert!(store
        .claim("old", "a", "f", now - chrono::Duration::seconds(1))
        .await
        .unwrap());
    assert!(store
        .claim("live", "a", "f", now + chrono::Duration::seconds(300))
        .await
        .unwrap());
    assert!(!store
        .claim("live", "a", "f", now + chrono::Duration::seconds(300))
        .await
        .unwrap());
    assert_eq!(store.delete_expired(now).await.unwrap(), 1);
    let left: Vec<String> = sqlx::query("SELECT token_jti FROM machine_token_reads")
        .fetch_all(&db.pool)
        .await
        .unwrap()
        .iter()
        .map(|r| r.get("token_jti"))
        .collect();
    assert_eq!(left, vec!["live"]);
    db.remove().await;
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The machine read against an in-memory registry, guard and audit log, a
//! Transit stand-in and a KV store that keeps versions.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use base64::Engine;
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::*;
use crate::application::cluster::NodeTokenIssuer;
use crate::domain::machine_read::InMemoryMachineTokenReadStore;
use crate::domain::secrets::{DomainDynamicSecret, SensitiveString, VersionedSecret};
use crate::domain::shared_kernel::TenantId;
use crate::domain::workload_identity::{
    tenant_audience, Binding, BindingSpec, InMemoryWorkloadIdentityRepository, Issuer, IssuerKind,
    IssuerSpec, RegistryStatus, WorkloadIdentityRepository, GITHUB_ACTIONS_ISSUER,
};
use crate::domain::workload_identity_exchange::{
    machine_subject, InMemoryWorkloadAuditLog, MachineTokenBinding, MACHINE_TOKEN_AUDIENCE,
    MACHINE_TOKEN_TRANSIT_KEY, MACHINE_TOKEN_TYP,
};
use crate::infrastructure::secrets_manager::TestSecretStore;

const ORIGIN: &str = "https://api.test.example";
const TENANT: &str = "t-465fa94f-36a6-464b-b82d-88f2bc07b03e";
/// The fixture secret's value: it must appear in no log line and no row.
const VALUE: &str = "cf-api-token-4be1d0a9e7c3";

fn tenant() -> TenantId {
    TenantId::new(TENANT).unwrap()
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// A Transit stand-in signing with a keyed digest under key version 1, over
/// an in-memory KV store that keeps versions. `down` makes every KV read
/// fail as an unreachable vault does.
#[derive(Default)]
struct FakeVault {
    kv: TestSecretStore,
    down: AtomicBool,
}

impl FakeVault {
    fn mac(key: &str, data: &[u8]) -> Vec<u8> {
        Sha256::new()
            .chain_update(key.as_bytes())
            .chain_update(data)
            .finalize()
            .to_vec()
    }
}

#[async_trait]
impl SecretStore for FakeVault {
    async fn read(
        &self,
        engine: &str,
        path: &str,
    ) -> Result<HashMap<String, SensitiveString>, SecretsError> {
        self.kv.read(engine, path).await
    }
    async fn write(
        &self,
        engine: &str,
        path: &str,
        secret: HashMap<String, SensitiveString>,
    ) -> Result<(), SecretsError> {
        self.kv.write(engine, path, secret).await
    }
    async fn read_versioned(
        &self,
        engine: &str,
        path: &str,
    ) -> Result<VersionedSecret, SecretsError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(SecretsError::ConnectionError("connection refused".into()));
        }
        self.kv.read_versioned(engine, path).await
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
        Ok(format!(
            "vault:v1:{}",
            base64::engine::general_purpose::STANDARD.encode(Self::mac(key, data))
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

struct Fixture {
    service: MachineReadService,
    registry: Arc<InMemoryWorkloadIdentityRepository>,
    audit: Arc<InMemoryWorkloadAuditLog>,
    vault: Arc<FakeVault>,
    issuer: Issuer,
    binding: Binding,
}

fn deploy_spec() -> BindingSpec {
    serde_json::from_value(json!({
        "name": "deploy",
        "claim_matches": { "repository_id": "123", "repository_owner_id": "456",
                           "ref": "refs/heads/main" },
        "profile": Uuid::new_v4(),
        "security_context": "zaru-pro",
        "vault_paths": ["deploy/cloudflare#token", "deploy/cloudflare#account",
                        "deploy/missing#token"],
    }))
    .unwrap()
}

async fn fixture() -> Fixture {
    let registry = Arc::new(InMemoryWorkloadIdentityRepository::new());
    let issuer = registry
        .put_issuer(
            &tenant(),
            &IssuerSpec {
                name: "github".into(),
                issuer: GITHUB_ACTIONS_ISSUER.into(),
                jwks_url: format!("{GITHUB_ACTIONS_ISSUER}/.well-known/jwks"),
                kind: IssuerKind::Github,
                audience: tenant_audience(ORIGIN, &tenant()),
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
    let binding = registry
        .put_binding(&tenant(), issuer.id, &deploy_spec(), "owner")
        .await
        .unwrap()
        .after
        .unwrap();

    let vault = Arc::new(FakeVault::default());
    let at = SecretStoreKind::Workspace
        .location(&tenant(), "deploy/cloudflare")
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

    let audit = Arc::new(InMemoryWorkloadAuditLog::new());
    let verifier = MachineTokenVerifier::new(vault.clone(), ORIGIN.to_string(), registry.clone());
    let service = MachineReadService::new(
        Arc::new(verifier),
        Arc::new(InMemoryMachineTokenReadStore::new()),
        audit.clone(),
        vault.clone(),
        Arc::new(MachineCallLimits::new()),
    );
    Fixture {
        service,
        registry,
        audit,
        vault,
        issuer,
        binding,
    }
}

fn claims(f: &Fixture) -> MachineTokenClaims {
    MachineTokenClaims {
        iss: ORIGIN.into(),
        aud: MACHINE_TOKEN_AUDIENCE.into(),
        sub: machine_subject(&tenant(), f.issuer.id),
        tenant_id: TENANT.into(),
        binding: MachineTokenBinding {
            id: f.binding.id,
            revision: f.binding.revision,
        },
        jti: Uuid::new_v4().to_string(),
        iat: now(),
        exp: now() + 300,
        src: json!({ "iss": GITHUB_ACTIONS_ISSUER, "sub": "repo:acme/app:ref:refs/heads/main",
                     "repository": "acme/app", "sha": "0123abcd" }),
        src_fp: "ab".repeat(32),
    }
}

async fn mint_as(f: &Fixture, typ: &'static str, claims: &MachineTokenClaims) -> String {
    NodeTokenIssuer::new(f.vault.clone(), MACHINE_TOKEN_TRANSIT_KEY.into())
        .with_typ(typ)
        .issue(claims)
        .await
        .unwrap()
}

async fn mint(f: &Fixture) -> String {
    mint_as(f, MACHINE_TOKEN_TYP, &claims(f)).await
}

fn body(path: &str, field: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({ "path": path, "field": field })).unwrap()
}

async fn read(
    f: &Fixture,
    token: &str,
    path: &str,
    field: &str,
) -> Result<MachineReadAnswer, MachineReadRefusal> {
    f.service.read(Some(token), &body(path, field)).await
}

/// `(status, reason)` of a refusal, or `(200, "read")`.
fn outcome(r: &Result<MachineReadAnswer, MachineReadRefusal>) -> (u16, &'static str) {
    match r {
        Ok(_) => (200, "read"),
        Err(e) => (e.reason.status(), e.reason.code()),
    }
}

#[tokio::test]
async fn a_granted_read_answers_once_and_a_second_is_already_read() {
    let f = fixture().await;
    let token = mint(&f).await;

    let answer = read(&f, &token, "deploy/cloudflare", "token")
        .await
        .expect("the granted read");
    assert_eq!(
        answer.body(),
        json!({ "path": "deploy/cloudflare", "field": "token", "version": 2, "value": VALUE })
    );

    let again = read(&f, &token, "deploy/cloudflare", "token").await;
    assert_eq!(outcome(&again), (409, "already_read"));
    assert_eq!(
        again.unwrap_err().description,
        "This token has already read deploy/cloudflare#token. Exchange a fresh token."
    );
    // Another granted field of the same path is its own read.
    assert_eq!(
        outcome(&read(&f, &token, "deploy/cloudflare", "account").await),
        (200, "read")
    );
    // A fresh token reads it again.
    assert_eq!(
        outcome(&read(&f, &mint(&f).await, "deploy/cloudflare", "token").await),
        (200, "read")
    );

    let rows = f.audit.rows();
    assert_eq!(rows[0].action, WorkloadAuditAction::MachineValueRead);
    assert_eq!(rows[0].actor_id, machine_subject(&tenant(), f.issuer.id));
    assert_eq!(rows[0].target_resource, binding_target(f.binding.id));
    let state = &rows[0].after_state;
    assert_eq!(state["path"], "deploy/cloudflare");
    assert_eq!(state["field"], "token");
    assert_eq!(state["version"], 2);
    assert_eq!(state["src_fp"], "ab".repeat(32));
    assert_eq!(state["src"]["sha"], "0123abcd");
    assert_eq!(state["binding"]["revision"], f.binding.revision);
    assert_eq!(state["outcome"], "read");
    assert_eq!(rows[1].action, WorkloadAuditAction::MachineValueRefused);
    assert_eq!(rows[1].after_state["outcome"], "already_read");
    assert_eq!(rows[1].after_state["token_jti"], state["token_jti"]);
}

#[tokio::test]
async fn an_ungranted_path_or_field_is_refused_403() {
    let f = fixture().await;
    let token = mint(&f).await;
    let other_path = read(&f, &token, "deploy/aws", "token").await;
    assert_eq!(outcome(&other_path), (403, "path_not_granted"));
    assert_eq!(
        other_path.unwrap_err().description,
        "This identity may not read deploy/aws#token."
    );
    // The path is granted, this field is not.
    let other_field = read(&f, &token, "deploy/cloudflare", "password").await;
    assert_eq!(outcome(&other_field), (403, "path_not_granted"));
    // A path the store spells differently is not the granted one.
    for (path, field) in [
        ("./deploy/cloudflare", "token"),
        ("deploy//cloudflare", "token"),
        ("/deploy/cloudflare", "token"),
        ("deploy/cloudflare/../cloudflare", "token"),
    ] {
        assert_eq!(
            outcome(&read(&f, &token, path, field).await),
            (403, "path_not_granted"),
            "{path}#{field}"
        );
    }
    let rows = f.audit.rows();
    assert!(rows
        .iter()
        .all(|r| r.action == WorkloadAuditAction::MachineValueRefused
            && r.after_state["outcome"] == "path_not_granted"));
}

#[tokio::test]
async fn a_missing_secret_is_told_apart_only_after_the_grant() {
    let f = fixture().await;
    let token = mint(&f).await;
    // Not granted, and not stored either: the grant answers first.
    assert_eq!(
        outcome(&read(&f, &token, "deploy/nowhere", "token").await),
        (403, "path_not_granted")
    );
    // Granted, and not stored.
    let missing = read(&f, &token, "deploy/missing", "token").await;
    assert_eq!(outcome(&missing), (404, "secret_not_found"));
    assert_eq!(
        missing.unwrap_err().description,
        "No secret is stored at deploy/missing#token."
    );
}

#[tokio::test]
async fn a_withdrawn_or_revised_binding_is_refused_403() {
    let f = fixture().await;
    let token = mint(&f).await;
    // Revised: any put moves the revision on.
    let mut narrower = deploy_spec();
    narrower
        .vault_paths
        .retain(|p| p != "deploy/cloudflare#account");
    f.registry
        .put_binding(&tenant(), f.issuer.id, &narrower, "owner")
        .await
        .unwrap();
    let revised = read(&f, &token, "deploy/cloudflare", "token").await;
    assert_eq!(outcome(&revised), (403, "binding_withdrawn"));

    // Deactivated, then deleted: a token of the current revision, likewise.
    let current = f
        .registry
        .find_binding_by_id(&tenant(), f.binding.id)
        .await
        .unwrap()
        .unwrap();
    let mut inactive = narrower.clone();
    inactive.status = RegistryStatus::Disabled;
    f.registry
        .put_binding(&tenant(), f.issuer.id, &inactive, "owner")
        .await
        .unwrap();
    let token_of_current = mint_as(
        &f,
        MACHINE_TOKEN_TYP,
        &MachineTokenClaims {
            binding: MachineTokenBinding {
                id: current.id,
                revision: current.revision + 1,
            },
            ..claims(&f)
        },
    )
    .await;
    assert_eq!(
        outcome(&read(&f, &token_of_current, "deploy/cloudflare", "token").await),
        (403, "binding_withdrawn")
    );
    f.registry
        .delete_binding(&tenant(), f.issuer.id, "deploy", "owner")
        .await
        .unwrap();
    assert_eq!(
        outcome(&read(&f, &mint(&f).await, "deploy/cloudflare", "token").await),
        (403, "binding_withdrawn")
    );

    let rows = f.audit.rows();
    assert_eq!(rows.len(), 3);
    assert!(rows
        .iter()
        .all(|r| r.after_state["outcome"] == "binding_withdrawn"));
}

#[tokio::test]
async fn an_invalid_token_is_refused_401_and_not_audited() {
    let f = fixture().await;
    let good = claims(&f);
    let forged = {
        let token = mint(&f).await;
        let other = mint_as(
            &f,
            MACHINE_TOKEN_TYP,
            &MachineTokenClaims {
                jti: "other".into(),
                ..good.clone()
            },
        )
        .await;
        let mut parts: Vec<&str> = token.split('.').collect();
        parts[2] = other.split('.').nth(2).unwrap();
        parts.join(".")
    };
    let cases: Vec<(&str, Option<String>)> = vec![
        ("no token", None),
        ("not a JWT", Some("not-a-jwt".into())),
        (
            "expired",
            Some(
                mint_as(
                    &f,
                    MACHINE_TOKEN_TYP,
                    &MachineTokenClaims {
                        exp: now() - 1,
                        ..good.clone()
                    },
                )
                .await,
            ),
        ),
        ("typ", Some(mint_as(&f, "JWT", &good).await)),
        (
            "aud",
            Some(
                mint_as(
                    &f,
                    MACHINE_TOKEN_TYP,
                    &MachineTokenClaims {
                        aud: "aegis-orchestrator".into(),
                        ..good.clone()
                    },
                )
                .await,
            ),
        ),
        ("signature", Some(forged)),
    ];
    for (case, token) in cases {
        let r = f
            .service
            .read(token.as_deref(), &body("deploy/cloudflare", "token"))
            .await;
        assert_eq!(outcome(&r), (401, "machine_token_invalid"), "{case}");
    }
    assert!(f.audit.rows().is_empty(), "no tenant is known to audit to");
}

#[tokio::test]
async fn a_failed_audit_write_answers_503_and_no_value() {
    let f = fixture().await;
    f.audit.fail_writes(true);
    let token = mint(&f).await;
    let r = read(&f, &token, "deploy/cloudflare", "token").await;
    assert_eq!(outcome(&r), (503, "vault_unavailable"));
    // A refusal that cannot be audited is unavailable too.
    assert_eq!(
        outcome(&read(&f, &token, "deploy/aws", "token").await),
        (503, "vault_unavailable")
    );
}

#[tokio::test]
async fn an_unreachable_vault_answers_503() {
    let f = fixture().await;
    f.vault.down.store(true, Ordering::SeqCst);
    let r = read(&f, &mint(&f).await, "deploy/cloudflare", "token").await;
    assert_eq!(outcome(&r), (503, "vault_unavailable"));
    assert_eq!(
        f.audit.rows()[0].after_state["outcome"],
        "vault_unavailable"
    );
}

#[tokio::test]
async fn a_token_makes_thirty_calls_a_minute() {
    let f = fixture().await;
    let token = mint(&f).await;
    for i in 0..30 {
        assert_eq!(
            outcome(&read(&f, &token, "deploy/aws", "token").await),
            (403, "path_not_granted"),
            "call {i}"
        );
    }
    assert_eq!(
        outcome(&read(&f, &token, "deploy/cloudflare", "token").await),
        (429, "rate_limited")
    );
}

#[test]
fn the_value_reaches_no_log_line_and_no_audit_row() {
    let ((answered, rows), logs) = crate::presentation::test_log_capture::capture_logs(async {
        let f = fixture().await;
        let token = mint(&f).await;
        let answered = read(&f, &token, "deploy/cloudflare", "token")
            .await
            .unwrap();
        let _ = read(&f, &token, "deploy/cloudflare", "token").await;
        f.audit.fail_writes(true);
        let _ = read(&f, &mint(&f).await, "deploy/cloudflare", "token").await;
        (answered, f.audit.rows())
    });
    assert_eq!(answered.value.expose(), VALUE, "the read itself answered");
    assert!(
        logs.contains("no value is answered"),
        "the failed audit write was logged: {logs}"
    );
    assert!(!logs.contains(VALUE), "the value was logged: {logs}");
    assert!(
        !format!("{answered:?}").contains(VALUE),
        "Debug prints the value"
    );
    assert_eq!(rows.len(), 2);
    for row in rows {
        let text = format!("{row:?} {}", row.after_state);
        assert!(
            !text.contains(VALUE),
            "the value is in an audit row: {text}"
        );
        assert!(
            !text.contains(&crate::application::secret_write_service::fingerprint(
                VALUE
            )),
            "a function of the value is in an audit row"
        );
    }
}

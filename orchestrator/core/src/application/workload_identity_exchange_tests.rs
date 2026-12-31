// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The token exchange against fake issuers serving RS256 and ES256 keys,
//! and the machine token it issues (AEGIS ADR-164 W3, W5, W8, W10).

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use jsonwebtoken::{EncodingKey, Header};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::*;
use crate::domain::secrets::{DomainDynamicSecret, SecretsError, SensitiveString};
use crate::domain::workload_identity::{
    tenant_audience, BindingSpec, InMemoryWorkloadIdentityRepository, IssuerKind, IssuerSpec,
    GITHUB_ACTIONS_ISSUER, GITLAB_ISSUER,
};
use crate::domain::workload_identity_exchange::{
    InMemorySubjectJtiStore, InMemoryWorkloadAuditLog, GRANT_TYPE_TOKEN_EXCHANGE, TOKEN_TYPE_JWT,
};
use crate::infrastructure::workload_identity_jwks::{JwksFetchError, JwksSource};

const ORIGIN: &str = "https://api.test.example";
const TENANT: &str = "t-465fa94f-36a6-464b-b82d-88f2bc07b03e";
const OTHER_TENANT: &str = "t-00000000-0000-4000-8000-000000000001";
const FORGE: &str = "https://carbonforge.dev";
/// Where the deployment's own people sign in.
const PEOPLE_ISSUER: &str = "https://auth.example.test/realms/people";
const GH_JWKS: &str = "https://token.actions.githubusercontent.com/.well-known/jwks";
const FORGE_JWKS: &str = "https://carbonforge.dev/.well-known/jwks.json";
const GITLAB_JWKS: &str = "https://gitlab.com/oauth/discovery/keys";
const GITLAB_SUB: &str = "project_path:example/app:ref_type:branch:ref:main";
const CARBON_SUB: &str = "carbon-forge:instance:11111111-1111-1111-1111-111111111111:workspace:22222222-2222-2222-2222-222222222222:tree:33333333-3333-3333-3333-333333333333:lane:trunk:pipeline:docs";
const CLIENT: &str = "198.51.100.7";

pub(crate) const RSA_PEM: &str = "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEAmWtpvUNARl+B9DenjbtDMcwfwkX4k7xYgkbLBJ7ON2VUPEfx\nHfOe50KqxX6AJzvHIaEWyOPM/J4YYIzO12nNzjKRElPSp5PDDigKYJePhxPl1bQn\nrY2A/L1GaVWx2rDjZqtldjJiuOI6CdsDT+GF+Twd1O4H2OMhYk6iATQqGzJQxKnd\nHEMdQqFa2NhDpuyEl9xhcUUVUboQR0+a8hfdoNTqhedK2ImTQ0JDFwt5e1c/XCLT\nj5PWfKJeHxqBYrt2hPgo8fjE0S6BX2fCOqUQ//4kPyI0ik5AZAOZ0o2RSEZn0Gei\nW3HiUl0kIMDuIMD12AMjzN5ePcHcl39zq96syQIDAQABAoIBAAEnNkNJUYPRDSzj\n6N6BEZeAp5WrVdIEhQLiR0dJXqhJ/4qD+CkWzpr2J0Lv6qmXIqYaLub+UzqqJBgp\nFdGIsFyK9T6egbTnilWcitSEXqM0zMdltix03/PQE4y+5bo/FkAvT3EEe5Kx4o8/\n64SDhqjwM3e/eRGRAJQVzOuiAIB5oy2JdDxa0JZXHU8ilKahu2GjpBAGajLD5T17\nZjHKsIfLJAQSqfxfCMnBIhqLVlUuWDoEIoBKv6bGHC7D6ElxvZRpb9JFuuigs/l5\n8rg+R7bv+7Uz9P0FVyyLFRt5puQJa1SuwgHhfK0KDnssWbeJhVXvmeSa3Z2cl0Wp\nbWT/XgECgYEA0iCyFhn3hnLlXBJHZGlTm/6qJpcSX9fIoLKMm1/GEXHJqSqyhWdE\nC7vJOkySHbNQ36sxxI+P2DteaEZMMwimzNFmw7Em1g334eTmXAhr/1qrFWzjysTN\nJWlsDfh7uDg/RO52P0kK723uvIrh82lf5Dva3wt99TH/R3TzLKXNbEsCgYEAuul/\nbE4glHKI9v4OZowrhBMnNCjpHMzS0aMLKpsu07ZVPn1HKnqxtt4IioiHQ9O0UcV6\nbXSYLhf42VxJYZ4xQ7uDGeB0Z84Pkd+d1S7ughV7QgweaIHmfAQAg+iSolOlcvyz\nM58zShVXiSaqzNp75Ai1tjkbuo/HWgLwvIDydrsCgYEAkwQXNYlzepkWykVrt+BN\nhD44lAls7KvQDkb+Q5NNxFTFkFt0TgwDOuZnEygRr0APnH5tsqXzMYnQMsrEc4xh\nD7qO2OowTuG1BlKdrdSioyWvv6zQ78Sj98H7vQaWoTyRX8wr5XlYck6LE1VkY2bd\nlZUfPKEQvqX9guRbY2iaAmMCgYA5Ptpv6V3BGXMpcpYmgjexs8wGBaGf2HuZCT6a\nRf0JioaBJQ1uzTUwtMAY7ce/1k8b3EeqzlLtixoEOGehJjogbIWynzQHtuy92KcW\na9FQthOSHvQRPffBc9hUjh6a6NN7bDnWTaP/xJmSv+z/4MqhBKnirYr4kKCVyODC\nWxvnkQKBgQDAL4bBoWRBtJJHLmMMgweY421W497kl4BvAiur36WT99fknp5ktqRU\nPxTp4+a+lU1gc393kfJvUeIVYX1vJs0tS+YkNVpCrC5hBmVaemd5Vav1q13+/sZ/\ncpc0iRy0EDCDXsAbf/guJdqShW1x1cB1moHFiM+8FsM80SsAZavjnQ==\n-----END RSA PRIVATE KEY-----";
pub(crate) const RSA_N: &str = "mWtpvUNARl-B9DenjbtDMcwfwkX4k7xYgkbLBJ7ON2VUPEfxHfOe50KqxX6AJzvHIaEWyOPM_J4YYIzO12nNzjKRElPSp5PDDigKYJePhxPl1bQnrY2A_L1GaVWx2rDjZqtldjJiuOI6CdsDT-GF-Twd1O4H2OMhYk6iATQqGzJQxKndHEMdQqFa2NhDpuyEl9xhcUUVUboQR0-a8hfdoNTqhedK2ImTQ0JDFwt5e1c_XCLTj5PWfKJeHxqBYrt2hPgo8fjE0S6BX2fCOqUQ__4kPyI0ik5AZAOZ0o2RSEZn0GeiW3HiUl0kIMDuIMD12AMjzN5ePcHcl39zq96syQ";

/// A JWKS per URL, each fetch counted; a URL with none fails.
#[derive(Default)]
pub(crate) struct FakeIssuers {
    pub(crate) docs: parking_lot::Mutex<HashMap<String, Value>>,
    fetches: AtomicUsize,
}

#[async_trait]
impl JwksSource for FakeIssuers {
    async fn fetch(&self, url: &str) -> Result<Vec<u8>, JwksFetchError> {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        self.docs
            .lock()
            .get(url)
            .map(|d| serde_json::to_vec(d).unwrap())
            .ok_or(JwksFetchError::Status(503))
    }
}

/// A Transit stand-in: signs with a keyed digest under key version 1.
pub(crate) struct FakeTransit;

impl FakeTransit {
    fn mac(key: &str, data: &[u8]) -> Vec<u8> {
        Sha256::new()
            .chain_update(key.as_bytes())
            .chain_update(data)
            .finalize()
            .to_vec()
    }
}

#[async_trait]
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
    service: TokenExchangeService,
    verifier: MachineTokenVerifier,
    registry: Arc<InMemoryWorkloadIdentityRepository>,
    issuers: Arc<FakeIssuers>,
    audit: Arc<InMemoryWorkloadAuditLog>,
    gh: Issuer,
    forge: Issuer,
    gitlab: Issuer,
    ec_pem: String,
}

fn tenant() -> TenantId {
    TenantId::new(TENANT).unwrap()
}

pub(crate) fn rsa_jwk(kid: &str) -> Value {
    json!({ "kty": "RSA", "kid": kid, "alg": "RS256", "use": "sig", "n": RSA_N, "e": "AQAB" })
}

fn binding_spec(name: &str, claims: Value) -> BindingSpec {
    serde_json::from_value(json!({
        "name": name,
        "claim_matches": claims,
        "profile": Uuid::new_v4(),
        "security_context": "zaru-pro",
        "vault_paths": ["deploy/cloudflare#token"],
    }))
    .unwrap()
}

async fn fixture() -> Fixture {
    let registry = Arc::new(InMemoryWorkloadIdentityRepository::new());
    let audience = tenant_audience(ORIGIN, &tenant());
    let gh = registry
        .put_issuer(
            &tenant(),
            &IssuerSpec {
                name: "github".into(),
                issuer: GITHUB_ACTIONS_ISSUER.into(),
                jwks_url: GH_JWKS.into(),
                kind: IssuerKind::Github,
                audience: audience.clone(),
                algorithms: vec!["RS256".into()],
                max_token_lifetime_seconds: 3600,
                run_url_template: Some(
                    "https://github.com/{repository}/actions/runs/{run_id}".into(),
                ),
                status: RegistryStatus::Active,
            },
            "owner",
        )
        .await
        .unwrap()
        .after
        .unwrap();
    let forge = registry
        .put_issuer(
            &tenant(),
            &IssuerSpec {
                name: "carbon-forge".into(),
                issuer: FORGE.into(),
                jwks_url: FORGE_JWKS.into(),
                kind: IssuerKind::Generic,
                audience: audience.clone(),
                algorithms: vec!["ES256".into()],
                max_token_lifetime_seconds: 120,
                run_url_template: None,
                status: RegistryStatus::Active,
            },
            "owner",
        )
        .await
        .unwrap()
        .after
        .unwrap();
    let gitlab = registry
        .put_issuer(
            &tenant(),
            &IssuerSpec {
                name: "gitlab".into(),
                issuer: GITLAB_ISSUER.into(),
                jwks_url: GITLAB_JWKS.into(),
                kind: IssuerKind::Generic,
                audience,
                algorithms: vec!["RS256".into()],
                max_token_lifetime_seconds: 300,
                run_url_template: Some(
                    "https://gitlab.com/{project_path}/-/pipelines/{pipeline_id}".into(),
                ),
                status: RegistryStatus::Active,
            },
            "owner",
        )
        .await
        .unwrap()
        .after
        .unwrap();
    registry
        .put_binding(
            &tenant(),
            gh.id,
            &binding_spec(
                "deploy",
                json!({ "repository_id": "123", "repository_owner_id": 456,
                        "ref": "refs/heads/main" }),
            ),
            "owner",
        )
        .await
        .unwrap();
    registry
        .put_binding(
            &tenant(),
            forge.id,
            &binding_spec("archive", json!({ "sub": CARBON_SUB })),
            "owner",
        )
        .await
        .unwrap();
    registry
        .put_binding(
            &tenant(),
            gitlab.id,
            &binding_spec("gitlab-ci", json!({ "sub": GITLAB_SUB })),
            "owner",
        )
        .await
        .unwrap();

    let ec = rcgen::KeyPair::generate().expect("a P-256 key");
    let raw = ec.public_key_raw();
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let ec_jwk = json!({
        "kty": "EC", "crv": "P-256", "kid": "forge-1", "alg": "ES256", "use": "sig",
        "x": b64.encode(&raw[1..33]), "y": b64.encode(&raw[33..65]),
    });
    let issuers = Arc::new(FakeIssuers::default());
    issuers
        .docs
        .lock()
        .insert(GH_JWKS.into(), json!({ "keys": [rsa_jwk("gh-1")] }));
    issuers
        .docs
        .lock()
        .insert(FORGE_JWKS.into(), json!({ "keys": [ec_jwk] }));
    issuers
        .docs
        .lock()
        .insert(GITLAB_JWKS.into(), json!({ "keys": [rsa_jwk("gl-1")] }));

    let audit = Arc::new(InMemoryWorkloadAuditLog::new());
    let transit: Arc<dyn SecretStore> = Arc::new(FakeTransit);
    let service = TokenExchangeService::new(
        registry.clone(),
        Arc::new(IssuerKeyCache::new(issuers.clone())),
        Arc::new(InMemorySubjectJtiStore::new()),
        audit.clone(),
        transit.clone(),
        ORIGIN.to_string(),
        Arc::new(ExchangeRateLimits::new()),
    )
    .with_people_issuers(vec![PEOPLE_ISSUER.to_string()]);
    let verifier = MachineTokenVerifier::new(transit, ORIGIN.to_string(), registry.clone());
    Fixture {
        service,
        verifier,
        registry,
        issuers,
        audit,
        gh,
        forge,
        gitlab,
        ec_pem: ec.serialize_pem(),
    }
}

fn now() -> i64 {
    Utc::now().timestamp()
}

fn github_claims() -> Value {
    json!({
        "iss": GITHUB_ACTIONS_ISSUER,
        "aud": tenant_audience(ORIGIN, &tenant()),
        "sub": "repo:acme/app:ref:refs/heads/main",
        "repository": "acme/app",
        "repository_id": "123",
        "repository_owner": "acme",
        "repository_owner_id": "456",
        "ref": "refs/heads/main",
        "environment": "prod",
        "workflow_ref": "acme/app/.github/workflows/deploy.yml@refs/heads/main",
        "sha": "0123456789abcdef0123456789abcdef01234567",
        "run_id": "987",
        "event_name": "push",
        "iat": now(),
        "nbf": now(),
        "exp": now() + 300,
        "jti": Uuid::new_v4().to_string(),
    })
}

fn gitlab_claims() -> Value {
    json!({
        "iss": GITLAB_ISSUER,
        "aud": tenant_audience(ORIGIN, &tenant()),
        "sub": GITLAB_SUB,
        "project_path": "example/app",
        "ref": "main",
        "ref_type": "branch",
        "sha": "0123456789abcdef0123456789abcdef01234567",
        "pipeline_id": "42",
        "iat": now(),
        "nbf": now(),
        "exp": now() + 300,
        "jti": Uuid::new_v4().to_string(),
    })
}

fn forge_claims() -> Value {
    json!({
        "iss": FORGE,
        "aud": tenant_audience(ORIGIN, &tenant()),
        "sub": CARBON_SUB,
        "instance_id": "11111111-1111-1111-1111-111111111111",
        "workspace_id": "22222222-2222-2222-2222-222222222222",
        "tree_id": "33333333-3333-3333-3333-333333333333",
        "lane": "trunk",
        "job_kind": "pipeline_run",
        "iat": now(),
        "nbf": now(),
        "exp": now() + 120,
        "jti": Uuid::new_v4().to_string(),
    })
}

fn rs256(kid: Option<&str>, claims: &Value) -> String {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = kid.map(str::to_string);
    jsonwebtoken::encode(
        &header,
        claims,
        &EncodingKey::from_rsa_pem(RSA_PEM.as_bytes()).unwrap(),
    )
    .unwrap()
}

fn es256(f: &Fixture, claims: &Value) -> String {
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some("forge-1".into());
    jsonwebtoken::encode(
        &header,
        claims,
        &EncodingKey::from_ec_pem(f.ec_pem.as_bytes()).unwrap(),
    )
    .unwrap()
}

/// A token with a hand-written header and no valid signature.
fn unsigned(header: Value, claims: &Value) -> String {
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    format!(
        "{}.{}.{}",
        b64.encode(serde_json::to_vec(&header).unwrap()),
        b64.encode(serde_json::to_vec(claims).unwrap()),
        b64.encode(b"not-a-signature")
    )
}

fn form_for(token: &str, audience: &str, scope: Option<&str>) -> Vec<u8> {
    let mut s = url::form_urlencoded::Serializer::new(String::new());
    s.append_pair("grant_type", GRANT_TYPE_TOKEN_EXCHANGE)
        .append_pair("subject_token", token)
        .append_pair("subject_token_type", TOKEN_TYPE_JWT)
        .append_pair("audience", audience);
    if let Some(scope) = scope {
        s.append_pair("scope", scope);
    }
    s.finish().into_bytes()
}

const FORM: Option<&str> = Some("application/x-www-form-urlencoded");

async fn exchange(f: &Fixture, token: &str) -> Result<ExchangeGrant, ExchangeRefusal> {
    exchange_from(f, token, None, CLIENT).await
}

async fn exchange_from(
    f: &Fixture,
    token: &str,
    scope: Option<&str>,
    client: &str,
) -> Result<ExchangeGrant, ExchangeRefusal> {
    f.service
        .exchange(
            FORM,
            &form_for(token, TENANT, scope),
            client.parse().unwrap(),
        )
        .await
}

fn code(r: &Result<ExchangeGrant, ExchangeRefusal>) -> &'static str {
    match r {
        Ok(_) => "issued",
        Err(e) => e.reason.code(),
    }
}

fn with(mut claims: Value, set: Value) -> Value {
    for (k, v) in set.as_object().unwrap() {
        if v.is_null() {
            claims.as_object_mut().unwrap().remove(k);
        } else {
            claims[k] = v.clone();
        }
    }
    claims
}

fn decode_segment(token: &str, i: usize) -> Value {
    let seg = token.split('.').nth(i).unwrap();
    serde_json::from_slice(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(seg)
            .unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn a_github_rs256_token_is_exchanged_for_a_machine_token_of_its_binding() {
    let f = fixture().await;
    let token = rs256(Some("gh-1"), &github_claims());
    let grant = exchange(&f, &token).await.expect("exchanged");
    assert_eq!(grant.expires_in, 300);
    assert_eq!(grant.scope, "binding:deploy");
    assert_eq!(grant.body()["issued_token_type"], TOKEN_TYPE_ACCESS_TOKEN);
    assert_eq!(grant.body()["token_type"], "Bearer");

    let header = decode_segment(grant.access_token.expose(), 0);
    assert_eq!(header["typ"], MACHINE_TOKEN_TYP);
    assert_eq!(header["alg"], "RS256");
    assert_eq!(header["kid"], "v1");
    let claims = decode_segment(grant.access_token.expose(), 1);
    assert_eq!(claims["iss"], ORIGIN);
    assert_eq!(claims["aud"], MACHINE_TOKEN_AUDIENCE);
    assert_eq!(claims["sub"], format!("wi:{TENANT}:{}", f.gh.id));
    assert_eq!(claims["tenant_id"], TENANT);
    assert_eq!(claims["binding"]["revision"], 1);
    assert_eq!(
        claims["exp"].as_i64().unwrap() - claims["iat"].as_i64().unwrap(),
        300
    );
    assert_eq!(claims["src"]["repository_id"], "123");
    assert_eq!(claims["src"]["repository_owner_id"], "456");
    assert_eq!(
        claims["src"]["sha"],
        "0123456789abcdef0123456789abcdef01234567"
    );
    assert_eq!(
        claims["src"]["run_url"],
        "https://github.com/acme/app/actions/runs/987"
    );
    let fp = hex::encode(Sha256::digest(token.as_bytes()));
    assert_eq!(claims["src_fp"], fp);

    let rows = f.audit.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].action, WorkloadAuditAction::TokenExchanged);
    assert_eq!(rows[0].after_state["src_fp"], fp);
    assert_eq!(rows[0].after_state["issued_jti"], claims["jti"]);
    assert_eq!(rows[0].after_state["outcome"], "issued");
    assert!(
        !serde_json::to_string(&rows[0].after_state)
            .unwrap()
            .contains(&token),
        "the presented token is never audited"
    );
}

#[tokio::test]
async fn a_carbon_forge_token_for_a_bound_workspace_is_exchanged() {
    let f = fixture().await;
    let grant = exchange(&f, &es256(&f, &forge_claims()))
        .await
        .expect("exchanged");
    assert_eq!(grant.scope, "binding:archive");
    let claims = decode_segment(grant.access_token.expose(), 1);
    assert_eq!(claims["sub"], format!("wi:{TENANT}:{}", f.forge.id));
    assert_eq!(claims["src"]["sub"], CARBON_SUB);
}

/// aa ITEM-299: the id of the person who started a run is kept only when it
/// was given by the deployment's own sign-in. The same id from another
/// service, or from one the token does not name, is another person's.
#[tokio::test]
async fn a_run_names_its_person_only_by_an_id_of_the_deployments_own_sign_in() {
    let f = fixture().await;
    for (iss, sub, person) in [
        (json!(PEOPLE_ISSUER), json!("person-1"), Some("person-1")),
        (
            json!("https://auth.other.test/realms/people"),
            json!("person-1"),
            None,
        ),
        (Value::Null, json!("person-1"), None),
        (Value::Null, Value::Null, None),
    ] {
        let token = with(
            forge_claims(),
            json!({
                "run_event": "manual",
                "started_as": "person",
                "started_by": "carbon-user",
                "started_by_iss": iss,
                "started_by_sub": sub,
            }),
        );
        let grant = exchange(&f, &es256(&f, &token)).await.expect("exchanged");
        let claims: crate::domain::workload_identity_exchange::MachineTokenClaims =
            serde_json::from_value(decode_segment(grant.access_token.expose(), 1))
                .expect("the machine token's claims");
        let run = crate::domain::workload_identity_exchange::WorkloadInitiator::of_token(
            &claims, f.forge.id,
        );
        let starter = run.starter();
        assert_eq!(starter.person.as_deref(), person, "{iss}");
        assert_eq!(starter.carbon_user.as_deref(), Some("carbon-user"));
        assert_eq!(run.hides_its_person(), person.is_none(), "{iss}");
    }
}

/// GitLab CI is a generic issuer that signs RS256. A token is exchanged
/// only when `sub` is the bound project path, ref type and ref.
#[tokio::test]
async fn a_gitlab_rs256_token_for_a_bound_project_is_exchanged() {
    let f = fixture().await;
    let token = rs256(Some("gl-1"), &gitlab_claims());
    let grant = exchange(&f, &token).await.expect("exchanged");
    assert_eq!(grant.scope, "binding:gitlab-ci");
    let header = decode_segment(grant.access_token.expose(), 0);
    assert_eq!(header["alg"], "RS256");
    let claims = decode_segment(grant.access_token.expose(), 1);
    assert_eq!(claims["sub"], format!("wi:{TENANT}:{}", f.gitlab.id));
    assert_eq!(claims["src"]["sub"], GITLAB_SUB);
    assert_eq!(
        claims["src"]["run_url"],
        "https://gitlab.com/example/app/-/pipelines/42"
    );

    let other_ref = rs256(
        Some("gl-1"),
        &with(
            gitlab_claims(),
            json!({ "sub": "project_path:example/app:ref_type:branch:ref:other" }),
        ),
    );
    assert_refused(
        &exchange(&f, &other_ref).await,
        400,
        "invalid_grant",
        "no_binding_matches",
    );
}

/// Each refusal's status, `error`, `reason` and sentence.
fn assert_refused(
    r: &Result<ExchangeGrant, ExchangeRefusal>,
    status: u16,
    error: &str,
    reason: &str,
) {
    let refusal = r
        .as_ref()
        .err()
        .unwrap_or_else(|| panic!("{reason}: issued"));
    assert_eq!(
        (
            refusal.reason.status(),
            refusal.reason.error(),
            refusal.reason.code()
        ),
        (status, error, reason),
        "{}",
        refusal.description
    );
    let body = refusal.body();
    assert_eq!(body["reason"], reason);
    assert_eq!(body["error"], error);
    // AEGIS ADR-173, X2: a limit and an unavailable part can pass; no other
    // refusal does while the caller changes nothing.
    assert_eq!(body["retryable"], status != 400, "{body}");
    assert!(!body["error_description"].as_str().unwrap().is_empty());
}

#[tokio::test]
async fn each_refusal_of_the_parameters_and_the_issuer_answers_its_code_and_is_not_audited() {
    let f = fixture().await;
    let token = rs256(Some("gh-1"), &github_claims());
    let r = f
        .service
        .exchange(
            Some("application/json"),
            &form_for(&token, TENANT, None),
            CLIENT.parse().unwrap(),
        )
        .await;
    assert_refused(&r, 400, "invalid_request", "exchange_malformed");

    let body = String::from_utf8(form_for(&token, TENANT, None))
        .unwrap()
        .replace("token-type%3Ajwt", "token-type%3Asaml2");
    let r = f
        .service
        .exchange(FORM, body.as_bytes(), CLIENT.parse().unwrap())
        .await;
    assert_refused(&r, 400, "invalid_request", "unsupported_token_type");

    let r = exchange(&f, "not-a-jwt").await;
    assert_refused(&r, 400, "invalid_request", "exchange_malformed");

    let stranger = rs256(
        Some("gh-1"),
        &with(github_claims(), json!({ "iss": "https://other.example" })),
    );
    assert_refused(
        &exchange(&f, &stranger).await,
        400,
        "invalid_grant",
        "issuer_not_trusted",
    );
    let r = f
        .service
        .exchange(
            FORM,
            &form_for(&token, OTHER_TENANT, None),
            CLIENT.parse().unwrap(),
        )
        .await;
    assert_refused(&r, 400, "invalid_grant", "issuer_not_trusted");
    assert_eq!(
        r.unwrap_err().description,
        "This tenant trusts no issuer named by this token."
    );

    assert!(
        f.audit.rows().is_empty(),
        "no tenant is known: nothing audited"
    );
}

#[tokio::test]
async fn each_refusal_of_the_header_and_signature_answers_token_signature_invalid() {
    let f = fixture().await;
    let claims = github_claims();
    let cases = [
        ("no kid", rs256(None, &claims)),
        (
            "alg none",
            unsigned(json!({ "alg": "none", "kid": "gh-1" }), &claims),
        ),
        ("HS256", {
            let mut header = Header::new(Algorithm::HS256);
            header.kid = Some("gh-1".into());
            jsonwebtoken::encode(
                &header,
                &claims,
                &EncodingKey::from_secret(RSA_N.as_bytes()),
            )
            .unwrap()
        }),
        (
            "ES256, which the issuer doesn't name",
            unsigned(json!({ "alg": "ES256", "kid": "gh-1" }), &claims),
        ),
        (
            "a kid the issuer doesn't publish",
            rs256(Some("gh-9"), &claims),
        ),
        ("a forged signature", {
            let good = rs256(Some("gh-1"), &claims);
            let tampered = rs256(
                Some("gh-1"),
                &with(claims.clone(), json!({ "repository_id": "999" })),
            );
            let mut parts: Vec<&str> = good.split('.').collect();
            parts[1] = tampered.split('.').nth(1).unwrap();
            parts.join(".")
        }),
    ];
    for (what, token) in cases {
        let r = exchange(&f, &token).await;
        assert_eq!(code(&r), "token_signature_invalid", "{what}");
        assert_refused(&r, 400, "invalid_grant", "token_signature_invalid");
    }
    // A JWK whose own alg differs from the token's is not used.
    let f = fixture().await;
    f.issuers.docs.lock().insert(
        GH_JWKS.into(),
        json!({ "keys": [with(rsa_jwk("gh-1"), json!({ "alg": "RS512" }))] }),
    );
    let r = exchange(&f, &rs256(Some("gh-1"), &github_claims())).await;
    assert_eq!(
        code(&r),
        "token_signature_invalid",
        "a key whose alg differs"
    );
}

#[tokio::test]
async fn each_refusal_of_the_claims_answers_its_code() {
    let f = fixture().await;
    let base = github_claims;
    let other_aud = tenant_audience(ORIGIN, &TenantId::new(OTHER_TENANT).unwrap());
    let cases: Vec<(Value, &str)> = vec![
        (
            with(base(), json!({ "aud": other_aud })),
            "token_audience_mismatch",
        ),
        (
            with(base(), json!({ "aud": [ "https://github.com/acme" ] })),
            "token_audience_mismatch",
        ),
        (
            with(
                base(),
                json!({ "iat": now() - 600, "nbf": now() - 600, "exp": now() - 61 }),
            ),
            "token_expired",
        ),
        (with(base(), json!({ "exp": null })), "token_expired"),
        (
            with(base(), json!({ "nbf": now() + 120 })),
            "token_not_yet_valid",
        ),
        (
            with(base(), json!({ "iat": now() - 3700 })),
            "token_lifetime_too_long",
        ),
        (
            with(base(), json!({ "iat": null })),
            "token_lifetime_too_long",
        ),
        (with(base(), json!({ "jti": null })), "token_missing_jti"),
    ];
    for (claims, reason) in cases {
        let r = exchange(&f, &rs256(Some("gh-1"), &claims)).await;
        assert_refused(&r, 400, "invalid_grant", reason);
    }
    // Within the 60 s leeway, a token just past its exp is still taken.
    let r = exchange(
        &f,
        &rs256(
            Some("gh-1"),
            &with(base(), json!({ "iat": now() - 400, "exp": now() - 30 })),
        ),
    )
    .await;
    assert_eq!(code(&r), "issued");
    // An array aud naming the issuer's audience among others is accepted.
    let r = exchange(
        &f,
        &rs256(
            Some("gh-1"),
            &with(
                base(),
                json!({ "aud": [ "x", tenant_audience(ORIGIN, &tenant()) ] }),
            ),
        ),
    )
    .await;
    assert_eq!(code(&r), "issued");
    // The generic issuer allows 300 s at most.
    let r = exchange(
        &f,
        &es256(&f, &with(forge_claims(), json!({ "exp": now() + 400 }))),
    )
    .await;
    assert_refused(&r, 400, "invalid_grant", "token_lifetime_too_long");
}

#[tokio::test]
async fn a_token_whose_aud_names_another_tenant_is_refused() {
    let f = fixture().await;
    let other = TenantId::new(OTHER_TENANT).unwrap();
    let token = rs256(
        Some("gh-1"),
        &with(
            github_claims(),
            json!({ "aud": tenant_audience(ORIGIN, &other) }),
        ),
    );
    let r = exchange(&f, &token).await;
    assert_refused(&r, 400, "invalid_grant", "token_audience_mismatch");
    assert_eq!(
        r.unwrap_err().description,
        "The token was not issued for this exchange."
    );
}

#[tokio::test]
async fn a_token_is_exchanged_once() {
    let f = fixture().await;
    let token = rs256(Some("gh-1"), &github_claims());
    assert_eq!(code(&exchange(&f, &token).await), "issued");
    let r = exchange(&f, &token).await;
    assert_refused(&r, 400, "invalid_grant", "token_replayed");
    assert_eq!(
        r.unwrap_err().description,
        "This token has already been exchanged. Request a fresh one."
    );
}

#[tokio::test]
async fn no_matching_binding_is_refused_and_its_closest_unmatched_claim_audited() {
    let f = fixture().await;
    let token = rs256(
        Some("gh-1"),
        &with(github_claims(), json!({ "repository_id": "999" })),
    );
    let r = exchange(&f, &token).await;
    assert_refused(&r, 400, "invalid_grant", "no_binding_matches");
    let rows = f.audit.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].action, WorkloadAuditAction::ExchangeRefused);
    assert_eq!(rows[0].after_state["outcome"], "no_binding_matches");
    assert_eq!(rows[0].after_state["unmatched_claim"], "repository_id");
    assert_eq!(
        rows[0].after_state["src_fp"],
        hex::encode(Sha256::digest(token.as_bytes()))
    );
    assert!(!serde_json::to_string(&rows[0].after_state)
        .unwrap()
        .contains(&token));

    // A numeric claim matches its decimal string; a string "456" in the
    // token matches a binding given 456.
    let r = exchange(
        &f,
        &rs256(
            Some("gh-1"),
            &with(github_claims(), json!({ "repository_id": 123 })),
        ),
    )
    .await;
    assert_eq!(code(&r), "issued");
}

#[tokio::test]
async fn a_pull_request_ref_is_refused_unless_the_binding_allows_it() {
    let f = fixture().await;
    // A binding that matches only on the environment, naming no ref.
    f.registry
        .put_binding(
            &tenant(),
            f.gh.id,
            &binding_spec(
                "prod-env",
                json!({ "repository_id": "123", "repository_owner_id": "456",
                        "environment": "pr-preview" }),
            ),
            "owner",
        )
        .await
        .unwrap();
    let pr = || {
        with(
            github_claims(),
            json!({ "ref": "refs/pull/7/merge", "environment": "pr-preview" }),
        )
    };
    let r = exchange(&f, &rs256(Some("gh-1"), &pr())).await;
    assert_refused(&r, 400, "invalid_grant", "pull_request_ref_refused");
    assert_eq!(
        r.unwrap_err().description,
        "Tokens from pull-request refs are not accepted by this binding."
    );

    let mut allowing = binding_spec(
        "prod-env",
        json!({ "repository_id": "123", "repository_owner_id": "456",
                "environment": "pr-preview" }),
    );
    allowing.allow_pull_request_refs = true;
    f.registry
        .put_binding(&tenant(), f.gh.id, &allowing, "owner")
        .await
        .unwrap();
    assert_eq!(
        code(&exchange(&f, &rs256(Some("gh-1"), &pr())).await),
        "issued"
    );
}

#[tokio::test]
async fn several_matching_bindings_need_a_scope() {
    let f = fixture().await;
    f.registry
        .put_binding(
            &tenant(),
            f.gh.id,
            &binding_spec(
                "prod",
                json!({ "repository_id": "123", "repository_owner_id": "456",
                        "environment": "prod" }),
            ),
            "owner",
        )
        .await
        .unwrap();
    let r = exchange(&f, &rs256(Some("gh-1"), &github_claims())).await;
    assert_refused(&r, 400, "invalid_scope", "binding_ambiguous");
    let r = exchange_from(
        &f,
        &rs256(Some("gh-1"), &github_claims()),
        Some("binding:prod"),
        CLIENT,
    )
    .await;
    assert_eq!(r.expect("scoped").scope, "binding:prod");
    // A scope naming a binding the token doesn't match matches nothing.
    f.registry
        .put_binding(
            &tenant(),
            f.gh.id,
            &binding_spec(
                "other",
                json!({ "repository_id": "777", "repository_owner_id": "456", "ref": "refs/heads/main" }),
            ),
            "owner",
        )
        .await
        .unwrap();
    let r = exchange_from(
        &f,
        &rs256(Some("gh-1"), &github_claims()),
        Some("binding:other"),
        CLIENT,
    )
    .await;
    assert_refused(&r, 400, "invalid_grant", "no_binding_matches");
}

#[tokio::test]
async fn an_inactive_binding_or_issuer_matches_nothing() {
    let f = fixture().await;
    let mut spec = binding_spec(
        "deploy",
        json!({ "repository_id": "123", "repository_owner_id": 456, "ref": "refs/heads/main" }),
    );
    spec.status = RegistryStatus::Disabled;
    f.registry
        .put_binding(&tenant(), f.gh.id, &spec, "owner")
        .await
        .unwrap();
    let r = exchange(&f, &rs256(Some("gh-1"), &github_claims())).await;
    // A disabled binding that matches issues nothing, and says it is disabled.
    assert_refused(&r, 400, "invalid_grant", "binding_disabled");

    let mut issuer = f.forge.spec.clone();
    issuer.status = RegistryStatus::Disabled;
    f.registry
        .put_issuer(&tenant(), &issuer, "owner")
        .await
        .unwrap();
    let r = exchange(&f, &es256(&f, &forge_claims())).await;
    assert_refused(&r, 400, "invalid_grant", "issuer_not_trusted");
}

/// A tenant admin stops a workload's runs by disabling its binding (ADR-164,
/// Update of 2026-12-22): the exchange says so and names the binding, audits
/// it, and spends nothing of the caller address's refusal budget.
#[tokio::test]
async fn a_token_only_a_disabled_binding_matches_is_refused_binding_disabled() {
    let f = fixture().await;
    let mut spec = binding_spec("archive", json!({ "sub": CARBON_SUB }));
    spec.status = RegistryStatus::Disabled;
    f.registry
        .put_binding(&tenant(), f.forge.id, &spec, "owner")
        .await
        .unwrap();

    let r = exchange_from(&f, &es256(&f, &forge_claims()), None, "203.0.113.20").await;
    assert_refused(&r, 400, "invalid_grant", "binding_disabled");
    assert_eq!(
        r.unwrap_err().description,
        "The binding archive that matches this token is disabled. A tenant admin enables it again to resume this workload's runs."
    );
    let rows = f.audit.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].action, WorkloadAuditAction::ExchangeRefused);
    assert_eq!(rows[0].after_state["outcome"], "binding_disabled");
    assert_eq!(rows[0].after_state["binding"]["name"], "archive");
    assert!(rows[0].after_state["issued_jti"].is_null());

    // Nine more from the same address (the tenant's burst is ten), then
    // eleven refusals that count: the address is not held, so the disabled
    // binding's refusals spent none of its twenty.
    for i in 0..9 {
        let r = exchange_from(&f, &es256(&f, &forge_claims()), None, "203.0.113.20").await;
        assert_eq!(code(&r), "binding_disabled", "exchange {i}");
    }
    for i in 0..11 {
        let r = exchange_from(&f, "not-a-jwt", None, "203.0.113.20").await;
        assert_eq!(code(&r), "exchange_malformed", "refusal {i}");
    }
}

#[tokio::test]
async fn a_tenant_has_a_burst_of_ten_exchanges() {
    let f = fixture().await;
    for i in 0..10 {
        let r = exchange(&f, &rs256(Some("gh-1"), &github_claims())).await;
        assert_eq!(code(&r), "issued", "exchange {i}");
    }
    let r = exchange(&f, &rs256(Some("gh-1"), &github_claims())).await;
    assert_refused(&r, 429, "slow_down", "rate_limited");
    assert_eq!(
        r.unwrap_err().description,
        "Too many exchanges. Try again in a moment."
    );
}

#[tokio::test]
async fn an_address_is_held_after_twenty_refusals_a_minute() {
    let f = fixture().await;
    for i in 0..20 {
        let r = exchange_from(&f, "not-a-jwt", None, "203.0.113.9").await;
        assert_eq!(code(&r), "exchange_malformed", "refusal {i}");
    }
    let r = exchange_from(&f, "not-a-jwt", None, "203.0.113.9").await;
    assert_refused(&r, 429, "slow_down", "rate_limited");
    // Even a good token is held from that address for a moment.
    let r = exchange_from(
        &f,
        &rs256(Some("gh-1"), &github_claims()),
        None,
        "203.0.113.9",
    )
    .await;
    assert_eq!(code(&r), "rate_limited");
    // Another address is not.
    let r = exchange_from(
        &f,
        &rs256(Some("gh-1"), &github_claims()),
        None,
        "203.0.113.10",
    )
    .await;
    assert_eq!(code(&r), "issued");
}

#[tokio::test]
async fn keys_that_cannot_be_fetched_answer_503_naming_the_url() {
    let f = fixture().await;
    f.issuers.docs.lock().remove(FORGE_JWKS);
    let r = exchange(&f, &es256(&f, &forge_claims())).await;
    assert_refused(
        &r,
        503,
        "temporarily_unavailable",
        "issuer_keys_unavailable",
    );
    assert!(
        r.unwrap_err().description.contains(FORGE_JWKS),
        "the refusal names the URL"
    );
    assert_eq!(
        f.audit.rows()[0].after_state["outcome"],
        "issuer_keys_unavailable"
    );
}

#[tokio::test]
async fn a_failed_audit_write_answers_503_and_issues_no_token() {
    let f = fixture().await;
    f.audit.fail_writes(true);
    let r = exchange(&f, &rs256(Some("gh-1"), &github_claims())).await;
    assert_refused(&r, 503, "temporarily_unavailable", "exchange_unavailable");
    // A refusal whose audit row can't be written answers 503 too.
    let r = exchange(
        &f,
        &rs256(
            Some("gh-1"),
            &with(github_claims(), json!({ "repository_id": "999" })),
        ),
    )
    .await;
    assert_refused(&r, 503, "temporarily_unavailable", "exchange_unavailable");
}

/// AEGIS ADR-173, X1 and X3: a refusal that says the same call can succeed
/// later leaves the token unspent, so that call is not refused as a replay.
/// Once a token was exchanged it stays spent.
#[tokio::test]
async fn a_token_whose_exchange_was_unavailable_can_be_sent_again() {
    let f = fixture().await;
    let token = rs256(Some("gh-1"), &github_claims());
    f.audit.fail_writes(true);
    let r = exchange(&f, &token).await;
    assert_refused(&r, 503, "temporarily_unavailable", "exchange_unavailable");
    f.audit.fail_writes(false);
    let r = exchange(&f, &token).await;
    assert!(r.is_ok(), "{}", code(&r));
    let r = exchange(&f, &token).await;
    assert_refused(&r, 400, "invalid_grant", "token_replayed");
}

#[tokio::test]
async fn an_unknown_kid_refreshes_the_issuers_keys_once() {
    let f = fixture().await;
    assert_eq!(
        code(&exchange(&f, &rs256(Some("gh-1"), &github_claims())).await),
        "issued"
    );
    assert_eq!(f.issuers.fetches.load(Ordering::SeqCst), 1);
    // The issuer rotates in gh-2: it is seen on the next refresh, which a
    // token naming it triggers, but not again within 30 s.
    f.issuers.docs.lock().insert(
        GH_JWKS.into(),
        json!({ "keys": [rsa_jwk("gh-1"), rsa_jwk("gh-2")] }),
    );
    let r = exchange(&f, &rs256(Some("gh-2"), &github_claims())).await;
    assert_eq!(
        code(&r),
        "token_signature_invalid",
        "refreshed less than 30 s ago"
    );
    assert_eq!(f.issuers.fetches.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn the_verifier_accepts_a_machine_token_until_its_binding_changes() {
    let f = fixture().await;
    let grant = exchange(&f, &rs256(Some("gh-1"), &github_claims()))
        .await
        .unwrap();
    let verified = f
        .verifier
        .verify(grant.access_token.expose())
        .await
        .expect("verified");
    assert_eq!(verified.tenant.as_str(), TENANT);
    assert_eq!(verified.binding.spec.name, "deploy");
    assert_eq!(verified.claims.binding.revision, 1);

    // A revision moves the binding on: the token's reach ends.
    let spec = binding_spec(
        "deploy",
        json!({ "repository_id": "123", "repository_owner_id": 456, "ref": "refs/heads/main" }),
    );
    f.registry
        .put_binding(&tenant(), f.gh.id, &spec, "owner")
        .await
        .unwrap();
    assert!(matches!(
        f.verifier
            .verify(grant.access_token.expose())
            .await
            .unwrap_err(),
        MachineTokenRefusal::BindingWithdrawn(_)
    ));

    // A deleted binding, likewise.
    let grant = exchange(&f, &es256(&f, &forge_claims())).await.unwrap();
    assert!(f.verifier.verify(grant.access_token.expose()).await.is_ok());
    f.registry
        .delete_binding(&tenant(), f.forge.id, "archive", "owner")
        .await
        .unwrap();
    assert!(matches!(
        f.verifier
            .verify(grant.access_token.expose())
            .await
            .unwrap_err(),
        MachineTokenRefusal::BindingWithdrawn(_)
    ));
}

#[tokio::test]
async fn the_verifier_refuses_a_bad_signature_typ_aud_issuer_or_expiry() {
    let f = fixture().await;
    let grant = exchange(&f, &rs256(Some("gh-1"), &github_claims()))
        .await
        .unwrap();
    let claims: MachineTokenClaims =
        serde_json::from_value(decode_segment(grant.access_token.expose(), 1)).unwrap();
    let sign = |typ: &'static str, claims: &MachineTokenClaims| {
        let signer = NodeTokenIssuer::new(Arc::new(FakeTransit), MACHINE_TOKEN_TRANSIT_KEY.into())
            .with_typ(typ);
        let claims = claims.clone();
        async move { signer.issue(&claims).await.unwrap() }
    };
    let cases = [
        ("typ", sign("JWT", &claims).await),
        (
            "aud",
            sign(
                MACHINE_TOKEN_TYP,
                &MachineTokenClaims {
                    aud: "aegis-orchestrator".into(),
                    ..claims.clone()
                },
            )
            .await,
        ),
        (
            "iss",
            sign(
                MACHINE_TOKEN_TYP,
                &MachineTokenClaims {
                    iss: "https://elsewhere.example".into(),
                    ..claims.clone()
                },
            )
            .await,
        ),
        (
            "exp",
            sign(
                MACHINE_TOKEN_TYP,
                &MachineTokenClaims {
                    exp: now() - 1,
                    ..claims.clone()
                },
            )
            .await,
        ),
        ("signature", {
            let other = sign(
                MACHINE_TOKEN_TYP,
                &MachineTokenClaims {
                    jti: "x".into(),
                    ..claims.clone()
                },
            )
            .await;
            let mut parts: Vec<&str> = grant.access_token.expose().split('.').collect();
            parts[2] = other.split('.').nth(2).unwrap();
            parts.join(".")
        }),
        // A token signed under another Transit key (a node token's).
        ("key", {
            NodeTokenIssuer::new(Arc::new(FakeTransit), "edge-enrollment-token".into())
                .with_typ(MACHINE_TOKEN_TYP)
                .issue(&claims)
                .await
                .unwrap()
        }),
    ];
    for (what, token) in cases {
        assert!(
            matches!(
                f.verifier.verify(&token).await,
                Err(MachineTokenRefusal::Invalid(_))
            ),
            "{what}"
        );
    }
}

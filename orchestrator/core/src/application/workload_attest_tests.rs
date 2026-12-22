// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A machine token at `/v1/seal/attest`, against an in-memory registry,
//! profiles and audit log and a Transit stand-in.

use std::collections::HashMap;

use async_trait::async_trait;
use base64::Engine;
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::*;
use crate::application::cluster::NodeTokenIssuer;
use crate::application::workload_session::RegistryWorkloadSessions;
use crate::domain::iam::IdentityKind;
use crate::domain::profile::{Profile, ProfileId, ProfileRepository, ToolAllowList};
use crate::domain::secrets::{DomainDynamicSecret, SecretStore, SecretsError, SensitiveString};
use crate::domain::workload_identity::{
    tenant_audience, BindingSpec, InMemoryWorkloadIdentityRepository, Issuer, IssuerKind,
    IssuerSpec, RegistryStatus, WorkloadIdentityRepository, GITHUB_ACTIONS_ISSUER,
};
use crate::domain::workload_identity_exchange::{
    machine_subject, InMemoryWorkloadAuditLog, MachineTokenBinding, MACHINE_TOKEN_AUDIENCE,
    MACHINE_TOKEN_TRANSIT_KEY,
};
use crate::infrastructure::repositories::postgres_profile::InMemoryProfileRepository;

const ORIGIN: &str = "https://api.test.example";
const TENANT: &str = "t-465fa94f-36a6-464b-b82d-88f2bc07b03e";
const SHA: &str = "0123abcd4567ef89";

fn tenant() -> TenantId {
    TenantId::new(TENANT).unwrap()
}

fn now() -> i64 {
    Utc::now().timestamp()
}

/// A Transit stand-in signing with a keyed digest under key version 1.
#[derive(Default)]
struct FakeTransit;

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
    attestor: WorkloadAttestor,
    registry: Arc<InMemoryWorkloadIdentityRepository>,
    profiles: Arc<InMemoryProfileRepository>,
    audit: Arc<InMemoryWorkloadAuditLog>,
    transit: Arc<FakeTransit>,
    issuer: Issuer,
    binding: Binding,
}

fn deploy_spec(profile: Uuid) -> BindingSpec {
    serde_json::from_value(json!({
        "name": "deploy",
        "claim_matches": { "repository_id": "123", "ref": "refs/heads/main" },
        "profile": profile,
        "security_context": "zaru-pro",
        "vault_paths": [],
    }))
    .unwrap()
}

async fn fixture() -> Fixture {
    let registry = Arc::new(InMemoryWorkloadIdentityRepository::new());
    let profiles = Arc::new(InMemoryProfileRepository::new());
    let at = Utc::now();
    let profile = Profile {
        id: ProfileId::new(),
        tenant_id: tenant(),
        user_sub: "owner".into(),
        name: "deploy".into(),
        bindings: vec![],
        tools: ToolAllowList(vec![]),
        repository: None,
        notes_workspace: None,
        instructions: None,
        created_at: at,
        updated_at: at,
        deleted_at: None,
    };
    profiles.insert(&profile).await.unwrap();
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
        .put_binding(&tenant(), issuer.id, &deploy_spec(profile.id.0), "owner")
        .await
        .unwrap()
        .after
        .unwrap();
    let transit = Arc::new(FakeTransit);
    let audit = Arc::new(InMemoryWorkloadAuditLog::new());
    let attestor = WorkloadAttestor::new(
        Arc::new(MachineTokenVerifier::new(
            transit.clone(),
            ORIGIN.to_string(),
            registry.clone(),
        )),
        Arc::new(RegistryWorkloadSessions::new(
            registry.clone(),
            profiles.clone(),
        )),
        audit.clone(),
    );
    Fixture {
        attestor,
        registry,
        profiles,
        audit,
        transit,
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
        src: json!({ "iss": GITHUB_ACTIONS_ISSUER, "repository": "acme/app",
                     "ref": "refs/heads/main", "sha": SHA,
                     "run_url": "https://github.com/acme/app/actions/runs/42" }),
        src_fp: "ab".repeat(32),
    }
}

async fn mint_as(f: &Fixture, typ: &'static str, claims: &MachineTokenClaims) -> String {
    NodeTokenIssuer::new(f.transit.clone(), MACHINE_TOKEN_TRANSIT_KEY.into())
        .with_typ(typ)
        .issue(claims)
        .await
        .unwrap()
}

async fn mint(f: &Fixture) -> String {
    mint_as(f, MACHINE_TOKEN_TYP, &claims(f)).await
}

/// The route's branch is chosen by the token's `typ` alone: a machine
/// token's, never an `aegis_` key's or a person's JWT's.
#[tokio::test]
async fn only_a_machine_tokens_typ_takes_the_workload_branch() {
    let f = fixture().await;
    assert!(is_machine_token(&mint(&f).await));
    assert!(!is_machine_token(&mint_as(&f, "JWT", &claims(&f)).await));
    assert!(!is_machine_token("aegis_0123456789abcdef"));
    assert!(!is_machine_token("not-a-jwt"));
    assert!(!is_machine_token(""));
}

/// A valid token is admitted as its workload: its subject, the Workload
/// kind, the binding's profile and context, ending at the token's `exp`.
#[tokio::test]
async fn a_valid_token_attests_only_under_the_bindings_context_ending_by_its_exp() {
    let f = fixture().await;
    let token_claims = claims(&f);
    let token = mint_as(&f, MACHINE_TOKEN_TYP, &token_claims).await;
    let admitted = f.attestor.admit(&token).await.expect("admitted");
    assert_eq!(admitted.security_context(), "zaru-pro");
    let identity = admitted.identity();
    assert_eq!(identity.sub, token_claims.sub);
    assert_eq!(
        identity.identity_kind,
        IdentityKind::Workload {
            tenant_id: tenant(),
            binding: f.binding.id,
            issuer: f.issuer.id,
        }
    );
    assert_eq!(
        admitted.credential(),
        AttestingCredential::Workload {
            profile: f.binding.spec.profile,
            binding: f.binding.id,
        }
    );

    let request = admitted.attestation_request("key".into(), None, None);
    assert_eq!(request.security_context.as_deref(), Some("zaru-pro"));
    assert_eq!(request.tenant_id, tenant());
    assert_eq!(request.realm, RealmKind::Consumer);
    assert_eq!(request.zaru_tier.as_deref(), Some("pro"));
    assert_eq!(request.user_id.as_deref(), Some(token_claims.sub.as_str()));
    assert_eq!(request.caller_identity_kind, Some(identity.identity_kind));
    let workload = request.workload.expect("the session's workload");
    assert_eq!(workload.not_after.timestamp(), token_claims.exp);
    assert_eq!(workload.initiator.binding, token_claims.binding);
    assert_eq!(workload.initiator.src["sha"], SHA);
}

/// A revised binding, a deleted profile and an invalid token attest
/// nothing.
#[tokio::test]
async fn a_revised_binding_a_deleted_profile_or_an_invalid_token_attests_nothing() {
    let f = fixture().await;
    let token = mint(&f).await;
    f.registry
        .put_binding(
            &tenant(),
            f.issuer.id,
            &deploy_spec(f.binding.spec.profile),
            "owner",
        )
        .await
        .unwrap();
    assert_eq!(
        f.attestor.admit(&token).await.err(),
        Some(WorkloadAttestRefusal::Withdrawn)
    );

    let f = fixture().await;
    let token = mint(&f).await;
    f.profiles
        .delete(&ProfileId(f.binding.spec.profile), Utc::now())
        .await
        .unwrap();
    assert_eq!(
        f.attestor.admit(&token).await.err(),
        Some(WorkloadAttestRefusal::Withdrawn)
    );

    let f = fixture().await;
    let expired = mint_as(
        &f,
        MACHINE_TOKEN_TYP,
        &MachineTokenClaims {
            exp: now() - 1,
            ..claims(&f)
        },
    )
    .await;
    assert!(matches!(
        f.attestor.admit(&expired).await,
        Err(WorkloadAttestRefusal::Invalid(_))
    ));
    assert!(matches!(
        f.attestor
            .admit(&mint_as(&f, "JWT", &claims(&f)).await)
            .await,
        Err(WorkloadAttestRefusal::Invalid(_))
    ));
}

/// W8: each session attested writes one `identity.session_attested` row,
/// carrying the binding, its profile, the context, the session, the
/// token's `jti` and its source claims, the commit's `sha` among them. A row
/// that cannot be written is an error, so the route withholds the session.
#[tokio::test]
async fn the_attest_audit_row_carries_the_commit() {
    let f = fixture().await;
    let token_claims = claims(&f);
    let admitted = f
        .attestor
        .admit(&mint_as(&f, MACHINE_TOKEN_TYP, &token_claims).await)
        .await
        .unwrap();
    f.attestor
        .record(&admitted, Some("session-1"))
        .await
        .unwrap();
    let rows = f.audit.rows();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.action.as_str(), "identity.session_attested");
    assert_eq!(row.actor_id, token_claims.sub);
    let after = &row.after_state;
    assert_eq!(after["src"]["sha"], SHA);
    assert_eq!(after["binding"]["id"], json!(f.binding.id));
    assert_eq!(after["binding"]["revision"], json!(f.binding.revision));
    assert_eq!(after["profile"], json!(f.binding.spec.profile));
    assert_eq!(after["security_context"], "zaru-pro");
    assert_eq!(after["session_id"], "session-1");
    assert_eq!(after["token_jti"], token_claims.jti);

    f.audit.fail_writes(true);
    assert!(f
        .attestor
        .record(&admitted, Some("session-2"))
        .await
        .is_err());
}

/// Each person's tier, settable; a person absent from it cannot be read.
#[derive(Default)]
struct Tiers(std::sync::Mutex<HashMap<String, crate::domain::iam::ZaruTier>>);

#[async_trait]
impl crate::application::person_tier::PersonTiers for Tiers {
    async fn tier_of(
        &self,
        user_id: &str,
    ) -> Result<crate::domain::iam::ZaruTier, crate::application::person_tier::PersonTierError>
    {
        self.0.lock().unwrap().get(user_id).cloned().ok_or_else(|| {
            crate::application::person_tier::PersonTierError::Repository("down".into())
        })
    }
}

/// ADR-164 W1 and Trigger clause 11: the binding's zaru-pro context is
/// held to its owner's tier at every attestation. A Pro owner's workload
/// attests; once the owner is Free it attests nothing; an unreadable tier
/// is unavailable, not admitted.
#[tokio::test]
async fn a_binding_above_its_owners_tier_now_attests_nothing() {
    let f = fixture().await;
    let tiers = Arc::new(Tiers::default());
    let attestor = WorkloadAttestor::new(
        Arc::new(MachineTokenVerifier::new(
            f.transit.clone(),
            ORIGIN.to_string(),
            f.registry.clone(),
        )),
        Arc::new(RegistryWorkloadSessions::new(
            f.registry.clone(),
            f.profiles.clone(),
        )),
        f.audit.clone(),
    )
    .with_person_tiers(tiers.clone());
    assert!(matches!(
        attestor.admit(&mint(&f).await).await,
        Err(WorkloadAttestRefusal::Unavailable(_))
    ));
    tiers
        .0
        .lock()
        .unwrap()
        .insert("owner".into(), crate::domain::iam::ZaruTier::Pro);
    attestor
        .admit(&mint(&f).await)
        .await
        .expect("a Pro owner's zaru-pro binding attests");
    tiers
        .0
        .lock()
        .unwrap()
        .insert("owner".into(), crate::domain::iam::ZaruTier::Free);
    match attestor.admit(&mint(&f).await).await {
        Err(WorkloadAttestRefusal::TierExceeded(sentence)) => {
            assert!(sentence.contains("zaru-pro"), "{sentence}")
        }
        other => panic!("a Free owner's zaru-pro binding: {other:?}"),
    }
}

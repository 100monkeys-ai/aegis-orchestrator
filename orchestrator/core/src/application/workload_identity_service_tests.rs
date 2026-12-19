// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! AEGIS ADR-164 W1, Update of 2026-12-17: a binding's context is capped at
//! the tier of the person putting it.

use std::collections::HashMap;
use std::sync::Mutex;

use chrono::Utc;

use super::*;
use crate::application::person_tier::PersonTierError;
use crate::domain::iam::ZaruTier;
use crate::domain::profile::{Profile, ToolAllowList};
use crate::domain::workload_identity::{
    tenant_audience, InMemoryWorkloadIdentityRepository, IssuerKind, IssuerSpec, RegistryStatus,
    GITHUB_ACTIONS_ISSUER,
};
use crate::infrastructure::repositories::postgres_profile::InMemoryProfileRepository;

const ORIGIN: &str = "https://api.test.example";
const PERSON: &str = "0b5e4a0c-6f6e-4c1b-9a43-6d2f1e7c8a90";

struct NoManagers;

#[async_trait]
impl TeamManagers for NoManagers {
    async fn manages(&self, _: &TenantId, _: &str) -> anyhow::Result<bool> {
        Ok(false)
    }
}

/// Each person's tier; a person absent from it cannot be read.
#[derive(Default)]
struct Tiers(Mutex<HashMap<String, ZaruTier>>);

impl Tiers {
    fn set(&self, user: &str, tier: ZaruTier) {
        self.0.lock().unwrap().insert(user.to_string(), tier);
    }
}

#[async_trait]
impl PersonTiers for Tiers {
    async fn tier_of(&self, user_id: &str) -> Result<ZaruTier, PersonTierError> {
        self.0
            .lock()
            .unwrap()
            .get(user_id)
            .cloned()
            .ok_or_else(|| PersonTierError::Repository("down".into()))
    }
}

struct Fixture {
    service: WorkloadIdentityService,
    tiers: Arc<Tiers>,
    tenant: TenantId,
    profile: uuid::Uuid,
}

async fn fixture() -> Fixture {
    let tenant = TenantId::for_consumer_user(PERSON).unwrap();
    let repo = Arc::new(InMemoryWorkloadIdentityRepository::new());
    let profiles = Arc::new(InMemoryProfileRepository::new());
    let at = Utc::now();
    let profile = Profile {
        id: ProfileId::new(),
        tenant_id: tenant.clone(),
        user_sub: PERSON.into(),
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
    repo.put_issuer(
        &tenant,
        &IssuerSpec {
            name: "github".into(),
            issuer: GITHUB_ACTIONS_ISSUER.into(),
            jwks_url: format!("{GITHUB_ACTIONS_ISSUER}/.well-known/jwks"),
            kind: IssuerKind::Github,
            audience: tenant_audience(ORIGIN, &tenant),
            algorithms: vec!["RS256".into()],
            max_token_lifetime_seconds: 3600,
            run_url_template: None,
            status: RegistryStatus::Active,
        },
        PERSON,
    )
    .await
    .unwrap();
    let tiers = Arc::new(Tiers::default());
    let service = WorkloadIdentityService::new(
        repo,
        profiles,
        Arc::new(NoManagers),
        Some(ORIGIN.to_string()),
    )
    .with_person_tiers(tiers.clone());
    Fixture {
        service,
        tiers,
        tenant,
        profile: profile.id.0,
    }
}

fn binding(profile: uuid::Uuid, context: &str) -> Value {
    json!({
        "issuer": GITHUB_ACTIONS_ISSUER,
        "name": "deploy",
        "claim_matches": { "repository_id": "123", "repository_owner_id": "456", "ref": "refs/heads/main" },
        "profile": profile,
        "security_context": context,
        "vault_paths": [],
    })
}

/// A free-tier person can't bind zaru-pro, neither when the call arrives
/// nor when it is applied; zaru-free binds.
#[tokio::test]
async fn a_free_tier_owner_cannot_bind_zaru_pro() {
    let f = fixture().await;
    f.tiers.set(PERSON, ZaruTier::Free);
    let pro = binding(f.profile, "zaru-pro");
    for result in [
        f.service
            .admit(RegistryChangeKind::BindingPut, &f.tenant, PERSON, &pro)
            .await,
        f.service
            .apply(RegistryChangeKind::BindingPut, &f.tenant, PERSON, &pro)
            .await,
    ] {
        let refusal = result.expect_err("a free-tier owner bound zaru-pro");
        assert!(refusal.contains("zaru-pro"), "{refusal}");
    }
    assert!(f.service.bindings(&f.tenant).await.unwrap().is_empty());
    f.service
        .apply(
            RegistryChangeKind::BindingPut,
            &f.tenant,
            PERSON,
            &binding(f.profile, "zaru-free"),
        )
        .await
        .expect("zaru-free binds");
}

/// The cap is the person's tier: a Pro person binds zaru-pro and not
/// zaru-business or zaru-enterprise.
#[tokio::test]
async fn a_binding_carries_no_tier_above_its_owners() {
    let f = fixture().await;
    f.tiers.set(PERSON, ZaruTier::Pro);
    for context in ["zaru-business", "zaru-enterprise"] {
        assert!(
            f.service
                .apply(
                    RegistryChangeKind::BindingPut,
                    &f.tenant,
                    PERSON,
                    &binding(f.profile, context),
                )
                .await
                .is_err(),
            "a Pro owner bound {context}"
        );
    }
    f.service
        .apply(
            RegistryChangeKind::BindingPut,
            &f.tenant,
            PERSON,
            &binding(f.profile, "zaru-pro"),
        )
        .await
        .expect("zaru-pro binds for a Pro owner");
}

/// A tier that cannot be read refuses the binding rather than guess.
#[tokio::test]
async fn an_unreadable_tier_binds_nothing() {
    let f = fixture().await;
    assert!(f
        .service
        .apply(
            RegistryChangeKind::BindingPut,
            &f.tenant,
            PERSON,
            &binding(f.profile, "zaru-free"),
        )
        .await
        .is_err());
    assert!(f.service.bindings(&f.tenant).await.unwrap().is_empty());
}

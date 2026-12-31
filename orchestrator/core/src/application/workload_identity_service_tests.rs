// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! AEGIS ADR-164 W1 and Trigger clause 11: a binding's context is capped at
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

fn publish_binding() -> Value {
    json!({
        "name": "nuclear-notes",
        "instance_id": "df0d384a-f539-45ae-b790-2bf477b472b0",
        "workspace_id": "845fa621-43df-4561-a9af-2fd85e7d4644",
        "tree_id": "8c44e100-2bd2-4804-bace-6d5520584440",
        "registry": "ghcr.io/100monkeys-ai",
        "destination_prefix": "nuclear-notes/",
        "vault_path": "ci/ghcr",
    })
}

/// AEGIS ADR-174 D6, Update of 2026-12-22: a publish binding is put,
/// listed and deleted by the workspace's person, checked as the call
/// arrives (with the record as it stands for the card) and again when it
/// is applied, and audited.
#[tokio::test]
async fn a_publish_binding_is_put_listed_and_deleted_by_its_person() {
    let repo = Arc::new(crate::domain::publish_binding::InMemoryPublishBindingRepository::new());
    let f = fixture().await;
    let service = f.service.with_publish_bindings(repo.clone());
    let args = publish_binding();
    assert_eq!(
        service
            .admit(
                RegistryChangeKind::PublishBindingPut,
                &f.tenant,
                PERSON,
                &args
            )
            .await
            .unwrap(),
        Value::Null
    );
    let put = service
        .apply(
            RegistryChangeKind::PublishBindingPut,
            &f.tenant,
            PERSON,
            &args,
        )
        .await
        .expect("put");
    assert_eq!(put["after"]["revision"], 1);
    let listed = service.publish_bindings(&f.tenant).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].spec.destination_prefix, "nuclear-notes/");
    let current = service
        .admit(
            RegistryChangeKind::PublishBindingPut,
            &f.tenant,
            PERSON,
            &args,
        )
        .await
        .unwrap();
    assert_eq!(current["name"], "nuclear-notes");

    let delete = json!({ "name": "nuclear-notes" });
    service
        .admit(
            RegistryChangeKind::PublishBindingDelete,
            &f.tenant,
            PERSON,
            &delete,
        )
        .await
        .expect("the binding exists");
    service
        .apply(
            RegistryChangeKind::PublishBindingDelete,
            &f.tenant,
            PERSON,
            &delete,
        )
        .await
        .expect("deleted");
    assert!(service
        .publish_bindings(&f.tenant)
        .await
        .unwrap()
        .is_empty());
    assert!(service
        .admit(
            RegistryChangeKind::PublishBindingDelete,
            &f.tenant,
            PERSON,
            &delete
        )
        .await
        .is_err());
    assert_eq!(repo.audit_rows().len(), 2);
}

/// One image has one tree: a binding that would let a second tree push it is
/// refused, by name or through a folder, as the call arrives and again when
/// it is applied (Update of 2026-12-24, zaru ITEM-1436).
#[tokio::test]
async fn an_image_another_tree_may_push_is_refused() {
    let repo = Arc::new(crate::domain::publish_binding::InMemoryPublishBindingRepository::new());
    let f = fixture().await;
    let service = f.service.with_publish_bindings(repo.clone());
    let named = |name: &str, tree: &str, images: &[&str]| {
        let mut args = publish_binding();
        args.as_object_mut().unwrap().remove("destination_prefix");
        args["name"] = json!(name);
        args["tree_id"] = json!(tree);
        args["images"] = json!(images);
        args
    };
    let (one, two) = (
        "8c44e100-2bd2-4804-bace-6d5520584440",
        "0ad43190-2682-4d51-aebc-b83443577434",
    );
    let put = RegistryChangeKind::PublishBindingPut;
    for first in [
        named("one", one, &["aegis-runtime", "shop/app"]),
        // The same tree may name its image in two bindings; a run then asks
        // which. Its own binding is replaced, never in its own way.
        named("one", one, &["aegis-runtime", "shop/app", "aegis-git"]),
        named("two", two, &["aegis-cortex", "aegis-runtime-x"]),
    ] {
        service
            .apply(put, &f.tenant, PERSON, &first)
            .await
            .unwrap_or_else(|e| panic!("{first}: {e}"));
    }
    let mut folder = named("folder", two, &[]);
    folder.as_object_mut().unwrap().remove("images");
    folder["destination_prefix"] = json!("shop/");
    for taken in [
        named("three", two, &["aegis-runtime"]),
        named("two", two, &["aegis-cortex", "aegis-git"]),
        folder,
    ] {
        let refused = service
            .admit(put, &f.tenant, PERSON, &taken)
            .await
            .unwrap_err();
        assert!(refused.contains("\"one\""), "{refused}");
        assert!(service
            .apply(put, &f.tenant, PERSON, &taken)
            .await
            .is_err());
    }
    let mut disabled = named("one", one, &["aegis-runtime"]);
    disabled["status"] = json!("disabled");
    service
        .apply(put, &f.tenant, PERSON, &disabled)
        .await
        .expect("disabled");
    service
        .apply(
            put,
            &f.tenant,
            PERSON,
            &named("three", two, &["aegis-runtime"]),
        )
        .await
        .expect("a disabled binding holds no image");
}

/// Only the workspace's person changes its publish bindings; a malformed
/// binding, one carrying a credential, or a caller-given `current` is
/// refused as the call arrives; a node with no store refuses every change.
#[tokio::test]
async fn a_publish_binding_change_is_refused_to_another_person_and_when_malformed() {
    let repo = Arc::new(crate::domain::publish_binding::InMemoryPublishBindingRepository::new());
    let f = fixture().await;
    let service = f.service.with_publish_bindings(repo.clone());
    let args = publish_binding();
    assert!(service
        .admit(
            RegistryChangeKind::PublishBindingPut,
            &f.tenant,
            "someone-else",
            &args
        )
        .await
        .is_err());
    let mut with_password = args.clone();
    with_password["password"] = json!("ghp_x");
    let mut with_scheme = args.clone();
    with_scheme["registry"] = json!("https://ghcr.io/100monkeys-ai");
    let mut with_current = args.clone();
    with_current["current"] = json!(null);
    for bad in [with_password, with_scheme, with_current] {
        assert!(
            service
                .admit(
                    RegistryChangeKind::PublishBindingPut,
                    &f.tenant,
                    PERSON,
                    &bad
                )
                .await
                .is_err(),
            "{bad}"
        );
    }
    assert!(repo.audit_rows().is_empty());

    let bare = fixture().await;
    let refused = bare
        .service
        .apply(
            RegistryChangeKind::PublishBindingPut,
            &bare.tenant,
            PERSON,
            &args,
        )
        .await
        .unwrap_err();
    assert!(
        refused.contains("Publish bindings are not available"),
        "{refused}"
    );
}

/// Carbon Forge ADR-0217 D3.9: an environment is put, listed with its
/// history and deleted by the workspace's person, checked as the call
/// arrives and again when it is applied, and audited. A reviewer who may not
/// answer the workspace's reviews is refused.
#[tokio::test]
async fn an_environment_is_put_listed_and_deleted_by_its_person() {
    let repo = Arc::new(crate::domain::deploy_environment::InMemoryEnvironmentRepository::new());
    let f = fixture().await;
    let service = f.service.with_environments(repo.clone());
    let args = json!({
        "name": "production",
        "reviewers": [PERSON],
        "deploys_from": ["cut:*"],
        "secret_paths": ["app/production"],
    });
    let put = RegistryChangeKind::EnvironmentPut;
    let delete = RegistryChangeKind::EnvironmentDelete;
    assert_eq!(
        service.admit(put, &f.tenant, PERSON, &args).await.unwrap(),
        Value::Null
    );
    let answer = service
        .apply(put, &f.tenant, PERSON, &args)
        .await
        .expect("put");
    assert_eq!(answer["after"]["revision"], 1);
    let listed = service.environments(&f.tenant).await.unwrap();
    assert_eq!(listed[0]["name"], "production");
    assert_eq!(listed[0]["deployments"], json!([]));

    assert!(service
        .admit(put, &f.tenant, "someone-else", &args)
        .await
        .is_err());
    let mut stranger = args.clone();
    stranger["reviewers"] = json!(["someone-else"]);
    let refused = service
        .admit(put, &f.tenant, PERSON, &stranger)
        .await
        .expect_err("a stranger was made a reviewer");
    assert!(refused.contains("someone-else"), "{refused}");
    let mut malformed = args.clone();
    malformed["deploys_from"] = json!([]);
    assert!(service
        .admit(put, &f.tenant, PERSON, &malformed)
        .await
        .is_err());

    let named = json!({ "name": "production" });
    let current = service
        .admit(delete, &f.tenant, PERSON, &named)
        .await
        .expect("the environment exists");
    assert_eq!(current["name"], "production");
    service
        .apply(delete, &f.tenant, PERSON, &named)
        .await
        .expect("deleted");
    assert!(service.environments(&f.tenant).await.unwrap().is_empty());
    assert_eq!(repo.audit_rows().len(), 2);
}

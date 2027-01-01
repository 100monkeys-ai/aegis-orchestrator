// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Only a webhook source's owner, or a team's Owner or Admin, changes it
//!
//! A delivery signed with a source's secret starts the source's workflow as
//! the source's owner (`cli/src/daemon/handlers/stimulus.rs`,
//! `start_registered_delivery`). In a team's workspace, then, a plain Member
//! who is not the owner may not rotate the secret (and be answered the new
//! one), delete the source, or register over it: each is refused before
//! anything changes (aegis-architecture ITEM-214; the team-secret rule of
//! ITEM-40 and ITEM-183, and ADR-166's Update of 2026-12-23 on Q-52). The
//! source's owner, and an active Owner or Admin of the team, may. A team
//! whose memberships cannot be read refuses everyone but the owner.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use aegis_orchestrator_core::application::webhook_source_service::{
    secret_path, DeliverySources, OldSecrets, WebhookSourceError, WebhookSourceService,
};
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
use aegis_orchestrator_core::domain::repository::RepositoryError;
use aegis_orchestrator_core::domain::secrets::{
    AccessContext, DomainDynamicSecret, SecretStore, SecretsError, SensitiveString, VersionedSecret,
};
use aegis_orchestrator_core::domain::team::{
    Membership, MembershipRepository, MembershipRole, MembershipStatus, Team, TeamId,
    TeamRepository, TeamSlug,
};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::webhook_source::{
    WebhookSource, WebhookSourceRepository, WebhookSourceSpec,
};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
use aegis_orchestrator_core::presentation::webhook_guard::{
    compute_webhook_signature, WebhookHmacGuard, WebhookSecretProvider,
};
use async_trait::async_trait;
use uuid::Uuid;

/// The team's owner.
const ALICE: &str = "5e6f0000-alice";
/// An admin.
const BOB: &str = "7a8b0000-bob";
/// A plain member, not the source's owner.
const CAROL: &str = "9c0d0000-carol";
/// A plain member who registers the source.
const DAVE: &str = "1d2e0000-dave";
/// A former member: her membership is revoked.
const EVE: &str = "3e4f0000-eve";

fn person(sub: &str) -> UserIdentity {
    UserIdentity {
        sub: sub.to_string(),
        realm_slug: "zaru-consumer".to_string(),
        email: None,
        email_verified: true,
        name: None,
        identity_kind: IdentityKind::ConsumerUser {
            zaru_tier: ZaruTier::Pro,
            tenant_id: TenantId::for_consumer_user(sub).unwrap(),
        },
    }
}

fn spec(workflow: &str) -> WebhookSourceSpec {
    serde_json::from_value(serde_json::json!({ "workflow": workflow })).unwrap()
}

/// The registered sources, in memory; the second is a row that another
/// request stores right after the next read.
#[derive(Default)]
struct Sources(Mutex<Vec<WebhookSource>>, Mutex<Option<WebhookSource>>);

#[async_trait]
impl WebhookSourceRepository for Sources {
    async fn prepare_secret(
        &self,
        _: &TenantId,
        _: &str,
        _: Uuid,
        _: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn save(
        &self,
        source: &WebhookSource,
        read: Option<&WebhookSource>,
    ) -> Result<bool, RepositoryError> {
        let mut all = self.0.lock().unwrap();
        let now = all
            .iter()
            .find(|s| s.tenant_id == source.tenant_id && s.name == source.name)
            .map(|s| s.secret_id);
        if now != read.map(|s| s.secret_id) {
            return Ok(false);
        }
        all.retain(|s| !(s.tenant_id == source.tenant_id && s.name == source.name));
        all.push(source.clone());
        Ok(true)
    }
    async fn get(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<Option<WebhookSource>, RepositoryError> {
        let mut all = self.0.lock().unwrap();
        let read = all
            .iter()
            .find(|s| &s.tenant_id == tenant && s.name == name)
            .cloned();
        if let Some(next) = self.1.lock().unwrap().take() {
            all.retain(|s| !(s.tenant_id == next.tenant_id && s.name == next.name));
            all.push(next);
        }
        Ok(read)
    }
    async fn list(&self, tenant: &TenantId) -> Result<Vec<WebhookSource>, RepositoryError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|s| &s.tenant_id == tenant)
            .cloned()
            .collect())
    }
    async fn delete(&self, source: &WebhookSource) -> Result<bool, RepositoryError> {
        let mut all = self.0.lock().unwrap();
        let before = all.len();
        all.retain(|s| {
            !(s.tenant_id == source.tenant_id
                && s.name == source.name
                && s.secret_id == source.secret_id)
        });
        Ok(all.len() != before)
    }
    async fn tenants_for(&self, name: &str) -> Result<Vec<TenantId>, RepositoryError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.name == name)
            .map(|s| s.tenant_id.clone())
            .collect())
    }
}

/// One team.
struct OneTeam(Team);

#[async_trait]
impl TeamRepository for OneTeam {
    async fn save(&self, _: &Team) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn find_by_id(&self, id: &TeamId) -> Result<Option<Team>, RepositoryError> {
        Ok((self.0.id == *id).then(|| self.0.clone()))
    }
    async fn find_by_slug(&self, _: &TeamSlug) -> Result<Option<Team>, RepositoryError> {
        Ok(None)
    }
    async fn find_by_owner(&self, _: &str) -> Result<Vec<Team>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn find_by_tenant_id(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Option<Team>, RepositoryError> {
        Ok((&self.0.tenant_id == tenant_id).then(|| self.0.clone()))
    }
    async fn delete(&self, _: &TeamId) -> Result<(), RepositoryError> {
        Ok(())
    }
}

/// The team's memberships.
struct TeamMembers(Vec<Membership>);

#[async_trait]
impl MembershipRepository for TeamMembers {
    async fn save(&self, _: &Membership) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn find_by_team(&self, team_id: &TeamId) -> Result<Vec<Membership>, RepositoryError> {
        Ok(self
            .0
            .iter()
            .filter(|m| m.team_id == *team_id)
            .cloned()
            .collect())
    }
    async fn find_by_user(&self, user_id: &str) -> Result<Vec<Membership>, RepositoryError> {
        Ok(self
            .0
            .iter()
            .filter(|m| m.user_id == user_id)
            .cloned()
            .collect())
    }
    async fn find_active_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<Membership>, RepositoryError> {
        Ok(self
            .0
            .iter()
            .filter(|m| m.user_id == user_id && m.status == MembershipStatus::Active)
            .cloned()
            .collect())
    }
    async fn find_active_team_tenants_for_user(
        &self,
        _: &str,
    ) -> Result<Vec<String>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn is_active_member(
        &self,
        user_id: &str,
        team_id: &TeamId,
    ) -> Result<bool, RepositoryError> {
        Ok(self.0.iter().any(|m| {
            m.user_id == user_id && m.team_id == *team_id && m.status == MembershipStatus::Active
        }))
    }
    async fn count_active(&self, _: &TeamId) -> Result<u32, RepositoryError> {
        Ok(self.0.len() as u32)
    }
    async fn revoke(&self, _: &TeamId, _: &str) -> Result<(), RepositoryError> {
        Ok(())
    }
}

type Fields = HashMap<String, SensitiveString>;

/// A store that another orchestrator process writes to as well: what
/// `meanwhile` holds is written once, between this process's read of a
/// secret and its write.
#[derive(Default)]
struct SharedStore {
    inner: TestSecretStore,
    meanwhile: Mutex<Option<Fields>>,
}

#[async_trait]
impl SecretStore for SharedStore {
    async fn read(&self, engine: &str, path: &str) -> Result<Fields, SecretsError> {
        self.inner.read(engine, path).await
    }
    async fn read_versioned(
        &self,
        engine: &str,
        path: &str,
    ) -> Result<VersionedSecret, SecretsError> {
        self.inner.read_versioned(engine, path).await
    }
    async fn write(&self, engine: &str, path: &str, secret: Fields) -> Result<(), SecretsError> {
        self.inner.write(engine, path, secret).await
    }
    async fn write_if_version(
        &self,
        engine: &str,
        path: &str,
        secret: Fields,
        version: u64,
    ) -> Result<bool, SecretsError> {
        let meanwhile = self.meanwhile.lock().unwrap().take();
        if let Some(other) = meanwhile {
            self.inner.write(engine, path, other).await?;
        }
        self.inner
            .write_if_version(engine, path, secret, version)
            .await
    }
    async fn generate_dynamic(
        &self,
        engine: &str,
        role: &str,
    ) -> Result<DomainDynamicSecret, SecretsError> {
        self.inner.generate_dynamic(engine, role).await
    }
    async fn renew_lease(
        &self,
        lease_id: &str,
        increment: std::time::Duration,
    ) -> Result<std::time::Duration, SecretsError> {
        self.inner.renew_lease(lease_id, increment).await
    }
    async fn revoke_lease(&self, lease_id: &str) -> Result<(), SecretsError> {
        self.inner.revoke_lease(lease_id).await
    }
    async fn transit_sign(&self, key: &str, data: &[u8]) -> Result<String, SecretsError> {
        self.inner.transit_sign(key, data).await
    }
    async fn transit_verify(
        &self,
        key: &str,
        data: &[u8],
        signature: &str,
    ) -> Result<bool, SecretsError> {
        self.inner.transit_verify(key, data, signature).await
    }
    async fn transit_encrypt(&self, key: &str, plaintext: &[u8]) -> Result<String, SecretsError> {
        self.inner.transit_encrypt(key, plaintext).await
    }
    async fn transit_decrypt(&self, key: &str, ciphertext: &str) -> Result<Vec<u8>, SecretsError> {
        self.inner.transit_decrypt(key, ciphertext).await
    }
}

struct World {
    service: WebhookSourceService,
    sources: Arc<Sources>,
    vault: Arc<dyn SecretStore>,
    secrets: Arc<SecretsManager>,
    team: TenantId,
}

/// A team with `ALICE` its owner, `BOB` an admin, `CAROL` and `DAVE`
/// plain members; with `wired` false the service has no team store, as a
/// node whose memberships cannot be read.
fn world(wired: bool) -> World {
    world_on(Arc::new(TestSecretStore::new()), wired)
}

/// [`world`] with its secrets in `vault`.
fn world_on(vault: Arc<dyn SecretStore>, wired: bool) -> World {
    let team =
        Team::provision("Night Shift".into(), ALICE.into(), TenantTier::Business).expect("a team");
    let tenant = team.tenant_id.clone();
    let members = TeamMembers(vec![
        Membership::new_active(team.id, ALICE.into(), MembershipRole::Owner),
        Membership::new_active(team.id, BOB.into(), MembershipRole::Admin),
        Membership::new_active(team.id, CAROL.into(), MembershipRole::Member),
        Membership::new_active(team.id, DAVE.into(), MembershipRole::Member),
        Membership {
            status: MembershipStatus::Revoked,
            revoked_at: Some(chrono::Utc::now()),
            ..Membership::new_active(team.id, EVE.into(), MembershipRole::Member)
        },
    ]);
    let secrets = Arc::new(SecretsManager::from_store(
        vault.clone(),
        Arc::new(EventBus::new(64)),
    ));
    let sources = Arc::new(Sources::default());
    let mut service = WebhookSourceService::new(sources.clone(), secrets.clone());
    if wired {
        service = service.with_teams(Arc::new(OneTeam(team)), Arc::new(members));
    }
    World {
        service,
        sources,
        vault,
        secrets,
        team: tenant,
    }
}

impl World {
    /// The secret stored for `name` now.
    async fn stored(&self, name: &str) -> Option<String> {
        let source = self.service.get(&self.team, name).await.ok()?;
        let at = secret_path(&self.team, name, source.secret_id);
        self.secrets
            .read_secret(
                &at.effective_mount(),
                at.path(),
                &AccessContext::system("webhook-source-authority-test"),
            )
            .await
            .ok()?
            .get("secret")
            .map(|s| s.expose().to_string())
    }

    /// `DAVE` registers `ci`; answers its first secret.
    async fn daves_source(&self) -> String {
        let (saved, secret) = self
            .service
            .register(&self.team, "ci", spec("ci"), &person(DAVE))
            .await
            .expect("Dave registers ci");
        assert_eq!(saved.owner.sub, DAVE);
        secret.expect("a new source's secret")
    }
}

/// The current secret a delivery to `ci` is verified with now.
async fn current(provider: &dyn WebhookSecretProvider, team: &TenantId) -> Option<Vec<u8>> {
    let now = chrono::Utc::now().timestamp();
    let secrets = provider.active_secrets(team, "ci", now).await;
    secrets.into_iter().next().map(|active| active.secret)
}

fn is_refused(e: &WebhookSourceError) -> bool {
    matches!(e, WebhookSourceError::Forbidden(_))
}

#[tokio::test]
async fn a_member_cannot_rotate_another_members_source_secret() {
    let w = world(true);
    let first = w.daves_source().await;

    let refused = w
        .service
        .rotate_secret(&w.team, "ci", &person(CAROL), OldSecrets::default())
        .await
        .expect_err("Carol may not rotate Dave's source");
    assert!(is_refused(&refused), "{refused:?}");
    assert_eq!(w.stored("ci").await.as_deref(), Some(first.as_str()));
}

#[tokio::test]
async fn a_member_cannot_delete_or_register_over_another_members_source() {
    let w = world(true);
    let first = w.daves_source().await;

    let refused = w
        .service
        .delete(&w.team, "ci", &person(CAROL))
        .await
        .expect_err("Carol may not delete Dave's source");
    assert!(is_refused(&refused), "{refused:?}");

    let refused = w
        .service
        .register(&w.team, "ci", spec("carols-workflow"), &person(CAROL))
        .await
        .expect_err("Carol may not register over Dave's source");
    assert!(is_refused(&refused), "{refused:?}");

    let kept = w.service.get(&w.team, "ci").await.expect("still there");
    assert_eq!(kept.owner.sub, DAVE);
    assert_eq!(kept.spec.workflow, "ci");
    assert_eq!(w.stored("ci").await.as_deref(), Some(first.as_str()));
}

#[tokio::test]
async fn the_owner_and_a_teams_owner_or_admin_may_change_the_source() {
    let w = world(true);
    let first = w.daves_source().await;

    let daves = w
        .service
        .rotate_secret(&w.team, "ci", &person(DAVE), OldSecrets::default())
        .await
        .expect("Dave rotates his own source")
        .secret;
    assert_ne!(daves, first);
    assert_eq!(w.stored("ci").await.as_deref(), Some(daves.as_str()));

    let bobs = w
        .service
        .rotate_secret(&w.team, "ci", &person(BOB), OldSecrets::default())
        .await
        .expect("an admin rotates it")
        .secret;
    assert_eq!(w.stored("ci").await.as_deref(), Some(bobs.as_str()));

    w.service
        .register(&w.team, "ci", spec("ci"), &person(ALICE))
        .await
        .expect("the team's owner registers over it");

    w.service
        .delete(&w.team, "ci", &person(ALICE))
        .await
        .expect("the team's owner deletes it");
    assert!(w.service.get(&w.team, "ci").await.is_err());
}

/// An update by another person makes them the source's owner, so it makes a
/// new secret, answered to them once, and the old one no longer verifies
/// (aegis-architecture ITEM-329).
#[tokio::test]
async fn a_source_with_a_new_owner_has_a_new_secret() {
    let w = world(true);
    let first = w.daves_source().await;

    let (saved, answered) = w
        .service
        .register(&w.team, "ci", spec("ci"), &person(ALICE))
        .await
        .expect("the team's owner registers over it");

    assert_eq!(saved.owner.sub, ALICE);
    let new = answered.expect("the new owner is answered a new secret");
    assert_ne!(new, first);
    assert_eq!(w.stored("ci").await.as_deref(), Some(new.as_str()));
}

/// Another process that read the former owner's secret a moment ago verifies
/// with the new owner's at once (aegis-architecture ITEM-506).
#[tokio::test]
async fn a_new_owners_secret_counts_on_every_process_at_once() {
    let w = world(true);
    let first = w.daves_source().await;
    let other_secrets = SecretsManager::from_store(w.vault.clone(), Arc::new(EventBus::new(64)));
    let other = WebhookSourceService::new(w.sources.clone(), Arc::new(other_secrets));
    let read = current(&other, &w.team).await;
    assert_eq!(read, Some(first.into_bytes()));

    let (_, new) = w
        .service
        .register(&w.team, "ci", spec("ci"), &person(ALICE))
        .await
        .expect("the team's owner registers over it");

    let read = current(&other, &w.team).await;
    assert_eq!(read, new.map(String::into_bytes));
}

/// A delivery starts its run only as the owner its secret was made for: when
/// the source has another secret by then, or is gone, it starts nothing
/// (aegis-architecture ITEM-506).
#[tokio::test]
async fn a_delivery_runs_only_as_the_owner_its_secret_was_made_for() {
    let w = world(true);
    let first = w.daves_source().await;

    let delivery = DeliverySources::new(&w.service);
    let read = current(&delivery, &w.team).await;
    assert_eq!(read, Some(first.into_bytes()));
    let runs = delivery
        .verified(&w.team, "ci", 1)
        .await
        .expect("unchanged");
    assert_eq!(runs.owner.sub, DAVE);

    w.service
        .register(&w.team, "ci", spec("ci"), &person(ALICE))
        .await
        .expect("the team's owner registers over it");
    let refused = delivery.verified(&w.team, "ci", 1).await.unwrap_err();
    assert!(
        matches!(refused, WebhookSourceError::ChangedMeanwhile(_)),
        "{refused:?}"
    );

    // The next delivery reads the new secret, and runs as the new owner.
    let next = DeliverySources::new(&w.service);
    assert!(
        next.verified(&w.team, "ci", 1).await.is_err(),
        "not verified"
    );
    assert!(current(&next, &w.team).await.is_some());
    let runs = next.verified(&w.team, "ci", 1).await.expect("unchanged");
    assert_eq!(runs.owner.sub, ALICE);

    w.service
        .delete(&w.team, "ci", &person(ALICE))
        .await
        .expect("deleted");
    let gone = next.verified(&w.team, "ci", 1).await.unwrap_err();
    assert!(matches!(gone, WebhookSourceError::NotFound(_)), "{gone:?}");
}

/// A rotation that a former owner began before the source got its new owner
/// answers no secret, and changes nothing for the new one (ITEM-506).
#[tokio::test]
async fn a_rotation_that_a_new_owner_overtakes_answers_no_secret() {
    let w = world(true);
    w.daves_source().await;
    let daves = w.service.get(&w.team, "ci").await.unwrap();
    let (alices, new) = w
        .service
        .register(&w.team, "ci", spec("ci"), &person(ALICE))
        .await
        .expect("the team's owner registers over it");
    // Dave's rotation reads the source just before Alice's row is stored.
    *w.sources.0.lock().unwrap() = vec![daves];
    *w.sources.1.lock().unwrap() = Some(alices);

    let refused = w
        .service
        .rotate_secret(&w.team, "ci", &person(DAVE), OldSecrets::default())
        .await
        .expect_err("the source is no longer his");
    assert!(
        matches!(refused, WebhookSourceError::ChangedMeanwhile(_)),
        "{refused:?}"
    );
    assert_eq!(w.stored("ci").await, new);
}

/// A source whose owner stays the same keeps its secret when it is updated,
/// and the answer holds none.
#[tokio::test]
async fn a_source_its_own_owner_updates_keeps_its_secret() {
    let w = world(true);
    let first = w.daves_source().await;

    let (saved, answered) = w
        .service
        .register(&w.team, "ci", spec("another-workflow"), &person(DAVE))
        .await
        .expect("Dave updates his own source");

    assert_eq!(saved.spec.workflow, "another-workflow");
    assert_eq!(answered, None);
    assert_eq!(w.stored("ci").await.as_deref(), Some(first.as_str()));
}

/// An update that is refused leaves the owner and the secret as they were.
#[tokio::test]
async fn a_refused_update_leaves_the_owner_and_the_secret() {
    let w = world(true);
    let first = w.daves_source().await;

    let refused = w
        .service
        .register(&w.team, "ci", spec("ci"), &person(CAROL))
        .await
        .expect_err("Carol may not register over Dave's source");

    assert!(is_refused(&refused), "{refused:?}");
    let kept = w.service.get(&w.team, "ci").await.expect("still there");
    assert_eq!(kept.owner.sub, DAVE);
    assert_eq!(w.stored("ci").await.as_deref(), Some(first.as_str()));
}

#[tokio::test]
async fn unread_memberships_refuse_everyone_but_the_sources_owner() {
    let w = world(false);
    w.daves_source().await;

    for sub in [CAROL, ALICE] {
        let refused = w
            .service
            .rotate_secret(&w.team, "ci", &person(sub), OldSecrets::default())
            .await
            .expect_err("no team store: refused");
        assert!(is_refused(&refused), "{sub}: {refused:?}");
    }
    w.service
        .rotate_secret(&w.team, "ci", &person(DAVE), OldSecrets::default())
        .await
        .expect("the owner still rotates his own source");
}

#[tokio::test]
async fn a_person_changes_the_sources_of_their_own_workspace() {
    let w = world(false);
    let own = TenantId::for_consumer_user(DAVE).unwrap();
    w.service
        .register(&own, "ci", spec("ci"), &person(DAVE))
        .await
        .expect("registered");
    w.service
        .rotate_secret(&own, "ci", &person(DAVE), OldSecrets::default())
        .await
        .expect("rotated");
    w.service
        .delete(&own, "ci", &person(DAVE))
        .await
        .expect("deleted");
}

/// A delivery runs as the source's owner, so a source in a team's workspace
/// whose owner has left the team starts nothing more in it, as a schedule's
/// fire does (aegis-architecture ITEM-329; ADR-139's Update of 2026-12-17,
/// N26 (b), under Council directives section 487).
#[tokio::test]
async fn a_source_whose_owner_left_the_team_may_not_start_runs_in_it() {
    let w = world(true);
    w.daves_source().await;
    w.service
        .register(&w.team, "left", spec("ci"), &person(EVE))
        .await
        .expect("Eve registered it while she was a member");

    let eves = w.service.get(&w.team, "left").await.expect("Eve's source");
    assert_eq!(
        w.service.owner_left(&eves).await.as_deref(),
        Some("the owner is no longer a member of Night Shift")
    );
    let daves = w.service.get(&w.team, "ci").await.expect("Dave's source");
    assert_eq!(w.service.owner_left(&daves).await, None);
}

/// A node without teams starts a source's runs as before, and a person's
/// own workspace is no team's, so neither reads a membership.
#[tokio::test]
async fn without_teams_or_outside_a_team_a_sources_owner_is_not_checked() {
    let w = world(false);
    w.daves_source().await;
    let daves = w.service.get(&w.team, "ci").await.expect("Dave's source");
    assert_eq!(w.service.owner_left(&daves).await, None);

    let wired = world(true);
    let own = TenantId::for_consumer_user(EVE).unwrap();
    wired
        .service
        .register(&own, "ci", spec("ci"), &person(EVE))
        .await
        .expect("registered in her own workspace");
    let source = wired
        .service
        .get(&own, "ci")
        .await
        .expect("Eve's own source");
    assert_eq!(wired.service.owner_left(&source).await, None);
}

/// Whether a delivery to `ci` signed with `secret`, naming the version
/// `keyid` when one is given, verifies `minutes` from now.
async fn verifies(w: &World, secret: &str, keyid: Option<u32>, minutes: i64) -> bool {
    let body = "{}";
    let mut signature = compute_webhook_signature(body.as_bytes(), secret.as_bytes());
    if let Some(keyid) = keyid {
        signature.push_str(&format!(";keyid={keyid}"));
    }
    let delivery = axum::http::Request::builder()
        .uri("/v1/webhooks/ci")
        .header("X-Aegis-Signature", signature)
        .body(axum::body::Body::from(body))
        .unwrap();
    let at = chrono::Utc::now().timestamp() + minutes * 60;
    WebhookHmacGuard::from_request_at(delivery, &w.service, std::slice::from_ref(&w.team), at)
        .await
        .is_ok()
}

const A_DAY: i64 = 24 * 60;

/// ADR-068 D3: a sender still using the old secret is not cut off by a
/// rotation; the old secret ends by itself a day later, at the time the
/// person who rotated it was answered.
#[tokio::test]
async fn the_old_secret_verifies_for_a_day_after_a_rotation() {
    let w = world(true);
    let first = w.daves_source().await;

    let rotated = w
        .service
        .rotate_secret(&w.team, "ci", &person(DAVE), OldSecrets::default())
        .await
        .expect("rotated");

    let until = rotated.old_works_until.expect("the old one has an end");
    let left = until - chrono::Utc::now();
    assert!(left <= chrono::Duration::hours(24), "{left}");
    assert!(left > chrono::Duration::minutes(A_DAY - 1), "{left}");
    assert_eq!(rotated.version, 2);
    for minutes in [0, A_DAY - 1, A_DAY + 1] {
        assert!(verifies(&w, &rotated.secret, None, minutes).await);
    }
    assert!(verifies(&w, &first, None, 0).await);
    assert!(verifies(&w, &first, None, A_DAY - 1).await);
    assert!(!verifies(&w, &first, None, A_DAY + 1).await);
}

/// ADR-068 D3: the period is the caller's to choose, within its bounds. No
/// hours end the old secret, and more than a week is no choice.
#[tokio::test]
async fn a_rotation_names_the_hours_the_old_secret_verifies() {
    for hours in [1, 168] {
        let w = world(true);
        let first = w.daves_source().await;
        let old = OldSecrets::for_hours(hours).expect("within the bounds");

        let rotated = w
            .service
            .rotate_secret(&w.team, "ci", &person(DAVE), old)
            .await
            .expect("rotated");

        let end = i64::from(hours) * 60;
        assert!(verifies(&w, &first, None, end - 1).await, "{hours}");
        assert!(!verifies(&w, &first, None, end + 1).await, "{hours}");
        assert!(verifies(&w, &rotated.secret, None, end + 1).await);
    }
    assert_eq!(OldSecrets::for_hours(0), Some(OldSecrets::End));
    assert_eq!(OldSecrets::for_hours(24), Some(OldSecrets::default()));
    assert_eq!(OldSecrets::for_hours(169), None);
    assert_eq!(OldSecrets::for_hours(u32::MAX), None);
}

/// The time a rotation answers holds for every secret before it: one kept
/// for longer by an earlier rotation does not outlive it.
#[tokio::test]
async fn no_old_secret_outlives_the_end_a_rotation_answers() {
    let w = world(true);
    let first = w.daves_source().await;
    let mut secrets = Vec::new();
    for hours in [168, 1] {
        let old = OldSecrets::for_hours(hours).expect("within the bounds");
        let rotated = w
            .service
            .rotate_secret(&w.team, "ci", &person(DAVE), old)
            .await
            .expect("rotated");
        secrets.push(rotated.secret);
    }

    for old in [&first, &secrets[0]] {
        assert!(verifies(&w, old, None, 59).await);
        assert!(!verifies(&w, old, None, 61).await);
    }
    assert!(verifies(&w, &secrets[1], None, 61).await);
}

/// The rotation itself can end the secrets before.
#[tokio::test]
async fn a_rotation_can_end_the_old_secret_at_once() {
    let w = world(true);
    let first = w.daves_source().await;
    let second = w
        .service
        .rotate_secret(&w.team, "ci", &person(DAVE), OldSecrets::default())
        .await
        .expect("rotated");

    let third = w
        .service
        .rotate_secret(&w.team, "ci", &person(DAVE), OldSecrets::End)
        .await
        .expect("rotated again");

    assert_eq!(third.old_works_until, None);
    assert_eq!(third.version, 3);
    assert!(verifies(&w, &third.secret, None, 0).await);
    assert!(!verifies(&w, &second.secret, None, 0).await);
    assert!(!verifies(&w, &first, None, 0).await);
}

/// During the day the old secret can still be ended, without another
/// rotation: the current one stays as it is.
#[tokio::test]
async fn the_old_secret_can_be_ended_before_its_day_is_over() {
    let w = world(true);
    let first = w.daves_source().await;
    let rotated = w
        .service
        .rotate_secret(&w.team, "ci", &person(DAVE), OldSecrets::default())
        .await
        .expect("rotated");
    assert!(verifies(&w, &first, None, 0).await);

    let refused = w
        .service
        .end_old_secrets(&w.team, "ci", &person(CAROL))
        .await
        .expect_err("Carol may not change Dave's source");
    assert!(is_refused(&refused), "{refused:?}");
    assert!(verifies(&w, &first, None, 0).await);

    for _ in 0..2 {
        w.service
            .end_old_secrets(&w.team, "ci", &person(BOB))
            .await
            .expect("an admin ends it, and may ask twice");
    }
    assert!(!verifies(&w, &first, None, 0).await);
    assert!(verifies(&w, &rotated.secret, None, 0).await);
}

/// ADR-068 D3: at most three secrets of a source verify at a time; one more
/// rotation ends the oldest.
#[tokio::test]
async fn at_most_three_secrets_verify() {
    let w = world(true);
    let mut secrets = vec![w.daves_source().await];
    for _ in 0..3 {
        let rotated = w
            .service
            .rotate_secret(&w.team, "ci", &person(DAVE), OldSecrets::default())
            .await
            .expect("rotated");
        secrets.push(rotated.secret);
    }

    assert!(!verifies(&w, &secrets[0], None, 0).await);
    for secret in &secrets[1..] {
        assert!(verifies(&w, secret, None, 0).await);
    }
}

/// ADR-068 D3: a signature that names a version is held to that version.
#[tokio::test]
async fn a_signature_that_names_a_version_is_held_to_it() {
    let w = world(true);
    let first = w.daves_source().await;
    let rotated = w
        .service
        .rotate_secret(&w.team, "ci", &person(DAVE), OldSecrets::default())
        .await
        .expect("rotated");

    assert!(verifies(&w, &first, Some(1), 0).await);
    assert!(verifies(&w, &rotated.secret, Some(2), 0).await);
    assert!(!verifies(&w, &first, Some(2), 0).await);
    assert!(!verifies(&w, &rotated.secret, Some(1), 0).await);
    assert!(!verifies(&w, &rotated.secret, Some(3), 0).await);
    assert!(!verifies(&w, &first, Some(1), A_DAY + 1).await);
}

/// A delivery runs as the source's owner, so a source that gets a new owner
/// keeps no secret of the owner before.
#[tokio::test]
async fn a_new_owner_ends_every_old_secret() {
    let w = world(true);
    let first = w.daves_source().await;
    let second = w
        .service
        .rotate_secret(&w.team, "ci", &person(DAVE), OldSecrets::default())
        .await
        .expect("rotated");

    let (_, answered) = w
        .service
        .register(&w.team, "ci", spec("ci"), &person(ALICE))
        .await
        .expect("the team's owner registers over it");

    let new = answered.expect("a new secret");
    assert!(verifies(&w, &new, None, 0).await);
    assert!(!verifies(&w, &first, None, 0).await);
    assert!(!verifies(&w, &second.secret, None, 0).await);
}

/// A delivery starts its run only while the secret it was verified with is
/// still one of the source's in the store, whatever this process has cached.
#[tokio::test]
async fn a_delivery_runs_only_while_its_secret_is_stored() {
    let w = world(true);
    let first = w.daves_source().await;
    let other_secrets = SecretsManager::from_store(w.vault.clone(), Arc::new(EventBus::new(64)));
    let other = WebhookSourceService::new(w.sources.clone(), Arc::new(other_secrets));
    let delivery = DeliverySources::new(&other);
    let read = current(&delivery, &w.team).await;
    assert_eq!(read, Some(first.into_bytes()));

    w.service
        .rotate_secret(&w.team, "ci", &person(DAVE), OldSecrets::default())
        .await
        .expect("rotated");
    let kept = delivery.verified(&w.team, "ci", 1).await;
    assert!(kept.is_ok(), "{:?}", kept.err());

    w.service
        .rotate_secret(&w.team, "ci", &person(DAVE), OldSecrets::End)
        .await
        .expect("rotated again");
    let refused = delivery.verified(&w.team, "ci", 1).await.unwrap_err();
    assert!(
        matches!(refused, WebhookSourceError::ChangedMeanwhile(_)),
        "{refused:?}"
    );
}

/// Two people act at the same moment through two orchestrator processes: one
/// ends the old secret, the other rotates and keeps it. The ended secret
/// stays ended; the one the first was answered is the old one that is kept.
#[tokio::test]
async fn a_rotation_keeps_what_another_process_stored_meanwhile() {
    let store = Arc::new(SharedStore::default());
    let w = world_on(store.clone(), true);
    let ended = w.daves_source().await;
    *store.meanwhile.lock().unwrap() = Some(ended_by_another_process());

    let rotated = w
        .service
        .rotate_secret(&w.team, "ci", &person(DAVE), OldSecrets::default())
        .await
        .expect("rotated");

    assert!(!verifies(&w, &ended, None, 0).await);
    assert!(verifies(&w, OTHER_SECRET, Some(2), 0).await);
    assert!(verifies(&w, &rotated.secret, Some(3), 0).await);
}

/// The same for ending the old secrets: the current one that another process
/// stored meanwhile stays the current one.
#[tokio::test]
async fn ending_old_secrets_keeps_what_another_process_stored_meanwhile() {
    let store = Arc::new(SharedStore::default());
    let w = world_on(store.clone(), true);
    let first = w.daves_source().await;
    let second = w
        .service
        .rotate_secret(&w.team, "ci", &person(DAVE), OldSecrets::default())
        .await
        .expect("rotated");
    *store.meanwhile.lock().unwrap() = Some(ended_by_another_process());

    w.service
        .end_old_secrets(&w.team, "ci", &person(DAVE))
        .await
        .expect("ended");

    assert!(!verifies(&w, &first, None, 0).await);
    assert!(!verifies(&w, &second.secret, None, 0).await);
    assert!(verifies(&w, OTHER_SECRET, None, 0).await);
}

const OTHER_SECRET: &str = "answered-by-the-other-process";

/// What another process stores when it rotates and ends every old secret.
fn ended_by_another_process() -> Fields {
    [
        ("secret", OTHER_SECRET),
        ("version", "2"),
        ("old_secrets", "[]"),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_string(), SensitiveString::new(value.to_string())))
    .collect()
}

/// What a rotation answers is never printed with its secret in it.
#[tokio::test]
async fn a_rotated_secret_is_not_in_its_debug_text() {
    let w = world(true);
    w.daves_source().await;
    let rotated = w
        .service
        .rotate_secret(&w.team, "ci", &person(DAVE), OldSecrets::default())
        .await
        .expect("rotated");
    assert!(!format!("{rotated:?}").contains(&rotated.secret));
}

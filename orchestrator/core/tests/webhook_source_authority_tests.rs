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

use std::sync::{Arc, Mutex};

use aegis_orchestrator_core::application::webhook_source_service::{
    secret_path, DeliverySources, WebhookSourceError, WebhookSourceService,
};
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
use aegis_orchestrator_core::domain::repository::RepositoryError;
use aegis_orchestrator_core::domain::secrets::AccessContext;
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
use aegis_orchestrator_core::presentation::webhook_guard::WebhookSecretProvider;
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

struct World {
    service: WebhookSourceService,
    sources: Arc<Sources>,
    vault: Arc<TestSecretStore>,
    secrets: Arc<SecretsManager>,
    team: TenantId,
}

/// A team with `ALICE` its owner, `BOB` an admin, `CAROL` and `DAVE`
/// plain members; with `wired` false the service has no team store, as a
/// node whose memberships cannot be read.
fn world(wired: bool) -> World {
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
    let vault = Arc::new(TestSecretStore::new());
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

fn is_refused(e: &WebhookSourceError) -> bool {
    matches!(e, WebhookSourceError::Forbidden(_))
}

#[tokio::test]
async fn a_member_cannot_rotate_another_members_source_secret() {
    let w = world(true);
    let first = w.daves_source().await;

    let refused = w
        .service
        .rotate_secret(&w.team, "ci", &person(CAROL))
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
        .rotate_secret(&w.team, "ci", &person(DAVE))
        .await
        .expect("Dave rotates his own source");
    assert_ne!(daves, first);
    assert_eq!(w.stored("ci").await.as_deref(), Some(daves.as_str()));

    let bobs = w
        .service
        .rotate_secret(&w.team, "ci", &person(BOB))
        .await
        .expect("an admin rotates it");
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
    let read = other.get_secret(&w.team, "ci").await;
    assert_eq!(read, Some(first.into_bytes()));

    let (_, new) = w
        .service
        .register(&w.team, "ci", spec("ci"), &person(ALICE))
        .await
        .expect("the team's owner registers over it");

    let read = other.get_secret(&w.team, "ci").await;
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
    let read = delivery.get_secret(&w.team, "ci").await;
    assert_eq!(read, Some(first.into_bytes()));
    let runs = delivery.verified(&w.team, "ci").await.expect("unchanged");
    assert_eq!(runs.owner.sub, DAVE);

    w.service
        .register(&w.team, "ci", spec("ci"), &person(ALICE))
        .await
        .expect("the team's owner registers over it");
    let refused = delivery.verified(&w.team, "ci").await.unwrap_err();
    assert!(
        matches!(refused, WebhookSourceError::ChangedMeanwhile(_)),
        "{refused:?}"
    );

    // The next delivery reads the new secret, and runs as the new owner.
    let next = DeliverySources::new(&w.service);
    assert!(next.verified(&w.team, "ci").await.is_err(), "not verified");
    assert!(next.get_secret(&w.team, "ci").await.is_some());
    let runs = next.verified(&w.team, "ci").await.expect("unchanged");
    assert_eq!(runs.owner.sub, ALICE);

    w.service
        .delete(&w.team, "ci", &person(ALICE))
        .await
        .expect("deleted");
    let gone = next.verified(&w.team, "ci").await.unwrap_err();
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
        .rotate_secret(&w.team, "ci", &person(DAVE))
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
            .rotate_secret(&w.team, "ci", &person(sub))
            .await
            .expect_err("no team store: refused");
        assert!(is_refused(&refused), "{sub}: {refused:?}");
    }
    w.service
        .rotate_secret(&w.team, "ci", &person(DAVE))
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
        .rotate_secret(&own, "ci", &person(DAVE))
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

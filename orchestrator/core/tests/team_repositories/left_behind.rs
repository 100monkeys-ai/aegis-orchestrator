// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A repository whose person is no longer a member of its team
//!
//! AEGIS ADR-136, second Update of 2026-12-30: an active owner or admin of
//! the team sees it and removes it. A child module of
//! `repository_by_url_tests`, whose fixture it uses. What the PostgreSQL
//! store decides is in `left_behind_repositories_postgres`.
//!
//! | Scenario | Test |
//! |---|---|
//! | What an owner and an admin see | `an_owner_and_an_admin_see_a_former_members_repository_and_nothing_of_its_credential` |
//! | An address in SSH's short form | `an_ssh_address_is_shown_without_its_user` |
//! | An active member's repository | `an_active_members_repository_is_neither_listed_nor_removed` |
//! | Everybody else | `nobody_but_an_owner_or_admin_of_the_team_sees_or_removes_one` |
//! | Removing it, the credential kept | `removing_one_deletes_its_entry_and_begins_to_delete_its_files` |
//! | Its files are gone already | `one_whose_files_are_gone_is_removed` |
//! | An address with a query or a fragment | `an_address_is_shown_without_its_query_and_fragment` |
//! | An address that can be read in two ways | `an_address_that_names_two_hosts_is_not_shown` |
//! | A run that was not prepared | `a_run_that_was_not_prepared_uses_nothing` |
//! | The entry goes as a refresh begins | `a_refresh_does_not_bring_back_an_entry_that_is_gone` |
//! | The entry goes while a clone runs | `a_clone_does_not_bring_back_an_entry_that_goes_while_it_runs` |
//! | The entry goes during a commit, a push or a landing | `what_was_done_is_told_although_the_entry_has_gone` |
//! | The membership alone cannot be read | `a_repository_is_not_used_when_its_persons_membership_cannot_be_read` |
//! | A run's later mounts | `a_run_mounts_a_repository_only_while_its_person_is_a_member` |
//! | Each change between two mounts | `a_later_mount_is_refused_for_good_only_when_the_team_could_be_read` |
//! | A container step's mounts | `a_container_step_mounts_a_repository_only_while_its_person_is_a_member` |
//! | A run this process does not know of uses it | `one_a_run_uses_is_not_removed_until_the_run_has_ended` |
//! | The use cannot be recorded | `a_run_whose_use_cannot_be_recorded_is_not_prepared` |
//! | It is being cloned or refreshed | `one_being_cloned_or_refreshed_is_not_removed` |
//! | Members cannot be read | `nothing_is_listed_or_removed_when_the_team_cannot_be_read` |

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use super::*;
use aegis_orchestrator_core::application::git_repo_service::LeftBehindError;
use aegis_orchestrator_core::application::run_container_step::{
    StepRepositories, WorkflowRunRepositories,
};
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::left_behind_repository::{LeftBehindStore, Removal};
use aegis_orchestrator_core::domain::repository::WorkflowExecutionRepository;
use aegis_orchestrator_core::domain::team::{
    Membership, MembershipRepository, MembershipRole, Team, TeamId, TeamRepository, TeamSlug,
    TeamStatus,
};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::workflow::WorkflowExecution;

/// The team's owner, an admin and a plain member, throughout.
const OWNER: &str = "team-owner-sub";
const ADMIN: &str = "admin-sub";
const MEMBER: &str = "member-sub";
/// The reason of a failure, which can speak of the credential.
const REASON: &str = "the credential was refused";
const NOT_NOW: &str = "This repository cannot be used in this workspace now.";

/// The team, its members and which run uses what, as the database holds
/// them: every process reads the same.
struct Stored {
    team: Team,
    members: RwLock<Vec<String>>,
    /// The fixture's bindings, set once it is made.
    bindings: OnceLock<Arc<Bindings>>,
    /// The fixture's volumes, set with its bindings.
    volumes: OnceLock<Arc<InMemoryVolumeRepository>>,
    holds: Mutex<HashSet<(GitRepoBindingId, uuid::Uuid)>>,
    down: AtomicBool,
    /// Only the recording of a run's use fails.
    no_holds: AtomicBool,
    /// Only whether somebody is a member cannot be read; the team can.
    membership_unread: AtomicBool,
    suspended: AtomicBool,
    team_gone: AtomicBool,
    /// The entry that goes when a membership is next read, as another node
    /// would remove it.
    goes_next: Mutex<Option<GitRepoBindingId>>,
}

impl Stored {
    fn person_leaves(&self) {
        self.members.write().unwrap().retain(|m| m != PERSON);
    }

    fn goes_down(&self) {
        self.down.store(true, Ordering::SeqCst);
    }

    fn run_ended(&self, run: uuid::Uuid) {
        self.holds.lock().unwrap().retain(|(_, held)| *held != run);
    }

    fn read(&self) -> Result<(), RepositoryError> {
        match self.down.load(Ordering::SeqCst) {
            true => Err(RepositoryError::Database("the store is down".to_string())),
            false => Ok(()),
        }
    }

    fn is_member(&self, person: &str) -> bool {
        self.members.read().unwrap().iter().any(|m| m == person)
    }

    fn manages(&self, person: &str) -> bool {
        [OWNER, ADMIN].contains(&person) && self.is_member(person)
    }
}

#[async_trait]
impl TeamRepository for Stored {
    async fn save(&self, _: &Team) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn find_by_id(&self, _: &TeamId) -> Result<Option<Team>, RepositoryError> {
        Ok(None)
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
        self.read()?;
        if self.team_gone.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let mut team = self.team.clone();
        if self.suspended.load(Ordering::SeqCst) {
            team.status = TeamStatus::Suspended;
        }
        Ok(Some(team).filter(|team| &team.tenant_id == tenant_id))
    }
    async fn delete(&self, _: &TeamId) -> Result<(), RepositoryError> {
        Ok(())
    }
}

#[async_trait]
impl MembershipRepository for Stored {
    async fn save(&self, _: &Membership) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn find_by_team(&self, _: &TeamId) -> Result<Vec<Membership>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn find_by_user(&self, _: &str) -> Result<Vec<Membership>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn find_active_for_user(&self, user: &str) -> Result<Vec<Membership>, RepositoryError> {
        self.read()?;
        if !self.is_member(user) {
            return Ok(Vec::new());
        }
        let role = match user {
            OWNER => MembershipRole::Owner,
            ADMIN => MembershipRole::Admin,
            _ => MembershipRole::Member,
        };
        Ok(vec![Membership::new_active(
            self.team.id,
            user.to_string(),
            role,
        )])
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
        self.read()?;
        if self.membership_unread.load(Ordering::SeqCst) {
            return Err(RepositoryError::Database("not read".to_string()));
        }
        let goes = self.goes_next.lock().unwrap().take();
        if let Some(id) = goes {
            let bindings = self.bindings.get().expect("the fixture's bindings");
            bindings.delete(&id).await?;
        }
        Ok(&self.team.id == team_id && self.is_member(user_id))
    }
    async fn count_active(&self, _: &TeamId) -> Result<u32, RepositoryError> {
        Ok(0)
    }
    async fn revoke(&self, _: &TeamId, _: &str) -> Result<(), RepositoryError> {
        Ok(())
    }
}

#[async_trait]
impl LeftBehindStore for Stored {
    async fn find_by_tenant(
        &self,
        tenant: &TenantId,
    ) -> Result<Vec<GitRepoBinding>, RepositoryError> {
        self.read()?;
        let all = self.bindings.get().expect("the fixture's bindings").all();
        Ok(all.into_iter().filter(|b| &b.tenant_id == tenant).collect())
    }

    async fn record_hold(
        &self,
        run: uuid::Uuid,
        held: &[GitRepoBindingId],
    ) -> Result<(), RepositoryError> {
        self.read()?;
        if self.no_holds.load(Ordering::SeqCst) {
            return Err(RepositoryError::Database("not recorded".to_string()));
        }
        let mut holds = self.holds.lock().unwrap();
        holds.extend(held.iter().map(|id| (*id, run)));
        Ok(())
    }

    async fn drop_holds(
        &self,
        run: uuid::Uuid,
        ids: &[GitRepoBindingId],
    ) -> Result<(), RepositoryError> {
        self.read()?;
        let mut holds = self.holds.lock().unwrap();
        holds.retain(|(id, held)| *held != run || !ids.contains(id));
        Ok(())
    }

    async fn remove(
        &self,
        id: &GitRepoBindingId,
        tenant: &TenantId,
        team: &TeamId,
        owner: &str,
        manager: &str,
        _: Duration,
    ) -> Result<Removal, RepositoryError> {
        self.read()?;
        if !self.manages(manager) {
            return Ok(Removal::NotManager);
        }
        let bindings = self.bindings.get().expect("the fixture's bindings");
        let found = bindings
            .find_by_id(id)
            .await?
            .filter(|b| &b.tenant_id == tenant && &self.team.id == team);
        let Some(binding) = found.filter(|_| !self.is_member(owner)) else {
            return Ok(Removal::NotThere);
        };
        let held = self.holds.lock().unwrap().iter().any(|(b, _)| b == id);
        if held || in_flight(&binding.status) {
            return Ok(Removal::InUse);
        }
        bindings.delete(id).await?;
        let volumes = self.volumes.get().expect("the fixture's volumes");
        if let Some(mut volume) = volumes.find_by_id(binding.volume_id).await? {
            if volume.can_delete() {
                volume.status = VolumeStatus::Deleting;
                volumes.save(&volume).await?;
            }
        }
        Ok(Removal::Removed)
    }
}

/// The fixture in the workspace of an active team, with `PERSON` a member.
async fn in_a_team() -> (Fixture, Arc<Stored>) {
    let team = Team::provision(
        "Platform".to_string(),
        OWNER.to_string(),
        TenantTier::Business,
    )
    .expect("a team");
    let tenant = team.tenant_id.clone();
    let stored = Arc::new(Stored {
        team,
        members: RwLock::new([OWNER, ADMIN, MEMBER, PERSON].map(String::from).to_vec()),
        bindings: OnceLock::new(),
        volumes: OnceLock::new(),
        holds: Mutex::default(),
        down: AtomicBool::new(false),
        no_holds: AtomicBool::new(false),
        membership_unread: AtomicBool::new(false),
        suspended: AtomicBool::new(false),
        team_gone: AtomicBool::new(false),
        goes_next: Mutex::default(),
    });
    let teams = stored.clone() as Arc<dyn TeamRepository>;
    let memberships = stored.clone() as Arc<dyn MembershipRepository>;
    let left_behind = stored.clone() as Arc<dyn LeftBehindStore>;
    let fx = fixture_in(tenant, |service| {
        service
            .with_team_members(teams, memberships)
            .with_left_behind_store(left_behind)
    })
    .await;
    assert!(stored.bindings.set(fx.bindings.clone()).is_ok());
    assert!(stored.volumes.set(fx.volume_repo.clone()).is_ok());
    (fx, stored)
}

/// A repository of the person's in the team, with a credential, a note and
/// user info in its address, whose person is no longer a member.
async fn left_behind(fx: &Fixture, stored: &Stored) -> (GitRepoBindingId, CredentialBindingId) {
    let credential = fx.credential("github", CredentialStatus::Active).await;
    let id = fx.existing_binding(URL, "main", "repo").await;
    change(fx, &id, |binding| {
        binding.credential_binding_id = Some(credential);
        binding.note = Some("a note of its person's".to_string());
        binding.repo_url = URL
            .replacen("https://", "https://someone:Qx7-part@", 1)
            .into();
        binding.status = GitRepoStatus::Failed {
            error: REASON.to_string(),
        };
    });
    stored.person_leaves();
    (id, credential)
}

fn change(fx: &Fixture, id: &GitRepoBindingId, to: impl FnOnce(&mut GitRepoBinding)) {
    to(fx
        .bindings
        .bindings
        .write()
        .unwrap()
        .get_mut(id)
        .expect("the binding"));
}

/// A repository of the person's, cloned, and an entry of a run naming it.
async fn cloned(fx: &Fixture) -> (GitRepoBindingId, RunRepository) {
    let github = fx.credential("github", CredentialStatus::Active).await;
    let entry = fx
        .resolve(
            json!([{ "url": URL }]),
            ServerChoice::Bindings(vec![github]),
        )
        .await
        .unwrap_or_else(|e| panic!("a repository in an active team was refused: {e:?}"))
        .remove(0);
    (entry.binding_id, entry)
}

#[tokio::test]
async fn an_owner_and_an_admin_see_a_former_members_repository_and_nothing_of_its_credential() {
    let (fx, stored) = in_a_team().await;
    let (id, _) = left_behind(&fx, &stored).await;
    let binding = fx.bindings.get(&id);

    for manager in [OWNER, ADMIN] {
        let seen = fx
            .service
            .left_behind(&fx.tenant, manager)
            .await
            .unwrap_or_else(|e| panic!("{manager} was refused: {e}"));
        assert_eq!(seen.len(), 1, "{manager}: {seen:?}");
        assert_eq!(seen[0].id, id);
        assert_eq!(seen[0].label, "repo");
        assert_eq!(seen[0].address, URL);
        assert_eq!(seen[0].added_by, PERSON);
        assert_eq!(seen[0].added_at, binding.created_at);
        assert_eq!(seen[0].state, "failed");
    }
}

#[tokio::test]
async fn an_ssh_address_is_shown_without_its_user() {
    let (fx, stored) = in_a_team().await;
    let (id, _) = left_behind(&fx, &stored).await;
    change(&fx, &id, |binding| {
        binding.repo_url = "git@github.com:org/repo.git".into();
    });

    let seen = fx
        .service
        .left_behind(&fx.tenant, OWNER)
        .await
        .expect("the owner's list");

    assert_eq!(seen[0].address, "github.com:org/repo.git");
}

/// Neither says where the repository is, and either can hold a secret under
/// any name.
#[tokio::test]
async fn an_address_is_shown_without_its_query_and_fragment() {
    let (fx, stored) = in_a_team().await;
    let (id, _) = left_behind(&fx, &stored).await;

    for (held, shown) in [
        (format!("{URL}?pat=Qx7-part"), URL),
        (format!("{URL}#Qx7-part"), URL),
        (
            "git@github.com:org/repo.git?token=Qx7-part".to_string(),
            "github.com:org/repo.git",
        ),
    ] {
        change(&fx, &id, |binding| binding.repo_url = held.as_str().into());
        let seen = fx
            .service
            .left_behind(&fx.tenant, OWNER)
            .await
            .expect("the owner's list");
        assert_eq!(seen[0].address, shown, "{held}");
    }
}

/// Behind an '@' that follows the end of the host, what looks like the host
/// may be user info; one stored before such addresses were refused is kept.
#[tokio::test]
async fn an_address_that_names_two_hosts_is_not_shown() {
    let (fx, stored) = in_a_team().await;
    let (id, _) = left_behind(&fx, &stored).await;

    for held in [
        "https://Qx7-part?x@github.com/org/repo.git",
        "https://Qx7-part#x@github.com/org/repo.git",
        "https://Qx7/part@github.com/org/repo.git",
        "https://Qx7\\part@github.com/org/repo.git",
        "git@github.com:org/repo.git?token=Qx7@part",
    ] {
        change(&fx, &id, |binding| binding.repo_url = held.into());
        let seen = fx
            .service
            .left_behind(&fx.tenant, OWNER)
            .await
            .expect("the owner's list");
        assert_eq!(seen[0].address, "[unparseable-url]", "{held}");
    }
}

#[tokio::test]
async fn an_active_members_repository_is_neither_listed_nor_removed() {
    let (fx, _stored) = in_a_team().await;
    let id = fx.existing_binding(URL, "main", "repo").await;

    assert_eq!(
        fx.service.left_behind(&fx.tenant, OWNER).await,
        Ok(Vec::new())
    );
    assert_eq!(
        fx.service.remove_left_behind(&id, &fx.tenant, OWNER).await,
        Err(LeftBehindError::NotFound)
    );
    assert_eq!(fx.bindings.get(&id).label, "repo");
    let volume = fx.bindings.get(&id).volume_id;
    assert!(fx.volume_repo.find_by_id(volume).await.unwrap().is_some());
}

#[tokio::test]
async fn nobody_but_an_owner_or_admin_of_the_team_sees_or_removes_one() {
    let (fx, stored) = in_a_team().await;
    let (id, _) = left_behind(&fx, &stored).await;
    let elsewhere = TeamSlug::new(TeamId::new())
        .to_tenant_id()
        .expect("another team's workspace");
    let own = TenantId::for_consumer_user(OWNER).expect("a personal workspace");

    for (who, tenant) in [
        (MEMBER, &fx.tenant),
        (PERSON, &fx.tenant),
        ("a-stranger", &fx.tenant),
        ("", &fx.tenant),
        (OWNER, &elsewhere),
        (OWNER, &own),
    ] {
        assert_eq!(
            fx.service.left_behind(tenant, who).await,
            Err(LeftBehindError::NotTeamManager),
            "{who} in {tenant}"
        );
        assert_eq!(
            fx.service.remove_left_behind(&id, tenant, who).await,
            Err(LeftBehindError::NotTeamManager),
            "{who} in {tenant}"
        );
    }
    assert_eq!(fx.bindings.all().len(), 1, "the repository was removed");
}

#[tokio::test]
async fn removing_one_deletes_its_entry_and_begins_to_delete_its_files() {
    let (fx, stored) = in_a_team().await;
    let (id, credential) = left_behind(&fx, &stored).await;
    let volume = fx.bindings.get(&id).volume_id;

    assert_eq!(
        fx.service.remove_left_behind(&id, &fx.tenant, ADMIN).await,
        Ok(true)
    );

    assert!(fx.bindings.all().is_empty(), "its entry is still there");
    let files = fx.volume_repo.find_by_id(volume).await.unwrap();
    assert_eq!(
        files.map(|volume| volume.status),
        Some(VolumeStatus::Deleting),
        "the clean-up of volumes does not know that its files are to go"
    );
    let kept = fx.credentials.find_by_id(&credential).await.unwrap();
    assert!(
        kept.is_some_and(|c| c.status == CredentialStatus::Active),
        "the credential was changed"
    );
    assert_eq!(fx.runner.steps(), 0, "a git step ran");
    assert_eq!(
        fx.service.remove_left_behind(&id, &fx.tenant, ADMIN).await,
        Err(LeftBehindError::NotFound)
    );
}

/// Its volume's record stays when its files are deleted, so the entry can
/// outlive them; the deletion is not asked for again. Only files that are not
/// deleted yet are answered as still to go.
#[tokio::test]
async fn one_whose_files_are_gone_is_removed() {
    for status in [VolumeStatus::Deleting, VolumeStatus::Deleted] {
        let (fx, stored) = in_a_team().await;
        let (id, _) = left_behind(&fx, &stored).await;
        let volume_id = fx.bindings.get(&id).volume_id;
        let mut volume = fx.volume_repo.find_by_id(volume_id).await.unwrap().unwrap();
        volume.status = status;
        fx.volume_repo.save(&volume).await.unwrap();

        assert_eq!(
            fx.service.remove_left_behind(&id, &fx.tenant, ADMIN).await,
            Ok(status == VolumeStatus::Deleting),
            "{status:?}"
        );
        assert!(fx.bindings.all().is_empty(), "{status:?}: its entry stayed");
        let kept = fx.volume_repo.find_by_id(volume_id).await.unwrap();
        assert!(kept.is_some(), "{status:?}: its files were deleted again");
    }
}

/// The process forgets the run, as a restart does or as another node never
/// knew of it. The store still says that the run uses the repository.
#[tokio::test]
async fn one_a_run_uses_is_not_removed_until_the_run_has_ended() {
    let (fx, stored) = in_a_team().await;
    let (id, entry) = cloned(&fx).await;
    let volume = fx.bindings.get(&id).volume_id;
    let run = uuid::Uuid::new_v4();
    fx.service
        .prepare_for_run(&fx.tenant, Some(PERSON), run, &[entry])
        .await
        .unwrap_or_else(|e| panic!("a run in an active team was refused: {e:?}"));
    stored.person_leaves();

    for known in [true, false] {
        if !known {
            fx.service.release_run(run);
        }
        assert_eq!(
            fx.service.remove_left_behind(&id, &fx.tenant, ADMIN).await,
            Err(LeftBehindError::InUse),
            "this process knows of the run: {known}"
        );
        assert_eq!(fx.bindings.all().len(), 1, "the repository was removed");
        let files = fx.volume_repo.find_by_id(volume).await.unwrap();
        assert!(files.is_some(), "the files of a run were deleted");
    }

    stored.run_ended(run);
    assert_eq!(
        fx.service.remove_left_behind(&id, &fx.tenant, ADMIN).await,
        Ok(true)
    );
}

#[tokio::test]
async fn a_run_whose_use_cannot_be_recorded_is_not_prepared() {
    let (fx, stored) = in_a_team().await;
    let (id, entry) = cloned(&fx).await;
    let steps = fx.runner.steps();
    stored.no_holds.store(true, Ordering::SeqCst);

    let prepared = fx
        .service
        .prepare_for_run(&fx.tenant, Some(PERSON), uuid::Uuid::new_v4(), &[entry])
        .await;

    assert!(prepared.is_err(), "the run was prepared: {prepared:?}");
    assert_eq!(fx.runner.steps(), steps, "a git step ran");
    assert_eq!(fx.service.run_holding(&id), None, "the hold stayed");
}

/// Its checkout fails, so the run never starts and nothing ends it.
#[tokio::test]
async fn a_run_that_was_not_prepared_uses_nothing() {
    let (fx, stored) = in_a_team().await;
    let (id, entry) = cloned(&fx).await;
    std::fs::remove_dir_all(&fx.bare).expect("the git host's repository");

    let prepared = fx
        .service
        .prepare_for_run(&fx.tenant, Some(PERSON), uuid::Uuid::new_v4(), &[entry])
        .await;

    assert!(prepared.is_err(), "the run was prepared: {prepared:?}");
    assert!(stored.holds.lock().unwrap().is_empty(), "its use stayed");
    stored.person_leaves();
    assert_eq!(
        fx.service.remove_left_behind(&id, &fx.tenant, ADMIN).await,
        Ok(true)
    );
}

/// The entry is removed after the refresh has read it and before it stores
/// its first change.
#[tokio::test]
async fn a_refresh_does_not_bring_back_an_entry_that_is_gone() {
    let (fx, stored) = in_a_team().await;
    let (id, _) = cloned(&fx).await;
    let steps = fx.runner.steps();
    *stored.goes_next.lock().unwrap() = Some(id);

    let refreshed = fx.service.refresh_repo(&id, &fx.tenant, PERSON).await;

    assert!(
        refreshed.is_err(),
        "a repository that is gone was refreshed"
    );
    assert!(fx.bindings.all().is_empty(), "its entry came back");
    assert_eq!(fx.runner.steps(), steps, "a git step ran");
}

/// The entry is removed after the clone has begun and before it ends.
#[tokio::test]
async fn a_clone_does_not_bring_back_an_entry_that_goes_while_it_runs() {
    let (fx, stored) = in_a_team().await;
    let (id, _) = cloned(&fx).await;
    *stored.goes_next.lock().unwrap() = Some(id);

    let cloned_again = fx.service.clone_repo(&id).await;

    assert!(
        cloned_again.is_err(),
        "a repository that is gone was cloned"
    );
    assert!(fx.bindings.all().is_empty(), "its entry came back");
}

/// `run` commits what is changed in the tree of its repository `id`.
async fn commit(fx: &Fixture, run: uuid::Uuid, id: &GitRepoBindingId) -> Result<(), String> {
    fx.service
        .commit_for_run(
            run,
            id,
            &fx.tenant,
            PERSON,
            "a change",
            "A",
            "a@example.invalid",
        )
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The entry is removed while the git step runs: after it was read, and
/// before its change is stored. What the step did is not undone.
#[tokio::test]
async fn what_was_done_is_told_although_the_entry_has_gone() {
    const COMMIT: &str = "commit was made";
    const PUSH: &str = "branch was pushed";
    const LANDING: &str = "branch was landed";
    for done in [COMMIT, PUSH, LANDING] {
        let (fx, _stored) = in_a_team().await;
        let (id, entry) = cloned(&fx).await;
        let run = uuid::Uuid::new_v4();
        fx.service
            .prepare_for_run(&fx.tenant, Some(PERSON), run, &[entry])
            .await
            .unwrap_or_else(|e| panic!("a run in an active team was refused: {e:?}"));
        let branch = aegis_orchestrator_core::domain::git_repo::default_work_branch(run);
        let tree = fx.workspace.join("repo");
        std::fs::write(tree.join("CHANGE.md"), "a change\n").unwrap();
        if done != COMMIT {
            assert_eq!(commit(&fx, run, &id).await, Ok(()), "before: {done}");
        }
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        fx.runner
            .set_mode(StepMode::Gated(started.clone(), release.clone()));

        let asked = async {
            match done {
                COMMIT => commit(&fx, run, &id).await,
                PUSH => fx
                    .service
                    .push_for_run(run, &id, &fx.tenant, PERSON, &branch)
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string()),
                _ => fx
                    .service
                    .land_for_run(run, &id, &fx.tenant, PERSON, &branch)
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string()),
            }
        };
        let goes = async {
            started.notified().await;
            fx.bindings.delete(&id).await.unwrap();
            release.add_permits(8);
        };
        let both = async { tokio::join!(asked, goes).0 };
        let told = tokio::time::timeout(Duration::from_secs(60), both)
            .await
            .unwrap_or_else(|_| panic!("{done}: its git step did not run"));

        assert_eq!(
            told,
            Err(format!(
                "The {done}, but this repository has since been removed from this workspace."
            ))
        );
        assert!(fx.bindings.all().is_empty(), "{done}: its entry came back");
        let (place, at) = match done {
            COMMIT => (&tree, "HEAD".to_string()),
            PUSH => (&fx.bare, format!("refs/heads/{branch}")),
            _ => (&fx.bare, "refs/heads/main".to_string()),
        };
        assert_eq!(
            git(place, &["log", "-1", "--format=%s", &at]),
            "a change",
            "{done}: it was not"
        );
    }
}

#[tokio::test]
async fn a_repository_is_not_used_when_its_persons_membership_cannot_be_read() {
    let (fx, stored) = in_a_team().await;
    let (id, _) = cloned(&fx).await;
    let steps = fx.runner.steps();
    stored.membership_unread.store(true, Ordering::SeqCst);

    let refreshed = fx.service.refresh_repo(&id, &fx.tenant, PERSON).await;
    let cloned_again = fx.service.clone_repo(&id).await;

    for (what, answer) in [("a refresh", refreshed), ("a clone", cloned_again)] {
        let told = answer.map_err(|e| e.to_string());
        assert_eq!(told, Err(NOT_NOW.to_string()), "{what}");
    }
    assert_eq!(fx.runner.steps(), steps, "a git step ran");
}

/// Each state of a run mounts its repositories again.
#[tokio::test]
async fn a_run_mounts_a_repository_only_while_its_person_is_a_member() {
    let (fx, stored) = in_a_team().await;
    let (_, entry) = cloned(&fx).await;
    let run = uuid::Uuid::new_v4();
    let entries = fx
        .service
        .prepare_for_run(&fx.tenant, Some(PERSON), run, &[entry])
        .await
        .unwrap_or_else(|e| panic!("a run in an active team was refused: {e:?}"));
    let mounted = fx
        .service
        .mounts_for_run(&fx.tenant, Some(PERSON), run, &entries)
        .await;
    assert_eq!(mounted.map(|mounts| mounts.len()).ok(), Some(1));

    stored.person_leaves();
    let refused = fx
        .service
        .mounts_for_run(&fx.tenant, Some(PERSON), run, &entries)
        .await;

    let told = refused.map(|_| ()).map_err(|e| e.to_string());
    assert_eq!(told, Err(NOT_NOW.to_string()));
}

/// What can change between two states of a run. A team or a membership that
/// cannot be read is a failure, which can pass; the person is told the same.
#[tokio::test]
async fn a_later_mount_is_refused_for_good_only_when_the_team_could_be_read() {
    type Change = fn(&Stored);
    let changes: [(&str, Change, bool); 5] = [
        ("its person left", |s| s.person_leaves(), true),
        (
            "the team is suspended",
            |s| s.suspended.store(true, Ordering::SeqCst),
            true,
        ),
        (
            "the team is gone",
            |s| s.team_gone.store(true, Ordering::SeqCst),
            true,
        ),
        ("the team is not read", |s| s.goes_down(), false),
        (
            "the membership is not read",
            |s| s.membership_unread.store(true, Ordering::SeqCst),
            false,
        ),
    ];
    for (what, change, for_good) in changes {
        let (fx, stored) = in_a_team().await;
        let (_, entry) = cloned(&fx).await;
        let run = uuid::Uuid::new_v4();
        let entries = fx
            .service
            .prepare_for_run(&fx.tenant, Some(PERSON), run, &[entry])
            .await
            .unwrap_or_else(|e| panic!("a run in an active team was refused: {e:?}"));
        change(&stored);

        let answer = fx
            .service
            .mounts_for_run(&fx.tenant, Some(PERSON), run, &entries)
            .await;

        assert_eq!(
            matches!(answer, Err(RunRepositoryError::Refused(_))),
            for_good,
            "{what}: {answer:?}"
        );
        let told = answer.map(|_| ()).map_err(|e| e.to_string());
        assert_eq!(told, Err(NOT_NOW.to_string()), "{what}");
    }
}

/// Its repositories are read from the run's record, as its person.
#[tokio::test]
async fn a_container_step_mounts_a_repository_only_while_its_person_is_a_member() {
    let (fx, stored) = in_a_team().await;
    let (_, entry) = cloned(&fx).await;
    let run = ExecutionId::new();
    let entries = fx
        .service
        .prepare_for_run(&fx.tenant, Some(PERSON), run.0, &[entry])
        .await
        .unwrap_or_else(|e| panic!("a run in an active team was refused: {e:?}"));
    let workflow = WorkflowParser::parse_yaml(
        r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: one-step
spec:
  initial_state: A
  states:
    A:
      kind: Action
      action: update_blackboard
      args:
        note: "true"
      transitions: []
"#,
    )
    .unwrap();
    let mut execution = WorkflowExecution::new(
        &workflow,
        run,
        json!({ "repositories": entries }),
        "aegis-system-operator".to_string(),
    );
    execution.tenant_id = fx.tenant.clone();
    execution.initiating_user_sub = Some(PERSON.to_string());
    let executions = Arc::new(InMemoryWorkflowExecutionRepository::new());
    executions
        .save_for_tenant(&fx.tenant, &execution)
        .await
        .unwrap();
    let steps =
        WorkflowRunRepositories::new(executions, fx.service.clone() as Arc<dyn RunRepositories>);
    let mounted = steps.mounts_of_run(&fx.tenant, run.0).await;
    assert_eq!(mounted.map(|mounts| mounts.len()).ok(), Some(1));

    stored.person_leaves();
    let refused = steps.mounts_of_run(&fx.tenant, run.0).await;

    assert_eq!(refusal(refused), NOT_NOW);
}

#[tokio::test]
async fn one_being_cloned_or_refreshed_is_not_removed() {
    for status in [GitRepoStatus::Cloning, GitRepoStatus::Refreshing] {
        let (fx, stored) = in_a_team().await;
        let (id, _) = left_behind(&fx, &stored).await;
        change(&fx, &id, |binding| binding.status = status.clone());

        assert_eq!(
            fx.service.remove_left_behind(&id, &fx.tenant, ADMIN).await,
            Err(LeftBehindError::InUse),
            "{status:?}"
        );
        assert_eq!(fx.bindings.all().len(), 1, "{status:?}: it was removed");

        change(&fx, &id, |binding| binding.status = GitRepoStatus::Ready);
        assert_eq!(
            fx.service.remove_left_behind(&id, &fx.tenant, ADMIN).await,
            Ok(true),
            "after {status:?}"
        );
    }
}

#[tokio::test]
async fn nothing_is_listed_or_removed_when_the_team_cannot_be_read() {
    let (fx, stored) = in_a_team().await;
    let (id, _) = left_behind(&fx, &stored).await;
    stored.goes_down();

    assert_eq!(
        fx.service.left_behind(&fx.tenant, OWNER).await,
        Err(LeftBehindError::Unavailable)
    );
    assert_eq!(
        fx.service.remove_left_behind(&id, &fx.tenant, OWNER).await,
        Err(LeftBehindError::Unavailable)
    );
    assert_eq!(fx.bindings.all().len(), 1, "the repository was removed");
}

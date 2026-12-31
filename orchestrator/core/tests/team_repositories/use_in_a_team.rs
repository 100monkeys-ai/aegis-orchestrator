// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A repository in a team's workspace
//!
//! It is used while its team is active and its person is an active member of
//! that team, both read each time before the git host is called. A child
//! module of `repository_by_url_tests`, whose fixture it uses: a git step is
//! the only way to the git host there, so a use that runs no step reached no
//! host.
//!
//! | Scenario | Test |
//! |---|---|
//! | Push, landing, commit, checkout, refresh and clone | `a_team_repository_is_used_only_while_its_team_and_its_person_are_active` |
//! | A signed push, with a credential and with none | `a_signed_push_refreshes_a_team_repository_only_while_its_team_and_its_person_are_active` |
//! | The same while both are active | `a_signed_push_refreshes_a_team_repository` |
//! | The retry of an interrupted clone or refresh | `an_interrupted_team_repository_is_retried_only_while_its_team_and_its_person_are_active` |
//! | A node with no store of teams | `a_team_repository_is_not_used_where_teams_cannot_be_read` |
//! | Refused, then used again: nothing was deleted | `a_team_repository_that_was_refused_is_kept_and_used_again` |
//! | A refused refresh changes no status | `a_refused_refresh_leaves_a_team_repository_ready` |

use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use aegis_orchestrator_core::application::git_repo_service::{
    CreateGitRepoCommand, WebhookAuth, WebhookProvider,
};
use aegis_orchestrator_core::domain::team::{
    Membership, MembershipRepository, Team, TeamId, TeamRepository, TeamSlug,
};
use aegis_orchestrator_core::domain::tenancy::TenantTier;

/// Another member of the team, who stays one throughout.
const COLLEAGUE: &str = "colleague-sub";
const NOT_NOW: &str = "This repository cannot be used in this workspace now.";
const NO_WEBHOOKS_NOW: &str = "webhook rejected: this repository is not refreshed by webhooks now";
const BODY: &[u8] = b"{\"ref\":\"refs/heads/main\"}";

/// The team and its members as they stand when read.
struct TeamNow {
    team: RwLock<Option<Team>>,
    members: RwLock<Vec<String>>,
    unread: AtomicBool,
}

/// What changes between two uses of a repository.
#[derive(Clone, Copy, Debug)]
enum Change {
    PersonNotAMember,
    TeamSuspended,
    TeamGone,
    TeamUnread,
}

const CHANGES: [Change; 4] = [
    Change::PersonNotAMember,
    Change::TeamSuspended,
    Change::TeamGone,
    Change::TeamUnread,
];

impl TeamNow {
    fn apply(&self, change: Change) {
        match change {
            Change::PersonNotAMember => self.members.write().unwrap().retain(|m| m != PERSON),
            Change::TeamSuspended => {
                if let Some(team) = self.team.write().unwrap().as_mut() {
                    team.suspend().expect("suspended");
                }
            }
            Change::TeamGone => *self.team.write().unwrap() = None,
            Change::TeamUnread => self.unread.store(true, Ordering::SeqCst),
        }
    }

    fn resume(&self) {
        if let Some(team) = self.team.write().unwrap().as_mut() {
            team.resume().expect("resumed");
        }
    }

    fn read(&self) -> Result<(), RepositoryError> {
        if self.unread.load(Ordering::SeqCst) {
            return Err(RepositoryError::Database("the store is down".to_string()));
        }
        Ok(())
    }
}

#[async_trait]
impl TeamRepository for TeamNow {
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
        let team = self.team.read().unwrap().clone();
        Ok(team.filter(|team| &team.tenant_id == tenant_id))
    }
    async fn delete(&self, _: &TeamId) -> Result<(), RepositoryError> {
        Ok(())
    }
}

#[async_trait]
impl MembershipRepository for TeamNow {
    async fn save(&self, _: &Membership) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn find_by_team(&self, _: &TeamId) -> Result<Vec<Membership>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn find_by_user(&self, _: &str) -> Result<Vec<Membership>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn find_active_for_user(&self, _: &str) -> Result<Vec<Membership>, RepositoryError> {
        Ok(Vec::new())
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
        let of_this_team = self
            .team
            .read()
            .unwrap()
            .as_ref()
            .is_some_and(|team| &team.id == team_id);
        Ok(of_this_team && self.members.read().unwrap().iter().any(|m| m == user_id))
    }
    async fn count_active(&self, _: &TeamId) -> Result<u32, RepositoryError> {
        Ok(0)
    }
    async fn revoke(&self, _: &TeamId, _: &str) -> Result<(), RepositoryError> {
        Ok(())
    }
}

/// The fixture in the workspace of an active team that `PERSON` and
/// `COLLEAGUE` are members of.
async fn in_a_team() -> (Fixture, Arc<TeamNow>) {
    let team = Team::provision(
        "Platform".to_string(),
        COLLEAGUE.to_string(),
        TenantTier::Business,
    )
    .expect("a team");
    let tenant = team.tenant_id.clone();
    let now = Arc::new(TeamNow {
        team: RwLock::new(Some(team)),
        members: RwLock::new(vec![COLLEAGUE.to_string(), PERSON.to_string()]),
        unread: AtomicBool::new(false),
    });
    let teams = now.clone() as Arc<dyn TeamRepository>;
    let memberships = now.clone() as Arc<dyn MembershipRepository>;
    let fx = fixture_in(tenant, |service| {
        service.with_team_members(teams, memberships)
    })
    .await;
    (fx, now)
}

/// A repository of the person's with a credential of theirs, cloned.
async fn cloned(fx: &Fixture) -> GitRepoBindingId {
    let github = fx.credential("github", CredentialStatus::Active).await;
    fx.resolve(
        json!([{ "url": URL }]),
        ServerChoice::Bindings(vec![github]),
    )
    .await
    .unwrap_or_else(|e| panic!("a repository in an active team was refused: {e:?}"))[0]
        .binding_id
}

fn entry(binding_id: GitRepoBindingId) -> RunRepository {
    RunRepository {
        binding_id,
        branch: None,
        author: None,
        label: None,
        git_ref: None,
        started_from: None,
        tree_reset: None,
        purge: None,
        test_globs: None,
        tests: None,
    }
}

/// Prepare the repository `id` for `run`; answers its work branch.
async fn prepared(fx: &Fixture, id: GitRepoBindingId, run: uuid::Uuid) -> String {
    fx.service
        .prepare_for_run(&fx.tenant, Some(PERSON), run, &[entry(id)])
        .await
        .unwrap_or_else(|e| panic!("a run in an active team was refused: {e:?}"))[0]
        .branch
        .clone()
        .expect("a work branch")
}

/// What a caller is told: the refusal, or that there was none.
fn told<T, E: std::fmt::Display>(result: Result<T, E>) -> String {
    match result {
        Ok(_) => "it went on".to_string(),
        Err(e) => e.to_string(),
    }
}

/// A repository of the person's that webhooks refresh, cloned, with the
/// secret and the signature of a GitHub push of `BODY`.
async fn with_a_signed_push(
    fx: &Fixture,
    credential: Option<CredentialBindingId>,
) -> (GitRepoBindingId, String, WebhookAuth) {
    use hmac::{Hmac, Mac};
    let mut cmd = CreateGitRepoCommand::new(fx.tenant.clone(), PERSON, ZaruTier::Pro, URL, "repo");
    cmd.auto_refresh = true;
    cmd.credential_binding_id = credential;
    let binding = fx.service.create_binding(cmd).await.expect("a repository");
    let secret = binding
        .webhook_secret
        .clone()
        .expect("a webhook secret")
        .expose_owned();
    fx.service.clone_repo(&binding.id).await.expect("a clone");
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(BODY);
    let auth = WebhookAuth {
        provider: WebhookProvider::GitHub,
        signature: format!("sha256={}", hex::encode(mac.finalize().into_bytes())),
    };
    (binding.id, secret, auth)
}

/// Every use that calls the git host, and a commit beside them, is refused
/// with one sentence that does not say why, and no git step runs. The
/// repository and its credential stay.
#[tokio::test]
async fn a_team_repository_is_used_only_while_its_team_and_its_person_are_active() {
    let mut failures = Vec::new();
    for change in CHANGES {
        let (fx, now) = in_a_team().await;
        let id = cloned(&fx).await;
        let run = uuid::Uuid::new_v4();
        let branch = prepared(&fx, id, run).await;
        let steps = fx.runner.steps();
        now.apply(change);

        let service = &fx.service;
        let tenant = &fx.tenant;
        let mut answers = vec![
            (
                "a run's push",
                told(
                    service
                        .push_for_run(run, &id, tenant, PERSON, &branch)
                        .await,
                ),
            ),
            (
                "a run's landing",
                told(
                    service
                        .land_for_run(run, &id, tenant, PERSON, &branch)
                        .await,
                ),
            ),
            (
                "a run's commit",
                told(
                    service
                        .commit_for_run(run, &id, tenant, PERSON, "m", "P", "p@example.invalid")
                        .await,
                ),
            ),
        ];
        service.release_run(run);
        answers.push((
            "a run's checkout",
            told(
                service
                    .prepare_for_run(tenant, Some(PERSON), uuid::Uuid::new_v4(), &[entry(id)])
                    .await,
            ),
        ));
        answers.push((
            "a refresh",
            told(service.refresh_repo(&id, tenant, PERSON).await),
        ));
        answers.push(("a clone", told(service.clone_repo(&id).await)));

        for (what, answer) in answers {
            if answer != NOT_NOW {
                failures.push(format!("{change:?}, {what}: {answer}"));
            }
        }
        if fx.runner.steps() != steps {
            failures.push(format!("{change:?}: a git step ran"));
        }
        let credential = fx
            .bindings
            .get(&id)
            .credential_binding_id
            .expect("the repository names its credential");
        let kept = fx.credentials.find_by_id(&credential).await.unwrap();
        if !kept.is_some_and(|c| c.status == CredentialStatus::Active) {
            failures.push(format!("{change:?}: the credential was changed"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A signed push is answered one sentence, whatever the reason, and changes
/// nothing, for a repository with a credential and for one with none.
#[tokio::test]
async fn a_signed_push_refreshes_a_team_repository_only_while_its_team_and_its_person_are_active() {
    let mut failures = Vec::new();
    for change in CHANGES {
        for named in [true, false] {
            let (fx, now) = in_a_team().await;
            let credential = match named {
                true => Some(fx.credential("github", CredentialStatus::Active).await),
                false => None,
            };
            let (id, secret, auth) = with_a_signed_push(&fx, credential).await;
            let steps = fx.runner.steps();
            now.apply(change);

            let answer = told(
                fx.service
                    .handle_webhook(&secret, &auth, Some("push"), BODY)
                    .await,
            );

            let case = format!("{change:?}, with a credential: {named}");
            if answer != NO_WEBHOOKS_NOW {
                failures.push(format!("{case}: {answer}"));
            }
            if fx.runner.steps() != steps {
                failures.push(format!("{case}: a git step ran"));
            }
            let status = fx.bindings.get(&id).status;
            if status != GitRepoStatus::Ready {
                failures.push(format!("{case}: the repository is {status:?}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn a_signed_push_refreshes_a_team_repository() {
    let (fx, _now) = in_a_team().await;
    let github = fx.credential("github", CredentialStatus::Active).await;
    let (id, secret, auth) = with_a_signed_push(&fx, Some(github)).await;
    let head = second_commit(&fx.bare);

    fx.service
        .handle_webhook(&secret, &auth, Some("push"), BODY)
        .await
        .unwrap_or_else(|e| panic!("a signed push in an active team was refused: {e}"));

    assert_eq!(
        fx.bindings.get(&id).last_commit_sha.as_deref(),
        Some(head.as_str()),
        "the signed push did not refresh the repository"
    );
}

/// The retry reads the team again: it is not the request that began the
/// clone or refresh. The repository's status says it cannot be used now.
#[tokio::test]
async fn an_interrupted_team_repository_is_retried_only_while_its_team_and_its_person_are_active() {
    let mut failures = Vec::new();
    for change in CHANGES {
        for refreshing in [true, false] {
            let (fx, now) = in_a_team().await;
            let github = fx.credential("github", CredentialStatus::Active).await;
            let id = interrupted_binding(&fx, refreshing).await;
            fx.bindings
                .bindings
                .write()
                .unwrap()
                .get_mut(&id)
                .expect("the binding")
                .credential_binding_id = Some(github);
            now.apply(change);

            fx.service
                .reconcile_interrupted()
                .await
                .expect("the reconciliation ends");

            let case = format!("{change:?}, refreshing: {refreshing}");
            if fx.runner.steps() != 0 {
                failures.push(format!("{case}: a git step ran"));
            }
            let status = fx.bindings.get(&id).status;
            if status
                != (GitRepoStatus::Failed {
                    error: NOT_NOW.to_string(),
                })
            {
                failures.push(format!("{case}: the repository is {status:?}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn a_team_repository_is_not_used_where_teams_cannot_be_read() {
    let tenant = TeamSlug::new(TeamId::new())
        .to_tenant_id()
        .expect("a team's workspace");
    let fx = fixture_in(tenant, |service| service).await;
    let id = interrupted_binding(&fx, false).await;

    let answer = told(fx.service.clone_repo(&id).await);

    assert_eq!(answer, NOT_NOW);
    assert_eq!(fx.runner.steps(), 0, "a git step ran");
}

/// A refresh that is refused has not begun: the repository stays `Ready`,
/// so it can be used as soon as its team and its person are active again.
#[tokio::test]
async fn a_refused_refresh_leaves_a_team_repository_ready() {
    let mut failures = Vec::new();
    for change in CHANGES {
        let (fx, now) = in_a_team().await;
        let id = cloned(&fx).await;
        now.apply(change);

        let answer = told(fx.service.refresh_repo(&id, &fx.tenant, PERSON).await);

        if answer != NOT_NOW {
            failures.push(format!("{change:?}: {answer}"));
        }
        let status = fx.bindings.get(&id).status;
        if status != GitRepoStatus::Ready {
            failures.push(format!("{change:?}: the repository is {status:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// What was refused is kept: once the team is active again the same
/// repository reaches its git host with the same credential.
#[tokio::test]
async fn a_team_repository_that_was_refused_is_kept_and_used_again() {
    let (fx, now) = in_a_team().await;
    let id = cloned(&fx).await;
    let run = uuid::Uuid::new_v4();
    let branch = prepared(&fx, id, run).await;
    let steps = fx.runner.steps();

    now.apply(Change::TeamSuspended);
    let refused = told(
        fx.service
            .push_for_run(run, &id, &fx.tenant, PERSON, &branch)
            .await,
    );
    assert_eq!(refused, NOT_NOW);
    assert_eq!(fx.runner.steps(), steps, "a git step ran");

    now.resume();
    let answer = told(
        fx.service
            .push_for_run(run, &id, &fx.tenant, PERSON, &branch)
            .await,
    );
    assert!(
        fx.runner.steps() > steps,
        "the push did not reach the git host: {answer}"
    );
}

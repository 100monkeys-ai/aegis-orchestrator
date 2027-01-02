// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Archiving a run
//!
//! A run that ended leaves the lists when it is archived; its record and its
//! log stay readable by its id. The person who started the run may do it, an
//! owner or an admin of the team whose workspace it ran in, and a person in
//! their own workspace. No one else may, and nothing but a person. Who sees
//! the run ([`sees_run`]) and may not do it is told who may; anybody else is
//! answered as if the run did not exist.

use std::sync::Arc;

use uuid::Uuid;

use crate::application::run_access::{sees_run, who_asks, Asker};
use crate::domain::iam::UserIdentity;
use crate::domain::run_archive::{ArchiveChange, ArchivedRun, RunArchive, RunKind, SetArchived};
use crate::domain::tenant::TenantId;
use crate::domain::workspace_secrets::TeamRoles;

/// Why a run was not archived, or not brought back.
#[derive(Debug, thiserror::Error)]
pub enum RunArchiveError {
    #[error("This workspace has no such run.")]
    NotFound,
    #[error(
        "Only the person who started the run, or an owner or admin of its team, can archive it or bring it back."
    )]
    NotAllowed,
    #[error("The run has not ended. Cancel it first, then archive it.")]
    NotEnded,
    #[error("the archive of runs failed: {0}")]
    Store(String),
}

pub struct RunArchiveService {
    runs: Arc<dyn RunArchive>,
    roles: Arc<dyn TeamRoles>,
}

impl RunArchiveService {
    pub fn new(runs: Arc<dyn RunArchive>, roles: Arc<dyn TeamRoles>) -> Self {
        Self { runs, roles }
    }

    /// Archive the run, or bring it back. `true` when that changed it, and
    /// `false` when it was so already.
    pub async fn set(
        &self,
        tenant_id: &TenantId,
        caller: &UserIdentity,
        kind: RunKind,
        id: Uuid,
        archive: bool,
    ) -> Result<bool, RunArchiveError> {
        let store =
            |e: crate::domain::repository::RepositoryError| RunArchiveError::Store(e.to_string());
        let run = self
            .runs
            .find(tenant_id, kind, id)
            .await
            .map_err(store)?
            .ok_or(RunArchiveError::NotFound)?;
        let asker = who_asks(Some(caller), tenant_id);
        let started_by = run.started_by.as_deref();
        if !self.may_change(tenant_id, asker, started_by).await? {
            return Err(if sees_run(asker, tenant_id, started_by) {
                RunArchiveError::NotAllowed
            } else {
                RunArchiveError::NotFound
            });
        }
        let change = ArchiveChange {
            tenant_id: tenant_id.clone(),
            kind,
            id,
            archive,
            by: caller.sub.clone(),
            at: chrono::Utc::now(),
        };
        match self.runs.set(&change).await.map_err(store)? {
            SetArchived::Done => Ok(true),
            SetArchived::Already => Ok(false),
            SetArchived::NotEnded => Err(RunArchiveError::NotEnded),
            SetArchived::NotFound => Err(RunArchiveError::NotFound),
        }
    }

    async fn may_change(
        &self,
        tenant_id: &TenantId,
        asker: Asker<'_>,
        started_by: Option<&str>,
    ) -> Result<bool, RunArchiveError> {
        match asker {
            Asker::OwnWorkspace => Ok(true),
            Asker::Person(person) if started_by == Some(person) => Ok(true),
            Asker::Person(person) if tenant_id.is_team() => self
                .roles
                .is_owner_or_admin(tenant_id, person)
                .await
                .map_err(|e| RunArchiveError::Store(e.to_string())),
            Asker::Person(_) | Asker::TrustedService | Asker::Unknown => Ok(false),
        }
    }

    /// The workspace's archived runs of `kind` that `caller` is shown, the
    /// last archived first. They are shown as the lists show runs: a
    /// workflow's to everybody in the workspace; an agent's to each member of
    /// a team, and in a company's own tenant to the person who started it.
    pub async fn list(
        &self,
        tenant_id: &TenantId,
        caller: Option<&UserIdentity>,
        kind: RunKind,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<ArchivedRun>, RunArchiveError> {
        let started_by = match (kind, who_asks(caller, tenant_id)) {
            (RunKind::Agent, Asker::Unknown) => return Ok(Vec::new()),
            (RunKind::Agent, Asker::Person(person)) if !tenant_id.is_team() => Some(person),
            _ => None,
        };
        self.runs
            .list(tenant_id, kind, started_by, limit, offset)
            .await
            .map_err(|e| RunArchiveError::Store(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::iam::{IdentityKind, ZaruTier};
    use crate::domain::repository::RepositoryError;
    use crate::domain::run_archive::RunRecord;
    use std::sync::Mutex;

    /// One run, started by `ada` or by no person, and what was written of it.
    struct OneRun {
        tenant_id: TenantId,
        id: Uuid,
        started_by: Option<&'static str>,
        ended: bool,
        written: Mutex<Vec<(String, bool)>>,
    }

    #[async_trait::async_trait]
    impl RunArchive for OneRun {
        async fn find(
            &self,
            tenant_id: &TenantId,
            _: RunKind,
            id: Uuid,
        ) -> Result<Option<RunRecord>, RepositoryError> {
            let found = *tenant_id == self.tenant_id && id == self.id;
            Ok(found.then(|| RunRecord {
                started_by: self.started_by.map(str::to_string),
            }))
        }

        async fn set(&self, change: &ArchiveChange) -> Result<SetArchived, RepositoryError> {
            let mut written = self.written.lock().unwrap();
            let archived = written.last().is_some_and(|(_, archive)| *archive);
            if archived == change.archive {
                return Ok(SetArchived::Already);
            }
            if change.archive && !self.ended {
                return Ok(SetArchived::NotEnded);
            }
            written.push((change.by.clone(), change.archive));
            Ok(SetArchived::Done)
        }

        /// The run, as if it were archived.
        async fn list(
            &self,
            tenant_id: &TenantId,
            _: RunKind,
            started_by: Option<&str>,
            _: usize,
            _: usize,
        ) -> Result<Vec<ArchivedRun>, RepositoryError> {
            let theirs = match started_by {
                Some(person) => self.started_by == Some(person),
                None => true,
            };
            let shown = theirs && *tenant_id == self.tenant_id;
            Ok(shown
                .then(|| ArchivedRun {
                    execution_id: self.id,
                    target_id: Uuid::nil(),
                    status: "completed".to_string(),
                    started_at: chrono::Utc::now(),
                    started_by: self.started_by.map(str::to_string),
                    archived_at: chrono::Utc::now(),
                    archived_by: None,
                })
                .into_iter()
                .collect())
        }
    }

    /// `boss` runs every team.
    struct Boss;

    #[async_trait::async_trait]
    impl TeamRoles for Boss {
        async fn is_owner_or_admin(&self, _: &TenantId, sub: &str) -> anyhow::Result<bool> {
            Ok(sub == "boss")
        }
    }

    fn person(sub: &str) -> UserIdentity {
        UserIdentity {
            sub: sub.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Free,
                tenant_id: TenantId::for_consumer_user(sub).unwrap(),
            },
        }
    }

    fn workload(sub: &str) -> UserIdentity {
        UserIdentity {
            identity_kind: IdentityKind::ServiceAccount {
                client_id: "a-program".to_string(),
            },
            ..person(sub)
        }
    }

    fn company() -> TenantId {
        TenantId::from_realm_slug("acme").unwrap()
    }

    fn of_the_company(sub: &str) -> UserIdentity {
        UserIdentity {
            identity_kind: IdentityKind::TenantUser {
                tenant_slug: "acme".to_string(),
            },
            ..person(sub)
        }
    }

    fn team() -> TenantId {
        let team = TenantId::new(format!("t-{}", Uuid::new_v4())).unwrap();
        assert!(team.is_team());
        team
    }

    fn one_run(
        tenant_id: TenantId,
        started_by: Option<&'static str>,
        ended: bool,
    ) -> (Arc<OneRun>, RunArchiveService) {
        let runs = Arc::new(OneRun {
            tenant_id,
            id: Uuid::new_v4(),
            started_by,
            ended,
            written: Mutex::default(),
        });
        (runs.clone(), RunArchiveService::new(runs, Arc::new(Boss)))
    }

    #[tokio::test]
    async fn the_starter_and_the_teams_owner_or_admin_archive_a_run_and_no_one_else() {
        for (caller, started_by, may) in [
            (person("ada"), Some("ada"), true),
            (person("boss"), Some("ada"), true),
            (person("boss"), None, true),
            (person("bob"), Some("ada"), false),
            (person("bob"), None, false),
            (workload("ada"), Some("ada"), false),
        ] {
            let (runs, service) = one_run(team(), started_by, true);
            for archive in [true, false] {
                let answer = service
                    .set(&runs.tenant_id, &caller, RunKind::Agent, runs.id, archive)
                    .await;
                match may {
                    true => assert!(answer.unwrap(), "{caller:?}"),
                    false => assert!(
                        matches!(answer, Err(RunArchiveError::NotAllowed)),
                        "{caller:?}: {answer:?}"
                    ),
                }
            }
            assert_eq!(runs.written.lock().unwrap().len(), if may { 2 } else { 0 });
        }
    }

    #[tokio::test]
    async fn a_person_archives_every_run_of_their_own_workspace() {
        let own = TenantId::for_consumer_user("ada").unwrap();
        let (runs, service) = one_run(own, None, true);
        let set = |caller: UserIdentity| {
            let (runs, service) = (&runs, &service);
            async move {
                service
                    .set(&runs.tenant_id, &caller, RunKind::Workflow, runs.id, true)
                    .await
            }
        };
        assert!(matches!(
            set(person("bob")).await,
            Err(RunArchiveError::NotFound)
        ));
        assert!(set(person("ada")).await.unwrap());
        assert!(!set(person("ada")).await.unwrap(), "it was so already");
        assert_eq!(*runs.written.lock().unwrap(), [("ada".to_string(), true)]);
    }

    /// Who is not shown a run is not told of it either.
    #[tokio::test]
    async fn who_does_not_see_a_run_is_answered_as_if_it_did_not_exist() {
        let team = team();
        let workload = UserIdentity {
            identity_kind: IdentityKind::Workload {
                tenant_id: team.clone(),
                binding: Uuid::new_v4(),
                issuer: Uuid::new_v4(),
            },
            ..person("ada")
        };
        for (tenant, caller) in [(company(), of_the_company("bob")), (team, workload)] {
            let (runs, service) = one_run(tenant, Some("ada"), true);
            let answer = service
                .set(&runs.tenant_id, &caller, RunKind::Agent, runs.id, true)
                .await;
            assert!(
                matches!(answer, Err(RunArchiveError::NotFound)),
                "{caller:?}: {answer:?}"
            );
            assert!(runs.written.lock().unwrap().is_empty(), "{caller:?}");
        }
    }

    /// The archived runs are shown to whom the lists would show them: a
    /// team's to each member, and of a company's agent runs to each person
    /// their own.
    #[tokio::test]
    async fn the_archived_runs_are_shown_as_the_lists_show_runs() {
        let own = TenantId::for_consumer_user("ada").unwrap();
        for (tenant, caller, kind, shown) in [
            (team(), Some(person("ada")), RunKind::Agent, 1),
            (team(), Some(person("bob")), RunKind::Agent, 1),
            (team(), Some(person("bob")), RunKind::Workflow, 1),
            (team(), None, RunKind::Agent, 0),
            (company(), Some(of_the_company("ada")), RunKind::Agent, 1),
            (company(), Some(of_the_company("bob")), RunKind::Agent, 0),
            (company(), Some(of_the_company("bob")), RunKind::Workflow, 1),
            (own.clone(), Some(person("ada")), RunKind::Agent, 1),
            (own, Some(person("bob")), RunKind::Agent, 0),
        ] {
            let (runs, service) = one_run(tenant, Some("ada"), true);
            let listed = service
                .list(&runs.tenant_id, caller.as_ref(), kind, 20, 0)
                .await
                .unwrap();
            assert_eq!(
                listed.len(),
                shown,
                "{}: {caller:?} {kind:?}",
                runs.tenant_id
            );
        }
    }

    #[tokio::test]
    async fn a_run_that_has_not_ended_says_to_cancel_it_first() {
        let (runs, service) = one_run(team(), Some("ada"), false);
        let refused = service
            .set(
                &runs.tenant_id,
                &person("ada"),
                RunKind::Agent,
                runs.id,
                true,
            )
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("Cancel it first"), "{refused}");
        assert!(runs.written.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn another_workspaces_run_is_not_found() {
        let (runs, service) = one_run(team(), Some("ada"), true);
        let answer = service
            .set(&team(), &person("ada"), RunKind::Agent, runs.id, true)
            .await;
        assert!(
            matches!(answer, Err(RunArchiveError::NotFound)),
            "{answer:?}"
        );
    }
}

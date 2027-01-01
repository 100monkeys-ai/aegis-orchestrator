// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What `PostgresLeftBehindStore` lists and removes of a team's repositories
//! (AEGIS ADR-136, second Update of 2026-12-30): one whose person is not an
//! active member goes, unless a run, a clone or refresh, or somebody else's
//! open Studio session uses it.
//!
//! Every migration, in a PostgreSQL database of its own, through PgBouncer
//! in transaction mode (`test_db`: `AEGIS_TEST_POSTGRES_URL` and
//! `AEGIS_TEST_PGBOUNCER_URL`; without them it does nothing and says so,
//! and in CI it fails).

use std::time::Duration;

use aegis_orchestrator_core::domain::canvas::{
    CanvasSession, CanvasSessionRepository, CanvasSessionStatus, ConversationId, WorkspaceMode,
};
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::git_repo::{
    CloneStrategy, GitRef, GitRepoBinding, GitRepoBindingRepository, GitRepoStatus,
};
use aegis_orchestrator_core::domain::left_behind_repository::{LeftBehindStore, Removal};
use aegis_orchestrator_core::domain::repository::VolumeRepository;
use aegis_orchestrator_core::domain::team::{
    Membership, MembershipRepository, MembershipRole, Team, TeamRepository,
};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::{
    StorageClass, Volume, VolumeBackend, VolumeOwnership, VolumeStatus,
};
use aegis_orchestrator_core::domain::volume_mount::{
    MountKind, MountingWork, VolumeMountRepository,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_volume::PostgresVolumeRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_volume_mount::PgVolumeMountRepository;
use aegis_orchestrator_core::infrastructure::repositories::{
    PgMembershipRepository, PgTeamRepository, PostgresCanvasSessionRepository,
    PostgresGitRepoBindingRepository, PostgresLeftBehindStore,
};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

const PERSON: &str = "person-sub";
const MANAGER: &str = "owner-sub";
const UNRECORDED: Duration = Duration::from_secs(3600);

async fn tenant(pool: &PgPool, slug: &str) {
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, $1, $1, $1) ON CONFLICT DO NOTHING",
    )
    .bind(slug)
    .execute(pool)
    .await
    .unwrap();
}

/// A team that `PERSON` was a member of, with a repository of theirs.
struct Left {
    db: TestDb,
    team: Team,
    binding: GitRepoBinding,
}

impl Left {
    async fn new() -> Option<Self> {
        let db = TestDb::migrated_direct().await?;
        let team = Team::provision(
            "Platform".to_string(),
            MANAGER.to_string(),
            TenantTier::Business,
        )
        .unwrap();
        tenant(&db.pool, team.tenant_id.as_str()).await;
        PgTeamRepository::new(db.pool.clone())
            .save(&team)
            .await
            .unwrap();
        let members = PgMembershipRepository::new(db.pool.clone());
        let manager = Membership::new_active(team.id, MANAGER.to_string(), MembershipRole::Owner);
        members.save(&manager).await.unwrap();
        members.save(&membership(&team)).await.unwrap();
        members.revoke(&team.id, PERSON).await.unwrap();
        let binding = stored_repository(&db.pool, &team.tenant_id, "repo").await;
        Some(Self { db, team, binding })
    }

    fn store(&self) -> PostgresLeftBehindStore {
        PostgresLeftBehindStore::new(self.db.pool.clone())
    }

    async fn remove(&self) -> Removal {
        self.remove_in(&self.team.tenant_id).await
    }

    async fn remove_in(&self, tenant: &TenantId) -> Removal {
        self.remove_by(MANAGER, tenant).await
    }

    async fn remove_by(&self, manager: &str, tenant: &TenantId) -> Removal {
        self.store()
            .remove(
                &self.binding.id,
                tenant,
                &self.team.id,
                PERSON,
                manager,
                UNRECORDED,
            )
            .await
            .expect("the store answers")
    }

    async fn is_there(&self) -> bool {
        PostgresGitRepoBindingRepository::new(self.db.pool.clone())
            .find_by_id(&self.binding.id)
            .await
            .unwrap()
            .is_some()
    }

    async fn run(&self, sql: &str, id: Uuid) {
        sqlx::query(sql)
            .bind(id)
            .execute(&self.db.pool)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    /// The input of a run that names the repository.
    fn input(&self) -> serde_json::Value {
        json!({ "task": "fix", "repositories": [
            { "binding_id": self.binding.id.0, "branch": "feature/x" }
        ] })
    }

    /// A workflow run `id` of the team's, running, with `input`.
    async fn workflow_run(&self, id: Uuid, input: serde_json::Value) {
        let workflow: Uuid = sqlx::query_scalar(
            "INSERT INTO workflows (tenant_id, name, version, yaml_source, domain_json, \
             temporal_def_json) VALUES ($1, $2, '1.0.0', 'kind: Workflow', '{}', '{}') \
             RETURNING id",
        )
        .bind(self.team.tenant_id.as_str())
        .bind(format!("w-{id}"))
        .fetch_one(&self.db.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO workflow_executions (id, tenant_id, workflow_id, temporal_workflow_id, \
             temporal_run_id, input_params) VALUES ($1, $2, $3, 'w', 'r', $4)",
        )
        .bind(id)
        .bind(self.team.tenant_id.as_str())
        .bind(workflow)
        .bind(input)
        .execute(&self.db.pool)
        .await
        .unwrap();
    }

    async fn volume(&self) -> VolumeStatus {
        PostgresVolumeRepository::new(self.db.pool.clone())
            .find_by_id(self.binding.volume_id)
            .await
            .unwrap()
            .expect("its volume's record")
            .status
    }

    /// A Studio session on the repository, stored, opened by `person` when
    /// that is recorded.
    async fn session(&self, person: Option<&str>) -> CanvasSession {
        self.session_on(&self.binding, person).await
    }

    async fn session_on(&self, binding: &GitRepoBinding, person: Option<&str>) -> CanvasSession {
        let mut session = CanvasSession::new(
            binding.tenant_id.clone(),
            ConversationId(Uuid::new_v4()),
            binding.volume_id,
            WorkspaceMode::GitLinked {
                binding_id: binding.id,
            },
            Some(binding.id),
            Some("a session".to_string()),
        )
        .unwrap();
        if let Some(person) = person {
            session = session.opened_by(person);
        }
        self.sessions().save(&session).await.unwrap();
        session
    }

    async fn stored(&self, session: &CanvasSession) -> CanvasSession {
        self.sessions()
            .find_by_id(&session.id)
            .await
            .expect("the session can still be read")
            .expect("the session is kept")
    }

    fn sessions(&self) -> PostgresCanvasSessionRepository {
        PostgresCanvasSessionRepository::new(self.db.pool.clone())
    }

    /// Who removed what, and what is kept of it.
    async fn recorded(&self) -> Vec<(String, String, serde_json::Value)> {
        sqlx::query_as(
            "SELECT actor_id, target_resource, before_state FROM admin_audit_log \
             WHERE action = 'git_repository.removed_left_behind'",
        )
        .fetch_all(&self.db.pool)
        .await
        .unwrap()
    }
}

/// The text of the migration `name`, whatever its number.
fn migration(name: &str) -> String {
    let migrations = concat!(env!("CARGO_MANIFEST_DIR"), "/../../cli/migrations");
    let ending = format!("_{name}.sql");
    let path = std::fs::read_dir(migrations)
        .expect("the migrations")
        .map(|entry| entry.expect("a migration").path())
        .find(|path| path.to_string_lossy().ends_with(&ending))
        .expect("the migration");
    std::fs::read_to_string(path).expect("read a migration")
}

fn membership(team: &Team) -> Membership {
    Membership::new_active(team.id, PERSON.to_string(), MembershipRole::Member)
}

/// A repository of `PERSON`'s in `tenant`, on a volume of its own.
async fn stored_repository(pool: &PgPool, tenant: &TenantId, label: &str) -> GitRepoBinding {
    let mut volume = Volume::new(
        format!("git-{label}"),
        tenant.clone(),
        StorageClass::persistent(),
        VolumeBackend::HostPath {
            path: format!("/aegis/volumes/{label}").into(),
        },
        1024,
        VolumeOwnership::Persistent {
            owner: PERSON.to_string(),
        },
    )
    .unwrap();
    volume.mark_available().unwrap();
    PostgresVolumeRepository::new(pool.clone())
        .save(&volume)
        .await
        .unwrap();
    let binding = GitRepoBinding::new(
        tenant.clone(),
        None,
        "https://example.com/acme/app.git".to_string(),
        GitRef::default(),
        None,
        volume.id,
        label.to_string(),
        CloneStrategy::Libgit2,
        false,
        None,
        None,
        None,
    );
    PostgresGitRepoBindingRepository::new(pool.clone())
        .save(&binding)
        .await
        .unwrap();
    binding
}

#[tokio::test]
async fn one_workspaces_repositories_are_listed() {
    let Some(left) = Left::new().await else {
        return;
    };
    tenant(&left.db.pool, "tenant-other").await;
    let other = TenantId::from_string("tenant-other").unwrap();
    stored_repository(&left.db.pool, &other, "elsewhere").await;

    let found = left
        .store()
        .find_by_tenant(&left.team.tenant_id)
        .await
        .expect("the list");

    let ids: Vec<_> = found.iter().map(|b| b.id).collect();
    assert_eq!(ids, [left.binding.id]);
    left.db.drop().await;
}

#[tokio::test]
async fn a_former_members_unused_repository_is_removed_in_its_workspace_alone() {
    let Some(left) = Left::new().await else {
        return;
    };
    let other = TenantId::from_string("tenant-other").unwrap();

    assert_eq!(left.remove_in(&other).await, Removal::NotThere);
    assert!(left.is_there().await);
    assert_eq!(left.remove().await, Removal::Removed);
    assert!(!left.is_there().await);
    assert_eq!(left.remove().await, Removal::NotThere);
    left.db.drop().await;
}

/// A start holds the repository before its run is on record, for as long as
/// a start can take.
#[tokio::test]
async fn a_hold_counts_before_its_run_is_on_record() {
    let Some(left) = Left::new().await else {
        return;
    };
    let run = Uuid::new_v4();
    let hold = [left.binding.id];
    left.store().record_hold(run, &hold).await.expect("a hold");
    assert_eq!(left.remove().await, Removal::InUse);
    assert!(left.is_there().await);

    let aged = "UPDATE git_repo_run_holds SET held_at = now() - interval '2 hours' \
                WHERE run_id = $1";
    left.run(aged, run).await;
    left.store().record_hold(run, &hold).await.expect("renewed");
    assert_eq!(left.remove().await, Removal::InUse, "it was renewed");

    left.run(aged, run).await;
    assert_eq!(left.remove().await, Removal::Removed);
    left.db.drop().await;
}

/// Work that mounts the repository's volume uses it, also when it is no run
/// that holds the repository.
#[tokio::test]
async fn a_repository_whose_volume_is_mounted_is_in_use() {
    let Some(left) = Left::new().await else {
        return;
    };
    let mounts = PgVolumeMountRepository::new(left.db.pool.clone());
    let work = MountingWork {
        execution_id: ExecutionId::new(),
        kind: MountKind::ContainerStep,
        time_limit: Some(Duration::from_secs(3600)),
    };
    let volume = left.binding.volume_id;
    let mounted = mounts.record(work, &[volume]).await.expect("a mount");
    assert_eq!(left.remove().await, Removal::InUse);
    assert!(left.is_there().await);
    assert_eq!(left.volume().await, VolumeStatus::Available);

    mounts.remove(&[mounted[0].id]).await.expect("it is gone");
    assert_eq!(left.remove().await, Removal::Removed);
    left.db.drop().await;
}

/// On record, a run uses the repository until it has ended, however long
/// ago its hold was recorded.
#[tokio::test]
async fn a_hold_counts_until_its_run_has_ended() {
    let Some(left) = Left::new().await else {
        return;
    };
    let run = Uuid::new_v4();
    let hold = [left.binding.id];
    left.store().record_hold(run, &hold).await.expect("a hold");
    left.workflow_run(run, json!({})).await;
    left.run(
        "UPDATE git_repo_run_holds SET held_at = now() - interval '2 days' WHERE run_id = $1",
        run,
    )
    .await;
    assert_eq!(left.remove().await, Removal::InUse);

    left.run(
        "UPDATE workflow_executions SET status = 'completed' WHERE id = $1",
        run,
    )
    .await;
    assert_eq!(left.remove().await, Removal::Removed);
    left.db.drop().await;
}

/// A run that began before holds were recorded is known by its input.
#[tokio::test]
async fn a_run_on_record_that_names_the_repository_uses_it() {
    let Some(left) = Left::new().await else {
        return;
    };
    let run = Uuid::new_v4();
    left.workflow_run(run, left.input()).await;
    assert_eq!(left.remove().await, Removal::InUse, "a workflow's run");
    left.run(
        "UPDATE workflow_executions SET status = 'failed' WHERE id = $1",
        run,
    )
    .await;

    let agent: Uuid = sqlx::query_scalar(
        "INSERT INTO agents (tenant_id, name, manifest_yaml, manifest_json, runtime, \
         security_policy) VALUES ($1, 'worker', 'kind: Agent', '{}', 'python:3.12', '{}') \
         RETURNING id",
    )
    .bind(left.team.tenant_id.as_str())
    .fetch_one(&left.db.pool)
    .await
    .unwrap();
    let execution: Uuid = sqlx::query_scalar(
        "INSERT INTO executions (tenant_id, agent_id, input, status, security_context_name) \
         VALUES ($1, $2, $3, 'running', 'aegis-system-operator') RETURNING id",
    )
    .bind(left.team.tenant_id.as_str())
    .bind(agent)
    .bind(json!({ "intent": null, "input": left.input() }))
    .fetch_one(&left.db.pool)
    .await
    .unwrap();
    assert_eq!(left.remove().await, Removal::InUse, "an agent's run");
    left.run(
        "UPDATE executions SET status = 'cancelled' WHERE id = $1",
        execution,
    )
    .await;
    assert_eq!(left.remove().await, Removal::Removed);
    left.db.drop().await;
}

#[tokio::test]
async fn a_repository_being_cloned_or_refreshed_is_in_use() {
    let Some(mut left) = Left::new().await else {
        return;
    };
    let bindings = PostgresGitRepoBindingRepository::new(left.db.pool.clone());
    for status in [GitRepoStatus::Cloning, GitRepoStatus::Refreshing] {
        left.binding.status = status.clone();
        bindings.save(&left.binding).await.unwrap();
        assert_eq!(left.remove().await, Removal::InUse, "{status:?}");
    }
    left.binding.status = GitRepoStatus::Ready;
    bindings.save(&left.binding).await.unwrap();
    assert_eq!(left.remove().await, Removal::Removed);
    left.db.drop().await;
}

/// A session that has ended does not keep the repository, and is itself kept
/// and can still be read.
#[tokio::test]
async fn a_repository_once_opened_in_studio_is_removed_when_the_session_has_ended() {
    let Some(left) = Left::new().await else {
        return;
    };
    let mut session = left.session(None).await;
    assert_eq!(left.remove().await, Removal::InUse, "the session is open");

    session.terminate();
    left.sessions().save(&session).await.unwrap();
    assert_eq!(left.remove().await, Removal::Removed);
    assert!(!left.is_there().await);

    let kept = left.stored(&session).await;
    assert_eq!(kept.name.as_deref(), Some("a session"));
    assert_eq!(kept.git_binding_id, None);
    assert_eq!(
        kept.workspace_mode,
        WorkspaceMode::Persistent {
            volume_label: "repo".to_string()
        }
    );
    left.db.drop().await;
}

/// Nobody else can end it: its person is refused in the team's workspace.
#[tokio::test]
async fn an_open_session_of_the_person_who_left_ends_with_the_removal() {
    let Some(left) = Left::new().await else {
        return;
    };
    let session = left.session(Some(PERSON)).await;

    let run = Uuid::new_v4();
    let hold = [left.binding.id];
    left.store().record_hold(run, &hold).await.expect("a hold");
    assert_eq!(left.remove().await, Removal::InUse, "a run uses it");
    let open = left.stored(&session).await;
    assert_eq!(open.status, CanvasSessionStatus::Initializing);
    assert_eq!(open.person.as_deref(), Some(PERSON));

    left.store().drop_holds(run, &hold).await.expect("dropped");
    assert_eq!(left.remove().await, Removal::Removed);
    let ended = left.stored(&session).await;
    assert_eq!(ended.status, CanvasSessionStatus::Terminated);
    assert_eq!(ended.git_binding_id, None);
    left.db.drop().await;
}

#[tokio::test]
async fn an_open_session_of_anybody_else_keeps_the_repository() {
    for person in [Some("colleague-sub"), None] {
        let Some(left) = Left::new().await else {
            return;
        };
        let session = left.session(person).await;

        assert_eq!(left.remove().await, Removal::InUse, "{person:?}");
        assert!(left.is_there().await, "{person:?}");
        let open = left.stored(&session).await;
        assert_eq!(open.status, CanvasSessionStatus::Initializing, "{person:?}");
        assert_eq!(open.git_binding_id, Some(left.binding.id), "{person:?}");
        left.db.drop().await;
    }
}

/// A team's session was opened by the owner of its volume, so one stored
/// before its person was recorded is given that person, while it is open. In
/// a company's workspace a colleague may have opened it: it stays without.
#[tokio::test]
async fn an_open_session_of_a_team_is_given_its_volumes_owner() {
    let Some(left) = Left::new().await else {
        return;
    };
    let open = left.session(None).await;
    let mut ended = left.session(None).await;
    ended.terminate();
    left.sessions().save(&ended).await.unwrap();
    tenant(&left.db.pool, "tenant-company").await;
    let company = TenantId::from_string("tenant-company").unwrap();
    let elsewhere = stored_repository(&left.db.pool, &company, "elsewhere").await;
    let companys = left.session_on(&elsewhere, None).await;
    assert_eq!(left.remove().await, Removal::InUse);

    left.db
        .apply(&migration("canvas_session_person"))
        .await
        .expect("the migration runs again");

    assert_eq!(left.stored(&open).await.person.as_deref(), Some(PERSON));
    assert_eq!(left.stored(&ended).await.person, None);
    assert_eq!(left.stored(&companys).await.person, None);
    assert_eq!(left.remove().await, Removal::Removed);
    let closed = left.stored(&open).await;
    assert_eq!(closed.status, CanvasSessionStatus::Terminated);
    left.db.drop().await;
}

#[tokio::test]
async fn a_removal_is_recorded_with_who_did_it() {
    let Some(left) = Left::new().await else {
        return;
    };
    let refused = left.remove_by("a-stranger", &left.team.tenant_id).await;
    assert_eq!(refused, Removal::NotManager);
    assert!(left.recorded().await.is_empty(), "a refusal is recorded");

    assert_eq!(left.remove().await, Removal::Removed);

    let kept = json!({
        "tenant_id": left.team.tenant_id.as_str(),
        "label": "repo",
        "added_by": PERSON,
        "volume_id": left.binding.volume_id.0,
    });
    let target = format!("git-repository:{}", left.binding.id);
    assert_eq!(left.recorded().await, [(MANAGER.to_string(), target, kept)]);
    left.db.drop().await;
}

/// The volume is marked in the removal's own transaction, so the clean-up of
/// volumes knows of its files whatever becomes of this process.
#[tokio::test]
async fn the_volume_of_a_removed_repository_is_being_deleted() {
    for (before, after) in [
        (VolumeStatus::Available, VolumeStatus::Deleting),
        (VolumeStatus::Deleted, VolumeStatus::Deleted),
    ] {
        let Some(left) = Left::new().await else {
            return;
        };
        let volumes = PostgresVolumeRepository::new(left.db.pool.clone());
        let found = volumes.find_by_id(left.binding.volume_id).await.unwrap();
        let mut volume = found.expect("its volume");
        volume.status = before;
        volumes.save(&volume).await.unwrap();

        assert_eq!(left.remove().await, Removal::Removed, "{before:?}");
        assert_eq!(left.volume().await, after, "{before:?}");
        left.db.drop().await;
    }
}

#[tokio::test]
async fn only_an_active_owner_or_admin_removes_one() {
    let Some(left) = Left::new().await else {
        return;
    };
    let members = PgMembershipRepository::new(left.db.pool.clone());
    let plain = Membership::new_active(left.team.id, "plain".into(), MembershipRole::Member);
    members.save(&plain).await.unwrap();
    let tenant = &left.team.tenant_id;
    for nobody in ["plain", PERSON, "a-stranger"] {
        let answer = left.remove_by(nobody, tenant).await;
        assert_eq!(answer, Removal::NotManager, "{nobody}");
    }

    // No act of the product ends the Owner's membership.
    sqlx::query("UPDATE team_memberships SET status = 'revoked' WHERE user_id = $1")
        .bind(MANAGER)
        .execute(&left.db.pool)
        .await
        .unwrap();
    assert_eq!(left.remove().await, Removal::NotManager);
    assert!(left.is_there().await);
    assert_eq!(left.volume().await, VolumeStatus::Available);
    left.db.drop().await;
}

#[tokio::test]
async fn a_clone_or_refresh_begins_only_on_an_entry_that_is_there() {
    let Some(mut left) = Left::new().await else {
        return;
    };
    let bindings = PostgresGitRepoBindingRepository::new(left.db.pool.clone());
    left.binding.start_clone();
    assert!(bindings.begin_step(&left.binding).await.unwrap());
    let stored = bindings.find_by_id(&left.binding.id).await.unwrap();
    assert_eq!(stored.unwrap().status, GitRepoStatus::Cloning);

    left.binding.complete_clone("0".repeat(40), 0, None);
    bindings.save(&left.binding).await.unwrap();
    assert_eq!(left.remove().await, Removal::Removed);
    left.binding.start_refresh();
    assert!(!bindings.begin_step(&left.binding).await.unwrap());
    assert!(!left.is_there().await, "the entry came back");
    left.db.drop().await;
}

/// An entry read before a removal, changed and stored after it.
#[tokio::test]
async fn a_change_is_stored_only_on_an_entry_that_is_there() {
    let Some(mut left) = Left::new().await else {
        return;
    };
    let bindings = PostgresGitRepoBindingRepository::new(left.db.pool.clone());
    left.binding.note = Some("a note".to_string());
    assert!(bindings.update(&left.binding).await.unwrap());
    let mut elsewhere = left.binding.clone();
    elsewhere.tenant_id = TenantId::from_string("tenant-other").unwrap();
    elsewhere.note = Some("another's".to_string());
    assert!(!bindings.update(&elsewhere).await.unwrap());
    let stored = bindings.find_by_id(&left.binding.id).await.unwrap();
    assert_eq!(stored.unwrap().note.as_deref(), Some("a note"));

    assert_eq!(left.remove().await, Removal::Removed);
    assert!(!bindings.update(&left.binding).await.unwrap());
    assert!(!left.is_there().await, "the entry came back");
    left.db.drop().await;
}

/// A use and a removal at the same time: whichever is second waits for the
/// first and then answers by it.
#[tokio::test]
async fn a_use_and_a_removal_wait_for_each_other() {
    let Some(left) = Left::new().await else {
        return;
    };
    let run = Uuid::new_v4();
    let mut using = left.db.pool.begin().await.unwrap();
    sqlx::query("INSERT INTO git_repo_run_holds (binding_id, run_id) VALUES ($1, $2)")
        .bind(left.binding.id.0)
        .bind(run)
        .execute(&mut *using)
        .await
        .unwrap();
    let removed = {
        let removal = left.remove();
        tokio::pin!(removal);
        let early = tokio::time::timeout(Duration::from_millis(500), &mut removal).await;
        assert!(early.is_err(), "the removal did not wait: {early:?}");
        using.commit().await.unwrap();
        removal.await
    };
    assert_eq!(removed, Removal::InUse);

    let mut removing = left.db.pool.begin().await.unwrap();
    for sql in [
        "SELECT id FROM git_repo_bindings WHERE id = $1 FOR UPDATE",
        "DELETE FROM git_repo_bindings WHERE id = $1",
    ] {
        sqlx::query(sql)
            .bind(left.binding.id.0)
            .execute(&mut *removing)
            .await
            .unwrap();
    }
    let store = left.store();
    let hold = [left.binding.id];
    let recorded = {
        let recording = store.record_hold(Uuid::new_v4(), &hold);
        tokio::pin!(recording);
        let early = tokio::time::timeout(Duration::from_millis(500), &mut recording).await;
        assert!(early.is_err(), "the use did not wait: {early:?}");
        removing.commit().await.unwrap();
        recording.await
    };
    assert!(
        recorded.is_err(),
        "a use of a removed repository was recorded"
    );
    left.db.drop().await;
}

/// A removal does not wait for a transaction that only refers to the volume,
/// as the insert of a Studio session does.
#[tokio::test]
async fn a_removal_does_not_wait_for_a_reference_to_the_volume() {
    let Some(left) = Left::new().await else {
        return;
    };
    let mut referring = left.db.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM volumes WHERE id = $1 FOR KEY SHARE")
        .bind(left.binding.volume_id.0)
        .execute(&mut *referring)
        .await
        .unwrap();

    let removed = tokio::time::timeout(Duration::from_secs(5), left.remove()).await;
    assert_eq!(removed.expect("the removal waited"), Removal::Removed);
    referring.rollback().await.unwrap();
    left.db.drop().await;
}

#[tokio::test]
async fn a_repository_whose_person_is_a_member_again_stays() {
    let Some(left) = Left::new().await else {
        return;
    };
    PgMembershipRepository::new(left.db.pool.clone())
        .save(&membership(&left.team))
        .await
        .unwrap();

    assert_eq!(left.remove().await, Removal::NotThere);
    assert!(left.is_there().await);
    left.db.drop().await;
}

/// The person is added again while the removal is under way: it waits for
/// that change, then leaves the repository.
#[tokio::test]
async fn a_removal_waits_for_a_change_of_the_membership() {
    let Some(left) = Left::new().await else {
        return;
    };
    let mut adding = left.db.pool.begin().await.unwrap();
    sqlx::query(
        "UPDATE team_memberships SET status = 'active', revoked_at = NULL \
         WHERE team_id = $1 AND user_id = $2",
    )
    .bind(left.team.id.0)
    .bind(PERSON)
    .execute(&mut *adding)
    .await
    .unwrap();

    let removed = {
        let removal = left.remove();
        tokio::pin!(removal);
        let early = tokio::time::timeout(Duration::from_millis(500), &mut removal).await;
        assert!(early.is_err(), "the removal did not wait: {early:?}");
        adding.commit().await.unwrap();
        removal.await
    };

    assert_eq!(removed, Removal::NotThere);
    assert!(left.is_there().await);
    left.db.drop().await;
}

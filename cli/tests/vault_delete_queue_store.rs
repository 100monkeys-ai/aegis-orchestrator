// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The vault deletes owed by deleted records (migration 077; ADR-164,
//! Update of 2026-12-10) against a real PostgreSQL:
//!
//! - deleting a credential binding, a webhook source or a team, or marking
//!   a tenant deleted, owes its secret (or its whole tree) in the same
//!   transaction, and deleting nothing owes nothing;
//! - the node died after that commit, before any vault delete: a drain on
//!   another node does the delete and removes the row;
//! - two nodes claiming at once never take the same row (SKIP LOCKED), and
//!   a failed row is released until its backoff.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; elsewhere the tests say they were
//! skipped and pass.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use aegis_orchestrator_core::application::vault_delete_outbox::{
    VaultDeleteDrain, VaultDeleteQueue, LATE_WRITE,
};
use aegis_orchestrator_core::domain::app_connection::AppSettings;
use aegis_orchestrator_core::domain::credential::{
    CredentialBindingId, CredentialBindingRepository, CredentialMetadata, CredentialProvider,
    CredentialScope, CredentialStatus, CredentialType, GrantTarget, MoveAnswer, MoveRight, Named,
    NamedBy, UserCredentialBinding,
};
use aegis_orchestrator_core::domain::own_mcp::{
    duplicate_name_refusal, OwnMcpRefusal, OwnServerName,
};
use aegis_orchestrator_core::domain::repository::TenantRepository;
use aegis_orchestrator_core::domain::secrets::{SecretPath, SecretStore, SensitiveString};
use aegis_orchestrator_core::domain::team::{MembershipRepository, TeamId, TeamRepository};
use aegis_orchestrator_core::domain::tenancy::TenantStatus;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::webhook_source::WebhookSourceRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_credential::PostgresCredentialBindingRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_team::{
    PgMembershipRepository, PgTeamRepository,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_tenant::PostgresTenantRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_vault_delete_queue::PgVaultDeleteQueue;
use aegis_orchestrator_core::infrastructure::repositories::postgres_webhook_source::PgWebhookSourceRepository;
use aegis_orchestrator_core::infrastructure::secrets_manager::TestSecretStore;
use chrono::Utc;
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");
const REALM: &str = "tenant-zaru-consumer/kv";

fn postgres_url() -> Option<String> {
    match std::env::var("AEGIS_TEST_POSTGRES_URL") {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var_os("CI").is_some() => {
            panic!("AEGIS_TEST_POSTGRES_URL is not set; in CI these tests must reach PostgreSQL")
        }
        _ => {
            eprintln!("skipped: AEGIS_TEST_POSTGRES_URL is not set");
            None
        }
    }
}

struct TestDb {
    server: PgPool,
    name: String,
    pool: PgPool,
}

impl TestDb {
    async fn create() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_vault_deletes_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let options: PgConnectOptions = url.parse::<PgConnectOptions>().unwrap().database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(6)
            .connect_with(options)
            .await
            .expect("connect to the test database");
        MIGRATOR.run(&pool).await.expect("apply every migration");
        Some(Self { server, name, pool })
    }

    async fn remove(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }

    async fn owed(&self) -> Vec<(String, String, bool)> {
        sqlx::query_as("SELECT mount, path, prefix FROM pending_vault_deletes ORDER BY path")
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }

    /// How many of them are kept for a write that may still come.
    async fn late(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM pending_vault_deletes \
             WHERE late_until > now() + interval '9 minutes'",
        )
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }
}

const PERSON: &str = "u-d1e2f3a4b5c64d7e8f90a1b2c3d4e5f6";

async fn binding(pool: &PgPool) -> (Uuid, String) {
    let id = Uuid::new_v4();
    let path = format!("users/{PERSON}/sub-1/credentials/{id}");
    sqlx::query(
        "INSERT INTO credential_bindings (id, owner_user_id, tenant_id, credential_type, \
         provider, label, secret_path) VALUES ($1, 'sub-1', $2, 'api_key', 'p', 'l', $3)",
    )
    .bind(id)
    .bind(PERSON)
    .bind(&path)
    .execute(pool)
    .await
    .expect("insert a credential binding");
    (id, path)
}

#[tokio::test]
async fn deleting_an_owning_record_owes_its_secret_in_the_same_transaction() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let bindings = PostgresCredentialBindingRepository::new(db.pool.clone());
    let (id, path) = binding(&db.pool).await;

    bindings.delete(&CredentialBindingId(id)).await.unwrap();
    assert_eq!(db.owed().await, vec![(REALM.into(), path.clone(), false)]);
    // Deleting it again, or a binding that never was, owes nothing more.
    bindings.delete(&CredentialBindingId(id)).await.unwrap();
    bindings
        .delete(&CredentialBindingId(Uuid::new_v4()))
        .await
        .unwrap();
    assert_eq!(db.owed().await.len(), 1);

    let sources = PgWebhookSourceRepository::new(db.pool.clone());
    sqlx::query(
        "INSERT INTO webhook_sources (tenant_id, name, spec, owner, created_by) \
         VALUES ($1, 'gh', '{\"workflow\": \"ci\"}', \
                 '{\"sub\": \"sub-1\", \"realm\": \"zaru-consumer\", \"kind\": \"consumer_user\"}', \
                 'sub-1')",
    )
    .bind(PERSON)
    .execute(&db.pool)
    .await
    .unwrap();
    let tenant = TenantId::from_string(PERSON).unwrap();
    let source = sources.get(&tenant, "gh").await.unwrap().expect("stored");
    assert!(sources.delete(&source).await.unwrap());
    assert!(!sources.delete(&source).await.unwrap());
    assert!(db.owed().await.contains(&(
        REALM.into(),
        format!("users/{PERSON}/webhooks/gh"),
        false
    )));

    let team_tenant = "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d";
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, 'Team', 'zaru-consumer', 'tenant-zaru-consumer')",
    )
    .bind(team_tenant)
    .execute(&db.pool)
    .await
    .expect("insert the team's tenant");
    let team = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO teams (id, slug, display_name, owner_user_id, tier, tenant_id) \
         VALUES ($1, 'infra', 'Infra', 'sub-1', 'business', $2)",
    )
    .bind(team)
    .bind(team_tenant)
    .execute(&db.pool)
    .await
    .expect("insert a team");
    PgTeamRepository::new(db.pool.clone())
        .delete(&TeamId(team))
        .await
        .unwrap();
    assert!(db
        .owed()
        .await
        .contains(&(REALM.into(), format!("teams/{team_tenant}/"), true)));

    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ('acme', 'Acme', 'acme', 'tenant-acme')",
    )
    .execute(&db.pool)
    .await
    .expect("insert an organisation");
    PostgresTenantRepository::new(db.pool.clone())
        .update_status(
            &TenantId::from_string("acme").unwrap(),
            &TenantStatus::Deleted,
        )
        .await
        .unwrap();
    assert!(db
        .owed()
        .await
        .contains(&("tenant-acme/kv".into(), String::new(), true)));
    // Each is looked at again, for a write that was under way.
    assert_eq!((db.owed().await.len(), db.late().await), (4, 4));

    db.remove().await;
}

const TEAM_TENANT: &str = "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d";

fn path_in(tenant: &TenantId, id: Uuid) -> SecretPath {
    SecretPath::for_tenant(
        tenant.clone(),
        "kv",
        format!("users/{}/sub-1/credentials/{id}", tenant.as_str()),
    )
}

/// A team's own server with one grant, stored and read back.
async fn a_teams_server(repo: &PostgresCredentialBindingRepository) -> UserCredentialBinding {
    let tenant = TenantId::from_string(TEAM_TENANT).unwrap();
    let id = Uuid::new_v4();
    let mut binding = UserCredentialBinding {
        id: CredentialBindingId(id),
        owner_user_id: "sub-1".to_string(),
        tenant_id: tenant.clone(),
        credential_type: CredentialType::Secret,
        provider: CredentialProvider::new("acme-4a5b6c7d"),
        secret_path: path_in(&tenant, id),
        scope: CredentialScope::Team {
            team_id: Uuid::parse_str(TEAM_TENANT.trim_start_matches("t-")).unwrap(),
        },
        status: CredentialStatus::Active,
        metadata: CredentialMetadata {
            label: "Acme".to_string(),
            tags: None,
            service_url: Some("https://mcp.example.test/mcp".to_string()),
            external_account_id: None,
            oauth_scopes: None,
            mailbox: None,
            reach: None,
            calendar: None,
            credential_template: None,
            secret_replaced_at: None,
            app: None,
        },
        grants: Vec::new(),
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    binding.add_grant(GrantTarget::AllAgents, "sub-1".to_string());
    repo.save(&binding).await.expect("store the team's server");
    repo.find_by_id(&binding.id).await.unwrap().expect("stored")
}

/// A move that rests on no team's rows.
const ANY: MoveRight = MoveRight {
    manager: None,
    teams: Vec::new(),
    name: None,
};

/// `from` as its owner's own, in their own tenant.
fn made_personal(from: &UserCredentialBinding) -> UserCredentialBinding {
    let tenant = TenantId::from_string(PERSON).unwrap();
    let mut moved = from.clone();
    moved.secret_path = path_in(&tenant, from.id.0);
    moved.tenant_id = tenant;
    moved.scope = CredentialScope::Personal;
    moved.provider = CredentialProvider::new("acme-5b0d1c2e");
    moved.updated_at = from.updated_at + chrono::Duration::seconds(1);
    moved
}

/// aegis-architecture ITEM-588: the row changes tenant and path and the old
/// secret's delete is owed in one transaction; until then the delete owed is
/// the unused copy's.
#[tokio::test]
async fn a_moved_binding_owes_its_old_secret_and_keeps_its_id_and_grants() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PostgresCredentialBindingRepository::new(db.pool.clone());
    let from = a_teams_server(&repo).await;
    let moved = made_personal(&from);
    let to = &moved.secret_path;
    let due = Utc::now() + chrono::Duration::minutes(10);

    assert!(repo.prepare_move(&from, to, due).await.unwrap());
    assert_eq!(
        db.owed().await,
        vec![(REALM.into(), to.path().to_string(), false)]
    );
    let queue = PgVaultDeleteQueue::new(db.pool.clone());
    let lease = Duration::from_secs(300);
    assert!(
        queue
            .claim("node-a", 10, lease, Utc::now())
            .await
            .unwrap()
            .is_empty(),
        "a drain takes the copy while the move is under way"
    );
    // A second move to the same place waits for the first.
    assert!(!repo.prepare_move(&from, to, due).await.unwrap());

    assert_eq!(
        repo.move_binding(&from, &moved, &ANY).await.unwrap(),
        MoveAnswer::Moved
    );
    assert_eq!(
        db.owed().await,
        vec![(REALM.into(), from.secret_path.path().to_string(), false)]
    );
    // A replacement of the old secret may have been under way.
    assert_eq!(db.late().await, 1);
    let stored = repo.find_by_id(&from.id).await.unwrap().expect("kept");
    assert_eq!(stored.tenant_id, moved.tenant_id);
    assert_eq!(stored.scope, CredentialScope::Personal);
    assert_eq!(stored.provider, moved.provider);
    assert_eq!(stored.secret_path.path(), to.path());
    assert_eq!(stored.created_at, from.created_at);
    assert_eq!(stored.grants.len(), 1);
    assert_eq!(stored.grants[0].id, from.grants[0].id);

    // Who read the row before the move changes nothing, and owes no delete
    // of the secret now in use.
    assert!(!repo.prepare_move(&from, to, due).await.unwrap());
    assert_eq!(
        repo.move_binding(&from, &moved, &ANY).await.unwrap(),
        MoveAnswer::Changed
    );
    assert_eq!(db.owed().await.len(), 1);
    db.remove().await;
}

/// A change is stored, with its grants, only over the row as it was read: a
/// row that was changed meanwhile keeps what it holds, and a deleted one stays
/// gone.
#[tokio::test]
async fn a_change_is_stored_only_over_the_row_as_it_was_read() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PostgresCredentialBindingRepository::new(db.pool.clone());
    let read = a_teams_server(&repo).await;
    let mut first = read.clone();
    first.metadata.service_url = Some("https://new.example.test/mcp".to_string());
    first.grants.clear();
    first.updated_at = read.updated_at + chrono::Duration::seconds(1);
    let mut late = read.clone();
    late.metadata.label = "Late".to_string();
    late.updated_at = read.updated_at + chrono::Duration::seconds(2);
    let mut elsewhere = late.clone();
    elsewhere.tenant_id = TenantId::from_string(PERSON).unwrap();

    assert_eq!(
        repo.update(&first, read.updated_at, &ANY).await.unwrap(),
        MoveAnswer::Moved
    );
    assert_eq!(
        repo.update(&late, read.updated_at, &ANY).await.unwrap(),
        MoveAnswer::Changed
    );
    assert_eq!(
        repo.update(&elsewhere, first.updated_at, &ANY)
            .await
            .unwrap(),
        MoveAnswer::Changed,
        "stored over another tenant's row"
    );
    let kept = repo.find_by_id(&read.id).await.unwrap().expect("kept");
    assert_eq!(kept.metadata.service_url, first.metadata.service_url);
    assert_eq!(kept.metadata.label, read.metadata.label);
    assert_eq!(kept.tenant_id, read.tenant_id);
    assert_eq!(kept.updated_at, first.updated_at);
    assert!(kept.grants.is_empty(), "the late copy's grants came back");

    repo.delete(&read.id).await.unwrap();
    assert_eq!(
        repo.update(&late, first.updated_at, &ANY).await.unwrap(),
        MoveAnswer::Changed
    );
    assert!(repo.find_by_id(&read.id).await.unwrap().is_none());
    db.remove().await;
}

/// Two members that store a change of one row at the same moment: one of them is
/// stored whole, and the other is told that it lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn of_two_changes_at_once_one_is_stored_and_the_other_is_told() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let id = a_teams_server(&PostgresCredentialBindingRepository::new(db.pool.clone()))
        .await
        .id;
    for round in 0..25 {
        let repo = PostgresCredentialBindingRepository::new(db.pool.clone());
        let read = repo.find_by_id(&id).await.unwrap().expect("stored");
        let start = Arc::new(tokio::sync::Barrier::new(2));
        let writer = |installation: &str, seconds: i64| {
            let mut change = read.clone();
            change.metadata.label = format!("{round} {installation}");
            change.metadata.app = Some(AppSettings::checked("11", installation).unwrap());
            change.updated_at = read.updated_at + chrono::Duration::seconds(seconds);
            change.metadata.secret_replaced_at = Some(change.updated_at);
            let repo = PostgresCredentialBindingRepository::new(db.pool.clone());
            let (start, as_read) = (start.clone(), read.updated_at);
            tokio::spawn(async move {
                start.wait().await;
                let answer = repo.update(&change, as_read, &ANY).await.unwrap();
                (answer, change)
            })
        };
        let (one, other) = tokio::join!(writer("33", 1), writer("44", 2));
        let (stored, lost): (Vec<_>, Vec<_>) = [one.unwrap(), other.unwrap()]
            .into_iter()
            .partition(|(answer, _)| *answer == MoveAnswer::Moved);
        assert_eq!((stored.len(), lost.len()), (1, 1), "round {round}");
        assert_eq!(lost[0].0, MoveAnswer::Changed);
        let kept = repo.find_by_id(&id).await.unwrap().expect("kept");
        let change = &stored[0].1;
        assert_eq!(kept.metadata.label, change.metadata.label);
        assert_eq!(kept.metadata.app, change.metadata.app);
        assert_eq!(kept.updated_at, change.updated_at);
        assert_eq!(
            kept.metadata.secret_replaced_at,
            change.metadata.secret_replaced_at
        );
    }
    db.remove().await;
}

/// A change keeps when the secret was last replaced and the App a connection
/// is for, and never sets that time back.
#[tokio::test]
async fn a_change_stores_when_a_secret_was_replaced_and_never_sets_it_back() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PostgresCredentialBindingRepository::new(db.pool.clone());
    let read = a_teams_server(&repo).await;
    let replaced_at = Some(read.updated_at + chrono::Duration::seconds(5));
    let mut replaced = read.clone();
    replaced.metadata.secret_replaced_at = replaced_at;
    replaced.metadata.app = Some(AppSettings::checked("11", "22").unwrap());
    replaced.updated_at = read.updated_at + chrono::Duration::seconds(1);
    assert_eq!(
        repo.update(&replaced, read.updated_at, &ANY).await.unwrap(),
        MoveAnswer::Moved
    );
    let kept = repo.find_by_id(&read.id).await.unwrap().expect("kept");
    assert_eq!(kept.metadata.secret_replaced_at, replaced_at);
    assert_eq!(kept.metadata.app, replaced.metadata.app);

    let mut earlier = kept.clone();
    earlier.metadata.secret_replaced_at = Some(read.updated_at);
    earlier.updated_at = kept.updated_at + chrono::Duration::seconds(1);
    assert_eq!(
        repo.update(&earlier, kept.updated_at, &ANY).await.unwrap(),
        MoveAnswer::Moved
    );
    let kept = repo.find_by_id(&read.id).await.unwrap().expect("kept");
    assert_eq!(kept.metadata.secret_replaced_at, replaced_at);
    db.remove().await;
}

/// The App and the installation of a stored connection change only where it is
/// replaced: a copy read before that and saved after it changes neither.
#[tokio::test]
async fn a_saved_older_copy_leaves_the_installation_that_replaced_its_own() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PostgresCredentialBindingRepository::new(db.pool.clone());
    let mut app = a_teams_server(&repo).await;
    let id = Uuid::new_v4();
    app.id = CredentialBindingId(id);
    app.secret_path = path_in(&app.tenant_id, id);
    app.credential_type = CredentialType::App;
    app.provider = CredentialProvider::new("github-app");
    app.scope = CredentialScope::Personal;
    app.grants.clear();
    app.metadata.service_url = None;
    app.metadata.app = Some(AppSettings::checked("11", "22").unwrap());
    repo.save(&app).await.unwrap();
    let read = repo.find_by_id(&app.id).await.unwrap().expect("stored");
    assert_eq!(read.metadata.app, app.metadata.app);

    let mut replaced = read.clone();
    replaced.metadata.app = Some(AppSettings::checked("11", "33").unwrap());
    replaced.updated_at = read.updated_at + chrono::Duration::seconds(1);
    assert_eq!(
        repo.update(&replaced, read.updated_at, &ANY).await.unwrap(),
        MoveAnswer::Moved
    );
    let mut renamed = read.clone();
    renamed.metadata.label = "Renamed".to_string();
    repo.save(&renamed).await.unwrap();

    let kept = repo.find_by_id(&app.id).await.unwrap().expect("kept");
    assert_eq!(kept.metadata.label, "Renamed");
    assert_eq!(kept.metadata.app, replaced.metadata.app);
    db.remove().await;
}

/// The right is read in the transaction of the move, and of a change within
/// one tenant: once a role or a membership has ended, or the team is
/// suspended, nothing changes.
#[tokio::test]
async fn a_move_is_made_only_while_its_right_holds() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PostgresCredentialBindingRepository::new(db.pool.clone());
    let from = a_teams_server(&repo).await;
    let moved = made_personal(&from);
    let team = Uuid::parse_str(TEAM_TENANT.trim_start_matches("t-")).unwrap();
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, 'Team', 'zaru-consumer', 'tenant-zaru-consumer')",
    )
    .bind(TEAM_TENANT)
    .execute(&db.pool)
    .await
    .expect("insert the team's tenant");
    sqlx::query(
        "INSERT INTO teams (id, slug, display_name, owner_user_id, tier, tenant_id) \
         VALUES ($1, $2, 'Infra', 'sub-1', 'business', $2)",
    )
    .bind(team)
    .bind(TEAM_TENANT)
    .execute(&db.pool)
    .await
    .expect("insert the team");
    sqlx::query(
        "INSERT INTO team_memberships (team_id, user_id, role, status) \
         VALUES ($1, 'sub-1', 'admin', 'active')",
    )
    .bind(team)
    .execute(&db.pool)
    .await
    .expect("insert the membership");
    let right = MoveRight {
        manager: Some("sub-1".to_string()),
        teams: vec![team],
        name: None,
    };
    let due = Utc::now() + chrono::Duration::minutes(10);
    assert!(repo
        .prepare_move(&from, &moved.secret_path, due)
        .await
        .unwrap());

    let mut in_place = from.clone();
    in_place.scope = CredentialScope::Personal;
    in_place.updated_at = from.updated_at + chrono::Duration::seconds(1);

    for (role, membership, status) in [
        ("member", "active", "active"),
        ("admin", "revoked", "active"),
        ("admin", "active", "suspended"),
    ] {
        let case = format!("{role} {membership} in a team that is {status}");
        sqlx::query("UPDATE team_memberships SET role = $2, status = $3 WHERE team_id = $1")
            .bind(team)
            .bind(role)
            .bind(membership)
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE teams SET status = $2 WHERE id = $1")
            .bind(team)
            .bind(status)
            .execute(&db.pool)
            .await
            .unwrap();
        assert_eq!(
            repo.move_binding(&from, &moved, &right).await.unwrap(),
            MoveAnswer::RightEnded,
            "{case}"
        );
        assert_eq!(
            repo.update(&in_place, from.updated_at, &right)
                .await
                .unwrap(),
            MoveAnswer::RightEnded,
            "in place: {case}"
        );
        assert_eq!(
            repo.any_team_suspended(&[team]).await.unwrap(),
            status == "suspended",
            "{case}"
        );
        let kept = repo.find_by_id(&from.id).await.unwrap().expect("kept");
        assert_eq!(kept.tenant_id, from.tenant_id, "{case}");
        assert_eq!(
            db.owed().await,
            vec![(REALM.into(), moved.secret_path.path().to_string(), false)],
            "{case}"
        );
    }

    sqlx::query("UPDATE teams SET status = 'active' WHERE id = $1")
        .bind(team)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        repo.move_binding(&from, &moved, &right).await.unwrap(),
        MoveAnswer::Moved
    );
    db.remove().await;
}

/// A name that another server of the scope has is refused in the transaction
/// of a change and of a move, with the sentence a person reads, and nothing
/// changes.
#[tokio::test]
async fn a_change_or_a_move_to_a_name_that_is_taken_changes_nothing() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PostgresCredentialBindingRepository::new(db.pool.clone());
    let acme = a_teams_server(&repo).await;
    let mut from = a_teams_server(&repo).await;
    from.provider = CredentialProvider::new("notes-4a5b6c7d");
    repo.save(&from).await.unwrap();
    let from = repo.find_by_id(&from.id).await.unwrap().expect("stored");
    let acme_in = |tenant: &str, owner: &str| OwnServerName {
        name: "acme".to_string(),
        owner: owner.to_string(),
        tenant_id: TenantId::from_string(tenant).unwrap(),
        except: Some(from.id),
        remote_servers: Vec::new(),
    };
    let to_name = |name: &OwnServerName| MoveRight {
        name: Some(name.clone()),
        ..ANY
    };
    let taken = OwnMcpRefusal::Unprocessable(duplicate_name_refusal("acme", "Acme"));

    let in_team = acme_in(TEAM_TENANT, TEAM_TENANT);
    assert_eq!(in_team.family(), acme.provider.as_str());
    let mut renamed = from.clone();
    renamed.provider = CredentialProvider::new(in_team.family());
    renamed.updated_at = from.updated_at + chrono::Duration::seconds(1);
    let refused = repo
        .update(&renamed, from.updated_at, &to_name(&in_team))
        .await
        .expect_err("the team has a server of that name");
    assert_eq!(refused.downcast::<OwnMcpRefusal>().unwrap(), taken);

    let of_person = acme_in(PERSON, "sub-1");
    let mut held = made_personal(&acme);
    held.id = CredentialBindingId(Uuid::new_v4());
    held.secret_path = path_in(&held.tenant_id, held.id.0);
    held.provider = CredentialProvider::new(of_person.family());
    held.grants.clear();
    repo.save(&held).await.unwrap();
    let mut moved = made_personal(&from);
    moved.provider = held.provider.clone();
    let due = Utc::now() + chrono::Duration::minutes(10);
    assert!(repo
        .prepare_move(&from, &moved.secret_path, due)
        .await
        .unwrap());
    let refused = repo
        .move_binding(&from, &moved, &to_name(&of_person))
        .await
        .expect_err("the person has a server of that name");
    assert_eq!(refused.downcast::<OwnMcpRefusal>().unwrap(), taken);

    let kept = repo.find_by_id(&from.id).await.unwrap().expect("kept");
    assert_eq!(kept.provider, from.provider);
    assert_eq!(kept.tenant_id, from.tenant_id);
    assert_eq!(kept.updated_at, from.updated_at);

    // The name is free once its server is gone.
    repo.delete(&held.id).await.unwrap();
    assert_eq!(
        repo.move_binding(&from, &moved, &to_name(&of_person))
            .await
            .unwrap(),
        MoveAnswer::Moved
    );
    db.remove().await;
}

#[tokio::test]
async fn a_move_that_is_not_made_leaves_the_row_and_deletes_only_the_copy() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PostgresCredentialBindingRepository::new(db.pool.clone());
    let from = a_teams_server(&repo).await;
    let moved = made_personal(&from);
    let to = &moved.secret_path;
    let due = Utc::now() + chrono::Duration::minutes(10);

    // Not prepared: nothing holds the place, so nothing moves.
    assert_eq!(
        repo.move_binding(&from, &moved, &ANY).await.unwrap(),
        MoveAnswer::Changed
    );
    assert!(db.owed().await.is_empty());

    // Given up: the copy is due at once, and no longer moved to.
    assert!(repo.prepare_move(&from, to, due).await.unwrap());
    repo.give_up_secret(to).await.unwrap();
    // The copy's write may not have been answered, and be made later.
    assert_eq!(db.late().await, 1);
    let queue = PgVaultDeleteQueue::new(db.pool.clone());
    let claimed = queue
        .claim(
            "node-a",
            10,
            Duration::from_secs(300),
            Utc::now() + chrono::Duration::seconds(5),
        )
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].path, to.path());
    assert_eq!(
        repo.move_binding(&from, &moved, &ANY).await.unwrap(),
        MoveAnswer::Changed,
        "moved onto a copy that a drain is deleting"
    );

    let kept = repo.find_by_id(&from.id).await.unwrap().expect("kept");
    assert_eq!(kept.tenant_id, from.tenant_id);
    assert_eq!(kept.scope, from.scope);
    assert_eq!(kept.secret_path.path(), from.secret_path.path());
    db.remove().await;
}

/// A new binding takes its secret back from the delete owed there in the
/// transaction that stores it, and is not stored where none is owed.
#[tokio::test]
async fn a_new_binding_is_stored_only_with_the_secret_prepared_for_it() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PostgresCredentialBindingRepository::new(db.pool.clone());
    let mut new = a_teams_server(&repo).await;
    let id = Uuid::new_v4();
    new.id = CredentialBindingId(id);
    new.secret_path = path_in(&new.tenant_id, id);
    new.grants.clear();
    let at = &new.secret_path;
    let due = Utc::now() + chrono::Duration::minutes(10);

    repo.add(&new)
        .await
        .expect_err("nothing holds its secret for it");
    assert!(repo.find_by_id(&new.id).await.unwrap().is_none());

    assert!(repo.prepare_secret(at, due).await.unwrap());
    assert!(!repo.prepare_secret(at, due).await.unwrap());
    assert_eq!(
        db.owed().await,
        vec![(REALM.into(), at.path().to_string(), false)]
    );
    repo.add(&new).await.unwrap();
    assert!(repo.find_by_id(&new.id).await.unwrap().is_some());
    assert!(db.owed().await.is_empty());
    // Given up by a writer whose answer was lost, it is still the row's.
    repo.give_up_secret(at).await.unwrap();
    assert!(db.owed().await.is_empty());
    db.remove().await;
}

/// Of two completions of one pending binding, one gets to write its secret,
/// and one that read the row before that owes no delete of the secret in use.
#[tokio::test]
async fn a_pending_binding_is_connected_once() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PostgresCredentialBindingRepository::new(db.pool.clone());
    let pending = a_teams_server(&repo).await;
    let mut connected = pending.clone();
    connected.secret_path = path_in(&pending.tenant_id, Uuid::new_v4());
    connected.updated_at = pending.updated_at + chrono::Duration::seconds(1);
    let at = &connected.secret_path;
    let due = Utc::now() + chrono::Duration::minutes(10);

    // Not prepared: nothing holds the secret, so nothing changes.
    assert_eq!(
        repo.connect(&connected, pending.updated_at).await.unwrap(),
        MoveAnswer::Changed
    );
    let kept = repo.find_by_id(&pending.id).await.unwrap().expect("kept");
    assert_eq!(kept.secret_path.path(), pending.secret_path.path());

    assert!(repo.prepare_connection(&pending, at, due).await.unwrap());
    assert!(!repo.prepare_connection(&pending, at, due).await.unwrap());
    assert_eq!(
        repo.connect(&connected, pending.updated_at).await.unwrap(),
        MoveAnswer::Moved
    );
    assert!(db.owed().await.is_empty());
    let kept = repo.find_by_id(&pending.id).await.unwrap().expect("kept");
    assert_eq!(kept.secret_path.path(), at.path());

    assert!(!repo.prepare_connection(&pending, at, due).await.unwrap());
    assert!(db.owed().await.is_empty());
    db.remove().await;
}

/// A value written for a binding whose row was moved meanwhile lies where no
/// row names it: its delete is owed. One that the row names is kept.
#[tokio::test]
async fn a_value_that_no_row_names_is_owed_a_delete() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PostgresCredentialBindingRepository::new(db.pool.clone());
    let from = a_teams_server(&repo).await;
    let old = &from.secret_path;
    assert!(!repo.owe_unnamed(&from.id, old).await.unwrap());
    assert!(db.owed().await.is_empty());

    let moved = made_personal(&from);
    let due = Utc::now() + chrono::Duration::minutes(10);
    assert!(repo
        .prepare_move(&from, &moved.secret_path, due)
        .await
        .unwrap());
    assert_eq!(
        repo.move_binding(&from, &moved, &ANY).await.unwrap(),
        MoveAnswer::Moved
    );
    // The old secret's delete is done before the value is written there.
    sqlx::query("DELETE FROM pending_vault_deletes")
        .execute(&db.pool)
        .await
        .unwrap();

    let owed = vec![(REALM.to_string(), old.path().to_string(), false)];
    assert!(repo.owe_unnamed(&from.id, old).await.unwrap());
    assert_eq!(db.owed().await, owed);
    assert_eq!(db.late().await, 1);
    // Also where the delete was owed already, for a value known to be there.
    sqlx::query("UPDATE pending_vault_deletes SET late_until = NULL")
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(repo.owe_unnamed(&from.id, old).await.unwrap());
    assert_eq!(db.owed().await, owed);
    assert_eq!(db.late().await, 1);
    assert!(!repo
        .owe_unnamed(&from.id, &moved.secret_path)
        .await
        .unwrap());
    assert_eq!(db.owed().await, owed);
    db.remove().await;
}

/// What names a connection in its workspace: its owner's profiles and
/// schedules that can still run, and the workspace's repositories.
#[tokio::test]
async fn what_names_a_connection_is_found_in_its_workspace() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PostgresCredentialBindingRepository::new(db.pool.clone());
    let named = a_teams_server(&repo).await;
    let other = a_teams_server(&repo).await;
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, 'Team', 'zaru-consumer', 'tenant-zaru-consumer')",
    )
    .bind(TEAM_TENANT)
    .execute(&db.pool)
    .await
    .unwrap();

    let mut profiles = Vec::new();
    for (name, sub, tenant, binding, deleted) in [
        ("Research", "sub-1", TEAM_TENANT, &named, false),
        ("Gone", "sub-1", TEAM_TENANT, &named, true),
        ("Other key", "sub-1", TEAM_TENANT, &other, false),
        ("Somebody's", "sub-2", TEAM_TENANT, &named, false),
        ("Elsewhere", "sub-1", PERSON, &named, false),
    ] {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO profiles (id, tenant_id, user_sub, name, deleted_at) \
             VALUES ($1, $2, $3, $4, CASE WHEN $5 THEN now() END)",
        )
        .bind(id)
        .bind(tenant)
        .bind(sub)
        .bind(name)
        .bind(deleted)
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO profile_bindings (profile_id, binding_id, position) VALUES ($1, $2, 0)",
        )
        .bind(id)
        .bind(binding.id.0)
        .execute(&db.pool)
        .await
        .unwrap();
        profiles.push(id);
    }

    let mut schedules = Vec::new();
    for (name, state, binding) in [
        ("Every morning", "paused", &named),
        ("Done", "completed", &named),
        ("Other", "active", &other),
    ] {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO schedules (id, tenant_id, owner_sub, owner_realm, owner_kind, name, \
             target_kind, target, contexts, run_at, state, temporal_schedule_id, created_at, \
             updated_at) VALUES ($1, $2, 'sub-1', 'zaru-consumer', 'consumer_user', $3, 'agent', \
             'a', $4, now(), $5, 't', now(), now())",
        )
        .bind(id)
        .bind(TEAM_TENANT)
        .bind(name)
        .bind(serde_json::json!({ "acme": binding.id.0, "github": null }))
        .bind(state)
        .execute(&db.pool)
        .await
        .unwrap();
        schedules.push(id);
    }

    let volume = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO volumes (id, name, tenant_id, storage_class, backend, size_limit_bytes, \
         status, ownership) VALUES ($1, 'clone', $2, '{}', '{}', 1000, '\"Available\"', '{}')",
    )
    .bind(volume)
    .bind(TEAM_TENANT)
    .execute(&db.pool)
    .await
    .unwrap();
    let mut repositories = Vec::new();
    for (label, binding) in [("site", &named), ("docs", &other)] {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO git_repo_bindings (id, tenant_id, credential_binding_id, repo_url, \
             git_ref_type, git_ref_value, volume_id, label) \
             VALUES ($1, $2, $3, 'https://git.example.test/r', 'branch', 'main', $4, $5)",
        )
        .bind(id)
        .bind(TEAM_TENANT)
        .bind(binding.id.0)
        .bind(volume)
        .bind(label)
        .execute(&db.pool)
        .await
        .unwrap();
        repositories.push(id);
    }

    let found = repo.named_by(&named).await.unwrap();
    let thing = |id: Uuid, name: &str| Named {
        id,
        name: name.to_string(),
    };
    assert_eq!(
        found,
        NamedBy {
            profiles: vec![thing(profiles[0], "Research")],
            repositories: vec![thing(repositories[0], "site")],
            schedules: vec![thing(schedules[0], "Every morning")],
        }
    );
    db.remove().await;
}

/// `from` again under a new id, as `owner`'s own in `tenant`, stored.
async fn an_own_one(
    repo: &PostgresCredentialBindingRepository,
    from: &UserCredentialBinding,
    owner: &str,
    tenant: &str,
) -> UserCredentialBinding {
    let tenant = TenantId::from_string(tenant).unwrap();
    let id = Uuid::new_v4();
    let mut binding = from.clone();
    binding.id = CredentialBindingId(id);
    binding.owner_user_id = owner.to_string();
    binding.secret_path = SecretPath::for_tenant(
        tenant.clone(),
        "kv",
        format!("users/{}/{owner}/credentials/{id}", tenant.as_str()),
    );
    binding.tenant_id = tenant;
    binding.scope = CredentialScope::Personal;
    binding.provider = CredentialProvider::new(format!("own-{}", id.simple()));
    binding.grants.clear();
    repo.save(&binding).await.expect("store the binding");
    binding
}

/// Zaru ADR-0085 S10 (aegis-architecture ITEM-619): what a member kept for
/// themselves alone in a team goes with their membership, and each secret's
/// delete is owed in that transaction. What they shared with the team, another
/// member's own and what lies in their own workspace stay.
#[tokio::test]
async fn the_end_of_a_membership_takes_what_was_that_members_alone_in_the_team() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PostgresCredentialBindingRepository::new(db.pool.clone());
    let team = Uuid::parse_str(TEAM_TENANT.trim_start_matches("t-")).unwrap();
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, 'Team', 'zaru-consumer', 'tenant-zaru-consumer')",
    )
    .bind(TEAM_TENANT)
    .execute(&db.pool)
    .await
    .expect("insert the team's tenant");
    sqlx::query(
        "INSERT INTO teams (id, slug, display_name, owner_user_id, tier, tenant_id) \
         VALUES ($1, $2, 'Infra', 'owner-sub', 'business', $2)",
    )
    .bind(team)
    .bind(TEAM_TENANT)
    .execute(&db.pool)
    .await
    .expect("insert the team");
    sqlx::query(
        "INSERT INTO team_memberships (team_id, user_id, role, status) \
         VALUES ($1, 'sub-1', 'member', 'active'), ($1, 'sub-2', 'member', 'active')",
    )
    .bind(team)
    .execute(&db.pool)
    .await
    .expect("insert the memberships");

    let shared = a_teams_server(&repo).await;
    let own = an_own_one(&repo, &shared, "sub-1", TEAM_TENANT).await;
    let second = an_own_one(&repo, &shared, "sub-1", TEAM_TENANT).await;
    let anothers = an_own_one(&repo, &shared, "sub-2", TEAM_TENANT).await;
    let at_home = an_own_one(&repo, &shared, "sub-1", PERSON).await;

    let members = PgMembershipRepository::new(db.pool.clone());
    members
        .revoke(&TeamId(team), "sub-1")
        .await
        .expect("end the membership");

    for gone in [&own, &second] {
        assert!(
            repo.find_by_id(&gone.id).await.unwrap().is_none(),
            "what was the member's alone in the team is still stored"
        );
    }
    for (kept, which) in [
        (&shared, "what the member shared with the team"),
        (&anothers, "another member's own"),
        (&at_home, "what lies in the member's own workspace"),
    ] {
        assert!(
            repo.find_by_id(&kept.id).await.unwrap().is_some(),
            "{which} is gone"
        );
    }
    let mut expected = vec![
        (REALM.to_string(), own.secret_path.path().to_string(), false),
        (
            REALM.to_string(),
            second.secret_path.path().to_string(),
            false,
        ),
    ];
    expected.sort();
    let mut owed = db.owed().await;
    owed.sort();
    assert_eq!(owed, expected);
    // A replacement of either secret may have been under way.
    assert_eq!(db.late().await, 2);

    // Ended again, it owes nothing more and takes nothing more.
    members
        .revoke(&TeamId(team), "sub-1")
        .await
        .expect("end it again");
    assert_eq!(db.owed().await.len(), 2);
    assert!(repo.find_by_id(&shared.id).await.unwrap().is_some());
    db.remove().await;
}

#[tokio::test]
async fn a_claim_is_renewed_only_by_the_node_that_still_has_it() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    sqlx::query("INSERT INTO pending_vault_deletes (mount, path) VALUES ($1, 'users/x')")
        .bind(REALM)
        .execute(&db.pool)
        .await
        .unwrap();
    let queue = PgVaultDeleteQueue::new(db.pool.clone());
    let lease = Duration::from_secs(300);
    let now = Utc::now() + chrono::Duration::seconds(5);
    let id = queue.claim("node-a", 1, lease, now).await.unwrap()[0].id;

    // Renewed, it holds past the first lease.
    let later = now + chrono::Duration::seconds(200);
    assert!(queue.renew(id, "node-a", lease, later).await.unwrap());
    let first_lease_over = now + chrono::Duration::seconds(301);
    let taken = queue.claim("node-b", 1, lease, first_lease_over).await;
    assert!(taken.unwrap().is_empty());

    // Lapsed and taken by another node, it is lost.
    let lapsed = later + chrono::Duration::seconds(301);
    let taken = queue.claim("node-b", 1, lease, lapsed).await.unwrap();
    assert_eq!(taken.len(), 1);
    assert!(!queue.renew(id, "node-a", lease, lapsed).await.unwrap());
    assert!(queue.renew(id, "node-b", lease, lapsed).await.unwrap());

    assert!(queue.complete(id, lapsed).await.unwrap());
    assert!(!queue.renew(id, "node-b", lease, lapsed).await.unwrap());
    db.remove().await;
}

#[tokio::test]
async fn a_delete_owed_by_a_node_that_died_after_its_commit_is_done_by_another_node() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let vault = Arc::new(TestSecretStore::new());
    let (id, path) = binding(&db.pool).await;
    let value = || HashMap::from([("f".to_string(), SensitiveString::new("v"))]);
    vault.write(REALM, &path, value()).await.unwrap();
    // Node A commits the delete and dies before the vault delete.
    PostgresCredentialBindingRepository::new(db.pool.clone())
        .delete(&CredentialBindingId(id))
        .await
        .unwrap();
    assert!(vault.read(REALM, &path).await.is_ok());

    let drain = VaultDeleteDrain::new(
        vault.clone(),
        Arc::new(PgVaultDeleteQueue::new(db.pool.clone())),
        "node-b",
    );
    let report = drain.drain_once(Utc::now()).await.unwrap();

    assert_eq!((report.completed, report.waiting), (0, 1));
    assert!(vault.read(REALM, &path).await.is_err());

    // A replacement of the value was under way, and the vault made it late.
    vault.write(REALM, &path, value()).await.unwrap();
    let after = Utc::now() + chrono::Duration::from_std(LATE_WRITE).unwrap();
    let report = drain.drain_once(after).await.unwrap();
    assert_eq!((report.completed, report.waiting), (0, 1));
    assert!(vault.read(REALM, &path).await.is_err());
    let later = after + chrono::Duration::minutes(1);
    assert_eq!(drain.drain_once(later).await.unwrap().completed, 1);
    assert!(db.owed().await.is_empty());
    db.remove().await;
}

#[tokio::test]
async fn two_nodes_claiming_at_once_never_take_the_same_row() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    for i in 0..60 {
        sqlx::query("INSERT INTO pending_vault_deletes (mount, path) VALUES ($1, $2)")
            .bind(REALM)
            .bind(format!("users/{PERSON}/sub-1/credentials/{i}"))
            .execute(&db.pool)
            .await
            .unwrap();
    }
    let a = PgVaultDeleteQueue::new(db.pool.clone());
    let b = PgVaultDeleteQueue::new(db.pool.clone());
    let now = Utc::now();
    let lease = Duration::from_secs(300);

    let (ta, tb) = tokio::join!(
        a.claim("node-a", 40, lease, now),
        b.claim("node-b", 40, lease, now)
    );
    let (ta, tb) = (ta.unwrap(), tb.unwrap());

    assert_eq!(ta.len() + tb.len(), 60, "{} + {}", ta.len(), tb.len());
    let mut ids: Vec<Uuid> = ta.iter().chain(tb.iter()).map(|p| p.id).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 60, "a row was claimed twice");
    // Claimed rows are not claimed again before the lease ends.
    assert!(a.claim("node-c", 100, lease, now).await.unwrap().is_empty());

    // A failed row is released and due only at its backoff.
    let failed = ta[0].id;
    a.retry_later(failed, "503", now + chrono::Duration::seconds(30))
        .await
        .unwrap();
    assert!(a.claim("node-c", 100, lease, now).await.unwrap().is_empty());
    let later = a
        .claim("node-c", 100, lease, now + chrono::Duration::seconds(31))
        .await
        .unwrap();
    assert_eq!(later.iter().map(|p| p.id).collect::<Vec<_>>(), vec![failed]);
    assert_eq!(later[0].attempts, 1, "the attempts before this one");
    db.remove().await;
}

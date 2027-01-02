// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A deleted tenant is erased, and nothing of another's is
//!
//! Each test has a PostgreSQL database of its own holding every migration
//! (`test_db`). Ann has a personal tenant, `u-ann`; Ann and Bob share the team
//! tenant `t-duo`.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** Contract of the tenant erasure

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use aegis_orchestrator_core::domain::repository::TenantRepository;
use aegis_orchestrator_core::domain::storage::StorageProvider;
use aegis_orchestrator_core::domain::team::{TeamId, TeamRepository};
use aegis_orchestrator_core::domain::tenancy::TenantStatus;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::account_closing::{
    AccountState, AccountTenants, PgAccountTenants,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_team::PgTeamRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_tenant::PostgresTenantRepository;
use aegis_orchestrator_core::infrastructure::storage::TestStorageProvider;
use aegis_orchestrator_core::infrastructure::tenant_erasure::{
    LoginRemoval, Outcome, TenantErasure, ERASED, ERASED_LAST, GRACE_DAYS, KEPT, NOT_ONE_TENANTS,
    OF_PERSON,
};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

const ANN: &str = "u-ann";
const TEAM: &str = "t-duo";
/// A person as Keycloak names one, and their own tenant.
const SUB: &str = "0b1e2c3d-0000-4000-8000-000000000001";
const OWN: &str = "u-0b1e2c3d000040008000000000000001";

async fn tenant(pool: &PgPool, slug: &str) {
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, 'A name', 'zaru-consumer', 'x/')",
    )
    .bind(slug)
    .execute(pool)
    .await
    .unwrap();
}

async fn deleted_since(pool: &PgPool, slug: &str, at: DateTime<Utc>) {
    sqlx::query("UPDATE tenants SET status = 'deleted', deleted_at = $2 WHERE slug = $1")
        .bind(slug)
        .bind(at)
        .execute(pool)
        .await
        .unwrap();
}

/// A volume of `tenant` that belongs to `person`, with its directory.
async fn volume(
    pool: &PgPool,
    storage: &TestStorageProvider,
    tenant: &str,
    person: &str,
    path: &str,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO volumes \
             (id, name, tenant_id, storage_class, backend, size_limit_bytes, status, ownership, \
              owner_user_id) \
         VALUES ($1, 'v', $2, $3, $4, 1024, $5, $6, $7)",
    )
    .bind(id)
    .bind(tenant)
    .bind(json!({"type": "persistent"}))
    .bind(json!({"type": "seaweed-f-s", "filer_endpoint": "http://localhost:8888", "remote_path": path}))
    .bind(json!("available"))
    .bind(json!({"type": "persistent", "owner": person}))
    .bind(person)
    .execute(pool)
    .await
    .unwrap();
    let _ = storage.create_directory(path).await;
    id
}

/// A volume of `tenant` on `backend`, as the volume's record holds one.
async fn volume_on(pool: &PgPool, tenant: &str, backend: serde_json::Value) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO volumes \
             (id, name, tenant_id, storage_class, backend, size_limit_bytes, status, ownership, \
              owner_user_id) \
         VALUES ($1, $2, $3, $4, $5, 1024, $6, $7, 'ann')",
    )
    .bind(id)
    .bind(format!("v-{id}"))
    .bind(tenant)
    .bind(json!({"type": "persistent"}))
    .bind(backend)
    .bind(json!("available"))
    .bind(json!({"type": "persistent", "owner": "ann"}))
    .execute(pool)
    .await
    .unwrap();
    id
}

/// One row of `tenant` in each table that came after the first erase was
/// written: a run's step, a step's log and its output, a security context, a
/// secret sent to a machine, and a connection of a run.
async fn later_rows(pool: &PgPool, tenant: &str) {
    let run: Uuid = sqlx::query_scalar("SELECT id FROM executions WHERE tenant_id = $1 LIMIT 1")
        .bind(tenant)
        .fetch_one(pool)
        .await
        .unwrap();
    let log = Uuid::new_v4();
    for sql in [
        "INSERT INTO execution_steps \
             (execution_id, tenant_id, iteration, step_index, step, step_sha256) \
         VALUES ($1, $2, 1, 0, '{}', 'x')",
        "INSERT INTO network_events \
             (execution_id, tenant_id, container_role, kind, occurred_at, event) \
         VALUES ($1, $2, 'step', 'NetworkConnectionAllowed', NOW(), '{}')",
        "INSERT INTO edge_secrets_sent (node_id, tenant_id, name) VALUES ($1, $2, 'a/b#c')",
        "INSERT INTO security_contexts (id, tenant_id, name, source) VALUES ($1, $2, 'own', 'api')",
    ] {
        sqlx::query(sql)
            .bind(run)
            .bind(tenant)
            .execute(pool)
            .await
            .unwrap();
    }
    sqlx::query(
        "INSERT INTO workflow_step_tries \
             (id, execution_id, tenant_id, state_name, step_name, visit, attempt, phase, \
              server_id, server_name, image) \
         VALUES ($1, $2, $3, 'build', 'build', 1, 1, 'ended', 's', 's', 'alpine')",
    )
    .bind(log)
    .bind(run)
    .bind(tenant)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO workflow_step_output (log_id, at, stream, bytes, text, printed_at) \
         VALUES ($1, 0, 'stdout', 2, 'hi', NOW())",
    )
    .bind(log)
    .execute(pool)
    .await
    .unwrap();
}

async fn agent(pool: &PgPool, tenant: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO agents \
             (id, tenant_id, name, manifest_yaml, manifest_json, runtime, security_policy) \
         VALUES ($1, $2, 'writer', 'x', '{}', 'python:3.11', '{}')",
    )
    .bind(id)
    .bind(tenant)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// A run in `tenant` that `person` started.
async fn run(pool: &PgPool, tenant: &str, person: &str, agent: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO executions \
             (id, tenant_id, agent_id, input, initiating_user_sub, security_context_name) \
         VALUES ($1, $2, $3, '{}', $4, 'zaru-free')",
    )
    .bind(id)
    .bind(tenant)
    .bind(agent)
    .bind(person)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn count(pool: &PgPool, table: &str, tenant: &str) -> i64 {
    sqlx::query_scalar(&format!(
        "SELECT count(*) FROM {table} WHERE tenant_id = $1"
    ))
    .bind(tenant)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Ann's own agent, run and volume, and a team where Ann and Bob each have a
/// run and a volume.
async fn ann_and_the_team(pool: &PgPool, storage: &TestStorageProvider) -> Uuid {
    tenant(pool, ANN).await;
    tenant(pool, TEAM).await;
    storage
        .create_directory("/aegis/volumes/u-ann")
        .await
        .unwrap();
    let own = agent(pool, ANN).await;
    run(pool, ANN, "ann", own).await;
    volume(pool, storage, ANN, "ann", "/aegis/volumes/u-ann/v1").await;

    let shared = agent(pool, TEAM).await;
    for person in ["ann", "bob"] {
        run(pool, TEAM, person, shared).await;
        let path = format!("/aegis/volumes/t-duo/{person}");
        volume(pool, storage, TEAM, person, &path).await;
    }
    let team = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO teams (id, slug, display_name, owner_user_id, tier, tenant_id) \
         VALUES ($1, 'duo', 'Duo', 'bob', 'business', $2)",
    )
    .bind(team)
    .bind(TEAM)
    .execute(pool)
    .await
    .unwrap();
    for person in ["ann", "bob"] {
        sqlx::query(
            "INSERT INTO team_memberships (team_id, user_id, role, status) \
             VALUES ($1, $2, 'member', 'active')",
        )
        .bind(team)
        .bind(person)
        .execute(pool)
        .await
        .unwrap();
    }
    team
}

fn erasure(db: &TestDb, storage: &Arc<TestStorageProvider>, enabled: bool) -> TenantErasure {
    TenantErasure::new(db.pool.clone(), storage.clone(), enabled)
}

/// The hardest one: Ann's account goes, and the team keeps everything, what
/// Ann made there and what Bob did.
#[tokio::test]
async fn a_persons_erase_leaves_the_team_they_shared_whole() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let storage = Arc::new(TestStorageProvider::new());
    ann_and_the_team(&db.pool, &storage).await;
    let now = Utc::now();
    deleted_since(&db.pool, ANN, now - Duration::days(22)).await;

    let passes = erasure(&db, &storage, true).pass(now).await.unwrap();

    assert_eq!(passes.len(), 1);
    assert_eq!(passes[0].tenant, ANN);
    assert_eq!(passes[0].outcome, Outcome::Erased);
    for table in ["agents", "executions", "volumes"] {
        assert_eq!(count(&db.pool, table, ANN).await, 0, "{table}");
    }
    assert_eq!(count(&db.pool, "agents", TEAM).await, 1);
    assert_eq!(count(&db.pool, "executions", TEAM).await, 2);
    assert_eq!(count(&db.pool, "volumes", TEAM).await, 2);
    let members: i64 = sqlx::query_scalar("SELECT count(*) FROM team_memberships")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(members, 2);
    let directories = storage.directories.lock().await;
    assert!(!directories.contains_key("/aegis/volumes/u-ann"));
    assert!(directories.contains_key("/aegis/volumes/t-duo/ann"));
    assert!(directories.contains_key("/aegis/volumes/t-duo/bob"));
    drop(directories);

    // The tenant's row stays without its name, one audit row says so, and the
    // next pass has nothing to do.
    let name: String = sqlx::query_scalar("SELECT display_name FROM tenants WHERE slug = $1")
        .bind(ANN)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(name, ANN);
    assert!(erasure(&db, &storage, true)
        .pass(Utc::now())
        .await
        .unwrap()
        .is_empty());
    db.drop().await;
}

#[tokio::test]
async fn while_it_is_off_a_pass_counts_and_erases_nothing() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let storage = Arc::new(TestStorageProvider::new());
    ann_and_the_team(&db.pool, &storage).await;
    let now = Utc::now();
    deleted_since(&db.pool, ANN, now - Duration::days(22)).await;

    let passes = erasure(&db, &storage, false).pass(now).await.unwrap();

    assert_eq!(passes[0].outcome, Outcome::Counted);
    assert_eq!(passes[0].rows["executions"], 1);
    assert_eq!(passes[0].rows["volumes"], 1);
    assert_eq!(count(&db.pool, "executions", ANN).await, 1);
    assert!(storage
        .directories
        .lock()
        .await
        .contains_key("/aegis/volumes/u-ann"));
    let audited: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_audit_log")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(audited, 0);
    db.drop().await;
}

#[tokio::test]
async fn a_tenant_in_use_inside_its_time_or_shared_by_many_is_not_taken() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let storage = Arc::new(TestStorageProvider::new());
    ann_and_the_team(&db.pool, &storage).await;
    let now = Utc::now();
    deleted_since(&db.pool, ANN, now - Duration::days(20)).await;
    deleted_since(&db.pool, "zaru-consumer", now - Duration::days(90)).await;

    assert!(erasure(&db, &storage, true)
        .pass(now)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(count(&db.pool, "executions", ANN).await, 1);
    db.drop().await;
}

/// A team's run on Ann's agent would go with the agent, and a team's volume
/// in Ann's directory with the directory: neither is touched, nor is Ann's.
#[tokio::test]
async fn what_another_tenant_stands_on_stops_the_erase() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let storage = Arc::new(TestStorageProvider::new());
    ann_and_the_team(&db.pool, &storage).await;
    let anns: Uuid = sqlx::query_scalar("SELECT id FROM agents WHERE tenant_id = $1")
        .bind(ANN)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    run(&db.pool, TEAM, "bob", anns).await;
    let inside = "/aegis/volumes/u-ann/bobs";
    volume(&db.pool, &storage, TEAM, "bob", inside).await;
    let now = Utc::now();
    deleted_since(&db.pool, ANN, now - Duration::days(22)).await;

    let passes = erasure(&db, &storage, true).pass(now).await.unwrap();

    let Outcome::Blocked(why) = &passes[0].outcome else {
        panic!("not stopped: {passes:?}");
    };
    assert_eq!(why.len(), 2, "{why:?}");
    assert_eq!(count(&db.pool, "executions", TEAM).await, 3);
    assert_eq!(count(&db.pool, "executions", ANN).await, 1);
    assert!(storage
        .directories
        .lock()
        .await
        .contains_key("/aegis/volumes/u-ann"));
    db.drop().await;
}

/// The process stopped after the files and one table: the next pass takes the
/// rest.
#[tokio::test]
async fn an_erase_that_stopped_is_taken_up_by_the_next_pass() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let storage = Arc::new(TestStorageProvider::new());
    ann_and_the_team(&db.pool, &storage).await;
    let now = Utc::now();
    deleted_since(&db.pool, ANN, now - Duration::days(22)).await;
    storage
        .delete_directory("/aegis/volumes/u-ann")
        .await
        .unwrap();
    sqlx::query("DELETE FROM executions WHERE tenant_id = $1")
        .bind(ANN)
        .execute(&db.pool)
        .await
        .unwrap();

    let passes = erasure(&db, &storage, true).pass(now).await.unwrap();

    assert_eq!(passes[0].outcome, Outcome::Erased);
    assert_eq!(count(&db.pool, "volumes", ANN).await, 0);
    assert_eq!(count(&db.pool, "executions", TEAM).await, 2);
    db.drop().await;
}

/// The logins a test's erase removes, or refuses to.
struct Logins {
    removed: Mutex<Vec<String>>,
    refuse: AtomicBool,
}

#[async_trait]
impl LoginRemoval for Logins {
    async fn remove(&self, sub: &str) -> anyhow::Result<()> {
        anyhow::ensure!(!self.refuse.load(Ordering::SeqCst), "Keycloak is down");
        self.removed.lock().unwrap().push(sub.to_string());
        Ok(())
    }
}

/// The login holds the person's name and address: a personal tenant is erased
/// only once it is gone, and the person is no member of a team any more.
#[tokio::test]
async fn a_persons_login_goes_before_their_erase_is_done() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let storage = Arc::new(TestStorageProvider::new());
    ann_and_the_team(&db.pool, &storage).await;
    let sub = "0b1e2c3d-0000-4000-8000-000000000001";
    let own = "u-0b1e2c3d000040008000000000000001";
    tenant(&db.pool, own).await;
    sqlx::query("UPDATE team_memberships SET user_id = $1 WHERE user_id = 'ann'")
        .bind(sub)
        .execute(&db.pool)
        .await
        .unwrap();
    let now = Utc::now();
    deleted_since(&db.pool, own, now - Duration::days(22)).await;
    let logins = Arc::new(Logins {
        removed: Mutex::default(),
        refuse: AtomicBool::new(true),
    });
    let erasure = erasure(&db, &storage, true).with_logins(logins.clone());

    // Refused: no audit row says it is done, so the next pass takes it again.
    assert!(erasure.pass(now).await.unwrap().is_empty());
    logins.refuse.store(false, Ordering::SeqCst);
    let passes = erasure.pass(now).await.unwrap();

    assert_eq!(passes[0].outcome, Outcome::Erased);
    assert_eq!(*logins.removed.lock().unwrap(), [sub]);
    let active: Vec<String> =
        sqlx::query_scalar("SELECT user_id FROM team_memberships WHERE status = 'active'")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(active, ["bob"]);
    db.drop().await;
}

/// Closing, keeping, and closing for good, by the database.
#[tokio::test]
async fn an_account_opens_again_only_within_its_time() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    tenant(&db.pool, ANN).await;
    let tenants = Arc::new(PostgresTenantRepository::new(db.pool.clone()));
    let accounts = PgAccountTenants::new(db.pool.clone(), tenants);
    let ann = TenantId::from_string(ANN).unwrap();
    let cutoff = Utc::now() - Duration::days(GRACE_DAYS);

    accounts.close(&ann, "ann").await.unwrap();
    let closed = accounts.state(&ann).await.unwrap();
    assert!(matches!(closed, Some(AccountState::Closed(_))));
    assert!(accounts.reopen(&ann, cutoff).await.unwrap());
    assert_eq!(
        accounts.state(&ann).await.unwrap(),
        Some(AccountState::Open)
    );

    accounts.close(&ann, "ann").await.unwrap();
    deleted_since(&db.pool, ANN, cutoff - Duration::hours(1)).await;
    assert!(!accounts.reopen(&ann, cutoff).await.unwrap());
    db.drop().await;
}

/// A migration that adds a table says here whether an erase takes it, by a
/// tenant's column or by a parent's key, keeps it, or finds nothing of one
/// tenant in it. A name that is no table any more fails too.
#[tokio::test]
async fn every_table_is_erased_kept_or_no_tenants_on_purpose() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT t.table_name::text FROM information_schema.tables t \
         WHERE t.table_type = 'BASE TABLE' AND t.table_schema = current_schema() \
           AND left(t.table_name, 1) <> '_'",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    let known: BTreeSet<&str> = ERASED
        .iter()
        .chain(ERASED_LAST)
        .chain(OF_PERSON)
        .chain(KEPT)
        .map(|(table, _)| *table)
        .chain(NOT_ONE_TENANTS.iter().copied())
        .collect();
    let forgotten: Vec<_> = tables
        .iter()
        .filter(|t| !known.contains(t.as_str()))
        .collect();
    assert!(forgotten.is_empty(), "{forgotten:?}");
    let no_table: Vec<_> = known
        .iter()
        .filter(|name| !tables.iter().any(|t| t == *name))
        .collect();
    assert!(no_table.is_empty(), "{no_table:?}");
    db.drop().await;
}

/// The time to restore a team deleted now starts now, though its tenant was
/// deleted once before and restored.
#[tokio::test]
async fn a_restored_tenant_deleted_again_has_its_time_again() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let storage = Arc::new(TestStorageProvider::new());
    let team = ann_and_the_team(&db.pool, &storage).await;
    let now = Utc::now();
    deleted_since(&db.pool, TEAM, now - Duration::days(200)).await;
    sqlx::query("UPDATE tenants SET status = 'active' WHERE slug = $1")
        .bind(TEAM)
        .execute(&db.pool)
        .await
        .unwrap();

    PgTeamRepository::new(db.pool.clone())
        .delete(&TeamId(team))
        .await
        .unwrap();

    assert!(erasure(&db, &storage, true)
        .pass(now)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(count(&db.pool, "executions", TEAM).await, 2);
    db.drop().await;
}

/// An OpenDal volume's files lie under a root of their own in the node's
/// storage: that root goes too, and the team's stays.
#[tokio::test]
async fn the_files_of_an_opendal_volume_go_with_the_tenant() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let storage = Arc::new(TestStorageProvider::new());
    ann_and_the_team(&db.pool, &storage).await;
    let backend =
        json!({"type": "open-dal", "provider": "memory", "config": null, "cache_path": null});
    volume_on(&db.pool, ANN, backend).await;
    for root in [
        "/aegis/opendal/volumes/u-ann",
        "/aegis/opendal/volumes/t-duo",
    ] {
        storage.create_directory(root).await.unwrap();
    }
    let now = Utc::now();
    deleted_since(&db.pool, ANN, now - Duration::days(22)).await;

    let passes = erasure(&db, &storage, true).pass(now).await.unwrap();

    assert_eq!(passes[0].outcome, Outcome::Erased);
    assert_eq!(count(&db.pool, "volumes", ANN).await, 0);
    let directories = storage.directories.lock().await;
    assert!(!directories.contains_key("/aegis/opendal/volumes/u-ann"));
    assert!(!directories.contains_key("/aegis/volumes/u-ann"));
    assert!(directories.contains_key("/aegis/opendal/volumes/t-duo"));
    drop(directories);
    db.drop().await;
}

/// Its files are on a machine this node does not reach: they stay there, its
/// row goes, and the audit row names the volume and the machine.
#[tokio::test]
async fn a_volume_on_another_machine_goes_and_the_audit_row_names_it() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let storage = Arc::new(TestStorageProvider::new());
    ann_and_the_team(&db.pool, &storage).await;
    let backend = json!({
        "type": "seal",
        "node_id": "a-machine",
        "remote_volume_id": Uuid::new_v4().to_string(),
    });
    let elsewhere = volume_on(&db.pool, ANN, backend).await;
    let now = Utc::now();
    deleted_since(&db.pool, ANN, now - Duration::days(22)).await;

    let counted = erasure(&db, &storage, false).pass(now).await.unwrap();
    assert_eq!(counted[0].rows["volumes"], 2);
    let passes = erasure(&db, &storage, true).pass(now).await.unwrap();

    assert_eq!(passes[0].outcome, Outcome::Erased);
    assert_eq!(passes[0].rows["volumes"], 2);
    assert_eq!(count(&db.pool, "volumes", ANN).await, 0);
    assert_eq!(
        erased_row(&db.pool).await["files_on_other_machines"],
        json!([{ "volume": elsewhere, "machine": "a-machine" }])
    );
    db.drop().await;
}

/// What the one audit row of an erase says.
async fn erased_row(pool: &PgPool) -> serde_json::Value {
    sqlx::query_scalar("SELECT after_state FROM admin_audit_log WHERE action = 'tenant.erased'")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The rows of what an operator did stay, those that name the tenant without
/// what they held. A tenant whose name only begins alike is another one.
#[tokio::test]
async fn an_audit_row_that_names_the_tenant_stays_without_what_it_held() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let storage = Arc::new(TestStorageProvider::new());
    ann_and_the_team(&db.pool, &storage).await;
    for (target, state) in [
        ("tenant:u-ann", json!({ "status": "suspended" })),
        (
            "rate_limit_override:1",
            json!({ "row": { "tenant_id": "u-ann" } }),
        ),
        ("secret:kv/users/u-ann/note", json!({ "purpose": "x" })),
        ("credential:1", json!({ "mount": "tenant-u-ann/kv" })),
        ("tenant:u-ann-two", json!({ "tenant_id": "u-ann-two" })),
        ("tenant:t-duo", json!({ "reason": "not u-anna" })),
    ] {
        sqlx::query(
            "INSERT INTO admin_audit_log \
                 (actor_id, action, target_resource, before_state, after_state) \
             VALUES ('an-operator', 'a.change', $1, $2, $2)",
        )
        .bind(target)
        .bind(state)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    let now = Utc::now();
    deleted_since(&db.pool, ANN, now - Duration::days(22)).await;

    let passes = erasure(&db, &storage, true).pass(now).await.unwrap();

    assert_eq!(passes[0].outcome, Outcome::Erased);
    let rows: Vec<(String, bool, bool)> = sqlx::query_as(
        "SELECT target_resource, before_state IS NULL, after_state IS NULL \
         FROM admin_audit_log WHERE action = 'a.change' ORDER BY target_resource",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    let emptied: BTreeSet<&str> = rows
        .iter()
        .filter(|(_, before, after)| *before && *after)
        .map(|(target, _, _)| target.as_str())
        .collect();
    let expected = [
        "tenant:u-ann",
        "rate_limit_override:1",
        "secret:kv/users/u-ann/note",
        "credential:1",
    ];
    assert_eq!(emptied, BTreeSet::from(expected));
    assert_eq!(rows.len(), 6, "no row goes: {rows:?}");
    assert!(rows.iter().all(|(_, before, after)| before == after));
    db.drop().await;
}

/// A membership of theirs ends as any does: what they kept to themselves in
/// the team goes, its secret with it, and what they shared with the team and
/// what another member keeps stay.
#[tokio::test]
async fn a_persons_memberships_end_with_what_they_kept_to_themselves_there() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let storage = Arc::new(TestStorageProvider::new());
    let team = ann_and_the_team(&db.pool, &storage).await;
    tenant(&db.pool, OWN).await;
    sqlx::query("UPDATE team_memberships SET user_id = $1 WHERE user_id = 'ann'")
        .bind(SUB)
        .execute(&db.pool)
        .await
        .unwrap();
    for (owner, scope, name) in [
        (SUB, "personal", "own"),
        (SUB, "team", "shared"),
        ("bob", "personal", "bobs"),
    ] {
        sqlx::query(
            "INSERT INTO credential_bindings \
                 (id, owner_user_id, tenant_id, credential_type, provider, label, secret_path, \
                  scope, scope_team_id) \
             VALUES ($1, $2, $3, 'secret', $4, $4, 'credentials/' || $4, $5, $6)",
        )
        .bind(Uuid::new_v4())
        .bind(owner)
        .bind(TEAM)
        .bind(name)
        .bind(scope)
        .bind((scope == "team").then_some(team))
        .execute(&db.pool)
        .await
        .unwrap();
    }
    let now = Utc::now();
    deleted_since(&db.pool, OWN, now - Duration::days(22)).await;
    let logins = Arc::new(Logins {
        removed: Mutex::default(),
        refuse: AtomicBool::new(false),
    });

    let passes = erasure(&db, &storage, true)
        .with_logins(logins)
        .pass(now)
        .await
        .unwrap();

    assert_eq!(passes[0].outcome, Outcome::Erased);
    let kept: Vec<String> =
        sqlx::query_scalar("SELECT label FROM credential_bindings ORDER BY label")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(kept, ["bobs", "shared"]);
    let owed = owed(&db.pool).await;
    assert!(owed.iter().any(|path| path.ends_with("/own")), "{owed:?}");
    let others = ["/shared", "/bobs"];
    assert!(
        !owed
            .iter()
            .any(|path| others.iter().any(|other| path.ends_with(other))),
        "{owed:?}"
    );
    db.drop().await;
}

/// The paths whose removal is owed to the vault.
async fn owed(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT path FROM pending_vault_deletes ORDER BY path")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// A tenant that can still be restored keeps its secrets: their removal is
/// owed by the erase and not by the deletion.
#[tokio::test]
async fn the_secrets_of_a_deleted_tenant_go_with_the_erase_and_not_before() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let storage = Arc::new(TestStorageProvider::new());
    tenant(&db.pool, ANN).await;
    PostgresTenantRepository::new(db.pool.clone())
        .update_status(&TenantId::from_string(ANN).unwrap(), &TenantStatus::Deleted)
        .await
        .unwrap();
    assert!(owed(&db.pool).await.is_empty());

    let now = Utc::now();
    deleted_since(&db.pool, ANN, now - Duration::days(22)).await;
    erasure(&db, &storage, false).pass(now).await.unwrap();
    assert!(owed(&db.pool).await.is_empty(), "owed while it is off");

    let passes = erasure(&db, &storage, true).pass(now).await.unwrap();

    assert_eq!(passes[0].outcome, Outcome::Erased);
    assert_eq!(owed(&db.pool).await, ["users/u-ann/"]);
    db.drop().await;
}

/// A team would be left without its owner.
#[tokio::test]
async fn a_person_who_still_owns_a_team_is_not_erased() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let storage = Arc::new(TestStorageProvider::new());
    ann_and_the_team(&db.pool, &storage).await;
    tenant(&db.pool, OWN).await;
    sqlx::query("UPDATE teams SET owner_user_id = $1")
        .bind(SUB)
        .execute(&db.pool)
        .await
        .unwrap();
    let now = Utc::now();
    deleted_since(&db.pool, OWN, now - Duration::days(22)).await;

    let passes = erasure(&db, &storage, true).pass(now).await.unwrap();

    let Outcome::Blocked(why) = &passes[0].outcome else {
        panic!("not stopped: {passes:?}");
    };
    assert_eq!(why.len(), 1, "{why:?}");
    assert!(why[0].contains("owns"), "{why:?}");
    db.drop().await;
}

/// Only a person's or a team's tenant is erased by itself. An organisation's
/// stays until somebody decides what becomes of it.
#[tokio::test]
async fn an_organisations_deleted_tenant_is_not_taken() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let storage = Arc::new(TestStorageProvider::new());
    tenant(&db.pool, "acme").await;
    agent(&db.pool, "acme").await;
    let now = Utc::now();
    deleted_since(&db.pool, "acme", now - Duration::days(90)).await;

    let passes = erasure(&db, &storage, true).pass(now).await.unwrap();

    assert!(passes.is_empty(), "{passes:?}");
    assert_eq!(count(&db.pool, "agents", "acme").await, 1);
    db.drop().await;
}

/// A change of seats that Stripe has not confirmed stops a team's erase. When
/// it is confirmed the team goes, its members with it, and its billing
/// records stay.
#[tokio::test]
async fn a_bill_still_owed_stops_a_teams_erase_and_its_billing_records_stay() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let storage = Arc::new(TestStorageProvider::new());
    ann_and_the_team(&db.pool, &storage).await;
    sqlx::query(
        "INSERT INTO team_plan_grants (id, tenant_id, tier, until_date, reason, given_by) \
         VALUES ($1, $2, 'business', '2027-12-31', 'a contract', 'an-operator')",
    )
    .bind(Uuid::new_v4())
    .bind(TEAM)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO pending_team_bills (tenant_id, owner_user_id) VALUES ($1, 'bob')")
        .bind(TEAM)
        .execute(&db.pool)
        .await
        .unwrap();
    let now = Utc::now();
    deleted_since(&db.pool, TEAM, now - Duration::days(22)).await;

    let passes = erasure(&db, &storage, true).pass(now).await.unwrap();

    let Outcome::Blocked(why) = &passes[0].outcome else {
        panic!("not stopped: {passes:?}");
    };
    assert!(why[0].contains("Stripe"), "{why:?}");
    assert_eq!(count(&db.pool, "executions", TEAM).await, 2);

    sqlx::query("DELETE FROM pending_team_bills")
        .execute(&db.pool)
        .await
        .unwrap();
    let passes = erasure(&db, &storage, true).pass(now).await.unwrap();

    assert_eq!(passes[0].outcome, Outcome::Erased);
    assert_eq!(count(&db.pool, "executions", TEAM).await, 0);
    assert_eq!(count(&db.pool, "teams", TEAM).await, 0);
    let members: i64 = sqlx::query_scalar("SELECT count(*) FROM team_memberships")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(members, 0);
    assert_eq!(count(&db.pool, "team_plan_grants", TEAM).await, 1);
    db.drop().await;
}

/// The tables that came after the first erase was written: Ann's rows go, the
/// team's stay. The record of her runs' connections goes with them, and the
/// audit row says the erase is not complete.
#[tokio::test]
async fn rows_of_the_newer_tables_go_and_the_audit_row_says_what_is_left() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let storage = Arc::new(TestStorageProvider::new());
    ann_and_the_team(&db.pool, &storage).await;
    later_rows(&db.pool, ANN).await;
    later_rows(&db.pool, TEAM).await;
    let now = Utc::now();
    deleted_since(&db.pool, ANN, now - Duration::days(22)).await;

    let passes = erasure(&db, &storage, true).pass(now).await.unwrap();

    assert_eq!(passes[0].outcome, Outcome::Erased);
    for table in [
        "execution_steps",
        "network_events",
        "workflow_step_tries",
        "edge_secrets_sent",
        "security_contexts",
    ] {
        assert_eq!(count(&db.pool, table, ANN).await, 0, "{table}");
        assert_eq!(count(&db.pool, table, TEAM).await, 1, "{table}");
    }
    let output: i64 = sqlx::query_scalar("SELECT count(*) FROM workflow_step_output")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(output, 1);
    let after = erased_row(&db.pool).await;
    assert_eq!(after["complete"], json!(false));
    let left = after["left"].as_array().unwrap();
    assert!(left.contains(&json!("vectors")), "{left:?}");
    db.drop().await;
}

/// The web client is told of a person once their erase is a day old, and every
/// day after: of no team, of nobody whose erase is not done or whose tenant is
/// in use again, and of nobody while erasing is off.
#[tokio::test]
async fn the_persons_erased_for_a_day_are_named() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let storage = Arc::new(TestStorageProvider::new());
    let waiting = "u-0b1e2c3d000040008000000000000002";
    for slug in [OWN, waiting, TEAM] {
        tenant(&db.pool, slug).await;
    }
    let now = Utc::now();
    for slug in [OWN, TEAM] {
        deleted_since(&db.pool, slug, now - Duration::days(22)).await;
    }
    deleted_since(&db.pool, waiting, now - Duration::days(3)).await;
    let logins = Arc::new(Logins {
        removed: Mutex::default(),
        refuse: AtomicBool::new(false),
    });
    let on = erasure(&db, &storage, true).with_logins(logins);
    let off = erasure(&db, &storage, false);
    let (soon, later) = (now + Duration::hours(23), now + Duration::hours(25));

    assert!(on.erased_persons(later).await.unwrap().is_empty());
    assert_eq!(on.pass(now).await.unwrap().len(), 2);

    assert!(on.erased_persons(soon).await.unwrap().is_empty());
    for at in [later, later + Duration::days(90)] {
        assert_eq!(on.erased_persons(at).await.unwrap(), [SUB]);
    }
    assert!(off.erased_persons(later).await.unwrap().is_empty());

    sqlx::query("UPDATE tenants SET status = 'active', deleted_at = NULL WHERE slug = $1")
        .bind(OWN)
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(on.erased_persons(later).await.unwrap().is_empty());
    db.drop().await;
}

/// What is kept under the person's own id, with no tenant's column, goes with
/// their own tenant, and another person's stays.
#[tokio::test]
async fn rows_under_the_persons_own_id_go_with_their_tenant() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let storage = Arc::new(TestStorageProvider::new());
    let (sub, own) = (SUB, OWN);
    tenant(&db.pool, own).await;
    let in_their_tenant = format!("{own}:{sub}");
    for person in [sub, in_their_tenant.as_str(), "bob"] {
        sqlx::query(
            "INSERT INTO usage_report_receipts (scope_type, scope_id, idempotency_key) \
             VALUES ('user', $1, 'a-report')",
        )
        .bind(person)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    let now = Utc::now();
    deleted_since(&db.pool, own, now - Duration::days(22)).await;
    let logins = Arc::new(Logins {
        removed: Mutex::default(),
        refuse: AtomicBool::new(false),
    });

    let passes = erasure(&db, &storage, true)
        .with_logins(logins)
        .pass(now)
        .await
        .unwrap();

    assert_eq!(passes[0].outcome, Outcome::Erased);
    let kept: Vec<String> = sqlx::query_scalar("SELECT scope_id FROM usage_report_receipts")
        .fetch_all(&db.pool)
        .await
        .unwrap();
    assert_eq!(kept, ["bob"]);
    db.drop().await;
}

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
    VaultDeleteDrain, VaultDeleteQueue,
};
use aegis_orchestrator_core::domain::credential::{
    CredentialBindingId, CredentialBindingRepository,
};
use aegis_orchestrator_core::domain::repository::TenantRepository;
use aegis_orchestrator_core::domain::secrets::{SecretStore, SensitiveString};
use aegis_orchestrator_core::domain::team::{TeamId, TeamRepository};
use aegis_orchestrator_core::domain::tenancy::TenantStatus;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::webhook_source::WebhookSourceRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_credential::PostgresCredentialBindingRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_team::PgTeamRepository;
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
}

const PERSON: &str = "u-d7f8170035d349b6b237c391ccc19035";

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
         VALUES ($1, 'gh', '{}', '{}', 'sub-1')",
    )
    .bind(PERSON)
    .execute(&db.pool)
    .await
    .unwrap();
    let tenant = TenantId::from_string(PERSON).unwrap();
    assert!(sources.delete(&tenant, "gh").await.unwrap());
    assert!(!sources.delete(&tenant, "gh").await.unwrap());
    assert!(db.owed().await.contains(&(
        REALM.into(),
        format!("users/{PERSON}/webhooks/gh"),
        false
    )));

    let team_tenant = "t-465fa94f-36a6-464b-b82d-88f2bc07b03e";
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

    db.remove().await;
}

#[tokio::test]
async fn a_delete_owed_by_a_node_that_died_after_its_commit_is_done_by_another_node() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let vault = Arc::new(TestSecretStore::new());
    let (id, path) = binding(&db.pool).await;
    vault
        .write(
            REALM,
            &path,
            HashMap::from([("f".to_string(), SensitiveString::new("v"))]),
        )
        .await
        .unwrap();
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

    assert_eq!(report.completed, 1);
    assert!(vault.read(REALM, &path).await.is_err());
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

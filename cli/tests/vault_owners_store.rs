// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The records the vault orphan reconciliation reads owners from
//! (`PgVaultOwners`, ADR-164 Update of 2026-12-10) against a real
//! PostgreSQL with the migrations this binary ships: a credential binding,
//! a workflow run and its state, a webhook source, and the organisation
//! tenants (never a person's or a team's).
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; elsewhere the test says it was
//! skipped and passes.

use aegis_orchestrator_core::application::vault_orphans::{RunState, VaultOwners};
use aegis_orchestrator_core::infrastructure::repositories::postgres_vault_owners::PgVaultOwners;
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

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
        let name = format!("aegis_vault_owners_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let options: PgConnectOptions = url.parse::<PgConnectOptions>().unwrap().database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(2)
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
}

#[tokio::test]
async fn the_owners_of_vault_entries_are_read_as_they_are_stored() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let owners = PgVaultOwners::new(db.pool.clone());

    let binding = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO credential_bindings (id, owner_user_id, tenant_id, credential_type, \
         provider, label, secret_path) VALUES ($1, 'sub-1', 'u-1', 'api_key', 'p', 'l', 'x')",
    )
    .bind(binding)
    .execute(&db.pool)
    .await
    .expect("insert a credential binding");
    assert!(owners.credential_binding_exists(binding).await.unwrap());
    assert!(!owners
        .credential_binding_exists(Uuid::new_v4())
        .await
        .unwrap());

    // A run's own workflow is not what is asked here: insert the run alone.
    // With triggers off (replica), the row names its security context itself.
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    let (running, done, failed, cancelled) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    for (id, status) in [
        (running, "running"),
        (done, "completed"),
        (failed, "failed"),
        (cancelled, "cancelled"),
    ] {
        sqlx::query(
            "INSERT INTO workflow_executions (id, tenant_id, workflow_id, temporal_workflow_id, \
             temporal_run_id, status, security_context_name) \
             VALUES ($1, 'u-1', $2, 'w', 'r', $3, 'zaru-free')",
        )
        .bind(id)
        .bind(Uuid::new_v4())
        .bind(status)
        .execute(&mut *tx)
        .await
        .unwrap_or_else(|e| panic!("insert a {status} run: {e}"));
    }
    tx.commit().await.unwrap();
    assert_eq!(
        owners.run_state(running).await.unwrap(),
        RunState::Unfinished
    );
    for id in [done, failed, cancelled] {
        assert_eq!(owners.run_state(id).await.unwrap(), RunState::Finished);
    }
    assert_eq!(
        owners.run_state(Uuid::new_v4()).await.unwrap(),
        RunState::Missing
    );

    sqlx::query(
        "INSERT INTO webhook_sources (tenant_id, name, spec, owner, created_by) \
         VALUES ('t-1', 'gh', '{}', '{}', 'sub-1')",
    )
    .execute(&db.pool)
    .await
    .expect("insert a webhook source");
    let id = Uuid::new_v4();
    for (tenant, name, secret, owned) in [
        ("t-1", "gh", None, true),
        ("t-1", "gh", Some(id), false),
        ("t-2", "gh", None, false),
        ("t-1", "other", None, false),
    ] {
        let found = owners.webhook_source_exists(tenant, name, secret).await;
        assert_eq!(found.unwrap(), owned, "{tenant} {name} {secret:?}");
    }
    // With a place of its own, it owns that one alone.
    sqlx::query("UPDATE webhook_sources SET secret_id = $1")
        .bind(id)
        .execute(&db.pool)
        .await
        .unwrap();
    for (secret, owned) in [
        (Some(id), true),
        (Some(Uuid::new_v4()), false),
        (None, false),
    ] {
        let found = owners.webhook_source_exists("t-1", "gh", secret).await;
        assert_eq!(found.unwrap(), owned, "{secret:?}");
    }

    let tenants = owners.organisation_tenants().await.unwrap();
    assert!(
        tenants
            .iter()
            .all(|t| !t.starts_with("u-") && !t.starts_with("t-")),
        "{tenants:?}"
    );

    db.remove().await;
}

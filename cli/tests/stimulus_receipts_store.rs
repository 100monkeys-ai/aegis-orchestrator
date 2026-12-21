// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The stimulus router's receipts (AEGIS ADR-021, migration 096) against a
//! real PostgreSQL, with the migrations this binary ships.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.
//!
//! They cover: a key is held once per (tenant, source, key); a held key
//! answers its stimulus and, once completed, its run and the workflow
//! version that run started (ADR-173 D7); a released key is free
//! again; a key older than 24 hours is free again; and two reservations of
//! one key at once hold it once.

use aegis_orchestrator_core::application::stimulus_router::{
    ReceiptKey, Reservation, StimulusReceipts,
};
use aegis_orchestrator_core::domain::shared_kernel::StimulusId;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::repositories::postgres_stimulus_receipts::PostgresStimulusReceipts;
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
        let name = format!("aegis_stimulus_receipts_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let options: PgConnectOptions = url.parse::<PgConnectOptions>().unwrap().database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(4)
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

fn key(tenant: &str, source: &str, k: &str) -> ReceiptKey {
    ReceiptKey {
        tenant_id: TenantId::new(tenant).unwrap(),
        source: source.to_string(),
        idempotency_key: k.to_string(),
    }
}

#[tokio::test]
async fn a_key_is_held_once_and_answers_its_stimulus_then_its_run() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let receipts = PostgresStimulusReceipts::new(db.pool.clone());
    let k = key("acme", "carbon-forge", "k1");
    let first = StimulusId::new();
    assert_eq!(
        receipts.reserve(&k, first).await.unwrap(),
        Reservation::Fresh
    );
    assert_eq!(
        receipts.reserve(&k, StimulusId::new()).await.unwrap(),
        Reservation::Held {
            stimulus_id: first,
            workflow_execution_id: None,
            workflow: None,
        }
    );
    receipts
        .complete(&k, "run-1", "deploy-site@1.0.0")
        .await
        .unwrap();
    assert_eq!(
        receipts.reserve(&k, StimulusId::new()).await.unwrap(),
        Reservation::Held {
            stimulus_id: first,
            workflow_execution_id: Some("run-1".to_string()),
            workflow: Some("deploy-site@1.0.0".to_string()),
        }
    );
    for other in [
        key("globex", "carbon-forge", "k1"),
        key("acme", "github", "k1"),
        key("acme", "carbon-forge", "k2"),
    ] {
        assert_eq!(
            receipts.reserve(&other, StimulusId::new()).await.unwrap(),
            Reservation::Fresh
        );
    }
    db.remove().await;
}

#[tokio::test]
async fn a_released_key_and_a_key_past_24_hours_are_free_again() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let receipts = PostgresStimulusReceipts::new(db.pool.clone());
    let released = key("acme", "carbon-forge", "released");
    receipts
        .reserve(&released, StimulusId::new())
        .await
        .unwrap();
    receipts.release(&released).await.unwrap();
    assert_eq!(
        receipts
            .reserve(&released, StimulusId::new())
            .await
            .unwrap(),
        Reservation::Fresh
    );

    let old = key("acme", "carbon-forge", "old");
    receipts.reserve(&old, StimulusId::new()).await.unwrap();
    receipts
        .complete(&old, "run-old", "deploy-site@1.0.0")
        .await
        .unwrap();
    sqlx::query(
        "UPDATE stimulus_receipts SET received_at = now() - interval '24 hours 1 second' \
         WHERE idempotency_key = 'old'",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let again = StimulusId::new();
    assert_eq!(
        receipts.reserve(&old, again).await.unwrap(),
        Reservation::Fresh
    );
    assert_eq!(
        receipts.reserve(&old, StimulusId::new()).await.unwrap(),
        Reservation::Held {
            stimulus_id: again,
            workflow_execution_id: None,
            workflow: None,
        }
    );
    db.remove().await;
}

#[tokio::test]
async fn two_reservations_of_one_key_at_once_hold_it_once() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let receipts = std::sync::Arc::new(PostgresStimulusReceipts::new(db.pool.clone()));
    let k = key("acme", "carbon-forge", "race");
    let tries: Vec<_> = (0..8)
        .map(|_| {
            let receipts = receipts.clone();
            let k = k.clone();
            tokio::spawn(async move { receipts.reserve(&k, StimulusId::new()).await.unwrap() })
        })
        .collect();
    let mut fresh = 0;
    for t in tries {
        if t.await.unwrap() == Reservation::Fresh {
            fresh += 1;
        }
    }
    assert_eq!(fresh, 1);
    db.remove().await;
}

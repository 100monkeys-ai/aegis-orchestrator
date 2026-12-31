// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The provider registration store (AEGIS ADR-157 D11, the Update of
//! 2026-12-07) against a real PostgreSQL, with the migrations this binary
//! ships.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.
//!
//! They cover: migration 074 seeds the platform's Cloudflare registration
//! with the four kinds its generator supports, seen by every workspace; a
//! workspace's registration is seen by that workspace alone, and its name
//! may be reused by another; a registration is replaced in place; a
//! workspace removes only its own; a registration tells who wrote it last,
//! or that it is not known; and a state stored before migration 074 still
//! validates against the seeded registration.

use std::sync::Arc;

use aegis_orchestrator_core::application::provider_state_service::ProviderStateService;
use aegis_orchestrator_core::domain::provider_registration::{
    KindVia, ProviderRegistration, ProviderRegistrationRepository, ProviderRegistrationSpec,
    CLOUDFLARE_KINDS,
};
use aegis_orchestrator_core::domain::shared_kernel::TenantId;
use aegis_orchestrator_core::infrastructure::repositories::postgres_provider_registration::PgProviderRegistrationRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_provider_state::PgProviderStateRepository;
use serde_json::json;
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
        let name = format!("aegis_providers_{}", Uuid::new_v4().simple());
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

fn tenant(n: &str) -> TenantId {
    TenantId::new(format!("t-{n}")).unwrap()
}

fn labels(server: &str) -> ProviderRegistrationSpec {
    serde_json::from_value(json!({
        "name": "gh-labels", "server": server,
        "kinds": [{ "kind": "label", "mode": "tools", "identity": ["owner", "repo", "name"],
                    "read": "get_label", "create": "create_label" }],
    }))
    .unwrap()
}

#[tokio::test]
async fn the_platform_cloudflare_registration_maps_every_generated_kind() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PgProviderRegistrationRepository::new(db.pool.clone());
    for t in ["a", "b"] {
        let cf = repo
            .get(&tenant(t), "cloudflare")
            .await
            .unwrap()
            .expect("the seeded registration");
        assert_eq!(cf.scope(), "platform");
        assert!(cf.tenant_id.is_none());
        assert_eq!(cf.spec.server, "cloudflare");
        assert_eq!(cf.spec.problems(), Vec::<String>::new());
        let kinds: Vec<&str> = cf.spec.kinds.iter().map(|k| k.kind.as_str()).collect();
        // Migration 074 seeds the Load Balancing and DNS kinds; 075 adds the
        // Workers and Pages kinds, 130 the zone's settings and 162 the D1
        // databases and R2 buckets, so every kind the generator writes is
        // offered.
        assert_eq!(
            kinds,
            [
                "dns_record",
                "lb_monitor",
                "lb_pool",
                "load_balancer",
                "worker_route",
                "worker_domain",
                "worker_settings",
                "pages_project",
                "pages_domain",
                "zone_setting",
                "d1_database",
                "r2_bucket"
            ]
        );
        assert_eq!(kinds, CLOUDFLARE_KINDS);
        for k in &cf.spec.kinds {
            assert_eq!(
                k.via,
                KindVia::Code {
                    tool: "execute".into(),
                    generator: "cloudflare".into()
                }
            );
        }
    }
    // Running the migrations again changes nothing.
    MIGRATOR.run(&db.pool).await.expect("idempotent");
    assert_eq!(repo.list(&tenant("a")).await.unwrap().len(), 1);
    db.remove().await;
}

#[tokio::test]
async fn a_workspace_registration_is_its_own_and_replaced_in_place() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PgProviderRegistrationRepository::new(db.pool.clone());
    let (a, b) = (tenant("a"), tenant("b"));
    let saved = repo
        .upsert(&a, &labels("github-aaaa1111"), "alice")
        .await
        .unwrap();
    assert_eq!(saved.scope(), "workspace");
    assert_eq!(saved.tenant_id.as_ref(), Some(&a));
    assert!(repo.get(&b, "gh-labels").await.unwrap().is_none());
    // The same name in another workspace is another registration.
    repo.upsert(&b, &labels("github-bbbb2222"), "bob")
        .await
        .unwrap();
    let replaced = repo
        .upsert(&a, &labels("github-cccc3333"), "alice")
        .await
        .unwrap();
    assert_eq!(replaced.id, saved.id);
    assert_eq!(
        repo.get(&a, "gh-labels")
            .await
            .unwrap()
            .unwrap()
            .spec
            .server,
        "github-cccc3333"
    );
    assert_eq!(
        repo.get(&b, "gh-labels")
            .await
            .unwrap()
            .unwrap()
            .spec
            .server,
        "github-bbbb2222"
    );
    let names: Vec<(String, &str)> = repo
        .list(&a)
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.spec.name.clone(), r.scope()))
        .collect();
    assert_eq!(
        names,
        [
            ("cloudflare".to_string(), "platform"),
            ("gh-labels".to_string(), "workspace")
        ]
    );
    assert!(!repo.remove(&a, "cloudflare").await.unwrap());
    assert!(repo.remove(&a, "gh-labels").await.unwrap());
    assert!(repo.get(&a, "gh-labels").await.unwrap().is_none());
    assert!(repo.get(&b, "gh-labels").await.unwrap().is_some());
    db.remove().await;
}

/// Who wrote `r` last, or null when it is not known.
fn last_writer(r: &ProviderRegistration) -> serde_json::Value {
    serde_json::to_value(r).unwrap()["updated_by"].clone()
}

#[tokio::test]
async fn a_registration_tells_who_wrote_it_last() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PgProviderRegistrationRepository::new(db.pool.clone());
    let a = tenant("a");
    let saved = repo
        .upsert(&a, &labels("github-aaaa1111"), "alice")
        .await
        .unwrap();
    assert_eq!(last_writer(&saved), "alice");
    let replaced = repo
        .upsert(&a, &labels("github-cccc3333"), "carol")
        .await
        .unwrap();
    assert_eq!(replaced.created_by, "alice");
    assert_eq!(last_writer(&replaced), "carol");
    let read = repo.get(&a, "gh-labels").await.unwrap().unwrap();
    assert_eq!(last_writer(&read), "carol");

    // A server of the release before replaces it and does not say who did.
    sqlx::query(
        "UPDATE provider_registrations SET server = 'github-dddd4444', updated_at = now() \
         WHERE tenant_id = $1 AND name = 'gh-labels'",
    )
    .bind(a.as_str())
    .execute(&db.pool)
    .await
    .unwrap();
    let read = repo.get(&a, "gh-labels").await.unwrap().unwrap();
    assert_eq!(read.spec.server, "github-dddd4444");
    assert!(last_writer(&read).is_null(), "{}", last_writer(&read));

    let replaced = repo
        .upsert(&a, &labels("github-aaaa1111"), "alice")
        .await
        .unwrap();
    assert_eq!(last_writer(&replaced), "alice");
    db.remove().await;
}

/// A registration stored before the column was there and never replaced was
/// last written by who created it; of a replaced one it is not known.
#[tokio::test]
async fn the_last_writer_of_an_older_registration_is_told_only_when_it_is_known() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PgProviderRegistrationRepository::new(db.pool.clone());
    let a = tenant("a");
    for (name, minutes) in [("untouched", 0.0_f64), ("replaced", 1.0)] {
        sqlx::query(
            "INSERT INTO provider_registrations \
             (id, tenant_id, name, server, kinds, created_by, created_at, updated_at) \
             VALUES ($1, $2, $3, 'github-aaaa1111', '[]'::jsonb, 'alice', now(), \
             now() + $4::float8 * interval '1 minute')",
        )
        .bind(Uuid::new_v4())
        .bind(a.as_str())
        .bind(name)
        .bind(minutes)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    let migration = MIGRATOR
        .iter()
        .find(|m| m.sql.contains("updated_by_at"))
        .expect("the migration that adds who wrote a registration last");
    // Running it again changes nothing.
    for _ in 0..2 {
        sqlx::raw_sql(&migration.sql)
            .execute(&db.pool)
            .await
            .unwrap();
        let untouched = repo.get(&a, "untouched").await.unwrap().unwrap();
        assert_eq!(last_writer(&untouched), "alice");
        let replaced = repo.get(&a, "replaced").await.unwrap().unwrap();
        assert!(last_writer(&replaced).is_null());
    }
    db.remove().await;
}

/// A Cloudflare state as stored before migration 074 still validates and
/// plans, through the seeded registration, with no change to its row.
#[tokio::test]
async fn a_stored_cloudflare_state_resolves_through_the_seeded_registration() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let svc = ProviderStateService::new(
        Arc::new(PgProviderStateRepository::new(db.pool.clone())),
        Arc::new(PgProviderRegistrationRepository::new(db.pool.clone())),
    );
    let a = tenant("a");
    let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: zaru-dns }
spec:
  provider: cloudflare
  resources:
    - { id: api, kind: dns_record, zone: myzaru.com, type: CNAME, name: api.myzaru.com, content: lb.myzaru.com }
"#;
    let state = svc.register(&a, yaml, "alice").await.unwrap();
    let (server, calls) = svc.calls(&a, &state, true).await.unwrap();
    assert_eq!(server, "cloudflare");
    assert_eq!(calls.len(), 1);
    db.remove().await;
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! How a subscription is paid and when it ends (migration 187;
//! aegis-architecture ITEM-375) against a real PostgreSQL, with the migrations
//! this binary ships.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. The test creates its own database there and drops
//! it at the end. In CI (`CI` set) a missing URL fails the test; elsewhere it
//! says it was skipped and passes.

use aegis_orchestrator_core::domain::billing::{
    SubscriptionStatus, SubscriptionTerms, TenantSubscription,
};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::repositories::postgres_billing::{
    BillingRepository, PostgresBillingRepository,
};
use chrono::DateTime;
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
        let name = format!("aegis_subscription_terms_{}", Uuid::new_v4().simple());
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

fn subscription(tenant: &TenantId, id: &str) -> TenantSubscription {
    // Whole seconds, as PostgreSQL gives them back.
    let now = DateTime::from_timestamp(1_790_000_000, 0).unwrap();
    TenantSubscription {
        tenant_id: tenant.clone(),
        stripe_customer_id: "cus_1".to_string(),
        stripe_subscription_id: Some(id.to_string()),
        tier: TenantTier::Pro,
        status: SubscriptionStatus::Active,
        current_period_end: DateTime::from_timestamp(1_800_000_000, 0),
        cancel_at_period_end: false,
        created_at: now,
        updated_at: now,
        seat_count: 1,
        user_sub: None,
    }
}

/// The terms are kept with their subscription: storing it again leaves them,
/// another one starts without them, and those of one that is no longer stored
/// are not written over it.
#[tokio::test]
async fn the_terms_kept_are_those_of_the_stored_subscription() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let rows = PostgresBillingRepository::new(db.pool.clone());
    let tenant = TenantId::from_string("u-d7f8170035d349b6b237c391ccc19035").unwrap();
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, $1, $1, $1)",
    )
    .bind(tenant.as_str())
    .execute(&db.pool)
    .await
    .expect("the tenant that pays");
    assert_eq!(rows.subscription_terms(&tenant).await.unwrap(), None);

    let first = subscription(&tenant, "sub_1");
    rows.upsert_subscription(&first).await.unwrap();
    let unknown = SubscriptionTerms {
        current_period_end: first.current_period_end,
        ..SubscriptionTerms::default()
    };
    let stored = rows.subscription_terms(&tenant).await.unwrap();
    assert_eq!(stored, Some(unknown.clone()));

    let terms = SubscriptionTerms {
        billing_interval: Some("year".to_string()),
        current_period_end: first.current_period_end,
        cancelled: true,
        ends_at: DateTime::from_timestamp(1_799_000_000, 0),
    };
    rows.keep_subscription_terms(&tenant, "sub_1", &terms)
        .await
        .unwrap();
    let stored = rows.subscription_terms(&tenant).await.unwrap();
    assert_eq!(stored, Some(terms.clone()));
    let row = rows.get_subscription(&tenant).await.unwrap().unwrap();
    assert!(row.cancel_at_period_end);

    // What Stripe left out is not erased.
    let taken_back = SubscriptionTerms::default();
    rows.keep_subscription_terms(&tenant, "sub_1", &taken_back)
        .await
        .unwrap();
    let stored = rows.subscription_terms(&tenant).await.unwrap().unwrap();
    assert_eq!(stored.billing_interval.as_deref(), Some("year"));
    assert_eq!(stored.current_period_end, first.current_period_end);
    assert_eq!((stored.cancelled, stored.ends_at), (false, None));

    rows.keep_subscription_terms(&tenant, "sub_1", &terms)
        .await
        .unwrap();
    let again = TenantSubscription {
        cancel_at_period_end: true,
        ..first.clone()
    };
    rows.upsert_subscription(&again).await.unwrap();
    let stored = rows.subscription_terms(&tenant).await.unwrap();
    assert_eq!(stored, Some(terms.clone()), "the same one, stored again");

    rows.upsert_subscription(&subscription(&tenant, "sub_2"))
        .await
        .unwrap();
    rows.keep_subscription_terms(&tenant, "sub_1", &terms)
        .await
        .unwrap();
    let stored = rows.subscription_terms(&tenant).await.unwrap();
    assert_eq!(stored, Some(unknown), "another one");
    db.remove().await;
}

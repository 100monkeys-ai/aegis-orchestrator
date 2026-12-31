// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Migration 189: a window an earlier override left open stays open
//!
//! Before each window was resolved by itself (ADR-072 §4), the rows of the
//! first level that had any were the whole policy: a user's hid the tenant's,
//! and a window they did not name had no limit. The migration writes those
//! open windows down, so nobody who has such an override gets a new limit.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** Contract of migration 189

use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
use aegis_orchestrator_core::domain::rate_limit::{
    tier_defaults, RateLimitBucket, RateLimitPolicyResolver, RateLimitResourceType,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::rate_limit::HierarchicalPolicyResolver;

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

const MIGRATIONS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../cli/migrations");

/// The limit the migration writes: open in practice.
const OPEN: Option<u64> = Some(1_000_000_000_000);

/// A database holding every migration before 189.
async fn before_189() -> Option<TestDb> {
    let db = TestDb::empty().await?;
    let mut migrations: Vec<_> = std::fs::read_dir(MIGRATIONS)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "sql"))
        .filter(|p| &*p.file_name().unwrap().to_string_lossy() < "189")
        .collect();
    migrations.sort();
    for migration in migrations {
        db.apply(&std::fs::read_to_string(&migration).unwrap())
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", migration.display()));
    }
    Some(db)
}

async fn migrate(db: &TestDb) {
    let path = format!("{MIGRATIONS}/189_open_rate_limit_windows_stay_open.sql");
    let sql = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    db.apply(&sql).await.expect("apply migration 189");
}

fn person(sub: &str) -> UserIdentity {
    UserIdentity {
        sub: sub.into(),
        realm_slug: "aegis-system".into(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::TenantUser {
            tenant_slug: "any".into(),
        },
    }
}

/// The limits of an agent execution for `sub` in `tenant`, minute to month.
async fn limits(db: &TestDb, sub: &str, tenant: &TenantId) -> Vec<Option<u64>> {
    let policy = HierarchicalPolicyResolver::new(db.pool.clone())
        .resolve_policy(&person(sub), tenant, &RateLimitResourceType::AgentExecution)
        .await
        .expect("resolve the policy");
    [
        RateLimitBucket::PerMinute,
        RateLimitBucket::Hourly,
        RateLimitBucket::Daily,
        RateLimitBucket::Weekly,
        RateLimitBucket::Monthly,
    ]
    .iter()
    .map(|bucket| policy.windows.get(bucket).map(|w| w.limit))
    .collect()
}

/// Every override row, in one order.
async fn rows(db: &TestDb) -> Vec<String> {
    sqlx::query_scalar("SELECT o::text FROM rate_limit_overrides o ORDER BY o.id")
        .fetch_all(&db.pool)
        .await
        .expect("read the overrides")
}

#[tokio::test]
async fn a_window_an_earlier_override_left_open_stays_open() {
    let Some(db) = before_189().await else {
        return;
    };
    // The tenant has a month, and one person in it a day. The last row names
    // no window, so it never was an override.
    db.apply(
        "INSERT INTO rate_limit_overrides
             (tenant_id, user_id, resource_type, bucket, limit_value, burst_value)
         VALUES ('zaru-consumer', NULL, 'agent_execution', 'monthly', 9000, NULL),
                (NULL, 'person-1', 'agent_execution', 'daily', 700, 5),
                (NULL, 'person-2', 'agent_execution', 'fortnightly', 1, NULL);",
    )
    .await
    .unwrap();
    let before = rows(&db).await;

    migrate(&db).await;

    let tenant = TenantId::consumer();
    assert_eq!(
        limits(&db, "somebody", &tenant).await,
        [OPEN, OPEN, OPEN, OPEN, Some(9_000)],
        "the tenant keeps its month and its open windows"
    );
    assert_eq!(
        limits(&db, "person-1", &tenant).await,
        [OPEN, OPEN, Some(700), OPEN, OPEN],
        "a user's row hid the tenant's month, and still does"
    );
    assert_eq!(
        limits(&db, "person-2", &tenant).await,
        [OPEN, OPEN, OPEN, OPEN, Some(9_000)],
        "a row that names no window gives its user nothing of their own"
    );

    // Somebody without an override, in a tenant without one: the tier's.
    let elsewhere = TenantId::system();
    let tier = tier_defaults(&ZaruTier::Enterprise)
        .into_iter()
        .find(|p| p.resource_type == RateLimitResourceType::AgentExecution)
        .expect("Enterprise has a default for agent executions");
    let unchanged = limits(&db, "somebody", &elsewhere).await;
    assert_eq!(
        unchanged[4],
        Some(tier.windows[&RateLimitBucket::Monthly].limit)
    );
    assert!(!unchanged.contains(&OPEN), "{unchanged:?}");

    // The rows that were there are as they were, and a second run adds none.
    let after = rows(&db).await;
    assert!(before.iter().all(|row| after.contains(row)), "{after:?}");
    assert_eq!(after.len(), before.len() + 8);
    migrate(&db).await;
    assert_eq!(rows(&db).await, after);
    db.drop().await;
}

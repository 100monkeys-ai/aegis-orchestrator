// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The usage a person reads at `GET /v1/user/rate-limits/usage` is what the
//! writers counted for that person (Zaru ADR-0064 D2).
//!
//! Counters are written through the Postgres window enforcer, as every writer
//! writes them, and read through [`super::user_rate_limit_usage`], the
//! handler's body. CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL`;
//! each test makes its own database from the migrations this binary ships and
//! drops it. Without the variable the tests say they were skipped and pass.

use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};

use super::{
    person_usage, team_identity, team_usage, user_rate_limit_usage, UserRateLimitUsageItem,
};
use crate::daemon::handlers::test_support::consumer;
use aegis_orchestrator_core::domain::iam::{resolve_effective_tenant, UserIdentity, ZaruTier};
use aegis_orchestrator_core::domain::rate_limit::{
    tier_defaults, RateLimitBucket, RateLimitPolicyResolver, RateLimitResourceType, RateLimitScope,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::rate_limit::{
    HierarchicalPolicyResolver, PostgresWindowEnforcer, RateLimitOverrideRepository,
};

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

pub(super) struct TestDb {
    server: PgPool,
    name: String,
    pub(super) pool: PgPool,
}

impl TestDb {
    pub(super) async fn create() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_usage_{}", uuid::Uuid::new_v4().simple());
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
        crate::daemon::migrations::MIGRATOR
            .run(&pool)
            .await
            .expect("apply the migrations");
        Some(Self { server, name, pool })
    }

    pub(super) async fn remove(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }
}

/// Write one charge through the enforcer under the key the writers use for
/// this identity: the tenant the execution, inner-loop and SEAL writers bind
/// (the identity's claim) and the identity's `sub`.
async fn write(pool: &PgPool, identity: &UserIdentity, resource: RateLimitResourceType, cost: u64) {
    let tenant_id = resolve_effective_tenant(Some(identity), None);
    let policy = HierarchicalPolicyResolver::new(pool.clone())
        .resolve_policy(identity, &tenant_id, &resource)
        .await
        .expect("resolve the policy");
    let scope = RateLimitScope::User {
        tenant_id,
        user_id: identity.sub.clone(),
    };
    PostgresWindowEnforcer::new(pool.clone())
        .check_and_increment(&scope, &policy, cost)
        .await
        .expect("the charge is within the limit");
}

fn count(items: &[UserRateLimitUsageItem], resource: &str, bucket: &str) -> i64 {
    items
        .iter()
        .find(|item| item.resource_type == resource && item.bucket == bucket)
        .unwrap_or_else(|| panic!("the usage carries no {resource} {bucket} item"))
        .current_count
}

#[tokio::test]
async fn two_llm_calls_in_one_window_read_as_their_sum_under_the_writers_key() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let alice = consumer("meters-alice");
    write(&db.pool, &alice, RateLimitResourceType::LlmCall, 1).await;
    write(&db.pool, &alice, RateLimitResourceType::LlmToken, 120).await;
    write(&db.pool, &alice, RateLimitResourceType::LlmCall, 1).await;
    write(&db.pool, &alice, RateLimitResourceType::LlmToken, 80).await;

    let repo = RateLimitOverrideRepository::new(db.pool.clone());
    let items = user_rate_limit_usage(&repo, &alice)
        .await
        .expect("read the usage");

    for bucket in ["hourly", "daily", "weekly", "monthly"] {
        assert_eq!(
            count(&items, "llm_call", bucket),
            2,
            "two LLM calls in one {bucket} window read as 2"
        );
        assert_eq!(
            count(&items, "llm_token", bucket),
            200,
            "120 and 80 tokens in one {bucket} window read as 200"
        );
    }
    db.remove().await;
}

#[tokio::test]
async fn usage_carries_no_per_minute_item() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let alice = consumer("meters-alice");
    write(&db.pool, &alice, RateLimitResourceType::LlmCall, 1).await;

    let repo = RateLimitOverrideRepository::new(db.pool.clone());
    let items = user_rate_limit_usage(&repo, &alice)
        .await
        .expect("read the usage");

    assert!(!items.is_empty(), "the usage carries the policy's windows");
    let per_minute: Vec<_> = items
        .iter()
        .filter(|item| item.bucket == "per_minute")
        .map(|item| item.resource_type.as_str())
        .collect();
    assert!(
        per_minute.is_empty(),
        "per-minute is counted only in memory, so the usage carries no per_minute item; found {per_minute:?}"
    );
    db.remove().await;
}

/// zaru ITEM-2023: the limits a minute are told as limits, with no count.
#[tokio::test]
async fn the_usage_names_the_limits_a_minute_beside_the_counts() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let alice = consumer("meters-alice");
    let repo = RateLimitOverrideRepository::new(db.pool.clone());
    let read = person_usage(&repo, &alice).await.expect("read the usage");
    let runs = read
        .per_minute
        .iter()
        .find(|limit| limit.resource_type == "agent_execution")
        .expect("agent runs have a limit a minute");
    let table = tier_defaults(&ZaruTier::Free)
        .into_iter()
        .find(|policy| policy.resource_type == RateLimitResourceType::AgentExecution)
        .and_then(|policy| policy.windows.get(&RateLimitBucket::PerMinute).copied())
        .expect("Free limits agent runs a minute");
    assert_eq!(runs.limit_value, table.limit as i64);
    db.remove().await;
}

/// zaru ITEM-2023: a team's members read the count its runs are refused by,
/// whoever of them started the runs, and not another team's.
#[tokio::test]
async fn a_team_reads_the_runs_all_its_members_started() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let team = TenantId::from_realm_slug("t-meters").unwrap();
    let resolver = HierarchicalPolicyResolver::new(db.pool.clone());
    let policy = resolver
        .resolve_policy(
            &team_identity(&team),
            &team,
            &RateLimitResourceType::AgentExecution,
        )
        .await
        .expect("resolve the team's policy");
    let scope = RateLimitScope::Tenant {
        tenant_id: team.clone(),
    };
    for _ in 0..2 {
        PostgresWindowEnforcer::new(db.pool.clone())
            .check_and_increment(&scope, &policy, 1)
            .await
            .expect("the charge is within the limit");
    }

    let repo = RateLimitOverrideRepository::new(db.pool.clone());
    let read = team_usage(&repo, &team).await.expect("read the usage");
    assert_eq!(count(&read.usage, "agent_execution", "hourly"), 2);
    assert_eq!(count(&read.usage, "workflow_execution", "hourly"), 0);
    assert!(
        read.usage
            .iter()
            .all(|item| item.resource_type.ends_with("_execution")),
        "a team is refused by its runs' counts alone"
    );
    let other = TenantId::from_realm_slug("t-other").unwrap();
    let read = team_usage(&repo, &other).await.expect("read the usage");
    assert_eq!(count(&read.usage, "agent_execution", "hourly"), 0);
    db.remove().await;
}

#[tokio::test]
async fn identity_with_no_rows_reads_zero() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let alice = consumer("meters-alice");
    let bob = consumer("meters-bob");
    write(&db.pool, &alice, RateLimitResourceType::LlmCall, 1).await;

    let repo = RateLimitOverrideRepository::new(db.pool.clone());
    let items = user_rate_limit_usage(&repo, &bob)
        .await
        .expect("read the usage");

    assert!(!items.is_empty(), "the usage carries the policy's windows");
    for item in &items {
        assert_eq!(
            item.current_count, 0,
            "an identity with no rows reads 0 on {} {}",
            item.resource_type, item.bucket
        );
    }
    db.remove().await;
}

#[tokio::test]
async fn a_window_that_closed_is_not_counted_and_an_open_one_is() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let alice = consumer("meters-alice");
    let scope = RateLimitScope::User {
        tenant_id: resolve_effective_tenant(Some(&alice), None),
        user_id: alice.sub.clone(),
    };
    let (scope_type, scope_id) = PostgresWindowEnforcer::scope_parts(&scope);
    // A daily and a weekly window, each opened two days ago: the day has
    // closed, the week is open.
    let opened = chrono::Utc::now() - chrono::Duration::days(2);
    for bucket in ["daily", "weekly"] {
        sqlx::query(
            "INSERT INTO rate_limit_counters \
             (scope_type, scope_id, resource_type, bucket, window_start, counter) \
             VALUES ($1, $2, 'llm_call', $3, $4, 1)",
        )
        .bind(scope_type)
        .bind(&scope_id)
        .bind(bucket)
        .bind(opened)
        .execute(&db.pool)
        .await
        .expect("insert the window");
    }

    let repo = RateLimitOverrideRepository::new(db.pool.clone());
    let items = user_rate_limit_usage(&repo, &alice)
        .await
        .expect("read the usage");

    assert_eq!(
        count(&items, "llm_call", "daily"),
        0,
        "a daily window opened two days ago has closed"
    );
    assert_eq!(
        count(&items, "llm_call", "weekly"),
        1,
        "a weekly window opened two days ago is open"
    );
    db.remove().await;
}

// ----------------------------------------------------------------------
// `POST /v1/user/rate-limits/usage` (Zaru ADR-0064 D3): a client records the
// model calls it made for the caller, under the caller's own token, into
// the counters the writers write and the GET reads.
// ----------------------------------------------------------------------

use super::{user_usage_record_response, UserUsageRecordRequest};
use aegis_orchestrator_core::domain::rate_limit::RateLimitEnforcer;
use aegis_orchestrator_core::infrastructure::rate_limit::{
    CompositeRateLimitEnforcer, GovernorBurstEnforcer,
};
use axum::http::StatusCode;
use axum::Json;
use std::sync::Arc;

/// Record `llm_calls` and `llm_tokens` for `identity` through the route's
/// answer, as a report of its own (a fresh `Idempotency-Key`), and return
/// its status and JSON body.
async fn record(
    repo: Option<&RateLimitOverrideRepository>,
    identity: Option<UserIdentity>,
    llm_calls: u64,
    llm_tokens: u64,
) -> (StatusCode, serde_json::Value) {
    let key = uuid::Uuid::new_v4().to_string();
    record_keyed(repo, identity, Some(&key), llm_calls, llm_tokens).await
}

/// [`record`] under the report's `Idempotency-Key` as given. The enforcer
/// is the daemon's composite, as `AppState` carries it, on the repository's
/// database.
async fn record_keyed(
    repo: Option<&RateLimitOverrideRepository>,
    identity: Option<UserIdentity>,
    idempotency_key: Option<&str>,
    llm_calls: u64,
    llm_tokens: u64,
) -> (StatusCode, serde_json::Value) {
    let enforcer = repo.map(|repo| {
        CompositeRateLimitEnforcer::new(
            Arc::new(GovernorBurstEnforcer::new()),
            Arc::new(PostgresWindowEnforcer::new(repo.pool().clone())),
        )
    });
    let response = user_usage_record_response(
        repo,
        enforcer.as_ref().map(|e| e as &dyn RateLimitEnforcer),
        identity,
        idempotency_key,
        Ok(Json(UserUsageRecordRequest {
            llm_calls,
            llm_tokens,
        })),
    )
    .await;
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read the answer's body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

#[tokio::test]
async fn the_route_records_two_calls_and_their_summed_tokens_and_the_get_reads_the_sum() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = RateLimitOverrideRepository::new(db.pool.clone());
    let alice = consumer("record-alice");

    let (status, body) = record(Some(&repo), Some(alice.clone()), 1, 120).await;
    assert_eq!(status, StatusCode::OK, "the first step is recorded: {body}");
    let (status, body) = record(Some(&repo), Some(alice.clone()), 1, 80).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the second step is recorded: {body}"
    );
    assert_eq!(
        body["refused"],
        serde_json::json!([]),
        "no window refuses two calls and 200 tokens"
    );
    let answered = body["usage"]
        .as_array()
        .expect("the answer carries the GET's usage view");
    let hourly = |resource: &str| {
        answered
            .iter()
            .find(|item| item["resource_type"] == resource && item["bucket"] == "hourly")
            .unwrap_or_else(|| panic!("the answer carries no {resource} hourly item"))
            ["current_count"]
            .clone()
    };
    assert_eq!(hourly("llm_call"), 2, "the answer reads the two calls");
    assert_eq!(
        hourly("llm_token"),
        200,
        "the answer reads 120 and 80 tokens"
    );

    let items = user_rate_limit_usage(&repo, &alice)
        .await
        .expect("read the usage");
    for bucket in ["hourly", "daily", "weekly", "monthly"] {
        assert_eq!(
            count(&items, "llm_call", bucket),
            2,
            "two recorded calls read as 2 in the {bucket} window"
        );
        assert_eq!(
            count(&items, "llm_token", bucket),
            200,
            "120 and 80 recorded tokens read as 200 in the {bucket} window"
        );
    }
    db.remove().await;
}

#[tokio::test]
async fn a_record_over_the_request_bound_is_refused() {
    let alice = consumer("record-alice");
    for (calls, tokens) in [(1_001, 0), (0, 50_000_001)] {
        let (status, body) = record(None, Some(alice.clone()), calls, tokens).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{calls} calls and {tokens} tokens are over the request bound"
        );
        assert_eq!(body["error"], "usage over the request bound");
    }
    // At the bound the request passes it and reaches the store, which this
    // node does not have.
    let (status, _) = record(None, Some(alice), 1_000, 50_000_000).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "1,000 calls and 50,000,000 tokens are within the request bound"
    );
}

#[tokio::test]
async fn a_caller_with_no_identity_or_no_sub_is_refused() {
    let mut no_sub = consumer("record-alice");
    no_sub.sub = String::new();
    for identity in [None, Some(no_sub)] {
        let (status, body) = record(None, identity, 1, 1).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "Authentication required");
    }
}

#[tokio::test]
async fn recording_for_one_person_leaves_a_second_persons_counters_untouched() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = RateLimitOverrideRepository::new(db.pool.clone());
    let alice = consumer("record-alice");
    let bob = consumer("record-bob");

    let (status, body) = record(Some(&repo), Some(alice), 3, 300).await;
    assert_eq!(status, StatusCode::OK, "alice's usage is recorded: {body}");

    let items = user_rate_limit_usage(&repo, &bob)
        .await
        .expect("read the usage");
    assert!(!items.is_empty(), "the usage carries the policy's windows");
    for item in &items {
        assert_eq!(
            item.current_count, 0,
            "bob reads 0 on {} {} after alice's record",
            item.resource_type, item.bucket
        );
    }
    db.remove().await;
}

#[tokio::test]
async fn the_route_leaves_the_per_minute_burst_as_the_writers_leave_it() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = RateLimitOverrideRepository::new(db.pool.clone());
    let alice = consumer("record-alice");

    // Over the Free tier's per-minute limits (20 calls, 20,000 tokens) and
    // within its hourly ones (100 calls, 100,000 tokens). Per-minute is the
    // in-memory burst enforcer's, which the writers charge in their own
    // process and never store.
    let (status, body) = record(Some(&repo), Some(alice.clone()), 30, 30_000).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["refused"],
        serde_json::json!([]),
        "no stored window refuses 30 calls and 30,000 tokens"
    );

    let (per_minute_rows,) = sqlx::query_as::<_, (i64,)>(
        "SELECT COUNT(*) FROM rate_limit_counters WHERE bucket = 'per_minute'",
    )
    .fetch_one(&db.pool)
    .await
    .expect("count the per-minute rows");
    assert_eq!(per_minute_rows, 0, "the route stores no per-minute row");

    let items = user_rate_limit_usage(&repo, &alice)
        .await
        .expect("read the usage");
    assert_eq!(count(&items, "llm_call", "hourly"), 30);
    assert_eq!(count(&items, "llm_token", "hourly"), 30_000);
    assert!(
        items.iter().all(|item| item.bucket != "per_minute"),
        "the usage carries no per_minute item"
    );
    db.remove().await;
}

#[tokio::test]
async fn a_record_over_the_hourly_limit_is_stored_and_the_get_reads_it() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = RateLimitOverrideRepository::new(db.pool.clone());
    let alice = consumer("record-alice");

    // 101 calls are over the Free tier's hourly limit of 100 and within its
    // daily, weekly and monthly ones. The route records usage the client has
    // already spent, so it compares nothing against the limit: every stored
    // window keeps the charge, and no window is named as refusing it.
    let (status, body) = record(Some(&repo), Some(alice.clone()), 101, 50).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["refused"],
        serde_json::json!([]),
        "a record refuses nothing, over the hourly limit or not"
    );

    let items = user_rate_limit_usage(&repo, &alice)
        .await
        .expect("read the usage");
    for bucket in ["hourly", "daily", "weekly", "monthly"] {
        assert_eq!(
            count(&items, "llm_call", bucket),
            101,
            "101 recorded calls read as 101 in the {bucket} window"
        );
        assert_eq!(
            count(&items, "llm_token", bucket),
            50,
            "50 recorded tokens read as 50 in the {bucket} window"
        );
    }
    db.remove().await;
}

#[tokio::test]
async fn the_handlers_window_bound_is_the_enforcers_for_every_stored_bucket() {
    // The reader and the writers share one open window: the handler calls
    // the enforcer's `open_window_bound` and `window_close` and keeps no copy
    // of its own, so the two cannot drift apart.
    let handler_source = include_str!("admin.rs");
    assert!(
        !handler_source.contains("fn open_window_bound(")
            && !handler_source.contains("fn window_close("),
        "the usage handler keeps its own copy of the open window (in admin.rs); it must call `PostgresWindowEnforcer`'s"
    );
    assert!(
        handler_source.contains("PostgresWindowEnforcer::open_window_bound(now, bucket)"),
        "the usage handler does not call `PostgresWindowEnforcer::open_window_bound(now, bucket)`"
    );
    assert!(
        handler_source.contains("PostgresWindowEnforcer::window_close("),
        "the usage handler does not call `PostgresWindowEnforcer::window_close`"
    );

    let Some(db) = TestDb::create().await else {
        return;
    };
    let alice = consumer("meters-alice");
    let tenant_id = resolve_effective_tenant(Some(&alice), None);
    let scope = RateLimitScope::User {
        tenant_id: tenant_id.clone(),
        user_id: alice.sub.clone(),
    };
    let (scope_type, scope_id) = PostgresWindowEnforcer::scope_parts(&scope);
    // For every stored bucket, a window opened a minute inside the enforcer's
    // open bound and one a minute outside it.
    let now = chrono::Utc::now();
    for bucket in &super::STORED_BUCKETS {
        let bound = PostgresWindowEnforcer::open_window_bound(now, bucket);
        for window_start in [
            bound + chrono::Duration::minutes(1),
            bound - chrono::Duration::minutes(1),
        ] {
            sqlx::query(
                "INSERT INTO rate_limit_counters \
                 (scope_type, scope_id, resource_type, bucket, window_start, counter) \
                 VALUES ($1, $2, 'llm_call', $3, $4, 1)",
            )
            .bind(scope_type)
            .bind(&scope_id)
            .bind(super::bucket_to_str(bucket))
            .bind(window_start)
            .execute(&db.pool)
            .await
            .expect("insert the charge");
        }
    }

    let repo = RateLimitOverrideRepository::new(db.pool.clone());
    let items = user_rate_limit_usage(&repo, &alice)
        .await
        .expect("read the usage");
    let policy = HierarchicalPolicyResolver::new(db.pool.clone())
        .resolve_policy(&alice, &tenant_id, &RateLimitResourceType::LlmCall)
        .await
        .expect("resolve the policy");
    let remaining = PostgresWindowEnforcer::new(db.pool.clone())
        .remaining(&scope, &policy)
        .await
        .expect("read the enforcer's remaining");

    for bucket in &super::STORED_BUCKETS {
        let name = super::bucket_to_str(bucket);
        let item = items
            .iter()
            .find(|item| item.resource_type == "llm_call" && item.bucket == name)
            .unwrap_or_else(|| panic!("the usage carries no llm_call {name} item"));
        assert_eq!(
            item.current_count, 1,
            "the {name} read counts the open window and not the closed one"
        );
        assert_eq!(
            item.limit_value - remaining[bucket] as i64,
            item.current_count,
            "the handler's {name} count is the enforcer's"
        );
    }
    db.remove().await;
}

// ----------------------------------------------------------------------
// Fixed windows (AEGIS ADR-072 Update W1): the card reads the open window's
// count and its close as the reset, and no reset for a bucket with no open
// window.
// ----------------------------------------------------------------------

/// Store a counter row for `identity` under the writers' key.
async fn counter_row(
    pool: &PgPool,
    identity: &UserIdentity,
    resource: &str,
    bucket: &str,
    window_start: chrono::DateTime<chrono::Utc>,
    count: i64,
) {
    let scope = RateLimitScope::User {
        tenant_id: resolve_effective_tenant(Some(identity), None),
        user_id: identity.sub.clone(),
    };
    let (scope_type, scope_id) = PostgresWindowEnforcer::scope_parts(&scope);
    sqlx::query(
        "INSERT INTO rate_limit_counters \
         (scope_type, scope_id, resource_type, bucket, window_start, counter) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(scope_type)
    .bind(&scope_id)
    .bind(resource)
    .bind(bucket)
    .bind(window_start)
    .bind(count)
    .execute(pool)
    .await
    .expect("store a counter row");
}

/// The JSON a person's card reads for one item.
fn item_json(items: &[UserRateLimitUsageItem], resource: &str, bucket: &str) -> serde_json::Value {
    let item = items
        .iter()
        .find(|item| item.resource_type == resource && item.bucket == bucket)
        .unwrap_or_else(|| panic!("the usage carries no {resource} {bucket} item"));
    serde_json::to_value(item).expect("serialise the item")
}

fn resets_at(item: &serde_json::Value) -> Option<chrono::DateTime<chrono::Utc>> {
    item["resets_at"]
        .as_str()
        .map(|s| s.parse().expect("a reset is a timestamp"))
}

#[tokio::test]
async fn the_card_reads_the_open_windows_count_and_its_close_through_later_charges() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let alice = consumer("fixed-alice");
    // A daily window of LLM calls opened 23 hours ago with 5 calls: it
    // closes in an hour.
    let opened = chrono::Utc::now() - chrono::Duration::hours(23);
    counter_row(&db.pool, &alice, "llm_call", "daily", opened, 5).await;
    write(&db.pool, &alice, RateLimitResourceType::LlmCall, 1).await;
    write(&db.pool, &alice, RateLimitResourceType::LlmCall, 1).await;

    let repo = RateLimitOverrideRepository::new(db.pool.clone());
    let items = user_rate_limit_usage(&repo, &alice)
        .await
        .expect("read the usage");
    let daily = item_json(&items, "llm_call", "daily");
    assert_eq!(
        daily["current_count"], 7,
        "the open window counts its 5 and the 2 charges after it"
    );
    let reset = resets_at(&daily).expect("an open window has a reset");
    let close = opened + chrono::Duration::days(1);
    assert!(
        (reset - close).num_seconds().abs() <= 1,
        "the card's reset is the open window's close {close}, not {reset}"
    );
    db.remove().await;
}

#[tokio::test]
async fn a_bucket_with_no_open_window_reads_zero_and_no_reset() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let alice = consumer("fixed-alice");
    // A daily window that opened 25 hours ago closed an hour ago.
    counter_row(
        &db.pool,
        &alice,
        "llm_call",
        "daily",
        chrono::Utc::now() - chrono::Duration::hours(25),
        9,
    )
    .await;

    let repo = RateLimitOverrideRepository::new(db.pool.clone());
    let items = user_rate_limit_usage(&repo, &alice)
        .await
        .expect("read the usage");
    let daily = item_json(&items, "llm_call", "daily");
    assert_eq!(daily["current_count"], 0, "a closed window counts nothing");
    assert_eq!(
        daily["resets_at"],
        serde_json::Value::Null,
        "a bucket with no open window shows no reset"
    );
    let never = item_json(&items, "agent_execution", "weekly");
    assert_eq!(
        never["resets_at"],
        serde_json::Value::Null,
        "a bucket never charged shows no reset"
    );
    db.remove().await;
}

#[tokio::test]
async fn a_row_of_the_sliding_form_reads_on_the_card_as_a_closed_window() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let alice = consumer("fixed-alice");
    // The sliding enforcer stored a charge made an hour ago at its time less
    // the window: as a window it closed at the charge.
    let charged = chrono::Utc::now() - chrono::Duration::hours(1);
    counter_row(
        &db.pool,
        &alice,
        "llm_token",
        "daily",
        charged - chrono::Duration::days(1),
        2_900_000,
    )
    .await;

    let repo = RateLimitOverrideRepository::new(db.pool.clone());
    let items = user_rate_limit_usage(&repo, &alice)
        .await
        .expect("read the usage");
    let daily = item_json(&items, "llm_token", "daily");
    assert_eq!(daily["current_count"], 0, "the old row's window has closed");
    assert_eq!(daily["resets_at"], serde_json::Value::Null);
    db.remove().await;
}

// ----------------------------------------------------------------------
// A report is charged once (Zaru ADR-0064 D3, durable): the client retries
// a report under its `Idempotency-Key`, and the receipt of a charged report
// is stored in the charge's own transaction.
// ----------------------------------------------------------------------

/// The receipts stored for `identity` under `key`.
async fn receipts(pool: &PgPool, identity: &UserIdentity, key: &str) -> i64 {
    let scope = RateLimitScope::User {
        tenant_id: resolve_effective_tenant(Some(identity), None),
        user_id: identity.sub.clone(),
    };
    let (scope_type, scope_id) = PostgresWindowEnforcer::scope_parts(&scope);
    sqlx::query_as::<_, (i64,)>(
        "SELECT COUNT(*) FROM usage_report_receipts \
         WHERE scope_type = $1 AND scope_id = $2 AND idempotency_key = $3",
    )
    .bind(scope_type)
    .bind(&scope_id)
    .bind(key)
    .fetch_one(pool)
    .await
    .expect("count the receipts")
    .0
}

#[tokio::test]
async fn a_replayed_report_answers_200_and_is_charged_once() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = RateLimitOverrideRepository::new(db.pool.clone());
    let alice = consumer("receipt-alice");
    let key = "conv-1:1765630000000:call-1";

    for attempt in 1..=3 {
        let (status, body) =
            record_keyed(Some(&repo), Some(alice.clone()), Some(key), 1, 120).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "attempt {attempt} of one report: {body}"
        );
    }
    // A second report of the same person, under its own key, is charged.
    let (status, body) = record_keyed(
        Some(&repo),
        Some(alice.clone()),
        Some("conv-1:1765630000000:call-2"),
        1,
        80,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let items = user_rate_limit_usage(&repo, &alice)
        .await
        .expect("read the usage");
    for bucket in ["hourly", "daily", "weekly", "monthly"] {
        assert_eq!(
            count(&items, "llm_call", bucket),
            2,
            "one report sent three times and a second report read as 2 calls in the {bucket} window"
        );
        assert_eq!(
            count(&items, "llm_token", bucket),
            200,
            "one report sent three times and a second report read as 120 + 80 tokens in the {bucket} window"
        );
    }
    assert_eq!(
        receipts(&db.pool, &alice, key).await,
        1,
        "the report has one receipt"
    );
    db.remove().await;
}

#[tokio::test]
async fn one_key_names_one_persons_report() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = RateLimitOverrideRepository::new(db.pool.clone());
    let alice = consumer("receipt-alice");
    let bob = consumer("receipt-bob");
    let key = "conv-1:1765630000000:call-1";

    for who in [&alice, &bob] {
        let (status, body) = record_keyed(Some(&repo), Some(who.clone()), Some(key), 1, 10).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    for who in [&alice, &bob] {
        let items = user_rate_limit_usage(&repo, who)
            .await
            .expect("read the usage");
        assert_eq!(
            count(&items, "llm_call", "hourly"),
            1,
            "{}'s report is charged although another person's report used the same key",
            who.sub
        );
    }
    db.remove().await;
}

#[tokio::test]
async fn a_report_with_no_or_a_malformed_idempotency_key_is_refused() {
    let alice = consumer("receipt-alice");
    let long = "k".repeat(201);
    for key in [None, Some(""), Some("   "), Some(long.as_str())] {
        let (status, body) = record_keyed(None, Some(alice.clone()), key, 1, 1).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "a report under Idempotency-Key {key:?} is refused: {body}"
        );
        assert_eq!(
            body["error"],
            "an Idempotency-Key of 1 to 200 visible characters is required"
        );
    }
}

#[tokio::test]
async fn a_charge_and_its_receipt_commit_or_roll_back_together() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = RateLimitOverrideRepository::new(db.pool.clone());
    let alice = consumer("receipt-alice");
    let key = "conv-1:1765630000000:call-1";

    // The store fails the token charge, after the call charge was written in
    // the same report.
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_llm_token() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN IF NEW.resource_type = 'llm_token' THEN RAISE EXCEPTION 'the store is down'; END IF; \
         RETURN NEW; END $$; \
         CREATE TRIGGER refuse_llm_token BEFORE INSERT OR UPDATE ON rate_limit_counters \
         FOR EACH ROW EXECUTE FUNCTION refuse_llm_token();",
    )
    .execute(&db.pool)
    .await
    .expect("install the failing store");

    let (status, body) = record_keyed(Some(&repo), Some(alice.clone()), Some(key), 1, 120).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let (calls,) = sqlx::query_as::<_, (i64,)>(
        "SELECT COALESCE(SUM(counter), 0)::BIGINT FROM rate_limit_counters WHERE resource_type = 'llm_call'",
    )
    .fetch_one(&db.pool)
    .await
    .expect("sum the call charges");
    assert_eq!(
        calls, 0,
        "a report whose token charge failed left its call charge stored"
    );
    assert_eq!(
        receipts(&db.pool, &alice, key).await,
        0,
        "a report whose charge failed left a receipt, so its retry would never be charged"
    );

    sqlx::raw_sql("DROP TRIGGER refuse_llm_token ON rate_limit_counters")
        .execute(&db.pool)
        .await
        .expect("restore the store");
    let (status, body) = record_keyed(Some(&repo), Some(alice.clone()), Some(key), 1, 120).await;
    assert_eq!(status, StatusCode::OK, "the retry is charged: {body}");
    let items = user_rate_limit_usage(&repo, &alice)
        .await
        .expect("read the usage");
    assert_eq!(count(&items, "llm_call", "hourly"), 1);
    assert_eq!(count(&items, "llm_token", "hourly"), 120);
    assert_eq!(receipts(&db.pool, &alice, key).await, 1);
    db.remove().await;
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What operators read of a tenant's use (AEGIS ADR-073 §6, clause 8): a
//! page of tenants is answered the numbers the quota checks count and the
//! tier `quota_tier` holds each to, the model use the rate limits count, and
//! a tenant's users, agents and runs, none of another tenant's.
//!
//! Every migration, in a PostgreSQL database of its own, through PgBouncer
//! in transaction mode (`test_db`).

use std::sync::Arc;

use aegis_orchestrator_core::application::person_tier::RepositoryPersonTiers;
use aegis_orchestrator_core::application::tenant_quota::quota_tier;
use aegis_orchestrator_core::domain::repository::{
    AgentRepository, ExecutionRepository, VolumeRepository,
};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::{
    FilerEndpoint, StorageClass, Volume, VolumeBackend, VolumeOwnership,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_agent::PostgresAgentRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_execution::PostgresExecutionRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_tenant_use::{
    PostgresTenantUse, TenantUsePart,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_volume::PostgresVolumeRepository;
use aegis_orchestrator_core::infrastructure::repositories::{
    PgMembershipRepository, PgTeamRepository, PostgresBillingRepository,
};
use sqlx::PgPool;
use uuid::Uuid;

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

async fn tenant(pool: &PgPool, slug: &str) -> TenantId {
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, $1, $1, $1) ON CONFLICT DO NOTHING",
    )
    .bind(slug)
    .execute(pool)
    .await
    .unwrap();
    TenantId::new(slug).unwrap()
}

/// A person and their own tenant.
async fn person(pool: &PgPool) -> (String, TenantId) {
    let sub = Uuid::new_v4().to_string();
    let own = TenantId::for_consumer_user(&sub).unwrap();
    tenant(pool, own.as_str()).await;
    (sub, own)
}

async fn subscribe(pool: &PgPool, tenant: &TenantId, tier: &str, status: &str) {
    sqlx::query(
        "INSERT INTO tenant_subscriptions (tenant_id, stripe_customer_id, tier, status) \
         VALUES ($1, $1, $2, $3)",
    )
    .bind(tenant.as_str())
    .bind(tier)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
}

async fn team(pool: &PgPool, owner: &str, tier: &str, status: &str) -> (Uuid, TenantId) {
    let id = Uuid::new_v4();
    let slug = tenant(pool, &format!("t-{id}")).await;
    sqlx::query(
        "INSERT INTO teams (id, slug, display_name, owner_user_id, tier, tenant_id, status) \
         VALUES ($1, $2, 'A team', $3, $4, $2, $5)",
    )
    .bind(id)
    .bind(slug.as_str())
    .bind(owner)
    .bind(tier)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
    (id, slug)
}

async fn join(pool: &PgPool, team: Uuid, person: &str, role: &str, status: &str) {
    sqlx::query(
        "INSERT INTO team_memberships (team_id, user_id, role, status) VALUES ($1, $2, $3, $4)",
    )
    .bind(team)
    .bind(person)
    .bind(role)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
}

/// Give `team` Enterprise until `days` from today.
async fn give_enterprise(pool: &PgPool, team: &TenantId, days: i32) {
    sqlx::query(
        "INSERT INTO team_plan_grants (id, tenant_id, tier, until_date, reason, given_by) \
         VALUES ($1, $2, 'enterprise', (now() AT TIME ZONE 'utc')::date + $3::int, 'agreed', 'op')",
    )
    .bind(Uuid::new_v4())
    .bind(team.as_str())
    .bind(days)
    .execute(pool)
    .await
    .unwrap();
}

/// The page's tiers are read at once, by the rule each tenant's own quota
/// check goes by.
#[tokio::test]
async fn a_page_of_tiers_is_what_the_quota_checks_hold_each_tenant_to() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let pool = &db.pool;
    let (free, free_own) = person(pool).await;
    let (_, pro_own) = person(pool).await;
    subscribe(pool, &pro_own, "pro", "active").await;
    let (_, unpaid_own) = person(pool).await;
    subscribe(pool, &unpaid_own, "pro", "past_due").await;
    let (owner, owner_own) = person(pool).await;
    subscribe(pool, &owner_own, "business", "active").await;
    let (member, member_own) = person(pool).await;
    let (former, former_own) = person(pool).await;
    let (suspended_member, suspended_own) = person(pool).await;
    let (given_member, given_own) = person(pool).await;

    let (paid, paid_slug) = team(pool, &owner, "business", "active").await;
    join(pool, paid, &owner, "owner", "active").await;
    join(pool, paid, &member, "member", "active").await;
    join(pool, paid, &former, "member", "revoked").await;
    let (closed, closed_slug) = team(pool, &owner, "enterprise", "suspended").await;
    join(pool, closed, &suspended_member, "member", "active").await;
    let (given, given_slug) = team(pool, &free, "business", "active").await;
    join(pool, given, &given_member, "member", "active").await;
    give_enterprise(pool, &given_slug, 1).await;
    let (_, ended_slug) = team(pool, &free, "business", "active").await;
    give_enterprise(pool, &ended_slug, -1).await;

    let acme = tenant(pool, "acme").await;
    subscribe(pool, &acme, "enterprise", "trialing").await;
    let bare = tenant(pool, "bare").await;

    let expected = [
        (free_own, TenantTier::Free),
        (pro_own, TenantTier::Pro),
        (unpaid_own, TenantTier::Free),
        (owner_own, TenantTier::Business),
        (member_own, TenantTier::Business),
        (former_own, TenantTier::Free),
        (suspended_own, TenantTier::Free),
        (given_own, TenantTier::Enterprise),
        (paid_slug, TenantTier::Business),
        (closed_slug, TenantTier::Free),
        (given_slug, TenantTier::Enterprise),
        (ended_slug, TenantTier::Free),
        (acme, TenantTier::Enterprise),
        (bare, TenantTier::Free),
        (TenantId::system(), TenantTier::System),
        (TenantId::new("zaru-consumer").unwrap(), TenantTier::System),
    ];
    let asked: Vec<TenantId> = expected.iter().map(|(slug, _)| slug.clone()).collect();
    let tiers = PostgresTenantUse::new(pool.clone())
        .tiers(&asked)
        .await
        .unwrap();

    let billing = Arc::new(PostgresBillingRepository::new(pool.clone()));
    let person_tiers = RepositoryPersonTiers::new(
        Arc::new(PgTeamRepository::new(pool.clone())),
        Arc::new(PgMembershipRepository::new(pool.clone())),
        billing.clone(),
    );
    assert_eq!(tiers.len(), expected.len());
    for (row, (slug, tier)) in expected.iter().enumerate() {
        assert_eq!(tiers[slug], *tier, "row {row}: {slug}");
        let held = quota_tier(&person_tiers, billing.as_ref(), slug)
            .await
            .unwrap();
        assert_eq!(tiers[slug], held, "row {row}: {slug}");
    }
    db.drop().await;
}

async fn agent(pool: &PgPool, tenant: &TenantId, name: &str, status: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO agents (tenant_id, name, manifest_yaml, manifest_json, runtime, \
         security_policy, status) VALUES ($1, $2, '', '{}', 'python:3.11', '{}', $3) \
         RETURNING id",
    )
    .bind(tenant.as_str())
    .bind(name)
    .bind(status)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A run of `agent` that started `age` minutes ago.
async fn run(pool: &PgPool, tenant: &TenantId, agent: Uuid, status: &str, age: i32) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO executions (tenant_id, agent_id, input, status, security_context_name, \
         started_at) VALUES ($1, $2, '{\"input\": \"a secret\"}', $3, 'ctx', \
         now() - make_interval(mins => $4)) RETURNING id",
    )
    .bind(tenant.as_str())
    .bind(agent)
    .bind(status)
    .bind(age)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn volume(
    pool: &PgPool,
    tenant: &TenantId,
    class: StorageClass,
    ownership: VolumeOwnership,
    bytes: u64,
    deleting: bool,
) -> Volume {
    let mut volume = Volume::new(
        "files".to_string(),
        tenant.clone(),
        class,
        VolumeBackend::seaweedfs(
            FilerEndpoint::new("http://filer:8888").unwrap(),
            format!("/aegis/volumes/{tenant}/{}", Uuid::new_v4()),
        ),
        bytes,
        ownership,
    )
    .unwrap();
    if deleting {
        volume.mark_deleting().unwrap();
    }
    PostgresVolumeRepository::new(pool.clone())
        .save(&volume)
        .await
        .unwrap();
    volume
}

/// The numbers of a page agree with the counts a start, a deploy and a new
/// volume are refused by, and a tenant with nothing is answered 0.
#[tokio::test]
async fn a_page_of_use_is_what_the_quota_checks_count() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let pool = &db.pool;
    let acme = tenant(pool, "acme").await;
    let other = tenant(pool, "other").await;
    let idle = tenant(pool, "idle").await;
    let worker = agent(pool, &acme, "worker", "active").await;
    agent(pool, &acme, "second", "active").await;
    agent(pool, &acme, "paused", "paused").await;
    agent(pool, &acme, "gone", "archived").await;
    let others = agent(pool, &other, "worker", "active").await;
    for (status, age) in [
        ("running", 1),
        ("pending", 2),
        ("completed", 3),
        ("failed", 4),
    ] {
        run(pool, &acme, worker, status, age).await;
    }
    run(pool, &other, others, "running", 1).await;

    let of = |owner: &str| VolumeOwnership::Persistent {
        owner: owner.to_string(),
    };
    let kept = volume(
        pool,
        &acme,
        StorageClass::persistent(),
        of("u1"),
        1_000,
        false,
    )
    .await;
    volume(
        pool,
        &acme,
        StorageClass::persistent(),
        of("u2"),
        200,
        false,
    )
    .await;
    volume(
        pool,
        &acme,
        StorageClass::persistent(),
        of("u1"),
        40_000,
        true,
    )
    .await;
    volume(
        pool,
        &acme,
        StorageClass::ephemeral_hours(1),
        of("u1"),
        50_000,
        false,
    )
    .await;
    let runs = VolumeOwnership::WorkflowExecution {
        workflow_execution_id: Uuid::new_v4(),
    };
    volume(pool, &acme, StorageClass::persistent(), runs, 60_000, false).await;

    let uses = PostgresTenantUse::new(pool.clone());
    let asked = [acme.clone(), other.clone(), idle.clone()];
    let executions = PostgresExecutionRepository::new(pool.clone());
    let counted = uses
        .counted(TenantUsePart::Executions, &asked)
        .await
        .unwrap();
    for (slug, expected) in [(&acme, 2), (&other, 1), (&idle, 0)] {
        assert_eq!(counted[slug], expected, "{slug}");
        assert_eq!(executions.count_running(slug).await.unwrap(), expected);
    }
    let agents = PostgresAgentRepository::new(pool.clone());
    let counted = uses.counted(TenantUsePart::Agents, &asked).await.unwrap();
    for (slug, expected) in [(&acme, 2), (&other, 1), (&idle, 0)] {
        assert_eq!(counted[slug], expected, "{slug}");
        assert_eq!(agents.count_active(slug).await.unwrap(), expected);
    }
    let volumes = PostgresVolumeRepository::new(pool.clone());
    let counted = uses.counted(TenantUsePart::Storage, &asked).await.unwrap();
    let mut reserved = 0;
    for owner in ["u1", "u2"] {
        reserved += volumes
            .sum_allocated_size_by_owner(&acme, owner)
            .await
            .unwrap();
    }
    assert_eq!(reserved, 1_200);
    assert_eq!(counted[&acme], reserved);
    assert_eq!(counted[&idle], 0);

    let measured = uses.volumes(&acme).await.unwrap();
    assert_eq!(measured.len(), 2);
    assert!(measured.iter().all(|volume| volume.measurable));
    assert!(measured.iter().any(|volume| volume.id == kept.id));
    db.drop().await;
}

/// A storage that cannot say how much a volume holds answers 0 for it. Such
/// a volume is told apart, so nobody reads that 0.
#[tokio::test]
async fn a_volume_no_storage_measures_is_told_apart() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let acme = tenant(&db.pool, "acme").await;
    let volume = Volume::new(
        "files".to_string(),
        acme.clone(),
        StorageClass::persistent(),
        VolumeBackend::HostPath {
            path: "/aegis/volumes/acme/files".into(),
        },
        1_000,
        VolumeOwnership::Persistent {
            owner: "u1".to_string(),
        },
    )
    .unwrap();
    PostgresVolumeRepository::new(db.pool.clone())
        .save(&volume)
        .await
        .unwrap();
    let volumes = PostgresTenantUse::new(db.pool.clone())
        .volumes(&acme)
        .await
        .unwrap();
    assert_eq!(volumes.len(), 1);
    assert!(!volumes[0].measurable);
    db.drop().await;
}

/// The open 30-day windows of the tenant and of each person in it are
/// summed; a closed window, another bucket and another tenant are not.
#[tokio::test]
async fn model_use_is_what_the_open_windows_of_the_rate_limits_count() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let pool = &db.pool;
    for (scope, id, resource, bucket, days, counter) in [
        ("user", "acme:u1", "llm_token", "monthly", 20, 1_000_i64),
        ("user", "acme:u2", "llm_token", "monthly", 2, 200),
        ("tenant", "acme", "llm_token", "monthly", 1, 30),
        ("user", "acme:u1", "llm_call", "monthly", 20, 4),
        ("user", "acme:u1", "agent_execution", "monthly", 1, 9),
        ("user", "acme:u1", "llm_token", "daily", 0, 50_000),
        ("user", "acme:u3", "llm_token", "monthly", 31, 600_000),
        ("user", "acme-two:u1", "llm_token", "monthly", 1, 7_000_000),
        ("tenant", "acme-two", "llm_token", "monthly", 1, 80_000_000),
    ] {
        sqlx::query(
            "INSERT INTO rate_limit_counters \
             (scope_type, scope_id, resource_type, bucket, window_start, counter) \
             VALUES ($1, $2, $3, $4, now() - make_interval(days => $5), $6)",
        )
        .bind(scope)
        .bind(id)
        .bind(resource)
        .bind(bucket)
        .bind(days)
        .bind(counter)
        .execute(pool)
        .await
        .unwrap();
    }
    let uses = PostgresTenantUse::new(pool.clone());
    let used = uses
        .model_use(&TenantId::new("acme").unwrap())
        .await
        .unwrap();
    assert_eq!((used.tokens, used.calls), (1_230, 4));
    let age = chrono::Utc::now() - used.since.expect("the oldest window's opening");
    assert_eq!(age.num_days(), 20);

    let none = uses
        .model_use(&TenantId::new("idle").unwrap())
        .await
        .unwrap();
    assert_eq!((none.tokens, none.calls, none.since), (0, 0, None));
    db.drop().await;
}

/// A tenant's own users, agents and runs, in pages, and no content of a run.
#[tokio::test]
async fn a_tenants_members_agents_and_runs_are_its_own() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let pool = &db.pool;
    let (id, slug) = team(pool, "owner-1", "business", "active").await;
    join(pool, id, "owner-1", "owner", "active").await;
    join(pool, id, "member-1", "member", "active").await;
    join(pool, id, "former-1", "member", "revoked").await;
    let (other_id, other) = team(pool, "owner-2", "business", "active").await;
    join(pool, other_id, "owner-2", "owner", "active").await;

    let worker = agent(pool, &slug, "worker", "active").await;
    agent(pool, &slug, "gone", "archived").await;
    let others = agent(pool, &other, "others", "active").await;
    let older = run(pool, &slug, worker, "completed", 30).await;
    let newer = run(pool, &slug, worker, "running", 10).await;
    run(pool, &other, others, "running", 1).await;
    let workflow: Uuid = sqlx::query_scalar(
        "INSERT INTO workflows (tenant_id, name, version, yaml_source, domain_json, \
         temporal_def_json) VALUES ($1, 'nightly', '1.0.0', '', '{}', '{}') RETURNING id",
    )
    .bind(slug.as_str())
    .fetch_one(pool)
    .await
    .unwrap();
    let flow: Uuid = sqlx::query_scalar(
        "INSERT INTO workflow_executions (tenant_id, workflow_id, temporal_workflow_id, \
         temporal_run_id, started_at) \
         VALUES ($1, $2, 'w', 'r', now() - interval '20 minutes') RETURNING id",
    )
    .bind(slug.as_str())
    .bind(workflow)
    .fetch_one(pool)
    .await
    .unwrap();

    let uses = PostgresTenantUse::new(pool.clone());
    let members = uses.team_members(&slug, 50, 0).await.unwrap();
    let mut named: Vec<(&str, Option<&str>)> = members
        .iter()
        .map(|user| (user.user_id.as_str(), user.role.as_deref()))
        .collect();
    named.sort_unstable();
    assert_eq!(
        named,
        [("member-1", Some("member")), ("owner-1", Some("owner"))]
    );
    assert_eq!(uses.team_members(&slug, 1, 1).await.unwrap().len(), 1);

    let agents = uses.agents(&slug, 50, 0).await.unwrap();
    let named: Vec<(&str, &str)> = agents
        .iter()
        .map(|agent| (agent.name.as_str(), agent.status.as_str()))
        .collect();
    assert_eq!(named, [("worker", "active"), ("gone", "archived")]);

    let runs = uses.runs(&slug, 50, 0).await.unwrap();
    let named: Vec<(Uuid, &str, &str)> = runs
        .iter()
        .map(|run| (run.id, run.kind.as_str(), run.name.as_str()))
        .collect();
    assert_eq!(
        named,
        [
            (newer, "agent", "worker"),
            (flow, "workflow", "nightly"),
            (older, "agent", "worker"),
        ]
    );
    let shown = serde_json::to_string(&runs).unwrap();
    assert!(!shown.contains("a secret"), "{shown}");
    let second = uses.runs(&slug, 1, 1).await.unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].id, flow);
    db.drop().await;
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A team's stored status against Postgres (ADR-111): every read of a team
//! answers the status its row holds, and a row whose status cannot be read
//! is an error, never an active team.
//! Skipped without `AEGIS_TEST_POSTGRES_URL`.
//!
//! The table is made in a fresh schema with the columns migrations
//! 022_teams.sql and 024_colony_tier_cleanup.sql give it, but for the
//! status, which may be anything here.

use aegis_orchestrator_core::domain::repository::RepositoryError;
use aegis_orchestrator_core::domain::team::{Team, TeamId, TeamRepository, TeamSlug, TeamStatus};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::repositories::PgTeamRepository;
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::Executor;
use uuid::Uuid;

async fn pool_in_fresh_schema(url: &str) -> PgPool {
    let schema = format!("teamstatus_{}", Uuid::new_v4().simple());
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(url)
        .await
        .expect("connect");
    admin
        .execute(format!("CREATE SCHEMA {schema}").as_str())
        .await
        .expect("create schema");
    let search_path = format!("SET search_path TO {schema}, public");
    PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |conn, _| {
            let sql = search_path.clone();
            Box::pin(async move {
                conn.execute(sql.as_str()).await?;
                Ok(())
            })
        })
        .connect(url)
        .await
        .expect("connect in schema")
}

const TABLE: &str = "
CREATE TABLE teams (
    id UUID PRIMARY KEY,
    slug TEXT NOT NULL UNIQUE,
    display_name TEXT NOT NULL,
    owner_user_id TEXT NOT NULL,
    tier TEXT NOT NULL,
    tenant_id TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    status TEXT NULL
);
";

/// Store a team with `status` and read it each way a team is read.
async fn each_read(
    pool: &PgPool,
    status: Option<&str>,
) -> Vec<(&'static str, Result<Option<Team>, RepositoryError>)> {
    let id = Uuid::new_v4();
    let slug = format!("t-{id}");
    let owner = format!("owner-{id}");
    sqlx::query(
        "INSERT INTO teams (id, slug, display_name, owner_user_id, tier, tenant_id, status) \
         VALUES ($1, $2, 'A team', $3, 'business', $2, $4)",
    )
    .bind(id)
    .bind(&slug)
    .bind(&owner)
    .bind(status)
    .execute(pool)
    .await
    .expect("a team");
    let repo = PgTeamRepository::new(pool.clone());
    let tenant = TenantId::from_string(&slug).expect("a team tenant");
    let slug = TeamSlug::parse(&slug).expect("a team slug");
    vec![
        ("by tenant", repo.find_by_tenant_id(&tenant).await),
        ("by id", repo.find_by_id(&TeamId(id)).await),
        ("by slug", repo.find_by_slug(&slug).await),
        (
            "by owner",
            repo.find_by_owner(&owner)
                .await
                .map(|teams| teams.into_iter().next()),
        ),
    ]
}

#[tokio::test]
async fn a_stored_team_status_is_read_or_is_an_error() {
    let Ok(url) = std::env::var("AEGIS_TEST_POSTGRES_URL") else {
        eprintln!("skipped: no AEGIS_TEST_POSTGRES_URL");
        return;
    };
    let pool = pool_in_fresh_schema(&url).await;
    pool.execute(TABLE).await.expect("table");

    for (stored, expected) in [
        ("active", TeamStatus::Active),
        ("suspended", TeamStatus::Suspended),
    ] {
        for (read, answer) in each_read(&pool, Some(stored)).await {
            let team = answer.expect("a readable row").expect("the team");
            assert_eq!(team.status, expected, "{read}");
        }
    }

    for stored in [None, Some("paused")] {
        for (read, answer) in each_read(&pool, stored).await {
            assert!(
                matches!(
                    &answer,
                    Err(RepositoryError::Serialization(m)) if m.contains("team status")
                ),
                "{stored:?} read {read}: {answer:?}"
            );
        }
    }
}

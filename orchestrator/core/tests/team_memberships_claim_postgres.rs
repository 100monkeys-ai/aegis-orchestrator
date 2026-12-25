// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The `team_memberships` claim's source list against Postgres (DEC-115
//! CLAUSE-925; zaru ITEM-1500): `find_active_team_tenants_for_user` names the
//! user's active memberships in non-suspended teams only. A suspended team's
//! `t-{uuid}` tenant is absent from the list the Keycloak attribute, and so
//! the next token, is built from; a revoked membership stays absent.
//! Skipped without `AEGIS_TEST_POSTGRES_URL`.
//!
//! The two tables are made in a fresh schema with the columns migrations
//! 022_teams.sql and 024_colony_tier_cleanup.sql give them (the tenants
//! foreign key left out: the query does not read tenants).

use aegis_orchestrator_core::domain::team::MembershipRepository;
use aegis_orchestrator_core::infrastructure::repositories::PgMembershipRepository;
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::Executor;
use uuid::Uuid;

async fn pool_in_fresh_schema(url: &str) -> PgPool {
    let schema = format!("teamclaim_{}", Uuid::new_v4().simple());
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

const TABLES: &str = "
CREATE TABLE teams (
    id UUID PRIMARY KEY,
    slug TEXT NOT NULL UNIQUE,
    display_name TEXT NOT NULL,
    owner_user_id TEXT NOT NULL,
    tier TEXT NOT NULL,
    tenant_id TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'suspended'))
);
CREATE TABLE team_memberships (
    team_id UUID NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL,
    role TEXT NOT NULL,
    status TEXT NOT NULL,
    joined_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    revoked_at TIMESTAMPTZ NULL,
    PRIMARY KEY (team_id, user_id)
);
";

async fn team(pool: &PgPool, status: &str) -> String {
    let id = Uuid::new_v4();
    let tenant = format!("t-{id}");
    sqlx::query(
        "INSERT INTO teams (id, slug, display_name, owner_user_id, tier, tenant_id, status) \
         VALUES ($1, $2, 'A team', 'owner-1', 'business', $3, $4)",
    )
    .bind(id)
    .bind(format!("team-{}", id.simple()))
    .bind(&tenant)
    .bind(status)
    .execute(pool)
    .await
    .expect("a team");
    tenant
}

async fn member(pool: &PgPool, tenant: &str, user: &str, status: &str) {
    sqlx::query(
        "INSERT INTO team_memberships (team_id, user_id, role, status) \
         SELECT id, $2, 'member', $3 FROM teams WHERE tenant_id = $1",
    )
    .bind(tenant)
    .bind(user)
    .bind(status)
    .execute(pool)
    .await
    .expect("a membership");
}

#[tokio::test]
async fn team_memberships_source_list_leaves_out_suspended_teams_and_revoked_memberships() {
    let Ok(url) = std::env::var("AEGIS_TEST_POSTGRES_URL") else {
        eprintln!("skipped: no AEGIS_TEST_POSTGRES_URL");
        return;
    };
    let pool = pool_in_fresh_schema(&url).await;
    pool.execute(TABLES).await.expect("tables");

    let active = team(&pool, "active").await;
    let suspended = team(&pool, "suspended").await;
    let left = team(&pool, "active").await;
    member(&pool, &active, "user-x", "active").await;
    member(&pool, &suspended, "user-x", "active").await;
    member(&pool, &left, "user-x", "revoked").await;
    member(&pool, &active, "user-y", "active").await;

    let repo = PgMembershipRepository::new(pool.clone());
    let tenants = repo
        .find_active_team_tenants_for_user("user-x")
        .await
        .expect("the source list");

    assert_eq!(
        tenants,
        vec![active.clone()],
        "only the active membership in the active team; the suspended team {suspended} \
         and the revoked membership {left} must be absent"
    );
}

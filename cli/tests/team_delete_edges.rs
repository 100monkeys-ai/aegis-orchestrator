// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Deleting a team or a tenant, or revoking an edge, revokes it (ADR-111
//! Addendum, DEC-111 clause 8, DEC-97 clause 7, DEC-117 clauses 4 and 6;
//! aegis-architecture ITEM-12, zaru ITEM-1475), against a real PostgreSQL:
//!
//! - every edge of the team's tenant is marked Revoked in the team's delete
//!   transaction, its row kept, and every token it holds blacklisted until it
//!   expires, so each edge's next envelope (Hello, RotateEdgeKey) is refused
//!   and a stream it holds ends at its next re-check (ADR-117 §C);
//! - a key rotation blacklists the token it was presented with, and no other;
//! - the team's tenant is marked deleted (`tenants.status`, `deleted_at`),
//!   losing nothing else;
//! - an enrolment token issued to the team before the delete, and redeemed
//!   after it, enrols nothing: no edge is written under a deleted tenant;
//! - another tenant's edges are untouched.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; elsewhere the tests say they were
//! skipped and pass.

use std::collections::HashMap;

use aegis_orchestrator_core::domain::cluster::NodePeerStatus;
use aegis_orchestrator_core::domain::edge::{
    EdgeCapabilities, EdgeConnectionState, EdgeDaemon, EdgeDaemonRepository, EdgeStatus,
};
use aegis_orchestrator_core::domain::edge_enrollment::TokenIssuedBy;
use aegis_orchestrator_core::domain::shared_kernel::{NodeId, TenantId};
use aegis_orchestrator_core::domain::team::{TeamId, TeamRepository};
use aegis_orchestrator_core::infrastructure::edge::PgEdgeDaemonRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_team::PgTeamRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_tenant::PostgresTenantRepository;
use chrono::{DateTime, Utc};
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
        let name = format!("aegis_team_delete_edges_{}", Uuid::new_v4().simple());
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

fn edge_of(tenant: &str) -> EdgeDaemon {
    let node_id = NodeId::new();
    EdgeDaemon {
        node_id,
        tenant_id: TenantId::new(tenant.to_string()).unwrap(),
        public_key: vec![7; 32],
        capabilities: EdgeCapabilities {
            os: "linux".into(),
            arch: "x86_64".into(),
            local_tools: Vec::new(),
            mount_points: Vec::new(),
            custom_labels: HashMap::new(),
            tags: Vec::new(),
        },
        status: NodePeerStatus::Active,
        connection: EdgeConnectionState::Disconnected { since: Utc::now() },
        last_heartbeat_at: None,
        enrolled_at: Utc::now(),
        display_name: format!("edge-{node_id}"),
    }
}

/// The `edge_daemons` rows of `tenant`, revoked ones included.
async fn edge_rows(pool: &PgPool, tenant: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM edge_daemons WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(pool)
        .await
        .expect("count the edge rows")
}

/// True when `node` is revoked, its row kept, and its tokens blacklisted.
async fn revoked(edges: &PgEdgeDaemonRepository, node: &NodeId) -> bool {
    edges.get(node).await.unwrap().is_none()
        && matches!(
            edges.edge_status(node).await.unwrap(),
            Some(EdgeStatus::Revoked { .. })
        )
        && edges
            .is_token_blacklisted(node, "a-token-issued-before-the-revocation")
            .await
            .unwrap()
}

/// True when `node` is enrolled and none of its tokens is blacklisted.
async fn enrolled(edges: &PgEdgeDaemonRepository, node: &NodeId) -> bool {
    edges.get(node).await.unwrap().is_some()
        && edges.edge_status(node).await.unwrap() == Some(EdgeStatus::Enrolled)
        && !edges.is_token_blacklisted(node, "a-token").await.unwrap()
}

/// A team whose tenant row exists, as `TeamService` provisions it.
async fn team(pool: &PgPool, tenant: &str, slug: &str) -> TeamId {
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, 'Team', 'zaru-consumer', 'tenant-zaru-consumer')",
    )
    .bind(tenant)
    .execute(pool)
    .await
    .expect("insert the team's tenant");
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO teams (id, slug, display_name, owner_user_id, tier, tenant_id) \
         VALUES ($1, $2, 'Team', 'sub-1', 'business', $3)",
    )
    .bind(id)
    .bind(slug)
    .bind(tenant)
    .execute(pool)
    .await
    .expect("insert a team");
    TeamId(id)
}

#[tokio::test]
async fn deleting_a_team_revokes_its_edges_and_marks_its_tenant_deleted() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let gone_tenant = "t-5b1f0a52-8f5e-4c1d-9a37-2f3d6f1c0e11";
    let kept_tenant = "t-0c9a7e43-1d2b-4f6a-8e5c-7b4a3d2e1f00";
    let gone = team(&db.pool, gone_tenant, "infra").await;
    let _kept = team(&db.pool, kept_tenant, "ops").await;
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let a = edge_of(gone_tenant);
    let b = edge_of(gone_tenant);
    let other = edge_of(kept_tenant);
    for e in [&a, &b, &other] {
        edges.upsert(e).await.expect("enroll an edge");
    }

    PgTeamRepository::new(db.pool.clone())
        .delete(&gone)
        .await
        .expect("delete the team");

    // The team's edges are revoked, their rows kept and their tokens
    // blacklisted.
    assert!(revoked(&edges, &a.node_id).await);
    assert!(revoked(&edges, &b.node_id).await);
    assert_eq!(
        edge_rows(&db.pool, gone_tenant).await,
        2,
        "the rows are kept"
    );
    assert!(edges
        .list_by_tenant(&TenantId::new(gone_tenant.to_string()).unwrap())
        .await
        .unwrap()
        .is_empty());
    // Another tenant's edge stays enrolled.
    assert!(enrolled(&edges, &other.node_id).await);

    let (status, deleted_at): (String, Option<DateTime<Utc>>) =
        sqlx::query_as("SELECT status, deleted_at FROM tenants WHERE slug = $1")
            .bind(gone_tenant)
            .fetch_one(&db.pool)
            .await
            .expect("the tenant row is kept");
    assert_eq!(status, "deleted");
    assert!(deleted_at.is_some());
    let (kept_status,): (String,) = sqlx::query_as("SELECT status FROM tenants WHERE slug = $1")
        .bind(kept_tenant)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(kept_status, "active");

    db.remove().await;
}

#[tokio::test]
async fn an_enrolment_redeemed_after_its_team_was_deleted_enrols_nothing() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let tenant = "t-9e8d7c6b-5a49-4382-a1b0-c9d8e7f6a5b4";
    let id = team(&db.pool, tenant, "infra").await;
    PgTeamRepository::new(db.pool.clone())
        .delete(&id)
        .await
        .expect("delete the team");

    // The enrolment token was issued to the team before the delete; its
    // redemption reaches the store with the team's tenant.
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let late = edge_of(tenant);
    assert!(
        edges.upsert(&late).await.is_err(),
        "no edge may be enrolled under a deleted tenant"
    );
    assert!(edges.get(&late.node_id).await.unwrap().is_none());

    db.remove().await;
}

/// DEC-97 clause 7 (CLAUSE-1041): deleting a per-user tenant revokes its
/// edges exactly as deleting a team does.
#[tokio::test]
async fn deleting_a_user_tenant_revokes_its_edges() {
    use aegis_orchestrator_core::domain::repository::TenantRepository;
    use aegis_orchestrator_core::domain::tenancy::TenantStatus;

    let Some(db) = TestDb::create().await else {
        return;
    };
    let gone_tenant = "u-d7f8170035d349b6b237c391ccc19035";
    let kept_tenant = "u-0a1b2c3d4e5f40718293a4b5c6d7e8f9";
    for t in [gone_tenant, kept_tenant] {
        sqlx::query(
            "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
             VALUES ($1, 'User', 'zaru-consumer', 'tenant-zaru-consumer')",
        )
        .bind(t)
        .execute(&db.pool)
        .await
        .expect("insert a user tenant");
    }
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let mine = edge_of(gone_tenant);
    let other = edge_of(kept_tenant);
    for e in [&mine, &other] {
        edges.upsert(e).await.expect("enroll an edge");
    }

    PostgresTenantRepository::new(db.pool.clone())
        .update_status(
            &aegis_orchestrator_core::domain::tenant::TenantId::from_string(gone_tenant).unwrap(),
            &TenantStatus::Deleted,
        )
        .await
        .expect("delete the user tenant");

    assert!(
        revoked(&edges, &mine.node_id).await,
        "a deleted user tenant's edge must be revoked"
    );
    assert_eq!(edge_rows(&db.pool, gone_tenant).await, 1, "the row is kept");
    assert!(enrolled(&edges, &other.node_id).await);
    // And nothing enrols under it afterwards.
    assert!(edges.upsert(&edge_of(gone_tenant)).await.is_err());

    db.remove().await;
}

/// DEC-117 clause 4 (CLAUSE-933): revoking an edge marks it Revoked, keeps its
/// row and blacklists every token issued to it; a revoked edge cannot rotate;
/// a later enrolment of the node (a fresh one-use token) lifts both.
#[tokio::test]
async fn revoking_an_edge_marks_it_revoked_and_blacklists_its_tokens() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let tenant = "t-3c2b1a09-8f7e-4d6c-b5a4-938271605f4e";
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let edge = edge_of(tenant);
    let other = edge_of(tenant);
    for e in [&edge, &other] {
        edges.upsert(e).await.expect("enroll an edge");
    }
    let until = Utc::now() + chrono::Duration::hours(1);

    edges.revoke(&edge.node_id, until).await.expect("revoke");

    assert!(revoked(&edges, &edge.node_id).await);
    assert_eq!(edge_rows(&db.pool, tenant).await, 2, "the row is kept");
    let listed = edges
        .list_by_tenant(&TenantId::new(tenant.to_string()).unwrap())
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].node_id, other.node_id);
    assert!(enrolled(&edges, &other.node_id).await);
    assert!(
        edges
            .rotate_key(&edge.node_id, &[8; 32], "a-token", until)
            .await
            .is_err(),
        "a revoked edge cannot rotate its key"
    );

    edges.upsert(&edge).await.expect("enroll the node again");
    assert!(enrolled(&edges, &edge.node_id).await);

    db.remove().await;
}

/// zaru ITEM-907: a machine's record names who had its token issued for as
/// long as it is enrolled by that token: a new key keeps it, a revocation ends
/// it, and the next enrollment replaces it, also by nobody known.
#[tokio::test]
async fn a_machine_names_who_enrolled_it_until_it_is_revoked_or_enrolled_again() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let edge = edge_of("t-2f1e0d9c-8b7a-4655-9443-3221100ffeed");
    let by = |caller: &str| TokenIssuedBy {
        caller: caller.to_string(),
        door: "seal_session".to_string(),
    };
    let (first, second) = (by("person-1"), by("person-2"));
    let until = Utc::now() + chrono::Duration::hours(1);

    assert_eq!(edges.enrolled_by(&edge.node_id).await.unwrap(), None);
    edges
        .enroll(&edge, Some(&first), false)
        .await
        .expect("enroll");
    edges
        .rotate_key(&edge.node_id, &[8; 32], "a-token", until)
        .await
        .expect("rotate");
    edges
        .update_display_name(&edge.node_id, "person-2")
        .await
        .expect("rename");
    assert_eq!(
        edges.enrolled_by(&edge.node_id).await.unwrap(),
        Some(first)
    );

    edges.revoke(&edge.node_id, until).await.expect("revoke");
    assert_eq!(edges.enrolled_by(&edge.node_id).await.unwrap(), None);

    edges
        .enroll(&edge, Some(&second), false)
        .await
        .expect("enroll");
    assert_eq!(
        edges.enrolled_by(&edge.node_id).await.unwrap(),
        Some(second)
    );
    edges.enroll(&edge, None, false).await.expect("enroll");
    assert_eq!(edges.enrolled_by(&edge.node_id).await.unwrap(), None);

    db.remove().await;
}

/// DEC-117 clause 10: a machine runs builds for as long as it is enrolled by a
/// token made for that. What the host reports and a new key change nothing; a
/// revocation ends it, and so does an enrollment by a token without it.
#[tokio::test]
async fn a_machine_runs_builds_while_it_is_enrolled_by_a_token_made_for_it() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let mut edge = edge_of("t-6c5d4e3f-2a1b-4c0d-9e8f-7a6b5c4d3e2f");
    edge.capabilities.tags = vec!["linux".into()];
    let until = Utc::now() + chrono::Duration::hours(1);

    assert!(!edges.runs_builds(&edge.node_id).await.unwrap());
    edges.enroll(&edge, None, false).await.expect("enroll");
    let mut reported = edge.capabilities.clone();
    reported.local_tools = vec!["runner".into()];
    edges
        .update_capabilities(&edge.node_id, &reported)
        .await
        .expect("the host's report");
    assert!(
        !edges.runs_builds(&edge.node_id).await.unwrap(),
        "a host does not register itself for builds"
    );

    edges.enroll(&edge, None, true).await.expect("enroll");
    edges
        .rotate_key(&edge.node_id, &[8; 32], "a-token", until)
        .await
        .expect("rotate");
    assert!(edges.runs_builds(&edge.node_id).await.unwrap());
    let retagged = edges.update_tags(&edge.node_id, &["release".into()]).await;
    assert!(retagged.is_err(), "its labels are its enrollment's");
    let stored = edges.get(&edge.node_id).await.unwrap().unwrap();
    assert_eq!(stored.capabilities.tags, ["linux"]);

    edges.revoke(&edge.node_id, until).await.expect("revoke");
    assert!(!edges.runs_builds(&edge.node_id).await.unwrap());
    let kept: bool = sqlx::query_scalar("SELECT runs_builds FROM edge_daemons WHERE node_id = $1")
        .bind(edge.node_id.0)
        .fetch_one(&db.pool)
        .await
        .expect("the revoked row");
    assert!(!kept, "a revocation ends it in the row too");

    edges.enroll(&edge, None, true).await.expect("enroll");
    assert!(edges.runs_builds(&edge.node_id).await.unwrap());
    edges.enroll(&edge, None, false).await.expect("enroll");
    assert!(!edges.runs_builds(&edge.node_id).await.unwrap());

    db.remove().await;
}

/// DEC-117 clause 6 (CLAUSE-935): a rotation replaces the key and blacklists
/// the token it was presented with until that token expires, and no other.
#[tokio::test]
async fn rotating_a_key_blacklists_the_presented_token_only() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let edge = edge_of("t-7a6b5c4d-3e2f-4a1b-9c8d-7e6f5a4b3c2d");
    edges.upsert(&edge).await.expect("enroll an edge");

    edges
        .rotate_key(
            &edge.node_id,
            &[9; 32],
            "old-token",
            Utc::now() + chrono::Duration::hours(1),
        )
        .await
        .expect("rotate");

    let stored = edges.get(&edge.node_id).await.unwrap().unwrap();
    assert_eq!(stored.public_key, vec![9u8; 32]);
    assert!(edges
        .is_token_blacklisted(&edge.node_id, "old-token")
        .await
        .unwrap());
    assert!(!edges
        .is_token_blacklisted(&edge.node_id, "new-token")
        .await
        .unwrap());
    assert_eq!(
        edges.edge_status(&edge.node_id).await.unwrap(),
        Some(EdgeStatus::Enrolled)
    );
    // An entry past its token's expiry refuses nothing.
    edges
        .rotate_key(
            &edge.node_id,
            &[9; 32],
            "expired-token",
            Utc::now() - chrono::Duration::seconds(1),
        )
        .await
        .expect("rotate");
    assert!(!edges
        .is_token_blacklisted(&edge.node_id, "expired-token")
        .await
        .unwrap());

    db.remove().await;
}

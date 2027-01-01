// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! An update of one row says so when that row is not there, against a real
//! PostgreSQL with the migrations this binary ships: the scope of an agent or
//! a workflow, an edge's name, tags and capabilities, and a subscription's
//! seat count, which is stored by its tenant.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; each test makes its own database there
//! and drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.

use aegis_orchestrator::daemon::migrations::apply_migrations;
use aegis_orchestrator_core::domain::agent::{AgentId, AgentScope};
use aegis_orchestrator_core::domain::billing::{SubscriptionStatus, TenantSubscription};
use aegis_orchestrator_core::domain::cluster::NodePeerStatus;
use aegis_orchestrator_core::domain::edge::{
    EdgeCapabilities, EdgeConnectionState, EdgeDaemon, EdgeDaemonRepository,
};
use aegis_orchestrator_core::domain::repository::{
    AgentRepository, RepositoryError, WorkflowRepository,
};
use aegis_orchestrator_core::domain::shared_kernel::NodeId;
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{WorkflowId, WorkflowScope};
use aegis_orchestrator_core::infrastructure::edge::PgEdgeDaemonRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_agent::PostgresAgentRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_billing::{
    BillingRepository, PostgresBillingRepository,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow::PostgresWorkflowRepository;
use chrono::Utc;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};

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

struct Db {
    server: PgPool,
    name: String,
    pool: PgPool,
}

impl Db {
    async fn new() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_row_updates_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let options = url
            .parse::<PgConnectOptions>()
            .expect("the URL parses")
            .database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .expect("connect to the test database");
        apply_migrations(&pool).await.expect("migrations apply");
        Some(Self { server, name, pool })
    }

    async fn drop(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }
}

async fn insert_tenant(pool: &PgPool, tenant: &TenantId) {
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, $1, 'zaru-consumer', $1) ON CONFLICT DO NOTHING",
    )
    .bind(tenant.as_str())
    .execute(pool)
    .await
    .expect("insert the tenant");
}

fn tenant(person: &str) -> TenantId {
    TenantId::for_consumer_user(person).expect("per-user tenant id")
}

#[tokio::test]
async fn a_scope_change_of_a_row_that_is_gone_is_not_found() {
    let Some(db) = Db::new().await else {
        return;
    };
    let agents = PostgresAgentRepository::new(db.pool.clone());
    let workflows = PostgresWorkflowRepository::new_with_pool(db.pool.clone());

    let agent = agents
        .update_scope(AgentId::new(), AgentScope::Global, &TenantId::system())
        .await;
    assert!(
        matches!(agent, Err(RepositoryError::NotFound(_))),
        "{agent:?}"
    );
    let workflow = workflows
        .update_scope(
            WorkflowId::new(),
            WorkflowScope::Global,
            &TenantId::system(),
        )
        .await;
    assert!(
        matches!(workflow, Err(RepositoryError::NotFound(_))),
        "{workflow:?}"
    );
    db.drop().await;
}

#[tokio::test]
async fn an_update_of_an_edge_that_is_not_enrolled_fails() {
    let Some(db) = Db::new().await else {
        return;
    };
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let alice = tenant("alice");
    insert_tenant(&db.pool, &alice).await;
    let enrolled = NodeId::new();
    edges
        .upsert(&EdgeDaemon {
            node_id: enrolled,
            tenant_id: alice,
            public_key: vec![7; 32],
            capabilities: EdgeCapabilities::default(),
            status: NodePeerStatus::Active,
            connection: EdgeConnectionState::Disconnected { since: Utc::now() },
            last_heartbeat_at: None,
            enrolled_at: Utc::now(),
            display_name: "before".into(),
        })
        .await
        .expect("enrol the edge");
    let tags = ["gpu".to_string()];
    let capabilities = EdgeCapabilities {
        os: "linux".into(),
        ..EdgeCapabilities::default()
    };

    edges.update_display_name(&enrolled, "after").await.unwrap();
    edges.update_tags(&enrolled, &tags).await.unwrap();
    edges
        .update_capabilities(&enrolled, &capabilities)
        .await
        .unwrap();
    let stored = edges.get(&enrolled).await.unwrap().expect("the edge");
    assert_eq!(stored.display_name, "after");
    assert_eq!(stored.capabilities.tags, tags);
    assert_eq!(stored.capabilities.os, "linux");

    let unknown = NodeId::new();
    assert!(edges.update_display_name(&unknown, "after").await.is_err());
    assert!(edges.update_tags(&unknown, &tags).await.is_err());
    assert!(edges
        .update_capabilities(&unknown, &capabilities)
        .await
        .is_err());
    db.drop().await;
}

/// The seat count is stored on the tenant's own row, whatever customer id
/// that row holds, and on no other.
#[tokio::test]
async fn a_seat_count_is_stored_by_tenant() {
    let Some(db) = Db::new().await else {
        return;
    };
    let billing = PostgresBillingRepository::new(db.pool.clone());
    let (alice, bob) = (tenant("alice"), tenant("bob"));
    for (person, customer) in [(&alice, "cus_a"), (&bob, "cus_b")] {
        insert_tenant(&db.pool, person).await;
        billing
            .upsert_subscription(&TenantSubscription {
                tenant_id: person.clone(),
                stripe_customer_id: customer.to_string(),
                stripe_subscription_id: Some(format!("sub_{customer}")),
                tier: TenantTier::Business,
                status: SubscriptionStatus::Active,
                current_period_end: None,
                cancel_at_period_end: false,
                created_at: Utc::now(),
                updated_at: Utc::now(),
                seat_count: 1,
                user_sub: None,
            })
            .await
            .expect("store the subscription");
    }

    billing.update_seat_count(&alice, 4).await.unwrap();
    for (person, seats) in [(&alice, 4), (&bob, 1)] {
        let stored = billing.get_subscription(person).await.unwrap();
        assert_eq!(stored.expect("the subscription").seat_count, seats);
    }

    let missing = billing.update_seat_count(&tenant("carol"), 4).await;
    assert!(
        matches!(missing, Err(RepositoryError::NotFound(_))),
        "{missing:?}"
    );
    db.drop().await;
}

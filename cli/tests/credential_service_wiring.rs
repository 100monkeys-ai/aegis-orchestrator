// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The credential service as the daemon builds it
//! (`daemon_credential_service`), against a real PostgreSQL with the
//! migrations this binary ships (aegis-architecture ITEM-461).
//!
//! An own MCP server shared with a team's whole tenant (ADR-158 R14) is
//! stored and changed by an owner or admin of that team and by nobody else.
//! Every active member of the team uses it on a call, and nobody outside the
//! team does. The stores are the ones the daemon gives the service, so a
//! store it is not given shows here as a refusal.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; each test makes its own database there
//! and drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.

use std::sync::Arc;

use aegis_orchestrator::daemon::migrations::apply_migrations;
use aegis_orchestrator::daemon::server::daemon_credential_service;
use aegis_orchestrator_core::application::credential_service::{
    CredentialActor, CredentialManagementService, OAuthProviderRegistry,
    StandardCredentialManagementService, StoreOwnMcpServer, ToolCredentialSource,
};
use aegis_orchestrator_core::domain::credential::CredentialScope;
use aegis_orchestrator_core::domain::own_mcp::{
    OwnMcpListFailure, OwnMcpListRequest, OwnMcpListing, OwnMcpRefusal, OwnMcpTool,
};
use aegis_orchestrator_core::domain::secrets::SensitiveString;
use aegis_orchestrator_core::domain::team::{
    Membership, MembershipRepository, MembershipRole, Team, TeamRepository,
};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::{
    PgMembershipRepository, PgTeamRepository,
};
use aegis_orchestrator_core::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};

/// The owner of the team.
const OWNER: &str = "5b0e7c11-93a4-4d27-8f60-1c2d3e4f5a6b";
/// An admin of the team, who is not its owner.
const ADMIN: &str = "8d1f2a3b-4c5d-4e6f-9a7b-0c1d2e3f4a5b";
/// A member of the team with no part in managing it.
const MEMBER: &str = "2c4e6a80-b1d3-4f57-8a9c-e0f1a2b3c4d5";
/// A person who belongs to no team.
const OUTSIDER: &str = "f1e2d3c4-b5a6-4978-8695-a4b3c2d1e0f9";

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
        let name = format!("aegis_credentials_{}", uuid::Uuid::new_v4().simple());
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

/// The gateway's listing of a server's tools: two tools, whatever is asked.
struct Listing;

#[async_trait::async_trait]
impl OwnMcpListing for Listing {
    async fn list_own_server(
        &self,
        _: &OwnMcpListRequest,
    ) -> Result<Vec<OwnMcpTool>, OwnMcpListFailure> {
        Ok((0..2)
            .map(|n| OwnMcpTool {
                name: format!("notes.tool-{n}"),
                description: format!("Tool {n}"),
            })
            .collect())
    }
}

/// The credential service as the daemon builds it over `pool`, and one team
/// stored there: `OWNER` its owner, `ADMIN` an admin, `MEMBER` a member.
struct Daemon {
    service: StandardCredentialManagementService,
    /// Holds the listing the service keeps only weakly.
    _listing: Arc<dyn OwnMcpListing>,
    team: Team,
}

async fn daemon(pool: &PgPool) -> Daemon {
    let team = Team::provision("Platform".into(), OWNER.into(), TenantTier::Business)
        .expect("a team");
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, 'Team', 'zaru-consumer', 'tenant-zaru-consumer')",
    )
    .bind(team.tenant_id.as_str())
    .execute(pool)
    .await
    .expect("insert the team's tenant");
    PgTeamRepository::new(pool.clone())
        .save(&team)
        .await
        .expect("save the team");
    let memberships = PgMembershipRepository::new(pool.clone());
    for (sub, role) in [
        (OWNER, MembershipRole::Owner),
        (ADMIN, MembershipRole::Admin),
        (MEMBER, MembershipRole::Member),
    ] {
        memberships
            .save(&Membership::new_active(team.id, sub.into(), role))
            .await
            .expect("save the membership");
    }

    let bus = Arc::new(EventBus::new(64));
    let secrets = Arc::new(SecretsManager::from_store(
        Arc::new(TestSecretStore::new()),
        bus.clone(),
    ));
    let service = daemon_credential_service(
        pool,
        secrets,
        bus,
        Arc::new(OAuthProviderRegistry::new()),
        "https://apps.example.com/token".to_string(),
    );
    let listing: Arc<dyn OwnMcpListing> = Arc::new(Listing);
    assert!(service.set_own_mcp_listing(Arc::downgrade(&listing)));
    Daemon {
        service,
        _listing: listing,
        team,
    }
}

/// `by` adds the server `notes`, shared with the whole tenant of `team`.
fn shared_with_the_tenant(by: &str, team: &Team) -> StoreOwnMcpServer {
    StoreOwnMcpServer {
        owner_user_id: by.to_string(),
        tenant_id: team.tenant_id.clone(),
        name: "notes".to_string(),
        label: "Notes".to_string(),
        url: "https://mcp.example.com/mcp".to_string(),
        scope: CredentialScope::Tenant,
        token: Some(SensitiveString::new("sekret")),
        template: None,
        secret: None,
    }
}

#[tokio::test]
async fn a_server_for_a_teams_tenant_is_stored_by_its_owner_and_used_by_its_members_only() {
    let Some(db) = Db::new().await else { return };
    let daemon = daemon(&db.pool).await;
    let team = &daemon.team;

    for who in [MEMBER, OUTSIDER] {
        let refused = daemon
            .service
            .store_own_mcp_server(shared_with_the_tenant(who, team))
            .await
            .expect_err("only an owner or admin of the team stores a server for its tenant");
        assert!(
            matches!(refused, OwnMcpRefusal::Forbidden),
            "{who}: {refused:?}"
        );
    }

    let stored = daemon
        .service
        .store_own_mcp_server(shared_with_the_tenant(OWNER, team))
        .await
        .expect("the owner of the team stores a server for its tenant");
    assert!(matches!(stored.scope, CredentialScope::Tenant));
    assert_eq!(stored.tenant_id.as_str(), team.tenant_id.as_str());
    let server = stored.provider.as_str().to_string();

    for member in [OWNER, ADMIN, MEMBER] {
        let handed = daemon
            .service
            .own_mcp_handover(&team.tenant_id, member, &server, None)
            .await
            .expect("the lookup answers");
        assert!(
            handed.is_some_and(|handed| handed.binding_id == stored.id),
            "{member} is a member of the team and was not handed its server"
        );
    }

    let own = TenantId::for_consumer_user(OUTSIDER).expect("a person's own tenant");
    for acting_in in [&team.tenant_id, &own] {
        let handed = daemon
            .service
            .own_mcp_handover(acting_in, OUTSIDER, &server, None)
            .await
            .expect("the lookup answers");
        assert!(
            handed.is_none(),
            "a person outside the team was handed its server, acting in {acting_in}"
        );
    }
    db.drop().await;
}

#[tokio::test]
async fn a_server_for_a_teams_tenant_is_changed_by_another_admin_and_not_by_a_member() {
    let Some(db) = Db::new().await else { return };
    let daemon = daemon(&db.pool).await;
    let team = &daemon.team;
    let stored = daemon
        .service
        .store_own_mcp_server(shared_with_the_tenant(OWNER, team))
        .await
        .expect("the owner of the team stores a server for its tenant");
    let acting = |sub: &str| CredentialActor::User {
        user_id: sub.to_string(),
        tenant_id: team.tenant_id.clone(),
    };

    daemon
        .service
        .rotate_credential(&acting(MEMBER), &stored.id, SensitiveString::new("other"))
        .await
        .expect_err("a plain member replaces no secret of the tenant's server");
    daemon
        .service
        .rotate_credential(&acting(ADMIN), &stored.id, SensitiveString::new("fresh"))
        .await
        .expect("another admin of the team replaces the secret of the tenant's server");

    let handed = daemon
        .service
        .own_mcp_handover(&team.tenant_id, MEMBER, stored.provider.as_str(), None)
        .await
        .expect("the lookup answers")
        .expect("a member of the team is handed its server");
    assert_eq!(
        handed.headers,
        vec![("Authorization".to_string(), "Bearer fresh".to_string())]
    );
    db.drop().await;
}

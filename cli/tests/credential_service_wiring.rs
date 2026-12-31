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
//! A scope holds one own server of a name (ADR-137, Update of 2026-12-05,
//! N3), also when two are added, or one is added and one renamed, together.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; each test makes its own database there
//! and drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use aegis_orchestrator::daemon::migrations::apply_migrations;
use aegis_orchestrator::daemon::server::daemon_credential_service;
use aegis_orchestrator_core::application::credential_service::{
    CredentialActor, CredentialManagementService, OAuthProviderRegistry,
    StandardCredentialManagementService, StoreOwnMcpServer, ToolCredentialSource,
    UpdateOwnMcpServer,
};
use aegis_orchestrator_core::application::vault_delete_outbox::VaultDeleteDrain;
use aegis_orchestrator_core::domain::credential::{CredentialScope, UserCredentialBinding};
use aegis_orchestrator_core::domain::own_mcp::{
    duplicate_name_refusal, OwnMcpListFailure, OwnMcpListRequest, OwnMcpListing, OwnMcpRefusal,
    OwnMcpTool,
};
use aegis_orchestrator_core::domain::secrets::{SecretStore, SensitiveString};
use aegis_orchestrator_core::domain::team::{
    Membership, MembershipRepository, MembershipRole, Team, TeamRepository,
};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::postgres_vault_delete_queue::PgVaultDeleteQueue;
use aegis_orchestrator_core::infrastructure::repositories::{
    PgMembershipRepository, PgTeamRepository,
};
use aegis_orchestrator_core::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use tokio::sync::Barrier;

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
#[derive(Default)]
struct Listing {
    /// Set, a listing waits here for the others: each request has then passed
    /// what is asked before the listing, and none has stored anything.
    together: Mutex<Option<Arc<Barrier>>>,
}

#[async_trait::async_trait]
impl OwnMcpListing for Listing {
    async fn list_own_server(
        &self,
        _: &OwnMcpListRequest,
    ) -> Result<Vec<OwnMcpTool>, OwnMcpListFailure> {
        let together = self.together.lock().unwrap().clone();
        if let Some(together) = together {
            together.wait().await;
        }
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
    listing: Arc<Listing>,
    vault: Arc<TestSecretStore>,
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
    let vault = Arc::new(TestSecretStore::new());
    let secrets = Arc::new(SecretsManager::from_store(vault.clone(), bus.clone()));
    let service = daemon_credential_service(
        pool,
        secrets,
        bus,
        Arc::new(OAuthProviderRegistry::new()),
        "https://apps.example.com/token".to_string(),
    );
    let listing = Arc::new(Listing::default());
    let listing_dyn: Arc<dyn OwnMcpListing> = listing.clone();
    assert!(service.set_own_mcp_listing(Arc::downgrade(&listing_dyn)));
    Daemon {
        service,
        listing,
        vault,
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

/// The one that was stored and the refusal of the other, of two requests that
/// both passed the first look at the name before either stored anything.
async fn one_stored_one_refused(
    daemon: &Daemon,
    one: impl std::future::Future<Output = Result<UserCredentialBinding, OwnMcpRefusal>>,
    other: impl std::future::Future<Output = Result<UserCredentialBinding, OwnMcpRefusal>>,
) -> (UserCredentialBinding, OwnMcpRefusal) {
    *daemon.listing.together.lock().unwrap() = Some(Arc::new(Barrier::new(2)));
    let answers = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(one, other)
    })
    .await
    .expect("both requests are answered");
    match answers {
        (Ok(stored), Err(refused)) | (Err(refused), Ok(stored)) => (stored, refused),
        (Ok(_), Ok(_)) => panic!("two servers of one name were stored in one scope"),
        (Err(one), Err(other)) => panic!("neither was stored: {one:?}, {other:?}"),
    }
}

/// How many active servers are stored under `provider`.
async fn servers_named(pool: &PgPool, provider: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM credential_bindings WHERE provider = $1 AND status = 'active'",
    )
    .bind(provider)
    .fetch_one(pool)
    .await
    .expect("count the servers")
}

#[tokio::test]
async fn of_two_servers_added_together_under_one_name_one_is_stored_with_its_secret() {
    let Some(db) = Db::new().await else { return };
    let daemon = daemon(&db.pool).await;
    let add = |by: &str, label: &str| {
        daemon.service.store_own_mcp_server(StoreOwnMcpServer {
            label: label.to_string(),
            ..shared_with_the_tenant(by, &daemon.team)
        })
    };

    let (stored, refused) =
        one_stored_one_refused(&daemon, add(OWNER, "First"), add(ADMIN, "Second")).await;

    assert_eq!(
        refused,
        OwnMcpRefusal::Unprocessable(duplicate_name_refusal("notes", &stored.metadata.label))
    );
    assert_eq!(servers_named(&db.pool, stored.provider.as_str()).await, 1);

    // The refused one's secret was written before its row was refused.
    let owed: Vec<(String, String)> =
        sqlx::query_as("SELECT mount, path FROM pending_vault_deletes")
            .fetch_all(&db.pool)
            .await
            .expect("read the deletes that are owed");
    assert_eq!(owed.len(), 1, "the refused server's secret is owed a delete");
    let (mount, path) = &owed[0];
    assert_ne!(path, stored.secret_path.path());
    assert!(daemon.vault.read(mount, path).await.is_ok());
    VaultDeleteDrain::new(
        daemon.vault.clone(),
        Arc::new(PgVaultDeleteQueue::new(db.pool.clone())),
        "node-a",
    )
    .drain_once(chrono::Utc::now() + chrono::Duration::seconds(5))
    .await
    .expect("the drain runs");
    assert!(daemon.vault.read(mount, path).await.is_err());
    let kept = &stored.secret_path;
    assert!(daemon
        .vault
        .read(&kept.effective_mount(), kept.path())
        .await
        .is_ok());
    db.drop().await;
}

#[tokio::test]
async fn of_a_server_added_and_one_renamed_together_to_one_name_one_gets_it() {
    let Some(db) = Db::new().await else { return };
    let daemon = daemon(&db.pool).await;
    let drafts = daemon
        .service
        .store_own_mcp_server(StoreOwnMcpServer {
            name: "drafts".to_string(),
            label: "Drafts".to_string(),
            ..shared_with_the_tenant(OWNER, &daemon.team)
        })
        .await
        .expect("the server to rename is stored");
    let owner = CredentialActor::User {
        user_id: OWNER.to_string(),
        tenant_id: daemon.team.tenant_id.clone(),
    };

    let (stored, refused) = one_stored_one_refused(
        &daemon,
        daemon
            .service
            .store_own_mcp_server(shared_with_the_tenant(ADMIN, &daemon.team)),
        daemon.service.update_own_mcp_server(
            &owner,
            &drafts.id,
            UpdateOwnMcpServer {
                name: Some("notes".to_string()),
                ..UpdateOwnMcpServer::default()
            },
        ),
    )
    .await;

    assert_eq!(
        refused,
        OwnMcpRefusal::Unprocessable(duplicate_name_refusal("notes", &stored.metadata.label))
    );
    assert_eq!(servers_named(&db.pool, stored.provider.as_str()).await, 1);
    db.drop().await;
}

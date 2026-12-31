// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A person's, a team's, and a tenant's own MCP server (AEGIS ADR-137 R1–R2,
//! R7–R8 and ADR-158 R14–R15): what is stored, who may store it, and that
//! another person does not receive the binding or its secret.

use aegis_orchestrator_core::application::credential_service::{
    CredentialActor, CredentialManagementService, OAuthProviderRegistry,
    StandardCredentialManagementService, StoreOwnMcpServer, ToolCredentialSource,
    UpdateOwnMcpServer,
};
use aegis_orchestrator_core::domain::credential::{
    CredentialBindingId, CredentialBindingRepository, CredentialGrant, CredentialProvider,
    CredentialScope, OAuthPendingState, UserCredentialBinding,
};
use aegis_orchestrator_core::domain::own_mcp::{
    duplicate_name_refusal, own_family, short_id, short_id_clash_refusal, CredentialTemplate,
    OwnMcpListFailure, OwnMcpListRequest, OwnMcpListing, OwnMcpRefusal, OwnMcpTool, EMPTY_TOKEN,
    FORBIDDEN, URL_REFUSAL,
};
use aegis_orchestrator_core::domain::repository::RepositoryError;
use aegis_orchestrator_core::domain::secrets::{AccessContext, SensitiveString};
use aegis_orchestrator_core::domain::team::{
    Membership, MembershipRepository, MembershipRole, MembershipStatus, Team, TeamId,
    TeamRepository, TeamSlug, TeamStatus,
};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
use async_trait::async_trait;
use chrono::Utc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::RwLock;

const ALICE: &str = "own-mcp-alice";
const BOB: &str = "own-mcp-bob";
const URL: &str = "https://mcp.example.com/mcp";

struct Bindings(RwLock<Vec<UserCredentialBinding>>);

#[async_trait]
impl CredentialBindingRepository for Bindings {
    async fn save(&self, binding: &UserCredentialBinding) -> anyhow::Result<()> {
        let mut rows = self.0.write().await;
        if let Some(have) = rows.iter_mut().find(|have| have.id == binding.id) {
            *have = binding.clone();
        } else {
            rows.push(binding.clone());
        }
        Ok(())
    }
    async fn find_by_id(
        &self,
        id: &CredentialBindingId,
    ) -> anyhow::Result<Option<UserCredentialBinding>> {
        Ok(self.0.read().await.iter().find(|b| &b.id == id).cloned())
    }
    async fn find_by_owner(
        &self,
        tenant_id: &TenantId,
        owner_user_id: &str,
    ) -> anyhow::Result<Vec<UserCredentialBinding>> {
        Ok(self
            .0
            .read()
            .await
            .iter()
            .filter(|b| &b.tenant_id == tenant_id && b.owner_user_id == owner_user_id)
            .cloned()
            .collect())
    }
    async fn find_by_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> anyhow::Result<Vec<UserCredentialBinding>> {
        Ok(self
            .0
            .read()
            .await
            .iter()
            .filter(|b| &b.tenant_id == tenant_id)
            .cloned()
            .collect())
    }
    async fn find_by_provider_suffix(
        &self,
        suffix: &str,
    ) -> anyhow::Result<Vec<UserCredentialBinding>> {
        Ok(self
            .0
            .read()
            .await
            .iter()
            .filter(|b| b.provider.as_str().ends_with(suffix))
            .cloned()
            .collect())
    }
    async fn find_active_grants_for_target(
        &self,
        _: &TenantId,
        _: &str,
        _: &CredentialProvider,
        _: &aegis_orchestrator_core::domain::credential::GrantTarget,
    ) -> anyhow::Result<Vec<CredentialGrant>> {
        Ok(Vec::new())
    }
    async fn delete(&self, id: &CredentialBindingId) -> anyhow::Result<()> {
        self.0.write().await.retain(|b| &b.id != id);
        Ok(())
    }
    async fn save_oauth_state(
        &self,
        _: &str,
        _: &CredentialBindingId,
        _: &str,
        _: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn find_oauth_state(&self, _: &str) -> anyhow::Result<Option<OAuthPendingState>> {
        Ok(None)
    }
    async fn delete_oauth_state(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn delete_expired_oauth_states(&self, _: chrono::DateTime<Utc>) -> anyhow::Result<u64> {
        Ok(0)
    }
}

struct Listing {
    calls: AtomicUsize,
    answer: Mutex<Result<Vec<OwnMcpTool>, OwnMcpListFailure>>,
    /// The headers of every listing, in order.
    seen: Mutex<Vec<Vec<(String, String)>>>,
}

fn tools(count: u32) -> Vec<OwnMcpTool> {
    (0..count)
        .map(|n| OwnMcpTool {
            name: format!("acme.tool-{n}"),
            description: format!("Tool {n}"),
        })
        .collect()
}

impl Listing {
    fn ok(count: u32) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            answer: Mutex::new(Ok(tools(count))),
            seen: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl OwnMcpListing for Listing {
    async fn list_own_server(
        &self,
        request: &OwnMcpListRequest,
    ) -> Result<Vec<OwnMcpTool>, OwnMcpListFailure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen
            .lock()
            .expect("seen")
            .push(request.headers.clone());
        assert!(
            request
                .headers
                .iter()
                .all(|(_, value)| !value.contains("\"token\"")),
            "the listing was handed the secret JSON"
        );
        self.answer.lock().expect("listing").clone()
    }
}

struct Members {
    rows: Vec<Membership>,
}

#[async_trait]
impl MembershipRepository for Members {
    async fn save(&self, _: &Membership) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn find_by_team(&self, team_id: &TeamId) -> Result<Vec<Membership>, RepositoryError> {
        Ok(self
            .rows
            .iter()
            .filter(|row| &row.team_id == team_id)
            .cloned()
            .collect())
    }
    async fn find_by_user(&self, user_id: &str) -> Result<Vec<Membership>, RepositoryError> {
        Ok(self
            .rows
            .iter()
            .filter(|row| row.user_id == user_id)
            .cloned()
            .collect())
    }
    async fn find_active_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<Membership>, RepositoryError> {
        self.find_by_user(user_id).await
    }
    async fn find_active_team_tenants_for_user(
        &self,
        _: &str,
    ) -> Result<Vec<String>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn is_active_member(
        &self,
        user_id: &str,
        team_id: &TeamId,
    ) -> Result<bool, RepositoryError> {
        Ok(self.rows.iter().any(|row| {
            &row.team_id == team_id
                && row.user_id == user_id
                && row.status == MembershipStatus::Active
        }))
    }
    async fn count_active(&self, _: &TeamId) -> Result<u32, RepositoryError> {
        Ok(0)
    }
    async fn revoke(&self, _: &TeamId, _: &str) -> Result<(), RepositoryError> {
        Ok(())
    }
}

struct Teams(Option<Team>);

#[async_trait]
impl TeamRepository for Teams {
    async fn save(&self, _: &Team) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn find_by_id(&self, _: &TeamId) -> Result<Option<Team>, RepositoryError> {
        Ok(None)
    }
    async fn find_by_slug(&self, _: &TeamSlug) -> Result<Option<Team>, RepositoryError> {
        Ok(None)
    }
    async fn find_by_owner(&self, _: &str) -> Result<Vec<Team>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn find_by_tenant_id(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Option<Team>, RepositoryError> {
        Ok(self.0.clone().filter(|team| &team.tenant_id == tenant_id))
    }
    async fn delete(&self, _: &TeamId) -> Result<(), RepositoryError> {
        Ok(())
    }
}

struct Vault {
    service: StandardCredentialManagementService,
    bindings: Arc<Bindings>,
    secrets: Arc<SecretsManager>,
    listing: Arc<Listing>,
}

fn vault() -> Vault {
    let bindings = Arc::new(Bindings(RwLock::new(Vec::new())));
    let event_bus = Arc::new(EventBus::new(64));
    let secrets = Arc::new(SecretsManager::from_store(
        Arc::new(TestSecretStore::default()),
        event_bus.clone(),
    ));
    let listing = Arc::new(Listing::ok(2));
    let listing_dyn: Arc<dyn OwnMcpListing> = listing.clone();
    let service = StandardCredentialManagementService::new(
        bindings.clone(),
        secrets.clone(),
        event_bus,
        Arc::new(OAuthProviderRegistry::new()),
    );
    assert!(service.set_own_mcp_listing(Arc::downgrade(&listing_dyn)));
    Vault {
        service,
        bindings,
        secrets,
        listing,
    }
}

fn tenant_of(sub: &str) -> TenantId {
    TenantId::for_consumer_user(sub).expect("a person's tenant")
}

/// The family `name` takes in the scope owned by `owner_id` (ADR-137
/// Update 2026-12-05 N1).
fn family(owner_id: &str, name: &str) -> String {
    own_family(name, &short_id(owner_id))
}

fn personal(owner: &str, name: &str, token: Option<&str>) -> StoreOwnMcpServer {
    StoreOwnMcpServer {
        owner_user_id: owner.to_string(),
        tenant_id: tenant_of(owner),
        name: name.to_string(),
        label: "Notes".to_string(),
        url: URL.to_string(),
        scope: CredentialScope::Personal,
        token: token.map(SensitiveString::new),
        template: None,
        secret: None,
    }
}

async fn stored_value(vault: &Vault, id: CredentialBindingId) -> String {
    let binding = vault
        .bindings
        .find_by_id(&id)
        .await
        .unwrap()
        .expect("the binding was stored");
    let fields = vault
        .secrets
        .read_secret(
            &binding.secret_path.effective_mount(),
            binding.secret_path.path(),
            &AccessContext::system("own-mcp-test"),
        )
        .await
        .expect("the secret reads");
    fields
        .get("value")
        .expect("OpenBao field value")
        .expose()
        .to_string()
}

#[tokio::test]
async fn a_personal_server_is_stored_for_its_owner_and_hidden_from_another_person() {
    let vault = vault();
    let binding = vault
        .service
        .store_own_mcp_server(personal(ALICE, "acme", Some("sekret")))
        .await
        .expect("stored");
    assert_eq!(binding.metadata.service_url.as_deref(), Some(URL));
    let reach = binding.metadata.reach.expect("reach");
    assert_eq!(
        reach.kind,
        aegis_orchestrator_core::domain::credential::ReachKind::Server
    );
    assert_eq!(reach.host.as_deref(), Some("mcp.example.com"));
    assert_eq!(reach.tool_count, Some(2));
    assert!(binding.metadata.credential_template.is_none());
    assert_eq!(stored_value(&vault, binding.id).await, "sekret");

    let alice = tenant_of(ALICE);
    let handover = vault
        .service
        .own_mcp_handover(&alice, ALICE, &family(ALICE, "acme"), None)
        .await
        .unwrap()
        .expect("the owner may call it");
    assert_eq!(
        handover.headers,
        vec![("Authorization".to_string(), "Bearer sekret".to_string())]
    );
    assert!(handover
        .headers
        .iter()
        .all(|(_, value)| value != "sekret" || value.starts_with("Bearer ")));

    let bob = tenant_of(BOB);
    assert!(vault
        .service
        .own_mcp_handover(&bob, BOB, &family(ALICE, "acme"), None)
        .await
        .unwrap()
        .is_none());
    assert!(vault
        .bindings
        .find_by_owner(&bob, BOB)
        .await
        .unwrap()
        .is_empty());
    let hidden = vault
        .service
        .get_binding(
            &CredentialActor::User {
                user_id: BOB.to_string(),
                tenant_id: bob,
            },
            &binding.id,
        )
        .await
        .expect("the lookup answers");
    assert!(hidden.is_none(), "another person received the binding");
}

#[tokio::test]
async fn an_empty_token_a_non_https_address_and_a_reserved_name_store_nothing() {
    let vault = vault();
    for (cmd, sentence) in [
        (personal(ALICE, "acme", Some("")), EMPTY_TOKEN.to_string()),
        (personal(ALICE, "acme", None), EMPTY_TOKEN.to_string()),
        (
            StoreOwnMcpServer {
                url: "http://mcp.example.com/mcp".to_string(),
                ..personal(ALICE, "acme", Some("sekret"))
            },
            URL_REFUSAL.to_string(),
        ),
        (
            StoreOwnMcpServer {
                url: "https://mcp.example.com:8443/mcp".to_string(),
                ..personal(ALICE, "acme", Some("sekret"))
            },
            URL_REFUSAL.to_string(),
        ),
        (
            personal(ALICE, "aegis", Some("sekret")),
            aegis_orchestrator_core::domain::own_mcp::reserved_refusal("aegis"),
        ),
    ] {
        let err = vault
            .service
            .store_own_mcp_server(cmd)
            .await
            .expect_err("refused");
        assert_eq!(err.sentence(), sentence);
    }
    assert!(vault.bindings.0.read().await.is_empty());
    assert_eq!(vault.listing.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_listing_refusal_stores_nothing() {
    let vault = vault();
    *vault.listing.answer.lock().unwrap() = Err(OwnMcpListFailure::Refused {
        code: "REMOTE_TOOL_ERROR".to_string(),
        text: "no".to_string(),
    });
    let err = vault
        .service
        .store_own_mcp_server(personal(ALICE, "acme", Some("sekret")))
        .await
        .expect_err("refused");
    assert_eq!(
        err.sentence(),
        "The server was not stored: listing its tools at mcp.example.com was refused (REMOTE_TOOL_ERROR): no"
    );
    assert!(vault.bindings.0.read().await.is_empty());
}

#[tokio::test]
async fn a_team_or_tenant_server_is_stored_only_by_an_owner_or_admin() {
    let team_id = TeamId::new();
    let alice_tenant = tenant_of(ALICE);
    let team = Team {
        id: team_id,
        slug: TeamSlug::new(team_id),
        display_name: "Platform".to_string(),
        owner_user_id: ALICE.to_string(),
        tier: TenantTier::Pro,
        tenant_id: alice_tenant.clone(),
        status: TeamStatus::Active,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        domain_events: Vec::new(),
    };
    let members = Arc::new(Members {
        rows: vec![
            Membership::new_active(team_id, ALICE.to_string(), MembershipRole::Admin),
            Membership::new_active(team_id, BOB.to_string(), MembershipRole::Member),
        ],
    });
    let vault = vault();
    let service = vault
        .service
        .with_membership_repo(members)
        .with_team_repo(Arc::new(Teams(Some(team))));

    let member = service
        .store_own_mcp_server(StoreOwnMcpServer {
            scope: CredentialScope::Team { team_id: team_id.0 },
            ..personal(BOB, "acme", Some("sekret"))
        })
        .await
        .expect_err("a member cannot store a team server");
    assert!(matches!(member, OwnMcpRefusal::Forbidden));
    assert_eq!(member.sentence(), FORBIDDEN);

    let stored = service
        .store_own_mcp_server(StoreOwnMcpServer {
            scope: CredentialScope::Team { team_id: team_id.0 },
            ..personal(ALICE, "acme", Some("sekret"))
        })
        .await
        .expect("an admin stores the team server");
    assert!(matches!(stored.scope, CredentialScope::Team { .. }));

    let outsider = tenant_of("own-mcp-outsider");
    assert!(service
        .own_mcp_handover(
            &outsider,
            "own-mcp-outsider",
            &family(&format!("t-{team_id}"), "acme"),
            None,
        )
        .await
        .unwrap()
        .is_none());

    let tenant_refused = service
        .store_own_mcp_server(StoreOwnMcpServer {
            owner_user_id: BOB.to_string(),
            tenant_id: alice_tenant.clone(),
            scope: CredentialScope::Tenant,
            ..personal(BOB, "tenant-notes", Some("sekret"))
        })
        .await
        .expect_err("a member cannot store a tenant server");
    assert!(matches!(tenant_refused, OwnMcpRefusal::Forbidden));
    assert_eq!(vault.bindings.0.read().await.len(), 1);

    let tenant_binding = service
        .store_own_mcp_server(StoreOwnMcpServer {
            scope: CredentialScope::Tenant,
            ..personal(ALICE, "tenant-notes", Some("tenant-sekret"))
        })
        .await
        .expect("the tenant admin stores it");
    assert!(matches!(tenant_binding.scope, CredentialScope::Tenant));
    assert!(service
        .own_mcp_handover(
            &outsider,
            "own-mcp-outsider",
            &family(alice_tenant.as_str(), "tenant-notes"),
            None,
        )
        .await
        .unwrap()
        .is_none());
    let bob_handover = service
        .own_mcp_handover(
            &alice_tenant,
            BOB,
            &family(alice_tenant.as_str(), "tenant-notes"),
            None,
        )
        .await
        .unwrap();
    assert!(bob_handover.is_some(), "a member of the tenant may call it");
    assert!(bob_handover
        .unwrap()
        .headers
        .iter()
        .all(|(_, value)| !value.contains("tenant-sekret") || value.starts_with("Bearer ")));
}

#[tokio::test]
async fn a_template_stores_the_json_as_value_and_hands_headers() {
    let vault = vault();
    let template: CredentialTemplate = serde_json::from_value(serde_json::json!({
        "apply": [
            {"header": "Authorization", "value": "Bearer {{token}}"},
            {"query": "team", "value": "{{team}}"}
        ]
    }))
    .unwrap();
    let mut secret = serde_json::Map::new();
    secret.insert("token".to_string(), serde_json::json!("sekret"));
    secret.insert("team".to_string(), serde_json::json!("platform"));
    let binding = vault
        .service
        .store_own_mcp_server(StoreOwnMcpServer {
            token: None,
            template: Some(template),
            secret: Some(secret.clone()),
            ..personal(ALICE, "acme", None)
        })
        .await
        .expect("stored");
    let stored = stored_value(&vault, binding.id).await;
    assert!(stored.contains("sekret"));
    assert!(binding.metadata.credential_template.is_some());
    let handover = vault
        .service
        .own_mcp_handover(&tenant_of(ALICE), ALICE, &family(ALICE, "acme"), None)
        .await
        .unwrap()
        .expect("handover");
    assert_eq!(
        handover.headers,
        vec![("Authorization".to_string(), "Bearer sekret".to_string())]
    );
    assert!(handover.server_url.contains("team=platform"));
    assert!(handover.headers.iter().all(|(_, value)| value != &stored));
    assert!(!stored_value(&vault, binding.id).await.is_empty());
}

fn alice() -> CredentialActor {
    CredentialActor::User {
        user_id: ALICE.to_string(),
        tenant_id: tenant_of(ALICE),
    }
}

/// ADR-137 R7's store check, applied to a replacement: the new token lists
/// the server's tools before it is kept, and the reach is rewritten.
#[tokio::test]
async fn a_replaced_token_is_listed_with_the_new_token_before_it_is_kept() {
    let vault = vault();
    let binding = vault
        .service
        .store_own_mcp_server(personal(ALICE, "acme", Some("sekret")))
        .await
        .expect("stored");
    *vault.listing.answer.lock().unwrap() = Ok(tools(5));

    vault
        .service
        .rotate_credential(&alice(), &binding.id, SensitiveString::new("fresh"))
        .await
        .expect("the new token lists tools and is kept");

    let seen = vault.listing.seen.lock().unwrap().clone();
    assert_eq!(
        seen.len(),
        2,
        "the replacement was not listed at the server"
    );
    assert_eq!(
        seen[1],
        vec![("Authorization".to_string(), "Bearer fresh".to_string())],
        "the listing did not carry the new token"
    );
    assert_eq!(stored_value(&vault, binding.id).await, "fresh");
    let after = vault
        .bindings
        .find_by_id(&binding.id)
        .await
        .unwrap()
        .expect("kept");
    assert_eq!(after.metadata.reach.and_then(|r| r.tool_count), Some(5));
}

#[tokio::test]
async fn a_replacement_the_server_refuses_is_not_kept_and_names_the_server() {
    let vault = vault();
    let binding = vault
        .service
        .store_own_mcp_server(personal(ALICE, "acme", Some("sekret")))
        .await
        .expect("stored");
    *vault.listing.answer.lock().unwrap() = Err(OwnMcpListFailure::Refused {
        code: "CREDENTIAL_REJECTED".to_string(),
        text: "401 Unauthorized".to_string(),
    });

    let err = vault
        .service
        .rotate_credential(&alice(), &binding.id, SensitiveString::new("wrong"))
        .await
        .expect_err("a token the server refuses was kept");
    assert_eq!(
        err.to_string(),
        "The credential was not replaced: listing its tools at mcp.example.com was refused (CREDENTIAL_REJECTED): 401 Unauthorized"
    );
    assert_eq!(stored_value(&vault, binding.id).await, "sekret");

    *vault.listing.answer.lock().unwrap() = Ok(Vec::new());
    let err = vault
        .service
        .rotate_credential(&alice(), &binding.id, SensitiveString::new("empty"))
        .await
        .expect_err("a token that lists no tools was kept");
    assert_eq!(
        err.to_string(),
        "The credential was not replaced: mcp.example.com lists no tools for this token."
    );
    assert_eq!(stored_value(&vault, binding.id).await, "sekret");
}

#[tokio::test]
async fn a_replaced_secret_is_checked_against_the_template_and_listed() {
    let vault = vault();
    let template: CredentialTemplate = serde_json::from_value(serde_json::json!({
        "apply": [{"header": "Authorization", "value": "Bearer {{token}}"}]
    }))
    .unwrap();
    let mut secret = serde_json::Map::new();
    secret.insert("token".to_string(), serde_json::json!("sekret"));
    let binding = vault
        .service
        .store_own_mcp_server(StoreOwnMcpServer {
            token: None,
            template: Some(template),
            secret: Some(secret),
            ..personal(ALICE, "acme", None)
        })
        .await
        .expect("stored");
    let before = stored_value(&vault, binding.id).await;

    let err = vault
        .service
        .rotate_credential(
            &alice(),
            &binding.id,
            SensitiveString::new(r#"{"api_key":"fresh"}"#),
        )
        .await
        .expect_err("a secret the template cannot place was kept");
    assert_eq!(
        err.to_string(),
        "The template places '{{token}}', and the secret has no such key."
    );
    assert_eq!(stored_value(&vault, binding.id).await, before);

    vault
        .service
        .rotate_credential(
            &alice(),
            &binding.id,
            SensitiveString::new(r#"{"token":"fresh"}"#),
        )
        .await
        .expect("a secret the template places is listed and kept");
    let seen = vault.listing.seen.lock().unwrap().clone();
    assert_eq!(
        seen.last().cloned().unwrap(),
        vec![("Authorization".to_string(), "Bearer fresh".to_string())]
    );
}

// ------------------------------------------------------------------------
// AEGIS ADR-137, Update of 2026-12-05: own-server tool names carry the
// owning scope's short id (N1 to N5).

/// ADR-137 R7: a server shared with a team's workspace is listed again for
/// the admin who asks, also when the person who stored it is no longer in the
/// team.
#[tokio::test]
async fn a_shared_server_is_listed_again_for_the_admin_who_asks() {
    let team_id = TeamId::new();
    let workspace = TeamSlug::new(team_id)
        .to_tenant_id()
        .expect("a team's workspace");
    let teams = Arc::new(Teams(Some(Team {
        id: team_id,
        slug: TeamSlug::new(team_id),
        display_name: "Platform".to_string(),
        owner_user_id: BOB.to_string(),
        tier: TenantTier::Business,
        tenant_id: workspace.clone(),
        status: TeamStatus::Active,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        domain_events: Vec::new(),
    })));
    let vault = vault();
    let listing: Arc<dyn OwnMcpListing> = vault.listing.clone();
    let service_with = |admins: &[&str]| {
        let members = Arc::new(Members {
            rows: admins
                .iter()
                .map(|sub| Membership::new_active(team_id, sub.to_string(), MembershipRole::Admin))
                .collect(),
        });
        let service = StandardCredentialManagementService::new(
            vault.bindings.clone(),
            vault.secrets.clone(),
            Arc::new(EventBus::new(64)),
            Arc::new(OAuthProviderRegistry::new()),
        )
        .with_membership_repo(members.clone())
        .with_team_repo(teams.clone())
        .with_team_members(teams.clone(), members);
        assert!(service.set_own_mcp_listing(Arc::downgrade(&listing)));
        service
    };
    let stored = service_with(&[ALICE, BOB])
        .store_own_mcp_server(StoreOwnMcpServer {
            tenant_id: workspace.clone(),
            scope: CredentialScope::Tenant,
            ..personal(ALICE, "acme", Some("sekret"))
        })
        .await
        .expect("an admin stores the shared server");
    *vault.listing.answer.lock().unwrap() = Ok(tools(5));

    let after = service_with(&[BOB]);
    let listed = after
        .introspect_binding(
            &CredentialActor::User {
                user_id: BOB.to_string(),
                tenant_id: workspace.clone(),
            },
            &stored.id,
        )
        .await
        .expect("the server is listed again");
    assert_eq!(listed.metadata.reach.and_then(|r| r.tool_count), Some(5));
    assert_eq!(listed.owner_user_id, ALICE, "the server changed hands");

    let refused = after
        .introspect_binding(
            &CredentialActor::User {
                user_id: ALICE.to_string(),
                tenant_id: workspace,
            },
            &stored.id,
        )
        .await;
    assert!(refused.is_err(), "a person outside the team listed it");
}

/// N1, N4: the stored server's tools are its name and its scope's short id,
/// the handover carries its label, and the listing was asked for the family.
#[tokio::test]
async fn an_own_servers_tools_carry_its_scopes_short_id() {
    let vault = vault();
    let binding = vault
        .service
        .store_own_mcp_server(personal(ALICE, "stripe", Some("sekret")))
        .await
        .expect("stored");
    assert_eq!(binding.provider.as_str(), family(ALICE, "stripe"));
    assert_ne!(binding.provider.as_str(), "stripe");
    let handover = vault
        .service
        .own_mcp_handover(&tenant_of(ALICE), ALICE, &family(ALICE, "stripe"), None)
        .await
        .unwrap()
        .expect("the owner may call it by its family");
    assert_eq!(handover.label, "Notes");
    assert!(vault
        .service
        .own_mcp_handover(&tenant_of(ALICE), ALICE, "stripe", None)
        .await
        .unwrap()
        .is_none());
}

/// N1, N3: several servers of one scope, distinct by name, stay distinct;
/// one name in two scopes is two families.
#[tokio::test]
async fn servers_distinct_by_name_or_scope_are_distinct_families() {
    let vault = vault();
    let live = vault
        .service
        .store_own_mcp_server(personal(ALICE, "stripe-live", Some("sekret")))
        .await
        .expect("stripe-live stored");
    let test = vault
        .service
        .store_own_mcp_server(personal(ALICE, "stripe-test", Some("sekret")))
        .await
        .expect("stripe-test stored");
    let bobs = vault
        .service
        .store_own_mcp_server(personal(BOB, "stripe-live", Some("sekret")))
        .await
        .expect("bob's stripe-live stored");
    assert_eq!(live.provider.as_str(), family(ALICE, "stripe-live"));
    assert_eq!(test.provider.as_str(), family(ALICE, "stripe-test"));
    assert_eq!(bobs.provider.as_str(), family(BOB, "stripe-live"));
    assert_ne!(live.provider, bobs.provider);
}

/// N3: a second server of one name in one scope is refused at add, naming
/// the existing server, before anything is dialled or stored.
#[tokio::test]
async fn a_duplicate_name_in_one_scope_is_refused_at_add() {
    let vault = vault();
    vault
        .service
        .store_own_mcp_server(personal(ALICE, "stripe", Some("sekret")))
        .await
        .expect("the first is stored");
    let dialled = vault.listing.calls.load(Ordering::SeqCst);
    let err = vault
        .service
        .store_own_mcp_server(StoreOwnMcpServer {
            label: "Stripe again".to_string(),
            ..personal(ALICE, "stripe", Some("sekret"))
        })
        .await
        .expect_err("a second 'stripe' in alice's scope was stored");
    assert_eq!(err.sentence(), duplicate_name_refusal("stripe", "Notes"));
    assert_eq!(vault.listing.calls.load(Ordering::SeqCst), dialled);
    assert_eq!(
        vault
            .bindings
            .find_by_owner(&tenant_of(ALICE), ALICE)
            .await
            .unwrap()
            .len(),
        1
    );
}

/// Alice's own server `name`, for herself alone, in the workspace of
/// `team_tenant`.
fn personal_in(team_tenant: &TenantId, name: &str) -> StoreOwnMcpServer {
    StoreOwnMcpServer {
        tenant_id: team_tenant.clone(),
        label: "In the team".to_string(),
        ..personal(ALICE, name, Some("team-sekret"))
    }
}

fn a_teams_tenant() -> TenantId {
    TeamSlug::new(TeamId::new())
        .to_tenant_id()
        .expect("a team's tenant")
}

/// Zaru ADR-0085: a connection is added in each workspace it is to work in,
/// so a person keeps a server of one name in their own workspace and, for
/// themselves alone, in a team's. Each is called with its own secret.
#[tokio::test]
async fn one_name_is_free_in_each_workspace_of_a_person() {
    let vault = vault();
    let team = a_teams_tenant();
    let own = vault
        .service
        .store_own_mcp_server(personal(ALICE, "stripe", Some("sekret")))
        .await
        .expect("stored in alice's own workspace");
    let in_team = vault
        .service
        .store_own_mcp_server(personal_in(&team, "stripe"))
        .await
        .expect("the same name was refused in a team's workspace");
    assert_eq!(in_team.tenant_id, team);
    assert_eq!(own.provider, in_team.provider);
    for (tenant, id, sent) in [
        (tenant_of(ALICE), own.id, "Bearer sekret"),
        (team, in_team.id, "Bearer team-sekret"),
    ] {
        let handover = vault
            .service
            .own_mcp_handover(&tenant, ALICE, &family(ALICE, "stripe"), Some(id))
            .await
            .unwrap()
            .expect("its owner may call it where it was added");
        assert_eq!(
            handover.headers,
            vec![("Authorization".to_string(), sent.to_string())]
        );
    }
}

/// N3 holds in a team's workspace as in a person's own: a second server of
/// one name there is refused, naming the first, at add and at rename.
#[tokio::test]
async fn a_duplicate_name_in_a_teams_workspace_is_refused() {
    let vault = vault();
    let team = a_teams_tenant();
    vault
        .service
        .store_own_mcp_server(personal_in(&team, "stripe"))
        .await
        .expect("the first is stored");
    let err = vault
        .service
        .store_own_mcp_server(personal_in(&team, "stripe"))
        .await
        .expect_err("a second 'stripe' of alice's in the team was stored");
    assert_eq!(
        err.sentence(),
        duplicate_name_refusal("stripe", "In the team")
    );
    let notes = vault
        .service
        .store_own_mcp_server(personal_in(&team, "notes"))
        .await
        .expect("another name is free");
    let err = vault
        .service
        .update_own_mcp_server(
            &CredentialActor::User {
                user_id: ALICE.to_string(),
                tenant_id: team,
            },
            &notes.id,
            UpdateOwnMcpServer {
                name: Some("stripe".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect_err("the rename onto 'stripe' was kept");
    assert_eq!(
        err.sentence(),
        duplicate_name_refusal("stripe", "In the team")
    );
}

/// N3: a rename onto another server's name in the same scope is refused,
/// naming it, and the renamed server is unchanged.
#[tokio::test]
async fn a_duplicate_name_in_one_scope_is_refused_at_rename() {
    let vault = vault();
    vault
        .service
        .store_own_mcp_server(StoreOwnMcpServer {
            label: "Live".to_string(),
            ..personal(ALICE, "stripe-live", Some("sekret"))
        })
        .await
        .expect("stripe-live stored");
    let test = vault
        .service
        .store_own_mcp_server(personal(ALICE, "stripe-test", Some("sekret")))
        .await
        .expect("stripe-test stored");
    let err = vault
        .service
        .update_own_mcp_server(
            &alice(),
            &test.id,
            UpdateOwnMcpServer {
                name: Some("stripe-live".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect_err("the rename onto stripe-live was kept");
    assert_eq!(
        err.sentence(),
        duplicate_name_refusal("stripe-live", "Live")
    );
    let kept = vault
        .bindings
        .find_by_id(&test.id)
        .await
        .unwrap()
        .expect("still stored");
    assert_eq!(kept.provider.as_str(), family(ALICE, "stripe-test"));

    // Renamed to a free name, it takes that name's family.
    let renamed = vault
        .service
        .update_own_mcp_server(
            &alice(),
            &test.id,
            UpdateOwnMcpServer {
                name: Some("stripe-sandbox".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("a free name is taken");
    assert_eq!(renamed.provider.as_str(), family(ALICE, "stripe-sandbox"));
}

/// N2: two scopes whose short ids are the same: the second server is
/// refused at creation with the reason.
#[tokio::test]
async fn a_short_id_clash_between_two_scopes_refuses_the_second_server() {
    const FIRST: &str = "3f2a91c0-0000-4000-8000-000000000001";
    const SECOND: &str = "3f2a91c0-0000-4000-8000-000000000002";
    assert_eq!(short_id(FIRST), short_id(SECOND));
    let vault = vault();
    vault
        .service
        .store_own_mcp_server(personal(FIRST, "stripe", Some("sekret")))
        .await
        .expect("the first scope's server is stored");
    let err = vault
        .service
        .store_own_mcp_server(personal(SECOND, "notes", Some("sekret")))
        .await
        .expect_err("a second scope with the same short id was stored");
    assert_eq!(err.sentence(), short_id_clash_refusal("3f2a91c0"));
    assert!(vault
        .bindings
        .find_by_owner(&tenant_of(SECOND), SECOND)
        .await
        .unwrap()
        .is_empty());
}

/// N5: the label is edited at any time with no dial, and the family stays.
#[tokio::test]
async fn a_label_edit_changes_no_family_and_dials_nothing() {
    let vault = vault();
    let binding = vault
        .service
        .store_own_mcp_server(personal(ALICE, "stripe", Some("sekret")))
        .await
        .expect("stored");
    let dialled = vault.listing.calls.load(Ordering::SeqCst);
    let edited = vault
        .service
        .update_own_mcp_server(
            &alice(),
            &binding.id,
            UpdateOwnMcpServer {
                label: Some("Stripe (live account)".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("the label is edited");
    assert_eq!(edited.metadata.label, "Stripe (live account)");
    assert_eq!(edited.provider, binding.provider);
    assert_eq!(vault.listing.calls.load(Ordering::SeqCst), dialled);
}

// ------------------------------------------------------------------------
// The size of an own server's credential.

/// A template of `count` headers, each holding the secret's `token`.
fn template_of(count: usize) -> CredentialTemplate {
    let apply: Vec<_> = (0..count)
        .map(|n| serde_json::json!({"header": format!("X-Part-{n}"), "value": "{{token}}"}))
        .collect();
    serde_json::from_value(serde_json::json!({ "apply": apply })).unwrap()
}

fn templated(count: usize) -> StoreOwnMcpServer {
    let mut secret = serde_json::Map::new();
    secret.insert("token".to_string(), serde_json::json!("sekret"));
    StoreOwnMcpServer {
        token: None,
        template: Some(template_of(count)),
        secret: Some(secret),
        ..personal(ALICE, "acme", None)
    }
}

#[tokio::test]
async fn a_template_of_seventeen_headers_is_neither_listed_nor_stored() {
    let vault = vault();
    let err = vault
        .service
        .store_own_mcp_server(templated(17))
        .await
        .expect_err("seventeen headers were stored");
    assert!(
        err.sentence()
            .starts_with("The template places 17 headers and query parameters"),
        "{}",
        err.sentence()
    );
    assert_eq!(vault.listing.calls.load(Ordering::SeqCst), 0);
    assert!(vault.bindings.0.read().await.is_empty());
}

#[tokio::test]
async fn a_replaced_token_past_the_size_is_neither_listed_nor_kept() {
    let vault = vault();
    let binding = vault
        .service
        .store_own_mcp_server(personal(ALICE, "acme", Some("sekret")))
        .await
        .expect("stored");
    let dialled = vault.listing.calls.load(Ordering::SeqCst);
    let err = vault
        .service
        .rotate_credential(
            &alice(),
            &binding.id,
            SensitiveString::new("s".repeat(16 * 1024)),
        )
        .await
        .expect_err("a token past the size was kept");
    assert!(
        err.to_string().starts_with("Paste the token the server gave you"),
        "{err}"
    );
    assert_eq!(vault.listing.calls.load(Ordering::SeqCst), dialled);
    assert_eq!(stored_value(&vault, binding.id).await, "sekret");
}

/// A server stored before the size was held: its use is refused with its
/// name and what to change, it stays stored, and a smaller template mends it.
#[tokio::test]
async fn a_stored_server_past_the_size_is_named_kept_and_mended_by_an_edit() {
    let vault = vault();
    let mut binding = vault
        .service
        .store_own_mcp_server(templated(1))
        .await
        .expect("stored");
    binding.metadata.credential_template = Some(template_of(17));
    vault.bindings.save(&binding).await.unwrap();
    let acme = family(ALICE, "acme");

    let err = vault
        .service
        .own_mcp_handover(&tenant_of(ALICE), ALICE, &acme, None)
        .await
        .expect_err("seventeen headers were handed over");
    let refusal = err
        .downcast_ref::<OwnMcpRefusal>()
        .expect("the refusal is one a person reads");
    assert_eq!(
        refusal.sentence(),
        format!("The server 'Notes' ({acme}) was not called: The template places 17 headers and query parameters, and at most 16 are sent; take out the ones the server does not need. Change it on the server's page in the Vault.")
    );
    assert!(vault
        .bindings
        .find_by_id(&binding.id)
        .await
        .unwrap()
        .is_some());
    assert!(stored_value(&vault, binding.id).await.contains("sekret"));

    vault
        .service
        .update_own_mcp_server(
            &alice(),
            &binding.id,
            UpdateOwnMcpServer {
                template: Some(template_of(2)),
                ..Default::default()
            },
        )
        .await
        .expect("a smaller template is kept");
    let handover = vault
        .service
        .own_mcp_handover(&tenant_of(ALICE), ALICE, &acme, None)
        .await
        .unwrap()
        .expect("the mended server is handed over");
    assert_eq!(handover.headers.len(), 2);

    // Sixteen headers are as many as are sent, but these are too long in all.
    let apply: Vec<_> = (0..16)
        .map(|n| {
            serde_json::json!({
                "header": format!("X-Part-{n}"),
                "value": format!("{}{{{{token}}}}", "p".repeat(2 * 1024)),
            })
        })
        .collect();
    binding.metadata.credential_template =
        Some(serde_json::from_value(serde_json::json!({ "apply": apply })).unwrap());
    vault.bindings.save(&binding).await.unwrap();
    let err = vault
        .service
        .own_mcp_handover(&tenant_of(ALICE), ALICE, &acme, None)
        .await
        .expect_err("more than the total was handed over");
    assert_eq!(
        err.downcast_ref::<OwnMcpRefusal>()
            .expect("the refusal is one a person reads")
            .sentence(),
        format!("The server 'Notes' ({acme}) was not called: The template's headers and query parameters are, with the address, longer than 32768 bytes, the most that is sent; take out the ones the server does not need, or use a shorter secret. Change it on the server's page in the Vault.")
    );
}

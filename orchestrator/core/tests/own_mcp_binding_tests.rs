// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A person's, a team's, and a tenant's own MCP server (AEGIS ADR-137 R1–R2,
//! R7–R8 and ADR-158 R14–R15): what is stored, who may store it, and that
//! another person does not receive the binding or its secret.

use aegis_orchestrator_core::application::credential_service::{
    CredentialActor, CredentialError, CredentialManagementService, OAuthProviderRegistry,
    StandardCredentialManagementService, StoreOwnMcpServer, ToolCredentialSource,
    UpdateOwnMcpServer,
};
use aegis_orchestrator_core::domain::credential::{
    CredentialBindingId, CredentialBindingRepository, CredentialGrant, CredentialProvider,
    CredentialScope, MoveAnswer, MoveRight, Named, NamedBy, OAuthPendingState,
    UserCredentialBinding,
};
use aegis_orchestrator_core::domain::own_mcp::{
    duplicate_name_refusal, own_family, short_id, short_id_clash_refusal, CredentialTemplate,
    OwnMcpListFailure, OwnMcpListRequest, OwnMcpListing, OwnMcpRefusal, OwnMcpTool, EMPTY_TOKEN,
    FORBIDDEN, URL_REFUSAL,
};
use aegis_orchestrator_core::domain::repository::RepositoryError;
use aegis_orchestrator_core::domain::secrets::{AccessContext, SecretPath, SensitiveString};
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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::RwLock;

const ALICE: &str = "own-mcp-alice";
const BOB: &str = "own-mcp-bob";
const URL: &str = "https://mcp.example.com/mcp";

/// The bindings, and the moves between tenants as PostgreSQL keeps them.
struct Bindings(RwLock<Vec<UserCredentialBinding>>, Moves);

#[derive(Default)]
struct Moves {
    /// The paths whose secret's delete is owed.
    owed: Mutex<Vec<String>>,
    /// No row can be written.
    fail: AtomicBool,
    /// The teams that are suspended.
    suspended: Mutex<Vec<TeamId>>,
    /// The memberships a move is held to; none are read when unset.
    members: Mutex<Option<Arc<Members>>>,
    /// What happens elsewhere while the next move copies its secret.
    during_copy: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// What happens elsewhere just before the next change is stored.
    before_update: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// What happens elsewhere just after the next change was stored.
    after_update: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// What names any binding.
    named: Mutex<NamedBy>,
}

impl Moves {
    fn suspends(&self, teams: &[uuid::Uuid]) -> bool {
        let suspended = self.suspended.lock().unwrap();
        suspended.iter().any(|team| teams.contains(&team.0))
    }

    fn right_stands(&self, right: &MoveRight) -> bool {
        if self.suspends(&right.teams) {
            return false;
        }
        let members = self.members.lock().unwrap();
        let (Some(person), Some(members)) = (&right.manager, members.as_ref()) else {
            return true;
        };
        let rows = members.rows.lock().unwrap();
        right.teams.iter().all(|team| {
            rows.iter().any(|row| {
                row.team_id.0 == *team
                    && &row.user_id == person
                    && row.status == MembershipStatus::Active
                    && row.role.can_manage_membership()
            })
        })
    }
}

#[async_trait]
impl CredentialBindingRepository for Bindings {
    async fn save(&self, binding: &UserCredentialBinding) -> anyhow::Result<()> {
        anyhow::ensure!(!self.1.fail.load(Ordering::SeqCst), "no database");
        let mut rows = self.0.write().await;
        if let Some(have) = rows.iter_mut().find(|have| have.id == binding.id) {
            anyhow::ensure!(
                have.tenant_id == binding.tenant_id,
                "the binding is another tenant's"
            );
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
    async fn update(
        &self,
        changed: &UserCredentialBinding,
        as_read: chrono::DateTime<Utc>,
        right: &MoveRight,
    ) -> anyhow::Result<MoveAnswer> {
        anyhow::ensure!(!self.1.fail.load(Ordering::SeqCst), "no database");
        let before = self.1.before_update.lock().unwrap().take();
        if let Some(act) = before {
            act();
        }
        if !self.1.right_stands(right) {
            return Ok(MoveAnswer::RightEnded);
        }
        let mut rows = self.0.write().await;
        let Some(row) = rows.iter_mut().find(|row| {
            row.id == changed.id && row.tenant_id == changed.tenant_id && row.updated_at == as_read
        }) else {
            return Ok(MoveAnswer::Changed);
        };
        *row = changed.clone();
        drop(rows);
        let after = self.1.after_update.lock().unwrap().take();
        if let Some(act) = after {
            act();
        }
        Ok(MoveAnswer::Moved)
    }
    async fn prepare_move(
        &self,
        from: &UserCredentialBinding,
        to: &SecretPath,
        _: chrono::DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let as_read = self.0.read().await.iter().any(|row| {
            row.id == from.id
                && row.tenant_id == from.tenant_id
                && row.updated_at == from.updated_at
        });
        if !as_read {
            return Ok(false);
        }
        let mut owed = self.1.owed.lock().unwrap();
        if owed.iter().any(|path| path == to.path()) {
            return Ok(false);
        }
        owed.push(to.path().to_string());
        let during = self.1.during_copy.lock().unwrap().take();
        if let Some(act) = during {
            act();
        }
        Ok(true)
    }
    async fn move_binding(
        &self,
        from: &UserCredentialBinding,
        moved: &UserCredentialBinding,
        right: &MoveRight,
    ) -> anyhow::Result<MoveAnswer> {
        anyhow::ensure!(!self.1.fail.load(Ordering::SeqCst), "no database");
        if !self.1.right_stands(right) {
            return Ok(MoveAnswer::RightEnded);
        }
        let mut rows = self.0.write().await;
        let Some(row) = rows.iter_mut().find(|row| {
            row.id == from.id
                && row.tenant_id == from.tenant_id
                && row.updated_at == from.updated_at
        }) else {
            return Ok(MoveAnswer::Changed);
        };
        *row = moved.clone();
        let mut owed = self.1.owed.lock().unwrap();
        owed.retain(|path| path != moved.secret_path.path());
        owed.push(from.secret_path.path().to_string());
        Ok(MoveAnswer::Moved)
    }
    async fn named_by(&self, _: &UserCredentialBinding) -> anyhow::Result<NamedBy> {
        Ok(self.1.named.lock().unwrap().clone())
    }
    async fn any_team_suspended(&self, teams: &[uuid::Uuid]) -> anyhow::Result<bool> {
        Ok(self.1.suspends(teams))
    }
    async fn owe_unnamed(&self, id: &CredentialBindingId, at: &SecretPath) -> anyhow::Result<bool> {
        let rows = self.0.read().await;
        if rows
            .iter()
            .any(|row| &row.id == id && row.secret_path.path() == at.path())
        {
            return Ok(false);
        }
        self.1.owed.lock().unwrap().push(at.path().to_string());
        Ok(true)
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
    /// What happens elsewhere while the next listing is under way.
    during: Mutex<Option<Box<dyn FnOnce() + Send>>>,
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
            during: Mutex::new(None),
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
        let during = self.during.lock().expect("during").take();
        if let Some(act) = during {
            act();
        }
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
    rows: Mutex<Vec<Membership>>,
}

impl Members {
    fn of(rows: Vec<Membership>) -> Arc<Self> {
        Arc::new(Self {
            rows: Mutex::new(rows),
        })
    }

    /// `user_id` is a plain member of `team` from now on.
    fn demote(&self, team: TeamId, user_id: &str) {
        let mut rows = self.rows.lock().unwrap();
        rows.retain(|row| !(row.team_id == team && row.user_id == user_id));
        rows.push(Membership::new_active(
            team,
            user_id.to_string(),
            MembershipRole::Member,
        ));
    }
}

#[async_trait]
impl MembershipRepository for Members {
    async fn save(&self, _: &Membership) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn find_by_team(&self, team_id: &TeamId) -> Result<Vec<Membership>, RepositoryError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .filter(|row| &row.team_id == team_id)
            .cloned()
            .collect())
    }
    async fn find_by_user(&self, user_id: &str) -> Result<Vec<Membership>, RepositoryError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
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
        Ok(self.rows.lock().unwrap().iter().any(|row| {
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
    let bindings = Arc::new(Bindings(RwLock::new(Vec::new()), Moves::default()));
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
    let members = Members::of(vec![
        Membership::new_active(team_id, ALICE.to_string(), MembershipRole::Admin),
        Membership::new_active(team_id, BOB.to_string(), MembershipRole::Member),
    ]);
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

/// AEGIS DEC-137 c10: a yes to a server's read tools ends when its secret is
/// replaced, for each person who uses the connection. The record says when
/// that was, and never the secret; a refused replacement leaves it.
#[tokio::test]
async fn a_replaced_secret_makes_another_record_for_everybody_who_uses_it() {
    let team_id = TeamId::new();
    let team = Team {
        id: team_id,
        slug: TeamSlug::new(team_id),
        display_name: "Platform".to_string(),
        owner_user_id: ALICE.to_string(),
        tier: TenantTier::Pro,
        tenant_id: tenant_of(ALICE),
        status: TeamStatus::Active,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        domain_events: Vec::new(),
    };
    let members = Members::of(vec![
        Membership::new_active(team_id, ALICE.to_string(), MembershipRole::Admin),
        Membership::new_active(team_id, BOB.to_string(), MembershipRole::Member),
    ]);
    let vault = vault();
    let service = vault
        .service
        .with_membership_repo(members)
        .with_team_repo(Arc::new(Teams(Some(team))));
    let binding = service
        .store_own_mcp_server(StoreOwnMcpServer {
            scope: CredentialScope::Tenant,
            ..personal(ALICE, "acme", Some("sekret"))
        })
        .await
        .expect("stored");
    let server = family(tenant_of(ALICE).as_str(), "acme");
    let records = || async {
        let mut records = Vec::new();
        for person in [ALICE, BOB] {
            records.push(
                service
                    .own_mcp_server(&tenant_of(ALICE), person, &server, None)
                    .await
                    .unwrap()
                    .expect("both may use it"),
            );
        }
        records
    };
    let mut before = records().await;
    assert_eq!(before[0], before[1]);

    for token in ["fresh", "fresher"] {
        service
            .rotate_credential(&alice(), &binding.id, SensitiveString::new(token))
            .await
            .expect("replaced");
        let after = records().await;
        assert_eq!(after[0], after[1]);
        assert_ne!(after[0], before[0], "{token}");
        assert!(after[0].secret_replaced_at > before[0].secret_replaced_at);
        assert!(!format!("{after:?}").contains(token));
        before = after;
    }

    *vault.listing.answer.lock().unwrap() = Err(OwnMcpListFailure::Unreachable);
    service
        .rotate_credential(&alice(), &binding.id, SensitiveString::new("wrong"))
        .await
        .expect_err("the server did not list its tools");
    assert_eq!(records().await, before);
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
    let teams = Arc::new(Teams(Some(active_team(team_id))));
    let vault = vault();
    let listing: Arc<dyn OwnMcpListing> = vault.listing.clone();
    let service_with = |admins: &[&str]| {
        let members = Members::of(
            admins
                .iter()
                .map(|sub| Membership::new_active(team_id, sub.to_string(), MembershipRole::Admin))
                .collect(),
        );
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
    let team_id = TeamId::new();
    let vault = team_vault(team_id);
    let team = team_tenant(team_id);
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
// A server's scope decides the workspace it is stored in, also when the
// scope is changed later (aegis-architecture ITEM-588).

const CAROL: &str = "own-mcp-carol";

fn team_tenant(team: TeamId) -> TenantId {
    TenantId::new(format!("t-{team}")).expect("a team's tenant")
}

fn active_team(id: TeamId) -> Team {
    Team {
        id,
        slug: TeamSlug::new(id),
        display_name: "Platform".to_string(),
        owner_user_id: BOB.to_string(),
        tier: TenantTier::Business,
        tenant_id: team_tenant(id),
        status: TeamStatus::Active,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        domain_events: Vec::new(),
    }
}

fn person_in(user_id: &str, tenant_id: TenantId) -> CredentialActor {
    CredentialActor::User {
        user_id: user_id.to_string(),
        tenant_id,
    }
}

/// A vault with one team: alice and carol administer it, bob is a member.
fn team_vault(team: TeamId) -> Vault {
    vault_of(team, None).0
}

/// [`team_vault`], and `other`, which alice and carol administer too.
fn vault_of(team: TeamId, other: Option<TeamId>) -> (Vault, Arc<Members>) {
    let Vault {
        service,
        bindings,
        secrets,
        listing,
    } = vault();
    let teams = Arc::new(Teams(Some(active_team(team))));
    let mut rows = vec![Membership::new_active(
        team,
        BOB.to_string(),
        MembershipRole::Member,
    )];
    for team in std::iter::once(team).chain(other) {
        for admin in [ALICE, CAROL] {
            rows.push(Membership::new_active(
                team,
                admin.to_string(),
                MembershipRole::Admin,
            ));
        }
    }
    let members = Members::of(rows);
    *bindings.1.members.lock().unwrap() = Some(members.clone());
    let vault = Vault {
        service: service
            .with_membership_repo(members.clone())
            .with_team_members(teams, members.clone()),
        bindings,
        secrets,
        listing,
    };
    (vault, members)
}

async fn stored_for_the_team(vault: &Vault, team: TeamId) -> UserCredentialBinding {
    vault
        .service
        .store_own_mcp_server(StoreOwnMcpServer {
            tenant_id: team_tenant(team),
            scope: CredentialScope::Team { team_id: team.0 },
            ..personal(ALICE, "acme", Some("sekret"))
        })
        .await
        .expect("an admin stores the team's server")
}

fn to_scope(scope: CredentialScope) -> UpdateOwnMcpServer {
    UpdateOwnMcpServer {
        scope: Some(scope),
        ..Default::default()
    }
}

async fn listed(vault: &Vault, tenant: &TenantId, user_id: &str) -> Vec<CredentialBindingId> {
    vault
        .service
        .list_bindings(tenant, user_id)
        .await
        .expect("the vault lists")
        .into_iter()
        .map(|binding| binding.id)
        .collect()
}

#[tokio::test]
async fn a_team_server_made_personal_is_listed_in_its_owners_workspace_and_not_in_the_teams() {
    let team = TeamId::new();
    let vault = team_vault(team);
    let stored = stored_for_the_team(&vault, team).await;

    let moved = vault
        .service
        .update_own_mcp_server(
            &person_in(ALICE, team_tenant(team)),
            &stored.id,
            to_scope(CredentialScope::Personal),
        )
        .await
        .expect("its owner makes it personal");

    assert_eq!(moved.id, stored.id, "the server got another id");
    assert_eq!(
        listed(&vault, &tenant_of(ALICE), ALICE).await,
        vec![stored.id],
        "it is missing in its owner's own workspace"
    );
    assert!(
        listed(&vault, &team_tenant(team), ALICE).await.is_empty(),
        "it is still in the team's workspace"
    );
    assert_eq!(stored_value(&vault, stored.id).await, "sekret");
    let handover = vault
        .service
        .own_mcp_handover(&tenant_of(ALICE), ALICE, &family(ALICE, "acme"), None)
        .await
        .unwrap()
        .expect("its owner may call it in their own workspace");
    assert_eq!(
        handover.headers,
        vec![("Authorization".to_string(), "Bearer sekret".to_string())]
    );
}

#[tokio::test]
async fn a_personal_server_shared_with_a_team_is_listed_for_another_member() {
    let team = TeamId::new();
    let vault = team_vault(team);
    let stored = vault
        .service
        .store_own_mcp_server(personal(ALICE, "acme", Some("sekret")))
        .await
        .expect("stored");

    vault
        .service
        .update_own_mcp_server(
            &alice(),
            &stored.id,
            to_scope(CredentialScope::Team { team_id: team.0 }),
        )
        .await
        .expect("an admin shares it with the team");

    assert_eq!(
        listed(&vault, &team_tenant(team), BOB).await,
        vec![stored.id],
        "another member of the team does not see it"
    );
    assert!(listed(&vault, &tenant_of(ALICE), ALICE).await.is_empty());
    let handover = vault
        .service
        .own_mcp_handover(
            &team_tenant(team),
            BOB,
            &family(&format!("t-{team}"), "acme"),
            None,
        )
        .await
        .unwrap();
    assert!(handover.is_some(), "another member may not call it");
}

/// The old secret's delete is owed and not done here: a call that has read
/// the old row still finds it. The copy is of what the store holds, also
/// when another node replaced it since this one last read it.
#[tokio::test]
async fn a_move_copies_the_stored_secret_and_owes_the_old_ones_delete() {
    let team = TeamId::new();
    let vault = team_vault(team);
    let stored = stored_for_the_team(&vault, team).await;
    let old = &stored.secret_path;
    assert_eq!(stored_value(&vault, stored.id).await, "sekret");
    vault
        .secrets
        .secret_store()
        .write(
            &old.effective_mount(),
            old.path(),
            std::collections::HashMap::from([(
                "value".to_string(),
                SensitiveString::new("replaced-elsewhere"),
            )]),
        )
        .await
        .expect("another node replaces the token");

    let moved = vault
        .service
        .update_own_mcp_server(
            &person_in(ALICE, team_tenant(team)),
            &stored.id,
            to_scope(CredentialScope::Personal),
        )
        .await
        .expect("moved");

    assert_ne!(moved.secret_path.path(), old.path());
    assert_eq!(stored_value(&vault, stored.id).await, "replaced-elsewhere");
    assert_eq!(
        *vault.bindings.1.owed.lock().unwrap(),
        vec![old.path().to_string()],
        "the old secret alone is owed a delete"
    );
    assert!(vault
        .secrets
        .secret_store()
        .read(&old.effective_mount(), old.path())
        .await
        .is_ok());
}

#[tokio::test]
async fn a_move_that_fails_leaves_the_server_working_where_it_was() {
    let team = TeamId::new();
    let vault = team_vault(team);
    let stored = stored_for_the_team(&vault, team).await;
    vault.bindings.1.fail.store(true, Ordering::SeqCst);

    let refused = vault
        .service
        .update_own_mcp_server(
            &person_in(ALICE, team_tenant(team)),
            &stored.id,
            to_scope(CredentialScope::Personal),
        )
        .await
        .expect_err("the row was not written");

    assert!(matches!(refused, OwnMcpRefusal::Unavailable), "{refused:?}");
    let kept = vault
        .bindings
        .find_by_id(&stored.id)
        .await
        .unwrap()
        .expect("kept");
    assert_eq!(kept.scope, stored.scope);
    assert_eq!(kept.tenant_id, stored.tenant_id);
    assert_eq!(stored_value(&vault, stored.id).await, "sekret");
    let handover = vault
        .service
        .own_mcp_handover(
            &team_tenant(team),
            BOB,
            &family(&format!("t-{team}"), "acme"),
            None,
        )
        .await
        .unwrap();
    assert!(handover.is_some(), "the team can no longer call it");
    // Only the copy that was not used is owed a delete.
    let owed = vault.bindings.1.owed.lock().unwrap().clone();
    assert_eq!(owed.len(), 1, "{owed:?}");
    assert_ne!(owed[0], stored.secret_path.path());
}

/// Personal is the workspace of the person who added the server, so nobody
/// else puts it there: it would leave the team, and its credential with it.
#[tokio::test]
async fn a_team_server_is_made_personal_only_by_the_person_who_added_it() {
    let team = TeamId::new();
    let vault = team_vault(team);
    let stored = stored_for_the_team(&vault, team).await;

    let refused = vault
        .service
        .update_own_mcp_server(
            &person_in(CAROL, team_tenant(team)),
            &stored.id,
            to_scope(CredentialScope::Personal),
        )
        .await
        .expect_err("another admin moved it into its owner's workspace");

    assert!(
        matches!(refused, OwnMcpRefusal::Unprocessable(_)),
        "{refused:?}"
    );
    assert_eq!(
        listed(&vault, &team_tenant(team), BOB).await,
        vec![stored.id],
        "the team lost it"
    );
}

const NOT_YOURS_TO_MOVE: &str = "Only the person who added this server can move it out of the team, and only while they administer that team.";

/// `user_id`, in the team's workspace, is refused `scope` for `stored`, and
/// the server and its secret are where they were.
async fn assert_stays(
    vault: &Vault,
    team: TeamId,
    user_id: &str,
    stored: &UserCredentialBinding,
    scope: CredentialScope,
) {
    let refused = vault
        .service
        .update_own_mcp_server(
            &person_in(user_id, team_tenant(team)),
            &stored.id,
            to_scope(scope),
        )
        .await
        .expect_err("the server left the team");
    assert_eq!(refused.sentence(), NOT_YOURS_TO_MOVE);
    let kept = vault
        .bindings
        .find_by_id(&stored.id)
        .await
        .unwrap()
        .expect("kept");
    assert_eq!(kept.scope, stored.scope);
    assert_eq!(kept.tenant_id, stored.tenant_id);
    assert_eq!(kept.secret_path.path(), stored.secret_path.path());
    assert_eq!(kept.updated_at, stored.updated_at);
}

#[tokio::test]
async fn another_administrator_does_not_move_a_teams_server_to_their_other_team() {
    let (team, other) = (TeamId::new(), TeamId::new());
    let (vault, _) = vault_of(team, Some(other));
    let stored = stored_for_the_team(&vault, team).await;

    let scope = CredentialScope::Team { team_id: other.0 };
    assert_stays(&vault, team, CAROL, &stored, scope).await;
    assert_eq!(
        listed(&vault, &team_tenant(team), BOB).await,
        vec![stored.id],
        "the team lost it"
    );
}

/// A team's server whose scope was changed before a change moved it lies in
/// its owner's own workspace; it is the team's all the same.
#[tokio::test]
async fn another_administrator_does_not_take_a_teams_server_that_lies_elsewhere() {
    let team = TeamId::new();
    let vault = team_vault(team);
    let stored = vault
        .service
        .store_own_mcp_server(StoreOwnMcpServer {
            scope: CredentialScope::Team { team_id: team.0 },
            ..personal(ALICE, "acme", Some("sekret"))
        })
        .await
        .expect("stored in alice's own workspace for the team");

    assert_stays(&vault, team, CAROL, &stored, CredentialScope::Personal).await;
}

#[tokio::test]
async fn who_added_a_server_and_no_longer_administers_the_team_does_not_move_it_out() {
    let (team, other) = (TeamId::new(), TeamId::new());
    let (vault, members) = vault_of(team, Some(other));
    let stored = stored_for_the_team(&vault, team).await;
    members.demote(team, ALICE);

    for scope in [
        CredentialScope::Personal,
        CredentialScope::Team { team_id: other.0 },
    ] {
        assert_stays(&vault, team, ALICE, &stored, scope).await;
    }
}

/// Listing the server's tools takes as long as the server does; the right is
/// asked again after it.
#[tokio::test]
async fn a_right_that_ends_while_the_server_is_listed_moves_nothing() {
    let team = TeamId::new();
    let (vault, members) = vault_of(team, None);
    let stored = stored_for_the_team(&vault, team).await;
    *vault.listing.during.lock().unwrap() = Some(Box::new(move || members.demote(team, ALICE)));

    assert_stays(&vault, team, ALICE, &stored, CredentialScope::Personal).await;
    assert!(
        vault.bindings.1.owed.lock().unwrap().is_empty(),
        "a move was begun"
    );
}

#[tokio::test]
async fn who_added_a_server_and_administers_both_teams_moves_it_from_one_to_the_other() {
    let (team, other) = (TeamId::new(), TeamId::new());
    let (vault, _) = vault_of(team, Some(other));
    let stored = stored_for_the_team(&vault, team).await;

    vault
        .service
        .update_own_mcp_server(
            &person_in(ALICE, team_tenant(team)),
            &stored.id,
            to_scope(CredentialScope::Team { team_id: other.0 }),
        )
        .await
        .expect("moved");

    assert_eq!(
        listed(&vault, &team_tenant(other), CAROL).await,
        vec![stored.id]
    );
    assert!(listed(&vault, &team_tenant(team), BOB).await.is_empty());
    assert_eq!(stored_value(&vault, stored.id).await, "sekret");
}

/// The row was moved just as the new token was written, after the replacement
/// was stored, so the token lies at a path that no row names.
#[tokio::test]
async fn a_token_replaced_during_a_move_is_owed_a_delete_where_no_row_names_it() {
    let team = TeamId::new();
    let vault = team_vault(team);
    let stored = stored_for_the_team(&vault, team).await;
    let (bindings, id) = (vault.bindings.clone(), stored.id);
    *vault.bindings.1.after_update.lock().unwrap() = Some(Box::new(move || {
        let mut rows = bindings.0.try_write().expect("nobody holds the rows");
        let row = rows.iter_mut().find(|row| row.id == id).expect("stored");
        let own = tenant_of(ALICE);
        row.secret_path = SecretPath::for_tenant(
            own.clone(),
            "kv",
            format!("users/{}/{ALICE}/credentials/{}", own.as_str(), id.0),
        );
        row.tenant_id = own;
        row.scope = CredentialScope::Personal;
        row.updated_at = Utc::now();
    }));

    vault
        .service
        .rotate_credential(
            &person_in(ALICE, team_tenant(team)),
            &stored.id,
            SensitiveString::new("fresh"),
        )
        .await
        .expect_err("the row is no longer this workspace's");

    assert_eq!(
        *vault.bindings.1.owed.lock().unwrap(),
        vec![stored.secret_path.path().to_string()],
        "the token stays where no row names it"
    );
}

#[tokio::test]
async fn a_replaced_token_whose_row_cannot_be_written_is_kept_where_the_row_names_it() {
    let vault = vault();
    let stored = vault
        .service
        .store_own_mcp_server(personal(ALICE, "acme", Some("sekret")))
        .await
        .expect("stored");
    let bindings = vault.bindings.clone();
    *vault.bindings.1.after_update.lock().unwrap() = Some(Box::new(move || {
        bindings.1.fail.store(true, Ordering::SeqCst);
    }));

    vault
        .service
        .rotate_credential(&alice(), &stored.id, SensitiveString::new("fresh"))
        .await
        .expect_err("the row was not written");

    assert!(vault.bindings.1.owed.lock().unwrap().is_empty());
    assert_eq!(stored_value(&vault, stored.id).await, "fresh");
}

const THE_TEAMS_TO_CHANGE: &str =
    "Only an owner or admin of the team can change what is shared with it.";

/// The name, the label, the address and the template of a team's server are its
/// administrators' to change, whoever added it.
#[tokio::test]
async fn a_teams_servers_settings_are_changed_by_who_administers_the_team() {
    let team = TeamId::new();
    let (vault, members) = vault_of(team, None);
    let stored = stored_for_the_team(&vault, team).await;
    members.demote(team, ALICE);
    let listed = vault.listing.calls.load(Ordering::SeqCst);
    let to_address = || UpdateOwnMcpServer {
        url: Some("https://other.example.com/mcp".to_string()),
        ..Default::default()
    };
    let template: CredentialTemplate = serde_json::from_value(serde_json::json!({
        "apply": [{"header": "X-Api-Key", "value": "{{token}}"}]
    }))
    .unwrap();

    for edit in [
        to_address(),
        UpdateOwnMcpServer {
            name: Some("acme-two".to_string()),
            ..Default::default()
        },
        UpdateOwnMcpServer {
            template: Some(template),
            ..Default::default()
        },
        UpdateOwnMcpServer {
            label: Some("Renamed".to_string()),
            ..Default::default()
        },
    ] {
        let refused = vault
            .service
            .update_own_mcp_server(&person_in(ALICE, team_tenant(team)), &stored.id, edit)
            .await
            .expect_err("a plain member changed the team's server");
        assert_eq!(refused.sentence(), THE_TEAMS_TO_CHANGE);
    }
    let renamed = vault
        .service
        .relabel_binding(&person_in(ALICE, team_tenant(team)), &stored.id, "Renamed")
        .await
        .expect_err("a plain member renamed what the team shares");
    assert_eq!(renamed.to_string(), THE_TEAMS_TO_CHANGE);
    assert_eq!(vault.listing.calls.load(Ordering::SeqCst), listed);
    let kept = vault
        .bindings
        .find_by_id(&stored.id)
        .await
        .unwrap()
        .expect("kept");
    assert_eq!(kept.updated_at, stored.updated_at);
    assert_eq!(kept.metadata.service_url.as_deref(), Some(URL));

    let edited = vault
        .service
        .update_own_mcp_server(
            &person_in(CAROL, team_tenant(team)),
            &stored.id,
            to_address(),
        )
        .await
        .expect("an admin who did not add it changes its address");
    assert_eq!(
        edited.metadata.service_url.as_deref(),
        Some("https://other.example.com/mcp")
    );
}

/// So are its credential and its grants.
#[tokio::test]
async fn a_teams_credential_and_grants_are_changed_by_who_administers_the_team() {
    use aegis_orchestrator_core::domain::credential::GrantTarget;
    let team = TeamId::new();
    let (vault, members) = vault_of(team, None);
    let stored = stored_for_the_team(&vault, team).await;
    let alice = person_in(ALICE, team_tenant(team));
    let grant = vault
        .service
        .add_grant(&alice, &stored.id, GrantTarget::AllAgents, ALICE.into())
        .await
        .expect("an admin grants it");
    members.demote(team, ALICE);
    let listed = vault.listing.calls.load(Ordering::SeqCst);

    let replaced = vault
        .service
        .rotate_credential(&alice, &stored.id, SensitiveString::new("fresh"))
        .await
        .expect_err("a plain member replaced the team's token");
    assert_eq!(replaced.to_string(), THE_TEAMS_TO_CHANGE);
    let granted = vault
        .service
        .add_grant(&alice, &stored.id, GrantTarget::AllAgents, ALICE.into())
        .await
        .expect_err("a plain member granted the team's server");
    assert_eq!(granted.to_string(), THE_TEAMS_TO_CHANGE);
    let revoked = vault
        .service
        .revoke_grant(&alice, &stored.id, &grant)
        .await
        .expect_err("a plain member revoked the team's grant");
    assert_eq!(revoked.to_string(), THE_TEAMS_TO_CHANGE);

    assert_eq!(vault.listing.calls.load(Ordering::SeqCst), listed);
    assert_eq!(stored_value(&vault, stored.id).await, "sekret");
    let kept = vault
        .bindings
        .find_by_id(&stored.id)
        .await
        .unwrap()
        .expect("kept");
    assert_eq!(kept.grants.len(), 1);
    assert_eq!(kept.grants[0].id, grant);
}

/// The right is asked with the row's change, not only before the copy.
#[tokio::test]
async fn a_right_that_ends_while_the_secret_is_copied_moves_nothing() {
    let team = TeamId::new();
    let (vault, members) = vault_of(team, None);
    let stored = stored_for_the_team(&vault, team).await;
    *vault.bindings.1.during_copy.lock().unwrap() =
        Some(Box::new(move || members.demote(team, ALICE)));

    assert_stays(&vault, team, ALICE, &stored, CredentialScope::Personal).await;
    // Only the copy that was not used is owed a delete.
    let owed = vault.bindings.1.owed.lock().unwrap().clone();
    assert_eq!(owed.len(), 1, "{owed:?}");
    assert_ne!(owed[0], stored.secret_path.path());
}

/// Also when the server already lies in the workspace of its new scope, so
/// that no secret is copied.
#[tokio::test]
async fn a_right_that_ends_as_a_scope_is_changed_in_place_changes_nothing() {
    let team = TeamId::new();
    let (vault, members) = vault_of(team, None);
    let stored = vault
        .service
        .store_own_mcp_server(StoreOwnMcpServer {
            scope: CredentialScope::Team { team_id: team.0 },
            ..personal(ALICE, "acme", Some("sekret"))
        })
        .await
        .expect("stored in alice's own workspace for the team");
    *vault.bindings.1.before_update.lock().unwrap() =
        Some(Box::new(move || members.demote(team, ALICE)));

    assert_stays(&vault, team, ALICE, &stored, CredentialScope::Personal).await;
}

#[tokio::test]
async fn a_server_is_moved_neither_into_nor_out_of_a_suspended_team() {
    const SUSPENDED: &str =
        "This team is suspended; a server is moved into or out of it once it is active again.";
    let team = TeamId::new();
    let vault = team_vault(team);
    let shared = stored_for_the_team(&vault, team).await;
    let own = vault
        .service
        .store_own_mcp_server(personal(ALICE, "notes", Some("sekret")))
        .await
        .expect("stored");
    vault.bindings.1.suspended.lock().unwrap().push(team);
    let listed = vault.listing.calls.load(Ordering::SeqCst);

    for (stored, actor, scope) in [
        (
            &shared,
            person_in(ALICE, team_tenant(team)),
            CredentialScope::Personal,
        ),
        (&own, alice(), CredentialScope::Team { team_id: team.0 }),
    ] {
        let refused = vault
            .service
            .update_own_mcp_server(&actor, &stored.id, to_scope(scope))
            .await
            .expect_err("a server was moved");
        assert_eq!(refused.sentence(), SUSPENDED);
        let kept = vault
            .bindings
            .find_by_id(&stored.id)
            .await
            .unwrap()
            .expect("kept");
        assert_eq!(kept.tenant_id, stored.tenant_id);
        assert_eq!(kept.updated_at, stored.updated_at);
    }
    assert_eq!(vault.listing.calls.load(Ordering::SeqCst), listed);
}

// ------------------------------------------------------------------------
// A team's server is reached by its id only in a call that acts in that
// team's workspace (Zaru ADR-0085 S5; aegis-architecture ITEM-614).

/// In any other workspace the id is answered as one that does not exist, to
/// the team's members and administrators too, and the server is not dialled.
#[tokio::test]
async fn a_teams_server_is_reached_by_its_id_only_in_the_teams_workspace() {
    use aegis_orchestrator_core::domain::credential::GrantTarget;
    let team = TeamId::new();
    let vault = team_vault(team);
    let stored = stored_for_the_team(&vault, team).await;
    let missing = CredentialBindingId::new();
    let dialled = vault.listing.calls.load(Ordering::SeqCst);
    let relabel = || UpdateOwnMcpServer {
        label: Some("Renamed".to_string()),
        ..Default::default()
    };
    let as_for = |answer: String, id: &CredentialBindingId| answer.replace(&id.to_string(), "<id>");

    for user in [ALICE, CAROL, BOB] {
        let own = person_in(user, tenant_of(user));
        assert!(
            vault
                .service
                .get_binding(&own, &stored.id)
                .await
                .expect("the vault answers")
                .is_none(),
            "{user} read it in their own workspace"
        );
        assert!(
            matches!(
                vault.service.own_mcp_tools(&own, &stored.id).await,
                Err(OwnMcpRefusal::NotFound)
            ),
            "{user} listed its tools in their own workspace"
        );
        assert!(
            matches!(
                vault
                    .service
                    .update_own_mcp_server(&own, &stored.id, relabel())
                    .await,
                Err(OwnMcpRefusal::NotFound)
            ),
            "{user} edited it in their own workspace"
        );

        let unknown = vault
            .service
            .introspect_binding(&own, &missing)
            .await
            .map(|_| ())
            .expect_err("an id that does not exist")
            .to_string();
        let unknown = as_for(unknown, &missing);
        let listed_again = vault
            .service
            .introspect_binding(&own, &stored.id)
            .await
            .map(|_| ());
        let replaced = vault
            .service
            .rotate_credential(&own, &stored.id, SensitiveString::new("fresh"))
            .await
            .map(|_| ());
        let granted = vault
            .service
            .add_grant(&own, &stored.id, GrantTarget::AllAgents, user.to_string())
            .await
            .map(|_| ());
        let removed = vault.service.revoke_binding(&own, &stored.id).await;
        for (act, answer) in [
            ("listed again", listed_again),
            ("replaced", replaced),
            ("granted", granted),
            ("removed", removed),
        ] {
            match answer {
                Ok(()) => panic!("{user}: it was {act} in their own workspace"),
                Err(e) => assert_eq!(
                    as_for(e.to_string(), &stored.id),
                    unknown,
                    "{user}: {act} is not answered as for an id that does not exist"
                ),
            }
        }
    }

    assert_eq!(
        vault.listing.calls.load(Ordering::SeqCst),
        dialled,
        "the team's server was dialled for a call outside its workspace"
    );
    assert_eq!(stored_value(&vault, stored.id).await, "sekret");
    let kept = vault
        .bindings
        .find_by_id(&stored.id)
        .await
        .unwrap()
        .expect("kept");
    assert_eq!(kept.updated_at, stored.updated_at);
    assert_eq!(kept.metadata.label, "Notes");
    assert!(kept.grants.is_empty());

    let member = person_in(BOB, team_tenant(team));
    assert!(
        vault
            .service
            .get_binding(&member, &stored.id)
            .await
            .expect("the vault answers")
            .is_some(),
        "a member does not read it in the team's workspace"
    );
    assert!(
        vault
            .service
            .own_mcp_tools(&member, &stored.id)
            .await
            .is_ok(),
        "a member does not list its tools in the team's workspace"
    );
    assert!(
        vault
            .service
            .update_own_mcp_server(&person_in(CAROL, team_tenant(team)), &stored.id, relabel())
            .await
            .is_ok(),
        "an administrator does not edit it in the team's workspace"
    );
}

// ------------------------------------------------------------------------
// A binding is stored only over the row as it was read (aegis-architecture
// ITEM-588): listing a server's tools takes as long as the server does.

/// While the server's tools are listed next, `act` changes the stored rows.
fn while_listed(vault: &Vault, act: impl FnOnce(&mut Vec<UserCredentialBinding>) + Send + 'static) {
    let bindings = vault.bindings.clone();
    *vault.listing.during.lock().unwrap() = Some(Box::new(move || {
        let mut rows = bindings.0.try_write().expect("nobody holds the rows");
        act(&mut rows);
    }));
}

#[tokio::test]
async fn a_change_made_while_a_servers_tools_are_listed_stands() {
    const NEW_URL: &str = "https://new.example.com/mcp";
    let vault = vault();
    let stored = vault
        .service
        .store_own_mcp_server(personal(ALICE, "acme", Some("sekret")))
        .await
        .expect("stored");
    let id = stored.id;
    while_listed(&vault, move |rows| {
        let row = rows.iter_mut().find(|row| row.id == id).expect("stored");
        row.metadata.service_url = Some(NEW_URL.to_string());
        row.updated_at += chrono::Duration::milliseconds(1);
    });

    vault
        .service
        .introspect_binding(&alice(), &id)
        .await
        .expect_err("the row is no longer the one that was listed");

    let kept = vault
        .bindings
        .find_by_id(&id)
        .await
        .unwrap()
        .expect("the row is kept");
    assert_eq!(kept.metadata.service_url.as_deref(), Some(NEW_URL));
}

/// Who loses to another change reads that, and not that the vault is down.
#[tokio::test]
async fn an_edit_that_lost_to_another_change_says_so() {
    let vault = vault();
    let stored = vault
        .service
        .store_own_mcp_server(personal(ALICE, "acme", Some("sekret")))
        .await
        .expect("stored");
    let id = stored.id;
    while_listed(&vault, move |rows| {
        let row = rows.iter_mut().find(|row| row.id == id).expect("stored");
        row.metadata.label = "Renamed".to_string();
        row.updated_at += chrono::Duration::milliseconds(1);
    });

    let refused = vault
        .service
        .update_own_mcp_server(
            &alice(),
            &id,
            UpdateOwnMcpServer {
                url: Some("https://new.example.com/mcp".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect_err("the row is no longer the one that was read");

    assert_eq!(
        refused.sentence(),
        "This credential was changed or deleted meanwhile. Look at it again before you change it."
    );
}

/// So does who moves a server that was changed or deleted meanwhile, and it
/// stays where the other change left it.
#[tokio::test]
async fn a_move_that_lost_to_another_change_says_so() {
    for deleted in [false, true] {
        let team = TeamId::new();
        let vault = team_vault(team);
        let stored = stored_for_the_team(&vault, team).await;
        let id = stored.id;
        while_listed(&vault, move |rows| {
            if deleted {
                rows.retain(|row| row.id != id);
                return;
            }
            let row = rows.iter_mut().find(|row| row.id == id).expect("stored");
            row.metadata.label = "Renamed".to_string();
            row.updated_at += chrono::Duration::milliseconds(1);
        });

        let refused = vault
            .service
            .update_own_mcp_server(
                &person_in(ALICE, team_tenant(team)),
                &id,
                to_scope(CredentialScope::Personal),
            )
            .await
            .expect_err("the row is no longer the one that was read");

        assert!(
            matches!(refused, OwnMcpRefusal::ChangedMeanwhile),
            "deleted {deleted}: {refused:?}"
        );
        let kept = vault.bindings.find_by_id(&id).await.unwrap();
        assert_eq!(kept.is_none(), deleted);
        if let Some(kept) = kept {
            assert_eq!(kept.tenant_id, stored.tenant_id);
            assert_eq!(kept.metadata.label, "Renamed");
        }
        assert!(vault.bindings.1.owed.lock().unwrap().is_empty());
    }
}

/// A new token is written only for the server it was listed with.
#[tokio::test]
async fn a_change_made_while_a_new_token_is_listed_stands_and_the_old_token_stays() {
    const NEW_URL: &str = "https://new.example.com/mcp";
    let vault = vault();
    let stored = vault
        .service
        .store_own_mcp_server(personal(ALICE, "acme", Some("sekret")))
        .await
        .expect("stored");
    let id = stored.id;
    while_listed(&vault, move |rows| {
        let row = rows.iter_mut().find(|row| row.id == id).expect("stored");
        row.metadata.service_url = Some(NEW_URL.to_string());
        row.updated_at += chrono::Duration::milliseconds(1);
    });

    vault
        .service
        .rotate_credential(&alice(), &id, SensitiveString::new("fresh"))
        .await
        .expect_err("the row is no longer the one that was listed");

    let kept = vault
        .bindings
        .find_by_id(&id)
        .await
        .unwrap()
        .expect("the row is kept");
    assert_eq!(kept.metadata.service_url.as_deref(), Some(NEW_URL));
    assert!(kept.metadata.secret_replaced_at.is_none());
    assert_eq!(stored_value(&vault, id).await, "sekret");
}

#[tokio::test]
async fn a_server_deleted_while_its_tools_are_listed_stays_deleted() {
    let vault = vault();
    let stored = vault
        .service
        .store_own_mcp_server(personal(ALICE, "acme", Some("sekret")))
        .await
        .expect("stored");
    let id = stored.id;
    while_listed(&vault, move |rows| rows.retain(|row| row.id != id));

    vault
        .service
        .introspect_binding(&alice(), &id)
        .await
        .expect_err("the row is gone");

    assert!(
        vault.bindings.find_by_id(&id).await.unwrap().is_none(),
        "the deleted server came back"
    );
}

#[tokio::test]
async fn a_token_is_written_only_while_the_right_to_replace_it_holds() {
    let team = TeamId::new();
    let (vault, members) = vault_of(team, None);
    let stored = stored_for_the_team(&vault, team).await;
    *vault.listing.during.lock().unwrap() = Some(Box::new(move || members.demote(team, ALICE)));

    let refused = vault
        .service
        .rotate_credential(
            &person_in(ALICE, team_tenant(team)),
            &stored.id,
            SensitiveString::new("fresh"),
        )
        .await
        .expect_err("the right ended before the token was written");

    assert_eq!(refused.to_string(), THE_TEAMS_TO_CHANGE);
    assert_eq!(stored_value(&vault, stored.id).await, "sekret");
}

/// Listing the tools again records what they are and is no change of the
/// server, so it never refuses an edit that is under way.
#[tokio::test]
async fn listing_a_servers_tools_again_is_no_change_of_the_server() {
    let vault = vault();
    let stored = vault
        .service
        .store_own_mcp_server(personal(ALICE, "acme", Some("sekret")))
        .await
        .expect("stored");
    *vault.listing.answer.lock().unwrap() = Ok(tools(5));

    vault
        .service
        .introspect_binding(&alice(), &stored.id)
        .await
        .expect("listed");

    let kept = vault
        .bindings
        .find_by_id(&stored.id)
        .await
        .unwrap()
        .expect("kept");
    assert_eq!(kept.metadata.reach.and_then(|r| r.tool_count), Some(5));
    assert_eq!(kept.updated_at, stored.updated_at);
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
        err.to_string()
            .starts_with("Paste the token the server gave you"),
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

// A connection that is a person's alone and lies in a team's workspace is
// moved to their own by their own act (Zaru ADR-0085 S9).

/// Alice's own server, kept for herself alone in the team's workspace.
async fn hers_in_the_team(vault: &Vault, team: TeamId) -> UserCredentialBinding {
    vault
        .service
        .store_own_mcp_server(personal_in(&team_tenant(team), "acme"))
        .await
        .expect("a member keeps a server for herself in the team")
}

fn credential_error(e: &anyhow::Error) -> &CredentialError {
    e.downcast_ref()
        .unwrap_or_else(|| panic!("not a refusal of the vault: {e}"))
}

#[tokio::test]
async fn a_person_moves_what_is_theirs_alone_from_a_team_to_their_own_workspace() {
    let team = TeamId::new();
    let vault = team_vault(team);
    let stored = hers_in_the_team(&vault, team).await;
    let value = stored_value(&vault, stored.id).await;

    let moved = vault
        .service
        .move_to_own_workspace(&person_in(ALICE, team_tenant(team)), &stored.id, &[])
        .await
        .expect("its owner moves it");

    assert_eq!(moved.moved_from, team_tenant(team));
    assert_eq!(moved.binding.id, stored.id);
    assert_eq!(moved.binding.tenant_id, tenant_of(ALICE));
    assert_eq!(moved.binding.scope, CredentialScope::Personal);
    assert_eq!(moved.binding.provider, stored.provider);
    assert_eq!(
        listed(&vault, &tenant_of(ALICE), ALICE).await,
        vec![stored.id]
    );
    assert!(listed(&vault, &team_tenant(team), ALICE).await.is_empty());
    assert_eq!(stored_value(&vault, stored.id).await, value);
    assert_eq!(
        *vault.bindings.1.owed.lock().unwrap(),
        vec![stored.secret_path.path().to_string()],
        "the old secret alone is owed a delete"
    );
}

/// Nobody else moves it, whatever they administer, and an operator does not
/// either: each is answered as for an id that does not exist.
#[tokio::test]
async fn nobody_but_its_owner_moves_a_connection_out_of_the_team() {
    let team = TeamId::new();
    let vault = team_vault(team);
    let stored = hers_in_the_team(&vault, team).await;
    for actor in [
        person_in(CAROL, team_tenant(team)),
        person_in(BOB, team_tenant(team)),
        CredentialActor::Operator { may_write: true },
    ] {
        let refused = vault
            .service
            .move_to_own_workspace(&actor, &stored.id, &[])
            .await
            .expect_err("somebody else moved it");
        assert!(
            refused.to_string().contains("not found"),
            "{actor:?}: {refused}"
        );
        assert!(vault.service.named_by(&actor, &stored.id).await.is_err());
    }
    assert_eq!(
        listed(&vault, &team_tenant(team), ALICE).await,
        vec![stored.id]
    );
}

/// What a team shares, and what is in the person's own workspace already, is
/// not moved by this.
#[tokio::test]
async fn only_what_is_the_persons_alone_in_a_team_is_moved() {
    let team = TeamId::new();
    let vault = team_vault(team);
    let shared = stored_for_the_team(&vault, team).await;
    let own = vault
        .service
        .store_own_mcp_server(personal(ALICE, "acme", Some("sekret")))
        .await
        .expect("stored");
    for (id, tenant) in [(shared.id, team_tenant(team)), (own.id, tenant_of(ALICE))] {
        let refused = vault
            .service
            .move_to_own_workspace(&person_in(ALICE, tenant.clone()), &id, &[])
            .await
            .expect_err("it was moved");
        assert!(
            matches!(credential_error(&refused), CredentialError::NotMovable),
            "{refused}"
        );
        let kept = vault.bindings.find_by_id(&id).await.unwrap().expect("kept");
        assert_eq!(kept.tenant_id, tenant);
    }
    assert!(vault.bindings.1.owed.lock().unwrap().is_empty());
}

/// The person is told first what names it: a move that was not told of all
/// of it is refused with the list, and nothing is written.
#[tokio::test]
async fn a_move_is_refused_while_something_untold_names_the_connection() {
    let team = TeamId::new();
    let vault = team_vault(team);
    let stored = hers_in_the_team(&vault, team).await;
    let person = person_in(ALICE, team_tenant(team));
    let thing = |name: &str| Named {
        id: uuid::Uuid::new_v4(),
        name: name.to_string(),
    };
    let named = NamedBy {
        profiles: vec![thing("Research")],
        repositories: vec![thing("site")],
        schedules: vec![thing("Every morning")],
    };
    *vault.bindings.1.named.lock().unwrap() = named.clone();
    let all = vec![
        named.profiles[0].id,
        named.repositories[0].id,
        named.schedules[0].id,
    ];

    assert_eq!(
        vault.service.named_by(&person, &stored.id).await.unwrap(),
        named
    );
    for told in [&all[..0], &all[..2]] {
        let refused = vault
            .service
            .move_to_own_workspace(&person, &stored.id, told)
            .await
            .expect_err("moved without a word of what names it");
        assert!(
            matches!(credential_error(&refused), CredentialError::NamedByMore(more) if *more == named),
            "{refused}"
        );
    }
    assert!(vault.bindings.1.owed.lock().unwrap().is_empty());

    vault
        .service
        .move_to_own_workspace(&person, &stored.id, &all)
        .await
        .expect("told of all of it");
}

#[tokio::test]
async fn a_server_whose_name_is_taken_in_the_own_workspace_is_not_moved() {
    let team = TeamId::new();
    let vault = team_vault(team);
    let stored = hers_in_the_team(&vault, team).await;
    vault
        .service
        .store_own_mcp_server(personal(ALICE, "acme", Some("sekret")))
        .await
        .expect("the same name in another workspace");

    let refused = vault
        .service
        .move_to_own_workspace(&person_in(ALICE, team_tenant(team)), &stored.id, &[])
        .await
        .expect_err("two servers of one name");

    assert_eq!(
        refused
            .downcast_ref::<OwnMcpRefusal>()
            .expect("the refusal is one a person reads")
            .sentence(),
        duplicate_name_refusal("acme", "Notes")
    );
    assert!(vault.bindings.1.owed.lock().unwrap().is_empty());
}

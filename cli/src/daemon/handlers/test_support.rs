// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Fixtures for handler tests that drive routes through the daemon's real
//! request-authentication stack (`router::apply_request_auth_layers`):
//! `iam_auth_middleware` resolving a bearer token to a `UserIdentity` and its
//! JWT scopes, then `tenant_context_middleware` resolving the tenant, served
//! on a loopback listener and called over HTTP.

use std::collections::HashMap;
use std::sync::Arc;

use aegis_orchestrator_core::domain::iam::{
    AegisRole, IamError, IdentityKind, IdentityProvider, IdentityRealm, UserIdentity,
    ValidatedIdentityToken, ZaruTier,
};
use aegis_orchestrator_core::domain::repository::{RepositoryError, TenantRepository};
use aegis_orchestrator_core::domain::shared_kernel::TenantId;
use aegis_orchestrator_core::domain::team::{
    Membership, MembershipRepository, MembershipRole, MembershipStatus, Team, TeamId,
    TeamRepository, TeamSlug,
};
use aegis_orchestrator_core::domain::tenancy::{Tenant, TenantStatus};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::presentation::tenant_middleware::TenantMiddlewareState;
use async_trait::async_trait;
use axum::Router;

use crate::daemon::router::apply_request_auth_layers;

/// Resolves a bearer token to a fixed identity, `scope` claim and any further
/// raw claims (`azp`, `consumer_sub`), the way `StandardIamService` resolves
/// a validated JWT. Unknown tokens fail validation.
pub(crate) struct TokenTableIdentityProvider {
    entries: HashMap<String, (UserIdentity, String, serde_json::Value)>,
}

#[async_trait::async_trait]
impl IdentityProvider for TokenTableIdentityProvider {
    async fn validate_token(&self, raw_jwt: &str) -> Result<ValidatedIdentityToken, IamError> {
        let (identity, scopes, extra) =
            self.entries
                .get(raw_jwt)
                .cloned()
                .ok_or_else(|| IamError::MissingClaim {
                    claim: "sub".to_string(),
                })?;
        let mut raw_claims = serde_json::json!({ "scope": scopes });
        if let (Some(raw), Some(extra)) = (raw_claims.as_object_mut(), extra.as_object()) {
            for (k, v) in extra {
                raw.insert(k.clone(), v.clone());
            }
        }
        Ok(ValidatedIdentityToken {
            identity,
            issued_at: chrono::Utc::now(),
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(10),
            raw_claims,
        })
    }
    fn resolve_tier(&self, _token: &ValidatedIdentityToken) -> Result<ZaruTier, IamError> {
        Ok(ZaruTier::Free)
    }
    fn resolve_role(&self, _token: &ValidatedIdentityToken) -> Result<AegisRole, IamError> {
        Err(IamError::MissingClaim {
            claim: "aegis_role".to_string(),
        })
    }
    fn known_realms(&self) -> Vec<IdentityRealm> {
        Vec::new()
    }
}

/// A provider for `(bearer token, identity, space-separated scopes)` rows.
pub(crate) fn identity_provider(
    entries: &[(&str, UserIdentity, &str)],
) -> Arc<dyn IdentityProvider> {
    Arc::new(TokenTableIdentityProvider {
        entries: entries
            .iter()
            .map(|(token, id, scopes)| {
                (
                    token.to_string(),
                    (id.clone(), scopes.to_string(), serde_json::Value::Null),
                )
            })
            .collect(),
    })
}

/// A provider for `(bearer token, identity, space-separated scopes, further
/// raw claims)` rows: the claims a real token carries beside its identity,
/// such as `azp` and `consumer_sub` (AEGIS ADR-129 D13).
pub(crate) fn identity_provider_with_claims(
    entries: &[(&str, UserIdentity, &str, serde_json::Value)],
) -> Arc<dyn IdentityProvider> {
    Arc::new(TokenTableIdentityProvider {
        entries: entries
            .iter()
            .map(|(token, id, scopes, extra)| {
                (
                    token.to_string(),
                    (id.clone(), scopes.to_string(), extra.clone()),
                )
            })
            .collect(),
    })
}

pub(crate) fn operator(role: AegisRole) -> UserIdentity {
    UserIdentity {
        sub: format!("op-{}", role.as_claim_str()),
        realm_slug: "aegis-system".into(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::Operator { aegis_role: role },
    }
}

/// A Free-tier consumer whose per-user tenant is `u-{sub without dashes}`.
pub(crate) fn consumer(sub: &str) -> UserIdentity {
    UserIdentity {
        sub: sub.into(),
        realm_slug: "zaru-consumer".into(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::ConsumerUser {
            zaru_tier: ZaruTier::Free,
            tenant_id: TenantId::for_consumer_user(sub).expect("per-user tenant id"),
        },
    }
}

pub(crate) fn tenant_user(sub: &str, tenant_slug: &str) -> UserIdentity {
    UserIdentity {
        sub: sub.into(),
        realm_slug: format!("tenant-{tenant_slug}"),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::TenantUser {
            tenant_slug: tenant_slug.into(),
        },
    }
}

pub(crate) fn service_account() -> UserIdentity {
    UserIdentity {
        sub: "svc-sub".into(),
        realm_slug: "aegis-system".into(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::ServiceAccount {
            client_id: "aegis-temporal-worker".into(),
        },
    }
}

/// A tenant registry in which every tenant exists and is active, so an
/// administrator's `X-Aegis-Tenant` names one (ADR-056).
pub(crate) struct EveryTenantActive;

#[async_trait]
impl TenantRepository for EveryTenantActive {
    async fn find_by_slug(&self, slug: &TenantId) -> Result<Option<Tenant>, RepositoryError> {
        let name = slug.as_str().to_string();
        let tenant = Tenant::new(slug.clone(), name.clone(), name.clone(), name);
        Ok(Some(tenant))
    }
    async fn find_all_active(&self) -> Result<Vec<Tenant>, RepositoryError> {
        unimplemented!("not read here")
    }
    async fn insert(&self, _: &Tenant) -> Result<(), RepositoryError> {
        unimplemented!("not written here")
    }
    async fn update_status(&self, _: &TenantId, _: &TenantStatus) -> Result<(), RepositoryError> {
        unimplemented!("not written here")
    }
}

/// Serve `router` beneath the daemon's authentication stack on a loopback
/// port and return its base URL. `iam` of `None` reproduces a node
/// configured without `spec.iam`, where no authentication layer is mounted.
pub(crate) async fn serve(
    router: Router,
    iam: Option<Arc<dyn IdentityProvider>>,
    membership_repo: Option<Arc<dyn MembershipRepository>>,
) -> String {
    serve_with_teams(router, iam, membership_repo, None).await
}

/// [`serve`] with the team aggregate wired into the tenant middleware, so a
/// person's `X-Tenant-Id: t-{uuid}` switches the request to that team's
/// tenant when they are an active member of it (ADR-111).
pub(crate) async fn serve_with_teams(
    router: Router,
    iam: Option<Arc<dyn IdentityProvider>>,
    membership_repo: Option<Arc<dyn MembershipRepository>>,
    team_repo: Option<Arc<dyn TeamRepository>>,
) -> String {
    let app = apply_request_auth_layers(
        router,
        TenantMiddlewareState {
            team_repo,
            membership_repo,
            event_bus: Arc::new(EventBus::new(16)),
            team_access: Default::default(),
            tenant_repo: Some(Arc::new(EveryTenantActive)),
        },
        iam,
        None,
        None,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener address");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve router under test");
    });
    format!("http://{addr}")
}

/// [`serve`] with `store` as the record of CLI sign-ins, so a call on a
/// revoked one is refused (security-audits/018).
pub(crate) async fn serve_with_cli_sessions(
    router: Router,
    iam: Option<Arc<dyn IdentityProvider>>,
    store: Arc<crate::daemon::handlers::test_mcp_connections::Connections>,
) -> String {
    let app = apply_request_auth_layers(
        router,
        TenantMiddlewareState {
            team_repo: None,
            membership_repo: None,
            event_bus: Arc::new(EventBus::new(16)),
            team_access: Default::default(),
            tenant_repo: Some(Arc::new(EveryTenantActive)),
        },
        iam,
        None,
        Some(store),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener address");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve router under test");
    });
    format!("http://{addr}")
}

/// [`serve`], with each request's socket peer attached as the daemon's
/// listener attaches it (`ConnectInfo<SocketAddr>`).
pub(crate) async fn serve_connected(
    router: Router,
    iam: Option<Arc<dyn IdentityProvider>>,
) -> String {
    let app = apply_request_auth_layers(
        router,
        TenantMiddlewareState {
            team_repo: None,
            membership_repo: None,
            event_bus: Arc::new(EventBus::new(16)),
            team_access: Default::default(),
            tenant_repo: Some(Arc::new(EveryTenantActive)),
        },
        iam,
        None,
        None,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener address");
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .expect("serve router under test");
    });
    format!("http://{addr}")
}

/// Send one request and return its status and JSON body (`Null` when the
/// body is not JSON).
pub(crate) async fn send(
    base: &str,
    method: &reqwest::Method,
    path: &str,
    body: &Option<serde_json::Value>,
    bearer: Option<&str>,
) -> (u16, serde_json::Value) {
    let mut req = reqwest::Client::new().request(method.clone(), format!("{base}{path}"));
    if let Some(token) = bearer {
        req = req.bearer_auth(token);
    }
    if let Some(json) = body {
        req = req.json(json);
    }
    let resp = req.send().await.expect("loopback request");
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    (
        status,
        serde_json::from_str(&text).unwrap_or(serde_json::Value::Null),
    )
}

/// Send one request and return its status, its headers and its JSON body
/// (`Null` when the body is not JSON).
pub(crate) async fn send_with_headers(
    base: &str,
    method: &reqwest::Method,
    path: &str,
    body: &Option<serde_json::Value>,
    bearer: Option<&str>,
) -> (u16, reqwest::header::HeaderMap, serde_json::Value) {
    let mut req = reqwest::Client::new().request(method.clone(), format!("{base}{path}"));
    if let Some(token) = bearer {
        req = req.bearer_auth(token);
    }
    if let Some(json) = body {
        req = req.json(json);
    }
    let resp = req.send().await.expect("loopback request");
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let text = resp.text().await.unwrap_or_default();
    (
        status,
        headers,
        serde_json::from_str(&text).unwrap_or(serde_json::Value::Null),
    )
}

/// A team repository holding `0`.
pub(crate) struct Teams(pub(crate) Vec<Team>);

#[async_trait]
impl TeamRepository for Teams {
    async fn save(&self, _: &Team) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn find_by_id(&self, id: &TeamId) -> Result<Option<Team>, RepositoryError> {
        Ok(self.0.iter().find(|t| &t.id == id).cloned())
    }
    async fn find_by_slug(&self, slug: &TeamSlug) -> Result<Option<Team>, RepositoryError> {
        Ok(self.0.iter().find(|t| &t.slug == slug).cloned())
    }
    async fn find_by_owner(&self, owner: &str) -> Result<Vec<Team>, RepositoryError> {
        Ok(self
            .0
            .iter()
            .filter(|t| t.owner_user_id == owner)
            .cloned()
            .collect())
    }
    async fn find_by_tenant_id(&self, tenant: &TenantId) -> Result<Option<Team>, RepositoryError> {
        Ok(self.0.iter().find(|t| &t.tenant_id == tenant).cloned())
    }
    async fn delete(&self, _: &TeamId) -> Result<(), RepositoryError> {
        Ok(())
    }
}

/// A membership repository holding `0`.
pub(crate) struct Memberships(pub(crate) Vec<Membership>);

#[async_trait]
impl MembershipRepository for Memberships {
    async fn save(&self, _: &Membership) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn find_by_team(&self, team: &TeamId) -> Result<Vec<Membership>, RepositoryError> {
        Ok(self
            .0
            .iter()
            .filter(|m| &m.team_id == team)
            .cloned()
            .collect())
    }
    async fn find_by_user(&self, user: &str) -> Result<Vec<Membership>, RepositoryError> {
        Ok(self
            .0
            .iter()
            .filter(|m| m.user_id == user)
            .cloned()
            .collect())
    }
    async fn find_active_for_user(&self, user: &str) -> Result<Vec<Membership>, RepositoryError> {
        Ok(self
            .find_by_user(user)
            .await?
            .into_iter()
            .filter(|m| m.status == MembershipStatus::Active)
            .collect())
    }
    async fn find_active_team_tenants_for_user(
        &self,
        _: &str,
    ) -> Result<Vec<String>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn is_active_member(&self, user: &str, team: &TeamId) -> Result<bool, RepositoryError> {
        Ok(self.0.iter().any(|m| {
            &m.team_id == team && m.user_id == user && m.status == MembershipStatus::Active
        }))
    }
    async fn count_active(&self, team: &TeamId) -> Result<u32, RepositoryError> {
        Ok(self.find_by_team(team).await?.len() as u32)
    }
    async fn revoke(&self, _: &TeamId, _: &str) -> Result<(), RepositoryError> {
        Ok(())
    }
}

/// A membership repository that a test changes while it is asked.
pub(crate) struct ChangingMemberships {
    members: parking_lot::Mutex<Vec<Membership>>,
    unreadable: std::sync::atomic::AtomicBool,
}

impl ChangingMemberships {
    pub(crate) fn new(memberships: Vec<Membership>) -> Self {
        Self {
            members: parking_lot::Mutex::new(memberships),
            unreadable: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn now(&self) -> Memberships {
        Memberships(self.members.lock().clone())
    }

    /// Whether somebody is a member is answered with an error from now on.
    pub(crate) fn stop_answering(&self) {
        self.unreadable
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// `user` has `role` in each of their teams from now on.
    pub(crate) fn change_role(&self, user: &str, role: MembershipRole) {
        for membership in self.members.lock().iter_mut() {
            if membership.user_id == user {
                membership.role = role;
            }
        }
    }

    /// `user` is a member of no team from now on.
    pub(crate) fn leave(&self, user: &str) {
        self.members
            .lock()
            .retain(|membership| membership.user_id != user);
    }
}

#[async_trait]
impl MembershipRepository for ChangingMemberships {
    async fn save(&self, _: &Membership) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn find_by_team(&self, team: &TeamId) -> Result<Vec<Membership>, RepositoryError> {
        self.now().find_by_team(team).await
    }
    async fn find_by_user(&self, user: &str) -> Result<Vec<Membership>, RepositoryError> {
        self.now().find_by_user(user).await
    }
    async fn find_active_for_user(&self, user: &str) -> Result<Vec<Membership>, RepositoryError> {
        self.now().find_active_for_user(user).await
    }
    async fn find_active_team_tenants_for_user(
        &self,
        user: &str,
    ) -> Result<Vec<String>, RepositoryError> {
        self.now().find_active_team_tenants_for_user(user).await
    }
    async fn is_active_member(&self, user: &str, team: &TeamId) -> Result<bool, RepositoryError> {
        if self.unreadable.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(RepositoryError::Database(
                "the store does not answer".to_string(),
            ));
        }
        self.now().is_active_member(user, team).await
    }
    async fn count_active(&self, team: &TeamId) -> Result<u32, RepositoryError> {
        self.now().count_active(team).await
    }
    async fn revoke(&self, _: &TeamId, _: &str) -> Result<(), RepositoryError> {
        Ok(())
    }
}

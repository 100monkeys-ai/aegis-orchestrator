// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A SEAL session attested with `X-Tenant-Id` acts in the team tenant the
//! header names, by the tenant middleware's own ADR-111 decision (AEGIS
//! ADR-111; Zaru ADR-0085 W3).
//!
//! Zaru Web sends a team-workspace conversation's tenant as `X-Tenant-Id` on
//! the turn's `/v1/seal/attest`. That route is exempt from the tenant
//! middleware, so before this the header was never read and the session was
//! attested in the person's own tenant. Each test runs the route's own steps
//! in its order: the team switch ([`attest_team_tenant`]), then the binding
//! ([`attest_binding`]). A refusal is compared with what the tenant
//! middleware answers the same caller and header on a daemon route served
//! through the real authentication stack.

use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::IntoResponse;
use serde_json::{json, Value};

use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
use aegis_orchestrator_core::domain::repository::RepositoryError;
use aegis_orchestrator_core::domain::team::{
    Membership, MembershipRepository, MembershipRole, MembershipStatus, Team, TeamEvent, TeamId,
    TeamRepository, TeamSlug, TeamStatus,
};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::{DomainEvent, EventBus};
use aegis_orchestrator_core::presentation::tenant_middleware::TenantMiddlewareState;

use super::{attest_binding, attest_team_tenant, AttestCaller, HttpAttestationRequest};
use crate::daemon::handlers::test_support::{identity_provider, serve_with_teams};

const MEMBER: &str = "4c1d0000-team-member";
const OUTSIDER: &str = "9e2f0000-not-a-member";

struct Teams(Vec<Team>);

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

struct Memberships(Vec<Membership>);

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

/// One team, `MEMBER` its active member, and a suspended colony `MEMBER`
/// also belongs to; `OUTSIDER` belongs to none.
struct World {
    team: Team,
    suspended: Team,
    switch: TenantMiddlewareState,
    teams: Arc<dyn TeamRepository>,
    memberships: Arc<dyn MembershipRepository>,
}

fn world() -> World {
    let team =
        Team::provision("Platform".into(), MEMBER.into(), TenantTier::Business).expect("a team");
    let mut suspended =
        Team::provision("Lapsed".into(), MEMBER.into(), TenantTier::Business).expect("a team");
    suspended.status = TeamStatus::Suspended;
    let teams: Arc<dyn TeamRepository> = Arc::new(Teams(vec![team.clone(), suspended.clone()]));
    let memberships: Arc<dyn MembershipRepository> = Arc::new(Memberships(vec![
        Membership::new_active(team.id, MEMBER.into(), MembershipRole::Member),
        Membership::new_active(suspended.id, MEMBER.into(), MembershipRole::Member),
    ]));
    World {
        switch: TenantMiddlewareState {
            team_repo: Some(teams.clone()),
            membership_repo: Some(memberships.clone()),
            event_bus: Arc::new(EventBus::new(16)),
            team_access: Default::default(),
        },
        team,
        suspended,
        teams,
        memberships,
    }
}

fn consumer(sub: &str) -> UserIdentity {
    UserIdentity {
        sub: sub.to_string(),
        realm_slug: "zaru-consumer".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::ConsumerUser {
            zaru_tier: ZaruTier::Pro,
            tenant_id: TenantId::for_consumer_user(sub).unwrap(),
        },
    }
}

fn caller(sub: &str) -> AttestCaller {
    AttestCaller {
        identity: consumer(sub),
        escalation: None,
        key_workspace: None,
    }
}

/// The attest body as Zaru Web's turn sends it: a conversation's key and
/// context, no tenant and no execution.
fn turn_body() -> HttpAttestationRequest {
    serde_json::from_value(json!({
        "workload_id": "zaru:conversation-1",
        "security_context": "zaru-pro",
        "public_key": "k",
    }))
    .expect("the turn's body parses")
}

fn naming(tenant: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("x-tenant-id", HeaderValue::from_str(tenant).unwrap());
    headers
}

fn no_lookup() -> impl FnOnce(
    aegis_orchestrator_core::domain::shared_kernel::ExecutionId,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<TenantId, ()>> + Send>,
> {
    |_| Box::pin(async { panic!("no execution_id is sent, so no lookup runs") })
}

/// The route's steps in its order: the team switch, then the binding. A
/// refusal is answered as the route answers it: status and JSON body.
async fn attested_tenant(
    world: &World,
    caller: &AttestCaller,
    headers: &HeaderMap,
) -> Result<TenantId, (u16, Value)> {
    let acting = match attest_team_tenant(
        &world.switch,
        Some(caller),
        &axum::http::Method::POST,
        "/v1/seal/attest",
        headers,
    )
    .await
    {
        Ok(acting) => acting,
        Err(refusal) => {
            let response = refusal.into_response();
            let status = response.status().as_u16();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            return Err((status, serde_json::from_slice(&bytes).unwrap()));
        }
    };
    let binding = attest_binding(no_lookup(), Some(caller), acting.as_ref(), &turn_body())
        .await
        .expect("the binding resolves");
    Ok(binding.tenant_id)
}

/// What the tenant middleware answers `sub` naming `tenant` in
/// `X-Tenant-Id` on an ordinary daemon route: the tenant it resolved, or its
/// refusal's status and body.
async fn middleware_answer(world: &World, sub: &str, tenant: &str) -> (u16, Value) {
    let router = axum::Router::new().route(
        "/v1/probe",
        axum::routing::get(|axum::Extension(t): axum::Extension<TenantId>| async move {
            axum::Json(json!({ "tenant": t.as_str() }))
        }),
    );
    let base = serve_with_teams(
        router,
        Some(identity_provider(&[("bearer", consumer(sub), "")])),
        Some(world.memberships.clone()),
        Some(world.teams.clone()),
    )
    .await;
    let response = reqwest::Client::new()
        .get(format!("{base}/v1/probe"))
        .bearer_auth("bearer")
        .header("X-Tenant-Id", tenant)
        .send()
        .await
        .expect("loopback request");
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

/// Zaru ADR-0085 W3: a member's turn in a team-workspace conversation is
/// attested in the team's tenant, the tenant the middleware resolves for the
/// same header, and the switch is audited as the middleware audits it.
#[tokio::test]
async fn a_members_attest_naming_the_team_acts_in_the_teams_tenant_and_is_audited() {
    let world = world();
    let mut events = world.switch.event_bus.subscribe();
    let slug = world.team.slug.as_str().to_string();

    let tenant = attested_tenant(&world, &caller(MEMBER), &naming(&slug))
        .await
        .unwrap_or_else(|(status, body)| panic!("the member was refused {status}: {body}"));

    assert_eq!(
        tenant, world.team.tenant_id,
        "the session was not attested in the team's tenant"
    );
    let (status, body) = middleware_answer(&world, MEMBER, &slug).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["tenant"], tenant.as_str());
    match events.try_recv() {
        Ok(DomainEvent::Team(TeamEvent::TenantContextSwitched {
            caller_user_id,
            from_tenant_id,
            to_tenant_id,
            via_header,
            ..
        })) => {
            assert_eq!(caller_user_id, MEMBER);
            assert_eq!(from_tenant_id, TenantId::for_consumer_user(MEMBER).unwrap());
            assert_eq!(to_tenant_id, world.team.tenant_id);
            assert_eq!(via_header, "X-Tenant-Id");
        }
        other => panic!("the switch was not audited: {other:?}"),
    }
}

/// ADR-111: a caller who is not an active member of the team is refused 403
/// exactly as the middleware refuses them, and never attested in their own
/// tenant; a value that is not a team is refused as the middleware refuses
/// it.
#[tokio::test]
async fn a_non_member_or_a_value_that_is_not_a_team_is_refused_as_the_middleware_refuses_it() {
    let world = world();
    let slug = world.team.slug.as_str().to_string();
    let someone_elses = TenantId::for_consumer_user(MEMBER).unwrap();

    for (who, sub, tenant) in [
        ("a non-member naming the team", OUTSIDER, slug.as_str()),
        (
            "a person naming another person's tenant",
            OUTSIDER,
            someone_elses.as_str(),
        ),
    ] {
        let refused = attested_tenant(&world, &caller(sub), &naming(tenant)).await;
        let (status, body) = match refused {
            Err(answer) => answer,
            Ok(tenant) => panic!("{who} was attested in {tenant}"),
        };
        assert_eq!(status, 403, "{who}: {body}");
        assert_eq!(
            (status, body),
            middleware_answer(&world, sub, tenant).await,
            "{who}: the attest route did not answer as the tenant middleware"
        );
    }
}

/// ADR-111: a member naming a suspended colony is refused 402 exactly as
/// the middleware's suspension gate refuses them (the same status and body),
/// and never attested in the colony or in their own tenant.
#[tokio::test]
async fn a_member_naming_a_suspended_team_is_refused_as_the_middleware_refuses_it() {
    let world = world();
    let slug = world.suspended.slug.as_str().to_string();
    let (status, body) = match attested_tenant(&world, &caller(MEMBER), &naming(&slug)).await {
        Err(answer) => answer,
        Ok(tenant) => panic!("a member of a suspended colony was attested in {tenant}"),
    };
    assert_eq!(status, 402, "{body}");
    assert_eq!(
        (status, body),
        middleware_answer(&world, MEMBER, &slug).await,
        "the attest route did not answer as the middleware's suspension gate"
    );
}

/// With no header, the turn of a personal-workspace conversation is attested
/// in the person's own tenant, as before.
#[tokio::test]
async fn without_the_header_the_session_is_the_persons_own_tenant() {
    let world = world();
    let tenant = attested_tenant(&world, &caller(MEMBER), &HeaderMap::new())
        .await
        .unwrap_or_else(|(status, body)| panic!("refused {status}: {body}"));
    assert_eq!(tenant, TenantId::for_consumer_user(MEMBER).unwrap());
}

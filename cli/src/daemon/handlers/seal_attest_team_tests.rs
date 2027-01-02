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

use axum::http::{HeaderMap, HeaderValue};
use axum::response::IntoResponse;
use serde_json::{json, Value};

use aegis_orchestrator_core::domain::iam::{
    AegisRole, IdentityKind, RealmKind, UserIdentity, ZaruTier,
};
use aegis_orchestrator_core::domain::repository::RepositoryError;
use aegis_orchestrator_core::domain::team::{
    Membership, MembershipRepository, MembershipRole, Team, TeamEvent, TeamId, TeamRepository,
    TeamSlug, TeamStatus,
};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::{DomainEvent, EventBus};
use aegis_orchestrator_core::presentation::tenant_middleware::TenantMiddlewareState;

use super::{
    attest_binding, attest_colony_refusal, attest_team_tenant, AttestBinding, AttestCaller,
    HttpAttestationRequest,
};
use crate::daemon::handlers::test_support::{
    identity_provider, serve_with_teams, Memberships, Teams,
};

const MEMBER: &str = "4c1d0000-team-member";
const OUTSIDER: &str = "9e2f0000-not-a-member";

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
            tenant_repo: None,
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

/// A response as its caller reads it: status and JSON body.
async fn answered(response: axum::response::Response) -> (u16, Value) {
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// [`attested_in`] for the turn's body.
async fn attested_tenant(
    world: &World,
    caller: &AttestCaller,
    headers: &HeaderMap,
) -> Result<TenantId, (u16, Value)> {
    attested_in(world, caller, headers, &turn_body()).await
}

/// The route's steps in its order: the team switch, the binding, then the
/// status of the team the session would act in. A refusal is answered as
/// the route answers it: status and JSON body.
async fn attested_in(
    world: &World,
    caller: &AttestCaller,
    headers: &HeaderMap,
    body: &HttpAttestationRequest,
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
        Err(refusal) => return Err(answered(refusal.into_response()).await),
    };
    let binding = attest_binding(no_lookup(), Some(caller), acting.as_ref(), body)
        .await
        .expect("the binding resolves");
    if let Some(refusal) = attest_colony_refusal(&world.switch, &binding).await {
        return Err(answered(refusal.into_response()).await);
    }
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

/// AEGIS ADR-073 §6: a registry in which every tenant is suspended.
struct EveryTenantSuspended;

#[async_trait::async_trait]
impl aegis_orchestrator_core::domain::repository::TenantRepository for EveryTenantSuspended {
    async fn find_by_slug(
        &self,
        slug: &TenantId,
    ) -> Result<Option<aegis_orchestrator_core::domain::tenancy::Tenant>, RepositoryError> {
        let name = slug.as_str().to_string();
        let mut tenant = aegis_orchestrator_core::domain::tenancy::Tenant::new(
            slug.clone(),
            name.clone(),
            name.clone(),
            name,
        );
        tenant.suspend();
        Ok(Some(tenant))
    }
    async fn find_all_active(
        &self,
    ) -> Result<Vec<aegis_orchestrator_core::domain::tenancy::Tenant>, RepositoryError> {
        unimplemented!("not read here")
    }
    async fn insert(
        &self,
        _: &aegis_orchestrator_core::domain::tenancy::Tenant,
    ) -> Result<(), RepositoryError> {
        unimplemented!("not written here")
    }
    async fn update_status(
        &self,
        _: &TenantId,
        _: &aegis_orchestrator_core::domain::tenancy::TenantStatus,
    ) -> Result<(), RepositoryError> {
        unimplemented!("not written here")
    }
}

/// No session is attested in a suspended tenant: 403 `tenant_suspended`, as
/// the tenant middleware answers it. An operator's is, and so is every
/// session of an active tenant.
#[tokio::test]
async fn no_session_is_attested_in_a_suspended_tenant_but_an_operators() {
    use aegis_orchestrator_core::domain::iam::AegisRole;
    let mut switch = world().switch;
    let person = caller(MEMBER);
    let mut binding = attest_binding(no_lookup(), Some(&person), None, &turn_body())
        .await
        .expect("the binding resolves");
    assert!(super::suspended_tenant_refusal(&switch, &binding)
        .await
        .is_none());

    switch.tenant_repo = Some(Arc::new(EveryTenantSuspended));
    let refused = super::suspended_tenant_refusal(&switch, &binding)
        .await
        .expect("the attest is refused");
    assert_eq!(refused.status().as_u16(), 403);
    let body = axum::body::to_bytes(refused.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"], "tenant_suspended", "{body}");

    binding.caller_identity_kind = Some(IdentityKind::Operator {
        aegis_role: AegisRole::Admin,
    });
    assert!(super::suspended_tenant_refusal(&switch, &binding)
        .await
        .is_none());
}

/// [`Teams`] whose read by tenant, the one a team's status is read with,
/// answers an error.
struct UnreadTeams(Teams);

#[async_trait::async_trait]
impl TeamRepository for UnreadTeams {
    async fn save(&self, team: &Team) -> Result<(), RepositoryError> {
        self.0.save(team).await
    }
    async fn find_by_id(&self, id: &TeamId) -> Result<Option<Team>, RepositoryError> {
        self.0.find_by_id(id).await
    }
    async fn find_by_slug(&self, slug: &TeamSlug) -> Result<Option<Team>, RepositoryError> {
        self.0.find_by_slug(slug).await
    }
    async fn find_by_owner(&self, owner: &str) -> Result<Vec<Team>, RepositoryError> {
        self.0.find_by_owner(owner).await
    }
    async fn find_by_tenant_id(&self, _: &TenantId) -> Result<Option<Team>, RepositoryError> {
        Err(RepositoryError::Database("down".into()))
    }
    async fn delete(&self, id: &TeamId) -> Result<(), RepositoryError> {
        self.0.delete(id).await
    }
}

/// ADR-111: while a team's status cannot be read, nothing is attested in
/// the team, for a member who names it and for a key stored in it: 500, as
/// the middleware answers.
#[tokio::test]
async fn a_team_whose_status_cannot_be_read_is_not_attested() {
    let world = world();
    let teams: Arc<dyn TeamRepository> = Arc::new(UnreadTeams(Teams(vec![world.team.clone()])));
    let world = World {
        switch: TenantMiddlewareState {
            team_repo: Some(teams.clone()),
            ..world.switch.clone()
        },
        teams,
        ..world
    };
    let slug = world.team.slug.as_str().to_string();
    let key = AttestCaller {
        key_workspace: Some(slug.clone()),
        ..caller(MEMBER)
    };
    let expected = middleware_answer(&world, MEMBER, &slug).await;
    assert_eq!(expected, (500, json!({ "error": "internal" })));
    for (who, caller, headers) in [
        ("a member", caller(MEMBER), naming(&slug)),
        ("a key", key, HeaderMap::new()),
    ] {
        match attested_tenant(&world, &caller, &headers).await {
            Err(answer) => assert_eq!(answer, expected, "{who}"),
            Ok(tenant) => panic!("{who} was attested in {tenant}"),
        }
    }
}

/// ADR-111: `GET /v1/seal/tools` resolves the team by the same function, so
/// it answers the same 500 for a member who names the team and for a key
/// stored in it.
#[tokio::test]
async fn the_tools_of_a_team_whose_status_cannot_be_read_are_not_listed() {
    let world = world();
    let switch = TenantMiddlewareState {
        team_repo: Some(Arc::new(UnreadTeams(Teams(vec![world.team.clone()])))),
        ..world.switch.clone()
    };
    let slug = world.team.slug.as_str().to_string();
    let key = AttestCaller {
        key_workspace: Some(slug.clone()),
        ..caller(MEMBER)
    };
    for (who, caller, headers) in [
        ("a member", caller(MEMBER), naming(&slug)),
        ("a key", key, HeaderMap::new()),
    ] {
        let answer = attest_team_tenant(
            &switch,
            Some(&caller),
            &axum::http::Method::GET,
            "/v1/seal/tools",
            &headers,
        )
        .await;
        match answer {
            Err(refusal) => assert_eq!(refusal.into_response().status().as_u16(), 500, "{who}"),
            Ok(tenant) => panic!("{who} was let into {tenant:?}"),
        }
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

/// ADR-111; ADR-081, Update of 2026-12-13 (aegis-architecture ITEM-346): a
/// call of a session attested into a team reads the team as the switch read
/// it: the membership, then the colony's status. A member of an active
/// team is let through; a person who is not a member, and a team that is
/// gone, are refused as not a member, whatever the colony's status; a
/// member of a suspended colony is refused as suspended.
#[tokio::test]
async fn a_sessions_call_reads_the_team_as_the_switch_reads_it() {
    use aegis_orchestrator_core::application::request_context_cache::{
        TeamSessionAccess, TeamSessionRefusal,
    };
    let world = world();
    let gone = Team::provision("Gone".into(), MEMBER.into(), TenantTier::Business)
        .expect("a team")
        .tenant_id;

    assert_eq!(
        world
            .switch
            .session_refusal(MEMBER, &world.team.tenant_id)
            .await,
        None,
        "an active member of an active team was refused"
    );
    assert_eq!(
        world
            .switch
            .session_refusal(MEMBER, &world.suspended.tenant_id)
            .await,
        Some(TeamSessionRefusal::Suspended)
    );
    for (who, tenant) in [
        ("a non-member, an active team", &world.team.tenant_id),
        (
            "a non-member, a suspended colony",
            &world.suspended.tenant_id,
        ),
        ("a team that is gone", &gone),
    ] {
        assert_eq!(
            world.switch.session_refusal(OUTSIDER, tenant).await,
            Some(TeamSessionRefusal::NotAMember),
            "{who}"
        );
    }
    assert_eq!(
        world.switch.session_refusal(MEMBER, &gone).await,
        Some(TeamSessionRefusal::NotAMember),
        "a member of other teams, a team that is gone"
    );
}

/// ADR-081, Update of 2026-12-13 (DEC-81 clause 8): the answer is remembered
/// no longer than the request path remembers it. Once what was remembered
/// is stale, a person removed from the team is refused as not a member and
/// a team suspended since is refused as suspended; while it is fresh, a
/// revoked membership is forgotten by the cache's own forgetting.
#[tokio::test]
async fn a_sessions_call_is_refused_once_the_remembered_answer_is_stale_or_forgotten() {
    use aegis_orchestrator_core::application::request_context_cache::{
        TeamAccessCache, TeamSessionAccess, TeamSessionRefusal,
    };
    let world = world();
    let team = world.team.tenant_id.clone();
    let nobody: Arc<dyn MembershipRepository> = Arc::new(Memberships(vec![]));
    let mut lapsed = world.team.clone();
    lapsed.status = TeamStatus::Suspended;
    let lapsed: Arc<dyn TeamRepository> = Arc::new(Teams(vec![lapsed]));

    // Nothing is fresh: each call reads the stores.
    let before = TenantMiddlewareState {
        team_access: Arc::new(TeamAccessCache::new(std::time::Duration::ZERO)),
        ..world.switch.clone()
    };
    assert_eq!(before.session_refusal(MEMBER, &team).await, None);
    let removed = TenantMiddlewareState {
        membership_repo: Some(nobody.clone()),
        ..before.clone()
    };
    assert_eq!(
        removed.session_refusal(MEMBER, &team).await,
        Some(TeamSessionRefusal::NotAMember),
        "a removed member was let through on a stale answer"
    );
    let suspended = TenantMiddlewareState {
        team_repo: Some(lapsed),
        ..before.clone()
    };
    assert_eq!(
        suspended.session_refusal(MEMBER, &team).await,
        Some(TeamSessionRefusal::Suspended),
        "a suspended colony was let through on a stale answer"
    );

    // Fresh: the membership is remembered as the request path remembers
    // it, and forgotten as the request path forgets it.
    assert_eq!(world.switch.session_refusal(MEMBER, &team).await, None);
    let removed = TenantMiddlewareState {
        membership_repo: Some(nobody),
        ..world.switch.clone()
    };
    assert_eq!(
        removed.session_refusal(MEMBER, &team).await,
        None,
        "the membership was not remembered for the request path's TTL"
    );
    world
        .switch
        .team_access
        .forget_member(MEMBER, &world.team.id);
    assert_eq!(
        removed.session_refusal(MEMBER, &team).await,
        Some(TeamSessionRefusal::NotAMember),
        "a forgotten membership was not read again"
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

/// `sub` as a user of `team`'s own realm.
fn of_the_teams_realm(sub: &str, team: &Team) -> UserIdentity {
    UserIdentity {
        sub: sub.to_string(),
        realm_slug: team.slug.as_str().to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::TenantUser {
            tenant_slug: team.slug.as_str().to_string(),
        },
    }
}

fn of_the_system_realm(sub: &str, identity_kind: IdentityKind) -> UserIdentity {
    UserIdentity {
        sub: sub.to_string(),
        realm_slug: "aegis-system".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind,
    }
}

fn service_account() -> UserIdentity {
    of_the_system_realm(
        "svc-1",
        IdentityKind::ServiceAccount {
            client_id: "aegis-temporal-worker".to_string(),
        },
    )
}

fn operator() -> UserIdentity {
    of_the_system_realm(
        "op-1",
        IdentityKind::Operator {
            aegis_role: AegisRole::Admin,
        },
    )
}

fn as_caller(identity: UserIdentity) -> AttestCaller {
    AttestCaller {
        identity,
        escalation: None,
        key_workspace: None,
    }
}

/// The attest body naming `tenant`, as a caller who may delegate sends it.
fn body_naming(tenant: &str) -> HttpAttestationRequest {
    serde_json::from_value(json!({
        "security_context": "aegis-system-operator",
        "public_key": "k",
        "tenant_id": tenant,
    }))
    .expect("the body parses")
}

/// The callers whose session acts in `team` with no person's switch into
/// it, each with the body it sends: a user of the team's own realm, a key
/// of that user stored in the team, and a service account naming the team.
fn with_no_switch(team: &Team) -> Vec<(&'static str, AttestCaller, HttpAttestationRequest)> {
    let slug = team.slug.as_str();
    vec![
        (
            "a user of the team's own realm",
            as_caller(of_the_teams_realm(MEMBER, team)),
            turn_body(),
        ),
        (
            "a key of that user stored in the team",
            AttestCaller {
                key_workspace: Some(slug.to_string()),
                ..as_caller(of_the_teams_realm(MEMBER, team))
            },
            turn_body(),
        ),
        (
            "a service account naming the team",
            as_caller(service_account()),
            body_naming(slug),
        ),
    ]
}

/// ADR-111: a suspended colony attests no session of a caller no switch
/// brought into it: 402 `colony_suspended`, the suspension gate's own
/// answer.
#[tokio::test]
async fn a_suspended_team_attests_no_session_with_no_switch() {
    let world = world();
    for (who, caller, body) in with_no_switch(&world.suspended) {
        match attested_in(&world, &caller, &HeaderMap::new(), &body).await {
            Err((status, answer)) => {
                assert_eq!(status, 402, "{who}: {answer}");
                assert_eq!(answer["error"], "colony_suspended", "{who}");
                assert_eq!(
                    answer["tenant_id"],
                    world.suspended.tenant_id.as_str(),
                    "{who}"
                );
            }
            Ok(tenant) => panic!("{who} was attested in {tenant}"),
        }
    }
}

/// An active team attests each of them in its tenant, as before.
#[tokio::test]
async fn an_active_team_attests_a_session_with_no_switch() {
    let world = world();
    for (who, caller, body) in with_no_switch(&world.team) {
        let tenant = attested_in(&world, &caller, &HeaderMap::new(), &body)
            .await
            .unwrap_or_else(|(status, answer)| panic!("{who} was refused {status}: {answer}"));
        assert_eq!(tenant, world.team.tenant_id, "{who}");
    }
}

/// While a team's status cannot be read, none of them is attested in it:
/// 500, as the middleware answers.
#[tokio::test]
async fn a_team_whose_status_cannot_be_read_attests_no_session_with_no_switch() {
    let world = world();
    let teams: Arc<dyn TeamRepository> = Arc::new(UnreadTeams(Teams(vec![world.team.clone()])));
    let world = World {
        switch: TenantMiddlewareState {
            team_repo: Some(teams.clone()),
            ..world.switch.clone()
        },
        teams,
        ..world
    };
    for (who, caller, body) in with_no_switch(&world.team) {
        match attested_in(&world, &caller, &HeaderMap::new(), &body).await {
            Err(answer) => assert_eq!(answer, (500, json!({ "error": "internal" })), "{who}"),
            Ok(tenant) => panic!("{who} was attested in {tenant}"),
        }
    }
}

/// ADR-111: an operator is attested in a suspended team, and so is a key
/// bound to an operator escalation: operators are who puts a suspended
/// team right.
#[tokio::test]
async fn an_operator_is_attested_in_a_suspended_team() {
    let world = world();
    let slug = world.suspended.slug.as_str().to_string();
    let tenant = attested_in(
        &world,
        &as_caller(operator()),
        &HeaderMap::new(),
        &body_naming(&slug),
    )
    .await
    .unwrap_or_else(|(status, answer)| panic!("an operator was refused {status}: {answer}"));
    assert_eq!(tenant, world.suspended.tenant_id);

    let escalated = AttestBinding {
        tenant_id: world.suspended.tenant_id.clone(),
        realm: RealmKind::System,
        user_id: Some(MEMBER.to_string()),
        zaru_tier: None,
        escalation: Some(
            aegis_orchestrator_core::domain::seal_session::SealOperatorEscalation {
                escalation_id: uuid::Uuid::nil(),
                aegis_role: AegisRole::Operator,
                left_workspace: None,
            },
        ),
        caller_identity_kind: None,
    };
    assert!(
        attest_colony_refusal(&world.switch, &escalated)
            .await
            .is_none(),
        "a key bound to an operator escalation was refused"
    );
}

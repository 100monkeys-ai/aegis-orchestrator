// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A SEAL session attested with an API key acts in the key's selected
//! workspace and nowhere else (AEGIS ADR-111's entry of 2026-12-07). Each
//! test resolves the key as the route does ([`resolve_api_key`]), then runs
//! the route's steps in its order: the workspace ([`attest_team_tenant`]),
//! then the binding ([`attest_binding`]).

use axum::http::{HeaderMap, HeaderValue};
use axum::response::IntoResponse;
use serde_json::{json, Value};

use aegis_orchestrator_core::domain::team::TeamEvent;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::DomainEvent;
use aegis_orchestrator_core::infrastructure::repositories::postgres_api_key::ApiKeyRow;

use super::{attest_binding, attest_team_tenant, AttestCaller, HttpAttestationRequest};
use crate::daemon::api_key_identity::resolve_api_key;
use crate::daemon::api_key_identity::test_keys::{key_row, KeyTable};
use crate::daemon::handlers::test_key_workspaces::{own, team_world, TeamWorld, FORMER, MEMBER};

const KEY: &str = "aegis_mcp_client_key";

/// The caller `/v1/seal/attest` resolves for `owner`'s key stored in
/// `workspace`, with `role` stored when an operator created it.
async fn key_caller(owner: &str, workspace: &str, role: Option<&str>) -> AttestCaller {
    let table = KeyTable {
        rows: vec![ApiKeyRow {
            workspace_tenant_id: workspace.to_string(),
            ..key_row(KEY, owner, own(owner).as_str(), role)
        }],
        escalations: None,
    };
    let resolved = resolve_api_key(Some(&table), KEY)
        .await
        .expect("the key resolves");
    AttestCaller {
        identity: resolved.identity,
        escalation: resolved
            .escalation
            .map(|escalation| (escalation, resolved.home_tenant)),
        key_workspace: resolved.workspace,
    }
}

fn body() -> HttpAttestationRequest {
    serde_json::from_value(json!({
        "workload_id": "mcp:client-1",
        "security_context": "zaru-pro",
        "public_key": "k",
    }))
    .expect("the body parses")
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

/// The tenant the session is attested in, or the refusal's status and body.
async fn attested(
    world: &TeamWorld,
    caller: &AttestCaller,
    headers: &HeaderMap,
) -> Result<TenantId, (u16, Value)> {
    let acting = match attest_team_tenant(
        &world.teams,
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
    let binding = attest_binding(no_lookup(), Some(caller), acting.as_ref(), &body())
        .await
        .expect("the binding resolves");
    Ok(binding.tenant_id)
}

/// A key in a team workspace attests in the team's tenant with no header
/// sent, and the switch is audited as the key's workspace.
#[tokio::test]
async fn a_key_in_a_team_workspace_attests_in_the_team_and_the_switch_is_audited() {
    let world = team_world();
    let mut events = world.bus.subscribe();
    let team = world.platform.tenant_id.clone();
    let caller = key_caller(MEMBER, team.as_str(), None).await;

    let tenant = attested(&world, &caller, &HeaderMap::new())
        .await
        .unwrap_or_else(|(status, body)| panic!("refused {status}: {body}"));
    assert_eq!(tenant, team);
    let tenant = attested(&world, &caller, &naming(team.as_str()))
        .await
        .unwrap_or_else(|(status, body)| {
            panic!("refused with its own workspace named {status}: {body}")
        });
    assert_eq!(tenant, team);

    match events.try_recv() {
        Ok(DomainEvent::Team(TeamEvent::TenantContextSwitched {
            caller_user_id,
            from_tenant_id,
            to_tenant_id,
            via_header,
            ..
        })) => {
            assert_eq!(caller_user_id, MEMBER);
            assert_eq!(from_tenant_id, own(MEMBER));
            assert_eq!(to_tenant_id, team);
            assert_eq!(via_header, "api_key_workspace");
        }
        other => panic!("the switch was not audited: {other:?}"),
    }
}

/// A key in its owner's own workspace attests there.
#[tokio::test]
async fn a_key_in_its_owners_own_workspace_attests_there() {
    let world = team_world();
    let caller = key_caller(MEMBER, own(MEMBER).as_str(), None).await;
    let tenant = attested(&world, &caller, &HeaderMap::new())
        .await
        .unwrap_or_else(|(status, body)| panic!("refused {status}: {body}"));
    assert_eq!(tenant, own(MEMBER));
}

/// An `X-Tenant-Id` naming any workspace but the key's is refused 403
/// `key_workspace_mismatch`, with a sentence naming the key's workspace:
/// a key is never moved by a header, even into a team its owner belongs to.
#[tokio::test]
async fn a_header_naming_another_workspace_is_refused_naming_the_keys() {
    let world = team_world();
    let team = world.platform.tenant_id.clone();
    for (workspace, header, named) in [
        (
            team.as_str().to_string(),
            own(MEMBER).as_str().to_string(),
            "the team workspace Platform",
        ),
        (
            own(MEMBER).as_str().to_string(),
            team.as_str().to_string(),
            "your personal workspace",
        ),
    ] {
        let caller = key_caller(MEMBER, &workspace, None).await;
        let (status, body) = attested(&world, &caller, &naming(&header))
            .await
            .expect_err("a header naming another workspace was honoured");
        assert_eq!(status, 403, "{body}");
        assert_eq!(body["error"], json!("key_workspace_mismatch"), "{body}");
        assert!(body["message"].as_str().unwrap().contains(named), "{body}");
    }
}

/// A key whose owner is no longer a member of its team workspace is
/// refused 403 `key_workspace_not_member`, naming the team, and never
/// attested in its owner's own tenant.
#[tokio::test]
async fn a_key_whose_owner_left_its_team_is_refused_and_never_moved() {
    let world = team_world();
    let caller = key_caller(FORMER, world.platform.tenant_id.as_str(), None).await;
    let (status, body) = attested(&world, &caller, &HeaderMap::new())
        .await
        .expect_err("a former member's key was attested");
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"], json!("key_workspace_not_member"), "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("the team workspace Platform, which you are no longer a member of"),
        "{body}"
    );
}

/// A key in a suspended colony is refused 402 as the middleware refuses
/// the colony.
#[tokio::test]
async fn a_key_in_a_suspended_colony_is_refused_as_the_colony_is() {
    let world = team_world();
    let caller = key_caller(MEMBER, world.lapsed.tenant_id.as_str(), None).await;
    let (status, body) = attested(&world, &caller, &HeaderMap::new())
        .await
        .expect_err("a suspended colony was attested");
    assert_eq!(status, 402, "{body}");
    assert_eq!(body["error"], json!("colony_suspended"), "{body}");
}

/// An operator's key carries no selected workspace: its tenant is resolved
/// as before.
#[tokio::test]
async fn an_operators_key_carries_no_selected_workspace() {
    let world = team_world();
    let caller = key_caller(
        MEMBER,
        world.platform.tenant_id.as_str(),
        Some("aegis:operator"),
    )
    .await;
    assert_eq!(caller.key_workspace, None);
}

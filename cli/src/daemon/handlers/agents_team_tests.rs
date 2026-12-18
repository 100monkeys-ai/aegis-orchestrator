// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! An agent request that names a team workspace acts in that team's tenant
//! (AEGIS ADR-111).
//!
//! `aegis agent deploy --workspace <team>` sends the team's tenant as
//! `X-Tenant-Id`. The tenant middleware admits it for an active member of
//! the team and refuses anyone else, but the agent routes read their tenant
//! from the token alone, so a member's deploy "to the team" succeeded in
//! their personal tenant, and a team workflow could not reference the agent.
//! Each test serves a route through the daemon's real authentication stack
//! whose handler resolves its tenant as the agent routes do, with
//! [`agent_request_tenant`].

use std::sync::Arc;

use axum::extract::Extension;
use axum::http::HeaderMap;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

use aegis_orchestrator_core::domain::iam::UserIdentity;
use aegis_orchestrator_core::domain::team::{
    Membership, MembershipRepository, MembershipRole, Team, TeamRepository,
};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;

use super::agent_request_tenant;
use crate::daemon::handlers::test_support::{
    consumer, identity_provider, serve_with_teams, service_account, Memberships, Teams,
};
use crate::daemon::handlers::TENANT_DELEGATION_HEADER;

const MEMBER: &str = "5a2e0000-team-member";
const OUTSIDER: &str = "7b3f0000-not-a-member";

/// The tenant the agent routes act in for this request.
async fn acting_tenant(
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    headers: HeaderMap,
) -> Json<Value> {
    let delegation = headers
        .get(TENANT_DELEGATION_HEADER)
        .and_then(|v| v.to_str().ok());
    let tenant = agent_request_tenant(
        identity.as_ref().map(|e| &e.0),
        workspace.as_ref().map(|w| &w.0),
        delegation,
    );
    Json(json!({ "tenant": tenant.as_str() }))
}

/// One team, `MEMBER` its active member; `OUTSIDER` belongs to none. Serves
/// `POST /v1/agents` and returns its base URL with the team.
async fn serve_team() -> (String, Team) {
    let team =
        Team::provision("Platform".into(), MEMBER.into(), TenantTier::Business).expect("a team");
    let teams: Arc<dyn TeamRepository> = Arc::new(Teams(vec![team.clone()]));
    let memberships: Arc<dyn MembershipRepository> =
        Arc::new(Memberships(vec![Membership::new_active(
            team.id,
            MEMBER.into(),
            MembershipRole::Member,
        )]));
    let router = Router::new().route("/v1/agents", post(acting_tenant));
    let base = serve_with_teams(
        router,
        Some(identity_provider(&[
            ("member", consumer(MEMBER), "agent:deploy"),
            ("outsider", consumer(OUTSIDER), "agent:deploy"),
            ("worker", service_account(), "agent:deploy"),
        ])),
        Some(memberships),
        Some(teams),
    )
    .await;
    (base, team)
}

/// A deploy as `bearer`, naming `workspace` in `X-Tenant-Id` as the CLI's
/// `--workspace` does: its status and JSON body.
async fn deploy(base: &str, bearer: &str, workspace: Option<&str>) -> (u16, Value) {
    let mut request = reqwest::Client::new()
        .post(format!("{base}/v1/agents"))
        .bearer_auth(bearer)
        .json(&json!({}));
    if let Some(workspace) = workspace {
        request = request.header("X-Tenant-Id", workspace);
    }
    let response = request.send().await.expect("loopback request");
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

/// A member's `aegis agent deploy --workspace <team>` lands in the team's
/// tenant, never in their personal one.
#[tokio::test]
async fn a_members_deploy_naming_the_team_lands_in_the_teams_tenant() {
    let (base, team) = serve_team().await;

    let (status, body) = deploy(&base, "member", Some(team.tenant_id.as_str())).await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["tenant"],
        team.tenant_id.as_str(),
        "the member's deploy to the team landed in {}, not the team's tenant",
        body["tenant"]
    );
}

/// A person who is not a member of the team is refused 403 with the
/// sentence that says why, and nothing is deployed anywhere.
#[tokio::test]
async fn a_non_members_deploy_naming_the_team_is_refused_with_a_clear_message() {
    let (base, team) = serve_team().await;

    let (status, body) = deploy(&base, "outsider", Some(team.tenant_id.as_str())).await;

    assert_eq!(
        (status, body),
        (
            403,
            json!({
                "error": "not_a_team_member",
                "message": "You are not an active member of this team.",
            })
        ),
        "a non-member's deploy to the team was not refused"
    );
}

/// Without `--workspace` a person's deploy lands in their own tenant, and a
/// service account's delegation is honoured as before (ADR-100).
#[tokio::test]
async fn a_deploy_naming_no_team_lands_where_it_did() {
    let (base, _) = serve_team().await;
    let personal = TenantId::for_consumer_user(MEMBER).unwrap();

    let (status, body) = deploy(&base, "member", None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["tenant"], personal.as_str());

    let (status, body) = deploy(&base, "worker", Some(personal.as_str())).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["tenant"], personal.as_str());
}

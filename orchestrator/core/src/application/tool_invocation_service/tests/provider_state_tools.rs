// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The `aegis.provider_state.*` tools (AEGIS ADR-157 D11 and its Update of
//! 2026-12-07), driven through a real `ToolInvocationService` with the real
//! provider state service over in-memory stores: provider states and the
//! workspace's provider registrations through MCP, each acting in its
//! caller's tenant only, and a plan resolving its provider through the
//! registration, as the `/v1/provider-states` and
//! `/v1/provider-registrations` routes do.

use super::*;
use crate::application::provider_state_service::ProviderStateService;
use crate::domain::iam::{IdentityKind, TenantScope, UserIdentity, ZaruTier};
use crate::domain::provider_registration::{
    InMemoryProviderRegistrationRepository, ProviderRegistrationSpec,
};
use crate::domain::provider_state::InMemoryProviderStateRepository;
use serde_json::json;

const ALICE: &str = "5e6f0000-alice";
const BOB: &str = "7a8b0000-bob";

fn identity(sub: &str) -> UserIdentity {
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

fn scope(sub: &str) -> TenantScope {
    TenantScope::new(
        TenantId::for_consumer_user(sub).unwrap(),
        identity(sub).identity_kind,
    )
}

fn cloudflare() -> ProviderRegistrationSpec {
    serde_json::from_value(json!({
        "name": "cloudflare", "server": "cloudflare",
        "kinds": [{ "kind": "dns_record", "mode": "code", "tool": "execute", "generator": "cloudflare" }],
    }))
    .unwrap()
}

fn service() -> ToolInvocationService {
    let agent = test_agent_with_tools(&[]);
    let execution = Execution::new_with_id(
        ExecutionId::new(),
        agent.id,
        ExecutionInput {
            intent: None,
            input: json!({}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        },
        5,
        "zaru-pro".to_string(),
    );
    let (fsal, volume_registry, _root) = test_fsal_deps();
    ToolInvocationService::new(
        Arc::new(InMemorySealSessionRepository::new()),
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new()),
        Arc::new(SealMiddleware::new()),
        Arc::new(ToolRouter::new(ToolRouter::builtin_dispatchers())),
        fsal,
        volume_registry,
        Arc::new(FilteringAgentLifecycleService { agent, owner: None }),
        Arc::new(LogsTestExecutionService { execution }),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(64)),
        None,
    )
    .with_provider_state_service(Arc::new(ProviderStateService::new(
        Arc::new(InMemoryProviderStateRepository::default()),
        Arc::new(InMemoryProviderRegistrationRepository::with_platform(vec![
            cloudflare(),
        ])),
    )))
}

async fn call(svc: &ToolInvocationService, sub: &str, tool: &str, mut args: Value) -> Value {
    let id = identity(sub);
    match svc
        .invoke_aegis_provider_state_tool(
            tool,
            &mut args,
            ExecutionId::new(),
            AgentId(uuid::Uuid::nil()),
            Some(&id),
            &scope(sub),
            None,
        )
        .await
    {
        Ok(ToolInvocationResult::Direct(v)) => v,
        other => panic!("{tool} answered {other:?}"),
    }
}

const DNS: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: zaru-dns }
spec:
  provider: cloudflare
  resources:
    - { id: api, kind: dns_record, zone: myzaru.com, type: CNAME, name: api.myzaru.com, content: lb.myzaru.com }
"#;

const LABELS: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: repo-labels }
spec:
  provider: gh-labels
  resources:
    - { id: bug, kind: label, owner: acme, repo: web, name: bug, color: d73a4a }
"#;

fn labels() -> Value {
    json!({
        "name": "gh-labels", "server": "github-ab12cd34",
        "kinds": [{ "kind": "label", "mode": "tools", "identity": ["owner", "repo", "name"],
                    "read": "get_label", "create": "create_label" }],
    })
}

#[test]
fn every_provider_state_tool_is_dispatched() {
    for name in [
        "aegis.provider_state.list",
        "aegis.provider_state.get",
        "aegis.provider_state.create",
        "aegis.provider_state.update",
        "aegis.provider_state.archive",
        "aegis.provider_state.validate",
        "aegis.provider_state.plan",
        "aegis.provider_state.apply",
        "aegis.provider_state.provider.list",
        "aegis.provider_state.provider.get",
        "aegis.provider_state.provider.put",
        "aegis.provider_state.provider.delete",
    ] {
        assert!(
            super::super::provider_states::PROVIDER_STATE_TOOLS.contains(&name),
            "{name}"
        );
    }
    assert_eq!(
        super::super::provider_states::PROVIDER_STATE_TOOLS.len(),
        12
    );
}

#[tokio::test]
async fn the_state_tools_act_in_the_callers_tenant_only() {
    let svc = service();
    let created = call(
        &svc,
        ALICE,
        "aegis.provider_state.create",
        json!({ "manifest_yaml": DNS }),
    )
    .await;
    assert_eq!(created["provider_state"]["name"], "zaru-dns", "{created}");
    assert_eq!(created["provider_state"]["version"], 1, "{created}");
    assert_eq!(
        created["provider_state"]["provider"], "cloudflare",
        "{created}"
    );

    let updated = call(
        &svc,
        ALICE,
        "aegis.provider_state.update",
        json!({ "name": "zaru-dns", "manifest_yaml": DNS.replace("lb.myzaru.com", "lb2.myzaru.com") }),
    )
    .await;
    assert_eq!(updated["provider_state"]["version"], 2, "{updated}");
    let misnamed = call(
        &svc,
        ALICE,
        "aegis.provider_state.update",
        json!({ "name": "other", "manifest_yaml": DNS }),
    )
    .await;
    assert!(misnamed["error"].as_str().is_some(), "{misnamed}");

    let got = call(
        &svc,
        ALICE,
        "aegis.provider_state.get",
        json!({ "name": "zaru-dns" }),
    )
    .await;
    assert!(
        got["provider_state"]["manifest_yaml"]
            .as_str()
            .unwrap()
            .contains("lb2.myzaru.com"),
        "{got}"
    );
    let list = call(&svc, ALICE, "aegis.provider_state.list", json!({})).await;
    assert_eq!(
        list["provider_states"].as_array().unwrap().len(),
        1,
        "{list}"
    );

    // Bob sees none of Alice's states and cannot reach them.
    let bobs = call(&svc, BOB, "aegis.provider_state.list", json!({})).await;
    assert_eq!(
        bobs["provider_states"].as_array().unwrap().len(),
        0,
        "{bobs}"
    );
    let bob_get = call(
        &svc,
        BOB,
        "aegis.provider_state.get",
        json!({ "name": "zaru-dns" }),
    )
    .await;
    assert!(bob_get["error"].as_str().is_some(), "{bob_get}");
    let bob_plan = call(
        &svc,
        BOB,
        "aegis.provider_state.plan",
        json!({ "name": "zaru-dns" }),
    )
    .await;
    assert!(bob_plan["error"].as_str().is_some(), "{bob_plan}");

    let archived = call(
        &svc,
        ALICE,
        "aegis.provider_state.archive",
        json!({ "name": "zaru-dns" }),
    )
    .await;
    assert_eq!(archived["archived"], "zaru-dns", "{archived}");
    let list = call(&svc, ALICE, "aegis.provider_state.list", json!({})).await;
    assert_eq!(
        list["provider_states"].as_array().unwrap().len(),
        0,
        "{list}"
    );
}

#[tokio::test]
async fn validate_resolves_the_provider_in_the_callers_workspace() {
    let svc = service();
    let v = call(
        &svc,
        ALICE,
        "aegis.provider_state.validate",
        json!({ "manifest_yaml": LABELS }),
    )
    .await;
    assert_eq!(v["valid"], false, "{v}");
    assert!(
        v["problems"]
            .to_string()
            .contains("not a provider registered"),
        "{v}"
    );
    let put = call(
        &svc,
        ALICE,
        "aegis.provider_state.provider.put",
        json!({ "registration": labels() }),
    )
    .await;
    assert_eq!(put["provider"]["name"], "gh-labels", "{put}");
    assert_eq!(put["provider"]["scope"], "workspace", "{put}");
    let v = call(
        &svc,
        ALICE,
        "aegis.provider_state.validate",
        json!({ "manifest_yaml": LABELS }),
    )
    .await;
    assert_eq!(v["valid"], true, "{v}");
    let v = call(
        &svc,
        BOB,
        "aegis.provider_state.validate",
        json!({ "manifest_yaml": LABELS }),
    )
    .await;
    assert_eq!(v["valid"], false, "{v}");
}

#[tokio::test]
async fn the_registration_tools_list_get_put_and_delete_the_workspaces_own() {
    let svc = service();
    let listed = call(&svc, ALICE, "aegis.provider_state.provider.list", json!({})).await;
    let names = |v: &Value| {
        v["providers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["name"].as_str().unwrap().to_string(),
                    r["scope"].as_str().unwrap().to_string(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(&listed),
        [("cloudflare".to_string(), "platform".to_string())]
    );

    // A registration passed as a JSON string is read as one, as a rendered
    // argument is.
    let put = call(
        &svc,
        ALICE,
        "aegis.provider_state.provider.put",
        json!({ "registration": labels().to_string() }),
    )
    .await;
    assert_eq!(put["provider"]["server"], "github-ab12cd34", "{put}");
    let listed = call(&svc, ALICE, "aegis.provider_state.provider.list", json!({})).await;
    assert_eq!(
        names(&listed),
        [
            ("cloudflare".to_string(), "platform".to_string()),
            ("gh-labels".to_string(), "workspace".to_string())
        ]
    );
    let got = call(
        &svc,
        ALICE,
        "aegis.provider_state.provider.get",
        json!({ "name": "gh-labels" }),
    )
    .await;
    assert_eq!(got["provider"]["kinds"][0]["read"], "get_label", "{got}");
    let bob = call(
        &svc,
        BOB,
        "aegis.provider_state.provider.get",
        json!({ "name": "gh-labels" }),
    )
    .await;
    assert!(bob["error"].as_str().is_some(), "{bob}");

    // No platform name taken, no platform registration removed, nothing
    // invalid stored, and nothing in use removed.
    let mut taken = labels();
    taken["name"] = "cloudflare".into();
    let r = call(
        &svc,
        ALICE,
        "aegis.provider_state.provider.put",
        json!({ "registration": taken }),
    )
    .await;
    assert!(r["error"].as_str().unwrap().contains("platform"), "{r}");
    let r = call(
        &svc,
        ALICE,
        "aegis.provider_state.provider.delete",
        json!({ "name": "cloudflare" }),
    )
    .await;
    assert!(r["error"].as_str().unwrap().contains("platform"), "{r}");
    let mut empty = labels();
    empty["kinds"] = json!([]);
    let r = call(
        &svc,
        ALICE,
        "aegis.provider_state.provider.put",
        json!({ "registration": empty }),
    )
    .await;
    assert!(
        r["error"].as_str().unwrap().contains("at least one kind"),
        "{r}"
    );
    call(
        &svc,
        ALICE,
        "aegis.provider_state.create",
        json!({ "manifest_yaml": LABELS }),
    )
    .await;
    let r = call(
        &svc,
        ALICE,
        "aegis.provider_state.provider.delete",
        json!({ "name": "gh-labels" }),
    )
    .await;
    assert!(r["error"].as_str().unwrap().contains("repo-labels"), "{r}");
    call(
        &svc,
        ALICE,
        "aegis.provider_state.archive",
        json!({ "name": "repo-labels" }),
    )
    .await;
    let r = call(
        &svc,
        ALICE,
        "aegis.provider_state.provider.delete",
        json!({ "name": "gh-labels" }),
    )
    .await;
    assert_eq!(r["deleted"], "gh-labels", "{r}");
}

/// A plan through MCP resolves the state's provider through its
/// registration and calls the registration's server as the caller; with no
/// gateway on this node, each resource reports the failed call and nothing
/// else happens.
#[tokio::test]
async fn a_plan_runs_each_resource_through_the_registrations_server() {
    let svc = service();
    call(
        &svc,
        ALICE,
        "aegis.provider_state.create",
        json!({ "manifest_yaml": DNS }),
    )
    .await;
    let plan = call(
        &svc,
        ALICE,
        "aegis.provider_state.plan",
        json!({ "name": "zaru-dns" }),
    )
    .await;
    assert_eq!(plan["name"], "zaru-dns", "{plan}");
    assert_eq!(plan["check"], true, "{plan}");
    assert_eq!(plan["version"], 1, "{plan}");
    assert_eq!(plan["failed"], 1, "{plan}");
    assert_eq!(plan["resources"][0]["id"], "api", "{plan}");
    assert_eq!(plan["resources"][0]["status"], "failed", "{plan}");
    let missing = call(
        &svc,
        ALICE,
        "aegis.provider_state.plan",
        json!({ "name": "nope" }),
    )
    .await;
    assert!(
        missing["error"].as_str().unwrap().contains("nope"),
        "{missing}"
    );
}

// ─── aegis-architecture ITEM-213: registration writes in a team's workspace ──
//
// DEC-159 c3 (CLAUSE-272): "A team or tenant binding is listed and applied
// only by an administrator of that team or tenant". In a team's workspace a
// provider registration is stored, replaced or deleted only by an active
// owner or admin of the team, as an edge host is enrolled (ADR-111 c8,
// ITEM-16) and a team secret is written (ITEM-40, ITEM-183). A plain member
// is refused before anything is stored.

const CAROL: &str = "9c0d0000-carol";

/// One team.
struct OneTeam(crate::domain::team::Team);

#[async_trait]
impl crate::domain::team::TeamRepository for OneTeam {
    async fn save(
        &self,
        _: &crate::domain::team::Team,
    ) -> Result<(), crate::domain::repository::RepositoryError> {
        Ok(())
    }
    async fn find_by_id(
        &self,
        id: &crate::domain::team::TeamId,
    ) -> Result<Option<crate::domain::team::Team>, crate::domain::repository::RepositoryError> {
        Ok((self.0.id == *id).then(|| self.0.clone()))
    }
    async fn find_by_slug(
        &self,
        _: &crate::domain::team::TeamSlug,
    ) -> Result<Option<crate::domain::team::Team>, crate::domain::repository::RepositoryError> {
        Ok(None)
    }
    async fn find_by_owner(
        &self,
        owner: &str,
    ) -> Result<Vec<crate::domain::team::Team>, crate::domain::repository::RepositoryError> {
        Ok(if self.0.owner_user_id == owner {
            vec![self.0.clone()]
        } else {
            Vec::new()
        })
    }
    async fn find_by_tenant_id(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Option<crate::domain::team::Team>, crate::domain::repository::RepositoryError> {
        Ok((&self.0.tenant_id == tenant_id).then(|| self.0.clone()))
    }
    async fn delete(
        &self,
        _: &crate::domain::team::TeamId,
    ) -> Result<(), crate::domain::repository::RepositoryError> {
        Ok(())
    }
}

/// The team's memberships.
struct TeamMembers(Vec<crate::domain::team::Membership>);

#[async_trait]
impl crate::domain::team::MembershipRepository for TeamMembers {
    async fn save(
        &self,
        _: &crate::domain::team::Membership,
    ) -> Result<(), crate::domain::repository::RepositoryError> {
        Ok(())
    }
    async fn find_by_team(
        &self,
        team_id: &crate::domain::team::TeamId,
    ) -> Result<Vec<crate::domain::team::Membership>, crate::domain::repository::RepositoryError>
    {
        Ok(self
            .0
            .iter()
            .filter(|m| m.team_id == *team_id)
            .cloned()
            .collect())
    }
    async fn find_by_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<crate::domain::team::Membership>, crate::domain::repository::RepositoryError>
    {
        Ok(self
            .0
            .iter()
            .filter(|m| m.user_id == user_id)
            .cloned()
            .collect())
    }
    async fn find_active_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<crate::domain::team::Membership>, crate::domain::repository::RepositoryError>
    {
        Ok(self
            .0
            .iter()
            .filter(|m| {
                m.user_id == user_id && m.status == crate::domain::team::MembershipStatus::Active
            })
            .cloned()
            .collect())
    }
    async fn find_active_team_tenants_for_user(
        &self,
        _: &str,
    ) -> Result<Vec<String>, crate::domain::repository::RepositoryError> {
        Ok(Vec::new())
    }
    async fn is_active_member(
        &self,
        user_id: &str,
        team_id: &crate::domain::team::TeamId,
    ) -> Result<bool, crate::domain::repository::RepositoryError> {
        Ok(self.0.iter().any(|m| {
            m.user_id == user_id
                && m.team_id == *team_id
                && m.status == crate::domain::team::MembershipStatus::Active
        }))
    }
    async fn count_active(
        &self,
        _: &crate::domain::team::TeamId,
    ) -> Result<u32, crate::domain::repository::RepositoryError> {
        Ok(self.0.len() as u32)
    }
    async fn revoke(
        &self,
        _: &crate::domain::team::TeamId,
        _: &str,
    ) -> Result<(), crate::domain::repository::RepositoryError> {
        Ok(())
    }
}

/// The service with one team wired in, `ALICE` its owner, `BOB` an admin
/// and `CAROL` a plain member, and the team's tenant.
fn team_service() -> (ToolInvocationService, TenantId) {
    use crate::domain::team::{Membership, MembershipRole, Team};
    let team = Team::provision(
        "Infrastructure".into(),
        ALICE.into(),
        crate::domain::tenancy::TenantTier::Business,
    )
    .expect("a team");
    let tenant = team.tenant_id.clone();
    let members = TeamMembers(vec![
        Membership::new_active(team.id, ALICE.into(), MembershipRole::Owner),
        Membership::new_active(team.id, BOB.into(), MembershipRole::Admin),
        Membership::new_active(team.id, CAROL.into(), MembershipRole::Member),
    ]);
    let svc = service().with_teams(Arc::new(OneTeam(team)), Arc::new(members));
    (svc, tenant)
}

/// `tool` called by `sub` acting in the team's workspace.
async fn call_in_team(
    svc: &ToolInvocationService,
    sub: &str,
    team: &TenantId,
    tool: &str,
    mut args: Value,
) -> Value {
    let id = identity(sub);
    let scope = TenantScope::new(team.clone(), identity(sub).identity_kind);
    match svc
        .invoke_aegis_provider_state_tool(
            tool,
            &mut args,
            ExecutionId::new(),
            AgentId(uuid::Uuid::nil()),
            Some(&id),
            &scope,
            None,
        )
        .await
    {
        Ok(ToolInvocationResult::Direct(v)) => v,
        other => panic!("{tool} answered {other:?}"),
    }
}

fn workspace_names(listed: &Value) -> Vec<String> {
    listed["providers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["scope"] == "workspace")
        .map(|r| r["name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn in_a_teams_workspace_only_an_owner_or_admin_writes_its_registrations() {
    let (svc, team) = team_service();
    const PUT: &str = "aegis.provider_state.provider.put";
    const DELETE: &str = "aegis.provider_state.provider.delete";
    const LIST: &str = "aegis.provider_state.provider.list";

    // A plain member's put is refused and stores nothing.
    let refused = call_in_team(&svc, CAROL, &team, PUT, json!({ "registration": labels() })).await;
    assert!(refused["error"].as_str().is_some(), "{refused}");
    assert!(refused.get("provider").is_none(), "{refused}");
    let listed = call_in_team(&svc, CAROL, &team, LIST, json!({})).await;
    assert!(workspace_names(&listed).is_empty(), "{listed}");

    // The owner's put is stored; an admin's replaces it.
    let put = call_in_team(&svc, ALICE, &team, PUT, json!({ "registration": labels() })).await;
    assert_eq!(put["provider"]["name"], "gh-labels", "{put}");
    let put = call_in_team(&svc, BOB, &team, PUT, json!({ "registration": labels() })).await;
    assert_eq!(put["provider"]["name"], "gh-labels", "{put}");

    // A plain member still reads it, and cannot delete it.
    let listed = call_in_team(&svc, CAROL, &team, LIST, json!({})).await;
    assert_eq!(workspace_names(&listed), ["gh-labels"], "{listed}");
    let refused = call_in_team(&svc, CAROL, &team, DELETE, json!({ "name": "gh-labels" })).await;
    assert!(refused["error"].as_str().is_some(), "{refused}");
    let listed = call_in_team(&svc, ALICE, &team, LIST, json!({})).await;
    assert_eq!(workspace_names(&listed), ["gh-labels"], "{listed}");

    // An admin deletes it.
    let deleted = call_in_team(&svc, BOB, &team, DELETE, json!({ "name": "gh-labels" })).await;
    assert_eq!(deleted["deleted"], "gh-labels", "{deleted}");
}

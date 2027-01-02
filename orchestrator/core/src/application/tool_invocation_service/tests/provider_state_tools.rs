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
    // Workspace registrations on servers of the platform's gateway; those on
    // a person's own server are asked for in `provider_reads`.
    .with_remote_tool_servers(vec!["github-ab12cd34".into(), "github-ef56ab78".into()])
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

/// The tools tell where a manifest is wrong and nothing it holds.
#[tokio::test]
async fn a_state_tools_refusal_names_the_place_and_no_value() {
    let svc = service();
    for (from, to, place) in [
        (
            "provider: cloudflare",
            "provider: [held-1f9c]",
            "spec.provider",
        ),
        ("type: CNAME", "type: held-1f9c", "spec.resources[0]"),
        (
            "{ name: zaru-dns }",
            "{ name: held-1f9c_ }",
            "metadata.name",
        ),
    ] {
        let manifest = DNS.replace(from, to);
        for (verb, args) in [
            ("validate", json!({ "manifest_yaml": manifest })),
            ("create", json!({ "manifest_yaml": manifest })),
            (
                "update",
                json!({ "name": "zaru-dns", "manifest_yaml": manifest }),
            ),
        ] {
            let tool = format!("aegis.provider_state.{verb}");
            let told = call(&svc, ALICE, &tool, args).await.to_string();
            assert!(told.contains(place), "{verb}: {told}");
            assert!(!told.contains("held-1f9c"), "{verb}: {told}");
        }
    }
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

/// Every registration of a provider state is kept, and `get` reads any of
/// them and what changed between two, in the caller's workspace only (zaru
/// ITEM-2333). An archived state's versions stay readable by their number.
#[tokio::test]
async fn get_reads_an_older_version_and_what_changed_since() {
    let svc = service();
    let get = |sub: &'static str, args: Value| {
        let svc = &svc;
        async move { call(svc, sub, "aegis.provider_state.get", args).await }
    };
    call(
        &svc,
        ALICE,
        "aegis.provider_state.create",
        json!({ "manifest_yaml": DNS }),
    )
    .await;
    let updated = call(
        &svc,
        ALICE,
        "aegis.provider_state.update",
        json!({ "name": "zaru-dns", "manifest_yaml": DNS.replace("lb.myzaru.com", "lb2.myzaru.com") }),
    )
    .await;
    assert_eq!(updated["provider_state"]["version"], 2, "{updated}");

    let active = get(ALICE, json!({ "name": "zaru-dns" })).await;
    assert_eq!(active["provider_state"]["version"], 2, "{active}");
    let listed = active["versions"].as_array().expect("versions");
    assert_eq!(listed.len(), 2, "{active}");
    assert_eq!(listed[0]["version"], 2, "{active}");
    assert_eq!(listed[0]["status"], "active", "{active}");
    assert_eq!(listed[1]["version"], 1, "{active}");
    assert_eq!(listed[1]["status"], "archived", "{active}");
    assert_eq!(listed[1]["created_by"], ALICE, "{active}");
    assert!(listed[1].get("manifest_yaml").is_none(), "{active}");
    assert!(active.get("compared").is_none(), "{active}");

    let older = get(ALICE, json!({ "name": "zaru-dns", "version": 1 })).await;
    assert_eq!(older["provider_state"]["version"], 1, "{older}");
    assert_eq!(older["provider_state"]["status"], "archived", "{older}");
    assert_eq!(older["provider_state"]["provider"], "cloudflare", "{older}");
    assert_eq!(older["provider_state"]["resources"], 1, "{older}");
    let text = older["provider_state"]["manifest_yaml"].as_str().unwrap();
    assert!(text.contains("content: lb.myzaru.com"), "{older}");

    let compared = get(ALICE, json!({ "name": "zaru-dns", "against": 1 })).await;
    assert_eq!(compared["provider_state"]["version"], 2, "{compared}");
    assert_eq!(compared["compared"]["from"], 1, "{compared}");
    assert_eq!(compared["compared"]["to"], 2, "{compared}");
    assert_eq!(compared["compared"]["changed"], true, "{compared}");
    let diff = compared["compared"]["diff"].as_str().unwrap();
    let has = |sign: &str, text: &str| {
        diff.lines()
            .any(|line| line.starts_with(sign) && line.contains(text))
    };
    assert!(has("- ", "content: lb.myzaru.com"), "{diff}");
    assert!(has("+ ", "content: lb2.myzaru.com"), "{diff}");
    assert!(has("  ", "kind: ProviderState"), "{diff}");

    let missing = get(ALICE, json!({ "name": "zaru-dns", "version": 7 })).await;
    assert_eq!(
        missing["error"], "zaru-dns has no version 7; it has 2, 1",
        "{missing}"
    );

    // Bob reads none of Alice's versions.
    let bobs = get(BOB, json!({ "name": "zaru-dns", "version": 1 })).await;
    assert!(bobs["error"].as_str().is_some(), "{bobs}");
    assert!(bobs.get("versions").is_none(), "{bobs}");
    assert!(bobs.get("provider_state").is_none(), "{bobs}");

    // Archived: no version is active, and each is still read by its number.
    call(
        &svc,
        ALICE,
        "aegis.provider_state.archive",
        json!({ "name": "zaru-dns" }),
    )
    .await;
    let gone = get(ALICE, json!({ "name": "zaru-dns" })).await;
    assert_eq!(
        gone["error"],
        "zaru-dns is archived; its versions 2, 1 are kept: name one as `version` to read it",
        "{gone}"
    );
    let kept = get(
        ALICE,
        json!({ "name": "zaru-dns", "version": 2, "against": 1 }),
    )
    .await;
    assert_eq!(kept["provider_state"]["version"], 2, "{kept}");
    assert_eq!(kept["provider_state"]["status"], "archived", "{kept}");
    assert_eq!(kept["compared"]["changed"], true, "{kept}");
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
            .contains("must name a provider registered"),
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

// ─── What a plan calls through a workspace's own registration ────────────────
//
// The platform's registrations name tools that read. A workspace chooses the
// tools of its own, so a plan calls them once an apply of the same version,
// through the same tools, was approved; until then it answers each resource
// as not checked. With no gateway here, a resource that was called answers
// "failed".

const NOT_CHECKED: &str = "not checked: this version is not approved yet";

async fn act(svc: &ToolInvocationService, sub: &str, action: &str) -> Value {
    let tool = format!("aegis.provider_state.{action}");
    call(svc, sub, &tool, json!({ "name": "repo-labels" })).await
}

async fn put(svc: &ToolInvocationService, sub: &str, registration: Value) {
    let args = json!({ "registration": registration });
    let put = call(svc, sub, "aegis.provider_state.provider.put", args).await;
    assert_eq!(put["provider"]["scope"], "workspace", "{put}");
}

async fn save_labels(svc: &ToolInvocationService, sub: &str) {
    put(svc, sub, labels()).await;
    let args = json!({ "manifest_yaml": LABELS });
    let saved = call(svc, sub, "aegis.provider_state.create", args).await;
    assert_eq!(saved["provider_state"]["version"], 1, "{saved}");
}

#[track_caller]
fn assert_not_checked(plan: &Value) {
    let bug = &plan["resources"][0];
    assert_eq!(bug["id"], "bug", "{plan}");
    assert_eq!(bug["status"], "not_checked", "{plan}");
    let diff = bug["diff"].as_str().unwrap_or_default();
    assert!(diff.starts_with(NOT_CHECKED), "{plan}");
    for tool in ["get_label", "create_label"] {
        assert!(diff.contains(tool), "what an apply would call: {plan}");
    }
    assert_eq!(plan["not_checked"], 1, "{plan}");
    assert_eq!(plan["failed"], 0, "{plan}");
}

#[track_caller]
fn assert_called(plan: &Value) {
    assert_eq!(plan["resources"][0]["status"], "failed", "{plan}");
    assert!(plan.get("not_checked").is_none(), "{plan}");
}

#[tokio::test]
async fn a_plan_calls_a_workspaces_own_tools_only_for_an_approved_version() {
    let svc = service();
    save_labels(&svc, ALICE).await;
    save_labels(&svc, BOB).await;
    assert_not_checked(&act(&svc, ALICE, "plan").await);

    // The approved call, as the gate runs it.
    let applied = act(&svc, ALICE, "apply").await;
    assert_eq!(applied["check"], false, "{applied}");
    assert_called(&act(&svc, ALICE, "plan").await);
    // Another workspace's state of that name and version is its own.
    assert_not_checked(&act(&svc, BOB, "plan").await);

    let args = json!({
        "name": "repo-labels", "manifest_yaml": LABELS.replace("d73a4a", "ffffff"),
    });
    let updated = call(&svc, ALICE, "aegis.provider_state.update", args).await;
    assert_eq!(updated["provider_state"]["version"], 2, "{updated}");
    assert_not_checked(&act(&svc, ALICE, "plan").await);
}

/// A saved state is planned and applied through the registration it was stored
/// with. Stored again, it goes through what stands then, which nobody approved.
#[tokio::test]
async fn a_changed_registration_reaches_a_state_only_when_it_is_stored_again() {
    for (field, value) in [
        ("read", json!("read_label")),
        ("create", json!("make_label")),
        ("identity", json!(["owner", "name"])),
        ("server", json!("github-ef56ab78")),
    ] {
        let svc = service();
        save_labels(&svc, ALICE).await;
        act(&svc, ALICE, "apply").await;
        assert_called(&act(&svc, ALICE, "plan").await);

        let mut changed = labels();
        if field == "server" {
            changed["server"] = value;
        } else {
            changed["kinds"][0][field] = value;
        }
        put(&svc, ALICE, changed).await;
        assert_called(&act(&svc, ALICE, "plan").await);
        let got = act(&svc, ALICE, "get").await;
        assert_eq!(got["provider_state"]["provider_version"], 1, "{got}");

        let args = json!({ "name": "repo-labels", "manifest_yaml": LABELS });
        let updated = call(&svc, ALICE, "aegis.provider_state.update", args).await;
        let stored = &updated["provider_state"];
        assert_eq!(stored["provider_version"], 2, "{updated}");
        let plan = act(&svc, ALICE, "plan").await;
        assert_eq!(plan["resources"][0]["status"], "not_checked", "{field}");
    }
}

/// A workflow's step plans under the same rule, and so does the step of a
/// run a schedule started.
#[tokio::test]
async fn a_workflows_plan_calls_no_tool_of_a_version_not_approved() {
    use crate::domain::workflow::{Blackboard, StateName, WorkflowExecution, WorkflowId};

    let runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
    let svc = service().with_workflow_execution_repo(runs.clone());
    save_labels(&svc, ALICE).await;
    let tenant = TenantId::for_consumer_user(ALICE).unwrap();
    for context in [
        "aegis-system-operator",
        crate::domain::schedule::SCHEDULED_RUN_SECURITY_CONTEXT,
    ] {
        let id = ExecutionId::new();
        let now = chrono::Utc::now();
        let run = WorkflowExecution {
            key_scopes: None,
            workload_initiator: None,
            seal_attestation: None,
            id,
            workflow_id: WorkflowId::new(),
            tenant_id: tenant.clone(),
            status: crate::domain::execution::ExecutionStatus::Running,
            current_state: StateName::new("PLAN").unwrap(),
            edge_id: None,
            blackboard: Blackboard::new(),
            input: json!({}),
            state_outputs: HashMap::new(),
            final_output: None,
            started_at: now,
            last_transition_at: now,
            initiating_user_sub: Some(ALICE.to_string()),
            initiating_identity_kind: None,
            security_context_name: context.to_string(),
            parent_execution_id: None,
            running_states: Vec::new(),
        };
        runs.save_for_tenant(&tenant, &run).await.unwrap();
        let args = json!({ "name": "repo-labels" }).to_string();
        let answer = svc
            .run_host_action(&tenant, id.0, None, "provider_state_plan", &args)
            .await;
        assert_not_checked(&answer.result);
        assert!(answer.ok, "{context}: {}", answer.result);
    }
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

/// A plan reads with its person's own credential, so what one person approved
/// says nothing about another's.
#[tokio::test]
async fn an_apply_one_person_approved_is_not_anothers() {
    let (svc, team) = team_service();
    let state = json!({ "name": "repo-labels" });
    let act = |sub: &'static str, action: &str| {
        let tool = format!("aegis.provider_state.{action}");
        let (svc, team, state) = (&svc, &team, state.clone());
        async move { call_in_team(svc, sub, team, &tool, state).await }
    };
    let args = json!({ "registration": labels() });
    let put = call_in_team(
        &svc,
        ALICE,
        &team,
        "aegis.provider_state.provider.put",
        args,
    )
    .await;
    assert_eq!(put["provider"]["scope"], "workspace", "{put}");
    let args = json!({ "manifest_yaml": LABELS });
    let saved = call_in_team(&svc, ALICE, &team, "aegis.provider_state.create", args).await;
    assert_eq!(saved["provider_state"]["version"], 1, "{saved}");

    let applied = act(ALICE, "apply").await;
    assert_eq!(applied["check"], false, "{applied}");
    assert_called(&act(ALICE, "plan").await);
    assert_not_checked(&act(BOB, "plan").await);

    let applied = act(BOB, "apply").await;
    assert_eq!(applied["check"], false, "{applied}");
    assert_called(&act(BOB, "plan").await);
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

    // A plain member cannot delete it.
    let refused = call_in_team(&svc, CAROL, &team, DELETE, json!({ "name": "gh-labels" })).await;
    assert!(refused["error"].as_str().is_some(), "{refused}");
    let listed = call_in_team(&svc, ALICE, &team, LIST, json!({})).await;
    assert_eq!(workspace_names(&listed), ["gh-labels"], "{listed}");

    // An admin deletes it.
    let deleted = call_in_team(&svc, BOB, &team, DELETE, json!({ "name": "gh-labels" })).await;
    assert_eq!(deleted["deleted"], "gh-labels", "{deleted}");
}

// ─── aegis-architecture ITEM-400: a team's provider states, and the server a
// registration names ───────────────────────────────────────────────────────
//
// DEC-159 c3 (CLAUSE-272): in a team's workspace a provider state is made,
// changed, archived and applied only by an active owner or admin, by tool,
// REST route (which runs the tool) or workflow step, as the team's host
// states are (ITEM-312). DEC-159 c1 (CLAUSE-270): a registration names a
// server its person has connected.

const OWNER_OR_ADMIN: &str = "only the team's owner or an admin";

fn sentence_of(answer: &Value) -> String {
    answer["error"].as_str().unwrap_or_default().to_string()
}

#[tokio::test]
async fn in_a_teams_workspace_only_an_owner_or_admin_changes_or_applies_its_states() {
    let (svc, team) = team_service();
    let create = json!({ "manifest_yaml": DNS });
    let update = json!({
        "name": "zaru-dns",
        "manifest_yaml": DNS.replace("lb.myzaru.com", "lb2.myzaru.com"),
    });
    let named = json!({ "name": "zaru-dns" });

    let refused = call_in_team(
        &svc,
        CAROL,
        &team,
        "aegis.provider_state.create",
        create.clone(),
    )
    .await;
    assert!(sentence_of(&refused).contains(OWNER_OR_ADMIN), "{refused}");
    let made = call_in_team(&svc, ALICE, &team, "aegis.provider_state.create", create).await;
    assert_eq!(made["provider_state"]["version"], 1, "{made}");

    for (tool, args) in [
        ("aegis.provider_state.update", update.clone()),
        ("aegis.provider_state.archive", named.clone()),
        ("aegis.provider_state.apply", named.clone()),
    ] {
        let refused = call_in_team(&svc, CAROL, &team, tool, args).await;
        assert!(
            sentence_of(&refused).contains(OWNER_OR_ADMIN),
            "{tool}: {refused}"
        );
        assert!(refused.get("resources").is_none(), "{tool}: {refused}");
    }

    // A plain member still reads and plans it, unchanged.
    let got = call_in_team(
        &svc,
        CAROL,
        &team,
        "aegis.provider_state.get",
        named.clone(),
    )
    .await;
    assert_eq!(got["provider_state"]["version"], 1, "{got}");
    let plan = call_in_team(
        &svc,
        CAROL,
        &team,
        "aegis.provider_state.plan",
        named.clone(),
    )
    .await;
    assert_eq!(plan["check"], true, "{plan}");

    // An admin changes, applies and archives it.
    let updated = call_in_team(&svc, BOB, &team, "aegis.provider_state.update", update).await;
    assert_eq!(updated["provider_state"]["version"], 2, "{updated}");
    let applied = call_in_team(
        &svc,
        BOB,
        &team,
        "aegis.provider_state.apply",
        named.clone(),
    )
    .await;
    assert_eq!(applied["check"], false, "{applied}");
    let archived = call_in_team(&svc, BOB, &team, "aegis.provider_state.archive", named).await;
    assert_eq!(archived["archived"], "zaru-dns", "{archived}");
}

/// A machine of the team's applies on the yes of a manager, whom its gated
/// call waited for (ADR-164 W9); what waits for no one stays refused.
#[tokio::test]
async fn a_teams_machine_applies_its_state_and_changes_none() {
    let (svc, team) = team_service();
    call_in_team(
        &svc,
        ALICE,
        &team,
        "aegis.provider_state.create",
        json!({ "manifest_yaml": DNS }),
    )
    .await;
    let workload = super::super::approval_gate_tests::harness_workload();
    let id = workload.identity(&workload.subject(&team), &team);
    let scope = TenantScope::new(team.clone(), id.identity_kind.clone())
        .with_workload(Some(workload))
        .with_card_answered();
    let mut answers = Vec::new();
    for tool in ["aegis.provider_state.apply", "aegis.provider_state.archive"] {
        let mut args = json!({ "name": "zaru-dns" });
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
            Ok(ToolInvocationResult::Direct(v)) => answers.push(v),
            other => panic!("{tool} answered {other:?}"),
        }
    }
    assert_eq!(answers[0]["check"], false, "{}", answers[0]);
    assert!(
        sentence_of(&answers[1]).contains(OWNER_OR_ADMIN),
        "{}",
        answers[1]
    );
}

/// A workflow step's apply is its run's person's, held as the tool is; a
/// workload's run is left to the managers who answer its card.
#[tokio::test]
async fn a_provider_state_apply_step_in_a_team_is_its_owners_or_an_admins() {
    use crate::domain::workflow::{Blackboard, StateName, WorkflowExecution, WorkflowId};
    let (svc, team) = team_service();
    let runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
    let svc = svc.with_workflow_execution_repo(runs.clone());
    call_in_team(
        &svc,
        ALICE,
        &team,
        "aegis.provider_state.create",
        json!({ "manifest_yaml": DNS }),
    )
    .await;
    let workload = super::super::approval_gate_tests::harness_workload();
    let mut said = Vec::new();
    for (person, machine) in [
        (Some(CAROL), None),
        (None, None),
        (Some(BOB), None),
        (None, Some(workload)),
    ] {
        let now = chrono::Utc::now();
        let run = WorkflowExecution {
            key_scopes: None,
            workload_initiator: machine,
            seal_attestation: None,
            id: ExecutionId::new(),
            workflow_id: WorkflowId::new(),
            tenant_id: team.clone(),
            status: crate::domain::execution::ExecutionStatus::Running,
            current_state: StateName::new("APPLY").unwrap(),
            blackboard: Blackboard::new(),
            input: json!({}),
            state_outputs: std::collections::HashMap::new(),
            final_output: None,
            started_at: now,
            last_transition_at: now,
            initiating_user_sub: person.map(str::to_string),
            initiating_identity_kind: None,
            security_context_name: "aegis-system-operator".to_string(),
            parent_execution_id: None,
            running_states: Vec::new(),
            edge_id: None,
        };
        runs.save_for_tenant(&team, &run).await.unwrap();
        let step = |action: &'static str| {
            svc.run_host_action(
                &team,
                run.id.0,
                Some("APPLY"),
                action,
                r#"{"name":"zaru-dns"}"#,
            )
        };
        let planned = step("provider_state_plan").await;
        assert_eq!(planned.result["check"], true, "{person:?}");
        said.push(
            step("provider_state_apply")
                .await
                .sentence
                .unwrap_or_default(),
        );
    }
    // The member's and nobody's are refused for whose they are; the
    // admin's and the machine's go on to the gate, which this node has no
    // approval store for.
    assert!(said[0].contains(OWNER_OR_ADMIN), "{said:?}");
    assert!(said[1].contains(OWNER_OR_ADMIN), "{said:?}");
    assert!(said[2].contains("no approval store"), "{said:?}");
    assert!(said[3].contains("no approval store"), "{said:?}");
}

/// `ALICE`'s one connection, to the server `github-ab12cd34`.
struct OneConnection;

#[async_trait]
impl crate::application::credential_service::ToolCredentialSource for OneConnection {
    async fn tool_server_credential(
        &self,
        _: &crate::application::credential_service::ToolCallActor<'_>,
        _: &str,
    ) -> anyhow::Result<Option<SensitiveString>> {
        Ok(None)
    }

    async fn context_bindings(
        &self,
        _: &TenantId,
        user_id: &str,
        server: &str,
    ) -> anyhow::Result<Vec<crate::application::credential_service::ContextBinding>> {
        Ok(if user_id == ALICE && server == "github-ab12cd34" {
            vec![crate::application::credential_service::ContextBinding {
                id: crate::domain::credential::CredentialBindingId::new(),
                name: "github".to_string(),
                reach: None,
            }]
        } else {
            Vec::new()
        })
    }
}

#[tokio::test]
async fn a_registration_names_a_server_its_person_has_connected() {
    const PUT: &str = "aegis.provider_state.provider.put";
    const LIST: &str = "aegis.provider_state.provider.list";
    let svc = service().with_tool_credentials(Arc::new(OneConnection));

    let mut elsewhere = labels();
    elsewhere["server"] = "github-ffffffff".into();
    let refused = call(&svc, ALICE, PUT, json!({ "registration": elsewhere })).await;
    assert!(
        sentence_of(&refused).contains("github-ffffffff"),
        "{refused}"
    );
    let refused = call(&svc, BOB, PUT, json!({ "registration": labels() })).await;
    assert!(
        sentence_of(&refused).contains("github-ab12cd34"),
        "{refused}"
    );
    for person in [ALICE, BOB] {
        let listed = call(&svc, person, LIST, json!({})).await;
        assert!(workspace_names(&listed).is_empty(), "{listed}");
    }

    let put = call(&svc, ALICE, PUT, json!({ "registration": labels() })).await;
    assert_eq!(put["provider"]["server"], "github-ab12cd34", "{put}");
}

// DEC-159 c3 (CLAUSE-272), "listed": a team's own registrations are shown
// only to its owner and admins, and nothing answers a plain member whether
// one of a given name exists.

const PROVIDERS_REFUSED: &str = "Only an owner or admin of the team can see its providers.";

#[tokio::test]
async fn in_a_teams_workspace_only_an_owner_or_admin_sees_its_registrations() {
    let (svc, team) = team_service();
    const LIST: &str = "aegis.provider_state.provider.list";
    const GET: &str = "aegis.provider_state.provider.get";
    let before = call_in_team(&svc, CAROL, &team, LIST, json!({})).await;
    call_in_team(
        &svc,
        ALICE,
        &team,
        "aegis.provider_state.provider.put",
        json!({ "registration": labels() }),
    )
    .await;

    for manager in [ALICE, BOB] {
        let listed = call_in_team(&svc, manager, &team, LIST, json!({})).await;
        assert_eq!(workspace_names(&listed), ["gh-labels"], "{listed}");
        assert!(listed.get("note").is_none(), "{listed}");
        let got = call_in_team(&svc, manager, &team, GET, json!({ "name": "gh-labels" })).await;
        assert_eq!(got["provider"]["name"], "gh-labels", "{got}");
    }

    // A plain member's list is the platform's and says it is not all, in the
    // same words whether or not the team has any.
    let listed = call_in_team(&svc, CAROL, &team, LIST, json!({})).await;
    assert_eq!(listed, before);
    assert_eq!(listed["providers"][0]["name"], "cloudflare", "{listed}");
    assert_eq!(listed["providers"].as_array().unwrap().len(), 1, "{listed}");
    assert!(
        listed["note"]
            .as_str()
            .unwrap_or_default()
            .contains("only to its owners and admins"),
        "{listed}"
    );
    for name in ["gh-labels", "no-such-provider"] {
        let refused = call_in_team(&svc, CAROL, &team, GET, json!({ "name": name })).await;
        assert_eq!(sentence_of(&refused), PROVIDERS_REFUSED, "{name}");
    }
    let platform = call_in_team(&svc, CAROL, &team, GET, json!({ "name": "cloudflare" })).await;
    assert_eq!(platform["provider"]["scope"], "platform", "{platform}");
}

/// Checking a manifest does not tell a plain member which names exist.
#[tokio::test]
async fn a_members_validate_does_not_tell_which_registrations_exist() {
    let (svc, team) = team_service();
    const VALIDATE: &str = "aegis.provider_state.validate";
    call_in_team(
        &svc,
        ALICE,
        &team,
        "aegis.provider_state.provider.put",
        json!({ "registration": labels() }),
    )
    .await;
    let there = json!({ "manifest_yaml": LABELS });
    let not_there =
        json!({ "manifest_yaml": LABELS.replace("provider: gh-labels", "provider: nothing") });
    let first = call_in_team(&svc, CAROL, &team, VALIDATE, there.clone()).await;
    let second = call_in_team(&svc, CAROL, &team, VALIDATE, not_there).await;
    assert_eq!(first, second);
    assert_eq!(first["problems"], json!([PROVIDERS_REFUSED]), "{first}");

    let platform = json!({ "manifest_yaml": DNS });
    let checked = call_in_team(&svc, CAROL, &team, VALIDATE, platform).await;
    assert_eq!(checked["valid"], true, "{checked}");
    let checked = call_in_team(&svc, BOB, &team, VALIDATE, there).await;
    assert_eq!(checked["valid"], true, "{checked}");
}

/// A person's own workspace is unchanged: everything is listed, no note.
#[tokio::test]
async fn a_persons_own_registrations_are_listed_whole() {
    let svc = service();
    call(
        &svc,
        ALICE,
        "aegis.provider_state.provider.put",
        json!({ "registration": labels() }),
    )
    .await;
    let listed = call(&svc, ALICE, "aegis.provider_state.provider.list", json!({})).await;
    assert_eq!(workspace_names(&listed), ["gh-labels"], "{listed}");
    assert!(listed.get("note").is_none(), "{listed}");
}

// DEC-159 c3 (CLAUSE-272) at the approval gate: an unattended apply in a team
// goes on for a version one of its owner and admins stored and asks for any
// other, and a member's own apply raises no card.

const APPLY: &str = "aegis.provider_state.apply";

/// The provider state service over in-memory stores, with the platform's
/// `cloudflare`.
fn platform_states() -> Arc<ProviderStateService> {
    Arc::new(ProviderStateService::new(
        Arc::new(InMemoryProviderStateRepository::default()),
        Arc::new(InMemoryProviderRegistrationRepository::with_platform(vec![
            cloudflare(),
        ])),
    ))
}

/// The workflow `yaml` of `team`, in a store of its own.
async fn stored_workflow(
    yaml: &str,
    team: &TenantId,
) -> (
    crate::domain::workflow::Workflow,
    Arc<InMemoryWorkflowRepository>,
) {
    let mut workflow = crate::infrastructure::workflow_parser::WorkflowParser::parse_yaml(yaml)
        .expect("the manifest parses");
    workflow.tenant_id = team.clone();
    let workflows = Arc::new(InMemoryWorkflowRepository::new());
    WorkflowRepository::save_for_tenant(workflows.as_ref(), team, &workflow)
        .await
        .unwrap();
    (workflow, workflows)
}

/// The run `id` of `workflow`, started by `person` in `team`.
async fn stored_run(
    workflow: &crate::domain::workflow::Workflow,
    id: ExecutionId,
    person: &str,
    team: &TenantId,
) -> Arc<InMemoryWorkflowExecutionRepository> {
    let mut run = crate::domain::workflow::WorkflowExecution::new(
        workflow,
        id,
        json!({}),
        "zaru-business".to_string(),
    );
    run.tenant_id = team.clone();
    run.initiating_user_sub = Some(person.to_string());
    let runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
    WorkflowExecutionRepository::save_for_tenant(runs.as_ref(), team, &run)
        .await
        .unwrap();
    runs
}

const APPLY_STEP: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: apply-dns
  version: "1.0.0"
spec:
  initial_state: APPLY
  states:
    APPLY:
      kind: Action
      action: provider_state_apply
      approval: unattended
      args:
        name: zaru-dns
      transitions: []
"#;

#[tokio::test]
async fn an_unattended_apply_step_in_a_team_asks_unless_a_manager_stored_the_version() {
    use crate::application::tool_approval_service::ToolApprovalService;
    use crate::domain::tool_approval::{RequestPage, ToolApprovalRepository, ToolApprovalStatus};
    use crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;

    let (svc, team) = team_service();
    let states = platform_states();
    let cards = Arc::new(InMemoryToolApprovalRepository::new());
    let approvals = Arc::new(ToolApprovalService::new(
        cards.clone(),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
    ));
    let (workflow, workflows) = stored_workflow(APPLY_STEP, &team).await;
    let run = ExecutionId::new();
    let svc = svc
        .with_provider_state_service(states.clone())
        .with_tool_approvals(approvals)
        .with_workflow_repository(workflows)
        .with_workflow_execution_repo(stored_run(&workflow, run, ALICE, &team).await);

    for (author, asks) in [
        (ALICE, false),
        (BOB, false),
        (CAROL, true),
        ("0f0f0000-nobody-here", true),
        ("execution:7", true),
    ] {
        let stored = states.register(&team, DNS, author).await.unwrap();
        // A step that asks waits for its answer and does not end here.
        let ended = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            svc.run_host_action(
                &team,
                run.0,
                Some("APPLY"),
                "provider_state_apply",
                r#"{"name":"zaru-dns"}"#,
            ),
        )
        .await
        .is_ok();
        let rows = cards.list_requests(None, RequestPage::ALL).await.unwrap();
        let row = rows
            .iter()
            .find(|row| row.arguments["version"] == stored.version)
            .unwrap_or_else(|| panic!("{author}: the gate saw no apply"));
        let expected = if asks {
            ToolApprovalStatus::Pending
        } else {
            ToolApprovalStatus::AutoAllowed
        };
        assert_eq!(row.status, expected, "{author}");
        assert_eq!(ended, !asks, "{author}");
    }
}

const APPLY_BY_AGENT: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: agent-applies-dns
  version: "1.0.0"
spec:
  initial_state: DEPLOY
  approvals:
    - tool_pattern: "aegis.provider_state.apply"
      approval: unattended
  states:
    DEPLOY:
      kind: Agent
      agent: deployer
      input: "{{input}}"
      transitions: []
"#;

/// The approval gate's harness acting in a team `ALICE` owns, in which its
/// person holds `role`, with the team's provider states.
async fn gate_in_a_team(
    role: crate::domain::team::MembershipRole,
) -> (
    super::super::approval_gate_tests::Harness,
    Arc<ProviderStateService>,
) {
    use super::super::approval_gate_tests::{harness_gating, USER};
    use crate::domain::team::{Membership, MembershipRole, Team};
    let mut h = harness_gating(
        "aegis.*",
        Arc::new(
            crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository::new(),
        ),
        Default::default(),
        APPLY,
    )
    .await;
    let team = Team::provision(
        "Infrastructure".into(),
        ALICE.into(),
        crate::domain::tenancy::TenantTier::Business,
    )
    .expect("a team");
    h.tenant = team.tenant_id.clone();
    let members = TeamMembers(vec![
        Membership::new_active(team.id, ALICE.into(), MembershipRole::Owner),
        Membership::new_active(team.id, USER.into(), role),
        Membership::new_active(team.id, CAROL.into(), MembershipRole::Member),
    ]);
    let states = platform_states();
    h.service = h
        .service
        .with_teams(Arc::new(OneTeam(team)), Arc::new(members))
        .with_provider_state_service(states.clone());
    (h, states)
}

#[tokio::test]
async fn an_agents_unattended_apply_in_a_team_asks_unless_a_manager_stored_the_version() {
    use super::super::approval_gate_tests::{direct, STEP_RUN, USER};
    let (mut h, states) = gate_in_a_team(crate::domain::team::MembershipRole::Admin).await;
    let team = h.tenant.clone();
    let (workflow, workflows) = stored_workflow(APPLY_BY_AGENT, &team).await;
    let runs = stored_run(&workflow, ExecutionId(STEP_RUN), USER, &team).await;
    // The harness's executions are recorded in its person's own workspace,
    // where the check of a run's files looks for the run.
    let run = runs
        .find_by_id_for_tenant(&team, ExecutionId(STEP_RUN))
        .await
        .unwrap()
        .expect("the run is stored");
    runs.save_for_tenant(&TenantId::for_consumer_user(USER).unwrap(), &run)
        .await
        .unwrap();
    h.service = h
        .service
        .with_workflow_repository(workflows)
        .with_workflow_execution_repo(runs);
    for (author, asks) in [(ALICE, false), (CAROL, true)] {
        states.register(&team, DNS, author).await.unwrap();
        let answer = direct(
            h.call_as(h.step_execution, APPLY, json!({ "name": "zaru-dns" }))
                .await,
        );
        assert_eq!(
            answer["status"] == "approval_pending",
            asks,
            "{author}: {answer}"
        );
    }
}

/// Nobody is asked about an apply that is refused after their yes.
#[tokio::test]
async fn a_members_apply_in_a_team_raises_no_card() {
    use super::super::approval_gate_tests::{direct, pending_id};
    use crate::domain::team::MembershipRole;
    let named = json!({ "name": "zaru-dns" });

    let (h, states) = gate_in_a_team(MembershipRole::Member).await;
    states.register(&h.tenant, DNS, ALICE).await.unwrap();
    let refused = direct(h.call_as(h.execution, APPLY, named.clone()).await);
    assert!(sentence_of(&refused).contains(OWNER_OR_ADMIN), "{refused}");
    assert!(h.rows().await.is_empty());

    let (h, states) = gate_in_a_team(MembershipRole::Admin).await;
    states.register(&h.tenant, DNS, ALICE).await.unwrap();
    pending_id(h.call_as(h.execution, APPLY, named).await);
    assert_eq!(h.rows().await.len(), 1);
}

/// An own MCP server, `team-notes`, that its person shared with the team.
struct SharedServer;

#[async_trait]
impl crate::application::credential_service::ToolCredentialSource for SharedServer {
    async fn tool_server_credential(
        &self,
        _: &crate::application::credential_service::ToolCallActor<'_>,
        _: &str,
    ) -> anyhow::Result<Option<SensitiveString>> {
        Ok(None)
    }

    async fn own_mcp_handover(
        &self,
        _: &TenantId,
        _: &str,
        server: &str,
        _: Option<crate::domain::credential::CredentialBindingId>,
    ) -> anyhow::Result<Option<crate::domain::own_mcp::OwnMcpHandover>> {
        let binding_id = crate::domain::credential::CredentialBindingId::new();
        let address = "https://notes.example.test/mcp".to_string();
        Ok(
            (server == "team-notes").then(|| crate::domain::own_mcp::OwnMcpHandover {
                binding_id,
                label: "Notes".to_string(),
                server_url: address.clone(),
                headers: Vec::new(),
                stored: crate::domain::provider_read_confirmation::OwnServer {
                    binding_id: binding_id.0,
                    label: "Notes".to_string(),
                    address,
                    template: None,
                    secret_replaced_at: None,
                },
            }),
        )
    }
}

/// DEC-159 c1 (CLAUSE-270): a server shared with the team is one its admin
/// may register, and a registration that names no server is answered for its
/// shape, not for a connection.
#[tokio::test]
async fn a_registration_may_name_a_server_shared_with_the_team() {
    const PUT: &str = "aegis.provider_state.provider.put";
    let (svc, team) = team_service();
    let svc = svc.with_tool_credentials(Arc::new(SharedServer));
    let on = |server: &str| {
        let mut registration = labels();
        registration["server"] = server.into();
        json!({ "registration": registration })
    };

    let put = call_in_team(&svc, BOB, &team, PUT, on("team-notes")).await;
    assert_eq!(put["provider"]["server"], "team-notes", "{put}");
    let refused = call_in_team(&svc, BOB, &team, PUT, on("other-notes")).await;
    assert!(sentence_of(&refused).contains("other-notes"), "{refused}");
    let unnamed = call_in_team(&svc, BOB, &team, PUT, on("")).await;
    assert!(
        sentence_of(&unnamed).contains("must name an MCP server"),
        "{unnamed}"
    );
}

/// A role that cannot be read is answered as that, for provider states, host
/// states and edges alike; nothing is done.
#[tokio::test]
async fn a_role_that_cannot_be_read_is_said_to_be_that() {
    let (svc, team) = team_service();
    let svc = svc.with_teams(
        Arc::new(crate::presentation::tenant_middleware::tests::UnreadableTeamRepo),
        Arc::new(TeamMembers(Vec::new())),
    );
    let mut answers = Vec::new();
    for (tool, args) in [
        (
            "aegis.provider_state.create",
            json!({ "manifest_yaml": DNS }),
        ),
        (
            "aegis.provider_state.provider.put",
            json!({ "registration": labels() }),
        ),
        ("aegis.provider_state.provider.list", json!({})),
        (
            "aegis.provider_state.provider.get",
            json!({ "name": "gh-labels" }),
        ),
        (
            "aegis.provider_state.validate",
            json!({ "manifest_yaml": LABELS }),
        ),
    ] {
        answers.push((tool, call_in_team(&svc, ALICE, &team, tool, args).await));
    }
    let id = identity(ALICE);
    let scope = TenantScope::new(team.clone(), identity(ALICE).identity_kind);
    let host = svc
        .invoke_aegis_host_state_tool(
            "aegis.host_state.archive",
            &mut json!({ "name": "web" }),
            ExecutionId::new(),
            Some(&id),
            &scope,
        )
        .await;
    let edge = svc
        .invoke_aegis_edge_spoke_tool(
            "aegis.edge.ring.delete",
            &mut json!({}),
            ExecutionId::new(),
            Some(&id),
            &scope,
        )
        .await;
    for (tool, answer) in [
        ("aegis.host_state.archive", host),
        ("aegis.edge.ring.delete", edge),
    ] {
        match answer {
            Ok(ToolInvocationResult::Direct(v)) => answers.push((tool, v)),
            other => panic!("{tool} answered {other:?}"),
        }
    }
    for (tool, answer) in answers {
        let sentence = sentence_of(&answer);
        assert!(sentence.contains("could not be read"), "{tool}: {answer}");
        assert!(!sentence.contains(OWNER_OR_ADMIN), "{tool}: {answer}");
    }
}

// ─── The credential an apply's card names ───────────────────────────────────

/// A person's connections to the labels' server, oldest first, and whether
/// their newest was asked for.
#[derive(Default)]
struct Connections(
    std::sync::Mutex<Vec<(u128, &'static str)>>,
    std::sync::atomic::AtomicBool,
);

#[async_trait]
impl crate::application::credential_service::ToolCredentialSource for Connections {
    async fn tool_server_credential(
        &self,
        _: &crate::application::credential_service::ToolCallActor<'_>,
        _: &str,
    ) -> anyhow::Result<Option<SensitiveString>> {
        Ok(None)
    }

    async fn own_server_credential(
        &self,
        _: &TenantId,
        _: &str,
        _: &str,
    ) -> anyhow::Result<Option<SensitiveString>> {
        self.1.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(None)
    }

    async fn context_bindings(
        &self,
        _: &TenantId,
        _: &str,
        _: &str,
    ) -> anyhow::Result<Vec<crate::application::credential_service::ContextBinding>> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .map(
                |(id, name)| crate::application::credential_service::ContextBinding {
                    id: crate::domain::credential::CredentialBindingId(uuid::Uuid::from_u128(*id)),
                    name: name.to_string(),
                    reach: None,
                },
            )
            .collect())
    }
}

async fn service_connected_as(
    connections: Vec<(u128, &'static str)>,
) -> (ToolInvocationService, Arc<Connections>) {
    let connected = Arc::new(Connections::default());
    *connected.0.lock().unwrap() = connections;
    let svc = service().with_tool_credentials(connected.clone());
    save_labels(&svc, ALICE).await;
    (svc, connected)
}

/// The arguments the card of `ALICE`'s apply keeps, for a call of no run.
async fn card_of_an_apply(svc: &ToolInvocationService) -> Value {
    let tenant = TenantId::for_consumer_user(ALICE).unwrap();
    let (call, nobody) = (ExecutionId::new(), AgentId(uuid::Uuid::nil()));
    let mut card = json!({ "name": "repo-labels" });
    svc.show_state_to_apply(APPLY, &tenant, &mut card)
        .await
        .unwrap();
    let acting = svc
        .gateway_acting(nobody, call, &tenant, Some(&identity(ALICE)), None)
        .await;
    svc.show_plan_to_apply(&tenant, call.0, &acting, &mut card)
        .await
        .unwrap();
    card
}

#[tokio::test]
async fn a_yes_covers_the_credential_its_card_named() {
    let (svc, connected) = service_connected_as(vec![(1, "Home"), (2, "Work")]).await;
    let card = card_of_an_apply(&svc).await;
    // A call that belongs to no run uses the person's newest.
    assert_eq!(card["credential"], "Work", "{card}");
    let applied = call(&svc, ALICE, APPLY, card.clone()).await;
    assert!(applied.get("error").is_none(), "{applied}");

    for now in [
        vec![(1, "Home"), (2, "Work"), (3, "New")],
        vec![(1, "Home"), (2, "Renamed")],
        vec![(1, "Home"), (4, "Work")],
        vec![],
    ] {
        *connected.0.lock().unwrap() = now.clone();
        let answer = call(&svc, ALICE, APPLY, card.clone()).await;
        assert_eq!(
            answer["error"],
            crate::application::tools::builtin_calendar::CHANGED_SINCE_APPROVED,
            "{now:?}"
        );
        assert_eq!(answer["resources"], json!([]), "{answer}");
    }
}

/// A card that says its apply carries no credential stays true: one the person
/// connects while the apply runs is not looked for.
#[tokio::test]
async fn an_apply_whose_card_named_no_credential_looks_for_none() {
    use std::sync::atomic::Ordering::SeqCst;
    let (svc, connected) = service_connected_as(vec![(1, "Home")]).await;
    connected.0.lock().unwrap().clear();
    let card = card_of_an_apply(&svc).await;
    let named = card["credential"].as_str().unwrap_or_default();
    assert!(named.starts_with("none"), "{card}");

    let applied = call(&svc, ALICE, APPLY, card).await;
    assert!(applied.get("error").is_none(), "{applied}");
    assert_eq!(applied["failed"], 1, "{applied}");
    assert!(!connected.1.load(SeqCst), "the newest was asked for");
}

/// A card that does not say which calls it is for covers none.
#[tokio::test]
async fn a_card_without_its_calls_has_to_be_asked_again() {
    let (svc, _connected) = service_connected_as(vec![(1, "Home")]).await;
    let mut card = card_of_an_apply(&svc).await;
    let fields = card.as_object_mut().unwrap();
    fields.retain(|name, _| !name.starts_with('_'));
    let answer = call(&svc, ALICE, APPLY, card).await;
    let error = answer["error"].as_str().unwrap_or_default();
    assert!(error.contains("ask for the apply again"), "{answer}");
}

/// Each write of a registration is its next version, which its reads name.
#[tokio::test]
async fn a_registration_names_its_version() {
    let svc = service();
    for version in 1..=3 {
        put(&svc, ALICE, labels()).await;
        let args = json!({ "name": "gh-labels" });
        let got = call(&svc, ALICE, "aegis.provider_state.provider.get", args).await;
        assert_eq!(got["provider"]["version"], version, "{got}");
    }
}

/// An unattended apply asks who wrote the registration its state names last,
/// as it asks who stored the state: whoever wrote it first does not count.
#[tokio::test]
async fn an_unattended_apply_step_in_a_team_asks_unless_a_manager_wrote_its_registration_last() {
    use crate::application::tool_approval_service::ToolApprovalService;
    use crate::domain::tool_approval::{RequestPage, ToolApprovalRepository, ToolApprovalStatus};
    use crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;

    let (svc, team) = team_service();
    let states = platform_states();
    let cards = Arc::new(InMemoryToolApprovalRepository::new());
    let approvals = Arc::new(ToolApprovalService::new(
        cards.clone(),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
    ));
    let step = APPLY_STEP.replace("zaru-dns", "repo-labels");
    let (workflow, workflows) = stored_workflow(&step, &team).await;
    let run = ExecutionId::new();
    let svc = svc
        .with_provider_state_service(states.clone())
        .with_tool_approvals(approvals)
        .with_workflow_repository(workflows)
        .with_workflow_execution_repo(stored_run(&workflow, run, ALICE, &team).await);

    for (writer, asks) in [(ALICE, false), (CAROL, true), (BOB, false)] {
        let registration = serde_json::from_value(labels()).unwrap();
        states
            .save_provider(&team, registration, writer)
            .await
            .unwrap();
        let stored = states.register(&team, LABELS, ALICE).await.unwrap();
        // A step that asks waits for its answer and does not end here.
        let ended = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            svc.run_host_action(
                &team,
                run.0,
                Some("APPLY"),
                "provider_state_apply",
                r#"{"name":"repo-labels"}"#,
            ),
        )
        .await
        .is_ok();
        let rows = cards.list_requests(None, RequestPage::ALL).await.unwrap();
        let row = rows
            .iter()
            .find(|row| row.arguments["version"] == stored.version)
            .unwrap_or_else(|| panic!("{writer}: the gate saw no apply"));
        let expected = if asks {
            ToolApprovalStatus::Pending
        } else {
            ToolApprovalStatus::AutoAllowed
        };
        assert_eq!(row.status, expected, "{writer}");
        assert_eq!(ended, !asks, "{writer}");
    }
}

/// A machine's apply that no card was answered for is not taken for one that
/// was, when the role is no longer readable once the call is past the gate.
#[tokio::test]
async fn a_machines_apply_nobody_answered_is_refused_when_the_role_cannot_be_read() {
    use super::super::approval_gate_tests::{direct, harness_workload, STEP_RUN, USER};
    let (mut h, states) = gate_in_a_team(crate::domain::team::MembershipRole::Admin).await;
    let team = h.tenant.clone();
    states.register(&team, DNS, ALICE).await.unwrap();
    let (workflow, workflows) = stored_workflow(APPLY_BY_AGENT, &team).await;
    let runs = stored_run(&workflow, ExecutionId(STEP_RUN), USER, &team).await;
    h.service = h
        .service
        .with_workflow_repository(workflows)
        .with_workflow_execution_repo(runs)
        .with_teams(
            Arc::new(crate::presentation::tenant_middleware::tests::UnreadableTeamRepo),
            Arc::new(TeamMembers(Vec::new())),
        );
    let workload = harness_workload();
    let id = workload.identity(&workload.subject(&team), &team);
    let scope =
        TenantScope::new(team.clone(), id.identity_kind.clone()).with_workload(Some(workload));
    let answer = direct(
        h.service
            .invoke_aegis_provider_state_tool(
                APPLY,
                &mut json!({ "name": "zaru-dns" }),
                h.step_execution,
                h.agent_id,
                Some(&id),
                &scope,
                None,
            )
            .await,
    );
    assert!(
        sentence_of(&answer).contains("could not be read"),
        "{answer}"
    );
    assert!(answer.get("resources").is_none(), "{answer}");
}

/// A machine's apply waits for a manager of the team and goes on once one
/// has answered its card.
#[tokio::test]
async fn a_machines_apply_goes_on_once_a_manager_answered_its_card() {
    use super::super::approval_gate_tests::{pending_id, USER};
    use crate::domain::tool_approval::ToolApprovalDecision;
    let (h, states) = gate_in_a_team(crate::domain::team::MembershipRole::Admin).await;
    h.team_managers.set(&h.tenant, USER);
    states.register(&h.tenant, DNS, ALICE).await.unwrap();
    let id = pending_id(
        h.call_as(h.workload_execution, APPLY, json!({ "name": "zaru-dns" }))
            .await,
    );
    let decided = h.decide(id, ToolApprovalDecision::Once).await.unwrap();
    let result = decided.result.unwrap_or_default();
    assert_eq!(result["check"], false, "{result} {:?}", decided.error);
    assert_eq!(result["version"], 1, "{result}");
}

/// The run `id` of `workflow` that `machine` started in `team`.
async fn stored_machine_run(
    workflow: &crate::domain::workflow::Workflow,
    id: ExecutionId,
    machine: &crate::domain::workload_identity_exchange::WorkloadInitiator,
    team: &TenantId,
) -> Arc<InMemoryWorkflowExecutionRepository> {
    let runs = stored_run(workflow, id, &machine.subject(team), team).await;
    let mut run = runs
        .find_by_id_for_tenant(team, id)
        .await
        .unwrap()
        .expect("the run is stored");
    run.workload_initiator = Some(machine.clone());
    runs.save_for_tenant(team, &run).await.unwrap();
    runs
}

/// A machine holds no role in a team, so an agent of its run asks the team's
/// managers also where the version lets agents apply unattended and a manager
/// stored the state: a yes runs the apply, a no does not.
#[tokio::test]
async fn a_machines_unattended_provider_state_apply_in_a_team_waits_for_a_manager() {
    use super::super::approval_gate_tests::{harness_workload, pending_id, USER};
    use crate::domain::tool_approval::{ToolApprovalDecision, ToolApprovalStatus};
    for decision in [ToolApprovalDecision::Once, ToolApprovalDecision::Deny] {
        let runs_it = decision == ToolApprovalDecision::Once;
        let (mut h, states) = gate_in_a_team(crate::domain::team::MembershipRole::Admin).await;
        let team = h.tenant.clone();
        h.team_managers.set(&team, USER);
        states.register(&team, DNS, ALICE).await.unwrap();
        let machine = harness_workload();
        let (workflow, workflows) = stored_workflow(APPLY_BY_AGENT, &team).await;
        let run = ExecutionId::new();
        let runs = stored_machine_run(&workflow, run, &machine, &team).await;
        let mut execution = Execution::new_with_id(
            ExecutionId::new(),
            h.agent_id,
            ExecutionInput {
                intent: None,
                input: json!({}),
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: Some(run.0),
                attachments: Vec::new(),
            },
            5,
            "gate-test-context".to_string(),
        );
        execution.tenant_id = team.clone();
        execution.initiating_user_sub = Some(machine.subject(&team));
        execution.workload_initiator = Some(machine);
        let agents = execution.id;
        h.service = h
            .service
            .with_workflow_repository(workflows)
            .with_workflow_execution_repo(runs);
        h.service.execution_service = Arc::new(LogsTestExecutionService { execution });

        let card = pending_id(
            h.call_as(agents, APPLY, json!({ "name": "zaru-dns" }))
                .await,
        );
        let refused = h
            .approvals
            .decide(card, &team, CAROL, ToolApprovalDecision::Once, &h.service)
            .await;
        assert!(refused.is_err(), "a plain member answered: {refused:?}");
        let answered = h.decide(card, decision).await.unwrap();
        if runs_it {
            let result = answered.result.unwrap_or_default();
            assert_eq!(result["check"], false, "{result} {:?}", answered.error);
            assert_eq!(result["version"], 1, "{result}");
        } else {
            assert_eq!(answered.status, ToolApprovalStatus::Denied);
            assert_eq!(answered.result, None);
        }
    }
}

/// A step of a run a machine started has its version's consent: unattended, it
/// goes on for a state a manager stored, and asks for anyone else's.
#[tokio::test]
async fn a_machines_unattended_apply_step_in_a_team_asks_unless_a_manager_stored_the_version() {
    use super::super::approval_gate_tests::harness_workload;
    use crate::application::tool_approval_service::ToolApprovalService;
    use crate::domain::tool_approval::{RequestPage, ToolApprovalRepository, ToolApprovalStatus};
    use crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;

    let (svc, team) = team_service();
    let states = platform_states();
    let cards = Arc::new(InMemoryToolApprovalRepository::new());
    let approvals = Arc::new(ToolApprovalService::new(
        cards.clone(),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
    ));
    let (workflow, workflows) = stored_workflow(APPLY_STEP, &team).await;
    let run = ExecutionId::new();
    let runs = stored_machine_run(&workflow, run, &harness_workload(), &team).await;
    let svc = svc
        .with_provider_state_service(states.clone())
        .with_tool_approvals(approvals)
        .with_workflow_repository(workflows)
        .with_workflow_execution_repo(runs);

    for (author, expected) in [
        (ALICE, ToolApprovalStatus::AutoAllowed),
        (CAROL, ToolApprovalStatus::Pending),
    ] {
        let stored = states.register(&team, DNS, author).await.unwrap();
        // A step that asks waits for its answer and does not end here.
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            svc.run_host_action(
                &team,
                run.0,
                Some("APPLY"),
                "provider_state_apply",
                r#"{"name":"zaru-dns"}"#,
            ),
        )
        .await;
        let rows = cards.list_requests(None, RequestPage::ALL).await.unwrap();
        let row = rows
            .iter()
            .find(|row| row.arguments["version"] == stored.version)
            .unwrap_or_else(|| panic!("{author}: the gate saw no apply"));
        assert_eq!(row.status, expected, "{author}");
    }
}

/// Who stored a state is asked in the team the call names, where its apply
/// acts, and not in the workspace its session is of.
#[tokio::test]
async fn who_stored_a_state_is_asked_in_the_team_the_call_names() {
    use super::super::approval_gate_tests::{STEP_RUN, USER};
    use crate::domain::workflow::StepApproval;
    let (mut h, states) = gate_in_a_team(crate::domain::team::MembershipRole::Admin).await;
    let team = h.tenant.clone();
    let own = TenantId::for_consumer_user(USER).unwrap();
    let (workflow, workflows) = stored_workflow(APPLY_BY_AGENT, &own).await;
    let runs = stored_run(&workflow, ExecutionId(STEP_RUN), USER, &own).await;
    h.service = h
        .service
        .with_workflow_repository(workflows)
        .with_workflow_execution_repo(runs);
    for (author, expected) in [
        (ALICE, StepApproval::Unattended),
        (CAROL, StepApproval::Ask),
    ] {
        let stored = states.register(&team, DNS, author).await.unwrap();
        let args = json!({
            "name": "zaru-dns",
            "version": stored.version,
            "tenant_id": team.as_str(),
        });
        let run = h
            .service
            .approval_of_agent_call(&own, h.step_execution, APPLY, &args, false)
            .await
            .expect("an agent of a run");
        assert_eq!(run.approval, expected, "{author}");
    }
}

/// A machine's unattended change of a provider state, a host state or a daemon
/// asks where it acts in a team, also from a session of another workspace, and
/// goes on in a person's own. A person's release goes on by the same rule.
#[tokio::test]
async fn a_machines_unattended_change_asks_in_a_team_only() {
    use super::super::approval_gate_tests::{STEP_RUN, USER};
    use crate::domain::workflow::StepApproval;
    const HOST_APPLY: &str = "aegis.host_state.apply";
    const RELEASE: &str = "aegis.edge.daemon.release";
    let (mut h, states) = gate_in_a_team(crate::domain::team::MembershipRole::Admin).await;
    let team = h.tenant.clone();
    let stored = states.register(&team, DNS, ALICE).await.unwrap();
    let own = TenantId::for_consumer_user(USER).unwrap();
    let yaml = APPLY_BY_AGENT.replace("aegis.provider_state.apply", "aegis.*");
    let (workflow, workflows) = stored_workflow(&yaml, &own).await;
    let runs = stored_run(&workflow, ExecutionId(STEP_RUN), USER, &own).await;
    h.service = h
        .service
        .with_workflow_repository(workflows)
        .with_workflow_execution_repo(runs);
    for (tool, in_the_team, by_a_machine, expected) in [
        (APPLY, true, true, StepApproval::Ask),
        (APPLY, false, true, StepApproval::Unattended),
        (HOST_APPLY, true, true, StepApproval::Ask),
        (RELEASE, true, true, StepApproval::Ask),
        (HOST_APPLY, false, true, StepApproval::Unattended),
        (RELEASE, false, true, StepApproval::Unattended),
        (RELEASE, true, false, StepApproval::Unattended),
    ] {
        let mut args = json!({ "name": "zaru-dns", "version": stored.version });
        if in_the_team {
            args["tenant_id"] = json!(team.as_str());
        }
        let run = h
            .service
            .approval_of_agent_call(&own, h.step_execution, tool, &args, by_a_machine)
            .await
            .expect("an agent of a run");
        assert_eq!(
            run.approval, expected,
            "{tool}, in the team: {in_the_team}, by a machine: {by_a_machine}"
        );
    }
}

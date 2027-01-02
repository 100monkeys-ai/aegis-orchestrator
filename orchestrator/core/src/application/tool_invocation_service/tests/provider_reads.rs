// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A person's one answer for the read tools of an own MCP server that a
//! provider registration names (AEGIS DEC-137 c10; aegis-architecture
//! ITEM-522), through the real service: the card raised when the
//! registration is stored, what a yes stores, and when it stands.

use super::*;
use crate::application::credential_service::{ToolCallActor, ToolCredentialSource};
use crate::application::provider_state_service::ProviderStateService;
use crate::application::tool_approval_service::{ToolApprovalError, ToolApprovalService};
use crate::application::tool_invocation_service::gateway::GatewayActing;
use crate::domain::credential::CredentialBindingId;
use crate::domain::iam::{IdentityKind, TenantScope, UserIdentity, ZaruTier};
use crate::domain::provider_read_confirmation::{InMemoryReadConfirmationRepository, OwnServer};
use crate::domain::provider_registration::{
    InMemoryProviderRegistrationRepository, ProviderRegistration,
};
use crate::domain::provider_state::InMemoryProviderStateRepository;
use crate::domain::secrets::SensitiveString;
use crate::domain::tool_approval::{
    ToolApprovalDecision, ToolApprovalId, ToolApprovalPolicy, ToolApprovalPolicyEffect,
    ToolApprovalPolicyId, ToolApprovalRepository, ToolApprovalStatus, PROVIDER_READS_TOOL,
};
use crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;
use serde_json::json;
use uuid::Uuid;

const ALICE: &str = "5e6f0000-alice";
const BOB: &str = "7a8b0000-bob";
const SERVER: &str = "github-ab12cd34";
const BINDING: Uuid = Uuid::from_u128(2);

/// The person's own server as the vault holds it, and one that can change.
/// With the flag, its secret is replaced while a call is being made out.
struct Vault(parking_lot::Mutex<OwnServer>, std::sync::atomic::AtomicBool);

#[async_trait::async_trait]
impl ToolCredentialSource for Vault {
    async fn tool_server_credential(
        &self,
        _: &ToolCallActor<'_>,
        _: &str,
    ) -> anyhow::Result<Option<SensitiveString>> {
        Ok(None)
    }

    async fn own_mcp_server(
        &self,
        _: &TenantId,
        _: &str,
        server: &str,
        chosen: Option<CredentialBindingId>,
    ) -> anyhow::Result<Option<OwnServer>> {
        let own = self.0.lock().clone();
        let picked = chosen.is_none_or(|id| id.0 == own.binding_id);
        Ok((server == SERVER && picked).then_some(own))
    }

    async fn own_mcp_handover(
        &self,
        tenant: &TenantId,
        person: &str,
        server: &str,
        chosen: Option<CredentialBindingId>,
    ) -> anyhow::Result<Option<crate::domain::own_mcp::OwnMcpHandover>> {
        let Some(stored) = self.own_mcp_server(tenant, person, server, chosen).await? else {
            return Ok(None);
        };
        if self.1.load(std::sync::atomic::Ordering::SeqCst) {
            self.0.lock().secret_replaced_at = Some(chrono::Utc::now());
        }
        Ok(Some(crate::domain::own_mcp::OwnMcpHandover {
            binding_id: CredentialBindingId(stored.binding_id),
            label: stored.label.clone(),
            server_url: stored.address.clone(),
            headers: Vec::new(),
            stored,
        }))
    }
}

struct Fixture {
    svc: ToolInvocationService,
    vault: Arc<Vault>,
    approvals: Arc<ToolApprovalService>,
    cards: Arc<InMemoryToolApprovalRepository>,
}

fn fixture() -> Fixture {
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
    let vault = Arc::new(Vault(
        parking_lot::Mutex::new(OwnServer {
            binding_id: BINDING,
            label: "Work".into(),
            address: "https://mcp.example.com/".into(),
            template: None,
            secret_replaced_at: None,
        }),
        std::sync::atomic::AtomicBool::new(false),
    ));
    let cards = Arc::new(InMemoryToolApprovalRepository::new());
    let bus = Arc::new(crate::infrastructure::event_bus::EventBus::new(64));
    let approvals = Arc::new(ToolApprovalService::new(cards.clone(), bus.clone()));
    let states = ProviderStateService::new(
        Arc::new(InMemoryProviderStateRepository::default()),
        Arc::new(InMemoryProviderRegistrationRepository::default()),
    )
    .with_read_confirmations(Arc::new(InMemoryReadConfirmationRepository::default()));
    let svc = ToolInvocationService::new(
        Arc::new(InMemorySealSessionRepository::new()),
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new()),
        Arc::new(SealMiddleware::new()),
        Arc::new(ToolRouter::new(ToolRouter::builtin_dispatchers())),
        fsal,
        volume_registry,
        Arc::new(FilteringAgentLifecycleService { agent, owner: None }),
        Arc::new(LogsTestExecutionService { execution }),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        bus,
        None,
    )
    .with_provider_state_service(Arc::new(states))
    .with_tool_approvals(approvals.clone())
    .with_tool_credentials(vault.clone());
    Fixture {
        svc,
        vault,
        approvals,
        cards,
    }
}

fn tenant() -> TenantId {
    TenantId::for_consumer_user(ALICE).unwrap()
}

fn alice() -> UserIdentity {
    UserIdentity {
        sub: ALICE.to_string(),
        realm_slug: "zaru-consumer".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::ConsumerUser {
            zaru_tier: ZaruTier::Pro,
            tenant_id: tenant(),
        },
    }
}

/// `person` in a conversation that chose the server's credential.
fn acting(person: Option<&str>) -> GatewayActing {
    let contexts = crate::domain::execution::ExecutionContexts::from_value(Some(
        &json!({ SERVER: [BINDING] }),
    ));
    ToolInvocationService::run_acting(person, None, contexts)
}

fn labels(read: &str) -> Value {
    json!({
        "name": "gh-labels", "server": SERVER,
        "kinds": [{ "kind": "label", "mode": "tools", "identity": ["owner", "repo", "name"],
                    "read": read, "create": "create_label" }],
    })
}

impl Fixture {
    async fn put(&self, registration: Value) -> Value {
        let person = alice();
        let answer = self
            .svc
            .invoke_aegis_provider_state_tool(
                "aegis.provider_state.provider.put",
                &mut json!({ "registration": registration }),
                ExecutionId::new(),
                AgentId(Uuid::nil()),
                Some(&person),
                &TenantScope::new(tenant(), alice().identity_kind),
                None,
            )
            .await;
        match answer {
            Ok(ToolInvocationResult::Direct(v)) => v,
            other => panic!("the registration was answered {other:?}"),
        }
    }

    async fn registration(&self) -> ProviderRegistration {
        let states = self.svc.provider_states().unwrap();
        states.get_provider(&tenant(), "gh-labels").await.unwrap()
    }

    /// Why no plan of `person` may call the read tools; `None` when it may.
    async fn refused(&self, person: Option<&str>) -> Option<String> {
        let registration = self.registration().await;
        self.svc
            .standing_reads(&tenant(), &acting(person), &registration)
            .await
            .err()
    }

    async fn ask(&self) -> Value {
        let registration = self.registration().await;
        self.svc
            .ask_for_reads(
                &tenant(),
                &acting(Some(ALICE)),
                &registration,
                ExecutionId::new(),
            )
            .await
    }

    /// Alice's yes to the card `answer` names, on the web.
    async fn yes(&self, answer: &Value) -> Result<Value, String> {
        let id = card_of(answer);
        let decided = self
            .approvals
            .decide_signed_in(
                id,
                &tenant(),
                ALICE,
                ToolApprovalDecision::Once,
                false,
                true,
                &self.svc,
            )
            .await
            .expect("the card is answered");
        match decided.error {
            Some(error) => Err(error),
            None => Ok(decided.result.expect("an approved card has its result")),
        }
    }

    /// What a plan of the state `repo-labels` answers Alice.
    async fn plan(&self) -> Value {
        let person = alice();
        let answer = self
            .svc
            .invoke_aegis_provider_state_tool(
                "aegis.provider_state.plan",
                &mut json!({ "name": "repo-labels" }),
                ExecutionId::new(),
                AgentId(Uuid::nil()),
                Some(&person),
                &TenantScope::new(tenant(), alice().identity_kind),
                None,
            )
            .await;
        match answer {
            Ok(ToolInvocationResult::Direct(v)) => v,
            other => panic!("the plan was answered {other:?}"),
        }
    }

    async fn stored_and_confirmed() -> Self {
        let f = fixture();
        let put = f.put(labels("get_label")).await;
        f.yes(&put["reads"]).await.expect("the yes is stored");
        assert_eq!(f.refused(Some(ALICE)).await, None);
        f
    }
}

#[track_caller]
fn card_of(answer: &Value) -> ToolApprovalId {
    assert_eq!(answer["status"], "approval_pending", "{answer}");
    ToolApprovalId::from_string(answer["approval_id"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn storing_a_provider_on_an_own_server_asks_its_person_once() {
    let f = fixture();
    let put = f.put(labels("get_label")).await;
    assert_eq!(put["provider"]["name"], "gh-labels", "{put}");
    let id = card_of(&put["reads"]);
    let card = f
        .approvals
        .get_for_user(id, &tenant(), ALICE)
        .await
        .unwrap();
    assert_eq!(card.tool_name, PROVIDER_READS_TOOL);
    assert_eq!(card.arguments["address"], "https://mcp.example.com/");
    assert_eq!(card.arguments["credential"], "Work");
    assert_eq!(card.arguments["reads"][0]["tool"], "get_label");
    assert!(
        card.summary.contains("without asking you again"),
        "{}",
        card.summary
    );

    assert!(f.refused(Some(ALICE)).await.is_some(), "no yes yet");
    // The same question again is the same card.
    assert_eq!(card_of(&f.ask().await), id);

    f.yes(&put["reads"]).await.expect("the yes is stored");
    assert_eq!(f.refused(Some(ALICE)).await, None);
    assert_eq!(f.ask().await["status"], "confirmed");
}

/// Another person, and a run that acts for nobody, find no yes, and nothing
/// waits for one: they are answered at once.
#[tokio::test]
async fn a_yes_serves_nobody_but_its_person() {
    let f = Fixture::stored_and_confirmed().await;
    assert!(f.refused(Some(BOB)).await.is_some());
    assert!(f.refused(None).await.is_some());
    let waiting = f
        .approvals
        .list_for_user(&tenant(), ALICE, Some(ToolApprovalStatus::Pending))
        .await
        .unwrap();
    assert!(waiting.is_empty(), "a refused plan asked: {waiting:?}");
}

#[tokio::test]
async fn a_yes_without_the_web_is_refused_and_stores_nothing() {
    let f = fixture();
    let put = f.put(labels("get_label")).await;
    let refused = f
        .approvals
        .decide_acknowledging(
            card_of(&put["reads"]),
            &tenant(),
            ALICE,
            ToolApprovalDecision::Once,
            true,
            &f.svc,
        )
        .await;
    assert!(
        matches!(refused, Err(ToolApprovalError::WebOnly(_))),
        "{refused:?}"
    );
    assert!(f.refused(Some(ALICE)).await.is_some());
}

/// What is stored when the call is made is compared, never what the card
/// once showed.
#[tokio::test]
async fn a_changed_server_or_tool_asks_again() {
    type Change = fn(&mut OwnServer);
    let changes: [(&str, Change); 4] = [
        // The same connection, with another secret in it.
        ("secret", |o| {
            o.secret_replaced_at = Some(chrono::Utc::now())
        }),
        ("address", |o| {
            o.address = "https://other.example.com/".into()
        }),
        ("name", |o| o.label = "Home".into()),
        ("credential", |o| o.binding_id = Uuid::from_u128(3)),
    ];
    for (what, change) in changes {
        let f = Fixture::stored_and_confirmed().await;
        change(&mut f.vault.0.lock());
        assert!(f.refused(Some(ALICE)).await.is_some(), "{what}");
    }

    let f = Fixture::stored_and_confirmed().await;
    let put = f.put(labels("read_label")).await;
    assert!(f.refused(Some(ALICE)).await.is_some());
    f.yes(&put["reads"])
        .await
        .expect("the new tool is confirmed");
    assert_eq!(f.refused(Some(ALICE)).await, None);
}

/// A secret replaced while the call is made out may already be the one in its
/// headers: the call is not sent.
#[tokio::test]
async fn a_secret_replaced_during_the_call_is_not_sent_under_the_old_yes() {
    for replaced in [false, true] {
        let f = Fixture::stored_and_confirmed().await;
        f.vault
            .1
            .store(replaced, std::sync::atomic::Ordering::SeqCst);
        let confirmed = f.vault.0.lock().clone();
        let acting = GatewayActing {
            user_id: Some(ALICE.into()),
            agent_id: AgentId(Uuid::nil()),
            workflow_id: None,
            contexts: Default::default(),
            has_execution_record: false,
            app: None,
        };
        let refused = f
            .svc
            .call_provider_tool(
                Uuid::nil(),
                &tenant(),
                &acting,
                SERVER,
                "get_label",
                json!({}),
                Some(&confirmed),
            )
            .await
            .expect_err("this node has no gateway to send it to")
            .to_string();
        assert_eq!(refused.contains("changed just now"), replaced, "{refused}");
    }
}

/// A card answered after a change confirms neither what it showed nor what
/// stands now.
#[tokio::test]
async fn a_yes_to_a_card_that_is_out_of_date_stores_nothing() {
    let f = fixture();
    let put = f.put(labels("get_label")).await;
    f.vault.0.lock().address = "https://other.example.com/".into();
    let refused = f.yes(&put["reads"]).await.unwrap_err();
    assert!(refused.contains("nothing was confirmed"), "{refused}");
    assert!(f.refused(Some(ALICE)).await.is_some());

    let id = card_of(&put["reads"]);
    let again = card_of(&f.ask().await);
    assert_ne!(again, id, "what is stored now is another question");
}

#[tokio::test]
async fn always_deny_on_a_read_tool_wins_over_the_yes() {
    for (tool, denies) in [
        (format!("{SERVER}.get_label"), true),
        (format!("{SERVER}.list_issues"), false),
    ] {
        let f = Fixture::stored_and_confirmed().await;
        let policy = ToolApprovalPolicy {
            id: ToolApprovalPolicyId::new(),
            tenant_id: tenant(),
            user_sub: ALICE.into(),
            tool_name: tool.clone(),
            binding_id: Some(BINDING.to_string()),
            profile_id: None,
            effect: ToolApprovalPolicyEffect::Deny,
            created_at: chrono::Utc::now(),
            created_by: ALICE.into(),
            revoked_at: None,
        };
        f.cards.insert_policy(&policy).await.unwrap();
        let refused = f.refused(Some(ALICE)).await;
        assert_eq!(refused.is_some(), denies, "{tool}: {refused:?}");
        let asked = f.ask().await;
        let status = if denies { "not_confirmed" } else { "confirmed" };
        assert_eq!(asked["status"], status, "{tool}: {asked}");
    }
}

#[tokio::test]
async fn a_yes_taken_back_stands_no_longer() {
    let f = Fixture::stored_and_confirmed().await;
    let states = f.svc.provider_states().unwrap();
    let standing = states
        .list_read_confirmations(&tenant(), ALICE)
        .await
        .unwrap();
    states
        .withdraw_reads(&tenant(), ALICE, standing[0].id)
        .await
        .unwrap();
    assert!(f.refused(Some(ALICE)).await.is_some());
}

/// A registration on a server its person has no connection to is refused. For
/// one whose connection is gone since, its person is told so, and no card is
/// raised that could name none.
#[tokio::test]
async fn with_no_credential_there_is_no_card() {
    let f = fixture();
    let mut elsewhere = labels("get_label");
    elsewhere["server"] = json!("gitlab-ab12cd34");
    let put = f.put(elsewhere.clone()).await;
    let refused = put["error"].as_str().unwrap_or_default();
    assert!(refused.contains("nothing was stored"), "{put}");

    let states = f.svc.provider_states().unwrap();
    let elsewhere = serde_json::from_value(elsewhere).unwrap();
    states
        .save_provider(&tenant(), elsewhere, ALICE)
        .await
        .unwrap();
    let asked = f.ask().await;
    assert_eq!(asked["status"], "not_confirmed", "{asked}");
    let message = asked["message"].as_str().unwrap();
    assert!(message.contains("gitlab-ab12cd34"), "{asked}");
}

/// A plan in the person's own conversation calls nothing without their yes,
/// says so, and hands them the one card to answer.
#[tokio::test]
async fn a_plan_without_a_yes_names_the_card_to_answer() {
    let f = fixture();
    let put = f.put(labels("get_label")).await;
    let person = alice();
    let scope = TenantScope::new(tenant(), alice().identity_kind);
    let manifest = "apiVersion: 100monkeys.ai/v1\nkind: ProviderState\nmetadata: { name: repo-labels }\nspec:\n  provider: gh-labels\n  resources:\n    - { id: bug, kind: label, owner: acme, repo: web, name: bug }\n";
    for (act, args) in [
        ("create", json!({ "manifest_yaml": manifest })),
        ("plan", json!({ "name": "repo-labels" })),
    ] {
        let answer = f
            .svc
            .invoke_aegis_provider_state_tool(
                &format!("aegis.provider_state.{act}"),
                &mut args.clone(),
                ExecutionId::new(),
                AgentId(Uuid::nil()),
                Some(&person),
                &scope,
                None,
            )
            .await;
        let Ok(ToolInvocationResult::Direct(answer)) = answer else {
            panic!("{act} was not answered")
        };
        assert!(answer.get("error").is_none(), "{act}: {answer}");
        if act == "plan" {
            assert_eq!(answer["resources"][0]["status"], "not_checked", "{answer}");
            assert_eq!(card_of(&answer["reads"]), card_of(&put["reads"]));
        }
    }
}

const LABELS_STATE: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: repo-labels }
spec:
  provider: gh-labels
  resources:
    - { id: bug, kind: label, owner: acme, repo: web, name: bug }
"#;

/// A state keeps the version of its provider it was stored with, so its plan
/// asks for the read tools of that version, also while a later one stands.
#[tokio::test]
async fn a_plan_asks_for_the_read_tools_of_its_states_own_version() {
    let f = Fixture::stored_and_confirmed().await;
    let states = f.svc.provider_states().unwrap();
    states
        .register(&tenant(), LABELS_STATE, ALICE)
        .await
        .unwrap();
    f.put(labels("read_label")).await;

    let plan = f.plan().await;
    let card = f
        .approvals
        .get_for_user(card_of(&plan["reads"]), &tenant(), ALICE)
        .await
        .unwrap();
    assert_eq!(card.arguments["reads"][0]["tool"], "get_label");
    assert_eq!(card.arguments["provider_version"], 1);
    f.yes(&plan["reads"]).await.expect("the yes is stored");
    let plan = f.plan().await;
    assert!(plan.get("not_checked").is_none(), "{plan}");
}

/// The card of an apply on an own server names the server as it is stored, and
/// its yes is for that one: another address, credential or secret is not what
/// its person read.
#[tokio::test]
async fn an_applys_yes_is_for_the_own_server_its_card_named() {
    type Change = fn(&mut OwnServer);
    const APPLY: &str = "aegis.provider_state.apply";
    let changes: [(&str, Option<Change>); 6] = [
        ("nothing", None),
        (
            "template",
            Some(|o| {
                o.template = Some(crate::domain::own_mcp::CredentialTemplate { apply: Vec::new() })
            }),
        ),
        (
            "secret",
            Some(|o| o.secret_replaced_at = Some(chrono::Utc::now())),
        ),
        (
            "address",
            Some(|o| o.address = "https://other.example.com/".into()),
        ),
        ("name", Some(|o| o.label = "Home".into())),
        ("credential", Some(|o| o.binding_id = Uuid::from_u128(3))),
    ];
    let manifest = "apiVersion: 100monkeys.ai/v1\nkind: ProviderState\nmetadata: { name: repo-labels }\nspec:\n  provider: gh-labels\n  resources:\n    - { id: bug, kind: label, owner: acme, repo: web, name: bug }\n";
    for (what, change) in changes {
        let f = Fixture::stored_and_confirmed().await;
        let states = f.svc.provider_states().unwrap();
        states.register(&tenant(), manifest, ALICE).await.unwrap();
        let (person, call) = (alice(), ExecutionId::new());
        let mut card = json!({ "name": "repo-labels" });
        f.svc
            .show_state_to_apply(APPLY, &tenant(), &mut card)
            .await
            .unwrap();
        let acting = f
            .svc
            .gateway_acting(AgentId(Uuid::nil()), call, &tenant(), Some(&person), None)
            .await;
        f.svc
            .show_plan_to_apply(&tenant(), call.0, &acting, &mut card)
            .await
            .unwrap();
        assert_eq!(card["address"], "https://mcp.example.com/", "{card}");
        assert_eq!(card["credential"], "Work", "{card}");

        if let Some(change) = change {
            change(&mut f.vault.0.lock());
        }
        let answer = f
            .svc
            .invoke_aegis_provider_state_tool(
                APPLY,
                &mut card,
                call,
                AgentId(Uuid::nil()),
                Some(&person),
                &TenantScope::new(tenant(), alice().identity_kind),
                None,
            )
            .await;
        let Ok(ToolInvocationResult::Direct(answer)) = answer else {
            panic!("{what}: the apply was not answered")
        };
        let refused =
            answer["error"] == crate::application::tools::builtin_calendar::CHANGED_SINCE_APPROVED;
        assert_eq!(refused, change.is_some(), "{what}: {answer}");
    }
}

/// In a team's workspace each member answers for themselves, and one who has
/// left has no yes there.
#[tokio::test]
async fn in_a_team_a_yes_is_its_members_own() {
    use crate::domain::team::{Membership, MembershipRepository, MembershipRole, Team};
    use crate::presentation::tenant_middleware::tests::{InMemoryMembershipRepo, InMemoryTeamRepo};

    let team = Team::provision(
        "Infra".into(),
        ALICE.into(),
        crate::domain::tenancy::TenantTier::Business,
    )
    .unwrap();
    let (teams, members) = (
        Arc::new(InMemoryTeamRepo::default()),
        Arc::new(InMemoryMembershipRepo::default()),
    );
    teams.insert(team.clone());
    for (sub, role) in [
        (ALICE, MembershipRole::Owner),
        (BOB, MembershipRole::Member),
    ] {
        members.insert(Membership::new_active(team.id, sub.into(), role));
    }
    let mut f = fixture();
    f.svc = f.svc.with_teams(teams, members.clone());
    let states = f.svc.provider_states().unwrap();
    let spec = serde_json::from_value(labels("get_label")).unwrap();
    let registration = states
        .save_provider(&team.tenant_id, spec, ALICE)
        .await
        .unwrap();
    let ask = |person: &'static str| {
        let (svc, team, registration) = (&f.svc, &team, &registration);
        async move {
            let acting = acting(Some(person));
            svc.ask_for_reads(&team.tenant_id, &acting, registration, ExecutionId::new())
                .await
        }
    };
    let alices = card_of(&ask(ALICE).await);
    let bobs = card_of(&ask(BOB).await);
    assert_ne!(alices, bobs, "each member is asked");
    f.approvals
        .decide_signed_in(
            bobs,
            &team.tenant_id,
            BOB,
            ToolApprovalDecision::Once,
            false,
            true,
            &f.svc,
        )
        .await
        .unwrap();
    assert_eq!(ask(BOB).await["status"], "confirmed");
    assert_eq!(ask(ALICE).await["status"], "approval_pending");

    members.revoke(&team.id, BOB).await.unwrap();
    assert_eq!(ask(BOB).await["status"], "not_confirmed");
}

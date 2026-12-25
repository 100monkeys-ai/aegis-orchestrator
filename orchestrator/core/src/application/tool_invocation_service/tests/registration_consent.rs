// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! An agent's `aegis.workflow.create` or `aegis.workflow.update` of a
//! manifest that declares `approval: unattended` registers nothing by
//! itself: `update` raises an approval card to the person at once, and
//! `create`'s run raises it from its step, to the run's person, once the
//! judges pass the manifest. The card carries the workflow,
//! its version, what runs unattended and each warning. Approving the card is
//! the consent and the acknowledgement, and registers exactly the manifest
//! the card showed, bound to its digest. No standing choice covers the card:
//! it is consent to one manifest (AEGIS ADR-164, Update of 2026-12-16, item
//! 3, as ruled for agents' registrations).

use super::*;
use crate::application::tool_approval_service::{ToolApprovalError, ToolApprovalService};
use crate::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
use crate::domain::tool_approval::{
    ToolApprovalDecision, ToolApprovalId, ToolApprovalPolicy, ToolApprovalPolicyEffect,
    ToolApprovalPolicyId, ToolApprovalRepository, ToolApprovalStatus, REGISTRATION_CONSENT_TOOL,
};
use crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;
use sha2::{Digest, Sha256};

const PERSON: &str = "alice-sub";

fn unattended_manifest(version: &str) -> String {
    format!(
        r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: deploy-web
  version: "{version}"
spec:
  initial_state: APPLY
  states:
    APPLY:
      kind: Action
      action: host_state_apply
      approval: unattended
      args:
        name: web
      transitions: []
"#
    )
}

fn digest(yaml: &str) -> String {
    hex::encode(Sha256::digest(yaml.as_bytes()))
}

struct Fixture {
    workflows: Arc<InMemoryWorkflowRepository>,
    approvals_repo: Arc<InMemoryToolApprovalRepository>,
    approvals: Arc<ToolApprovalService>,
    service: ToolInvocationService,
    /// Where `aegis.workflow.create` starts its run, so the test runs its step.
    starts: Arc<TestStartWorkflowExecutionUseCase>,
    tenant: TenantId,
}

fn fixture() -> Fixture {
    let workflows = Arc::new(InMemoryWorkflowRepository::new());
    let approvals_repo = Arc::new(InMemoryToolApprovalRepository::new());
    let approvals = Arc::new(ToolApprovalService::new(
        approvals_repo.clone(),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(64)),
    ));
    let (service, starts) = workflow_creating_service_judged_by(
        workflows.clone(),
        Arc::new(PassingJudgeExecutionService),
        test_agent_with_tools(&[]),
        None,
    );
    let service = service.with_tool_approvals(approvals.clone());
    Fixture {
        workflows,
        approvals_repo,
        approvals,
        service,
        starts,
        tenant: TenantId::for_consumer_user(PERSON).unwrap(),
    }
}

fn person(tenant: &TenantId) -> UserIdentity {
    UserIdentity {
        sub: PERSON.to_string(),
        realm_slug: "zaru-consumer".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::ConsumerUser {
            zaru_tier: ZaruTier::Free,
            tenant_id: tenant.clone(),
        },
    }
}

async fn create(f: &Fixture, yaml: &str) -> Value {
    let mut args = serde_json::json!({
        "manifest_yaml": yaml,
        "judge_agents": ["test-agent"],
    });
    // Through its run: the call starts it, and its step judges the manifest
    // and raises the card or registers it.
    let result = f
        .service
        .create_through_its_run(
            &f.starts,
            &mut args,
            ExecutionId::new(),
            AgentId::new(),
            1,
            &[],
            Some(&person(&f.tenant)),
            "zaru-pro",
            None,
            &consumer_tenant_scope(f.tenant.clone()),
        )
        .await
        .expect("workflow create answers");
    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected a direct payload");
    };
    payload
}

fn card_of(payload: &Value) -> ToolApprovalId {
    assert_eq!(payload["deployed"], false, "{payload}");
    assert_eq!(payload["status"], "approval_pending", "{payload}");
    ToolApprovalId::from_string(payload["approval_id"].as_str().expect("an approval id"))
        .expect("a valid approval id")
}

async fn registered_version(f: &Fixture) -> Option<String> {
    f.workflows
        .find_by_name_for_tenant(&f.tenant, "deploy-web")
        .await
        .unwrap()
        .map(|workflow| workflow.metadata.version.unwrap_or_default())
}

#[tokio::test]
async fn an_agents_unattended_manifest_raises_a_card_and_registers_nothing() {
    let f = fixture();
    let yaml = unattended_manifest("1.2.0");
    let id = card_of(&create(&f, &yaml).await);

    assert_eq!(
        registered_version(&f).await,
        None,
        "registered before consent"
    );
    let card = f
        .approvals
        .get_for_user(id, &f.tenant, PERSON)
        .await
        .unwrap();
    assert_eq!(card.tool_name, REGISTRATION_CONSENT_TOOL);
    assert_eq!(card.status, ToolApprovalStatus::Pending);
    assert_eq!(card.arguments["workflow"], "deploy-web");
    assert_eq!(card.arguments["version"], "1.2.0");
    assert_eq!(card.arguments["manifest_sha256"], digest(&yaml));
    assert_eq!(card.arguments["manifest_yaml"], yaml.as_str());
    assert!(
        card.arguments["unattended"].to_string().contains("APPLY"),
        "{}",
        card.arguments
    );
    assert!(
        card.arguments["warnings"].to_string().contains(
            "Registering deploy-web 1.2.0 lets every run of it call aegis.host_state.apply"
        ),
        "{}",
        card.arguments
    );
    assert_eq!(
        crate::domain::tool_approval::standing_allow_warning(&card.tool_name, false),
        None,
        "the card takes no standing allow, so it warns of none"
    );
}

#[tokio::test]
async fn approving_the_card_registers_the_manifest_it_shows() {
    let f = fixture();
    let yaml = unattended_manifest("1.2.0");
    let id = card_of(&create(&f, &yaml).await);

    let decided = f
        .approvals
        .decide(
            id,
            &f.tenant,
            PERSON,
            ToolApprovalDecision::Once,
            &f.service,
        )
        .await
        .expect("the person approves");
    assert_eq!(decided.error, None);
    assert_eq!(
        decided.result.as_ref().unwrap()["registered"]["version"],
        "1.2.0"
    );
    assert_eq!(registered_version(&f).await.as_deref(), Some("1.2.0"));
}

// AEGIS ADR-169, Update of 2026-12-24, item 7.
#[tokio::test]
async fn an_agents_manifest_giving_a_secret_to_a_step_open_to_any_host_raises_a_card() {
    let f = fixture();
    let yaml = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: deploy-web
  version: "1.2.0"
spec:
  initial_state: FETCH
  states:
    FETCH:
      kind: ContainerRun
      name: fetch
      image: "docker.io/library/alpine:3.20"
      command: ["true"]
      env:
        API_KEY: "((secret.search#key))"
      network:
        egress:
          - host: "*"
            ports: [443]
      transitions: []
"#;
    let payload = create(&f, yaml).await;
    let id = card_of(&payload);
    assert!(
        !payload["message"].to_string().contains("unattended"),
        "{payload}"
    );
    assert_eq!(registered_version(&f).await, None);
    let card = f
        .approvals
        .get_for_user(id, &f.tenant, PERSON)
        .await
        .unwrap();
    assert!(
        card.arguments["warnings"].to_string().contains("FETCH"),
        "{}",
        card.arguments
    );

    let decided = f
        .approvals
        .decide(
            id,
            &f.tenant,
            PERSON,
            ToolApprovalDecision::Once,
            &f.service,
        )
        .await
        .expect("the person approves");
    assert_eq!(decided.error, None);
    assert_eq!(registered_version(&f).await.as_deref(), Some("1.2.0"));
}

#[tokio::test]
async fn a_changed_manifest_needs_its_own_card() {
    let f = fixture();
    let first = card_of(&create(&f, &unattended_manifest("1.2.0")).await);
    let second = card_of(&create(&f, &unattended_manifest("1.3.0")).await);
    assert_ne!(first, second);

    f.approvals
        .decide(
            first,
            &f.tenant,
            PERSON,
            ToolApprovalDecision::Once,
            &f.service,
        )
        .await
        .unwrap();
    assert_eq!(
        registered_version(&f).await.as_deref(),
        Some("1.2.0"),
        "the first card registered the second manifest"
    );
    let still = f
        .approvals
        .get_for_user(second, &f.tenant, PERSON)
        .await
        .unwrap();
    assert_eq!(still.status, ToolApprovalStatus::Pending);
}

#[tokio::test]
async fn declining_the_card_registers_nothing() {
    let f = fixture();
    let id = card_of(&create(&f, &unattended_manifest("1.2.0")).await);
    f.approvals
        .decide(
            id,
            &f.tenant,
            PERSON,
            ToolApprovalDecision::Deny,
            &f.service,
        )
        .await
        .unwrap();
    assert_eq!(registered_version(&f).await, None);
}

/// The card is consent to one manifest: a standing allow does not answer
/// it, and "always" is not an answer to it.
#[tokio::test]
async fn no_standing_choice_covers_the_card() {
    let f = fixture();
    f.approvals_repo
        .insert_policy(&ToolApprovalPolicy {
            id: ToolApprovalPolicyId::new(),
            tenant_id: f.tenant.clone(),
            user_sub: PERSON.into(),
            tool_name: REGISTRATION_CONSENT_TOOL.into(),
            binding_id: None,
            profile_id: None,
            effect: ToolApprovalPolicyEffect::Allow,
            created_at: chrono::Utc::now(),
            created_by: PERSON.into(),
            revoked_at: None,
        })
        .await
        .unwrap();
    let id = card_of(&create(&f, &unattended_manifest("1.2.0")).await);
    assert_eq!(registered_version(&f).await, None);

    for decision in [
        ToolApprovalDecision::Always,
        ToolApprovalDecision::AlwaysDeny,
    ] {
        let refused = f
            .approvals
            .decide_acknowledging(id, &f.tenant, PERSON, decision, true, &f.service)
            .await;
        assert!(
            matches!(refused, Err(ToolApprovalError::EachCall(_))),
            "{decision:?}: {refused:?}"
        );
    }
    let card = f
        .approvals
        .get_for_user(id, &f.tenant, PERSON)
        .await
        .unwrap();
    assert_eq!(
        card.status,
        ToolApprovalStatus::Pending,
        "a refused answer decided it"
    );
}

#[tokio::test]
async fn a_manifest_that_only_asks_registers_at_once() {
    let f = fixture();
    let asking = unattended_manifest("1.2.0").replace("      approval: unattended\n", "");
    let payload = create(&f, &asking).await;
    assert_eq!(payload["deployed"], true, "{payload}");
    assert_eq!(registered_version(&f).await.as_deref(), Some("1.2.0"));
}

/// A create run's step whose manifest waits on its card (AEGIS DEC-54 C3
/// and C4, aa ITEM-74): the step is not done while the card waits, and it
/// names the card, so the run waits on it durably (the worker's
/// `host_action_outcome` wait, which survives a restart). The run then ends
/// `CREATED`, with the registered workflow, when the person approves, and
/// `NOT_CREATED` when they deny the card or it expires: the failed consent
/// check, C3's reason. A raised card never ends the run as `created`.
async fn create_step(
    f: &Fixture,
    yaml: &str,
) -> (
    uuid::Uuid,
    crate::application::tool_invocation_service::host_states::HostActionAnswer,
) {
    let run = ExecutionId::new();
    let builtin = f.starts.the_builtin_create_run().await;
    f.starts
        .record_run(&f.tenant, &builtin, run, Some(PERSON))
        .await;
    let request = serde_json::json!({
        "manifest_yaml": yaml,
        "judge_agents": ["test-agent"],
    })
    .to_string();
    let step = f
        .service
        .run_host_action(
            &f.tenant,
            run.0,
            None,
            "workflow_create",
            &serde_json::json!({ "request": request }).to_string(),
        )
        .await;
    (run.0, step)
}

/// What the run reads while it waits on `id`, as the worker reads it.
async fn outcome(
    f: &Fixture,
    run: uuid::Uuid,
    id: ToolApprovalId,
) -> crate::application::tool_invocation_service::host_states::HostActionAnswer {
    f.service
        .run_host_action(
            &f.tenant,
            run,
            None,
            "host_action_outcome",
            &serde_json::json!({ "approval_id": id.to_string() }).to_string(),
        )
        .await
}

fn card_the_run_waits_on(
    step: &crate::application::tool_invocation_service::host_states::HostActionAnswer,
) -> ToolApprovalId {
    assert!(
        !step.ok,
        "a step whose card still waits is done, so the run ends CREATED with no workflow: {:?}",
        step.result
    );
    let id = step.result["approval_pending"]["approval_id"]
        .as_str()
        .unwrap_or_else(|| {
            panic!(
                "the step names no card for the run to wait on: {:?}",
                step.result
            )
        });
    assert_eq!(
        step.result["approval_pending"]["tool"], REGISTRATION_CONSENT_TOOL,
        "{:?}",
        step.result
    );
    ToolApprovalId::from_string(id).expect("a valid approval id")
}

#[tokio::test]
async fn a_create_run_waits_on_its_card_and_ends_created_on_approval() {
    let f = fixture();
    let (run, step) = create_step(&f, &unattended_manifest("1.2.0")).await;
    let id = card_the_run_waits_on(&step);

    let waiting = outcome(&f, run, id).await;
    assert!(!waiting.ok, "{:?}", waiting.result);
    assert_eq!(
        waiting.result["approval_pending"]["approval_id"],
        id.to_string(),
        "the run stops waiting before its person answered: {:?} {:?}",
        waiting.result,
        waiting.sentence
    );
    assert_eq!(registered_version(&f).await, None);

    f.approvals
        .decide(
            id,
            &f.tenant,
            PERSON,
            ToolApprovalDecision::Once,
            &f.service,
        )
        .await
        .expect("the person approves");
    let done = outcome(&f, run, id).await;
    assert!(done.ok, "{:?} {:?}", done.result, done.sentence);
    assert_eq!(done.sentence, None);
    assert_eq!(
        done.result["workflow"]["name"], "deploy-web",
        "{:?}",
        done.result
    );
    assert_eq!(
        done.result["workflow"]["version"], "1.2.0",
        "{:?}",
        done.result
    );
    assert!(
        !done.result["workflow"]["workflow_id"].is_null(),
        "{:?}",
        done.result
    );
    assert_eq!(registered_version(&f).await.as_deref(), Some("1.2.0"));
}

#[tokio::test]
async fn a_create_run_ends_not_created_when_its_card_is_denied() {
    let f = fixture();
    let (run, step) = create_step(&f, &unattended_manifest("1.2.0")).await;
    let id = card_the_run_waits_on(&step);

    f.approvals
        .decide(
            id,
            &f.tenant,
            PERSON,
            ToolApprovalDecision::Deny,
            &f.service,
        )
        .await
        .expect("the person denies");
    let done = outcome(&f, run, id).await;
    assert!(!done.ok, "{:?}", done.result);
    assert!(
        done.result.get("approval_pending").is_none()
            && done.result.get("approval_running").is_none(),
        "the run still waits on a denied card: {:?}",
        done.result
    );
    let reason = done.sentence.unwrap_or_default();
    assert!(
        reason.starts_with("not created:")
            && reason.contains("consent")
            && reason.contains("denied"),
        "{reason}"
    );
    assert_eq!(registered_version(&f).await, None);
}

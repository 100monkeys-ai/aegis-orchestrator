// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A workflow run's gated calls follow its manifest, deterministically (AEGIS
//! ADR-164, Update of 2026-12-16, item 3): `approval: unattended | ask` on an
//! Action that touches the world, and `spec.approvals` by tool pattern for
//! the calls of Agent states' agents, default `ask`. The gate decides a run's
//! call from the registered manifest version, never from a person's UI
//! standing allow; consent is registering that version, by the tenant's
//! authority, with the warning acknowledged at registration.

use std::sync::Arc;

use aegis_orchestrator_core::application::tool_approval_service::{
    ApprovedCallRunner, GateOutcome, GatedCall, RunApproval, ToolApprovalError,
    ToolApprovalService, WorkloadApprovers, WORKLOAD_ANSWERS,
};
use aegis_orchestrator_core::domain::agent::AgentId;
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::shared_kernel::TenantId;
use aegis_orchestrator_core::domain::tool_approval::{
    standing_allow_warning, ApprovalContract, ToolApprovalDecision, ToolApprovalPolicy,
    ToolApprovalPolicyEffect, ToolApprovalPolicyId, ToolApprovalRepository, ToolApprovalRequest,
    ToolApprovalStatus,
};
use aegis_orchestrator_core::domain::workflow::{
    check_registration_consent, RegistrationConsent, RegistrationRefusal, StepApproval, Workflow,
};
use aegis_orchestrator_core::domain::workload_identity_exchange::{
    MachineTokenBinding, WorkloadInitiator,
};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
use serde_json::json;

const DEPLOY: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: deploy-web
  version: "1.2.0"
spec:
  initial_state: PLAN
  approvals:
    - tool_pattern: "aegis.provider_state.*"
      approval: unattended
    - tool_pattern: "*"
      approval: ask
  states:
    PLAN:
      kind: Action
      action: host_state_plan
      args:
        name: web
      transitions:
        - condition: on_success
          target: APPLY
    APPLY:
      kind: Action
      action: host_state_apply
      approval: unattended
      args:
        name: web
      transitions:
        - condition: on_success
          target: APPLY_PROD
    APPLY_PROD:
      kind: Action
      action: host_state_apply
      args:
        name: web-prod
      transitions: []
"#;

fn deploy() -> Workflow {
    WorkflowParser::parse_yaml(DEPLOY).unwrap_or_else(|e| panic!("the manifest parses: {e}"))
}

fn refusal_of(yaml: &str) -> String {
    match WorkflowParser::parse_yaml(yaml) {
        Ok(_) => panic!("the manifest was accepted:\n{yaml}"),
        Err(e) => e.to_string(),
    }
}

// ---------------------------------------------------------------------------
// The manifest
// ---------------------------------------------------------------------------

#[test]
fn a_step_takes_its_own_declared_approval_and_every_other_step_asks() {
    let wf = deploy();
    assert_eq!(
        wf.approval_of_step("APPLY", "host_state_apply", &["name"]),
        StepApproval::Unattended
    );
    assert_eq!(
        wf.approval_of_step("APPLY_PROD", "host_state_apply", &["name"]),
        StepApproval::Ask,
        "an Action with no approval asks: the default is ask"
    );
}

/// The gate never trusts a step's state as a claim: a state the manifest
/// does not have, a state that is not an Action, or one whose action or
/// arguments differ from the call is decided `ask`, never `unattended`.
#[test]
fn a_state_name_that_does_not_match_the_call_is_decided_ask() {
    let wf = deploy();
    for (state, action, keys) in [
        ("NOWHERE", "host_state_apply", &["name"][..]),
        ("APPLY", "edge_fleet_invoke", &["name"][..]),
        ("APPLY", "host_state_apply", &["name", "vars"][..]),
        ("APPLY", "host_state_apply", &[][..]),
        ("PLAN", "host_state_apply", &["name"][..]),
    ] {
        assert_eq!(
            wf.approval_of_step(state, action, keys),
            StepApproval::Ask,
            "{state} {action} {keys:?}"
        );
    }
}

#[test]
fn an_agents_call_takes_the_first_matching_rule_and_otherwise_asks() {
    let wf = deploy();
    assert_eq!(
        wf.approval_of_tool("aegis.provider_state.apply"),
        StepApproval::Unattended
    );
    assert_eq!(
        wf.approval_of_tool("aegis.host_state.apply"),
        StepApproval::Ask
    );
    let bare = WorkflowParser::parse_yaml(&DEPLOY.replace(
        "  approvals:\n    - tool_pattern: \"aegis.provider_state.*\"\n      approval: unattended\n    - tool_pattern: \"*\"\n      approval: ask\n",
        "",
    ))
    .unwrap();
    assert_eq!(
        bare.approval_of_tool("aegis.provider_state.apply"),
        StepApproval::Ask,
        "no rule: ask"
    );
}

#[test]
fn approval_on_an_action_that_touches_nothing_or_on_another_kind_is_refused_at_parse() {
    let on_plan = DEPLOY.replace(
        "      action: host_state_plan\n",
        "      action: host_state_plan\n      approval: unattended\n",
    );
    let refusal = refusal_of(&on_plan);
    assert!(
        refusal.contains(
            "approval is declared only on an action that touches the world; host_state_plan does not"
        ),
        "{refusal}"
    );

    let on_system = DEPLOY.replace(
        "    PLAN:\n      kind: Action\n      action: host_state_plan\n      args:\n        name: web\n",
        "    PLAN:\n      kind: System\n      command: \"true\"\n      approval: unattended\n",
    );
    refusal_of(&on_system);

    let unknown = DEPLOY.replace(
        "      approval: unattended\n      args:",
        "      approval: sometimes\n      args:",
    );
    refusal_of(&unknown);

    let empty_pattern = DEPLOY.replace("\"aegis.provider_state.*\"", "\"\"");
    let refusal = refusal_of(&empty_pattern);
    assert!(refusal.contains("spec.approvals"), "{refusal}");
}

// ---------------------------------------------------------------------------
// Registration: consent is registering the version
// ---------------------------------------------------------------------------

#[test]
fn registering_unattended_needs_the_tenants_authority() {
    let refused = check_registration_consent(
        &deploy(),
        &RegistrationConsent {
            authority: false,
            acknowledged_warnings: vec![
                "aegis.host_state.apply".into(),
                "aegis.provider_state.apply".into(),
            ],
        },
    );
    assert!(
        matches!(refused, Err(RegistrationRefusal::NoAuthority(_))),
        "{refused:?}"
    );
}

#[test]
fn registering_unattended_for_a_warned_tool_needs_its_warning_acknowledged() {
    let refused = check_registration_consent(
        &deploy(),
        &RegistrationConsent {
            authority: true,
            acknowledged_warnings: vec!["aegis.host_state.apply".into()],
        },
    );
    let Err(RegistrationRefusal::Unacknowledged(warnings)) = refused else {
        panic!("{refused:?}");
    };
    assert_eq!(
        warnings.iter().map(|w| w.tool.as_str()).collect::<Vec<_>>(),
        vec!["aegis.provider_state.apply"],
        "only the warning not acknowledged is answered"
    );
    for words in [
        "deploy-web 1.2.0",
        "aegis.provider_state.apply",
        "lets runs of it call",
        "In a team's it waits for an owner or an admin.",
        "including scheduled and CI-started runs",
        "It changes real infrastructure.",
    ] {
        assert!(
            warnings[0].sentence.contains(words),
            "{}",
            warnings[0].sentence
        );
    }

    check_registration_consent(
        &deploy(),
        &RegistrationConsent {
            authority: true,
            acknowledged_warnings: vec![
                "aegis.host_state.apply".into(),
                "aegis.provider_state.apply".into(),
            ],
        },
    )
    .expect("acknowledged, by the tenant's authority");
}

#[test]
fn a_manifest_that_only_asks_needs_no_consent() {
    let asking = DEPLOY
        .replace("      approval: unattended\n      args:", "      args:")
        .replace(
            "      approval: unattended\n    - tool_pattern",
            "      approval: ask\n    - tool_pattern",
        );
    let wf = WorkflowParser::parse_yaml(&asking).unwrap();
    check_registration_consent(
        &wf,
        &RegistrationConsent {
            authority: false,
            acknowledged_warnings: vec![],
        },
    )
    .expect("nothing unattended: anyone may register it");
}

// ---------------------------------------------------------------------------
// The gate
// ---------------------------------------------------------------------------

fn service() -> (Arc<InMemoryToolApprovalRepository>, ToolApprovalService) {
    let repo = Arc::new(InMemoryToolApprovalRepository::new());
    let service = ToolApprovalService::new(repo.clone(), Arc::new(EventBus::new(16)));
    (repo, service)
}

fn tenant() -> TenantId {
    TenantId::for_consumer_user("owner-sub").unwrap()
}

async fn standing(repo: &InMemoryToolApprovalRepository, effect: ToolApprovalPolicyEffect) {
    repo.insert_policy(&ToolApprovalPolicy {
        id: ToolApprovalPolicyId::new(),
        tenant_id: tenant(),
        user_sub: "owner-sub".into(),
        tool_name: "aegis.host_state.apply".into(),
        binding_id: None,
        profile_id: None,
        effect,
        created_at: chrono::Utc::now(),
        created_by: "owner-sub".into(),
        revoked_at: None,
    })
    .await
    .unwrap();
}

async fn gate(service: &ToolApprovalService, run_approval: Option<RunApproval>) -> GateOutcome {
    service
        .gate(GatedCall {
            key_scopes: None,
            tenant_id: &tenant(),
            user_sub: Some("owner-sub"),
            execution_id: ExecutionId::new(),
            agent_id: AgentId(uuid::Uuid::nil()),
            tool_name: "aegis.host_state.apply",
            arguments: &json!({"name": "web"}),
            security_context_name: "aegis-system-landing",
            conversation_id: None,
            profile_id: None,
            contexts: None,
            contract: ApprovalContract::default(),
            profile_bounds: &[],
            run_approval,
            workload: None,
        })
        .await
        .expect("gate")
}

fn declared(approval: StepApproval) -> Option<RunApproval> {
    Some(RunApproval {
        approval,
        workflow_id: "7a1c0de0-0000-4000-8000-000000000001".into(),
        version: "1.2.0".into(),
    })
}

/// A run's call the manifest declares unattended proceeds, and its request
/// names the manifest version that admitted it; a person's standing deny is
/// not consulted.
#[tokio::test]
async fn an_unattended_step_proceeds_admitted_by_its_manifest_version() {
    let (repo, service) = service();
    standing(&repo, ToolApprovalPolicyEffect::Deny).await;
    let GateOutcome::Proceed { approval_id } =
        gate(&service, declared(StepApproval::Unattended)).await
    else {
        panic!("an unattended step did not proceed");
    };
    let request = repo.find_request(approval_id).await.unwrap().unwrap();
    assert_eq!(request.status, ToolApprovalStatus::AutoAllowed);
    assert_eq!(request.policy_id, None, "no standing choice admitted it");
    let admitted = request
        .admitted_by
        .expect("the request names what admitted it");
    assert_eq!(admitted.workflow_id, "7a1c0de0-0000-4000-8000-000000000001");
    assert_eq!(admitted.version, "1.2.0");
}

/// A run's call the manifest leaves at `ask` waits for its person, whatever
/// standing allow they hold: a workflow run never consults a UI allow.
#[tokio::test]
async fn an_asking_step_waits_even_with_a_standing_allow() {
    let (repo, service) = service();
    standing(&repo, ToolApprovalPolicyEffect::Allow).await;
    let outcome = gate(&service, declared(StepApproval::Ask)).await;
    assert!(
        matches!(outcome, GateOutcome::Pending { .. }),
        "an asking step rode a standing allow: {outcome:?}"
    );
}

/// A call that is not a workflow run's still follows its person's standing
/// choice.
#[tokio::test]
async fn a_call_outside_a_run_still_follows_the_standing_allow() {
    let (repo, service) = service();
    standing(&repo, ToolApprovalPolicyEffect::Allow).await;
    let outcome = gate(&service, None).await;
    assert!(
        matches!(outcome, GateOutcome::Proceed { .. }),
        "{outcome:?}"
    );
}

// ---------------------------------------------------------------------------
// A run a workload started follows its manifest version too (AEGIS ADR-164,
// Update of 2026-12-16, items 3 and 4)
// ---------------------------------------------------------------------------

/// The tenant's approvers of a workload's card: `owner-sub` alone.
struct OwnerApproves;

#[async_trait::async_trait]
impl WorkloadApprovers for OwnerApproves {
    async fn may_answer(&self, _tenant: &TenantId, user_sub: &str) -> bool {
        user_sub == "owner-sub"
    }
}

#[derive(Default)]
struct CountingRunner(std::sync::Mutex<usize>);

#[async_trait::async_trait]
impl ApprovedCallRunner for CountingRunner {
    async fn run_approved_call(
        &self,
        _request: &ToolApprovalRequest,
    ) -> Result<serde_json::Value, String> {
        *self.0.lock().unwrap() += 1;
        Ok(json!({"applied": true}))
    }
}

fn a_workload() -> WorkloadInitiator {
    WorkloadInitiator {
        binding: MachineTokenBinding {
            id: uuid::Uuid::new_v4(),
            revision: 3,
        },
        issuer: uuid::Uuid::new_v4(),
        src: json!({ "repository": "acme/app", "ref": "refs/heads/main",
                     "sha": "0123abcd", "run_url": "https://github.com/acme/app/actions/runs/9" }),
    }
}

/// A gated call of a run `workload` started, made under its subject.
async fn workload_run_gate(
    service: &ToolApprovalService,
    workload: &WorkloadInitiator,
    run_approval: Option<RunApproval>,
) -> GateOutcome {
    let subject = workload.subject(&tenant());
    service
        .gate(GatedCall {
            key_scopes: None,
            tenant_id: &tenant(),
            user_sub: Some(&subject),
            execution_id: ExecutionId::new(),
            agent_id: AgentId(uuid::Uuid::nil()),
            tool_name: "aegis.host_state.apply",
            arguments: &json!({"name": "web"}),
            security_context_name: "aegis-system-landing",
            conversation_id: None,
            profile_id: None,
            contexts: None,
            contract: ApprovalContract::default(),
            profile_bounds: &[],
            run_approval,
            workload: Some(workload),
        })
        .await
        .expect("gate")
}

/// A run a workload started, of a version declaring the step unattended,
/// proceeds: the request names the manifest version that admitted it and
/// keeps the workload, and the owner's standing deny is not consulted.
#[tokio::test]
async fn a_workload_started_runs_unattended_step_proceeds_admitted_by_its_manifest_version() {
    let (repo, service) = service();
    let service = service.with_workload_approvers(Arc::new(OwnerApproves));
    standing(&repo, ToolApprovalPolicyEffect::Deny).await;
    let workload = a_workload();
    let GateOutcome::Proceed { approval_id } =
        workload_run_gate(&service, &workload, declared(StepApproval::Unattended)).await
    else {
        panic!("a workload's unattended step did not proceed");
    };
    let request = repo.find_request(approval_id).await.unwrap().unwrap();
    assert_eq!(request.status, ToolApprovalStatus::AutoAllowed);
    assert_eq!(request.policy_id, None);
    let admitted = request
        .admitted_by
        .as_ref()
        .expect("admitted by its version");
    assert_eq!(admitted.workflow_id, "7a1c0de0-0000-4000-8000-000000000001");
    assert_eq!(admitted.version, "1.2.0");
    assert_eq!(request.workload_initiator.as_ref(), Some(&workload));
}

/// The same step under `ask` waits on a card, whatever standing allow the
/// owner holds. The tenant's approver sees it and answers it once; a plain
/// member neither sees nor answers it; and "always" is refused with its
/// sentence, since no standing choice admits a workload's call.
#[tokio::test]
async fn a_workload_started_runs_asking_step_waits_for_the_tenants_approver() {
    let (repo, service) = service();
    let service = service.with_workload_approvers(Arc::new(OwnerApproves));
    standing(&repo, ToolApprovalPolicyEffect::Allow).await;
    let workload = a_workload();
    let outcome = workload_run_gate(&service, &workload, declared(StepApproval::Ask)).await;
    let GateOutcome::Pending { result } = outcome else {
        panic!("a workload's asking step did not wait: {outcome:?}");
    };
    let id = aegis_orchestrator_core::domain::tool_approval::ToolApprovalId::from_string(
        result["approval_id"].as_str().unwrap(),
    )
    .unwrap();
    let request = repo.find_request(id).await.unwrap().unwrap();
    assert_eq!(request.status, ToolApprovalStatus::Pending);
    assert_eq!(request.admitted_by, None);
    assert_eq!(request.workload_initiator.as_ref(), Some(&workload));

    let listed = service
        .list_for_user(&tenant(), "member-sub", None)
        .await
        .unwrap();
    assert!(listed.iter().all(|r| r.id != id), "{listed:?}");
    assert!(matches!(
        service.get_for_user(id, &tenant(), "member-sub").await,
        Err(ToolApprovalError::NotFound)
    ));
    let listed = service
        .list_for_user(&tenant(), "owner-sub", None)
        .await
        .unwrap();
    assert!(listed.iter().any(|r| r.id == id), "{listed:?}");

    let runner = CountingRunner::default();
    assert!(matches!(
        service
            .decide(
                id,
                &tenant(),
                "member-sub",
                ToolApprovalDecision::Once,
                &runner
            )
            .await,
        Err(ToolApprovalError::NotFound)
    ));
    for always in [
        ToolApprovalDecision::Always,
        ToolApprovalDecision::AlwaysDeny,
    ] {
        let refused = service
            .decide(id, &tenant(), "owner-sub", always, &runner)
            .await
            .unwrap_err();
        assert!(
            matches!(refused, ToolApprovalError::WorkloadStandingChoice),
            "{refused:?}"
        );
        assert_eq!(refused.to_string(), WORKLOAD_ANSWERS);
    }
    assert_eq!(*runner.0.lock().unwrap(), 0);
    service
        .decide(
            id,
            &tenant(),
            "owner-sub",
            ToolApprovalDecision::Once,
            &runner,
        )
        .await
        .expect("the approver answers it once");
    assert_eq!(*runner.0.lock().unwrap(), 1);
}

// ---------------------------------------------------------------------------
// The warning of a UI standing allow names only the calls it covers
// ---------------------------------------------------------------------------

#[test]
fn the_ui_warning_names_only_the_calls_a_ui_allow_covers() {
    let warning = standing_allow_warning("aegis.host_state.apply", true).unwrap();
    assert!(
        !warning.contains("scheduled and workflow runs"),
        "a UI allow covers no workflow run: {warning}"
    );
    for words in [
        "every future aegis.host_state.apply call in this profile",
        "from your conversations, connected clients and agent sessions",
        "Workflow runs follow their manifest",
        "It changes real infrastructure.",
        "We strongly advise approving each call.",
    ] {
        assert!(warning.contains(words), "{warning}");
    }
}

// ---------------------------------------------------------------------------
// `aegis schema validate` refuses what registration refuses
// ---------------------------------------------------------------------------

#[test]
fn schema_validate_refuses_an_approval_on_an_action_that_touches_nothing() {
    use aegis_orchestrator_core::application::schema_registry::SchemaRegistry;
    let registry = SchemaRegistry::build();
    assert!(registry.validate("workflow", DEPLOY).valid);
    let on_plan = DEPLOY.replace(
        "      action: host_state_plan\n",
        "      action: host_state_plan\n      approval: unattended\n",
    );
    let result = registry.validate("workflow", &on_plan);
    assert!(!result.valid, "accepted an approval on host_state_plan");
    assert!(
        result
            .errors
            .iter()
            .any(|e| e.contains("approval is declared only on an action that touches the world")),
        "{:?}",
        result.errors
    );
    let unknown = DEPLOY.replace(
        "      approval: unattended\n      args:",
        "      approval: sometimes\n      args:",
    );
    assert!(!registry.validate("workflow", &unknown).valid);
}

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

/// A workflow of one unattended step, FIX, of `action` with `args`.
fn one_step(action: &str, args: &[(&str, &str)]) -> String {
    let args: String = args
        .iter()
        .map(|(name, value)| format!("        {name}: {}\n", serde_json::json!(value)))
        .collect();
    format!(
        r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: fix-web
  version: "1.0.0"
spec:
  initial_state: FIX
  states:
    FIX:
      kind: Action
      action: {action}
      approval: unattended
      args:
{args}      transitions: []
"#
    )
}

/// What a person must acknowledge before `yaml` is registered.
fn warnings_of(yaml: &str) -> Vec<crate::domain::workflow::RegistrationWarning> {
    use crate::domain::workflow::{
        check_registration_consent, RegistrationConsent, RegistrationRefusal,
    };
    let workflow = crate::infrastructure::workflow_parser::WorkflowParser::parse_yaml(yaml)
        .expect("the manifest parses");
    let consent = RegistrationConsent {
        authority: true,
        acknowledged_warnings: Vec::new(),
    };
    match check_registration_consent(&workflow, &consent) {
        Ok(()) => Vec::new(),
        Err(RegistrationRefusal::Unacknowledged(warnings)) => warnings,
        Err(other) => panic!("not a warning: {other}"),
    }
}

/// The one warning of an unattended step.
fn warning_of(action: &str, args: &[(&str, &str)]) -> String {
    let warnings = warnings_of(&one_step(action, args));
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    warnings[0].sentence.clone()
}

const CHOOSES: &str = "chooses what";

#[test]
fn the_warning_says_who_chooses_a_root_command_the_run_fills_in() {
    let sentence = warning_of(
        "edge_fleet_invoke",
        &[
            ("target", "group:web"),
            ("tool", "cmd.run"),
            ("args", r#"{"command":"{{input.command}}"}"#),
        ],
    );
    assert!(
        sentence.contains(
            "Anyone who may start this workflow chooses what runs as root on group:web: \
             each run fills in the tool's arguments of step FIX."
        ),
        "{sentence}"
    );
}

#[test]
fn a_fixed_root_step_gets_no_such_words() {
    for args in [r#"{"command":"uptime"}"#, r#"{"command":"echo \{{name}}"}"#] {
        let sentence = warning_of(
            "edge_fleet_invoke",
            &[("target", "group:web"), ("tool", "cmd.run"), ("args", args)],
        );
        assert!(!sentence.contains("Anyone who may start"), "{sentence}");
    }
    let sentence = warning_of("host_state_apply", &[("name", "web")]);
    assert!(!sentence.contains(CHOOSES), "{sentence}");
}

#[test]
fn a_root_step_whose_servers_the_run_names_says_so() {
    let sentence = warning_of(
        "edge_fleet_invoke",
        &[
            ("target", "{{input.host}}"),
            ("tool", "cmd.run"),
            ("args", r#"{"command":"uptime"}"#),
        ],
    );
    assert!(
        sentence.contains(
            "Anyone who may start this workflow chooses where it runs as root: \
             each run fills in the servers of step FIX."
        ),
        "{sentence}"
    );
}

/// A checkout writes files of the run's tree, which the run names.
#[test]
fn a_checkout_says_the_run_brings_the_files() {
    let sentence = warning_of(
        "edge_fleet_invoke",
        &[
            ("target", "web-1"),
            ("tool", "host.checkout"),
            ("args", r#"{"path":"/srv/app"}"#),
        ],
    );
    assert!(
        sentence.contains("each run fills in the files of step FIX."),
        "{sentence}"
    );
}

/// Under a plan's context a fleet call is not root; under one the run names
/// it may be.
#[test]
fn the_words_are_for_a_step_that_runs_as_root() {
    let with_context = |context: &str| {
        warning_of(
            "edge_fleet_invoke",
            &[
                ("target", "web-1"),
                ("tool", "{{input.tool}}"),
                ("security_context", context),
            ],
        )
    };
    assert!(!with_context("zaru-pro").contains(CHOOSES));
    assert!(with_context("host-admin").contains(CHOOSES));
    assert!(with_context("{{input.context}}").contains(CHOOSES));
}

/// A `tool_call` of the fleet tool is the same step written another way.
#[test]
fn a_tool_call_of_a_root_tool_gets_the_same_words() {
    let call = |args: &str| {
        warning_of(
            "tool_call",
            &[("tool", "aegis.edge.fleet.invoke"), ("args", args)],
        )
    };
    let filled =
        call(r#"{"target":"web-1","tool":"cmd.run","args":{"command":"{{input.command}}"}}"#);
    assert!(
        filled.contains("each run fills in the tool's arguments of step FIX."),
        "{filled}"
    );
    let fixed = call(r#"{"target":"web-1","tool":"cmd.run","args":{"command":"uptime"}}"#);
    assert!(!fixed.contains(CHOOSES), "{fixed}");
}

/// Only an owner, an admin or a CI run starts a run that changes a host's
/// state or its daemon, so the words name them.
#[test]
fn a_host_state_or_a_daemon_the_run_fills_in_is_said_too() {
    let sentence = warning_of(
        "host_state_apply",
        &[("name", "web"), ("vars", r#"{"tag":"{{input.tag}}"}"#)],
    );
    assert!(
        sentence.contains(
            "The owner, admin or CI run that starts this workflow chooses what changes as root: \
             each run fills in the variables of step FIX."
        ),
        "{sentence}"
    );

    let release = |url: &str| {
        warnings_of(&one_step(
            "edge_daemon_release",
            &[
                ("target", "web-1"),
                ("url", url),
                (
                    "sha256",
                    "0000000000000000000000000000000000000000000000000000000000000000",
                ),
            ],
        ))
    };
    assert!(release("https://example.test/aegis").is_empty());
    let filled = release("{{input.url}}");
    assert_eq!(filled.len(), 1, "{filled:?}");
    assert_eq!(filled[0].tool, "aegis.edge.daemon.release");
    assert!(filled[0].sentence.contains("the daemon's address"));
}

/// What the warning says of each run is what the gate does: a step the run
/// fills in does not pass every run (zaru Q-127), a fixed one does.
#[test]
fn the_warning_says_which_runs_ask() {
    const WAITS: &str = "any other run waits there for an owner or an admin";
    let command = |command: &str| {
        let args = format!(r#"{{"command":"{command}"}}"#);
        warning_of(
            "edge_fleet_invoke",
            &[
                ("target", "group:web"),
                ("tool", "cmd.run"),
                ("args", args.as_str()),
            ],
        )
    };
    let filled = command("{{input.command}}");
    assert!(filled.contains(WAITS), "{filled}");
    assert!(!filled.contains("every run"), "{filled}");
    for said in [
        "In a person's own workspace such a step asks no one.",
        "a schedule or a webhook of theirs",
        "A run that an agent starts counts as the run the agent works in",
        "Whoever holds the secret of a webhook that starts this workflow chooses what runs as root.",
    ] {
        assert!(filled.contains(said), "{filled}");
    }
    let fixed = command("uptime");
    assert!(!fixed.contains(WAITS), "{fixed}");
    assert!(!fixed.contains("webhook"), "{fixed}");
    assert!(fixed.contains("lets every run of it call"), "{fixed}");
}

/// The same of a rule that lets agents call a root tool unattended.
#[test]
fn the_warning_of_an_agents_rule_says_which_runs_ask() {
    let ruled = |tool: &str| {
        let yaml = one_step("host_state_plan", &[("name", "web")])
            .replace("      approval: unattended\n", "")
            .replace(
                "  states:\n",
                &format!(
                    "  approvals:\n    - tool_pattern: \"{tool}\"\n      approval: unattended\n  states:\n"
                ),
            );
        let warnings = warnings_of(&yaml);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        warnings[0].sentence.clone()
    };
    for tool in ["aegis.host_state.apply", "aegis.edge.fleet.invoke"] {
        let sentence = ruled(tool);
        assert!(sentence.contains("An agent's call of it"), "{sentence}");
        assert!(
            sentence.contains("asks no one in a person's own workspace"),
            "{sentence}"
        );
        assert!(!sentence.contains("every run"), "{sentence}");
    }
    // A machine has no role in a team, so its apply asks there in any CI run;
    // a fleet call goes on in one that started by itself.
    let apply = ruled("aegis.host_state.apply");
    assert!(
        apply.contains("any run CI started included, it waits for an owner or an admin"),
        "{apply}"
    );
    assert!(!apply.contains("landed files"), "{apply}");
    let fleet = ruled("aegis.edge.fleet.invoke");
    assert!(fleet.contains("landed files"), "{fleet}");
    let provider = ruled("aegis.provider_state.apply");
    assert!(
        provider.contains("in a run CI started asks no one in a person's own workspace"),
        "{provider}"
    );
    assert!(
        provider.contains("In a team's it waits for an owner or an admin"),
        "{provider}"
    );
    assert!(!provider.contains("every run"), "{provider}");
}

/// An apply with an App's connection asks when its run fills in the state or
/// the connection, so nobody is told that it does not.
#[test]
fn the_warning_of_an_apply_says_which_steps_ask() {
    const APP: &str = "0b1e2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";
    let apply = |name: &str, connection: &str| {
        one_step(
            "provider_state_apply",
            &[("name", name), ("connection", connection)],
        )
    };
    for filled in [
        apply("{{input.name}}", APP),
        apply("sites", "{{input.connection}}"),
    ] {
        let warnings = warnings_of(&filled);
        assert!(warnings.is_empty(), "{warnings:?}");
    }
    let fixed = apply("sites", APP);
    let warnings = warnings_of(&fixed);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let sentence = &warnings[0].sentence;
    assert!(sentence.contains("lets every run of it call"), "{sentence}");

    let both = fixed.replace(
        "      transitions: []\n",
        &format!(
            "      transitions:\n        - condition: on_success\n          target: CHOSEN\n    CHOSEN:\n      kind: Action\n      action: provider_state_apply\n      approval: unattended\n      args:\n        name: \"{{{{input.name}}}}\"\n        connection: \"{APP}\"\n      transitions: []\n"
        ),
    );
    let warnings = warnings_of(&both);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let sentence = &warnings[0].sentence;
    assert!(!sentence.contains("every run"), "{sentence}");
    assert!(sentence.contains("CHOSEN asks all the same"), "{sentence}");
    assert!(!sentence.contains("FIX"), "{sentence}");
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

/// zaru ITEM-2566: every answer an agent gets for a workflow that calls
/// Carbon Forge and names no tree warns of it, and none refuses it.
#[tokio::test]
async fn a_workflow_calling_carbon_forge_without_a_tree_is_warned_of_in_each_answer() {
    let mut f = fixture();
    f.service = f.service.with_run_tree_server("carbon-forge");
    let warned = |answer: &Value| {
        assert!(
            answer["warnings"][0]
                .as_str()
                .is_some_and(|w| w.contains("FIX (alerts.heartbeat)")),
            "{answer}"
        );
    };
    let direct = |result: ToolInvocationResult| match result {
        ToolInvocationResult::Direct(payload) => payload,
        _ => panic!("expected a direct payload"),
    };
    let unattended = one_step("tool_call", &[("tool", "carbon-forge.alerts.heartbeat")]);
    let asking = unattended.replace("      approval: unattended\n", "");

    let valid = direct(
        f.service
            .invoke_aegis_workflow_validate_tool(&serde_json::json!({ "manifest_yaml": asking }))
            .await
            .unwrap(),
    );
    assert_eq!(valid["valid"], true, "{valid}");
    warned(&valid);

    let started = direct(
        f.service
            .invoke_aegis_workflow_create_tool(
                &mut serde_json::json!({
                    "manifest_yaml": asking,
                    "judge_agents": ["test-agent"],
                }),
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
            .unwrap(),
    );
    assert_eq!(started["status"], "started", "{started}");
    warned(&started);

    // Registered by the person's approval of its card, with the warning.
    let id = card_of(&create(&f, &unattended).await);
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
    warned(&decided.result.as_ref().unwrap()["registered"]);

    let updated = direct(
        f.service
            .invoke_aegis_workflow_update_tool(
                &mut serde_json::json!({
                    "manifest_yaml": asking.replace("1.0.0", "1.0.1"),
                }),
                ExecutionId::new(),
                AgentId::new(),
                Some(&person(&f.tenant)),
                "zaru-pro",
                None,
                &consumer_tenant_scope(f.tenant.clone()),
            )
            .await
            .unwrap(),
    );
    assert_eq!(updated["updated"], true, "{updated}");
    warned(&updated);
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

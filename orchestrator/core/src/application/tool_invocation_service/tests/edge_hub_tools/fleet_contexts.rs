// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A fleet call runs under a security context that each host declares for
//! itself. Nobody is asked to approve one that none of its hosts can run, and
//! the card of any other names the hosts that may refuse it.

use super::super::super::approval_gate_tests::security_context;
use super::*;
use crate::application::tool_approval_service::ToolApprovalService;
use crate::domain::edge::{security_contexts_label, SECURITY_CONTEXTS_LABEL};
use crate::domain::tool_approval::{RequestPage, ToolApprovalRequest};

/// What a card says of the hosts that may refuse its call.
const MAY_REFUSE: &str = "hosts_that_may_refuse";

/// The context [`security_context`] makes, which a direct call runs under.
const CALLERS: &str = "gate-test-context";

/// A host of ALICE's whose daemon says it holds `contexts`, or says nothing.
async fn host(w: &World, name: &str, contexts: Option<&[&str]>) -> NodeId {
    let mut host = edge(&tenant(ALICE), &[]);
    host.display_name = name.to_string();
    if let Some(contexts) = contexts {
        host.capabilities.custom_labels.insert(
            SECURITY_CONTEXTS_LABEL.to_string(),
            security_contexts_label(contexts.iter().copied()),
        );
    }
    w.edges.upsert(&host).await.unwrap();
    host.node_id
}

async fn cards(gate: &ToolApprovalService) -> Vec<ToolApprovalRequest> {
    gate.list_all(None, RequestPage::ALL).await.unwrap()
}

/// A step of a run of ALICE's that calls `tool` on `target` under `context`.
async fn step(
    w: &World,
    target: Value,
    tool: &str,
    context: &str,
) -> crate::application::tool_invocation_service::host_states::HostActionAnswer {
    let run = run_of(w, ALICE).await;
    let args = json!({
        "target": target.to_string(),
        "tool": tool,
        "security_context": context,
        MAY_REFUSE: "none",
    });
    w.service
        .run_host_action(
            &tenant(ALICE),
            run,
            None,
            "edge_fleet_invoke",
            &args.to_string(),
        )
        .await
}

/// `w`, whose tools an agent of ALICE's in no run may call, and that agent's
/// execution.
pub(super) async fn with_an_agent(mut w: World) -> (World, Execution) {
    let agent = test_agent_with_tools(&[]);
    let mut execution = Execution::new_with_id(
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
        CALLERS.to_string(),
    );
    execution.tenant_id = tenant(ALICE);
    execution.initiating_user_sub = Some(ALICE.to_string());
    let contexts =
        crate::infrastructure::security_context::InMemorySecurityContextRepository::new();
    contexts.save(security_context("aegis.*")).await.unwrap();
    w.service.security_context_repo = Arc::new(contexts);
    w.service.agent_lifecycle = Arc::new(FilteringAgentLifecycleService { agent, owner: None });
    w.service.execution_service = Arc::new(LogsTestExecutionService {
        execution: execution.clone(),
    });
    (w, execution)
}

/// The direct call of `host.facts` on every host, as the agent makes it.
pub(super) async fn call_all(w: &World, execution: &Execution) -> Result<Value, String> {
    let args = json!({ "target": "All", "tool_name": "host.facts", MAY_REFUSE: "none" });
    let answer = w
        .service
        .invoke_tool_internal(
            &execution.agent_id,
            execution.id,
            tenant(ALICE),
            1,
            Vec::new(),
            "aegis.edge.fleet.invoke".to_string(),
            args,
        )
        .await;
    match answer {
        Ok(ToolInvocationResult::Direct(v)) => Ok(v),
        Ok(other) => panic!("answered {other:?}"),
        Err(e) => Err(e.to_string()),
    }
}

#[tokio::test]
async fn nobody_is_asked_about_a_step_that_none_of_its_hosts_can_run() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let one = host(&w, "node-1", Some(&["host-admin"])).await;
    let two = host(&w, "node-2", Some(&["host-admin", "backup"])).await;
    let (guard_1, seen_1) = hub(&w, one, facts);
    let (guard_2, seen_2) = hub(&w, two, facts);

    let answer = step(&w, json!("All"), "host.facts", "zaru-business").await;

    assert!(!answer.ok);
    assert!(answer.result.get("approval_pending").is_none());
    assert!(cards(&gate).await.is_empty(), "a person was asked");
    let said = answer.sentence.unwrap_or_default();
    for named in [
        "zaru-business",
        "node-1",
        &one.to_string(),
        "node-2",
        &two.to_string(),
        "All of them hold host-admin.",
    ] {
        assert!(said.contains(named), "{named}: {said}");
    }
    drop((guard_1, guard_2));
    assert!(seen_1.await.unwrap().is_empty());
    assert!(seen_2.await.unwrap().is_empty());
}

#[tokio::test]
async fn nobody_is_asked_about_a_direct_call_that_none_of_its_hosts_can_run() {
    let gate = approvals();
    let (w, agent) = with_an_agent(world_with(None, Some(gate.clone()))).await;
    let one = host(&w, "node-1", Some(&["host-admin"])).await;
    let (guard, seen) = hub(&w, one, facts);

    let said = call_all(&w, &agent).await.expect_err("it was not refused");

    for named in [CALLERS, "node-1", &one.to_string(), "host-admin"] {
        assert!(said.contains(named), "{named}: {said}");
    }
    assert!(cards(&gate).await.is_empty(), "a person was asked");
    drop(guard);
    assert!(seen.await.unwrap().is_empty());
}

/// The card names each host that lacks the context and each whose daemon does
/// not say, as one from before it said so, and no other; what the caller wrote
/// there is not shown.
#[tokio::test]
async fn the_card_names_the_hosts_that_may_refuse_the_call() {
    let gate = approvals();
    let (w, agent) = with_an_agent(world_with(None, Some(gate.clone()))).await;
    let holds = host(&w, "node-1", Some(&[CALLERS])).await;
    let lacks = host(&w, "node-2", Some(&["host-admin"])).await;
    let silent = host(&w, "node-3", None).await;

    let asked = call_all(&w, &agent).await.unwrap();
    assert_eq!(asked["status"], "approval_pending", "{asked}");
    let held = step(&w, json!("All"), "host.facts", CALLERS).await;
    assert!(held.result.get("approval_pending").is_some());

    let cards = cards(&gate).await;
    assert_eq!(cards.len(), 2);
    for card in cards {
        let shown = card.arguments[MAY_REFUSE].as_str().unwrap();
        let line = |id: NodeId| shown.lines().find(|l| l.contains(&id.to_string()));
        assert!(line(holds).is_none(), "{shown}");
        let lacking = line(lacks).unwrap();
        assert!(lacking.contains("does not hold"), "{shown}");
        assert!(lacking.contains("host-admin"), "{shown}");
        assert!(line(silent).unwrap().contains("not known"), "{shown}");
    }
}

/// A host that has not said which contexts it holds is not taken to lack one.
#[tokio::test]
async fn a_call_on_a_host_that_does_not_say_still_asks() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    host(&w, "node-1", Some(&["host-admin"])).await;
    host(&w, "node-2", None).await;
    let held = step(&w, json!("All"), "host.facts", "zaru-business").await;
    assert!(held.result.get("approval_pending").is_some());
}

#[tokio::test]
async fn a_card_whose_hosts_all_hold_the_context_says_nothing_of_them() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    host(&w, "node-1", Some(&["host-admin"])).await;
    let held = step(&w, json!("All"), "host.facts", "host-admin").await;
    assert!(held.result.get("approval_pending").is_some());
    let card = cards(&gate).await.remove(0);
    assert!(card.arguments.get(MAY_REFUSE).is_none());
}

/// A command on a host whose own edge is away is run by the host's live hub,
/// under the contexts of the hub. Any other tool runs on the host's own edge.
#[tokio::test]
async fn the_contexts_of_the_hub_count_for_a_command_that_goes_through_it() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let mut hub_a = edge(&tenant(ALICE), &[SSH_HUB_CAPABILITY, "ssh.host.run"]);
    hub_a.capabilities.custom_labels.insert(
        SECURITY_CONTEXTS_LABEL.to_string(),
        security_contexts_label(["host-admin"]),
    );
    w.edges.upsert(&hub_a).await.unwrap();
    let away = away_behind(&w, hub_a.node_id, "member-1").await;
    let (_guard, _seen) = hub(&w, hub_a.node_id, facts);
    let target = json!({ "Node": away.to_string() });

    let refused = step(&w, target.clone(), "cmd.run", "zaru-business").await;
    let said = refused.sentence.unwrap_or_default();
    assert!(said.contains(&hub_a.node_id.to_string()), "{said}");
    assert!(cards(&gate).await.is_empty(), "a person was asked");

    let held = step(&w, target, "host.facts", "zaru-business").await;
    assert!(held.result.get("approval_pending").is_some());
}

/// A target that names no host of the workspace is put to nobody.
#[tokio::test]
async fn nobody_is_asked_about_a_call_that_names_no_host() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let bobs = edge(&tenant(BOB), &[]);
    w.edges.upsert(&bobs).await.unwrap();
    for target in [json!("All"), json!({ "Node": bobs.node_id.to_string() })] {
        let answer = step(&w, target.clone(), "host.facts", "host-admin").await;
        assert!(!answer.ok, "{target}");
        assert!(cards(&gate).await.is_empty(), "{target}");
    }
}

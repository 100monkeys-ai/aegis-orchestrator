// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! In a team's workspace an unattended apply of a host state goes on for a
//! version one of the team's owner and admins stored and asks for any other,
//! and an apply by tool asks nobody it would then refuse (ADR-111 clause 8,
//! ADR-164).

use super::*;
use crate::application::tool_approval_service::ToolApprovalService;
use crate::application::tool_invocation_service::host_states::HostActionAnswer;
use crate::domain::tool_approval::{RequestPage, ToolApprovalRequest, ToolApprovalStatus};

const APPLY: &str = "aegis.host_state.apply";

/// A workflow whose steps apply `motd` unattended, APPLY as it is stored and
/// TAG with a variable set, and whose agents' applies are unattended too.
const UNATTENDED_APPLIES: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: nightly-motd
  version: "1.0.0"
spec:
  initial_state: APPLY
  approvals:
    - tool_pattern: "aegis.host_state.apply"
      approval: unattended
  states:
    APPLY:
      kind: Action
      action: host_state_apply
      approval: unattended
      args:
        name: motd
      transitions:
        - condition: on_success
          target: TAG
    TAG:
      kind: Action
      action: host_state_apply
      approval: unattended
      args:
        name: motd
        vars: '{"greeting":"hello"}'
      transitions: []
"#;

/// The host state `motd`, one file on the host `node`.
fn motd(node: NodeId) -> String {
    format!(
        "apiVersion: 100monkeys.ai/v1\nkind: HostState\nmetadata: {{ name: motd }}\nspec:\n  \
         target: {{ Node: {node} }}\n  resources:\n    \
         - {{ id: motd, kind: file, path: /etc/motd, content: hi }}\n"
    )
}

/// What a host answers an apply of `motd`.
fn applied(_: &str, args: &Value) -> Value {
    let motd = json!({ "id": "motd", "kind": "file", "status": "changed", "diff": "" });
    json!({ "check": args["check"], "changed": 1, "failed": 0, "resources": [motd] })
}

/// A team's world whose cards its owner and its admin answer, with one host
/// and the host state `motd` on it, stored by `ALICE`; the workflow
/// [`UNATTENDED_APPLIES`] of the team's, and a run of it.
struct Deploy {
    w: World,
    team: TenantId,
    gate: Arc<ToolApprovalService>,
    node: NodeId,
    run: ExecutionId,
}

/// The [`Deploy`] whose run `starter` started.
async fn deploy_started_by(starter: &str) -> Deploy {
    let gate = Arc::new(
        ToolApprovalService::new(
            Arc::new(
                crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository::new(),
            ),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
        )
        .with_workload_approvers(Arc::new(ManagersAnswer)),
    );
    let (mut w, team) = team_world_with(Some(gate.clone()));
    let host = edge(&team, &[]);
    w.edges.upsert(&host).await.unwrap();
    w.host_states
        .register(&team, &motd(host.node_id), ALICE)
        .await
        .unwrap();
    let mut workflow =
        crate::infrastructure::workflow_parser::WorkflowParser::parse_yaml(UNATTENDED_APPLIES)
            .expect("the manifest parses");
    workflow.tenant_id = team.clone();
    let mut run = started_by(&team, workflow.id, starter);
    run.input = json!({});
    w.runs.save_for_tenant(&team, &run).await.unwrap();
    let workflows = crate::infrastructure::repositories::InMemoryWorkflowRepository::new();
    crate::domain::repository::WorkflowRepository::save_for_tenant(&workflows, &team, &workflow)
        .await
        .unwrap();
    w.service = w.service.with_workflow_repository(Arc::new(workflows));
    Deploy {
        w,
        team,
        gate,
        node: host.node_id,
        run: run.id,
    }
}

/// An execution of `person`'s in the team, the Agent state's of the run when
/// `in_run`, whose calls go through the whole pipeline: its agent and its id.
async fn agent_of(t: &mut Deploy, person: &str, in_run: bool) -> (AgentId, ExecutionId) {
    use crate::application::tool_invocation_service::approval_gate_tests::security_context;
    let agent = AgentId::new();
    let mut execution = Execution::new_with_id(
        ExecutionId::new(),
        agent,
        ExecutionInput {
            intent: None,
            input: json!({}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: in_run.then_some(t.run.0),
            attachments: Vec::new(),
        },
        5,
        "gate-test-context".to_string(),
    );
    execution.tenant_id = t.team.clone();
    execution.initiating_user_sub = Some(person.to_string());
    let id = execution.id;
    let contexts =
        crate::infrastructure::security_context::InMemorySecurityContextRepository::new();
    contexts.save(security_context("aegis.*")).await.unwrap();
    t.w.service.security_context_repo = Arc::new(contexts);
    t.w.service.execution_service = Arc::new(LogsTestExecutionService { execution });
    (agent, id)
}

/// The apply of `motd` called by the agent's execution.
async fn calls_apply(t: &Deploy, (agent, execution): (AgentId, ExecutionId)) -> Value {
    match t
        .w
        .service
        .invoke_tool_internal(
            &agent,
            execution,
            t.team.clone(),
            1,
            vec![],
            APPLY.to_string(),
            json!({ "name": "motd" }),
        )
        .await
    {
        Ok(ToolInvocationResult::Direct(v)) => v,
        other => panic!("{APPLY} answered {other:?}"),
    }
}

/// The run's own step `state`, applying `motd` as `args` say.
async fn step(t: &Deploy, state: &str, args: Value) -> HostActionAnswer {
    t.w.service
        .run_host_action(
            &t.team,
            t.run.0,
            Some(state),
            "host_state_apply",
            &args.to_string(),
        )
        .await
}

/// Every call the gate has stored.
async fn cards(t: &Deploy) -> Vec<ToolApprovalRequest> {
    t.gate.list_all(None, RequestPage::ALL).await.unwrap()
}

fn count(rows: &[ToolApprovalRequest], status: ToolApprovalStatus) -> usize {
    rows.iter().filter(|row| row.status == status).count()
}

#[tokio::test]
async fn an_unattended_apply_step_in_a_team_asks_unless_a_manager_stored_the_version() {
    let t = deploy_started_by(ALICE).await;
    let (guard, seen) = hub(&t.w, t.node, applied);
    for (author, asks) in [
        (ALICE, false),
        (BOB, false),
        (CAROL, true),
        ("0f0f0000-nobody-here", true),
        ("workflow_run:7", true),
        (ALICE, false),
    ] {
        let stored =
            t.w.host_states
                .register(&t.team, &motd(t.node), author)
                .await
                .unwrap();
        let answer = step(&t, "APPLY", json!({ "name": "motd" })).await;
        let rows = cards(&t).await;
        let row = rows
            .iter()
            .find(|row| row.arguments["version"] == stored.version)
            .unwrap_or_else(|| {
                panic!(
                    "{author}: the gate saw no apply: {:?} {}",
                    answer.sentence, answer.result
                )
            });
        let expected = if asks {
            ToolApprovalStatus::Pending
        } else {
            ToolApprovalStatus::AutoAllowed
        };
        assert_eq!(row.status, expected, "{author}, version {}", stored.version);
    }
    drop(guard);
    assert!(
        seen.await.unwrap().is_empty(),
        "no step applies within its own request"
    );
}

/// A step with `vars` stores the version it applies as its run's person, so
/// it is the version it starts from that is asked about, before one is stored.
#[tokio::test]
async fn an_unattended_step_with_vars_asks_about_the_version_it_starts_from() {
    let t = deploy_started_by(ALICE).await;
    let tag = json!({ "name": "motd", "vars": "{\"greeting\":\"hello\"}" });
    t.w.host_states
        .register(&t.team, &motd(t.node), CAROL)
        .await
        .unwrap();

    let answer = step(&t, "TAG", tag.clone()).await;
    let rows = cards(&t).await;
    assert_eq!(
        (count(&rows, ToolApprovalStatus::Pending), rows.len()),
        (1, 1),
        "{:?} {}",
        answer.sentence,
        answer.result
    );
    let active = t.w.host_states.get(&t.team, "motd").await.unwrap();
    assert_eq!(
        (active.version, active.created_by.as_str()),
        (2, CAROL),
        "no version is stored before an answer"
    );

    t.w.host_states
        .register(&t.team, &motd(t.node), BOB)
        .await
        .unwrap();
    let answer = step(&t, "TAG", tag).await;
    let rows = cards(&t).await;
    assert_eq!(
        (
            count(&rows, ToolApprovalStatus::Pending),
            count(&rows, ToolApprovalStatus::AutoAllowed)
        ),
        (1, 1),
        "{:?} {}",
        answer.sentence,
        answer.result
    );
}

#[tokio::test]
async fn an_agents_unattended_apply_in_a_team_asks_unless_a_manager_stored_the_version() {
    let mut t = deploy_started_by(BOB).await;
    let agent = agent_of(&mut t, BOB, true).await;
    t.w.host_states
        .register(&t.team, &motd(t.node), CAROL)
        .await
        .unwrap();
    let (guard, seen) = hub(&t.w, t.node, applied);
    let held = calls_apply(&t, agent).await;
    assert_eq!(held["status"], "approval_pending", "{held}");
    drop(guard);
    assert!(seen.await.unwrap().is_empty(), "sent before a yes");

    t.w.host_states
        .register(&t.team, &motd(t.node), ALICE)
        .await
        .unwrap();
    let (guard, _seen) = hub(&t.w, t.node, applied);
    let went_on = calls_apply(&t, agent).await;
    drop(guard);
    assert_ne!(went_on["status"], "approval_pending", "{went_on}");
    let rows = cards(&t).await;
    assert_eq!(
        (
            count(&rows, ToolApprovalStatus::Pending),
            count(&rows, ToolApprovalStatus::AutoAllowed)
        ),
        (1, 1),
        "{went_on}"
    );
}

/// Nobody is asked about an apply that is refused after their yes.
#[tokio::test]
async fn a_members_apply_by_tool_in_a_team_raises_no_card() {
    let mut t = deploy_started_by(ALICE).await;
    let member = agent_of(&mut t, CAROL, false).await;
    let refused = calls_apply(&t, member).await;
    let sentence = refused["error"].as_str().unwrap_or_default();
    assert!(sentence.contains("owner or an admin"), "{refused}");
    assert!(cards(&t).await.is_empty(), "nobody was asked");

    let admin = agent_of(&mut t, BOB, false).await;
    let held = calls_apply(&t, admin).await;
    assert_eq!(held["status"], "approval_pending", "{held}");
    assert_eq!(cards(&t).await.len(), 1);
}

/// A role that cannot be read is no manager's: the tool's apply is refused
/// with that sentence and no card, and no step goes on unattended.
#[tokio::test]
async fn an_apply_asks_nobody_and_goes_on_for_nobody_when_the_role_cannot_be_read() {
    let mut t = deploy_started_by(ALICE).await;
    t.w.service = t.w.service.with_teams(
        Arc::new(crate::presentation::tenant_middleware::tests::UnreadableTeamRepo),
        Arc::new(TeamMembers(Vec::new())),
    );
    let owner = agent_of(&mut t, ALICE, false).await;
    let refused = calls_apply(&t, owner).await;
    let sentence = refused["error"].as_str().unwrap_or_default();
    assert!(sentence.contains("could not be read"), "{refused}");
    assert!(cards(&t).await.is_empty(), "nobody was asked");

    let answer = step(&t, "APPLY", json!({ "name": "motd" })).await;
    assert!(!answer.ok, "{}", answer.result);
    assert_eq!(
        count(&cards(&t).await, ToolApprovalStatus::AutoAllowed),
        0,
        "{:?}",
        answer.sentence
    );
}

/// A machine's change is past the role only on a card a manager answered,
/// which the run of the answered call says; a call that says nothing of the
/// kind is the machine's own, and a machine has no role.
#[tokio::test]
async fn a_machines_change_no_card_was_answered_for_is_refused() {
    use crate::application::tool_invocation_service::approval_gate_tests::harness_workload;
    let t = deploy_started_by(ALICE).await;
    let (guard, seen) = hub(&t.w, t.node, applied);
    let machine = harness_workload();
    let id = machine.identity(&machine.subject(&t.team), &t.team);
    let scope =
        TenantScope::new(t.team.clone(), id.identity_kind.clone()).with_workload(Some(machine));
    let host =
        t.w.service
            .invoke_aegis_host_state_tool(
                APPLY,
                &mut json!({ "name": "motd" }),
                ExecutionId::new(),
                Some(&id),
                &scope,
            )
            .await;
    let edge =
        t.w.service
            .invoke_aegis_edge_spoke_tool(
                "aegis.edge.daemon.release",
                &mut json!({ "target": { "Node": t.node.to_string() }, "release": release() }),
                ExecutionId::new(),
                Some(&id),
                &scope,
            )
            .await;
    for (tool, answer) in [(APPLY, host), ("aegis.edge.daemon.release", edge)] {
        let refused = match answer {
            Ok(ToolInvocationResult::Direct(v)) => v,
            other => panic!("{tool} answered {other:?}"),
        };
        let sentence = refused["error"].as_str().unwrap_or_default();
        assert!(sentence.contains("owner or an admin"), "{tool}: {refused}");
    }
    drop(guard);
    assert!(seen.await.unwrap().is_empty(), "sent although refused");
}

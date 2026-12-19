// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A registration's consent card raised from a conversation waits in that
//! conversation, so its person approves it where they asked, as any gated
//! call of a conversation does (AEGIS ADR-126, Update of 2026-10-07 (2)).

use super::*;
use crate::application::tool_approval_service::ToolApprovalService;
use crate::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
use crate::domain::tool_approval::ToolApprovalId;
use crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;

const PERSON: &str = "alice-sub";
const CONVERSATION: &str = "0b6f3c1e-5d2a-4e8b-9c7d-1a2b3c4d5e6f";

const MANIFEST: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: deploy-web
  version: "1.2.0"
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
"#;

#[tokio::test]
async fn the_card_waits_in_the_conversation_that_asked() {
    let tenant = TenantId::for_consumer_user(PERSON).unwrap();
    let approvals = Arc::new(ToolApprovalService::new(
        Arc::new(InMemoryToolApprovalRepository::new()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(64)),
    ));
    let (service, starts) = workflow_creating_service_judged_by(
        Arc::new(InMemoryWorkflowRepository::new()),
        Arc::new(PassingJudgeExecutionService),
        test_agent_with_tools(&[]),
        None,
    );
    let service = service.with_tool_approvals(approvals.clone());
    let person = UserIdentity {
        sub: PERSON.to_string(),
        realm_slug: "zaru-consumer".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::ConsumerUser {
            zaru_tier: ZaruTier::Free,
            tenant_id: tenant.clone(),
        },
    };

    // An update needs a registered version to update: one that only asks.
    let mut seed = serde_json::json!({
        "manifest_yaml": MANIFEST.replace("      approval: unattended\n", "").replace("1.2.0", "1.1.0"),
        "judge_agents": ["test-agent"],
    });
    service
        .create_through_its_run(
            &starts,
            &mut seed,
            ExecutionId::new(),
            AgentId::new(),
            1,
            &[],
            Some(&person),
            "zaru-pro",
            None,
            &consumer_tenant_scope(tenant.clone()),
        )
        .await
        .expect("the asking version registers");

    for (tool, conversation) in [
        ("aegis.workflow.create", Some(CONVERSATION)),
        ("aegis.workflow.update", Some(CONVERSATION)),
        ("aegis.workflow.create", None),
    ] {
        let mut args = serde_json::json!({
            "manifest_yaml": MANIFEST,
            "judge_agents": ["test-agent"],
            "force": true,
        });
        // A create's card is raised by its run's step, which carries the
        // conversation the create came from.
        let result = if tool == "aegis.workflow.create" {
            service
                .create_through_its_run(
                    &starts,
                    &mut args,
                    ExecutionId::new(),
                    AgentId::new(),
                    1,
                    &[],
                    Some(&person),
                    "zaru-pro",
                    conversation,
                    &consumer_tenant_scope(tenant.clone()),
                )
                .await
        } else {
            service
                .invoke_aegis_workflow_update_tool(
                    &mut args,
                    ExecutionId::new(),
                    AgentId::new(),
                    Some(&person),
                    "zaru-pro",
                    conversation,
                    &consumer_tenant_scope(tenant.clone()),
                )
                .await
        }
        .expect("the call answers");
        let ToolInvocationResult::Direct(payload) = result else {
            panic!("expected a direct payload");
        };
        let id =
            ToolApprovalId::from_string(payload["approval_id"].as_str().expect("a card")).unwrap();
        let card = approvals.get_for_user(id, &tenant, PERSON).await.unwrap();
        assert_eq!(
            card.conversation_id.as_deref(),
            conversation,
            "{tool} from {conversation:?}"
        );
    }
}

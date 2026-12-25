// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Carbon Forge ADR-0217 D3.9: a state naming an environment waits for its
//! reviewers and its timer, and never runs in a run that may have none.

use super::*;
use crate::application::tool_approval_service::{
    ApprovedCallRunner, ToolApprovalError, WorkloadApprovers,
};
use crate::domain::deploy_environment::{EnvironmentSpec, InMemoryEnvironmentRepository};
use crate::domain::tool_approval::{ToolApprovalDecision, ToolApprovalRequest};
use crate::domain::workload_identity_exchange::{MachineTokenBinding, WorkloadInitiator};
use crate::infrastructure::event_bus::EventBus;
use crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;
use crate::infrastructure::repositories::{
    InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
};
use crate::infrastructure::workflow_parser::WorkflowParser;

const REVIEWER: &str = "0b5e4a0c-6f6e-4c1b-9a43-6d2f1e7c8a90";
const SECOND: &str = "5a1d6f7e-2b3c-4d5e-8f90-1a2b3c4d5e6f";
const OUTSIDER: &str = "9c8b7a6d-5e4f-4a3b-8c2d-1e0f9a8b7c6d";

const DEPLOY: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: app-deploy
  version: "1.0.0"
spec:
  initial_state: BUILD
  states:
    BUILD:
      kind: ContainerRun
      name: build
      image: "alpine:3.20"
      command: ["true"]
      transitions:
        - condition: on_success
          target: MIGRATE
    MIGRATE:
      kind: ContainerRun
      name: migrate
      image: "alpine:3.20"
      command: ["true"]
      environment: production
      transitions:
        - condition: on_success
          target: DEPLOY
    DEPLOY:
      kind: ContainerRun
      name: deploy
      image: "alpine:3.20"
      command: ["true"]
      environment: production
      transitions: []
"#;

/// The workspace's managers: everyone but the outsider.
struct Managers;

#[async_trait]
impl WorkloadApprovers for Managers {
    async fn may_answer(&self, _: &TenantId, user_sub: &str) -> bool {
        [REVIEWER, SECOND].contains(&user_sub)
    }
}

/// The tool service's half of an answered review: nothing runs.
struct Runner;

#[async_trait]
impl ApprovedCallRunner for Runner {
    async fn run_approved_call(&self, _: &ToolApprovalRequest) -> Result<Value, String> {
        Ok(json!({ "ok": true }))
    }
}

struct Fixture {
    gate: EnvironmentGate,
    environments: Arc<InMemoryEnvironmentRepository>,
    executions: Arc<InMemoryWorkflowExecutionRepository>,
    approvals: Arc<ToolApprovalService>,
    tenant: TenantId,
    workflow: Workflow,
}

async fn fixture() -> Fixture {
    let tenant = TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap();
    let environments = Arc::new(InMemoryEnvironmentRepository::new());
    let executions = Arc::new(InMemoryWorkflowExecutionRepository::new());
    let workflows = Arc::new(InMemoryWorkflowRepository::new());
    let mut workflow = WorkflowParser::parse_yaml(DEPLOY).expect("the deploy parses");
    workflow.tenant_id = tenant.clone();
    workflows.save_for_tenant(&tenant, &workflow).await.unwrap();
    let approvals = Arc::new(
        ToolApprovalService::new(
            Arc::new(InMemoryToolApprovalRepository::new()),
            Arc::new(EventBus::new(8)),
        )
        .with_workload_approvers(Arc::new(Managers)),
    );
    Fixture {
        gate: EnvironmentGate::new(
            environments.clone(),
            executions.clone(),
            workflows,
            approvals.clone(),
        ),
        environments,
        executions,
        approvals,
        tenant,
        workflow,
    }
}

fn workload(deploy_environment: Option<bool>) -> WorkloadInitiator {
    let mut src = json!({ "sub": "carbon-forge:instance:i:workspace:w:tree:t:pipeline:deploy" });
    if let Some(flag) = deploy_environment {
        src["deploy_environment"] = json!(flag);
    }
    WorkloadInitiator {
        binding: MachineTokenBinding {
            id: Uuid::new_v4(),
            revision: 1,
        },
        issuer: Uuid::new_v4(),
        src,
    }
}

fn cut_input() -> Value {
    json!({ "carbon_pipeline": {
        "run_id": "r-1",
        "tree": "repos/app",
        "event": "cut.taken",
        "cut": "v1.2.0",
        "revision_id": 42,
    } })
}

impl Fixture {
    async fn environment(&self, spec: Value) {
        let mut whole = json!({ "name": "production", "deploys_from": ["cut:*"] });
        for (key, value) in spec.as_object().expect("an object") {
            whole[key.as_str()] = value.clone();
        }
        let spec: EnvironmentSpec = serde_json::from_value(whole).expect("the environment");
        self.environments
            .put(&self.tenant, &spec, REVIEWER)
            .await
            .unwrap();
    }

    async fn run(&self, input: Value, starter: Result<&str, WorkloadInitiator>) -> Uuid {
        let id = ExecutionId::new();
        let mut execution =
            WorkflowExecution::new(&self.workflow, id, input, "zaru-pro".to_string());
        execution.tenant_id = self.tenant.clone();
        match starter {
            Ok(person) => execution.initiating_user_sub = Some(person.to_string()),
            Err(workload) => {
                execution.initiating_user_sub = Some(workload.subject(&self.tenant));
                execution.workload_initiator = Some(workload);
            }
        }
        self.executions
            .save_for_tenant(&self.tenant, &execution)
            .await
            .unwrap();
        id.0
    }

    async fn cut_run(&self) -> Uuid {
        self.run(cut_input(), Err(workload(Some(true)))).await
    }

    async fn enter(&self, run: Uuid, state: &str) -> EnvironmentStep {
        self.gate.enter(&self.tenant, run, state).await
    }

    async fn card(&self, run: Uuid, state: &str) -> ToolApprovalId {
        match self.enter(run, state).await {
            EnvironmentStep::AwaitingReview { approval_id } => {
                ToolApprovalId::from_string(&approval_id).unwrap()
            }
            other => panic!("no review was asked for: {other:?}"),
        }
    }

    async fn answer(
        &self,
        card: ToolApprovalId,
        who: &str,
        decision: ToolApprovalDecision,
    ) -> Result<ToolApprovalRequest, ToolApprovalError> {
        self.approvals
            .decide(card, &self.tenant, who, decision, &Runner)
            .await
    }
}

fn refusal(step: EnvironmentStep) -> String {
    match step {
        EnvironmentStep::Refused(sentence) => sentence,
        other => panic!("the state was not refused: {other:?}"),
    }
}

fn is_entered(step: &EnvironmentStep) -> bool {
    matches!(step, EnvironmentStep::Entered { .. })
}

#[tokio::test]
async fn a_state_that_names_no_environment_runs_as_before() {
    let f = fixture().await;
    let run = f.cut_run().await;
    assert_eq!(f.enter(run, "BUILD").await, EnvironmentStep::NotNamed);
    assert_eq!(f.gate.admitted(&f.tenant, run, "BUILD").await, Ok(None));
}

/// The switch: until a person writes the environment, no state enters it.
#[tokio::test]
async fn a_state_naming_no_environment_of_the_workspace_is_refused() {
    let f = fixture().await;
    let run = f.cut_run().await;
    let missing = refusal(f.enter(run, "MIGRATE").await);
    assert!(missing.contains("no active environment"), "{missing}");
    f.environment(json!({ "status": "disabled" })).await;
    let disabled = refusal(f.enter(run, "MIGRATE").await);
    assert!(disabled.contains("no active environment"), "{disabled}");
    assert!(f.gate.admitted(&f.tenant, run, "MIGRATE").await.is_err());
}

/// Carbon Forge ADR-0217 D2.4 and ADR-0229 D1.3: a proposed run, and a run
/// whose token does not say `deploy_environment: true`, never enter.
#[tokio::test]
async fn a_proposed_or_shadow_run_is_given_no_environment() {
    let f = fixture().await;
    f.environment(json!({})).await;
    let mut proposed = cut_input();
    proposed["carbon_pipeline"]["proposed"] = json!(true);
    let runs = [
        f.run(proposed, Err(workload(Some(true)))).await,
        f.run(cut_input(), Err(workload(Some(false)))).await,
        f.run(cut_input(), Err(workload(None))).await,
    ];
    for run in runs {
        refusal(f.enter(run, "MIGRATE").await);
        assert!(f.gate.admitted(&f.tenant, run, "MIGRATE").await.is_err());
        assert!(f
            .environments
            .entry(&f.tenant, run, "production")
            .await
            .unwrap()
            .is_none());
    }
}

#[tokio::test]
async fn a_run_from_elsewhere_is_refused() {
    let f = fixture().await;
    f.environment(json!({ "deploys_from": ["trunk"] })).await;
    let run = f.cut_run().await;
    let refused = refusal(f.enter(run, "MIGRATE").await);
    assert!(refused.contains("v1.2.0"), "{refused}");
    let by_hand = f.run(json!({}), Ok(REVIEWER)).await;
    let refused = refusal(f.enter(by_hand, "MIGRATE").await);
    assert!(refused.contains("no Carbon tree"), "{refused}");
}

#[tokio::test]
async fn with_no_reviewer_and_no_timer_a_run_enters_at_once_and_is_history() {
    let f = fixture().await;
    f.environment(json!({})).await;
    let run = f.cut_run().await;
    assert!(f.gate.admitted(&f.tenant, run, "MIGRATE").await.is_err());
    assert!(is_entered(&f.enter(run, "MIGRATE").await));
    assert_eq!(
        f.gate.admitted(&f.tenant, run, "DEPLOY").await,
        Ok(Some("production".to_string()))
    );
    let history = f
        .environments
        .history(&f.tenant, "production", 10)
        .await
        .unwrap();
    assert_eq!(history.len(), 1);
}

#[tokio::test]
async fn a_run_waits_for_a_reviewer_and_one_answer_lets_all_its_states_in() {
    let f = fixture().await;
    f.environment(json!({ "reviewers": [REVIEWER] })).await;
    let run = f.cut_run().await;
    let card = f.card(run, "MIGRATE").await;
    assert_eq!(
        f.card(run, "MIGRATE").await,
        card,
        "a second card was raised"
    );
    assert_eq!(f.card(run, "DEPLOY").await, card);
    assert!(f.gate.admitted(&f.tenant, run, "MIGRATE").await.is_err());

    // A manager who is no reviewer, and a person of no workspace role, do
    // not answer it; no one answers it for good.
    assert!(f
        .answer(card, SECOND, ToolApprovalDecision::Once)
        .await
        .is_err());
    assert!(f
        .answer(card, OUTSIDER, ToolApprovalDecision::Once)
        .await
        .is_err());
    assert!(f
        .answer(card, REVIEWER, ToolApprovalDecision::Always)
        .await
        .is_err());
    assert_eq!(f.card(run, "MIGRATE").await, card);

    f.answer(card, REVIEWER, ToolApprovalDecision::Once)
        .await
        .expect("the reviewer answers");
    assert_eq!(
        f.enter(run, "MIGRATE").await,
        EnvironmentStep::Entered {
            environment: "production".to_string(),
            reviewed_by: Some(REVIEWER.to_string()),
        }
    );
    assert!(is_entered(&f.enter(run, "DEPLOY").await));

    // Another run is asked about on its own.
    let next = f.cut_run().await;
    assert_ne!(f.card(next, "MIGRATE").await, card);
}

#[tokio::test]
async fn a_denied_review_refuses_every_state_of_the_run() {
    let f = fixture().await;
    f.environment(json!({ "reviewers": [REVIEWER] })).await;
    let run = f.cut_run().await;
    let card = f.card(run, "MIGRATE").await;
    f.answer(card, REVIEWER, ToolApprovalDecision::Deny)
        .await
        .expect("the reviewer answers");
    let denied = refusal(f.enter(run, "MIGRATE").await);
    assert!(denied.contains("denied"), "{denied}");
    refusal(f.enter(run, "DEPLOY").await);
    assert!(f.gate.admitted(&f.tenant, run, "DEPLOY").await.is_err());
}

/// A person's own run: another reviewer sees and answers its card, and its
/// starter does only where the environment lets them.
#[tokio::test]
async fn a_persons_run_is_not_reviewed_by_its_starter_when_prevented() {
    let f = fixture().await;
    f.environment(json!({
        "reviewers": [REVIEWER, SECOND],
        "prevent_self_review": true,
    }))
    .await;
    let run = f.run(cut_input(), Ok(REVIEWER)).await;
    let card = f.card(run, "MIGRATE").await;
    let own = f
        .answer(card, REVIEWER, ToolApprovalDecision::Once)
        .await
        .expect_err("the starter reviewed their own run");
    assert!(own.to_string().contains("started"), "{own}");
    let seen = f
        .approvals
        .list_for_user(&f.tenant, SECOND, None)
        .await
        .unwrap();
    assert!(seen.iter().any(|r| r.id == card), "the card was not listed");
    f.answer(card, SECOND, ToolApprovalDecision::Once)
        .await
        .expect("the other reviewer answers");
    assert!(is_entered(&f.enter(run, "MIGRATE").await));
}

#[tokio::test]
async fn a_run_waits_for_the_timer_after_its_review() {
    let f = fixture().await;
    f.environment(json!({ "reviewers": [REVIEWER], "wait_minutes": 10 }))
        .await;
    let run = f.cut_run().await;
    let card = f.card(run, "MIGRATE").await;
    f.answer(card, REVIEWER, ToolApprovalDecision::Once)
        .await
        .expect("the reviewer answers");
    let EnvironmentStep::WaitUntil(ready_at) = f.enter(run, "MIGRATE").await else {
        panic!("the run did not wait for the timer");
    };
    let minutes = (ready_at - Utc::now()).num_minutes();
    assert!((8..=10).contains(&minutes), "{minutes}");
    assert!(f.gate.admitted(&f.tenant, run, "MIGRATE").await.is_err());
}

#[tokio::test]
async fn an_environment_changed_while_a_run_waits_refuses_it() {
    let f = fixture().await;
    f.environment(json!({ "reviewers": [REVIEWER] })).await;
    let run = f.cut_run().await;
    f.card(run, "MIGRATE").await;
    f.environment(json!({})).await;
    let changed = refusal(f.enter(run, "MIGRATE").await);
    assert!(changed.contains("changed"), "{changed}");
    refusal(f.enter(run, "MIGRATE").await);
}

/// A secret the network layer injects is read for a run, not for a state:
/// one scoped to an environment is read only once the run has entered it,
/// and never for an id that is no such run, as a harness child's.
#[tokio::test]
async fn an_injected_scoped_secret_waits_for_its_run_to_enter() {
    let f = fixture().await;
    f.environment(json!({ "secret_paths": ["app/production"] }))
        .await;
    let run = f.cut_run().await;
    let refused = f
        .gate
        .check_run_scope(&f.tenant, run, "app/production")
        .await
        .expect_err("a scoped secret was injected before its run entered");
    assert!(refused.contains("production"), "{refused}");
    assert_eq!(
        f.gate.check_run_scope(&f.tenant, run, "app/github").await,
        Ok(())
    );
    assert!(is_entered(&f.enter(run, "MIGRATE").await));
    assert_eq!(
        f.gate
            .check_run_scope(&f.tenant, run, "app/production")
            .await,
        Ok(())
    );
    assert!(f
        .gate
        .check_run_scope(&f.tenant, Uuid::new_v4(), "app/production")
        .await
        .is_err());
}

#[tokio::test]
async fn a_scoped_secret_is_refused_outside_its_environment() {
    let f = fixture().await;
    f.environment(json!({ "secret_paths": ["app/production"] }))
        .await;
    let paths = ["app/production".to_string(), "app/github".to_string()];
    assert_eq!(
        f.gate
            .check_scopes(&f.tenant, Some("production"), &paths)
            .await,
        Ok(())
    );
    let refused = f
        .gate
        .check_scopes(&f.tenant, None, &paths)
        .await
        .expect_err("a scoped secret was let out");
    assert!(refused.contains("production"), "{refused}");
    assert_eq!(
        f.gate.check_scopes(&f.tenant, None, &paths[1..]).await,
        Ok(())
    );
}

/// aa ITEM-299 (Carbon Forge ADR-0217 D3.9, interim until a person's
/// dispatch is verified): a run a person starts names its origin in its own
/// input, which nothing checks. Its `deploys_from` passes only through the
/// environment's reviewers, so a reviewer-less environment refuses it and
/// none of its scoped secrets is read; the review card says the origin is
/// claimed by the input and not verified. A workload's run is unchanged.
#[tokio::test]
async fn a_persons_claimed_origin_enters_no_reviewerless_environment() {
    let f = fixture().await;
    f.environment(json!({ "secret_paths": ["app/production"] }))
        .await;
    let planted = f.run(cut_input(), Ok(OUTSIDER)).await;
    let refused = refusal(f.enter(planted, "MIGRATE").await);
    assert!(refused.contains("not verified"), "{refused}");
    assert!(f.gate.admitted(&f.tenant, planted, "DEPLOY").await.is_err());
    assert!(f
        .environments
        .entry(&f.tenant, planted, "production")
        .await
        .unwrap()
        .is_none());
    assert!(
        f.gate
            .check_run_scope(&f.tenant, planted, "app/production")
            .await
            .is_err(),
        "a scoped secret was read by a run that claimed its origin"
    );
    let dispatched = f.cut_run().await;
    assert!(is_entered(&f.enter(dispatched, "MIGRATE").await));
}

#[tokio::test]
async fn a_persons_review_card_marks_its_origin_unverified() {
    let f = fixture().await;
    f.environment(json!({ "reviewers": [REVIEWER] })).await;
    let planted = f.run(cut_input(), Ok(OUTSIDER)).await;
    let card = f.card(planted, "MIGRATE").await;
    let shown = f
        .approvals
        .list_for_user(&f.tenant, REVIEWER, None)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id == card)
        .expect("the reviewer sees the card");
    let origin = shown.arguments["deploys_from"].as_str().unwrap_or_default();
    assert!(
        origin.contains("claimed by input, unverified"),
        "the card showed a claimed origin as verified: {origin}"
    );
    let dispatched = f.cut_run().await;
    let card = f.card(dispatched, "MIGRATE").await;
    let shown = f
        .approvals
        .list_for_user(&f.tenant, REVIEWER, None)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id == card)
        .expect("the reviewer sees the card");
    assert_eq!(shown.arguments["deploys_from"], json!("the cut \"v1.2.0\""));
}

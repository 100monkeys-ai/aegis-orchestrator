// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Carbon Forge ADR-0217 D3.9: a state naming an environment waits for its
//! reviewers and its timer, and never runs in a run that may have none.

use std::time::Duration;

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
  timeout: 80h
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

const HOUR: Duration = Duration::from_secs(3600);

/// A deploy whose run may take 80 hours: a review's 72, and eight to run.
async fn fixture() -> Fixture {
    fixture_bounded(Some(80 * HOUR)).await
}

/// The deploy as it is stored with `timeout`, registered before one was asked
/// of it when that is `None`.
async fn fixture_bounded(timeout: Option<Duration>) -> Fixture {
    let tenant = TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap();
    let environments = Arc::new(InMemoryEnvironmentRepository::new());
    let executions = Arc::new(InMemoryWorkflowExecutionRepository::new());
    let workflows = Arc::new(InMemoryWorkflowRepository::new());
    let mut workflow = WorkflowParser::parse_yaml(DEPLOY).expect("the deploy parses");
    workflow.tenant_id = tenant.clone();
    workflow.spec.timeout = timeout;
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
    let mut src = json!({
        "sub": "carbon-forge:instance:i:workspace:w:tree:t:pipeline:deploy",
        "run_on": "trunk",
    });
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

/// A pipeline's run started by hand for `person`: by their agent in the seat
/// `seat`, or by the person when it is `None`. A `person` of `None` is one
/// its token does not name.
fn by_hand(person: Option<&str>, seat: Option<&str>) -> WorkloadInitiator {
    let mut run = workload(Some(true));
    run.src["run_event"] = json!("manual");
    run.src["started_as"] = json!(if seat.is_some() { "agent" } else { "person" });
    if let Some(person) = person {
        run.src["started_by_sub"] = json!(person);
    }
    if let Some(seat) = seat {
        run.src["seat_id"] = json!("seat-id");
        run.src["seat"] = json!(seat);
    }
    run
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

    /// Set `run` back as if it had started `hours` ago.
    async fn started_hours_ago(&self, run: Uuid, hours: i64) {
        let mut execution = self
            .executions
            .find_by_id_for_tenant(&self.tenant, ExecutionId(run))
            .await
            .unwrap()
            .expect("the run");
        execution.started_at = Utc::now() - chrono::Duration::hours(hours);
        self.executions
            .save_for_tenant(&self.tenant, &execution)
            .await
            .unwrap();
    }

    /// Whether `run` arrived at the environment, and whether anyone was
    /// asked to review it.
    async fn waits(&self, run: Uuid) -> (bool, bool) {
        let entry = self
            .environments
            .entry(&self.tenant, run, "production")
            .await
            .unwrap();
        let cards = self
            .approvals
            .list_for_user(&self.tenant, REVIEWER, None)
            .await
            .unwrap();
        (entry.is_some(), !cards.is_empty())
    }

    async fn enter(&self, run: Uuid, state: &str) -> EnvironmentStep {
        self.gate.enter(&self.tenant, run, state, None).await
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

/// The cut a run is recorded with is the one its workload's token signed,
/// never the one its input names.
#[tokio::test]
async fn a_runs_cut_is_the_one_its_token_signed() {
    let f = fixture().await;
    let mut signed = workload(Some(true));
    signed.src["run_cut"] = json!("v1.3.0");
    for (starter, cut) in [
        (Err(signed), Some("v1.3.0")),
        (Err(workload(Some(true))), None),
        (Ok(REVIEWER), None),
    ] {
        let run = f.run(cut_input(), starter).await;
        let execution = f
            .executions
            .find_by_id_for_tenant(&f.tenant, ExecutionId(run))
            .await
            .unwrap()
            .expect("the run");
        assert_eq!(execution.signed_cut(), cut);
    }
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

/// Carbon Forge ADR-0217, Update of 2026-12-23, C1, C4: a
/// run that carries a lane's code enters no environment, also one whose
/// `deploys_from` names its lane, and no reviewer is asked.
#[tokio::test]
async fn a_run_that_carries_a_lanes_code_is_given_no_environment() {
    let f = fixture().await;
    f.environment(json!({
        "deploys_from": ["trunk", "cut:*", "lane:*"],
        "reviewers": [REVIEWER],
    }))
    .await;
    let mut on_a_lane = cut_input();
    on_a_lane["carbon_pipeline"] = json!({
        "run_id": "r-2",
        "tree": "repos/app",
        "event": "manual",
        "lane": "feat/x",
        "composition_hash": "c",
    });
    let saying = |run_on: Option<&str>| {
        let mut workload = workload(Some(true));
        match run_on {
            Some(on) => workload.src["run_on"] = json!(on),
            None => {
                workload
                    .src
                    .as_object_mut()
                    .expect("an object")
                    .remove("run_on");
            }
        }
        workload
    };
    let runs = [
        f.run(on_a_lane.clone(), Err(saying(Some("lane")))).await,
        f.run(on_a_lane, Err(saying(Some("trunk")))).await,
        f.run(cut_input(), Err(saying(Some("lane")))).await,
        f.run(cut_input(), Err(saying(None))).await,
    ];
    for run in runs {
        let refused = refusal(f.enter(run, "MIGRATE").await);
        assert!(refused.contains("carries a lane's code"), "{refused}");
        assert!(f.gate.admitted(&f.tenant, run, "MIGRATE").await.is_err());
        assert!(f
            .environments
            .entry(&f.tenant, run, "production")
            .await
            .unwrap()
            .is_none());
    }
}

/// C4 of the same Update: so is a run whose `trees` names a lane, and one that
/// a lane's run started, whatever its token says.
#[tokio::test]
async fn a_run_on_a_lanes_files_or_started_from_one_is_given_no_environment() {
    let f = fixture().await;
    f.environment(json!({})).await;
    let mut on_a_lane = cut_input();
    on_a_lane["trees"] = json!([{ "workspace": "w", "path": "app", "lane": "feat/x" }]);
    let mut started = cut_input();
    started[crate::domain::execution::STARTED_FROM_INPUT_KEY] = json!({ "as": "lane" });
    for input in [on_a_lane, started] {
        let run = f.run(input, Err(workload(Some(true)))).await;
        let refused = refusal(f.enter(run, "MIGRATE").await);
        assert!(refused.contains("carries a lane's code"), "{refused}");
        assert!(f.gate.admitted(&f.tenant, run, "MIGRATE").await.is_err());
    }
}

#[tokio::test]
async fn a_run_from_elsewhere_is_refused() {
    let f = fixture().await;
    f.environment(json!({ "deploys_from": ["trunk"] })).await;
    let run = f.cut_run().await;
    let refused = refusal(f.enter(run, "MIGRATE").await);
    assert!(refused.contains("v1.2.0"), "{refused}");
    let treeless = f.run(json!({}), Err(workload(Some(true)))).await;
    let refused = refusal(f.enter(treeless, "MIGRATE").await);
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

/// aa ITEM-299: what a run started directly in AEGIS deploys from is its own
/// input's word, so it enters no environment, reviewed or not. The same
/// input in a run Carbon Forge started is that pipeline's, and enters.
#[tokio::test]
async fn a_run_started_directly_enters_no_environment_reviewed_or_not() {
    for reviewers in [json!([]), json!([REVIEWER, SECOND])] {
        let f = fixture().await;
        f.environment(json!({ "reviewers": reviewers, "secret_paths": ["app/production"] }))
            .await;
        let direct = f.run(cut_input(), Ok(OUTSIDER)).await;
        let refused = refusal(f.enter(direct, "MIGRATE").await);
        assert!(refused.contains("Carbon Forge"), "{refused}");
        assert!(f.gate.admitted(&f.tenant, direct, "DEPLOY").await.is_err());
        assert!(f
            .environments
            .entry(&f.tenant, direct, "production")
            .await
            .unwrap()
            .is_none());
        assert!(f
            .gate
            .check_run_scope(&f.tenant, direct, "app/production")
            .await
            .is_err());
        let pipeline = f.cut_run().await;
        assert!(!matches!(
            f.enter(pipeline, "MIGRATE").await,
            EnvironmentStep::Refused(_)
        ));
    }
}

/// aa ITEM-299: a run and its review card say who started it, an agent's
/// seat with its person, and an agent or a person with no seat as that.
#[tokio::test]
async fn a_run_and_its_review_card_say_who_started_it() {
    let f = fixture().await;
    f.environment(json!({ "reviewers": [REVIEWER] })).await;
    for (starter, seat, said) in [
        (
            by_hand(Some(OUTSIDER), Some("SEAT-3 fleet")),
            json!({ "id": "seat-id", "name": "SEAT-3 fleet", "session": null }),
            "SEAT-3 fleet",
        ),
        (by_hand(Some(OUTSIDER), None), Value::Null, OUTSIDER),
    ] {
        let run = f.run(cut_input(), Err(starter)).await;
        let card = f.card(run, "MIGRATE").await;
        let shown = f
            .approvals
            .list_for_user(&f.tenant, REVIEWER, None)
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.id == card)
            .expect("the reviewer sees the card");
        assert_eq!(shown.arguments["started_by"]["person"], json!(OUTSIDER));
        assert_eq!(shown.arguments["started_by"]["seat"], seat);
        let sentence = shown.arguments["starter"].as_str().unwrap_or_default();
        assert!(sentence.contains(said), "{sentence}");
    }

    let direct = f.run(json!({}), Ok(OUTSIDER)).await;
    let direct = f
        .executions
        .find_by_id_for_tenant(&f.tenant, ExecutionId(direct))
        .await
        .unwrap()
        .expect("the run");
    assert_eq!(
        json!(direct.started_by()),
        json!({ "kind": "person", "person": OUTSIDER, "carbon_user": null, "seat": null })
    );
}

/// aa ITEM-299: where no one may review their own run, a run started by hand
/// whose token does not name its person has no reviewer who can be told
/// apart from them, so it is not let in.
#[tokio::test]
async fn a_run_by_hand_that_names_no_person_is_refused_when_self_review_is_prevented() {
    let f = fixture().await;
    f.environment(json!({ "reviewers": [REVIEWER], "prevent_self_review": true }))
        .await;
    let unnamed = f.run(cut_input(), Err(by_hand(None, None))).await;
    let refused = refusal(f.enter(unnamed, "MIGRATE").await);
    assert!(refused.contains("does not name"), "{refused}");
    // An event's run is nobody's own.
    f.card(f.cut_run().await, "MIGRATE").await;
}

/// A run a person's agent started: another reviewer sees and answers its
/// card, and that person does only where the environment lets them.
#[tokio::test]
async fn a_persons_run_is_not_reviewed_by_its_starter_when_prevented() {
    let f = fixture().await;
    f.environment(json!({
        "reviewers": [REVIEWER, SECOND],
        "prevent_self_review": true,
    }))
    .await;
    let starter = by_hand(Some(REVIEWER), Some("SEAT-3 fleet"));
    let run = f.run(cut_input(), Err(starter)).await;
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

/// AEGIS ADR-015, "a run is not ended while it waits to enter a deploy
/// environment", item 3: a run its review could outlast is refused before
/// anyone is asked.
#[tokio::test]
async fn a_run_its_review_would_outlast_is_refused_before_a_card_is_posted() {
    let f = fixture().await;
    f.environment(json!({ "reviewers": [REVIEWER] })).await;
    let run = f.cut_run().await;
    f.started_hours_ago(run, 9).await;
    let refused = refusal(f.enter(run, "MIGRATE").await);
    assert!(
        refused.starts_with(
            "state MIGRATE would wait up to 72h to enter deploy environment production, and this run has 7"
        ),
        "{refused}"
    );
    assert!(
        refused.ends_with(" left; set spec.timeout to cover it"),
        "{refused}"
    );
    assert_eq!(f.waits(run).await, (false, false));
}

/// Item 3: a wait timer is held to the time left as a review is, with no
/// reviewer at all.
#[tokio::test]
async fn a_run_its_wait_timer_would_outlast_is_refused_before_it_starts() {
    let f = fixture().await;
    f.environment(json!({ "wait_minutes": 4830 })).await;
    let run = f.cut_run().await;
    let refused = refusal(f.enter(run, "MIGRATE").await);
    assert!(
        refused.contains("would wait up to 80h 30m to enter deploy environment production"),
        "{refused}"
    );
    assert_eq!(f.waits(run).await, (false, false));
}

/// Item 3 and the Consequence: a deploy registered before a timeout was asked
/// of it is held to the six hours its run has.
#[tokio::test]
async fn a_deploy_stored_with_no_timeout_is_refused_its_review() {
    let f = fixture_bounded(None).await;
    f.environment(json!({ "reviewers": [REVIEWER] })).await;
    let run = f.cut_run().await;
    let refused = refusal(f.enter(run, "MIGRATE").await);
    assert!(refused.contains("this run has 5h 59m"), "{refused}");
    assert_eq!(f.waits(run).await, (false, false));

    // What holds it up for less than it has left still lets it in.
    let f = fixture_bounded(None).await;
    f.environment(json!({})).await;
    let run = f.cut_run().await;
    assert!(is_entered(&f.enter(run, "MIGRATE").await));
}

/// A run's bound is counted from its first state, not from its start: what
/// its worker says it has left is what it is held to.
#[tokio::test]
async fn a_run_is_held_to_the_end_its_worker_counts() {
    let f = fixture().await;
    f.environment(json!({ "reviewers": [REVIEWER] })).await;
    let run = f.cut_run().await;
    let ends_in = |hours| Some(Utc::now() + chrono::Duration::hours(hours));
    let refused = refusal(f.gate.enter(&f.tenant, run, "MIGRATE", ends_in(71)).await);
    assert!(refused.contains("this run has 70h 59m"), "{refused}");

    // It waited nine hours for its concurrency group.
    f.started_hours_ago(run, 9).await;
    let step = f.gate.enter(&f.tenant, run, "MIGRATE", ends_in(80)).await;
    assert!(
        matches!(step, EnvironmentStep::AwaitingReview { .. }),
        "{step:?}"
    );
}

/// The check is made on arrival: a run already waiting is not refused as its
/// time runs down.
#[tokio::test]
async fn a_run_already_waiting_is_not_refused_as_its_time_runs_down() {
    let f = fixture().await;
    f.environment(json!({ "reviewers": [REVIEWER] })).await;
    let run = f.cut_run().await;
    let card = f.card(run, "MIGRATE").await;
    f.started_hours_ago(run, 60).await;
    assert_eq!(f.card(run, "DEPLOY").await, card);
    f.answer(card, REVIEWER, ToolApprovalDecision::Once)
        .await
        .expect("the reviewer answers");
    assert!(is_entered(&f.enter(run, "MIGRATE").await));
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

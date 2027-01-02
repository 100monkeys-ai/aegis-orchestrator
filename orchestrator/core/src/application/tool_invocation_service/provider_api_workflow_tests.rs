//! A workflow's `provider_state_apply` of a stored API's objects, from the
//! step through its card to the calls the gateway receives (AEGIS ADR-157,
//! Update of 2026-12-30).

use super::*;
use crate::application::profile_service::{ProfileAdmission, ProfileError, RunProfiles};
use crate::domain::execution::ExecutionStatus;
use crate::domain::workflow::{Blackboard, StateName, WorkflowExecution, WorkflowId};
use crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;
use crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository;

/// A run of `USER`'s workflow, whose input is `input`, on a node that asks
/// for approvals.
struct Run {
    t: Hosting,
    id: uuid::Uuid,
    workflow: uuid::Uuid,
    approvals: Approvals,
    runs: Arc<InMemoryWorkflowExecutionRepository>,
}

impl Run {
    async fn of(mut t: Hosting, input: Value) -> Self {
        let workflow = uuid::Uuid::new_v4();
        let now = chrono::Utc::now();
        let run = WorkflowExecution {
            key_scopes: None,
            workload_initiator: None,
            seal_attestation: None,
            id: ExecutionId::new(),
            workflow_id: WorkflowId::from_uuid(workflow),
            tenant_id: t.h.tenant.clone(),
            status: crate::domain::execution::ExecutionStatus::Running,
            current_state: StateName::new("APPLY").unwrap(),
            blackboard: Blackboard::new(),
            input,
            state_outputs: HashMap::new(),
            final_output: None,
            started_at: now,
            last_transition_at: now,
            initiating_user_sub: Some(USER.to_string()),
            initiating_identity_kind: None,
            security_context_name: "aegis-system-operator".to_string(),
            parent_execution_id: None,
            running_states: Vec::new(),
            edge_id: None,
        };
        let runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
        crate::domain::repository::WorkflowExecutionRepository::save_for_tenant(
            runs.as_ref(),
            &t.h.tenant,
            &run,
        )
        .await
        .unwrap();
        // The context a waiting step's call is stored under.
        let operator = SecurityContext {
            name: "aegis-system-operator".to_string(),
            ..security_context(&["*"])
        };
        t.h.service
            .security_context_repo
            .save(operator)
            .await
            .unwrap();
        let repo = Arc::new(InMemoryToolApprovalRepository::new());
        let approvals = Arc::new(
            crate::application::tool_approval_service::ToolApprovalService::new(
                repo.clone(),
                Arc::new(EventBus::new(64)),
            ),
        );
        t.h.service =
            t.h.service
                .with_workflow_execution_repo(runs.clone())
                .with_tool_approvals(approvals.clone());
        Self {
            t,
            id: run.id.0,
            workflow,
            approvals: (approvals, repo),
            runs,
        }
    }

    /// The run's record is of `status` now.
    async fn becomes(&self, status: ExecutionStatus) {
        use crate::domain::repository::WorkflowExecutionRepository;
        let tenant = &self.t.h.tenant;
        let mut run = self
            .runs
            .find_by_id_for_tenant(tenant, ExecutionId(self.id))
            .await
            .unwrap()
            .expect("the run is kept");
        run.status = status;
        self.runs.save_for_tenant(tenant, &run).await.unwrap();
    }

    /// How many calls were made that may write.
    fn writes(&self) -> usize {
        let calls = self.t.calls();
        calls.iter().filter(|call| !call.read_only).count()
    }

    /// The same run, of the workflow `yaml`, which its own tenant registered.
    async fn of_workflow(mut self, yaml: &str) -> Self {
        let tenant = self.t.h.tenant.clone();
        let mut workflow = crate::infrastructure::workflow_parser::WorkflowParser::parse_yaml(yaml)
            .expect("the manifest parses");
        workflow.id = WorkflowId::from_uuid(self.workflow);
        workflow.tenant_id = tenant.clone();
        let workflows = crate::infrastructure::repositories::InMemoryWorkflowRepository::new();
        crate::domain::repository::WorkflowRepository::save_for_tenant(
            &workflows, &tenant, &workflow,
        )
        .await
        .unwrap();
        self.t.h.service = self
            .t
            .h
            .service
            .with_workflow_repository(Arc::new(workflows));
        self
    }

    /// The cards that wait for an answer.
    async fn cards(&self) -> Vec<crate::domain::tool_approval::ToolApprovalRequest> {
        let pending = crate::domain::tool_approval::ToolApprovalStatus::Pending;
        self.approvals
            .0
            .list_for_user(&self.t.h.tenant, USER, Some(pending))
            .await
            .unwrap()
    }

    /// The one card, once it is there.
    async fn card(&self) -> crate::domain::tool_approval::ToolApprovalRequest {
        for _ in 0..200 {
            if let Some(card) = self.cards().await.into_iter().next() {
                return card;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("no card was made");
    }

    /// Say yes to the one card, once it is there.
    async fn say_yes(&self) {
        let card = self.card().await;
        approve_once(&self.t.h, &self.approvals, &card).await;
    }

    /// The step's answer, after a yes to its card.
    async fn apply(&self, args: Value) -> Value {
        self.apply_after(args, async {}).await
    }

    /// The same, where `meanwhile` happens between the card and the yes.
    async fn apply_after(
        &self,
        args: Value,
        meanwhile: impl std::future::Future<Output = ()>,
    ) -> Value {
        let args = args.to_string();
        let step = self.t.h.service.run_host_action(
            &self.t.h.tenant,
            self.id,
            None,
            "provider_state_apply",
            &args,
        );
        let answered = async {
            self.card().await;
            meanwhile.await;
            self.say_yes().await;
        };
        let (answer, ()) = tokio::join!(step, answered);
        json!({ "ok": answer.ok, "result": answer.result, "sentence": answer.sentence })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflows_approved_apply_keeps_the_connection_its_run_chose() {
    let there = json!({ "id": 7, "slug": "web", "plan": "large" });
    let t = Hosting::new(
        hosting(PROVIDER, 200, Some(there)),
        registration(Some(PROVIDER)),
    )
    .await;
    let chosen = t.connect(USER, "chosen-value").await;
    t.connect(USER, "newer-value").await;
    let run = Run::of(t, json!({ "contexts": { PROVIDER: chosen.0.to_string() } })).await;

    let answer = run.apply(json!({ "name": "sites" })).await;
    assert_eq!(answer["ok"], true, "{answer}");
    let calls = run.t.calls();
    assert_eq!(calls.last().unwrap().operation_id, "sites/update");
    for call in calls {
        // The call after the yes is the run's own as the plan before it was.
        assert_eq!(call.execution_id, run.id.to_string());
        assert_eq!(
            call.acting.unwrap().workflow_id,
            run.workflow.to_string(),
            "{}",
            call.operation_id
        );
        let handed = call.credential.unwrap().credential.unwrap();
        assert_eq!(handed.value, "chosen-value", "{}", call.operation_id);
    }
}

/// A yes gives a run no connection it did not choose.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflows_approved_apply_without_a_choice_sends_nothing() {
    let t = Hosting::new(hosting(PROVIDER, 404, None), registration(Some(PROVIDER))).await;
    t.connect(USER, "mine-value").await;
    let run = Run::of(t, json!({})).await;
    let answer = run.apply(json!({ "name": "sites" })).await;
    assert_eq!(answer["ok"], false, "{answer}");
    assert!(answer.to_string().contains("none is chosen"), "{answer}");
    assert!(run.t.calls().is_empty(), "{:?}", run.t.calls());
}

/// A step names an App's connection itself; what its run chose is no name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflows_apply_uses_the_apps_connection_its_step_names() {
    use super::apps;
    let mut tokens = mockito::Server::new_async().await;
    let _read = apps::answers(&mut tokens, "read", "a-reading-token", 3600).await;
    let _write = apps::answers(&mut tokens, "write", "a-writing-token", 3600).await;
    let t = apps::node(&tokens.url(), 404).await;
    let app = apps::store(&t.vault, "The App", "11", "22").await.unwrap();
    let id = app.id.0.to_string();
    let run = Run::of(t, json!({ "contexts": { "github-app": id } })).await;

    let unnamed = run
        .t
        .h
        .service
        .run_host_action(
            &run.t.h.tenant,
            run.id,
            None,
            "provider_state_apply",
            "{\"name\":\"sites\"}",
        )
        .await;
    assert!(!unnamed.ok, "{}", unnamed.result);
    assert!(run.t.calls().is_empty(), "{:?}", run.t.calls());

    let answer = run
        .apply(json!({ "name": "sites", "connection": id }))
        .await;
    assert_eq!(answer["ok"], true, "{answer}");
    let calls = run.t.calls();
    let last = calls.last().unwrap();
    assert_eq!(last.operation_id, "sites/create");
    assert_eq!(apps::handed(last), "a-writing-token");
}

const UNATTENDED_APPLIES: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: apply-sites
  version: "1.0.0"
spec:
  initial_state: NAMED
  states:
    NAMED:
      kind: Action
      action: provider_state_apply
      approval: unattended
      args:
        name: sites
        connection: 0b1e2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d
      transitions:
        - condition: on_success
          target: FILLED
    FILLED:
      kind: Action
      action: provider_state_apply
      approval: unattended
      args:
        name: sites
        connection: '{{input.connection}}'
      transitions:
        - condition: on_success
          target: CHOSEN
    CHOSEN:
      kind: Action
      action: provider_state_apply
      approval: unattended
      args:
        name: '{{input.name}}'
        connection: 0b1e2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d
      transitions: []
"#;

/// Who registered a version consented to the state and the connection it names.
/// Where whoever starts the run names either, a person is asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unattended_apply_asks_when_its_run_names_the_state_or_the_connection() {
    use crate::application::tool_invocation_service::storage::{RunStep, RUN_STEP};
    use crate::domain::workflow::StepApproval;
    let t = Hosting::new(hosting(PROVIDER, 404, None), registration(Some(PROVIDER))).await;
    let run = Run::of(t, json!({}))
        .await
        .of_workflow(UNATTENDED_APPLIES)
        .await;
    let tenant = run.t.h.tenant.clone();
    for (state, approval) in [
        ("NAMED", StepApproval::Unattended),
        ("FILLED", StepApproval::Ask),
        ("CHOSEN", StepApproval::Ask),
    ] {
        let step = RunStep {
            state: Some(state.to_string()),
            action: "provider_state_apply".to_string(),
            arg_keys: Some(vec!["name".into(), "connection".into()]),
        };
        let id = ExecutionId(run.id);
        let decided = RUN_STEP
            .scope(
                step,
                run.t
                    .h
                    .service
                    .run_approval_of_step(&tenant, id, "aegis.provider_state.apply"),
            )
            .await;
        assert!(decided.approval == approval, "{state}");
    }
}

/// From the step to its card: the fixed one writes at once, and the one whose
/// state the run names writes nothing before a yes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unattended_apply_whose_run_names_the_state_writes_only_after_a_yes() {
    use super::apps;
    let mut tokens = mockito::Server::new_async().await;
    let _read = apps::answers(&mut tokens, "read", "a-reading-token", 3600).await;
    let _write = apps::answers(&mut tokens, "write", "a-writing-token", 3600).await;
    let t = apps::node(&tokens.url(), 404).await;
    let app = apps::store(&t.vault, "The App", "11", "22").await.unwrap();
    let id = app.id.0.to_string();
    let run = Run::of(t, json!({ "name": "sites" }))
        .await
        .of_workflow(&UNATTENDED_APPLIES.replace("0b1e2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d", &id))
        .await;
    let args = json!({ "name": "sites", "connection": id }).to_string();
    let apply = |state: &'static str| {
        run.t.h.service.run_host_action(
            &run.t.h.tenant,
            run.id,
            Some(state),
            "provider_state_apply",
            &args,
        )
    };
    let writes = || run.t.calls().iter().filter(|call| !call.read_only).count();

    let named = apply("NAMED").await;
    assert!(named.ok, "{}", named.result);
    assert_eq!(writes(), 1);
    assert!(run.cards().await.is_empty());

    let look_then_yes = async {
        for _ in 0..200 {
            if !run.cards().await.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(writes(), 1, "it wrote before a yes");
        run.say_yes().await;
    };
    let (chosen, ()) = tokio::join!(apply("CHOSEN"), look_then_yes);
    assert!(chosen.ok, "{}", chosen.result);
    assert_eq!(writes(), 2);
}

/// A run of `USER`'s whose reads answer that the object is absent, with
/// `input` and the connection it chose.
async fn choosing(mut input: Value) -> (Run, CredentialBindingId) {
    let t = Hosting::new(hosting(PROVIDER, 404, None), registration(Some(PROVIDER))).await;
    let chosen = t.connect(USER, "chosen-value").await;
    input["contexts"] = json!({ PROVIDER: chosen.0.to_string() });
    (Run::of(t, input).await, chosen)
}

/// A step is part of its run: a yes that comes after the run has ended,
/// however it did, writes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_yes_after_the_run_has_ended_writes_nothing() {
    for (status, writes) in [
        (ExecutionStatus::Running, 1),
        (ExecutionStatus::Cancelled, 0),
        (ExecutionStatus::Failed, 0),
        (ExecutionStatus::Completed, 0),
    ] {
        let (run, _) = choosing(json!({})).await;
        let answer = run
            .apply_after(json!({ "name": "sites" }), run.becomes(status.clone()))
            .await;
        assert_eq!(answer["ok"], writes == 1, "{status:?}: {answer}");
        assert_eq!(run.writes(), writes, "{status:?}");
    }
}

/// `USER`'s one profile, which holds the connection given, or none, and lists
/// `tools`.
struct Holding {
    connection: StdMutex<Option<CredentialBindingId>>,
    tools: Vec<&'static str>,
}

#[async_trait]
impl RunProfiles for Holding {
    async fn contexts_of(
        &self,
        _: &TenantId,
        _: Option<&str>,
        _: uuid::Uuid,
    ) -> Result<serde_json::Map<String, Value>, ProfileError> {
        let mut contexts = serde_json::Map::new();
        if let Some(held) = &*self.connection.lock().unwrap() {
            contexts.insert(PROVIDER.to_string(), json!([held.0.to_string()]));
        }
        Ok(contexts)
    }
    async fn admission_of(
        &self,
        _: &TenantId,
        _: Option<&str>,
        _: uuid::Uuid,
    ) -> Result<ProfileAdmission, ProfileError> {
        Ok(ProfileAdmission {
            tools: crate::domain::profile::ToolAllowList(
                self.tools
                    .iter()
                    .map(|tool| crate::domain::profile::ToolPattern::parse(tool).unwrap())
                    .collect(),
            ),
            families: Vec::new(),
        })
    }
}

/// The connections are asked for again after the yes: one that the run's
/// profile does not hold any more writes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approved_apply_uses_only_a_connection_its_runs_profile_still_holds() {
    let another = CredentialBindingId(uuid::Uuid::new_v4());
    for (still, writes) in [(true, 1), (false, 0)] {
        for then in [None, Some(another)] {
            let profile = uuid::Uuid::new_v4().to_string();
            let (mut run, chosen) = choosing(json!({ "profile": profile })).await;
            let holding = Arc::new(Holding {
                connection: StdMutex::new(Some(chosen)),
                tools: vec!["aegis.provider_state.apply"],
            });
            run.t.h.service = run.t.h.service.with_profiles(holding.clone());
            let changes = async {
                if !still {
                    *holding.connection.lock().unwrap() = then;
                }
            };
            let answer = run.apply_after(json!({ "name": "sites" }), changes).await;
            assert_eq!(answer["ok"], still, "{then:?}: {answer}");
            assert_eq!(run.writes(), writes, "{then:?}");
        }
    }
}

/// A step plans or applies a provider state when its run's profile lists the
/// tool of that name, as a call of the tool does. Nobody is asked about one
/// that the profile does not list.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_plans_and_applies_only_what_its_runs_profile_lists() {
    for (listed, plans) in [("hosting.*", false), ("aegis.provider_state.plan", true)] {
        let profile = uuid::Uuid::new_v4().to_string();
        let (mut run, chosen) = choosing(json!({ "profile": profile })).await;
        run.t.h.service = run.t.h.service.with_profiles(Arc::new(Holding {
            connection: StdMutex::new(Some(chosen)),
            tools: vec![listed],
        }));
        for (action, tool, runs) in [
            ("provider_state_plan", "aegis.provider_state.plan", plans),
            ("provider_state_apply", "aegis.provider_state.apply", false),
        ] {
            let step = run.t.h.service.run_host_action(
                &run.t.h.tenant,
                run.id,
                None,
                action,
                "{\"name\":\"sites\"}",
            );
            // A step that asks waits for its answer and does not end here.
            let answer = tokio::time::timeout(std::time::Duration::from_secs(5), step).await;
            let answer = answer.unwrap_or_else(|_| panic!("{listed}: {action} asked"));
            assert_eq!(answer.ok, runs, "{listed}: {action}: {}", answer.result);
            let sentence = answer.sentence.unwrap_or_default();
            assert_eq!(sentence.contains(tool), !runs, "{listed}: {sentence}");
        }
        assert!(run.cards().await.is_empty(), "{listed}");
        assert_eq!(run.writes(), 0, "{listed}");
        assert_eq!(run.t.calls().is_empty(), !plans, "{listed}");
    }
}

/// A proposed run and a shadow run plan and apply no provider state, as their
/// agents do not: the connection a step names does not change that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_of_a_proposed_or_a_shadow_run_plans_and_applies_nothing() {
    use super::apps;
    let started_from = crate::domain::execution::STARTED_FROM_INPUT_KEY;
    for input in [
        json!({ "carbon_pipeline": { "proposed": true } }),
        json!({ started_from: { "as": "proposed" } }),
        json!({ started_from: { "as": "shadow" } }),
    ] {
        let mut tokens = mockito::Server::new_async().await;
        let _read = apps::answers(&mut tokens, "read", "a-reading-token", 3600).await;
        let _write = apps::answers(&mut tokens, "write", "a-writing-token", 3600).await;
        let t = apps::node(&tokens.url(), 404).await;
        let app = apps::store(&t.vault, "The App", "11", "22").await.unwrap();
        let run = Run::of(t, input.clone()).await;
        let args = json!({ "name": "sites", "connection": app.id.0.to_string() }).to_string();
        for action in ["provider_state_plan", "provider_state_apply"] {
            let step =
                run.t
                    .h
                    .service
                    .run_host_action(&run.t.h.tenant, run.id, None, action, &args);
            // A step that asks waits for its answer and does not end here.
            let answer = tokio::time::timeout(std::time::Duration::from_secs(5), step).await;
            let answer = answer.unwrap_or_else(|_| panic!("{input}: {action} asked"));
            assert!(!answer.ok, "{input}: {action}: {}", answer.result);
        }
        assert!(run.cards().await.is_empty(), "{input}");
        assert!(run.t.calls().is_empty(), "{input}: {:?}", run.t.calls());
    }
}

/// Who is asked reads that the step's run is a lane's, as on the card of its
/// agent's call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_card_of_an_apply_step_says_that_its_run_is_a_lanes() {
    let trees = crate::domain::run_tree::TREES_INPUT_KEY;
    for (input, lane) in [
        (json!({ trees: [{ "lane": "new-sites" }] }), true),
        (json!({}), false),
    ] {
        let (run, _) = choosing(input.clone()).await;
        let step = run.t.h.service.run_host_action(
            &run.t.h.tenant,
            run.id,
            None,
            "provider_state_apply",
            "{\"name\":\"sites\"}",
        );
        let read_then_yes = async {
            let card = run.card().await;
            run.say_yes().await;
            card
        };
        let (answer, card) = tokio::join!(step, read_then_yes);
        assert!(answer.ok, "{input}: {}", answer.result);
        let shown = card.arguments["asked_from"].as_str().unwrap_or_default();
        assert_eq!(shown.contains("new-sites"), lane, "{input}: {shown}");
    }
}

/// The card of a step is for the version it shows. What stands now is asked
/// about on a card of its own, and a no to that ends the step.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflows_apply_of_a_state_that_changed_since_its_card_writes_nothing() {
    let t = Hosting::new(hosting(PROVIDER, 404, None), registration(Some(PROVIDER))).await;
    let chosen = t.connect(USER, "chosen-value").await;
    let run = Run::of(t, json!({ "contexts": { PROVIDER: chosen.0.to_string() } })).await;
    let change_then_yes = async {
        loop {
            let waiting = run
                .approvals
                .0
                .list_for_user(&run.t.h.tenant, USER, None)
                .await
                .unwrap();
            if !waiting.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let other = STATE.replace("plan: small", "plan: medium");
        run.t
            .states
            .register(&run.t.h.tenant, &other, USER)
            .await
            .unwrap();
        run.say_yes().await;
        let again = run.card().await;
        assert_eq!(again.arguments["version"], 2, "{}", again.arguments);
        run.approvals
            .0
            .decide(
                again.id,
                &run.t.h.tenant,
                USER,
                crate::domain::tool_approval::ToolApprovalDecision::Deny,
                &run.t.h.service,
            )
            .await
            .unwrap();
    };
    let step = run.t.h.service.run_host_action(
        &run.t.h.tenant,
        run.id,
        None,
        "provider_state_apply",
        "{\"name\":\"sites\"}",
    );
    let (answer, ()) = tokio::join!(step, change_then_yes);
    assert!(!answer.ok, "{}", answer.result);
    assert!(run.t.calls().iter().all(|call| call.read_only));
}

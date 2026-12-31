//! A workflow's `tool_call` and the profiles of its run (AEGIS ADR-140 D7,
//! ADR-164 W6), from the step to the request the gateway receives.

use super::*;
use crate::application::tool_approval_service::{ToolApprovalService, WorkloadApprovers};
use crate::application::tool_invocation_service::approval_gate_tests::harness_workload;
use crate::domain::execution::{PROFILE_GONE, PROFILE_NOT_ADMITTED, STARTED_FROM_INPUT_KEY};

/// A personal workspace: `USER` answers its workloads' cards.
struct ThePerson;

#[async_trait]
impl WorkloadApprovers for ThePerson {
    async fn may_answer(&self, _: &TenantId, user_sub: &str) -> bool {
        user_sub == USER
    }
}

impl World {
    /// From now on no tool waits for an answer.
    fn ask_nobody(&mut self) {
        self.h.service.tool_router = Arc::new(ToolRouter::new(ToolRouter::builtin_dispatchers()));
    }

    /// A profile that holds the connection the runs choose and lists `tools`.
    fn listing(&self, id: uuid::Uuid, tools: Vec<&'static str>) -> Named {
        Named {
            id,
            connection: Some(self.chosen),
            tools,
        }
    }

    /// A run of `USER`'s that chose the older connection, on `profile` and
    /// bounded by `bound`.
    async fn run_on(&self, profile: uuid::Uuid, bound: Option<uuid::Uuid>) -> uuid::Uuid {
        let mut input = self.choosing();
        input["profile"] = json!(profile.to_string());
        if let Some(bound) = bound {
            input["profile_bounds"] = json!([bound.to_string()]);
        }
        self.run(input).await
    }

    /// `run`'s record, now of a run that a workload started.
    async fn started_by_a_workload(&self, run: uuid::Uuid) {
        let mut record = self
            .runs
            .find_by_id_for_tenant(&self.h.tenant, ExecutionId(run))
            .await
            .unwrap()
            .expect("the run is kept");
        let workload = harness_workload();
        record.initiating_user_sub = Some(workload.subject(&self.h.tenant));
        record.workload_initiator = Some(workload);
        self.runs
            .save_for_tenant(&self.h.tenant, &record)
            .await
            .unwrap();
    }

    /// `run`'s `tool_call` of `PUSH_FILES`, which asks nobody: whether it
    /// succeeded, and its sentence.
    async fn call(&self, run: uuid::Uuid) -> (bool, String) {
        let args = json!({ "tool": PUSH_FILES, "args": {} }).to_string();
        let step = self
            .h
            .service
            .run_host_action(&self.h.tenant, run, None, "tool_call", &args);
        // A step that asks waits for its answer and does not end here.
        let answer = tokio::time::timeout(std::time::Duration::from_secs(5), step)
            .await
            .expect("the step asked a person");
        (answer.ok, answer.sentence.unwrap_or_default())
    }

    /// Every card there is, whoever answers it.
    async fn cards(&self) -> Vec<ToolApprovalRequest> {
        self.approvals
            .1
            .list_requests(None, RequestPage::ALL)
            .await
            .unwrap()
    }
}

/// Every profile of the run, its own and one bounding it, lists the tool. The
/// refusal names the profile and the tool. A run on no profile is bounded by
/// none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_calls_only_a_tool_every_profile_of_its_run_lists() {
    let mut w = World::new().await;
    w.ask_nobody();
    let (reads, all) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    w.profiles.set(vec![
        w.listing(reads, vec!["github.get_file"]),
        w.listing(all, vec!["github.*"]),
    ]);

    for (own, bound) in [(reads, None), (reads, Some(all)), (all, Some(reads))] {
        let run = w.run_on(own, bound).await;
        let (ok, sentence) = w.call(run).await;
        assert!(!ok, "the step succeeded");
        assert!(sentence.starts_with(PROFILE_NOT_ADMITTED), "{sentence}");
        assert!(sentence.contains("'triage'"), "{sentence}");
        assert!(sentence.contains(PUSH_FILES), "{sentence}");
        assert_eq!(w.sent(), vec![]);
    }

    let on_a_profile = w.run_on(all, None).await;
    let on_none = w.run(w.choosing()).await;
    for (run, sent) in [(on_a_profile, 1), (on_none, 2)] {
        let (ok, sentence) = w.call(run).await;
        assert!(ok, "{sentence}");
        assert_eq!(w.sent().len(), sent);
    }
}

/// No person is asked for a call that may not be made.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_asks_nobody_about_a_tool_its_profile_does_not_list() {
    let w = World::new().await;
    let reads = uuid::Uuid::new_v4();
    w.profiles
        .set(vec![w.listing(reads, vec!["github.get_file"])]);
    let run = w.run_on(reads, None).await;

    let (ok, sentence) = w.call(run).await;

    assert!(!ok, "the step succeeded");
    assert!(sentence.contains(PUSH_FILES), "{sentence}");
    assert!(w.cards().await.is_empty(), "a person was asked");
    assert_eq!(w.sent(), vec![]);
}

/// A profile that is gone lists nothing, so the servers its run chose
/// connections for are not called.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_of_a_run_whose_profile_is_gone_calls_nothing() {
    let mut w = World::new().await;
    w.ask_nobody();
    let run = w.run_on(uuid::Uuid::new_v4(), None).await;

    let answer = w.call(run).await;

    assert_eq!(answer, (false, PROFILE_GONE.to_string()));
    assert_eq!(w.sent(), vec![]);
}

/// A run that a workload started has no person, so its profile is read as the
/// profile's owner, before its card and after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workloads_step_reads_its_profile_as_the_profiles_owner() {
    let mut w = World::new().await;
    let approvals = Arc::new(
        ToolApprovalService::new(w.approvals.1.clone(), Arc::new(EventBus::new(64)))
            .with_workload_approvers(Arc::new(ThePerson)),
    );
    w.h.service =
        w.h.service
            .with_tool_approvals(approvals.clone())
            .with_run_tree_server(GITHUB);
    w.approvals.0 = approvals;
    let (reads, all) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    w.profiles.set(vec![
        w.listing(reads, vec!["github.get_file"]),
        w.listing(all, vec!["github.*"]),
    ]);

    let run = w.run_on(reads, None).await;
    w.started_by_a_workload(run).await;
    let (ok, sentence) = w.call(run).await;
    assert!(!ok, "the step succeeded");
    assert!(sentence.contains("'triage'"), "{sentence}");
    assert!(w.cards().await.is_empty(), "a person was asked");

    let run = w.run_on(all, None).await;
    w.started_by_a_workload(run).await;
    w.give_token_of(&harness_workload().subject(&w.h.tenant), run)
        .await;
    let args = json!({ "tool": PUSH_FILES, "args": {} }).to_string();
    let step =
        w.h.service
            .run_host_action(&w.h.tenant, run, None, "tool_call", &args);
    let answered = async {
        for _ in 0..200 {
            if let Some(card) = w.cards().await.into_iter().next() {
                approve_once(&w.h, &w.approvals, &card).await;
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        false
    };
    let (step, answered) = tokio::join!(step, answered);
    assert!(answered, "the step asked nobody: {:?}", step.sentence);
    assert!(step.ok, "{:?}", step.sentence);
    assert_eq!(
        w.sent(),
        vec![("push_files".to_string(), RUN_TOKEN.to_string(), json!({}))]
    );
}

/// The step of a proposed and of a shadow run has no person's connection, so
/// no person is asked for its call of a server that needs one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_of_a_proposed_or_a_shadow_run_asks_nobody_for_a_connections_tool() {
    for origin in [
        json!({ "carbon_pipeline": { "proposed": true } }),
        json!({ STARTED_FROM_INPUT_KEY: { "as": "shadow" } }),
    ] {
        let w = World::new().await;
        let mut input = origin.clone();
        input["contexts"] = w.choosing()["contexts"].clone();
        let run = w.run(input).await;

        let (ok, sentence) = w.call(run).await;

        assert!(!ok, "{origin}: the step succeeded");
        assert!(sentence.contains(PUSH_FILES), "{origin}: {sentence}");
        assert!(w.cards().await.is_empty(), "{origin}: a person was asked");
        assert_eq!(w.sent(), vec![], "{origin}");
    }
}

/// The run's tree server is called with the run's own token, by a proposed run
/// too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_of_a_proposed_run_calls_its_tree_server() {
    let mut w = World::new().await;
    w.h.service = w.h.service.with_run_tree_server(GITHUB);
    let run = w
        .run(json!({ "carbon_pipeline": { "proposed": true } }))
        .await;
    w.give_token(run).await;

    let (ok, sentence, _) = w.step(run, &json!({}), || {}).await;

    assert!(ok, "{sentence}");
    assert_eq!(
        w.sent(),
        vec![("push_files".to_string(), RUN_TOKEN.to_string(), json!({}))]
    );
}

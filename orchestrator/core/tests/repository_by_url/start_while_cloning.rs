// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A workflow start whose repository is still to be cloned (zaru ITEM-758):
//! the start answers the run at once, and the run is pending until the clone
//! has ended.
//!
//! | Scenario | Test |
//! |---|---|
//! | A long clone: the run is pending, then starts | `a_start_answers_its_run_while_its_repository_is_cloned` |
//! | A failed clone: the run failed with its sentence, its charge given back | `a_run_whose_clone_fails_ends_with_the_clones_sentence_and_costs_nothing` |
//! | A cancel while it clones: never started, its charge given back, the clone kept | `a_run_cancelled_while_its_repository_is_cloned_never_starts_and_costs_nothing` |
//! | A second start on the same address: refused, no second clone | `a_second_start_on_an_address_that_is_being_cloned_is_refused_and_clones_nothing` |
//! | A start under a key: the key answers the run while it clones | `the_key_of_a_run_whose_repository_is_cloned_answers_it` |

use super::*;

use aegis_orchestrator_core::application::start_workflow_execution::StartedWorkflowExecution;
use aegis_orchestrator_core::application::stimulus_router::{
    claim, Claim, InMemoryStimulusReceipts, ReceiptKey, StartHold, StimulusReceipts,
};
use aegis_orchestrator_core::domain::execution::{ExecutionId, ExecutionStatus};
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity};
use aegis_orchestrator_core::domain::rate_limit::{
    RateLimitBucket, RateLimitDecision, RateLimitEnforcer, RateLimitError, RateLimitPolicy,
    RateLimitPolicyResolver, RateLimitResourceType, RateLimitScope,
};
use aegis_orchestrator_core::domain::repository::WorkflowExecutionRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_run_starts::InMemoryRunStarts;

/// What a started run costs: one for its workspace, one for its person.
const ONE_RUN: i64 = 2;

/// Counts what starts were charged less what was given back.
#[derive(Default)]
struct Charges(Mutex<i64>);

impl Charges {
    fn now(&self) -> i64 {
        *self.0.lock().unwrap()
    }
}

#[async_trait]
impl RateLimitEnforcer for Charges {
    async fn check_and_increment(
        &self,
        scope: &RateLimitScope,
        policy: &RateLimitPolicy,
        cost: u64,
    ) -> Result<RateLimitDecision, RateLimitError> {
        *self.0.lock().unwrap() += cost as i64;
        Ok(RateLimitDecision {
            allowed: true,
            resource_type: policy.resource_type.clone(),
            scope: scope.clone(),
            exhausted_bucket: None,
            retry_after_seconds: None,
            remaining: HashMap::new(),
        })
    }

    async fn give_back(
        &self,
        _: &RateLimitScope,
        _: &RateLimitPolicy,
        cost: u64,
        _: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), RateLimitError> {
        *self.0.lock().unwrap() -= cost as i64;
        Ok(())
    }

    async fn remaining(
        &self,
        _: &RateLimitScope,
        _: &RateLimitPolicy,
    ) -> Result<HashMap<RateLimitBucket, u64>, RateLimitError> {
        Ok(HashMap::new())
    }

    async fn record_report(
        &self,
        _: &RateLimitScope,
        _: &[(&RateLimitPolicy, u64)],
        _: &str,
    ) -> Result<bool, RateLimitError> {
        unreachable!("a start reports no usage")
    }
}

struct NoLimit;

#[async_trait]
impl RateLimitPolicyResolver for NoLimit {
    async fn resolve_policy(
        &self,
        _: &UserIdentity,
        _: &TenantId,
        resource_type: &RateLimitResourceType,
    ) -> Result<RateLimitPolicy, RateLimitError> {
        Ok(RateLimitPolicy {
            resource_type: resource_type.clone(),
            windows: HashMap::new(),
        })
    }
}

/// A server that starts runs on this file's git repository service.
struct Server {
    fx: Fixture,
    github: CredentialBindingId,
    starts: Arc<StandardStartWorkflowExecutionUseCase>,
    runs: Arc<InMemoryWorkflowExecutionRepository>,
    engine: Arc<RecordingEngine>,
    charges: Arc<Charges>,
    /// Told when a gated clone has begun.
    begun: Arc<tokio::sync::Notify>,
    /// Holds a gated clone until it is given a permit.
    release: Arc<tokio::sync::Semaphore>,
}

impl Server {
    async fn new() -> Self {
        let fx = fixture().await;
        let github = fx.credential("github", CredentialStatus::Active).await;
        let workflow =
            WorkflowParser::parse_yaml(&manifest("the-forge")).expect("the manifest parses");
        let workflows = Arc::new(InMemoryWorkflowRepository::new());
        workflows
            .save_for_tenant(&fx.tenant, &workflow)
            .await
            .unwrap();
        let runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let engine = Arc::new(RecordingEngine::default());
        let charges = Arc::new(Charges::default());
        let starts = Arc::new(
            StandardStartWorkflowExecutionUseCase::new(
                workflows,
                runs.clone(),
                Arc::new(tokio::sync::RwLock::new(Some(
                    engine.clone() as Arc<dyn WorkflowEnginePort>
                ))),
                Arc::new(EventBus::new(8)),
            )
            .with_rate_limiting(charges.clone(), Arc::new(NoLimit)),
        );
        starts.set_run_contexts(Arc::new(TenantTier));
        starts.set_repositories(fx.service.clone());
        starts.set_run_starts(Arc::new(InMemoryRunStarts::default()));
        Self {
            fx,
            github,
            starts,
            runs,
            engine,
            charges,
            begun: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Semaphore::new(0)),
        }
    }

    /// [`Self::new`], whose next clone waits for [`Self::let_it_clone`].
    async fn holding_its_clone() -> Self {
        let server = Self::new().await;
        server.fx.runner.set_mode(StepMode::Gated(
            server.begun.clone(),
            server.release.clone(),
        ));
        server
    }

    async fn clone_has_begun(&self) {
        tokio::time::timeout(Duration::from_secs(30), self.begun.notified())
            .await
            .expect("the clone never began");
    }

    /// The held clone goes on, and every later git step runs at once.
    fn let_it_clone(&self) {
        self.fx.runner.set_mode(StepMode::Run);
        self.release.add_permits(1);
    }

    async fn start(&self, url: &str) -> anyhow::Result<StartedWorkflowExecution> {
        self.start_under(url, None).await
    }

    /// Start a run on `url` as the person, under `hold`'s key when there is
    /// one. It must answer while a clone is held.
    async fn start_under(
        &self,
        url: &str,
        hold: Option<&StartHold>,
    ) -> anyhow::Result<StartedWorkflowExecution> {
        let person = UserIdentity {
            sub: PERSON.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Pro,
                tenant_id: self.fx.tenant.clone(),
            },
        };
        let request = request(json!({
            "task": "x",
            "contexts": { "github": self.github.0.to_string() },
            "repositories": [{ "url": url }]
        }));
        let starting = async {
            match hold {
                Some(hold) => {
                    self.starts
                        .start_held_for_tenant(&self.fx.tenant, request, Some(&person), hold)
                        .await
                }
                None => {
                    self.starts
                        .start_execution_for_tenant(&self.fx.tenant, request, Some(&person))
                        .await
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), starting)
            .await
            .expect("the start waited for the clone")
    }

    async fn status(&self, run: ExecutionId) -> ExecutionStatus {
        let found = self.runs.find_by_id_for_tenant(&self.fx.tenant, run).await;
        found.unwrap().expect("the run is on record").status
    }

    fn engine_was_given(&self) -> Vec<Option<Value>> {
        self.engine.repositories.lock().unwrap().clone()
    }

    fn clone_is_ready(&self) -> bool {
        let all = self.fx.bindings.all();
        all.len() == 1 && all[0].status == GitRepoStatus::Ready
    }
}

fn run_of(started: &StartedWorkflowExecution) -> ExecutionId {
    ExecutionId::from_string(&started.execution_id).expect("an execution id")
}

/// Wait until `$is` holds.
macro_rules! until {
    ($what:literal, $is:expr) => {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            if $is {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "never: {}", $what);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
}

#[tokio::test]
async fn a_start_answers_its_run_while_its_repository_is_cloned() {
    let server = Server::holding_its_clone().await;
    let started = server.start(URL).await.expect("the run is accepted");
    let run = run_of(&started);
    assert_eq!(started.status, "pending");
    server.clone_has_begun().await;
    assert_eq!(server.status(run).await, ExecutionStatus::Pending);
    assert!(server.engine_was_given().is_empty(), "the run started");

    server.let_it_clone();
    until!("the run starts", !server.engine_was_given().is_empty());
    assert_eq!(server.status(run).await, ExecutionStatus::Running);
    let given = server.engine_was_given();
    assert_eq!(given.len(), 1);
    let repositories = given[0].as_ref().expect("the run has its repository");
    assert_eq!(repositories[0]["label"], "repo");
    assert_eq!(
        repositories[0]["binding_id"],
        server.fx.bindings.all()[0].id.0.to_string()
    );
    assert_eq!(server.charges.now(), ONE_RUN);
}

#[tokio::test]
async fn a_run_whose_clone_fails_ends_with_the_clones_sentence_and_costs_nothing() {
    let server = Server::new().await;
    let started = server.start(MISSING_URL).await;
    let run = run_of(&started.expect("the run is accepted before its clone fails"));
    until!(
        "the run fails",
        server.status(run).await == ExecutionStatus::Failed
    );

    let all = server.fx.bindings.all();
    let GitRepoStatus::Failed { error: sentence } = &all[0].status else {
        panic!("the clone did not fail: {:?}", all[0].status);
    };
    until!(
        "the run says why",
        !server
            .runs
            .find_events_by_execution(run, 10, 0)
            .await
            .unwrap()
            .is_empty()
    );
    let events = server.runs.find_events_by_execution(run, 10, 0).await;
    let said = events.unwrap()[0].payload["error"].to_string();
    let said: String = serde_json::from_str(&said).expect("the failure is a sentence");
    assert!(said.contains(sentence.as_str()), "{said}");
    until!("the charge is given back", server.charges.now() == 0);
    assert!(server.engine_was_given().is_empty(), "the run started");
}

#[tokio::test]
async fn a_run_cancelled_while_its_repository_is_cloned_never_starts_and_costs_nothing() {
    let server = Server::holding_its_clone().await;
    let run = run_of(&server.start(URL).await.expect("the run is accepted"));
    server.clone_has_begun().await;
    let found = server
        .runs
        .find_by_id_for_tenant(&server.fx.tenant, run)
        .await;
    let mut record = found.unwrap().unwrap();
    record.status = ExecutionStatus::Cancelled;
    server
        .runs
        .save_for_tenant(&server.fx.tenant, &record)
        .await
        .unwrap();
    // Its clone still runs.
    until!("the charge is given back", server.charges.now() == 0);

    server.let_it_clone();
    until!("the clone is kept", server.clone_is_ready());
    // Nothing of the cancelled run holds the repository, and a run on a
    // repository that is there starts before its start is answered.
    let next = server.start(URL).await.expect("the next run starts");
    assert_eq!(next.status, "running");
    assert_eq!(server.engine_was_given().len(), 1);
    assert_eq!(server.charges.now(), ONE_RUN);
    assert_eq!(server.status(run).await, ExecutionStatus::Cancelled);
}

#[tokio::test]
async fn a_second_start_on_an_address_that_is_being_cloned_is_refused_and_clones_nothing() {
    let server = Server::holding_its_clone().await;
    let first = run_of(&server.start(URL).await.expect("the run is accepted"));
    server.clone_has_begun().await;

    let refused = server.start(URL).await.expect_err("a second run started");
    let refused = format!("{refused:#}");
    assert!(refused.contains("it is cloning"), "{refused}");
    assert_eq!(server.fx.bindings.all().len(), 1, "a second binding");
    assert_eq!(server.fx.runner.steps(), 1, "a second clone");
    assert_eq!(server.charges.now(), ONE_RUN, "the second start is charged");

    server.let_it_clone();
    until!(
        "the first run starts",
        !server.engine_was_given().is_empty()
    );
    assert_eq!(server.status(first).await, ExecutionStatus::Running);
}

#[tokio::test]
async fn the_key_of_a_run_whose_repository_is_cloned_answers_it() {
    let server = Server::holding_its_clone().await;
    let receipts: Arc<dyn StimulusReceipts> = Arc::new(InMemoryStimulusReceipts::default());
    let key = ReceiptKey {
        tenant_id: server.fx.tenant.clone(),
        source: "carbon-forge".to_string(),
        idempotency_key: "k1".to_string(),
    };
    let Claim::Held(hold) = claim(&receipts, None, key.clone()).await.unwrap() else {
        panic!("a new key is held");
    };
    let started = server.start_under(URL, Some(&hold)).await;
    let started = started.expect("the run is accepted");
    assert_eq!(run_of(&started), hold.execution_id());
    drop(hold);
    let Claim::Answered { execution, .. } = claim(&receipts, None, key).await.unwrap() else {
        panic!("the key does not answer its run");
    };
    assert_eq!(execution, started.execution_id);

    server.let_it_clone();
    until!("the run starts", !server.engine_was_given().is_empty());
}

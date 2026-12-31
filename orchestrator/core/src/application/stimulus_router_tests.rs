// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The stimulus router's deterministic route (ADR-021), against the
//! contract agreed with Carbon Forge (ADR-0216 D2), and its inline specs
//! (ADR-173).

use super::*;
use crate::application::start_workflow_execution::StartedWorkflowExecution;
use crate::domain::iam::IdentityKind;
use serde_json::json;
use tokio::sync::Mutex;

/// Starts nothing real: records each request and the person it acts for,
/// and answers a fresh execution id, or the refusal it is told to give.
struct Workflows {
    started: Mutex<Vec<(TenantId, StartWorkflowExecutionRequest, Option<String>)>>,
    refuse: Mutex<Option<String>>,
    /// The runs the engine holds, or why it cannot be asked.
    runs: Mutex<Result<Vec<ExecutionId>, String>>,
}

impl Default for Workflows {
    fn default() -> Self {
        Self {
            started: Mutex::default(),
            refuse: Mutex::default(),
            runs: Mutex::new(Ok(Vec::new())),
        }
    }
}

#[async_trait]
impl StartWorkflowExecutionUseCase for Workflows {
    async fn start_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        request: StartWorkflowExecutionRequest,
        identity: Option<&UserIdentity>,
    ) -> anyhow::Result<StartedWorkflowExecution> {
        if let Some(why) = self.refuse.lock().await.clone() {
            anyhow::bail!(why);
        }
        let execution_id = uuid::Uuid::new_v4().to_string();
        let workflow_id = request.workflow_id.clone();
        let workflow = format!(
            "{}@{}",
            request.workflow_id,
            request.version.as_deref().unwrap_or("1.0.0")
        );
        self.started.lock().await.push((
            tenant_id.clone(),
            request,
            identity.map(|i| i.sub.clone()),
        ));
        Ok(StartedWorkflowExecution {
            execution_id,
            workflow_id,
            workflow,
            temporal_run_id: String::new(),
            status: "running".to_string(),
            started_at: chrono::Utc::now(),
        })
    }

    async fn started_run(&self, _: &TenantId, run: ExecutionId) -> anyhow::Result<bool> {
        match &*self.runs.lock().await {
            Ok(runs) => Ok(runs.contains(&run)),
            Err(why) => anyhow::bail!(why.clone()),
        }
    }
}

/// The id the ephemeral version registered here answers.
const EPHEMERAL_ID: &str = "7c1b6d1e-6a43-4f35-9d6e-0f6b6f4d2a11";

/// A registration the mock saw: tenant, name, version, sha256 and registrant.
type Registered = (TenantId, String, String, String, String);

/// Registers nothing real: records each inline spec and the person it was
/// sent by, and answers the version, or the refusal it is told to give.
#[derive(Default)]
struct Ephemeral {
    registered: Mutex<Vec<Registered>>,
    refuse: Mutex<Option<EphemeralRefusal>>,
}

#[async_trait]
impl EphemeralWorkflowVersions for Ephemeral {
    async fn register_ephemeral(
        &self,
        tenant: &TenantId,
        person: &UserIdentity,
        spec: &str,
        name: &str,
        version: &str,
    ) -> Result<EphemeralVersion, EphemeralRefusal> {
        if let Some(refusal) = self.refuse.lock().await.clone() {
            return Err(refusal);
        }
        self.registered.lock().await.push((
            tenant.clone(),
            person.sub.clone(),
            spec.to_string(),
            name.to_string(),
            version.to_string(),
        ));
        Ok(EphemeralVersion {
            workflow_id: EPHEMERAL_ID.to_string(),
            name: name.to_string(),
            version: version.to_string(),
        })
    }
}

struct Fixture {
    router: StimulusRouter,
    receipts: Arc<InMemoryStimulusReceipts>,
    workflows: Arc<Workflows>,
    ephemeral: Arc<Ephemeral>,
}

fn fixture() -> Fixture {
    let receipts = Arc::new(InMemoryStimulusReceipts::default());
    let workflows = Arc::new(Workflows::default());
    let ephemeral = Arc::new(Ephemeral::default());
    Fixture {
        router: StimulusRouter::new(
            receipts.clone(),
            workflows.clone(),
            ephemeral.clone(),
            Some("https://myzaru.com".to_string()),
        ),
        receipts,
        workflows,
        ephemeral,
    }
}

fn tenant(slug: &str) -> TenantId {
    TenantId::new(slug).unwrap()
}

fn person() -> UserIdentity {
    UserIdentity {
        sub: "person-1".to_string(),
        realm_slug: "tenant-acme".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::TenantUser {
            tenant_slug: "acme".to_string(),
        },
    }
}

fn stimulus(key: &str) -> StimulusRequest {
    serde_json::from_value(json!({
        "source": "carbon-forge",
        "idempotency_key": key,
        "route": {"workflow": "deploy-site"},
        "content": {
            "event": {"kind": "cut", "cut": "c-1"},
            "input": {"target": "production"},
            "trees": {"site": "tree-1"},
            "proposed": false,
        },
    }))
    .unwrap()
}

fn accepted(answer: Result<StimulusAnswer, StimulusRefusal>) -> StimulusReceipt {
    match answer {
        Ok(StimulusAnswer::Accepted(receipt)) => receipt,
        other => panic!("not accepted: {other:?}"),
    }
}

/// An accepted stimulus starts its named workflow in the token's tenant, as
/// the token's person, with `{event, input, trees}` as the run's input, and
/// answers the run with its page.
#[tokio::test]
async fn a_stimulus_starts_its_workflow_as_the_tokens_person() {
    let f = fixture();
    let receipt = accepted(
        f.router
            .route(&tenant("acme"), &person(), stimulus("k1"))
            .await,
    );
    let started = f.workflows.started.lock().await;
    assert_eq!(started.len(), 1);
    let (in_tenant, request, as_person) = &started[0];
    assert_eq!(in_tenant, &tenant("acme"));
    assert_eq!(request.workflow_id, "deploy-site");
    assert_eq!(request.version, None);
    assert_eq!(request.tenant_id.as_ref(), Some(&tenant("acme")));
    assert_eq!(
        request.input,
        json!({
            "event": {"kind": "cut", "cut": "c-1"},
            "input": {"target": "production"},
            "trees": {"site": "tree-1"},
        })
    );
    assert_eq!(as_person.as_deref(), Some("person-1"));
    assert_eq!(
        receipt.html_url.as_deref(),
        Some(
            format!(
                "https://myzaru.com/dashboard/executions/{}?type=workflow",
                receipt.workflow_execution_id
            )
            .as_str()
        )
    );
}

/// `<name>@<version>` starts that version.
#[tokio::test]
async fn a_route_with_a_version_starts_that_version() {
    let f = fixture();
    let mut s = stimulus("k1");
    s.route.workflow = Some("deploy-site@1.2.0".to_string());
    accepted(f.router.route(&tenant("acme"), &person(), s).await);
    let started = f.workflows.started.lock().await;
    assert_eq!(started[0].1.workflow_id, "deploy-site");
    assert_eq!(started[0].1.version.as_deref(), Some("1.2.0"));
}

/// A repeated key answers 200 with the first answer and starts nothing.
#[tokio::test]
async fn a_repeated_key_answers_the_first_run_and_starts_nothing() {
    let f = fixture();
    let first = accepted(
        f.router
            .route(&tenant("acme"), &person(), stimulus("k1"))
            .await,
    );
    let again = f
        .router
        .route(&tenant("acme"), &person(), stimulus("k1"))
        .await;
    assert_eq!(again, Ok(StimulusAnswer::Repeated(first)));
    assert_eq!(f.workflows.started.lock().await.len(), 1);
}

/// A key is the tenant's and the source's: the same key in another tenant,
/// or from another source, starts its own run.
#[tokio::test]
async fn a_key_is_held_per_tenant_and_source() {
    let f = fixture();
    accepted(
        f.router
            .route(&tenant("acme"), &person(), stimulus("k1"))
            .await,
    );
    accepted(
        f.router
            .route(&tenant("globex"), &person(), stimulus("k1"))
            .await,
    );
    let mut other_source = stimulus("k1");
    other_source.source = "github".to_string();
    accepted(
        f.router
            .route(&tenant("acme"), &person(), other_source)
            .await,
    );
    assert_eq!(f.workflows.started.lock().await.len(), 3);
}

/// After 24 hours a key is free again.
#[tokio::test]
async fn a_key_is_held_for_24_hours() {
    let f = fixture();
    accepted(
        f.router
            .route(&tenant("acme"), &person(), stimulus("k1"))
            .await,
    );
    let key = ReceiptKey {
        tenant_id: tenant("acme"),
        source: "carbon-forge".to_string(),
        idempotency_key: "k1".to_string(),
    };
    f.receipts.age(&key, RECEIPT_TTL_HOURS).await;
    accepted(
        f.router
            .route(&tenant("acme"), &person(), stimulus("k1"))
            .await,
    );
    assert_eq!(f.workflows.started.lock().await.len(), 2);
}

/// A receipts store that cannot be reached.
struct NoReceipts;

#[async_trait]
impl StimulusReceipts for NoReceipts {
    async fn reserve(&self, _: &ReceiptKey, _: Holder) -> anyhow::Result<Reservation> {
        anyhow::bail!("connection refused")
    }

    async fn renew(&self, _: &ReceiptKey, _: StimulusId) -> anyhow::Result<bool> {
        anyhow::bail!("connection refused")
    }

    async fn launching(&self, _: &ReceiptKey, _: StimulusId, _: &str) -> anyhow::Result<bool> {
        anyhow::bail!("connection refused")
    }

    async fn take_over(
        &self,
        _: &ReceiptKey,
        _: Holder,
        _: bool,
        _: Holder,
    ) -> anyhow::Result<bool> {
        anyhow::bail!("connection refused")
    }

    async fn complete(
        &self,
        _: &ReceiptKey,
        _: StimulusId,
        _: &str,
        _: &str,
    ) -> anyhow::Result<bool> {
        anyhow::bail!("connection refused")
    }

    async fn release(&self, _: &ReceiptKey, _: StimulusId) -> anyhow::Result<()> {
        anyhow::bail!("connection refused")
    }
}

/// A stimulus whose key cannot be checked is refused, to be sent again, and
/// starts nothing: it is never let through unchecked (ADR-068).
#[tokio::test]
async fn a_stimulus_whose_key_cannot_be_checked_is_refused_and_starts_nothing() {
    let workflows = Arc::new(Workflows::default());
    let router = StimulusRouter::new(
        Arc::new(NoReceipts),
        workflows.clone(),
        Arc::new(Ephemeral::default()),
        None,
    );
    let refused = router
        .route(&tenant("acme"), &person(), stimulus("k1"))
        .await
        .unwrap_err();
    assert_eq!(
        (refused.status, refused.error),
        (503, "receipts_unavailable")
    );
    assert!(refused.retryable());
    assert!(workflows.started.lock().await.is_empty());
}

/// ADR-173, Update of 2026-12-23, X1 and X2: only a cause that can pass with
/// nothing changed by the caller is worth sending again, and a code nobody
/// has judged is not.
#[test]
fn only_a_cause_that_can_pass_is_retryable() {
    for code in [
        "in_flight",
        "receipts_unavailable",
        "registry_unavailable",
        "rate_limited",
        "engine_unavailable",
        "repository_unavailable",
    ] {
        assert!(retryable(code), "{code}");
    }
    for code in [
        "definition_rejected",
        "workflow_not_started",
        "invalid_spec",
        "invalid_run",
        "invalid_stimulus",
        "name_taken",
        "ephemeral_version_conflict",
        "not_configured",
        "a_code_of_tomorrow",
        "",
    ] {
        assert!(!retryable(code), "{code:?}");
    }
}

/// A key held by a stimulus that is still starting answers 409 with the run
/// it starts and that run's page, and starts nothing.
#[tokio::test]
async fn a_key_still_starting_is_refused_in_flight_and_names_its_run() {
    let f = fixture();
    let holder = Holder::new();
    f.receipts.reserve(&k1(), holder).await.unwrap();
    let refused = f
        .router
        .route(&tenant("acme"), &person(), stimulus("k1"))
        .await
        .unwrap_err();
    assert_eq!((refused.status, refused.error), (409, "in_flight"));
    let run = holder.execution_id.0.to_string();
    assert_eq!(
        refused.run,
        Some(StartingRun {
            html_url: Some(run_page("https://myzaru.com", &run)),
            workflow_execution_id: run,
        })
    );
    assert!(f.workflows.started.lock().await.is_empty());
}

fn k1() -> ReceiptKey {
    ReceiptKey {
        tenant_id: tenant("acme"),
        source: "carbon-forge".to_string(),
        idempotency_key: "k1".to_string(),
    }
}

/// The key `k1` as a call that died left it: held, its lease lapsed, and,
/// when `launched`, its run handed to the engine.
async fn died_holding(f: &Fixture, launched: bool) -> Holder {
    let dead = Holder::new();
    f.receipts.reserve(&k1(), dead).await.unwrap();
    if launched {
        assert!(f
            .receipts
            .launching(&k1(), dead.stimulus_id, "deploy-site@1.0.0")
            .await
            .unwrap());
    }
    f.receipts.lapse(&k1()).await;
    dead
}

/// ADR-173, Update of 2026-12-23 (V3): a key whose holder died before its
/// run was handed to the engine is free once its lease lapses.
#[tokio::test]
async fn a_key_whose_holder_died_before_its_launch_starts_a_new_run() {
    let f = fixture();
    let dead = died_holding(&f, false).await;
    let receipt = accepted(
        f.router
            .route(&tenant("acme"), &person(), stimulus("k1"))
            .await,
    );
    assert_ne!(
        receipt.workflow_execution_id,
        dead.execution_id.0.to_string()
    );
    assert_eq!(f.workflows.started.lock().await.len(), 1);
}

/// V3: a key whose holder died after its run started answers that run and
/// starts nothing.
#[tokio::test]
async fn a_key_whose_holder_died_after_its_run_started_answers_that_run() {
    let f = fixture();
    let dead = died_holding(&f, true).await;
    *f.workflows.runs.lock().await = Ok(vec![dead.execution_id]);
    for _ in 0..2 {
        match f
            .router
            .route(&tenant("acme"), &person(), stimulus("k1"))
            .await
        {
            Ok(StimulusAnswer::Repeated(receipt)) => {
                assert_eq!(
                    receipt.workflow_execution_id,
                    dead.execution_id.0.to_string()
                );
                assert_eq!(receipt.workflow.as_deref(), Some("deploy-site@1.0.0"));
            }
            other => panic!("the key does not answer its run: {other:?}"),
        }
    }
    assert!(f.workflows.started.lock().await.is_empty());
}

/// V3: a run handed to the engine that the engine does not hold never
/// started, so its key is free.
#[tokio::test]
async fn a_key_whose_launched_run_the_engine_does_not_hold_is_free() {
    let f = fixture();
    died_holding(&f, true).await;
    accepted(
        f.router
            .route(&tenant("acme"), &person(), stimulus("k1"))
            .await,
    );
    assert_eq!(f.workflows.started.lock().await.len(), 1);
}

/// V3: while the engine cannot say whether the run started, the key stays
/// held.
#[tokio::test]
async fn a_key_stays_held_while_the_engine_cannot_be_asked() {
    let f = fixture();
    let dead = died_holding(&f, true).await;
    *f.workflows.runs.lock().await = Err("temporal is down".to_string());
    let refused = f
        .router
        .route(&tenant("acme"), &person(), stimulus("k1"))
        .await
        .unwrap_err();
    assert_eq!(refused.error, "in_flight");
    assert_eq!(
        refused.run.map(|run| run.workflow_execution_id),
        Some(dead.execution_id.0.to_string())
    );
    assert!(f.workflows.started.lock().await.is_empty());
}

/// V1: a start that is alive keeps its key however long it takes.
#[tokio::test(start_paused = true)]
async fn a_slow_start_renews_its_lease() {
    let receipts = Arc::new(InMemoryStimulusReceipts::default());
    let held: Arc<dyn StimulusReceipts> = receipts.clone();
    let Claim::Held(hold) = claim(&held, None, k1()).await.unwrap() else {
        panic!("a new key is held");
    };
    receipts.lapse(&k1()).await;
    hold.renewing(tokio::time::sleep(LEASE_RENEWAL * 3)).await;
    assert!(matches!(
        claim(&held, None, k1()).await.unwrap(),
        Claim::InFlight(Some(run)) if run == hold.execution_id()
    ));
}

/// Launches its run and then fails, as a start whose run is not recorded
/// after the engine took it.
struct LaunchesThenFails {
    engine_has_it: bool,
}

#[async_trait]
impl StartWorkflowExecutionUseCase for LaunchesThenFails {
    async fn start_execution_for_tenant(
        &self,
        _: &TenantId,
        _: StartWorkflowExecutionRequest,
        _: Option<&UserIdentity>,
    ) -> anyhow::Result<StartedWorkflowExecution> {
        unreachable!("a start under a key goes through start_held_for_tenant")
    }

    async fn start_held_for_tenant(
        &self,
        _: &TenantId,
        _: StartWorkflowExecutionRequest,
        _: Option<&UserIdentity>,
        hold: &StartHold,
    ) -> anyhow::Result<StartedWorkflowExecution> {
        hold.launch("deploy-site@1.0.0").await?;
        anyhow::bail!("Failed to persist Temporal linkage for workflow execution")
    }

    async fn started_run(&self, _: &TenantId, _: ExecutionId) -> anyhow::Result<bool> {
        Ok(self.engine_has_it)
    }
}

/// V4: a start that fails after its run started answers the run, and one
/// whose run never started lets its key go. An inline spec's run is answered
/// under the name its route gave.
#[tokio::test]
async fn a_start_that_fails_after_its_launch_answers_a_run_that_started() {
    for engine_has_it in [true, false] {
        let receipts = Arc::new(InMemoryStimulusReceipts::default());
        let router = StimulusRouter::new(
            receipts.clone(),
            Arc::new(LaunchesThenFails { engine_has_it }),
            Arc::new(Ephemeral::default()),
            None,
        );
        let answer = router
            .route(&tenant("acme"), &person(), spec_stimulus("k1"))
            .await;
        let after = receipts.reserve(&k1(), Holder::new()).await.unwrap();
        if engine_has_it {
            let receipt = accepted(answer);
            assert_eq!(receipt.workflow, Some(format!("repos/site/ci@{SHA}")));
            let run = receipt.workflow_execution_id;
            assert!(
                matches!(&after, Reservation::Held { workflow_execution_id: Some(held), .. } if *held == run),
                "{after:?}"
            );
        } else {
            assert_eq!(answer.unwrap_err().error, "workflow_not_started");
            assert_eq!(after, Reservation::Fresh);
        }
    }
}

/// Fails every start with `error`, once its run was handed to the engine
/// when it `launches`. `engine` is what the engine then says of the run.
struct FailsWith {
    error: fn() -> anyhow::Error,
    launches: bool,
    engine: Result<bool, &'static str>,
}

#[async_trait]
impl StartWorkflowExecutionUseCase for FailsWith {
    async fn start_execution_for_tenant(
        &self,
        _: &TenantId,
        _: StartWorkflowExecutionRequest,
        _: Option<&UserIdentity>,
    ) -> anyhow::Result<StartedWorkflowExecution> {
        unreachable!("a start under a key goes through start_held_for_tenant")
    }

    async fn start_held_for_tenant(
        &self,
        _: &TenantId,
        _: StartWorkflowExecutionRequest,
        _: Option<&UserIdentity>,
        hold: &StartHold,
    ) -> anyhow::Result<StartedWorkflowExecution> {
        if self.launches {
            hold.launch("deploy-site@1.0.0").await?;
        }
        Err((self.error)())
    }

    async fn started_run(&self, _: &TenantId, _: ExecutionId) -> anyhow::Result<bool> {
        self.engine.map_err(|why| anyhow::anyhow!(why))
    }
}

/// The refusal of a start failing as `workflows` does, and what its key
/// holds afterwards.
async fn refused_by(workflows: FailsWith) -> (StimulusRefusal, Reservation) {
    let receipts = Arc::new(InMemoryStimulusReceipts::default());
    let router = StimulusRouter::new(
        receipts.clone(),
        Arc::new(workflows),
        Arc::new(Ephemeral::default()),
        None,
    );
    let refused = router
        .route(&tenant("acme"), &person(), stimulus("k1"))
        .await
        .unwrap_err();
    let after = receipts.reserve(&k1(), Holder::new()).await.unwrap();
    (refused, after)
}

fn a_used_up_limit() -> anyhow::Error {
    use crate::domain::rate_limit::{
        RateLimitBucket, RateLimitExceeded, RateLimitResourceType, RateLimitScope,
    };
    RateLimitExceeded {
        resource_type: RateLimitResourceType::WorkflowExecution,
        scope: RateLimitScope::Tenant {
            tenant_id: tenant("acme"),
        },
        bucket: Some(RateLimitBucket::Daily),
        limit: 10,
        remaining: 0,
        retry_after_seconds: 60,
    }
    .into()
}

fn a_silent_tree_host() -> anyhow::Error {
    crate::domain::run_tree::TreeHostUnavailable("the tree could not be read".to_string()).into()
}

fn an_engine_that_did_not_answer() -> anyhow::Error {
    anyhow::Error::new(crate::application::ports::WorkflowEngineUnavailable {
        reason: "connection refused".to_string(),
        may_have_started: true,
    })
    .context("Failed to start workflow execution in Temporal")
}

fn no_engine_yet() -> anyhow::Error {
    crate::application::ports::WorkflowEngineUnavailable {
        reason: "Workflow engine not connected yet".to_string(),
        may_have_started: false,
    }
    .into()
}

fn anything_else() -> anyhow::Error {
    anyhow::anyhow!("Workflow not found: deploy-site")
}

/// X2: a failed start answers a code by its cause. Each started nothing and
/// let its key go, so the ones that can pass can be sent again.
#[tokio::test]
async fn a_failed_start_answers_a_code_by_its_cause_and_lets_its_key_go() {
    type Case = (fn() -> anyhow::Error, bool, &'static str, bool);
    let cases: [Case; 5] = [
        (a_used_up_limit, false, "rate_limited", true),
        (a_silent_tree_host, false, "repository_unavailable", true),
        (
            an_engine_that_did_not_answer,
            true,
            "engine_unavailable",
            true,
        ),
        (no_engine_yet, false, "engine_unavailable", true),
        (anything_else, false, "workflow_not_started", false),
    ];
    for (error, launches, code, passes) in cases {
        let (refused, after) = refused_by(FailsWith {
            error,
            launches,
            engine: Ok(false),
        })
        .await;
        assert_eq!((refused.status, refused.error), (422, code));
        assert_eq!(refused.retryable(), passes, "{code}");
        assert_eq!(
            refused.reason,
            format!("The workflow 'deploy-site' was not started: {}", error())
        );
        assert_eq!(after, Reservation::Fresh, "{code} kept its key");
    }
}

/// V4: while the engine cannot say whether a failed start's run is there,
/// its key stays held, so the call is answered as every other call on that
/// key is: `in_flight`, naming the run. It never says that nothing started.
#[tokio::test]
async fn a_failed_start_whose_run_may_be_there_is_in_flight() {
    let (refused, after) = refused_by(FailsWith {
        error: an_engine_that_did_not_answer,
        launches: true,
        engine: Err("temporal is down"),
    })
    .await;
    assert_eq!((refused.status, refused.error), (409, "in_flight"));
    assert!(refused.retryable());
    let run = refused.run.expect("the run is named").workflow_execution_id;
    match after {
        Reservation::Held {
            workflow_execution_id: None,
            starting: Some(starting),
            ..
        } => assert_eq!(starting.0.to_string(), run),
        other => panic!("the key was let go: {other:?}"),
    }
}

/// A start without a key has nobody to ask the engine for it. An engine that
/// did not answer it may have its run, so sending it again could start two.
#[test]
fn a_start_that_may_have_reached_the_engine_is_not_sent_again_without_a_key() {
    let code = |error: anyhow::Error, asked| start_failure_code(&error, asked);
    assert_eq!(
        code(an_engine_that_did_not_answer(), false),
        "workflow_not_started"
    );
    assert_eq!(
        code(an_engine_that_did_not_answer(), true),
        "engine_unavailable"
    );
    assert_eq!(code(no_engine_yet(), false), "engine_unavailable");
}

/// Carbon Forge ADR-0217 D2.4: a proposed change starts its workflow with
/// its input marked proposed, so core holds the run to a proposal's
/// restrictions (no vault, no environment, a read-only token).
#[tokio::test]
async fn a_proposed_run_starts_its_workflow_marked_proposed() {
    let f = fixture();
    let mut s = stimulus("k1");
    s.content.proposed = true;
    accepted(f.router.route(&tenant("acme"), &person(), s).await);
    let started = f.workflows.started.lock().await;
    assert_eq!(started.len(), 1);
    assert_eq!(
        started[0].1.input,
        json!({
            "event": {"kind": "cut", "cut": "c-1"},
            "input": {"target": "production"},
            "trees": {"site": "tree-1"},
            "carbon_pipeline": {"proposed": true},
        })
    );
    assert!(crate::domain::proposed_run::is_proposed(
        &started[0].1.input
    ));
}

/// A change that is not proposed starts with no mark.
#[tokio::test]
async fn a_run_that_is_not_proposed_is_not_marked() {
    let f = fixture();
    accepted(
        f.router
            .route(&tenant("acme"), &person(), stimulus("k1"))
            .await,
    );
    let started = f.workflows.started.lock().await;
    assert!(!crate::domain::proposed_run::is_proposed(
        &started[0].1.input
    ));
}

/// A run that cannot start is refused 422 and lets its key go, so the same
/// key can be sent again.
#[tokio::test]
async fn a_run_that_does_not_start_lets_its_key_go() {
    let f = fixture();
    *f.workflows.refuse.lock().await = Some("workflow 'deploy-site' not found".to_string());
    let refused = f
        .router
        .route(&tenant("acme"), &person(), stimulus("k1"))
        .await
        .unwrap_err();
    assert_eq!(
        (refused.status, refused.error),
        (422, "workflow_not_started")
    );
    assert!(refused.reason.contains("deploy-site"), "{}", refused.reason);
    *f.workflows.refuse.lock().await = None;
    accepted(
        f.router
            .route(&tenant("acme"), &person(), stimulus("k1"))
            .await,
    );
}

/// A stimulus that names no source, no key, a key over 128 characters, or
/// no workflow is refused 400 and starts nothing.
#[tokio::test]
async fn an_incomplete_stimulus_is_refused() {
    let f = fixture();
    let cases: [fn(&mut StimulusRequest); 5] = [
        |s| s.source = String::new(),
        |s| s.source = "Carbon Forge".to_string(),
        |s| s.idempotency_key = String::new(),
        |s| s.idempotency_key = "k".repeat(MAX_IDEMPOTENCY_KEY_LEN + 1),
        |s| s.route.workflow = Some("@1.0.0".to_string()),
    ];
    for (i, spoil) in cases.iter().enumerate() {
        let mut s = stimulus(&format!("k{i}"));
        spoil(&mut s);
        let refused = f
            .router
            .route(&tenant("acme"), &person(), s)
            .await
            .unwrap_err();
        assert_eq!(
            (refused.status, refused.error),
            (400, "invalid_stimulus"),
            "case {i}"
        );
    }
    assert!(f.workflows.started.lock().await.is_empty());
}

/// The body names no person: a field beyond the contract is refused when
/// the body is read.
#[test]
fn a_body_that_names_a_person_is_not_read() {
    let body = json!({
        "source": "carbon-forge",
        "idempotency_key": "k1",
        "route": {"workflow": "deploy-site"},
        "content": {},
        "person": "someone-else",
    });
    assert!(serde_json::from_value::<StimulusRequest>(body).is_err());
}

/// With no web origin configured, the answer names no page.
#[tokio::test]
async fn with_no_web_origin_the_answer_names_no_page() {
    let router = StimulusRouter::new(
        Arc::new(InMemoryStimulusReceipts::default()),
        Arc::new(Workflows::default()),
        Arc::new(Ephemeral::default()),
        None,
    );
    let receipt = accepted(
        router
            .route(&tenant("acme"), &person(), stimulus("k1"))
            .await,
    );
    assert_eq!(receipt.html_url, None);
}

// ADR-173: an inline spec on the route.

/// The sha256 an inline spec's name carries (Carbon SCM R12.5).
const SHA: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

/// The manifest an inline spec carries, as Carbon Forge sends it.
const SPEC: &str = "{\"kind\":\"Workflow\",\"metadata\":{\"name\":\"ci\"}}";

fn spec_stimulus(key: &str) -> StimulusRequest {
    serde_json::from_value(json!({
        "source": "carbon-forge",
        "idempotency_key": key,
        "route": {"spec": SPEC, "name": format!("repos/site/ci@{SHA}")},
        "content": {
            "event": {"kind": "lane.updated"},
            "input": {},
            "trees": {"site": "tree-1"},
            "proposed": false,
        },
    }))
    .unwrap()
}

/// D1, D2, D4, D7: `{spec, name}` registers the spec's bytes as the
/// version the name gives, for the token's person, starts that version by
/// its id, and answers it.
#[tokio::test]
async fn an_inline_spec_registers_its_version_and_starts_it_as_the_tokens_person() {
    let f = fixture();
    let receipt = accepted(
        f.router
            .route(&tenant("acme"), &person(), spec_stimulus("k1"))
            .await,
    );
    let registered = f.ephemeral.registered.lock().await;
    assert_eq!(
        *registered,
        vec![(
            tenant("acme"),
            "person-1".to_string(),
            SPEC.to_string(),
            "repos/site/ci".to_string(),
            SHA.to_string(),
        )]
    );
    let started = f.workflows.started.lock().await;
    assert_eq!(started.len(), 1);
    let (in_tenant, request, as_person) = &started[0];
    assert_eq!(in_tenant, &tenant("acme"));
    assert_eq!(request.workflow_id, EPHEMERAL_ID);
    assert_eq!(request.version, None);
    assert_eq!(as_person.as_deref(), Some("person-1"));
    assert_eq!(
        receipt.workflow.as_deref(),
        Some(format!("repos/site/ci@{SHA}").as_str())
    );
}

/// D7: the `{workflow}` route answers the version it started.
#[tokio::test]
async fn a_named_route_answers_the_version_it_started() {
    let f = fixture();
    let receipt = accepted(
        f.router
            .route(&tenant("acme"), &person(), stimulus("k1"))
            .await,
    );
    assert_eq!(receipt.workflow.as_deref(), Some("deploy-site@1.0.0"));
    assert!(f.ephemeral.registered.lock().await.is_empty());
}

/// D7: a repeated key answers the first answer, `workflow` included, and
/// registers and starts nothing more.
#[tokio::test]
async fn a_repeated_inline_spec_key_answers_the_first_run_and_registers_nothing_more() {
    let f = fixture();
    let first = accepted(
        f.router
            .route(&tenant("acme"), &person(), spec_stimulus("k1"))
            .await,
    );
    let again = f
        .router
        .route(&tenant("acme"), &person(), spec_stimulus("k1"))
        .await;
    assert_eq!(again, Ok(StimulusAnswer::Repeated(first)));
    assert_eq!(f.ephemeral.registered.lock().await.len(), 1);
    assert_eq!(f.workflows.started.lock().await.len(), 1);
}

/// D1: any other shape of route is refused 400, and registers and starts
/// nothing.
#[tokio::test]
async fn a_route_of_any_other_shape_is_refused() {
    let f = fixture();
    let routes = [
        json!({"workflow": "deploy-site", "spec": SPEC, "name": format!("repos/site/ci@{SHA}")}),
        json!({"spec": SPEC}),
        json!({"name": format!("repos/site/ci@{SHA}")}),
        json!({"spec": SPEC, "name": "repos/site/ci"}),
        json!({"spec": SPEC, "name": format!("repos/site/ci@{}", SHA.to_uppercase())}),
        json!({"spec": SPEC, "name": format!("repos/site/ci@{}", &SHA[1..])}),
        json!({"spec": SPEC, "name": format!("@{SHA}")}),
        json!({"spec": "", "name": format!("repos/site/ci@{SHA}")}),
        json!({"spec": "x".repeat(MAX_SPEC_BYTES + 1), "name": format!("repos/site/ci@{SHA}")}),
        json!({}),
    ];
    for (i, route) in routes.into_iter().enumerate() {
        let s: StimulusRequest = serde_json::from_value(json!({
            "source": "carbon-forge",
            "idempotency_key": format!("k{i}"),
            "route": route,
        }))
        .unwrap();
        let refused = f
            .router
            .route(&tenant("acme"), &person(), s)
            .await
            .unwrap_err();
        assert_eq!(
            (refused.status, refused.error),
            (400, "invalid_stimulus"),
            "case {i}: {}",
            refused.reason
        );
    }
    assert!(f.ephemeral.registered.lock().await.is_empty());
    assert!(f.workflows.started.lock().await.is_empty());
}

/// A route naming a field beyond the contract is not read.
#[test]
fn a_route_with_another_field_is_not_read() {
    let body = json!({
        "source": "carbon-forge",
        "idempotency_key": "k1",
        "route": {"spec": SPEC, "name": format!("repos/site/ci@{SHA}"), "person": "x"},
    });
    assert!(serde_json::from_value::<StimulusRequest>(body).is_err());
}

/// D3: a spec the parser refuses answers 422 `invalid_spec` with the
/// parser's sentence verbatim, starts nothing, and lets its key go.
#[tokio::test]
async fn an_invalid_spec_is_refused_with_the_parsers_sentence_and_lets_its_key_go() {
    let f = fixture();
    *f.ephemeral.refuse.lock().await = Some(EphemeralRefusal::Invalid(
        "missing field `spec` at line 1 column 41".to_string(),
    ));
    let refused = f
        .router
        .route(&tenant("acme"), &person(), spec_stimulus("k1"))
        .await
        .unwrap_err();
    assert_eq!(
        refused,
        StimulusRefusal {
            status: 422,
            error: "invalid_spec",
            reason: "missing field `spec` at line 1 column 41".to_string(),
            run: None,
        }
    );
    assert!(f.workflows.started.lock().await.is_empty());
    *f.ephemeral.refuse.lock().await = None;
    accepted(
        f.router
            .route(&tenant("acme"), &person(), spec_stimulus("k1"))
            .await,
    );
}

/// D2, D5: other bytes under a registered version, and an inline spec under
/// a registered workflow's name, are refused 409 with their sentences and
/// start nothing.
#[tokio::test]
async fn a_changed_version_and_a_taken_name_are_refused() {
    let f = fixture();
    let cases = [
        (
            EphemeralRefusal::Conflict {
                name: "repos/site/ci".to_string(),
                version: SHA.to_string(),
            },
            "ephemeral_version_conflict",
            format!(
                "The workflow version 'repos/site/ci@{SHA}' is already registered with other bytes; an ephemeral version never changes."
            ),
        ),
        (
            EphemeralRefusal::NameTaken {
                name: "repos/site/ci".to_string(),
            },
            "name_taken",
            "The name 'repos/site/ci' belongs to a registered workflow; an inline spec cannot run under it."
                .to_string(),
        ),
    ];
    for (i, (refusal, error, reason)) in cases.into_iter().enumerate() {
        *f.ephemeral.refuse.lock().await = Some(refusal);
        let refused = f
            .router
            .route(&tenant("acme"), &person(), spec_stimulus(&format!("k{i}")))
            .await
            .unwrap_err();
        assert_eq!(
            refused,
            StimulusRefusal {
                status: 409,
                error,
                reason,
                run: None,
            },
            "case {i}"
        );
    }
    assert!(f.workflows.started.lock().await.is_empty());
}

/// Starts its first run only once it is told to go on, or refuses it then:
/// a start that takes longer than its caller waits.
#[derive(Default)]
struct SlowStart {
    entered: tokio::sync::Notify,
    go_on: tokio::sync::Notify,
    refuse: std::sync::atomic::AtomicBool,
    starts: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl StartWorkflowExecutionUseCase for SlowStart {
    async fn start_execution_for_tenant(
        &self,
        _: &TenantId,
        request: StartWorkflowExecutionRequest,
        _: Option<&UserIdentity>,
    ) -> anyhow::Result<StartedWorkflowExecution> {
        use std::sync::atomic::Ordering;
        if self.starts.fetch_add(1, Ordering::SeqCst) == 0 {
            self.entered.notify_one();
            self.go_on.notified().await;
        }
        if self.refuse.load(Ordering::SeqCst) {
            anyhow::bail!("the tree could not be read");
        }
        Ok(StartedWorkflowExecution {
            execution_id: "11111111-1111-4111-8111-111111111111".to_string(),
            workflow_id: request.workflow_id,
            workflow: "deploy-site@1.0.0".to_string(),
            temporal_run_id: String::new(),
            status: "running".to_string(),
            started_at: chrono::Utc::now(),
        })
    }
}

/// A router over `slow`, and one call to it whose caller hung up while its
/// run was starting.
async fn hung_up(slow: &Arc<SlowStart>) -> Arc<StimulusRouter> {
    let router = Arc::new(StimulusRouter::new(
        Arc::new(InMemoryStimulusReceipts::default()),
        slow.clone(),
        Arc::new(Ephemeral::default()),
        None,
    ));
    let calling = router.clone();
    let call = tokio::spawn(async move {
        calling
            .route(&tenant("acme"), &person(), stimulus("k1"))
            .await
    });
    slow.entered.notified().await;
    // As a server drops a request whose client disconnected.
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    router
}

/// The answer to the same key once it is no longer in flight.
async fn asked_again(router: &StimulusRouter) -> Result<StimulusAnswer, StimulusRefusal> {
    for _ in 0..200 {
        let answer = router
            .route(&tenant("acme"), &person(), stimulus("k1"))
            .await;
        match answer {
            Err(refusal) if refusal.error == "in_flight" => {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            answer => return answer,
        }
    }
    panic!("the key is still held by a call whose caller hung up");
}

/// ITEM-1781: a start finishes though its caller hung up, and its key then
/// answers the run it started.
#[tokio::test]
async fn a_start_whose_caller_hangs_up_finishes_and_its_key_answers_the_run() {
    let slow = Arc::new(SlowStart::default());
    let router = hung_up(&slow).await;
    slow.go_on.notify_one();
    match asked_again(&router).await {
        Ok(StimulusAnswer::Repeated(receipt)) => assert_eq!(
            receipt.workflow_execution_id,
            "11111111-1111-4111-8111-111111111111"
        ),
        other => panic!("the key does not answer its run: {other:?}"),
    }
    assert_eq!(slow.starts.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// ITEM-1781: a start that fails after its caller hung up started nothing,
/// so it lets its key go and the next call starts again.
#[tokio::test]
async fn a_start_that_fails_after_its_caller_hung_up_lets_its_key_go() {
    let slow = Arc::new(SlowStart::default());
    let router = hung_up(&slow).await;
    slow.refuse.store(true, std::sync::atomic::Ordering::SeqCst);
    slow.go_on.notify_one();
    // The next call that finds the key free is refused by its own start.
    let refused = asked_again(&router).await.unwrap_err();
    assert_eq!(refused.error, "workflow_not_started", "{refused:?}");
    assert_eq!(slow.starts.load(std::sync::atomic::Ordering::SeqCst), 2);
}

/// ADR-0217 D2.4: a proposed inline spec registers its version and starts
/// it marked proposed.
#[tokio::test]
async fn a_proposed_inline_spec_starts_marked_proposed() {
    let f = fixture();
    let mut s = spec_stimulus("k1");
    s.content.proposed = true;
    accepted(f.router.route(&tenant("acme"), &person(), s).await);
    assert_eq!(f.ephemeral.registered.lock().await.len(), 1);
    let started = f.workflows.started.lock().await;
    assert_eq!(started.len(), 1);
    assert!(crate::domain::proposed_run::is_proposed(
        &started[0].1.input
    ));
}

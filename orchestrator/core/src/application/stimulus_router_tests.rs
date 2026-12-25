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
#[derive(Default)]
struct Workflows {
    started: Mutex<Vec<(TenantId, StartWorkflowExecutionRequest, Option<String>)>>,
    refuse: Mutex<Option<String>>,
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
    async fn reserve(&self, _: &ReceiptKey, _: StimulusId) -> anyhow::Result<Reservation> {
        anyhow::bail!("connection refused")
    }

    async fn complete(&self, _: &ReceiptKey, _: &str, _: &str) -> anyhow::Result<()> {
        anyhow::bail!("connection refused")
    }

    async fn release(&self, _: &ReceiptKey) -> anyhow::Result<()> {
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
    assert!(workflows.started.lock().await.is_empty());
}

/// A key held by a stimulus that is still starting answers 409, and starts
/// nothing.
#[tokio::test]
async fn a_key_still_starting_is_refused_in_flight() {
    let f = fixture();
    let key = ReceiptKey {
        tenant_id: tenant("acme"),
        source: "carbon-forge".to_string(),
        idempotency_key: "k1".to_string(),
    };
    f.receipts.reserve(&key, StimulusId::new()).await.unwrap();
    let refused = f
        .router
        .route(&tenant("acme"), &person(), stimulus("k1"))
        .await
        .unwrap_err();
    assert_eq!((refused.status, refused.error), (409, "in_flight"));
    assert!(f.workflows.started.lock().await.is_empty());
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

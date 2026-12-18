// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The stimulus router's deterministic route (ADR-021), against the
//! contract agreed with Carbon Forge (ADR-0216 D2).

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
        self.started.lock().await.push((
            tenant_id.clone(),
            request,
            identity.map(|i| i.sub.clone()),
        ));
        Ok(StartedWorkflowExecution {
            execution_id,
            workflow_id,
            temporal_run_id: String::new(),
            status: "running".to_string(),
            started_at: chrono::Utc::now(),
        })
    }
}

struct Fixture {
    router: StimulusRouter,
    receipts: Arc<InMemoryStimulusReceipts>,
    workflows: Arc<Workflows>,
}

fn fixture() -> Fixture {
    let receipts = Arc::new(InMemoryStimulusReceipts::default());
    let workflows = Arc::new(Workflows::default());
    Fixture {
        router: StimulusRouter::new(
            receipts.clone(),
            workflows.clone(),
            Some("https://myzaru.com".to_string()),
        ),
        receipts,
        workflows,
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
    s.route.workflow = "deploy-site@1.2.0".to_string();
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

/// A proposed change is refused with the agreed reason, starts nothing and
/// holds no key.
#[tokio::test]
async fn a_proposed_run_is_refused_and_holds_no_key() {
    let f = fixture();
    let mut s = stimulus("k1");
    s.content.proposed = true;
    let refused = f
        .router
        .route(&tenant("acme"), &person(), s)
        .await
        .unwrap_err();
    assert_eq!(
        refused,
        StimulusRefusal {
            status: 422,
            error: "proposed_run_not_supported",
            reason: PROPOSED_RUN_REASON.to_string(),
        }
    );
    assert!(f.workflows.started.lock().await.is_empty());
    accepted(
        f.router
            .route(&tenant("acme"), &person(), stimulus("k1"))
            .await,
    );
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
        |s| s.route.workflow = "@1.0.0".to_string(),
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
        None,
    );
    let receipt = accepted(
        router
            .route(&tenant("acme"), &person(), stimulus("k1"))
            .await,
    );
    assert_eq!(receipt.html_url, None);
}

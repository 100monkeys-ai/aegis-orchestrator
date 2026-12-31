// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! An approved call whose node was replaced before it wrote down the outcome:
//! one member settles it, and none runs it again.

use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;

use super::*;
use crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;

const USER: &str = "owner-sub";

/// Counts what it runs and what it takes up, and answers either at once.
#[derive(Default)]
struct Counting {
    ran: AtomicUsize,
    taken: AtomicUsize,
}

#[async_trait]
impl ApprovedCallRunner for Counting {
    async fn run_approved_call(&self, _: &ToolApprovalRequest) -> Result<Value, String> {
        self.ran.fetch_add(1, Ordering::SeqCst);
        Ok(json!({ "ran": true }))
    }

    async fn take_up_lost_call(&self, _: &ToolApprovalRequest) -> Option<Result<Value, String>> {
        self.taken.fetch_add(1, Ordering::SeqCst);
        tokio::task::yield_now().await;
        Some(Ok(json!({ "taken_up": true })))
    }
}

/// A runner that says nothing of a lost call.
struct Plain(AtomicUsize);

#[async_trait]
impl ApprovedCallRunner for Plain {
    async fn run_approved_call(&self, _: &ToolApprovalRequest) -> Result<Value, String> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(json!({ "ran": true }))
    }
}

/// A runner that cannot tell yet.
struct Unsure;

#[async_trait]
impl ApprovedCallRunner for Unsure {
    async fn run_approved_call(&self, _: &ToolApprovalRequest) -> Result<Value, String> {
        Err("not run here".into())
    }

    async fn take_up_lost_call(&self, _: &ToolApprovalRequest) -> Option<Result<Value, String>> {
        None
    }
}

fn tenant() -> TenantId {
    TenantId::for_consumer_user(USER).unwrap()
}

fn service(repo: &Arc<InMemoryToolApprovalRepository>) -> Arc<ToolApprovalService> {
    let events = Arc::new(EventBus::new(64));
    Arc::new(ToolApprovalService::new(repo.clone(), events))
}

/// How many calls `service` settled in one look.
async fn settled<R: ApprovedCallRunner + 'static>(
    service: &Arc<ToolApprovalService>,
    runner: &Arc<R>,
) -> usize {
    let runner: Arc<dyn ApprovedCallRunner> = runner.clone();
    let mut settled = 0;
    for task in service.take_up_lost_runs(&runner).await.unwrap() {
        settled += usize::from(task.await.unwrap());
    }
    settled
}

fn request(at: DateTime<Utc>, status: ToolApprovalStatus) -> ToolApprovalRequest {
    ToolApprovalRequest {
        id: ToolApprovalId::new(),
        tenant_id: tenant(),
        user_sub: USER.into(),
        execution_id: ExecutionId::new(),
        agent_id: AgentId::new(),
        tool_name: "aegis.host_state.apply".into(),
        arguments: json!({ "name": "motd" }),
        summary: "apply motd".into(),
        binding_id: None,
        security_context_name: "host-admin".into(),
        conversation_id: None,
        schedule_id: None,
        schedule_name: None,
        profile_id: None,
        contexts: None,
        workload_initiator: None,
        policy_id: None,
        status,
        created_at: at,
        decided_at: None,
        decided_by: None,
        result: None,
        error: None,
        profile_bounds: Vec::new(),
        admitted_by: None,
        precondition: None,
    }
}

/// A call allowed with no question, that nothing ran.
async fn allowed(repo: &Arc<InMemoryToolApprovalRepository>) -> ToolApprovalId {
    let request = request(Utc::now(), ToolApprovalStatus::AutoAllowed);
    repo.insert_request(&request).await.unwrap();
    request.id
}

/// A call approved at `decided_at`, whose node wrote no outcome.
async fn approved(
    repo: &Arc<InMemoryToolApprovalRepository>,
    decided_at: DateTime<Utc>,
) -> ToolApprovalId {
    let request = request(decided_at, ToolApprovalStatus::Pending);
    repo.insert_request(&request).await.unwrap();
    let status = ToolApprovalStatus::ApprovedOnce;
    repo.decide_pending(request.id, status, Some(USER), decided_at)
        .await
        .unwrap()
        .expect("it was pending");
    request.id
}

fn long_ago() -> DateTime<Utc> {
    Utc::now() - chrono::Duration::minutes(10)
}

#[tokio::test]
async fn two_members_that_see_the_lapse_at_once_take_the_call_up_once() {
    let repo = Arc::new(InMemoryToolApprovalRepository::new());
    let id = approved(&repo, long_ago()).await;
    let (one, two) = (service(&repo), service(&repo));
    let runner = Arc::new(Counting::default());

    let (a, b) = tokio::join!(settled(&one, &runner), settled(&two, &runner));

    assert_eq!(a + b, 1, "one member settles it");
    assert_eq!(runner.taken.load(Ordering::SeqCst), 1);
    assert_eq!(runner.ran.load(Ordering::SeqCst), 0, "never run again");
    let card = one.get_for_user(id, &tenant(), USER).await.unwrap();
    assert_eq!(card.result, Some(json!({ "taken_up": true })));
    assert_eq!(settled(&one, &runner).await, 0);
}

#[tokio::test]
async fn a_lost_call_nobody_can_read_back_says_so_on_the_persons_card_and_is_not_run() {
    let repo = Arc::new(InMemoryToolApprovalRepository::new());
    let id = approved(&repo, long_ago()).await;
    let service = service(&repo);
    let runner = Arc::new(Plain(AtomicUsize::new(0)));

    assert_eq!(settled(&service, &runner).await, 1);

    assert_eq!(runner.0.load(Ordering::SeqCst), 0, "never run again");
    let card = service.get_for_user(id, &tenant(), USER).await.unwrap();
    assert_eq!(card.result, None);
    assert_eq!(card.error.as_deref(), Some(OUTCOME_NOT_KNOWN));
}

#[tokio::test]
async fn a_call_its_node_still_runs_is_left_to_it() {
    let repo = Arc::new(InMemoryToolApprovalRepository::new());
    let fresh = approved(&repo, Utc::now()).await;
    let held = approved(&repo, long_ago()).await;
    repo.hold_run(held, Utc::now() + chrono::Duration::seconds(60))
        .await
        .unwrap();
    let service = service(&repo);
    let runner = Arc::new(Counting::default());

    assert_eq!(settled(&service, &runner).await, 0);

    for id in [fresh, held] {
        let request = service.get_for_user(id, &tenant(), USER).await.unwrap();
        assert_eq!((request.result, request.error), (None, None));
    }
}

#[tokio::test]
async fn a_call_that_cannot_be_told_yet_is_left_for_a_later_look() {
    let repo = Arc::new(InMemoryToolApprovalRepository::new());
    let id = approved(&repo, long_ago()).await;
    let service = service(&repo);

    assert_eq!(settled(&service, &Arc::new(Unsure)).await, 0);

    let request = service.get_for_user(id, &tenant(), USER).await.unwrap();
    assert_eq!((request.result, request.error), (None, None));
    let later = Utc::now() + chrono::Duration::minutes(10);
    let again = repo.take_lost_run(later, later).await.unwrap();
    assert_eq!(again.map(|lost| lost.request.id), Some(id));
}

/// A queued call is not run in its caller's request: one member runs it,
/// once, and records its outcome. If that member goes too, the outcome is
/// told from the records.
#[tokio::test]
async fn a_queued_call_is_run_once_and_told_from_its_records_if_its_node_goes() {
    let repo = Arc::new(InMemoryToolApprovalRepository::new());
    let (one, two) = (service(&repo), service(&repo));
    let runner = Arc::new(Counting::default());
    let queued = allowed(&repo).await;
    one.queue_run(queued).await.unwrap();

    let (a, b) = tokio::join!(settled(&one, &runner), settled(&two, &runner));

    assert_eq!(a + b, 1);
    assert_eq!(runner.ran.load(Ordering::SeqCst), 1, "it is run once");
    assert_eq!(runner.taken.load(Ordering::SeqCst), 0);
    let request = one.get_for_user(queued, &tenant(), USER).await.unwrap();
    assert_eq!(request.result, Some(json!({ "ran": true })));

    // Begun by a member that then goes: its hold passes.
    let lost = allowed(&repo).await;
    one.queue_run(lost).await.unwrap();
    let ago = Utc::now() - chrono::Duration::seconds(1);
    let begun = repo.take_lost_run(Utc::now(), ago).await.unwrap().unwrap();
    assert!(!begun.started, "no member had begun it");
    assert_eq!(settled(&two, &runner).await, 1);
    assert_eq!(runner.ran.load(Ordering::SeqCst), 1, "never run again");
    assert_eq!(runner.taken.load(Ordering::SeqCst), 1);
}

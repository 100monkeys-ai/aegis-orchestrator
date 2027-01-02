// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A Subworkflow state's child run (AEGIS ADR-065; aa ITEM-448): the
//! orchestrator records the child when the parent's `SubworkflowTriggered`
//! reaches it, from the parent's own record, so the child's events are taken
//! and the child acts for the same person within the same limits. Runs nest
//! at most three deep, counted from the records, and a run that nothing else
//! started has at most [`MAX_CHILD_RUNS`] below it (aa ITEM-537). Each child
//! counts against the limits on workflow runs as a run a person starts does,
//! and none starts in a suspended or deleted workspace (ADR-073 §6).

use aegis_orchestrator_core::application::execution_events::{
    Applied, ExecutionEventIntake, IntakeError,
};
use aegis_orchestrator_core::application::start_workflow_execution::RunCharges;
use aegis_orchestrator_core::domain::events::WorkflowEvent;
use aegis_orchestrator_core::domain::execution::{ExecutionId, ExecutionStatus, MAX_CHILD_RUNS};
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity};
use aegis_orchestrator_core::domain::rate_limit::{
    RateLimitBucket, RateLimitDecision, RateLimitEnforcer, RateLimitError, RateLimitPolicy,
    RateLimitPolicyResolver, RateLimitResourceType, RateLimitScope, RateLimitWindow,
};
use aegis_orchestrator_core::domain::repository::{
    RepositoryError, TenantRepository, WorkflowExecutionRepository, WorkflowRepository,
};
use aegis_orchestrator_core::domain::tenancy::{Tenant, TenantStatus};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{
    InputChooser, StateKind, StateName, Workflow, WorkflowExecution, WorkflowMetadata,
    WorkflowSpec, WorkflowState, WorkflowStatus, INPUT_CHOOSER_UNKNOWN_BLACKBOARD_KEY,
};
use aegis_orchestrator_core::domain::workload_identity::CARBON_FORGE_ISSUER;
use aegis_orchestrator_core::domain::workload_identity_exchange::{
    MachineTokenBinding, WorkloadInitiator,
};
use aegis_orchestrator_core::infrastructure::event_bus::{DomainEvent, EventBus};
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryExecutionEventReceipts, InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
};
use aegis_orchestrator_core::infrastructure::{TemporalEventListener, TemporalEventPayload};
use async_trait::async_trait;
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const TENANT: &str = "tenant-acme";
const PROFILE: &str = "2b7e4c1a-9d3f-4e5a-8b6c-7d8e9f0a1b2c";

fn tenant(slug: &str) -> TenantId {
    TenantId::from_string(slug).unwrap()
}

fn workflow(owner: &str, name: &str) -> Workflow {
    let start = StateName::new("START").unwrap();
    let state = WorkflowState {
        kind: StateKind::System {
            command: "true".to_string(),
            env: HashMap::new(),
            workdir: None,
        },
        transitions: Vec::new(),
        timeout: None,
        max_state_visits: None,
        outcome: Default::default(),
        needs: Vec::new(),
        concurrency: None,
        services: Vec::new(),
        artifacts: None,
        cache: None,
        environment: None,
    };
    let mut workflow = Workflow::new(
        WorkflowMetadata {
            name: name.to_string(),
            version: Some("1.0.0".to_string()),
            description: None,
            labels: HashMap::new(),
            annotations: HashMap::new(),
            input_schema: None,
            output_schema: None,
            output_template: None,
        },
        WorkflowSpec {
            initial_state: start.clone(),
            context: HashMap::new(),
            states: HashMap::from([(start, state)]),
            storage: Default::default(),
            max_total_transitions: None,
            timeout: None,
            default_schedule: None,
            repositories: None,
            profile: None,
            approvals: Vec::new(),
            network: None,
            concurrency: None,
            carbon_forge: None,
        },
    )
    .unwrap();
    workflow.tenant_id = tenant(owner);
    workflow
}

/// A limit of `most` workflow runs an hour in each scope, and what each was
/// charged. While `broken`, nothing can be counted.
struct Hour {
    most: u64,
    charged: Mutex<HashMap<RateLimitScope, u64>>,
    broken: AtomicBool,
}

impl Hour {
    fn of(most: u64) -> Arc<Self> {
        Arc::new(Self {
            most,
            charged: Mutex::default(),
            broken: AtomicBool::new(false),
        })
    }

    /// The runs charged to the workspace, and to the person who started the
    /// first run.
    fn counts(&self) -> (u64, u64) {
        let charged = self.charged.lock().unwrap();
        let of = |scope: RateLimitScope| charged.get(&scope).copied().unwrap_or(0);
        (
            of(RateLimitScope::Tenant {
                tenant_id: tenant(TENANT),
            }),
            of(RateLimitScope::User {
                tenant_id: tenant(TENANT),
                user_id: "u-starter".to_string(),
            }),
        )
    }
}

#[async_trait]
impl RateLimitPolicyResolver for Hour {
    async fn resolve_policy(
        &self,
        _: &UserIdentity,
        _: &TenantId,
        resource_type: &RateLimitResourceType,
    ) -> Result<RateLimitPolicy, RateLimitError> {
        assert_eq!(resource_type, &RateLimitResourceType::WorkflowExecution);
        let window = RateLimitWindow {
            limit: self.most,
            window_seconds: RateLimitBucket::Hourly.window_seconds(),
            burst: None,
        };
        Ok(RateLimitPolicy {
            resource_type: resource_type.clone(),
            windows: HashMap::from([(RateLimitBucket::Hourly, window)]),
        })
    }
}

#[async_trait]
impl RateLimitEnforcer for Hour {
    async fn check_and_increment(
        &self,
        scope: &RateLimitScope,
        policy: &RateLimitPolicy,
        cost: u64,
    ) -> Result<RateLimitDecision, RateLimitError> {
        if self.broken.load(Ordering::SeqCst) {
            return Err(RateLimitError::StorageError("no answer".to_string()));
        }
        let mut charged = self.charged.lock().unwrap();
        let count = charged.entry(scope.clone()).or_default();
        let allowed = *count + cost <= self.most;
        if allowed {
            *count += cost;
        }
        Ok(RateLimitDecision {
            allowed,
            resource_type: policy.resource_type.clone(),
            scope: scope.clone(),
            exhausted_bucket: (!allowed).then_some(RateLimitBucket::Hourly),
            retry_after_seconds: (!allowed).then_some(2_712),
            remaining: HashMap::from([(RateLimitBucket::Hourly, self.most - *count)]),
        })
    }

    async fn give_back(
        &self,
        scope: &RateLimitScope,
        _: &RateLimitPolicy,
        cost: u64,
        _: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), RateLimitError> {
        *self.charged.lock().unwrap().get_mut(scope).unwrap() -= cost;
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
        Ok(false)
    }
}

/// The registry of tenants: every one is open until `suspended` or `deleted`
/// is set, and none can be read while `unread` is.
#[derive(Default)]
struct Registry {
    suspended: AtomicBool,
    deleted: AtomicBool,
    unread: AtomicBool,
}

#[async_trait]
impl TenantRepository for Registry {
    async fn find_by_slug(&self, slug: &TenantId) -> Result<Option<Tenant>, RepositoryError> {
        if self.unread.load(Ordering::SeqCst) {
            return Err(RepositoryError::Database("no answer".to_string()));
        }
        let name = slug.as_str().to_string();
        let mut tenant = Tenant::new(slug.clone(), name.clone(), name.clone(), name);
        if self.suspended.load(Ordering::SeqCst) {
            tenant.suspend();
        }
        if self.deleted.load(Ordering::SeqCst) {
            tenant.soft_delete();
        }
        Ok(Some(tenant))
    }

    async fn find_all_active(&self) -> Result<Vec<Tenant>, RepositoryError> {
        Ok(Vec::new())
    }

    async fn insert(&self, _: &Tenant) -> Result<(), RepositoryError> {
        Ok(())
    }

    async fn update_status(&self, _: &TenantId, _: &TenantStatus) -> Result<(), RepositoryError> {
        Ok(())
    }
}

struct Fixture {
    registry: Arc<Registry>,
    runs: Arc<InMemoryWorkflowExecutionRepository>,
    workflows: Arc<InMemoryWorkflowRepository>,
    bus: Arc<EventBus>,
    intake: ExecutionEventIntake,
    child: Workflow,
    root: ExecutionId,
}

impl Fixture {
    /// A run of `TENANT` with `input`, and a workflow it may start.
    async fn with_input(input: serde_json::Value) -> Self {
        Self::started(input, None).await
    }

    /// As [`Self::with_input`], the run started by `workload` if one is given.
    async fn started(input: serde_json::Value, workload: Option<WorkloadInitiator>) -> Self {
        Self::limited(input, workload, None).await
    }

    /// A run of a person, whose children are charged to `hour`.
    async fn charged_to(hour: &Arc<Hour>) -> Self {
        Self::limited(json!({}), None, Some(hour.clone())).await
    }

    async fn limited(
        input: serde_json::Value,
        workload: Option<WorkloadInitiator>,
        hour: Option<Arc<Hour>>,
    ) -> Self {
        let runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let workflows = Arc::new(InMemoryWorkflowRepository::new());
        let child = workflow(TENANT, "child");
        workflows
            .save_for_tenant(&tenant(TENANT), &child)
            .await
            .unwrap();
        let root = ExecutionId::new();
        let mut run = WorkflowExecution::new(
            &workflow(TENANT, "parent"),
            root,
            input,
            "acme-context".to_string(),
        );
        run.tenant_id = tenant(TENANT);
        run.initiating_user_sub = Some("u-starter".to_string());
        run.initiating_identity_kind = Some(IdentityKind::TenantUser {
            tenant_slug: "acme".to_string(),
        });
        if let Some(workload) = workload {
            let subject = workload.subject(&run.tenant_id);
            let identity = workload.identity(&subject, &run.tenant_id);
            run.initiating_user_sub = Some(subject);
            run.initiating_identity_kind = Some(identity.identity_kind);
            run.workload_initiator = Some(workload);
        }
        run.blackboard.set("of_the_parent", json!("kept there"));
        runs.save_for_tenant(&tenant(TENANT), &run).await.unwrap();
        let bus = Arc::new(EventBus::new(64));
        let listener = Arc::new(TemporalEventListener::new(bus.clone(), runs.clone()));
        listener.set_workflows(workflows.clone());
        let registry = Arc::new(Registry::default());
        listener.set_tenants(registry.clone());
        if let Some(hour) = hour {
            listener.set_run_charges(RunCharges::new(hour.clone(), hour));
        }
        let intake = ExecutionEventIntake::new(
            listener,
            runs.clone(),
            Arc::new(InMemoryExecutionEventReceipts::default()),
            bus.clone(),
        );
        Self {
            registry,
            runs,
            workflows,
            bus,
            intake,
            child,
            root,
        }
    }

    async fn new() -> Self {
        Self::with_input(json!({})).await
    }

    async fn publish(
        &self,
        run: ExecutionId,
        sequence: i64,
        event_type: &str,
        extra: serde_json::Value,
    ) -> Result<Applied, IntakeError> {
        let mut body = json!({
            "event_type": event_type,
            "execution_id": run.to_string(),
            "temporal_sequence_number": sequence,
            "timestamp": "2026-12-25T10:00:00.000Z",
        });
        for (key, value) in extra.as_object().unwrap() {
            body[key] = value.clone();
        }
        let event: TemporalEventPayload = serde_json::from_value(body).unwrap();
        self.intake.publish(TENANT, event).await
    }

    /// `parent` tells that it starts `child`, a run of `workflow`, and waits
    /// for it.
    async fn starts(
        &self,
        parent: ExecutionId,
        sequence: i64,
        child: ExecutionId,
        workflow: &Workflow,
    ) -> Result<Applied, IntakeError> {
        self.starts_in_mode(parent, sequence, child, workflow, "blocking")
            .await
    }

    async fn starts_in_mode(
        &self,
        parent: ExecutionId,
        sequence: i64,
        child: ExecutionId,
        workflow: &Workflow,
        mode: &str,
    ) -> Result<Applied, IntakeError> {
        let told = json!({
            "child_execution_id": child.to_string(),
            "child_workflow_id": workflow.id.to_string(),
            "mode": mode,
            "parent_state_name": "START",
        });
        self.publish(parent, sequence, "SubworkflowTriggered", told)
            .await
    }

    /// The failed children the events of `run` tell of, each with its reason.
    async fn failures_told(&self, run: ExecutionId) -> Vec<(String, String)> {
        let events = self.runs.find_events_by_execution(run, 50, 0).await;
        let text = |value: &serde_json::Value| value.as_str().unwrap_or_default().to_string();
        events
            .unwrap()
            .iter()
            .filter(|event| event.event_type == "SubworkflowFailed")
            .map(|event| {
                (
                    text(&event.payload["child_execution_id"]),
                    text(&event.payload["error"]),
                )
            })
            .collect()
    }

    async fn run(&self, id: ExecutionId) -> Option<WorkflowExecution> {
        self.runs
            .find_by_id_for_tenant(&tenant(TENANT), id)
            .await
            .unwrap()
    }
}

/// The sentence of a refusal.
fn refusal(answer: Result<Applied, IntakeError>) -> String {
    match answer {
        Err(IntakeError::Refused(sentence)) => sentence,
        other => panic!("not refused: {other:?}"),
    }
}

#[tokio::test]
async fn a_childs_events_are_taken_once_its_parent_told_of_it() {
    let f = Fixture::new().await;
    let child = ExecutionId::new();
    let early = f
        .publish(child, 1, "WorkflowExecutionStarted", json!({}))
        .await;
    assert_eq!(early, Err(IntakeError::UnknownExecution(child)));

    assert_eq!(
        f.starts(f.root, 1, child, &f.child).await,
        Ok(Applied::First)
    );
    assert_eq!(
        f.publish(child, 1, "WorkflowExecutionStarted", json!({}))
            .await,
        Ok(Applied::First)
    );
    // The worker's retry of the parent's event changes nothing.
    assert_eq!(
        f.starts(f.root, 1, child, &f.child).await,
        Ok(Applied::Repeated)
    );
}

#[tokio::test]
async fn a_child_carries_its_parents_person_context_and_profile_and_not_its_state() {
    let f = Fixture::with_input(json!({
        "topic": "the parent's own",
        "profile": PROFILE,
        "contexts": { "imap": [PROFILE] },
        "conversation_id": "conversation-1",
        "trees": [{ "name": "the parent's tree" }],
    }))
    .await;
    let child = ExecutionId::new();
    f.starts(f.root, 1, child, &f.child).await.unwrap();

    let parent = f.run(f.root).await.unwrap();
    let run = f.run(child).await.expect("the child is recorded");
    assert_eq!(run.workflow_id, f.child.id);
    assert_eq!(run.tenant_id, tenant(TENANT));
    assert_eq!(run.parent_execution_id, Some(f.root));
    assert_eq!(run.initiating_user_sub, parent.initiating_user_sub);
    assert_eq!(
        run.initiating_identity_kind,
        parent.initiating_identity_kind
    );
    assert_eq!(run.security_context_name, "acme-context");
    assert_eq!(run.seal_attestation, None);
    assert_eq!(
        run.input,
        json!({
            "profile": PROFILE,
            "contexts": { "imap": [PROFILE] },
            "conversation_id": "conversation-1",
        })
    );
    assert!(matches!(run.status, ExecutionStatus::Running));
    assert!(run.blackboard.get("of_the_parent").is_none());
    assert_eq!(parent.parent_execution_id, None);
}

/// A child says no more of who chose its input than its parent does (AEGIS
/// ADR-164, zaru Q-127), and hands that on to its own child.
#[tokio::test]
async fn a_child_says_who_chose_its_input_only_when_its_parent_does() {
    for (known, expected) in [
        (true, InputChooser::Person("u-starter")),
        (false, InputChooser::Unknown),
    ] {
        let f = Fixture::new().await;
        if !known {
            let mut root = f.run(f.root).await.unwrap();
            root.blackboard
                .set(INPUT_CHOOSER_UNKNOWN_BLACKBOARD_KEY, json!(true));
            f.runs
                .save_for_tenant(&tenant(TENANT), &root)
                .await
                .unwrap();
        }
        let mut parent = f.root;
        for _ in 0..2 {
            let child = ExecutionId::new();
            f.starts(parent, 1, child, &f.child).await.unwrap();
            let run = f.run(child).await.expect("the child is recorded");
            assert_eq!(run.input_chooser(), expected);
            assert_eq!(run.initiating_user_sub.as_deref(), Some("u-starter"));
            parent = child;
        }
    }
}

/// A child is held to the key scopes its parent is, on every level, and is not
/// handed the leave to store what its parent was started to generate (aa
/// ITEM-417).
#[tokio::test]
async fn a_child_carries_its_parents_key_scopes_and_no_leave_to_store() {
    use aegis_orchestrator_core::domain::api_scope::{with_mark, GENERATES_WORKFLOW};
    for held in [
        Some(vec!["workflow:generate".to_string()]),
        Some(vec![]),
        None,
    ] {
        let f = Fixture::new().await;
        let mut root = f.run(f.root).await.unwrap();
        root.key_scopes = with_mark(held.as_deref(), GENERATES_WORKFLOW);
        f.runs
            .save_for_tenant(&tenant(TENANT), &root)
            .await
            .unwrap();
        let mut parent = f.root;
        for _ in 0..2 {
            let child = ExecutionId::new();
            f.starts(parent, 1, child, &f.child).await.unwrap();
            let run = f.run(child).await.expect("the child is recorded");
            assert_eq!(run.key_scopes, held);
            parent = child;
        }
    }
}

/// The definition's own profile bounds the child too.
#[tokio::test]
async fn a_child_is_bounded_by_its_workflows_profile_as_well() {
    let f = Fixture::with_input(json!({ "profile": PROFILE })).await;
    let own = "7c1d5a90-3b2e-4f68-9a01-5e6f7a8b9c0d";
    let mut bounded = workflow(TENANT, "bounded");
    bounded.spec.profile = Some(own.parse().unwrap());
    f.workflows
        .save_for_tenant(&tenant(TENANT), &bounded)
        .await
        .unwrap();
    let child = ExecutionId::new();
    f.starts(f.root, 1, child, &bounded).await.unwrap();
    assert_eq!(
        f.run(child).await.unwrap().input,
        json!({ "profile": PROFILE, "profile_bounds": [own] })
    );
}

#[tokio::test]
async fn runs_nest_three_deep_and_the_refusal_names_the_limit() {
    let f = Fixture::new().await;
    let mut parent = f.root;
    for _ in 0..3 {
        let child = ExecutionId::new();
        f.starts(parent, 1, child, &f.child).await.unwrap();
        parent = child;
    }
    let fourth = ExecutionId::new();
    let sentence = refusal(f.starts(parent, 1, fourth, &f.child).await);
    assert!(sentence.contains("at most 3 deep"), "{sentence}");
    assert!(f.run(fourth).await.is_none(), "nothing is recorded");

    // Asked again, the answer is the same: a retry never lets it through.
    assert_eq!(
        refusal(f.starts(parent, 1, fourth, &f.child).await),
        sentence
    );
    // The refused event has its place in the order, so the run can still
    // tell how it ended.
    assert_eq!(
        f.publish(
            parent,
            2,
            "WorkflowExecutionFailed",
            json!({ "error": sentence })
        )
        .await,
        Ok(Applied::First)
    );
    assert!(matches!(
        f.run(parent).await.unwrap().status,
        ExecutionStatus::Failed
    ));
}

/// What the event says about the parent is never read: the parent is the run
/// the event belongs to.
#[tokio::test]
async fn the_depth_is_never_the_workers_word() {
    let f = Fixture::new().await;
    let mut parent = f.root;
    for _ in 0..3 {
        let child = ExecutionId::new();
        f.starts(parent, 1, child, &f.child).await.unwrap();
        parent = child;
    }
    let told = json!({
        "child_execution_id": ExecutionId::new().to_string(),
        "child_workflow_id": f.child.id.to_string(),
        "parent_execution_id": f.root.to_string(),
    });
    let sentence = refusal(f.publish(parent, 1, "SubworkflowTriggered", told).await);
    assert!(sentence.contains("at most 3 deep"), "{sentence}");
}

#[tokio::test]
async fn a_child_the_parent_may_not_start_is_not_recorded() {
    let f = Fixture::new().await;
    let foreign = workflow("tenant-other", "foreign");
    f.workflows
        .save_for_tenant(&tenant("tenant-other"), &foreign)
        .await
        .unwrap();
    let mut archived = workflow(TENANT, "archived");
    archived.status = WorkflowStatus::Archived;
    f.workflows
        .save_for_tenant(&tenant(TENANT), &archived)
        .await
        .unwrap();
    for (sequence, workflow, why) in [
        (1, &foreign, "no workflow"),
        (2, &workflow(TENANT, "never stored"), "no workflow"),
        (3, &archived, "is archived"),
    ] {
        let child = ExecutionId::new();
        let sentence = refusal(f.starts(f.root, sequence, child, workflow).await);
        assert!(sentence.contains(why), "{sentence}");
        assert!(f.run(child).await.is_none());
    }
}

/// A run that is recorded already is nobody's new child.
#[tokio::test]
async fn a_run_that_exists_is_not_taken_over_as_a_child() {
    let f = Fixture::new().await;
    let sentence = refusal(f.starts(f.root, 1, f.root, &f.child).await);
    assert!(sentence.contains("another run"), "{sentence}");
    assert_eq!(f.run(f.root).await.unwrap().parent_execution_id, None);

    let theirs = ExecutionId::new();
    let foreign = WorkflowExecution::new(
        &workflow("tenant-other", "foreign"),
        theirs,
        json!({}),
        "their-context".to_string(),
    );
    f.runs
        .save_for_tenant(&tenant("tenant-other"), &foreign)
        .await
        .unwrap();
    let sentence = refusal(f.starts(f.root, 2, theirs, &f.child).await);
    assert!(sentence.contains("another run"), "{sentence}");
    assert!(f.run(theirs).await.is_none());
}

/// A proposed run is checked against its own workflow only (Carbon Forge
/// ADR-0217 D2.4), so it starts no other. A shadow run is held as one, and so
/// is a run that only its workload's token marks.
#[tokio::test]
async fn a_held_run_starts_no_child() {
    let token = |claim: &str, value: serde_json::Value| {
        let mut workload = signed("lane.updated", "lane");
        workload.src[claim] = value;
        Some(workload)
    };
    for (input, workload, held) in [
        (
            json!({ "carbon_pipeline": { "proposed": true } }),
            None,
            "proposed run",
        ),
        (
            json!({ "aegis_started_from": { "as": "proposed" } }),
            None,
            "proposed run",
        ),
        (
            json!({ "aegis_started_from": { "as": "shadow" } }),
            None,
            "shadow run",
        ),
        (
            json!({}),
            token("pipeline_from", json!("lane")),
            "proposed run",
        ),
        (
            json!({}),
            token("deploy_environment", json!(false)),
            "shadow run",
        ),
    ] {
        let f = Fixture::started(input.clone(), workload).await;
        let child = ExecutionId::new();
        let sentence = refusal(f.starts(f.root, 1, child, &f.child).await);
        assert!(sentence.contains(held), "{input}: {sentence}");
        assert!(f.run(child).await.is_none());
    }
}

/// A child whose workflow is named by something that is no id is refused like
/// any other: the refused event keeps its place, so the run goes on.
#[tokio::test]
async fn a_child_of_no_workflow_id_is_refused_and_the_run_goes_on() {
    let f = Fixture::new().await;
    let told = json!({
        "child_execution_id": ExecutionId::new().to_string(),
        "child_workflow_id": "deploy-app",
        "mode": "blocking",
    });
    refusal(f.publish(f.root, 1, "SubworkflowTriggered", told).await);
    let exited = json!({ "state_name": "START", "output": {} });
    assert_eq!(
        f.publish(f.root, 2, "WorkflowStateExited", exited).await,
        Ok(Applied::First)
    );
}

/// A cancel the parent passes on ends the child's record.
#[tokio::test]
async fn a_cancelled_childs_record_ends_cancelled() {
    let f = Fixture::new().await;
    let child = ExecutionId::new();
    f.starts(f.root, 1, child, &f.child).await.unwrap();
    f.publish(child, 1, "WorkflowExecutionStarted", json!({}))
        .await
        .unwrap();
    f.publish(child, 2, "WorkflowExecutionCancelled", json!({}))
        .await
        .unwrap();
    assert!(matches!(
        f.run(child).await.unwrap().status,
        ExecutionStatus::Cancelled
    ));
}

/// A child that failed before it told anything ends with what its parent
/// tells of it; one that told its own end keeps that, and a run that is not
/// the parent's child is left alone.
#[tokio::test]
async fn a_child_its_parent_tells_failed_does_not_stay_running() {
    let f = Fixture::new().await;
    let silent = ExecutionId::new();
    let cancelled = ExecutionId::new();
    let grandchild = ExecutionId::new();
    f.starts(f.root, 1, silent, &f.child).await.unwrap();
    f.starts(f.root, 2, cancelled, &f.child).await.unwrap();
    f.starts(silent, 1, grandchild, &f.child).await.unwrap();
    f.publish(cancelled, 1, "WorkflowExecutionCancelled", json!({}))
        .await
        .unwrap();
    for (sequence, child) in [(3, silent), (4, cancelled), (5, grandchild)] {
        let failed = json!({
            "child_execution_id": child.to_string(),
            "error": "the child could not start",
        });
        f.publish(f.root, sequence, "SubworkflowFailed", failed)
            .await
            .unwrap();
    }
    assert!(matches!(
        f.run(silent).await.unwrap().status,
        ExecutionStatus::Failed
    ));
    assert!(matches!(
        f.run(cancelled).await.unwrap().status,
        ExecutionStatus::Cancelled
    ));
    assert!(matches!(
        f.run(grandchild).await.unwrap().status,
        ExecutionStatus::Running
    ));
}

/// The workload of a pipeline run, with the claims its token signed.
fn signed(event: &str, run_on: &str) -> WorkloadInitiator {
    WorkloadInitiator {
        binding: MachineTokenBinding {
            id: uuid::Uuid::new_v4(),
            revision: 1,
        },
        issuer: uuid::Uuid::new_v4(),
        src: json!({
            "iss": CARBON_FORGE_ISSUER,
            "sub": "carbon-forge:instance:i:workspace:w:tree:t:pipeline:ci",
            "run_event": event,
            "run_on": run_on,
            "pipeline_from": "trunk",
            "deploy_environment": true,
        }),
    }
}

/// A child of a workload's run acts for that workload, with the claims its
/// token signed and no others, and so does the child's own child.
#[tokio::test]
async fn a_child_carries_the_claims_its_parents_token_signed() {
    for (event, run_on, chooser) in [
        ("lane.landed", "trunk", InputChooser::LandedFiles),
        ("lane.updated", "lane", InputChooser::Unknown),
    ] {
        let workload = signed(event, run_on);
        let f = Fixture::started(json!({}), Some(workload.clone())).await;
        let subject = workload.subject(&tenant(TENANT));
        let mut parent = f.root;
        for _ in 0..2 {
            let child = ExecutionId::new();
            f.starts(parent, 1, child, &f.child).await.unwrap();
            let run = f.run(child).await.expect("the child is recorded");
            assert_eq!(run.workload_initiator.as_ref(), Some(&workload));
            assert_eq!(run.initiating_user_sub.as_deref(), Some(subject.as_str()));
            assert!(matches!(
                run.initiating_identity_kind,
                Some(IdentityKind::Workload { .. })
            ));
            assert_eq!(run.input_chooser(), chooser);
            parent = child;
        }
    }
}

/// A child of a run on a lane is on that lane. It names nothing else of the
/// pipeline run its parent was dispatched as.
#[tokio::test]
async fn a_child_names_its_parents_lane_and_no_pipeline_run() {
    for lane in [json!("feat/x"), json!(null)] {
        let f = Fixture::with_input(json!({
            "carbon_pipeline": {
                "run_id": "r-1",
                "event": "lane.updated",
                "tree": "acme/app",
                "cut": "release-1",
                "lane": lane,
            }
        }))
        .await;
        let mut parent = f.root;
        for _ in 0..2 {
            let child = ExecutionId::new();
            f.starts(parent, 1, child, &f.child).await.unwrap();
            let expected = if lane.is_null() {
                json!({})
            } else {
                json!({
                    "carbon_pipeline": { "lane": lane },
                    "aegis_started_from": { "as": "lane", "run": parent.to_string(), "lane": lane },
                })
            };
            assert_eq!(f.run(child).await.unwrap().input, expected);
            parent = child;
        }
    }
}

/// A child of a run that carries a lane's code carries it too, also where only
/// the parent's files, what started it or its token say so: the child has no
/// files of its own to say it by.
#[tokio::test]
async fn a_child_of_a_run_with_a_lanes_code_says_where_it_was_started_from() {
    let tree = json!({ "workspace": "w", "path": "app", "lane": "feat/x" });
    let mark = json!({ "as": "lane", "run": "an earlier run", "lane": "feat/x" });
    for (input, workload, lane) in [
        (json!({ "trees": [tree] }), None, json!("feat/x")),
        (json!({ "aegis_started_from": mark }), None, json!("feat/x")),
        (json!({}), Some(signed("lane.updated", "lane")), json!(null)),
    ] {
        let f = Fixture::started(input.clone(), workload).await;
        let mut parent = f.root;
        for _ in 0..2 {
            let child = ExecutionId::new();
            f.starts(parent, 1, child, &f.child).await.unwrap();
            assert_eq!(
                f.run(child).await.unwrap().input,
                json!({
                    "aegis_started_from": { "as": "lane", "run": parent.to_string(), "lane": lane },
                }),
                "{input}"
            );
            parent = child;
        }
    }

    let landed = Fixture::started(json!({}), Some(signed("lane.landed", "trunk"))).await;
    let child = ExecutionId::new();
    landed
        .starts(landed.root, 1, child, &landed.child)
        .await
        .unwrap();
    assert_eq!(landed.run(child).await.unwrap().input, json!({}));
}

/// The records name the run above each run, and the events the runs below it,
/// so a tree can be built again from either (AEGIS ADR-065 D4).
#[tokio::test]
async fn a_two_level_tree_is_built_again_from_the_records_and_from_the_events() {
    let f = Fixture::new().await;
    let (first, second, below) = (ExecutionId::new(), ExecutionId::new(), ExecutionId::new());
    f.starts(f.root, 1, first, &f.child).await.unwrap();
    f.starts_in_mode(f.root, 2, second, &f.child, "fire_and_forget")
        .await
        .unwrap();
    f.starts(first, 1, below, &f.child).await.unwrap();
    let tree = HashMap::from([(first, f.root), (second, f.root), (below, first)]);

    let owner = tenant(TENANT);
    let runs = f.runs.list_paginated_for_tenant(&owner, 10, 0);
    let recorded: HashMap<ExecutionId, ExecutionId> = runs
        .await
        .unwrap()
        .into_iter()
        .filter_map(|run| Some((run.id, run.parent_execution_id?)))
        .collect();
    assert_eq!(recorded, tree);

    let mut told = HashMap::new();
    let mut reached = vec![f.root];
    while let Some(parent) = reached.pop() {
        for event in f.runs.find_step_events(parent).await.unwrap() {
            if event.event_type == "SubworkflowTriggered" {
                let child = event.payload["child_execution_id"].as_str().unwrap();
                let child = ExecutionId(child.parse().unwrap());
                told.insert(child, parent);
                reached.push(child);
            }
        }
    }
    assert_eq!(told, tree);
}

/// Nobody waits for the child, so the worker tells its parent nothing: the
/// orchestrator does, once, whether the parent still runs or not (AEGIS
/// ADR-065 D5).
#[tokio::test]
async fn the_failure_of_a_child_nobody_waits_for_is_told_in_its_parents_events() {
    for parent_ended in [false, true] {
        let f = Fixture::new().await;
        let child = ExecutionId::new();
        f.starts_in_mode(f.root, 1, child, &f.child, "fire_and_forget")
            .await
            .unwrap();
        if parent_ended {
            f.publish(f.root, 2, "WorkflowExecutionCompleted", json!({}))
                .await
                .unwrap();
        }
        let mut bus = f.bus.subscribe();
        let failed = json!({ "error": "the deploy step failed" });
        for _ in 0..2 {
            f.publish(child, 1, "WorkflowExecutionFailed", failed.clone())
                .await
                .unwrap();
        }

        let told = (child.to_string(), "the deploy step failed".to_string());
        assert_eq!(f.failures_told(f.root).await, [told]);
        let mut published = 0;
        while let Ok(event) = bus.try_recv() {
            if let DomainEvent::Workflow(WorkflowEvent::SubworkflowFailed {
                parent_execution_id,
                child_execution_id,
                reason,
                ..
            }) = event
            {
                assert_eq!((parent_execution_id, child_execution_id), (f.root, child));
                assert_eq!(reason, "the deploy step failed");
                published += 1;
            }
        }
        assert_eq!(published, 1);

        // The parent is not stopped by it, and its own next event is taken.
        let parent = f.run(f.root).await.unwrap().status;
        if parent_ended {
            assert!(matches!(parent, ExecutionStatus::Completed));
        } else {
            assert!(matches!(parent, ExecutionStatus::Running));
            let exited = json!({ "state_name": "START", "output": {} });
            assert_eq!(
                f.publish(f.root, 2, "WorkflowStateExited", exited).await,
                Ok(Applied::First)
            );
        }
    }
}

/// A call that wrote the child's end and then failed told nobody: the event
/// comes again, and the parent is told then.
#[tokio::test]
async fn a_failure_is_told_although_the_childs_record_has_ended_already() {
    let f = Fixture::new().await;
    let child = ExecutionId::new();
    f.starts_in_mode(f.root, 1, child, &f.child, "fire_and_forget")
        .await
        .unwrap();
    let mut run = f.run(child).await.unwrap();
    run.status = ExecutionStatus::Failed;
    f.runs.save_for_tenant(&tenant(TENANT), &run).await.unwrap();

    let mut bus = f.bus.subscribe();
    let failed = json!({ "error": "the deploy step failed" });
    f.publish(child, 1, "WorkflowExecutionFailed", failed)
        .await
        .unwrap();

    let told = (child.to_string(), "the deploy step failed".to_string());
    assert_eq!(f.failures_told(f.root).await, [told]);
    let mut published = 0;
    while let Ok(event) = bus.try_recv() {
        if matches!(
            event,
            DomainEvent::Workflow(WorkflowEvent::SubworkflowFailed { .. })
        ) {
            published += 1;
        }
    }
    assert_eq!(published, 1);
}

/// What the worker tells itself is not told twice, and a child that did not
/// fail is not told as failed.
#[tokio::test]
async fn only_a_failed_child_nobody_waits_for_is_told_by_the_orchestrator() {
    for (mode, end) in [
        ("blocking", "WorkflowExecutionFailed"),
        ("fire_and_forget", "WorkflowExecutionCompleted"),
        ("fire_and_forget", "WorkflowExecutionCancelled"),
    ] {
        let f = Fixture::new().await;
        let child = ExecutionId::new();
        f.starts_in_mode(f.root, 1, child, &f.child, mode)
            .await
            .unwrap();
        f.publish(child, 1, end, json!({ "error": "why" }))
            .await
            .unwrap();
        let told = f.failures_told(f.root).await;
        assert!(told.is_empty(), "{mode}, {end}: {told:?}");
    }
}

/// A run narrowed to a network starts no child, whatever its `network` says.
#[tokio::test]
async fn a_narrowed_run_starts_no_child() {
    for network in [json!({ "mode": "none" }), json!(null)] {
        let f = Fixture::with_input(json!({ "run_network": network })).await;
        let child = ExecutionId::new();
        let sentence = refusal(f.starts(f.root, 1, child, &f.child).await);
        assert!(sentence.contains("narrowed"), "{sentence}");
        assert!(f.run(child).await.is_none());
    }
}

/// The limit holds for the whole tree below the run that nothing else started,
/// whichever run of it starts the next one (aa ITEM-537).
#[tokio::test]
async fn a_started_run_has_a_limited_number_of_runs_below_it_on_every_level() {
    assert_eq!(MAX_CHILD_RUNS, 100);
    let f = Fixture::new().await;
    let (child, grandchild) = (ExecutionId::new(), ExecutionId::new());
    f.starts(f.root, 1, child, &f.child).await.unwrap();
    f.starts(child, 1, grandchild, &f.child).await.unwrap();
    // 2 are recorded; 58 more of the root and 39 of the child make 99.
    for sequence in 2..60 {
        f.starts(f.root, sequence, ExecutionId::new(), &f.child)
            .await
            .unwrap();
    }
    for sequence in 2..41 {
        f.starts(child, sequence, ExecutionId::new(), &f.child)
            .await
            .unwrap();
    }
    // Telling of a recorded child again takes no place.
    f.starts(f.root, 60, child, &f.child).await.unwrap();
    f.starts(grandchild, 1, ExecutionId::new(), &f.child)
        .await
        .expect("the hundredth");

    for (parent, sequence) in [(f.root, 61), (child, 41), (grandchild, 2)] {
        let refused = ExecutionId::new();
        let sentence = refusal(f.starts(parent, sequence, refused, &f.child).await);
        assert!(sentence.contains("at most 100"), "{sentence}");
        assert!(f.run(refused).await.is_none(), "nothing is recorded");
        // Only that child fails; the run that asked goes on.
        assert!(matches!(
            f.run(parent).await.unwrap().status,
            ExecutionStatus::Running
        ));
    }

    // Another started run has its own number.
    let mut other = f.run(f.root).await.unwrap();
    other.id = ExecutionId::new();
    f.runs
        .save_for_tenant(&tenant(TENANT), &other)
        .await
        .unwrap();
    f.starts(other.id, 1, ExecutionId::new(), &f.child)
        .await
        .unwrap();
}

/// A run that has ended keeps its place, so a loop cannot start runs for ever.
#[tokio::test]
async fn a_child_that_has_ended_still_counts() {
    let f = Fixture::new().await;
    for sequence in 1..=i64::from(MAX_CHILD_RUNS) {
        let child = ExecutionId::new();
        f.starts(f.root, sequence, child, &f.child).await.unwrap();
        let mut run = f.run(child).await.unwrap();
        run.status = ExecutionStatus::Completed;
        f.runs.save_for_tenant(&tenant(TENANT), &run).await.unwrap();
    }
    let next = i64::from(MAX_CHILD_RUNS) + 1;
    let sentence = refusal(f.starts(f.root, next, ExecutionId::new(), &f.child).await);
    assert!(sentence.contains("at most 100"), "{sentence}");
}

/// A run that a run starts costs what a run a person starts costs: one for
/// the workspace and one for the person, on every level, and once however
/// often it is told of.
#[tokio::test]
async fn a_child_is_charged_as_a_run_of_its_own() {
    let hour = Hour::of(10);
    let f = Fixture::charged_to(&hour).await;
    let (child, grandchild) = (ExecutionId::new(), ExecutionId::new());
    f.starts(f.root, 1, child, &f.child).await.unwrap();
    assert_eq!(hour.counts(), (1, 1));
    f.starts(f.root, 1, child, &f.child).await.unwrap();
    f.starts(f.root, 2, child, &f.child).await.unwrap();
    assert_eq!(hour.counts(), (1, 1), "told of again, it costs nothing");
    f.starts_in_mode(child, 1, grandchild, &f.child, "fire_and_forget")
        .await
        .unwrap();
    assert_eq!(hour.counts(), (2, 2));

    // A run that no person started is its workspace's alone.
    let mut nobodys = f.run(f.root).await.unwrap();
    nobodys.id = ExecutionId::new();
    nobodys.initiating_user_sub = None;
    nobodys.initiating_identity_kind = None;
    f.runs
        .save_for_tenant(&tenant(TENANT), &nobodys)
        .await
        .unwrap();
    f.starts(nobodys.id, 1, ExecutionId::new(), &f.child)
        .await
        .unwrap();
    assert_eq!(hour.counts(), (3, 2));
}

/// Where the limit is used up in the middle of a run, the next child is
/// refused with the limit and when there is room again, and the run goes on.
#[tokio::test]
async fn a_child_over_the_limit_on_runs_is_refused_and_told_when_there_is_room() {
    let hour = Hour::of(1);
    let f = Fixture::charged_to(&hour).await;
    f.starts(f.root, 1, ExecutionId::new(), &f.child)
        .await
        .unwrap();

    let refused = ExecutionId::new();
    let sentence = refusal(f.starts(f.root, 2, refused, &f.child).await);
    for said in [
        "workflow runs an hour (1) is reached",
        "Try again in 46 minutes",
        "counts as a run of its own",
    ] {
        assert!(sentence.contains(said), "{sentence}");
    }
    assert!(f.run(refused).await.is_none(), "nothing is recorded");
    assert_eq!(hour.counts(), (1, 1), "a refused child costs nothing");

    let exited = json!({ "state_name": "START", "output": {} });
    assert_eq!(
        f.publish(f.root, 3, "WorkflowStateExited", exited).await,
        Ok(Applied::First)
    );
    assert!(matches!(
        f.run(f.root).await.unwrap().status,
        ExecutionStatus::Running
    ));
}

/// A child that another rule refuses is charged nothing.
#[tokio::test]
async fn a_child_refused_for_another_reason_costs_nothing() {
    let most = u64::from(MAX_CHILD_RUNS);
    let hour = Hour::of(most + 10);
    let f = Fixture::charged_to(&hour).await;
    refusal(
        f.starts(
            f.root,
            1,
            ExecutionId::new(),
            &workflow(TENANT, "never stored"),
        )
        .await,
    );
    assert_eq!(hour.counts(), (0, 0));
    for sequence in 2..=i64::from(MAX_CHILD_RUNS) + 1 {
        f.starts(f.root, sequence, ExecutionId::new(), &f.child)
            .await
            .unwrap();
    }
    let next = i64::from(MAX_CHILD_RUNS) + 2;
    refusal(f.starts(f.root, next, ExecutionId::new(), &f.child).await);
    assert_eq!(hour.counts(), (most, most));
}

/// A limit that cannot be counted lets nothing through and refuses nothing for
/// good: the worker tells of the child again.
#[tokio::test]
async fn a_child_whose_limit_cannot_be_counted_is_asked_for_again() {
    let hour = Hour::of(10);
    let f = Fixture::charged_to(&hour).await;
    let child = ExecutionId::new();
    hour.broken.store(true, Ordering::SeqCst);
    let answer = f.starts(f.root, 1, child, &f.child).await;
    assert!(matches!(answer, Err(IntakeError::Store(_))), "{answer:?}");
    assert!(f.run(child).await.is_none());

    hour.broken.store(false, Ordering::SeqCst);
    assert_eq!(
        f.starts(f.root, 1, child, &f.child).await,
        Ok(Applied::First)
    );
    assert_eq!(hour.counts(), (1, 1));
}

/// In a suspended or deleted workspace a run that is still under way starts no
/// child, and the refused child costs nothing. Once the workspace is open
/// again the next one starts.
#[tokio::test]
async fn a_child_is_not_started_in_a_suspended_or_deleted_workspace() {
    let hour = Hour::of(10);
    let f = Fixture::charged_to(&hour).await;
    let before = ExecutionId::new();
    f.starts(f.root, 1, before, &f.child).await.unwrap();

    for (closed, word) in [
        (&f.registry.suspended, "suspended"),
        (&f.registry.deleted, "deleted"),
    ] {
        closed.store(true, Ordering::SeqCst);
        let refused = ExecutionId::new();
        let sentence = refusal(f.starts(f.root, 2, refused, &f.child).await);
        assert!(sentence.contains(word), "{sentence}");
        assert!(f.run(refused).await.is_none(), "nothing is recorded");
        assert_eq!(hour.counts(), (1, 1), "a refused child costs nothing");
        // One that is on record already is no new start.
        f.starts(f.root, 3, before, &f.child).await.unwrap();
        closed.store(false, Ordering::SeqCst);
    }

    let after = ExecutionId::new();
    f.starts(f.root, 4, after, &f.child).await.unwrap();
    assert!(f.run(after).await.is_some());
    assert_eq!(hour.counts(), (2, 2));
}

/// A status that cannot be read starts nothing and refuses nothing for good:
/// the worker tells of the child again.
#[tokio::test]
async fn a_child_whose_workspaces_status_cannot_be_read_is_asked_for_again() {
    let hour = Hour::of(10);
    let f = Fixture::charged_to(&hour).await;
    let child = ExecutionId::new();
    f.registry.unread.store(true, Ordering::SeqCst);
    let answer = f.starts(f.root, 1, child, &f.child).await;
    assert!(matches!(answer, Err(IntakeError::Store(_))), "{answer:?}");
    assert!(f.run(child).await.is_none());
    assert_eq!(hour.counts(), (0, 0));

    f.registry.unread.store(false, Ordering::SeqCst);
    assert_eq!(
        f.starts(f.root, 1, child, &f.child).await,
        Ok(Applied::First)
    );
    assert_eq!(hour.counts(), (1, 1));
}

/// Without a store of workflows no child is recorded, and none starts.
#[tokio::test]
async fn a_listener_without_workflows_refuses_a_child() {
    let f = Fixture::new().await;
    let bus = Arc::new(EventBus::new(16));
    let listener = TemporalEventListener::new(bus, f.runs.clone());
    let event: TemporalEventPayload = serde_json::from_value(json!({
        "event_type": "SubworkflowTriggered",
        "execution_id": f.root.to_string(),
        "temporal_sequence_number": 1,
        "timestamp": "2026-12-25T10:00:00.000Z",
        "child_execution_id": ExecutionId::new().to_string(),
        "child_workflow_id": f.child.id.to_string(),
    }))
    .unwrap();
    assert!(listener.handle_event(event).await.is_err());
}

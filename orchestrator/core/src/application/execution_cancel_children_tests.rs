// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A cancel of a run reaches every unfinished run below it: its judge, its
//! output handler's agent, and what those started. Each reads "cancelled",
//! has one end, and its container is ended.

use super::tests::{make_agent, TestVolumeService};
use super::*;
use crate::application::cancelled_run_agents::{
    CancelledRunAgents, LeftRunAgents, RunAgentsCanceller, RunsWithAgentsLeft, RUNS_PER_PASS,
};
use crate::application::cluster::{LeftBelow, OwnedExecutionCanceller};
use crate::application::output_handler_service::{
    OutputHandlerError, OutputHandlerService, StandardOutputHandlerService,
};
use crate::domain::agent::{Agent, ExecutionStrategy, ValidatorSpec};
use crate::domain::events::WorkflowEvent;
use crate::domain::node_config::NodeConfigManifest;
use crate::domain::output_handler::OutputHandlerConfig;
use crate::domain::repository::{AgentRepository, RepositoryError, WorkflowExecutionRepository};
use crate::domain::runtime::{
    AgentRuntime, InstanceId, InstanceStatus, RuntimeConfig as WorkerRuntimeConfig, TaskInput,
    TaskOutput,
};
use crate::domain::tenant::TenantId as CoreTenantId;
use crate::infrastructure::event_bus::EventReceiver;
use crate::infrastructure::repositories::{
    InMemoryAgentRepository, InMemoryExecutionRepository, InMemoryWorkflowExecutionRepository,
};
use crate::infrastructure::workflow_parser::WorkflowParser;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::timeout;

const SOON: Duration = Duration::from_secs(10);

/// Longer than a judge or an output handler waits between two looks at the
/// run it started.
const QUIET: Duration = Duration::from_millis(1500);

/// Containers named by their execution. Those of the `endless` agents work
/// until they are ended; the others answer at once.
#[derive(Default)]
struct Containers {
    endless: Vec<AgentId>,
    agents: Mutex<HashMap<ExecutionId, String>>,
    at_work: Mutex<Vec<ExecutionId>>,
    ended: Mutex<Vec<ExecutionId>>,
}

fn execution_of(instance: &InstanceId) -> ExecutionId {
    ExecutionId(uuid::Uuid::parse_str(instance.as_str()).expect("named by its execution"))
}

#[async_trait]
impl AgentRuntime for Containers {
    async fn spawn(&self, config: WorkerRuntimeConfig) -> Result<InstanceId, RuntimeError> {
        let id = config.execution_id;
        let agent = config.env["AEGIS_AGENT_ID"].clone();
        self.agents.lock().unwrap().insert(id, agent);
        Ok(InstanceId::new(id.0.to_string()))
    }

    async fn execute(
        &self,
        instance: &InstanceId,
        _input: TaskInput,
    ) -> Result<TaskOutput, RuntimeError> {
        let id = execution_of(instance);
        self.at_work.lock().unwrap().push(id);
        let agent = self.agents.lock().unwrap()[&id].clone();
        if self.endless.iter().any(|a| a.0.to_string() == agent) {
            return std::future::pending().await;
        }
        Ok(TaskOutput {
            result: serde_json::Value::String("ok".to_string()),
            logs: Vec::new(),
            tool_calls: Vec::new(),
            exit_code: 0,
            trajectory: vec![],
        })
    }

    async fn terminate(&self, instance: &InstanceId) -> Result<(), RuntimeError> {
        self.ended.lock().unwrap().push(execution_of(instance));
        Ok(())
    }

    async fn status(&self, instance: &InstanceId) -> Result<InstanceStatus, RuntimeError> {
        Ok(InstanceStatus {
            id: instance.clone(),
            state: "running".to_string(),
            uptime_seconds: 0,
            memory_usage_mb: 0,
            cpu_usage_percent: 0.0,
        })
    }
}

/// The real output handler service, given once the service it starts its
/// agents with exists.
#[derive(Default)]
struct Handler(OnceLock<StandardOutputHandlerService>);

#[async_trait]
impl OutputHandlerService for Handler {
    async fn invoke(
        &self,
        config: &OutputHandlerConfig,
        final_output: &str,
        execution_id: Option<&ExecutionId>,
        tenant_id: &TenantId,
        intent: Option<&str>,
        workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<Option<String>, OutputHandlerError> {
        self.0
            .get()
            .expect("the handler service is set")
            .invoke(
                config,
                final_output,
                execution_id,
                tenant_id,
                intent,
                workflow_execution_id,
            )
            .await
    }
}

/// The records in memory, with the faults a test asks for.
#[derive(Default)]
struct Records {
    inner: Arc<InMemoryExecutionRepository>,
    /// The end of these cannot be written.
    unendable: Mutex<Vec<ExecutionId>>,
    /// The first write of the end of each of these fails.
    end_fails_once: Mutex<Vec<ExecutionId>>,
    /// This run is read once the gate is open, from when a run below another
    /// is being recorded.
    held_read: Mutex<Option<(ExecutionId, Arc<Semaphore>)>>,
    /// The end of this run is written once the gate is open.
    held_end: Mutex<Option<(ExecutionId, Arc<Semaphore>)>>,
    /// A run below another is recorded once the gate is open, also when
    /// whoever asked for it has gone meanwhile: a database finishes the
    /// statement it was sent.
    held_start: Mutex<Option<Arc<Semaphore>>>,
    /// A run with no other above it is recorded with this status once the gate
    /// is open.
    held_record: Mutex<Option<(ExecutionStatus, Arc<Semaphore>)>>,
    /// How often the agents of a workflow run were asked for.
    agents_read: AtomicUsize,
    /// This run cannot be read once a run below another is being recorded.
    unreadable: Mutex<Option<ExecutionId>>,
    recording_below: AtomicBool,
    /// A cancel is recorded on these.
    cancel_recorded: Mutex<Vec<ExecutionId>>,
}

async fn opened(gate: &Semaphore) {
    drop(gate.acquire().await.expect("the gate is never closed"));
}

#[async_trait]
impl ExecutionRepository for Records {
    async fn save_for_tenant(
        &self,
        tenant_id: &TenantId,
        execution: &Execution,
    ) -> Result<(), RepositoryError> {
        if execution.hierarchy.parent_execution_id.is_none() {
            let held = self.held_record.lock().unwrap().clone();
            if let Some((status, gate)) = held {
                if status == execution.status {
                    opened(&gate).await;
                }
            }
            return self.inner.save_for_tenant(tenant_id, execution).await;
        }
        let gate = self.held_start.lock().unwrap().clone();
        self.recording_below.store(true, Ordering::SeqCst);
        let (inner, tenant_id) = (self.inner.clone(), tenant_id.clone());
        let execution = execution.clone();
        tokio::spawn(async move {
            if let Some(gate) = gate {
                opened(&gate).await;
            }
            inner.save_for_tenant(&tenant_id, &execution).await
        })
        .await
        .expect("the write ends")
    }

    async fn end_for_tenant(
        &self,
        tenant_id: &TenantId,
        execution: &Execution,
    ) -> Result<bool, RepositoryError> {
        if self.unendable.lock().unwrap().contains(&execution.id) {
            return Err(RepositoryError::Database("no answer".to_string()));
        }
        let fails = {
            let mut once = self.end_fails_once.lock().unwrap();
            let at = once.iter().position(|id| *id == execution.id);
            at.map(|at| once.remove(at)).is_some()
        };
        if fails {
            return Err(RepositoryError::Database("no answer".to_string()));
        }
        let held = self.held_end.lock().unwrap().clone();
        if let Some((id, gate)) = held {
            if id == execution.id {
                opened(&gate).await;
            }
        }
        self.inner.end_for_tenant(tenant_id, execution).await
    }

    async fn find_by_id_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<Option<Execution>, RepositoryError> {
        let unreadable = *self.unreadable.lock().unwrap() == Some(id);
        if unreadable && self.recording_below.load(Ordering::SeqCst) {
            return Err(RepositoryError::Database("no answer".to_string()));
        }
        let held = self.held_read.lock().unwrap().clone();
        if let Some((held, gate)) = held {
            if held == id && self.recording_below.load(Ordering::SeqCst) {
                opened(&gate).await;
            }
        }
        self.inner.find_by_id_for_tenant(tenant_id, id).await
    }

    async fn find_by_agent_for_tenant(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        self.inner
            .find_by_agent_for_tenant(tenant_id, agent_id, limit, offset)
            .await
    }

    async fn find_by_workflow_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_id: crate::domain::workflow::WorkflowId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        self.inner
            .find_by_workflow_for_tenant(tenant_id, workflow_id, limit, offset)
            .await
    }

    async fn find_by_workflow_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
    ) -> Result<Vec<Execution>, RepositoryError> {
        self.agents_read.fetch_add(1, Ordering::SeqCst);
        self.inner
            .find_by_workflow_execution_for_tenant(tenant_id, run)
            .await
    }

    async fn find_recent_for_tenant(
        &self,
        tenant_id: &TenantId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        self.inner
            .find_recent_for_tenant(tenant_id, limit, offset)
            .await
    }

    async fn list_recent_all_paginated(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        self.inner.list_recent_all_paginated(limit, offset).await
    }

    async fn delete_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<(), RepositoryError> {
        self.inner.delete_for_tenant(tenant_id, id).await
    }

    async fn count_by_agent_for_tenant(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
    ) -> Result<i64, RepositoryError> {
        self.inner
            .count_by_agent_for_tenant(tenant_id, agent_id)
            .await
    }

    async fn find_by_id_unscoped(
        &self,
        id: ExecutionId,
    ) -> Result<Option<Execution>, RepositoryError> {
        self.inner.find_by_id_unscoped(id).await
    }

    async fn count_running(&self, tenant_id: &TenantId) -> Result<u64, RepositoryError> {
        self.inner.count_running(tenant_id).await
    }

    async fn unfinished_below_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<Vec<ExecutionId>, RepositoryError> {
        self.inner.unfinished_below_for_tenant(tenant_id, id).await
    }

    async fn cancel_requested(&self, id: ExecutionId) -> Result<bool, RepositoryError> {
        Ok(self.cancel_recorded.lock().unwrap().contains(&id))
    }

    async fn take_unfinished_left_by_earlier_process(
        &self,
    ) -> Result<Vec<Execution>, RepositoryError> {
        self.inner.take_unfinished_left_by_earlier_process().await
    }
}

/// A workflow for a run's record; nothing runs it.
const WORKFLOW: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: one-step
  version: "1.0.0"
spec:
  initial_state: STEP
  states:
    STEP:
      kind: ContainerRun
      name: step
      image: "alpine:3.20"
      command: ["true"]
      transitions: []
"#;

struct Node {
    tenant: CoreTenantId,
    service: Arc<StandardExecutionService>,
    records: Arc<Records>,
    workflow_runs: Arc<InMemoryWorkflowExecutionRepository>,
    containers: Arc<Containers>,
    bus: Arc<EventBus>,
}

async fn node(agents: &[&Agent], endless: &[&Agent]) -> Node {
    let tenant = CoreTenantId::consumer();
    let lifecycle = Arc::new(InMemoryAgentRepository::new());
    for agent in agents {
        lifecycle.save_for_tenant(&tenant, agent).await.unwrap();
    }
    let records = Arc::new(Records::default());
    let workflow_runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
    let bus = Arc::new(EventBus::with_default_capacity());
    let containers = Arc::new(Containers {
        endless: endless.iter().map(|agent| agent.id).collect(),
        ..Default::default()
    });
    let handler = Arc::new(Handler::default());
    let service = StandardExecutionService::new(
        lifecycle.clone(),
        Arc::new(TestVolumeService {
            volumes: HashMap::new(),
        }),
        Arc::new(Supervisor::new(containers.clone())),
        records.clone(),
        bus.clone(),
        Arc::new(NodeConfigManifest::default()),
    )
    .with_output_handler_service(handler.clone())
    .with_workflow_executions(workflow_runs.clone())
    .shared();
    service.set_child_execution_service(service.clone());
    let handles = StandardOutputHandlerService::new(service.clone(), lifecycle, bus.clone());
    assert!(handler.0.set(handles).is_ok(), "set once");
    Node {
        tenant,
        service,
        records,
        workflow_runs,
        containers,
        bus,
    }
}

impl Node {
    fn work(&self) -> ExecutionInput {
        ExecutionInput {
            intent: Some("work".to_string()),
            input: serde_json::json!({ "tenant_id": self.tenant.as_str() }),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        }
    }

    async fn start(&self, agent: &Agent) -> ExecutionId {
        self.service
            .start_execution(agent.id, self.work(), "test-ctx".to_string(), None)
            .await
            .unwrap()
    }

    /// A run on record with `status`, which no supervisor runs.
    async fn on_record(&self, status: ExecutionStatus) -> ExecutionId {
        self.on_record_in(None, status).await
    }

    /// The same, of the workflow run `workflow_run`.
    async fn on_record_in(
        &self,
        workflow_run: Option<ExecutionId>,
        status: ExecutionStatus,
    ) -> ExecutionId {
        let context = "aegis-system-operator".to_string();
        let work = self.work_in(workflow_run);
        let mut run = Execution::new(AgentId::new(), work, 1, context);
        run.tenant_id = self.tenant.clone();
        run.start();
        run.status = status;
        self.records
            .save_for_tenant(&self.tenant, &run)
            .await
            .unwrap();
        run.id
    }

    /// A running run on record below `above`, which no supervisor runs.
    async fn on_record_below(&self, above: ExecutionId) -> ExecutionId {
        let above = self.records.find_by_id_unscoped(above).await.unwrap();
        let above = above.expect("on record");
        let mut run = Execution::new_child(AgentId::new(), self.work(), 1, &above).unwrap();
        run.start();
        self.records
            .save_for_tenant(&self.tenant, &run)
            .await
            .unwrap();
        run.id
    }

    /// The input of work a state of `workflow_run` starts.
    fn work_in(&self, workflow_run: Option<ExecutionId>) -> ExecutionInput {
        ExecutionInput {
            workflow_execution_id: workflow_run.map(|run| run.0),
            ..self.work()
        }
    }

    /// A workflow run on record with `status`.
    async fn workflow_run(&self, status: ExecutionStatus) -> ExecutionId {
        let workflow = WorkflowParser::parse_yaml(WORKFLOW).unwrap();
        let mut run = crate::domain::workflow::WorkflowExecution::new(
            &workflow,
            ExecutionId::new(),
            serde_json::json!({}),
            "test-ctx".to_string(),
        );
        run.tenant_id = self.tenant.clone();
        run.status = status;
        self.workflow_runs
            .save_for_tenant(&self.tenant, &run)
            .await
            .unwrap();
        run.id
    }

    /// Holds the end of `id` until the gate this answers is open.
    fn hold_end(&self, id: ExecutionId) -> Arc<Semaphore> {
        let gate = Arc::new(Semaphore::new(0));
        *self.records.held_end.lock().unwrap() = Some((id, gate.clone()));
        gate
    }

    /// The status `id` ends with.
    async fn ended(&self, id: ExecutionId) -> ExecutionStatus {
        timeout(SOON, async {
            loop {
                let record = self.records.find_by_id_unscoped(id).await.unwrap().unwrap();
                if record.is_completed() {
                    return record.status;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the run ends")
    }

    async fn start_below(&self, parent: ExecutionId, agent: &Agent) -> Result<ExecutionId> {
        self.service
            .start_child_execution(agent.id, self.work(), parent)
            .await
    }

    /// Waits until a run below another is being recorded.
    async fn recording_below(&self) {
        timeout(SOON, async {
            while !self.records.recording_below.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a run below is being recorded");
    }

    /// The run below `parent`, once it is on record.
    async fn recorded_below(&self, parent: ExecutionId) -> ExecutionId {
        timeout(SOON, async {
            loop {
                let recent = self
                    .records
                    .find_recent_for_tenant(&self.tenant, 10, 0)
                    .await
                    .unwrap();
                let below = |e: &&Execution| e.hierarchy.parent_execution_id == Some(parent);
                if let Some(found) = recent.iter().find(below) {
                    return found.id;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a run below is on record")
    }

    /// Waits until the container of `id` is at work.
    async fn at_work(&self, id: ExecutionId) {
        timeout(SOON, async {
            while !self.containers.at_work.lock().unwrap().contains(&id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the run is at work");
    }

    async fn cancel(&self, id: ExecutionId) {
        self.service
            .cancel_execution_for_tenant(&self.tenant, id)
            .await
            .unwrap();
    }

    async fn status(&self, id: ExecutionId) -> ExecutionStatus {
        let record = self.records.find_by_id_unscoped(id).await.unwrap();
        record.expect("on record").status
    }

    async fn completed(&self, id: ExecutionId) {
        timeout(SOON, async {
            while self.status(id).await != ExecutionStatus::Completed {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the run completes");
    }

    /// The run below `parent` whose container is at work.
    async fn at_work_below(&self, parent: ExecutionId) -> ExecutionId {
        timeout(SOON, async {
            loop {
                let at_work = self.containers.at_work.lock().unwrap().clone();
                for id in at_work {
                    let record = self.records.find_by_id_unscoped(id).await.unwrap().unwrap();
                    if record.hierarchy.parent_execution_id == Some(parent) {
                        return id;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a run below is at work")
    }

    fn container_ended(&self, id: ExecutionId) -> bool {
        self.containers.ended.lock().unwrap().contains(&id)
    }
}

/// The ends told on the bus so far, by run, once nothing more comes.
async fn ends_told(receiver: &mut EventReceiver) -> HashMap<ExecutionId, Vec<&'static str>> {
    let mut told: HashMap<_, Vec<_>> = HashMap::new();
    while let Ok(Ok(event)) = timeout(QUIET, receiver.recv()).await {
        let DomainEvent::Execution(event) = event else {
            continue;
        };
        let (name, of) = match event {
            ExecutionEvent::ExecutionCompleted { execution_id, .. } => ("completed", execution_id),
            ExecutionEvent::ExecutionFailed { execution_id, .. } => ("failed", execution_id),
            ExecutionEvent::ExecutionTimedOut { execution_id, .. } => ("timed out", execution_id),
            ExecutionEvent::ExecutionCancelled { execution_id, .. } => ("cancelled", execution_id),
            _ => continue,
        };
        told.entry(of).or_default().push(name);
    }
    told
}

/// The judge of a cancelled run is cancelled with it, and no second judge is
/// started in its place.
#[tokio::test]
async fn a_cancel_reaches_the_judge_at_work() {
    let mut worker = make_agent("worker", None, None);
    worker.manifest.spec.execution = Some(ExecutionStrategy {
        validation: Some(vec![ValidatorSpec::Semantic {
            judge_agent: "output-judge".to_string(),
            criteria: "the output answers the task".to_string(),
            min_score: 0.7,
            min_confidence: 0.0,
            timeout_seconds: 60,
        }]),
        ..Default::default()
    });
    let judge = make_agent("output-judge", Some("judge"), None);
    let node = node(&[&worker, &judge], &[&judge]).await;
    let mut receiver = node.bus.subscribe();

    let run = node.start(&worker).await;
    let judging = node.at_work_below(run).await;
    node.cancel(run).await;

    let told = ends_told(&mut receiver).await;
    assert_eq!(
        told,
        HashMap::from([(run, vec!["cancelled"]), (judging, vec!["cancelled"])])
    );
    for id in [run, judging] {
        assert_eq!(node.status(id).await, ExecutionStatus::Cancelled);
        assert!(node.container_ended(id), "the container of {id} goes on");
    }
    assert_eq!(
        *node.containers.at_work.lock().unwrap(),
        [run, judging],
        "nothing more was started"
    );
}

/// The agent of a cancelled run's output handler is cancelled with it, and
/// the run has one end.
#[tokio::test]
async fn a_cancel_reaches_the_output_handlers_agent_at_work() {
    let mut worker = make_agent("worker", None, None);
    worker.manifest.spec.output_handler = Some(OutputHandlerConfig::Agent {
        agent_id: "reporter".to_string(),
        input_template: None,
        timeout_seconds: None,
        required: true,
    });
    let reporter = make_agent("reporter", None, None);
    let node = node(&[&worker, &reporter], &[&reporter]).await;
    let mut receiver = node.bus.subscribe();

    let run = node.start(&worker).await;
    let reporting = node.at_work_below(run).await;
    node.cancel(run).await;

    let told = ends_told(&mut receiver).await;
    assert_eq!(
        told,
        HashMap::from([(run, vec!["cancelled"]), (reporting, vec!["cancelled"])])
    );
    for id in [run, reporting] {
        assert_eq!(node.status(id).await, ExecutionStatus::Cancelled);
    }
    assert!(node.container_ended(reporting));
}

/// Every unfinished run below is cancelled, also below one that has ended; a
/// finished one keeps its end, and another run's children go on.
#[tokio::test]
async fn a_cancel_reaches_every_unfinished_run_below_and_no_other() {
    let slow = make_agent("slow", None, None);
    let quick = make_agent("quick", None, None);
    let node = node(&[&slow, &quick], &[&slow]).await;
    let mut receiver = node.bus.subscribe();
    let run = node.on_record(ExecutionStatus::Running).await;
    let other = node.on_record(ExecutionStatus::Running).await;

    let child = node.start_below(run, &slow).await.unwrap();
    let childs_child = node.start_below(child, &slow).await.unwrap();
    let finished = node.start_below(run, &quick).await.unwrap();
    node.completed(finished).await;
    let below_finished = node.start_below(finished, &slow).await.unwrap();
    let others_child = node.start_below(other, &slow).await.unwrap();
    for parent in [run, child, finished, other] {
        node.at_work_below(parent).await;
    }
    node.cancel(run).await;

    let told = ends_told(&mut receiver).await;
    let cancelled = [run, child, childs_child, below_finished];
    let mut expected: HashMap<_, _> = cancelled.map(|id| (id, vec!["cancelled"])).into();
    expected.insert(finished, vec!["completed"]);
    assert_eq!(told, expected);
    for id in [child, childs_child, below_finished] {
        assert_eq!(node.status(id).await, ExecutionStatus::Cancelled);
        assert!(node.container_ended(id), "the container of {id} goes on");
    }
    assert_eq!(node.status(finished).await, ExecutionStatus::Completed);
    assert_eq!(node.status(others_child).await, ExecutionStatus::Running);
    assert!(!node.container_ended(others_child));
}

/// Nothing more is started below a cancelled run.
#[tokio::test]
async fn a_cancelled_run_starts_no_run_below_it() {
    let agent = make_agent("worker", None, None);
    let node = node(&[&agent], &[]).await;
    let run = node.on_record(ExecutionStatus::Cancelled).await;

    let refused = node
        .start_below(run, &agent)
        .await
        .expect_err("the start is refused");

    assert!(refused.to_string().contains("was cancelled"), "{refused}");
    let recorded = node
        .records
        .find_recent_for_tenant(&node.tenant, 10, 0)
        .await
        .unwrap();
    assert_eq!(recorded.len(), 1, "only the cancelled run is on record");
}

/// A run below that cannot be cancelled is named and keeps no other from its
/// cancel; asking again tries it again.
#[tokio::test]
async fn a_run_below_that_cannot_be_cancelled_is_named_and_can_be_tried_again() {
    let slow = make_agent("slow", None, None);
    let node = node(&[&slow], &[&slow]).await;
    let run = node.on_record(ExecutionStatus::Running).await;
    let stuck = node.start_below(run, &slow).await.unwrap();
    let other = node.start_below(run, &slow).await.unwrap();
    node.records.unendable.lock().unwrap().push(stuck);

    let error = node
        .service
        .cancel_execution_for_tenant(&node.tenant, run)
        .await
        .expect_err("one run goes on");

    let left = LeftBelow {
        execution_id: run,
        left: vec![stuck],
    };
    assert_eq!(error.downcast_ref::<LeftBelow>(), Some(&left), "{error}");
    assert_eq!(node.status(run).await, ExecutionStatus::Cancelled);
    assert_eq!(node.status(other).await, ExecutionStatus::Cancelled);
    assert_eq!(node.status(stuck).await, ExecutionStatus::Running);

    node.records.unendable.lock().unwrap().clear();
    node.cancel(run).await;
    assert_eq!(node.status(stuck).await, ExecutionStatus::Cancelled);
}

/// A cancelled run whose own end cannot be written keeps no run below it at
/// work; the error names the run, and asking again writes its end.
#[tokio::test]
async fn a_run_whose_end_cannot_be_written_still_has_the_runs_below_it_cancelled() {
    let slow = make_agent("slow", None, None);
    let node = node(&[&slow], &[&slow]).await;
    let run = node.on_record(ExecutionStatus::Running).await;
    let child = node.start_below(run, &slow).await.unwrap();
    node.records.end_fails_once.lock().unwrap().push(run);

    let error = node
        .service
        .cancel_execution_for_tenant(&node.tenant, run)
        .await
        .expect_err("the run's end was not written");

    assert_eq!(node.status(child).await, ExecutionStatus::Cancelled);
    assert_eq!(node.status(run).await, ExecutionStatus::Running);
    assert!(error.to_string().contains(&run.to_string()), "{error}");
    assert!(!error.is::<LeftBelow>(), "the run's end is not on record");

    node.cancel(run).await;
    assert_eq!(node.status(run).await, ExecutionStatus::Cancelled);
}

/// When neither the run's own end nor that of one below it can be written, the
/// error names both.
#[tokio::test]
async fn a_run_whose_end_cannot_be_written_names_the_runs_left_below_it() {
    let slow = make_agent("slow", None, None);
    let node = node(&[&slow], &[&slow]).await;
    let run = node.on_record(ExecutionStatus::Running).await;
    let stuck = node.start_below(run, &slow).await.unwrap();
    let other = node.start_below(run, &slow).await.unwrap();
    node.records.unendable.lock().unwrap().extend([run, stuck]);

    let error = node
        .service
        .cancel_execution_for_tenant(&node.tenant, run)
        .await
        .expect_err("the run's end was not written")
        .to_string();

    assert!(error.contains(&run.to_string()), "{error}");
    assert!(error.contains(&stuck.to_string()), "{error}");
    assert!(!error.contains(&other.to_string()), "{error}");
}

/// A run that was told to stop starts nothing more below it, also while its
/// record does not read "cancelled" because its end could not be written.
#[tokio::test]
async fn nothing_starts_below_a_stopped_run_whose_end_is_not_on_record() {
    let slow = make_agent("slow", None, None);
    let node = node(&[&slow], &[&slow]).await;
    let run = node.start(&slow).await;
    node.at_work(run).await;
    node.records.unendable.lock().unwrap().push(run);
    node.service
        .cancel_execution_for_tenant(&node.tenant, run)
        .await
        .expect_err("the run's end was not written");
    assert_eq!(node.status(run).await, ExecutionStatus::Running);

    let refused = node
        .start_below(run, &slow)
        .await
        .expect_err("the start is refused");

    assert!(refused.to_string().contains("was cancelled"), "{refused}");
    assert_eq!(*node.containers.at_work.lock().unwrap(), [run]);
}

/// The same for a run that was already being recorded when the one above it
/// was told to stop: it is cancelled and does not go to work.
#[tokio::test]
async fn a_run_recorded_while_the_one_above_is_stopped_does_not_go_to_work() {
    let slow = make_agent("slow", None, None);
    let node = node(&[&slow], &[&slow]).await;
    let run = node.start(&slow).await;
    node.at_work(run).await;
    node.records.unendable.lock().unwrap().push(run);
    let gate = Arc::new(Semaphore::new(0));
    *node.records.held_start.lock().unwrap() = Some(gate.clone());
    let (service, agent, input) = (node.service.clone(), slow.id, node.work());
    let starting =
        tokio::spawn(async move { service.start_child_execution(agent, input, run).await });
    node.recording_below().await;
    node.service
        .cancel_execution_for_tenant(&node.tenant, run)
        .await
        .expect_err("the run's end was not written");

    gate.add_permits(1);

    let below = starting.await.unwrap().unwrap();
    assert_eq!(node.ended(below).await, ExecutionStatus::Cancelled);
    assert_eq!(*node.containers.at_work.lock().unwrap(), [run]);
}

/// A run below whose cancel takes long keeps no other waiting.
#[tokio::test]
async fn a_slow_cancel_below_keeps_no_other_waiting() {
    let slow = make_agent("slow", None, None);
    let node = node(&[&slow], &[&slow]).await;
    let run = node.on_record(ExecutionStatus::Running).await;
    let first = node.start_below(run, &slow).await.unwrap();
    let second = node.start_below(run, &slow).await.unwrap();
    let gate = node.hold_end(first);
    let (service, tenant) = (node.service.clone(), node.tenant.clone());
    let cancel =
        tokio::spawn(async move { service.cancel_execution_for_tenant(&tenant, run).await });

    // The second's supervisor writes no end by itself: only a cancel of it
    // does.
    assert_eq!(node.ended(second).await, ExecutionStatus::Cancelled);
    assert_eq!(node.status(first).await, ExecutionStatus::Running);
    gate.add_permits(1);

    cancel.await.unwrap().unwrap();
    assert_eq!(node.status(first).await, ExecutionStatus::Cancelled);
}

/// A start whose caller gives up once the run is on record is finished all the
/// same: no record reads "running" that nobody runs.
#[tokio::test]
async fn a_start_given_up_leaves_no_run_nobody_runs() {
    let quick = make_agent("quick", None, None);
    let node = node(&[&quick], &[]).await;
    let run = node.on_record(ExecutionStatus::Running).await;
    let gate = Arc::new(Semaphore::new(0));
    *node.records.held_read.lock().unwrap() = Some((run, gate.clone()));

    // The start is dropped as soon as the run below is being recorded.
    tokio::select! {
        _ = node.start_below(run, &quick) => panic!("the read of the parent is held"),
        () = node.recording_below() => {}
    }
    gate.add_permits(1);

    let below = node.recorded_below(run).await;
    assert_eq!(node.ended(below).await, ExecutionStatus::Completed);
    assert_eq!(*node.containers.at_work.lock().unwrap(), [below]);
}

/// A caller that gives up waiting cuts no cancel short: every run below is
/// cancelled all the same.
#[tokio::test]
async fn a_caller_that_gives_up_leaves_no_cancel_half_done() {
    let slow = make_agent("slow", None, None);
    let node = node(&[&slow], &[&slow]).await;
    let run = node.on_record(ExecutionStatus::Running).await;
    let first = node.start_below(run, &slow).await.unwrap();
    let second = node.start_below(run, &slow).await.unwrap();
    let gate = node.hold_end(first);

    let cancel = node.service.cancel_execution_for_tenant(&node.tenant, run);
    let gave_up = timeout(Duration::from_millis(300), cancel).await;
    assert!(gave_up.is_err(), "the first run's cancel is held");
    gate.add_permits(1);

    for id in [first, second] {
        assert_eq!(node.ended(id).await, ExecutionStatus::Cancelled);
    }
}

/// A run started below one whose own cancel is still under way is cancelled
/// too, although it was not there when the cancel began.
#[tokio::test]
async fn a_run_started_while_the_cancel_works_is_cancelled_too() {
    let slow = make_agent("slow", None, None);
    let node = node(&[&slow], &[&slow]).await;
    let run = node.on_record(ExecutionStatus::Running).await;
    // With no supervisor here, nothing but its record says that it is stopped.
    let child = node.on_record_below(run).await;
    let gate = node.hold_end(child);
    let (service, tenant) = (node.service.clone(), node.tenant.clone());
    let cancel =
        tokio::spawn(async move { service.cancel_execution_for_tenant(&tenant, run).await });
    assert_eq!(node.ended(run).await, ExecutionStatus::Cancelled);

    let late = node.start_below(child, &slow).await.unwrap();
    gate.add_permits(1);

    cancel.await.unwrap().unwrap();
    for id in [child, late] {
        assert_eq!(node.ended(id).await, ExecutionStatus::Cancelled);
    }
}

/// A cancel that comes while the output handler's agent is being recorded
/// leaves no record that reads "running" and that nobody runs.
#[tokio::test]
async fn a_cancel_during_the_start_of_the_handlers_agent_leaves_no_run_nobody_runs() {
    let mut worker = make_agent("worker", None, None);
    worker.manifest.spec.output_handler = Some(OutputHandlerConfig::Agent {
        agent_id: "reporter".to_string(),
        input_template: None,
        timeout_seconds: None,
        required: true,
    });
    let reporter = make_agent("reporter", None, None);
    let node = node(&[&worker, &reporter], &[&reporter]).await;
    let gate = Arc::new(Semaphore::new(0));
    *node.records.held_start.lock().unwrap() = Some(gate.clone());

    let run = node.start(&worker).await;
    node.recording_below().await;
    node.cancel(run).await;
    gate.add_permits(1);

    let below = node.recorded_below(run).await;
    assert_eq!(node.ended(below).await, ExecutionStatus::Cancelled);
    assert_eq!(node.status(run).await, ExecutionStatus::Cancelled);
    assert_eq!(*node.containers.at_work.lock().unwrap(), [run]);
}

/// A run whose parent can no longer be read does not start: nobody could say
/// whether the parent was cancelled.
#[tokio::test]
async fn nothing_starts_below_a_run_that_cannot_be_read() {
    let agent = make_agent("worker", None, None);
    let node = node(&[&agent], &[]).await;
    let run = node.on_record(ExecutionStatus::Running).await;
    *node.records.unreadable.lock().unwrap() = Some(run);

    let below = node.start_below(run, &agent).await.unwrap();

    assert_eq!(node.ended(below).await, ExecutionStatus::Failed);
    assert!(node.containers.at_work.lock().unwrap().is_empty());
}

/// A forwarded cancel of a run that ended meanwhile still reaches what is
/// unfinished below it.
#[tokio::test]
async fn a_forwarded_cancel_of_an_ended_run_reaches_the_runs_below() {
    let slow = make_agent("slow", None, None);
    let node = node(&[&slow], &[&slow]).await;
    let run = node.on_record(ExecutionStatus::Completed).await;
    let below = node.start_below(run, &slow).await.unwrap();

    let accepted = node.service.cancel_if_owned(&node.tenant, run).await;

    assert!(accepted.unwrap(), "the run had ended");
    assert_eq!(node.status(run).await, ExecutionStatus::Completed);
    assert_eq!(node.ended(below).await, ExecutionStatus::Cancelled);
}

/// The agents of a cancelled workflow run are cancelled, an output handler's
/// that has no parent and one whose parent has completed included, with what
/// they started; a finished one and another run's go on as they were.
#[tokio::test]
async fn a_cancelled_workflow_runs_agents_are_cancelled() {
    let slow = make_agent("slow", None, None);
    let node = node(&[&slow], &[&slow]).await;
    let cancelled = node.workflow_run(ExecutionStatus::Cancelled).await;
    let other = node.workflow_run(ExecutionStatus::Running).await;
    let rootless = node
        .on_record_in(Some(cancelled), ExecutionStatus::Running)
        .await;
    let started = node.start_below(rootless, &slow).await.unwrap();
    let finished = node
        .on_record_in(Some(cancelled), ExecutionStatus::Completed)
        .await;
    let mut handlers = node.records.find_by_id_unscoped(rootless).await.unwrap();
    let handlers = handlers.as_mut().unwrap();
    handlers.id = ExecutionId::new();
    handlers.hierarchy.parent_execution_id = Some(finished);
    node.records
        .save_for_tenant(&node.tenant, handlers)
        .await
        .unwrap();
    let others = node
        .on_record_in(Some(other), ExecutionStatus::Running)
        .await;
    let agents = Arc::new(CancelledRunAgents::new(
        node.service.clone(),
        node.records.clone(),
        node.workflow_runs.clone(),
    ));
    let listening = agents.listen(&node.bus);

    node.bus
        .publish_workflow_event(WorkflowEvent::WorkflowExecutionCancelled {
            execution_id: cancelled,
            cancelled_at: Utc::now(),
        });

    for id in [rootless, started, handlers.id] {
        assert_eq!(node.ended(id).await, ExecutionStatus::Cancelled);
    }
    assert_eq!(node.status(finished).await, ExecutionStatus::Completed);
    assert_eq!(node.status(others).await, ExecutionStatus::Running);
    listening.abort();
}

/// An agent of a cancelled workflow run that could not be cancelled is tried
/// again when the run's agents are cancelled again.
#[tokio::test]
async fn an_agent_left_by_a_cancelled_workflow_run_is_tried_again() {
    let node = node(&[], &[]).await;
    let cancelled = node.workflow_run(ExecutionStatus::Cancelled).await;
    let agent = node
        .on_record_in(Some(cancelled), ExecutionStatus::Running)
        .await;
    node.records.end_fails_once.lock().unwrap().push(agent);
    let agents = CancelledRunAgents::new(
        node.service.clone(),
        node.records.clone(),
        node.workflow_runs.clone(),
    );

    assert_eq!(agents.cancel_agents_of(cancelled).await, 0);
    assert_eq!(node.status(agent).await, ExecutionStatus::Running);
    assert_eq!(agents.cancel_agents_of(cancelled).await, 1);
    assert_eq!(node.status(agent).await, ExecutionStatus::Cancelled);
}

/// Ended workflow runs with an unfinished agent, in the order of their
/// ids. `None` is a store that does not answer.
struct Left(Mutex<Option<Vec<uuid::Uuid>>>);

#[async_trait]
impl RunsWithAgentsLeft for Left {
    async fn left(
        &self,
        after: Option<uuid::Uuid>,
        limit: usize,
    ) -> anyhow::Result<Vec<uuid::Uuid>> {
        let runs = self.0.lock().unwrap().clone();
        let runs = runs.ok_or_else(|| anyhow::anyhow!("no answer"))?;
        let later = runs.into_iter().filter(|run| Some(*run) > after);
        Ok(later.take(limit).collect())
    }
}

/// ITEM-695: the end of a cancelled workflow run was told to nobody. Its
/// agent is found by the records and cancelled.
#[tokio::test]
async fn an_agent_of_a_run_whose_cancel_nobody_heard_is_cancelled() {
    let node = node(&[], &[]).await;
    let cancelled = node.workflow_run(ExecutionStatus::Cancelled).await;
    let agent = node
        .on_record_in(Some(cancelled), ExecutionStatus::Running)
        .await;
    let agents = CancelledRunAgents::new(
        node.service.clone(),
        node.records.clone(),
        node.workflow_runs.clone(),
    );
    let left = LeftRunAgents::new(
        Arc::new(Left(Mutex::new(Some(vec![cancelled.0])))),
        Arc::new(agents),
    );

    left.pass().await;

    assert_eq!(node.status(agent).await, ExecutionStatus::Cancelled);
}

/// An agent still at work when its workflow run has failed is found by the
/// records and cancelled. Its record and the end told on the bus say why; one
/// of a cancelled run says nothing more than that (ITEM-695).
#[tokio::test]
async fn an_agent_left_by_a_failed_workflow_run_is_cancelled_and_says_why() {
    let node = node(&[], &[]).await;
    let failed = node.workflow_run(ExecutionStatus::Failed).await;
    let cancelled = node.workflow_run(ExecutionStatus::Cancelled).await;
    let of_failed = node
        .on_record_in(Some(failed), ExecutionStatus::Running)
        .await;
    let of_cancelled = node
        .on_record_in(Some(cancelled), ExecutionStatus::Running)
        .await;
    let mut runs = vec![failed.0, cancelled.0];
    runs.sort();
    let agents = CancelledRunAgents::new(
        node.service.clone(),
        node.records.clone(),
        node.workflow_runs.clone(),
    );
    let left = LeftRunAgents::new(Arc::new(Left(Mutex::new(Some(runs)))), Arc::new(agents));
    let mut receiver = node.bus.subscribe();

    left.pass().await;

    let why = crate::domain::execution::WORKFLOW_RUN_FAILED_CANCEL_REASON;
    for (agent, error) in [(of_failed, Some(why)), (of_cancelled, None)] {
        let record = node.records.find_by_id_unscoped(agent).await.unwrap();
        let record = record.expect("on record");
        assert_eq!(record.status, ExecutionStatus::Cancelled);
        assert_eq!(record.error.as_deref(), error);
    }
    let mut told = HashMap::new();
    while let Ok(Ok(event)) = timeout(QUIET, receiver.recv()).await {
        if let DomainEvent::Execution(ExecutionEvent::ExecutionCancelled {
            execution_id,
            reason,
            ..
        }) = event
        {
            told.insert(execution_id, reason);
        }
    }
    let expected = HashMap::from([(of_failed, Some(why.to_string())), (of_cancelled, None)]);
    assert_eq!(told, expected);
}

/// The same when the agent's supervisor, told to stop, writes the end before
/// the cancel does.
#[tokio::test]
async fn an_end_written_by_the_supervisor_says_that_the_workflow_run_had_failed() {
    let node = node(&[], &[]).await;
    let failed = node.workflow_run(ExecutionStatus::Failed).await;
    let agent = node
        .on_record_in(Some(failed), ExecutionStatus::Running)
        .await;

    end_cancelled(
        &*node.records,
        Some(&*node.workflow_runs),
        &node.bus,
        &node.tenant,
        agent,
        "Cancelled",
    )
    .await;

    let record = node.records.find_by_id_unscoped(agent).await.unwrap();
    let record = record.expect("on record");
    assert_eq!(record.status, ExecutionStatus::Cancelled);
    assert_eq!(
        record.error.as_deref(),
        Some(crate::domain::execution::WORKFLOW_RUN_FAILED_CANCEL_REASON)
    );
}

/// Notes the runs whose agents it is asked to cancel, and cancels none.
#[derive(Default)]
struct Asked(Mutex<Vec<uuid::Uuid>>);

#[async_trait]
impl RunAgentsCanceller for Asked {
    async fn cancel_agents_of(&self, run: ExecutionId) -> usize {
        self.0.lock().unwrap().push(run.0);
        0
    }
}

/// One pass asks for a bounded number of runs. The next goes on after them,
/// so runs whose agents cannot be cancelled keep no other waiting, and once
/// all were asked for it begins again.
#[tokio::test]
async fn the_passes_over_left_agents_are_bounded_and_reach_every_run() {
    let mut runs: Vec<_> = (0..RUNS_PER_PASS + 2)
        .map(|_| uuid::Uuid::new_v4())
        .collect();
    runs.sort();
    let store = Arc::new(Left(Mutex::new(Some(runs.clone()))));
    let asked = Arc::new(Asked::default());
    let left = LeftRunAgents::new(store.clone(), asked.clone());
    let pass = || async {
        left.pass().await;
        let mut asked = std::mem::take(&mut *asked.0.lock().unwrap());
        asked.sort();
        asked
    };

    assert_eq!(pass().await, runs[..RUNS_PER_PASS]);
    *store.0.lock().unwrap() = None;
    assert!(pass().await.is_empty(), "the store did not answer");
    *store.0.lock().unwrap() = Some(runs.clone());
    assert_eq!(pass().await, runs[RUNS_PER_PASS..]);
    assert_eq!(pass().await, runs[..RUNS_PER_PASS]);
}

/// Two cancels of a workflow run at the same time are one pass over its
/// agents, on which both wait; a later one is a pass of its own.
#[tokio::test]
async fn two_cancels_of_a_workflow_run_at_once_ask_for_its_agents_once() {
    let node = node(&[], &[]).await;
    let cancelled = node.workflow_run(ExecutionStatus::Cancelled).await;
    let agent = node
        .on_record_in(Some(cancelled), ExecutionStatus::Running)
        .await;
    let gate = node.hold_end(agent);
    let agents = Arc::new(CancelledRunAgents::new(
        node.service.clone(),
        node.records.clone(),
        node.workflow_runs.clone(),
    ));
    let ask = || {
        let agents = agents.clone();
        tokio::spawn(async move { agents.cancel_agents_of(cancelled).await })
    };

    let (first, second) = (ask(), ask());
    tokio::time::sleep(QUIET).await;
    assert_eq!(node.records.agents_read.load(Ordering::SeqCst), 1);
    assert!(!first.is_finished() && !second.is_finished());
    gate.add_permits(1);

    assert_eq!((first.await.unwrap(), second.await.unwrap()), (1, 1));
    assert_eq!(node.status(agent).await, ExecutionStatus::Cancelled);
    assert_eq!(agents.cancel_agents_of(cancelled).await, 0);
    assert_eq!(node.records.agents_read.load(Ordering::SeqCst), 2);
}

/// Nothing starts in a workflow run that was cancelled, below an agent of it
/// or on its own.
#[tokio::test]
async fn nothing_starts_in_a_cancelled_workflow_run() {
    let agent = make_agent("worker", None, None);
    let node = node(&[&agent], &[]).await;
    let cancelled = node.workflow_run(ExecutionStatus::Cancelled).await;
    let step = node
        .on_record_in(Some(cancelled), ExecutionStatus::Completed)
        .await;

    let below = node
        .service
        .start_child_execution(agent.id, node.work_in(Some(cancelled)), step)
        .await
        .unwrap();
    assert_eq!(node.ended(below).await, ExecutionStatus::Cancelled);

    let context = "test-ctx".to_string();
    let refused = node
        .service
        .start_execution(agent.id, node.work_in(Some(cancelled)), context, None)
        .await
        .expect_err("the start is refused");
    assert!(refused.to_string().contains("was cancelled"), "{refused}");
    assert!(node.containers.at_work.lock().unwrap().is_empty());
}

impl Node {
    /// Holds each record of a run with `status` until the gate this answers
    /// is open.
    fn hold_record(&self, status: ExecutionStatus) -> Arc<Semaphore> {
        let gate = Arc::new(Semaphore::new(0));
        *self.records.held_record.lock().unwrap() = Some((status, gate.clone()));
        gate
    }

    /// Starts `id` in a task of its own, and waits until it is under way.
    async fn starting(
        &self,
        id: ExecutionId,
        agent: &Agent,
    ) -> tokio::task::JoinHandle<Result<ExecutionId>> {
        let (service, agent, input) = (self.service.clone(), agent.id, self.work());
        let start = tokio::spawn(async move {
            let context = "test-ctx".to_string();
            service
                .start_execution_with_id(id, agent, input, context, None)
                .await
        });
        timeout(SOON, async {
            while !self.service.starting.iter().any(|s| s.value().0 == id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the run is being started");
        start
    }
}

/// A run that was accepted just before the node stops is on no list of
/// running runs yet. The stop waits for it, and starts no other
/// (aegis-architecture ITEM-501).
#[tokio::test]
async fn a_stopping_node_waits_for_a_run_it_is_still_starting() {
    let quick = make_agent("quick", None, None);
    let node = node(&[&quick], &[]).await;
    let gate = node.hold_record(ExecutionStatus::Pending);
    let id = ExecutionId::new();
    let start = node.starting(id, &quick).await;

    let service = node.service.clone();
    let stop = tokio::spawn(async move { service.drain(SOON).await });
    timeout(SOON, async {
        while !node.service.draining.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the stop begins");
    let context = "test-ctx".to_string();
    let refused = node
        .service
        .start_execution(quick.id, node.work(), context, None)
        .await
        .expect_err("a stopping node starts no other run");
    assert!(refused.downcast_ref::<NodeDraining>().is_some());
    tokio::time::sleep(QUIET).await;
    assert!(!stop.is_finished(), "the stop left a run it had accepted");

    gate.add_permits(1);
    assert_eq!(start.await.unwrap().unwrap(), id);
    let outcome = timeout(SOON, stop).await.expect("the stop ends").unwrap();
    assert_eq!(
        outcome,
        DrainOutcome {
            ended_by_themselves: 1,
            ended_by_drain: 0
        }
    );
    node.completed(id).await;
    assert!(node.service.starting.is_empty());
}

/// A start that outlasts the time of the stop is ended as the runs at work
/// are, for another node to take, and goes no further.
#[tokio::test]
async fn a_start_that_outlasts_the_stop_is_ended_and_goes_no_further() {
    let quick = make_agent("quick", None, None);
    let node = node(&[&quick], &[]).await;
    // Recorded, and not yet with its supervisor.
    let gate = node.hold_record(ExecutionStatus::Running);
    let id = ExecutionId::new();
    let start = node.starting(id, &quick).await;
    timeout(SOON, async {
        let recorded = || node.records.find_by_id_unscoped(id);
        while recorded().await.unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the run is on record");

    let outcome = node.service.drain(Duration::from_millis(300)).await;

    assert_eq!(
        outcome,
        DrainOutcome {
            ended_by_themselves: 0,
            ended_by_drain: 1
        }
    );
    gate.add_permits(1);
    let _ = start.await.unwrap();
    tokio::time::sleep(QUIET).await;
    let record = node.records.find_by_id_unscoped(id).await.unwrap().unwrap();
    assert_eq!(record.status, ExecutionStatus::Failed);
    assert_eq!(
        record.error.as_deref(),
        Some(crate::domain::execution::NODE_DRAINED_FAILURE_REASON)
    );
    assert!(node.containers.at_work.lock().unwrap().is_empty());
}

/// A start that had recorded nothing when the time of the stop was up is told
/// to stop, and is not counted as a run the stop ended.
#[tokio::test]
async fn a_start_with_no_record_at_the_end_of_the_stop_is_told_to_stop() {
    let quick = make_agent("quick", None, None);
    let node = node(&[&quick], &[]).await;
    let starting = Starting::begin(&node.service.starting, ExecutionId::new());

    let outcome = node.service.drain(Duration::from_millis(300)).await;

    assert_eq!(outcome.ended_by_drain, 0);
    assert!(starting.token.is_cancelled());
    drop(starting);
    assert!(node.service.starting.is_empty());
}

#[path = "execution_ends_below_tests.rs"]
mod ends_below;

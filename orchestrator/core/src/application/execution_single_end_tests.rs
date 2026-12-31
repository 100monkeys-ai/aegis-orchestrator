// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A run ends once: its record says so after its output handler has ended,
//! never before, the record keeps the first end written on it, and that end
//! is told by one event.

use super::tests::{make_agent, TestRuntime, TestVolumeService};
use super::*;
use crate::application::output_handler_service::{OutputHandlerError, OutputHandlerService};
use crate::application::validation_service::ValidationService;
use crate::domain::agent::Agent;
use crate::domain::node_config::NodeConfigManifest;
use crate::domain::output_handler::OutputHandlerConfig;
use crate::domain::repository::AgentRepository;
use crate::domain::runtime::{
    AgentRuntime, InstanceId, InstanceStatus, RuntimeConfig as WorkerRuntimeConfig, TaskInput,
    TaskOutput,
};
use crate::domain::tenant::TenantId as CoreTenantId;
use crate::infrastructure::aegis_runtime_proto::aegis_runtime_server::AegisRuntime;
use crate::infrastructure::aegis_runtime_proto::{execution_event, ExecuteAgentRequest};
use crate::infrastructure::event_bus::EventReceiver;
use crate::infrastructure::repositories::{InMemoryAgentRepository, InMemoryExecutionRepository};
use crate::presentation::grpc::server::AegisRuntimeService;
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_stream::StreamExt;

const SOON: Duration = Duration::from_secs(10);

/// An output handler that works until it is let go, then fails or succeeds.
struct HeldHandler {
    started: Notify,
    release: Notify,
    fails: bool,
}

impl HeldHandler {
    fn new(fails: bool) -> Arc<Self> {
        Arc::new(Self {
            started: Notify::new(),
            release: Notify::new(),
            fails,
        })
    }

    async fn at_work(&self) {
        timeout(SOON, self.started.notified())
            .await
            .expect("the output handler was called");
    }
}

#[async_trait]
impl OutputHandlerService for HeldHandler {
    async fn invoke(
        &self,
        _config: &OutputHandlerConfig,
        _final_output: &str,
        _execution_id: Option<&ExecutionId>,
        _tenant_id: &TenantId,
        _intent: Option<&str>,
        _workflow_execution_id: Option<uuid::Uuid>,
    ) -> Result<Option<String>, OutputHandlerError> {
        self.started.notify_one();
        self.release.notified().await;
        if self.fails {
            return Err(OutputHandlerError::Failed("no such channel".to_string()));
        }
        Ok(Some("handled".to_string()))
    }
}

/// A runtime whose task never ends by itself.
#[derive(Default)]
struct EndlessRuntime {
    at_work: Notify,
}

#[async_trait]
impl AgentRuntime for EndlessRuntime {
    async fn spawn(&self, _config: WorkerRuntimeConfig) -> Result<InstanceId, RuntimeError> {
        Ok(InstanceId::new("endless"))
    }

    async fn execute(&self, _id: &InstanceId, _: TaskInput) -> Result<TaskOutput, RuntimeError> {
        self.at_work.notify_one();
        std::future::pending().await
    }

    async fn terminate(&self, _id: &InstanceId) -> Result<(), RuntimeError> {
        Ok(())
    }

    async fn status(&self, _id: &InstanceId) -> Result<InstanceStatus, RuntimeError> {
        Ok(InstanceStatus {
            id: InstanceId::new("endless"),
            state: "running".to_string(),
            uptime_seconds: 0,
            memory_usage_mb: 0,
            cpu_usage_percent: 0.0,
        })
    }
}

/// An agent whose output handler is required and may work for `seconds`.
fn handled_agent(seconds: Option<u64>) -> Agent {
    let mut agent = make_agent("worker", None, None);
    agent.manifest.spec.output_handler = Some(OutputHandlerConfig::Agent {
        agent_id: "reporter".to_string(),
        input_template: None,
        timeout_seconds: seconds,
        required: true,
    });
    agent
}

struct Node {
    service: Arc<StandardExecutionService>,
    agents: Arc<InMemoryAgentRepository>,
    records: Arc<InMemoryExecutionRepository>,
    bus: Arc<EventBus>,
}

async fn node(
    tenant: &CoreTenantId,
    agent: &Agent,
    runtime: Arc<dyn AgentRuntime>,
    handler: Option<Arc<HeldHandler>>,
) -> Node {
    let agents = Arc::new(InMemoryAgentRepository::new());
    agents.save_for_tenant(tenant, agent).await.unwrap();
    let records = Arc::new(InMemoryExecutionRepository::new());
    let bus = Arc::new(EventBus::with_default_capacity());
    let mut service = StandardExecutionService::new(
        agents.clone(),
        Arc::new(TestVolumeService {
            volumes: HashMap::new(),
        }),
        Arc::new(Supervisor::new(runtime)),
        records.clone(),
        bus.clone(),
        Arc::new(NodeConfigManifest::default()),
    );
    if let Some(handler) = handler {
        service = service.with_output_handler_service(handler);
    }
    Node {
        service: Arc::new(service),
        agents,
        records,
        bus,
    }
}

impl Node {
    async fn start(&self, tenant: &CoreTenantId, agent: &Agent) -> ExecutionId {
        self.service
            .start_execution(agent.id, work(tenant), "test-ctx".to_string(), None)
            .await
            .unwrap()
    }

    async fn record(&self, id: ExecutionId) -> Execution {
        self.records.find_by_id_unscoped(id).await.unwrap().unwrap()
    }

    async fn ended(&self, id: ExecutionId) -> Execution {
        timeout(SOON, async {
            loop {
                let record = self.record(id).await;
                if record.is_completed() {
                    return record;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the run ends")
    }
}

fn work(tenant: &CoreTenantId) -> ExecutionInput {
    ExecutionInput {
        intent: Some("work".to_string()),
        input: serde_json::json!({ "tenant_id": tenant.as_str() }),
        workspace_volume_id: None,
        workspace_volume_mount_path: None,
        workspace_remote_path: None,
        workflow_execution_id: None,
        attachments: Vec::new(),
    }
}

/// The ends told on the bus so far, by name, once nothing more comes.
async fn ends_told(receiver: &mut EventReceiver, id: ExecutionId) -> Vec<&'static str> {
    let mut told = Vec::new();
    while let Ok(Ok(event)) = timeout(Duration::from_millis(300), receiver.recv()).await {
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
        if of == id {
            told.push(name);
        }
    }
    told
}

#[tokio::test]
async fn a_run_ends_after_its_required_handler_has_ended() {
    let tenant = CoreTenantId::consumer();
    let agent = handled_agent(None);
    let handler = HeldHandler::new(false);
    let runtime = Arc::new(TestRuntime::default());
    let node = node(&tenant, &agent, runtime, Some(handler.clone())).await;
    let mut receiver = node.bus.subscribe();

    let id = node.start(&tenant, &agent).await;
    handler.at_work().await;
    assert_eq!(node.record(id).await.status, ExecutionStatus::Running);

    handler.release.notify_one();
    assert_eq!(node.ended(id).await.status, ExecutionStatus::Completed);
    assert_eq!(ends_told(&mut receiver, id).await, ["completed"]);
}

#[tokio::test]
async fn a_run_whose_required_handler_fails_has_one_end_and_it_is_failed() {
    let tenant = CoreTenantId::consumer();
    let agent = handled_agent(None);
    let handler = HeldHandler::new(true);
    let runtime = Arc::new(TestRuntime::default());
    let node = node(&tenant, &agent, runtime, Some(handler.clone())).await;
    let mut receiver = node.bus.subscribe();

    let id = node.start(&tenant, &agent).await;
    handler.at_work().await;
    assert_eq!(node.record(id).await.status, ExecutionStatus::Running);

    handler.release.notify_one();
    assert_eq!(node.ended(id).await.status, ExecutionStatus::Failed);
    assert_eq!(ends_told(&mut receiver, id).await, ["failed"]);
}

/// The time its handler may take is added to the bound the record holds, so
/// neither the container reaper nor the sweep ends the run meanwhile.
#[tokio::test]
async fn the_recorded_bound_covers_the_handler_at_work() {
    let tenant = CoreTenantId::consumer();
    let agent = handled_agent(Some(40_000));
    let handler = HeldHandler::new(false);
    let runtime = Arc::new(TestRuntime::default());
    let node = node(&tenant, &agent, runtime, Some(handler.clone())).await;

    let id = node.start(&tenant, &agent).await;
    handler.at_work().await;
    let bound = node.record(id).await.timeout_seconds;
    assert!(bound >= Some(40_000), "the record's bound is {bound:?}");
    handler.release.notify_one();
}

#[tokio::test]
async fn a_cancel_while_the_handler_works_is_the_runs_one_end() {
    let tenant = CoreTenantId::consumer();
    let agent = handled_agent(None);
    let handler = HeldHandler::new(false);
    let runtime = Arc::new(TestRuntime::default());
    let node = node(&tenant, &agent, runtime, Some(handler.clone())).await;
    let mut receiver = node.bus.subscribe();

    let id = node.start(&tenant, &agent).await;
    handler.at_work().await;
    node.service
        .cancel_execution_for_tenant(&tenant, id)
        .await
        .unwrap();
    handler.release.notify_one();

    assert_eq!(ends_told(&mut receiver, id).await, ["cancelled"]);
    assert_eq!(node.record(id).await.status, ExecutionStatus::Cancelled);
}

#[tokio::test]
async fn a_cancel_of_a_run_at_work_is_told_once() {
    let tenant = CoreTenantId::consumer();
    let agent = make_agent("worker", None, None);
    let runtime = Arc::new(EndlessRuntime::default());
    let node = node(&tenant, &agent, runtime.clone(), None).await;
    let mut receiver = node.bus.subscribe();

    let id = node.start(&tenant, &agent).await;
    timeout(SOON, runtime.at_work.notified()).await.unwrap();
    node.service
        .cancel_execution_for_tenant(&tenant, id)
        .await
        .unwrap();

    assert_eq!(ends_told(&mut receiver, id).await, ["cancelled"]);
    assert_eq!(node.record(id).await.status, ExecutionStatus::Cancelled);
}

#[tokio::test]
async fn a_cancel_of_a_child_run_at_work_is_told_once() {
    let tenant = CoreTenantId::consumer();
    let agent = make_agent("worker", None, None);
    let runtime = Arc::new(EndlessRuntime::default());
    let node = node(&tenant, &agent, runtime.clone(), None).await;
    let context = "aegis-system-operator".to_string();
    let mut parent = Execution::new(agent.id, work(&tenant), 1, context);
    parent.tenant_id = tenant.clone();
    node.records
        .save_for_tenant(&tenant, &parent)
        .await
        .unwrap();
    let mut receiver = node.bus.subscribe();

    let id = node
        .service
        .start_child_execution(agent.id, work(&tenant), parent.id)
        .await
        .unwrap();
    timeout(SOON, runtime.at_work.notified()).await.unwrap();
    node.service
        .cancel_execution_for_tenant(&tenant, id)
        .await
        .unwrap();

    assert_eq!(ends_told(&mut receiver, id).await, ["cancelled"]);
    assert_eq!(node.record(id).await.status, ExecutionStatus::Cancelled);
}

/// A save of a copy read before the run ended (a model call or a violation
/// recorded late) leaves the end as it is.
#[tokio::test]
async fn a_late_save_leaves_the_end_of_a_run() {
    let tenant = CoreTenantId::consumer();
    let records = InMemoryExecutionRepository::new();
    let context = "aegis-system-operator".to_string();
    let mut run = Execution::new(AgentId::new(), work(&tenant), 1, context);
    run.tenant_id = tenant.clone();
    run.start();
    let late = run.clone();
    run.fail("the step failed".to_string());
    records.save_for_tenant(&tenant, &run).await.unwrap();
    records.save_for_tenant(&tenant, &late).await.unwrap();

    let after = records.find_by_id_unscoped(run.id).await.unwrap().unwrap();
    assert_eq!(after.status, ExecutionStatus::Failed);
    assert_eq!(after.error.as_deref(), Some("the step failed"));
    assert_eq!(after.ended_at, run.ended_at);
}

/// The first end written is the run's; whoever comes second is told so.
#[tokio::test]
async fn only_the_first_end_of_a_run_is_written() {
    let tenant = CoreTenantId::consumer();
    let records = InMemoryExecutionRepository::new();
    let context = "aegis-system-operator".to_string();
    let mut run = Execution::new(AgentId::new(), work(&tenant), 1, context);
    run.tenant_id = tenant.clone();
    run.start();
    records.save_for_tenant(&tenant, &run).await.unwrap();
    let mut cancelled = run.clone();
    cancelled.status = ExecutionStatus::Cancelled;
    cancelled.ended_at = Some(Utc::now());
    run.complete();

    assert!(end_once(&records, &tenant, &run).await);
    assert!(!end_once(&records, &tenant, &cancelled).await);
    let after = records.find_by_id_unscoped(run.id).await.unwrap().unwrap();
    assert_eq!(after.status, ExecutionStatus::Completed);
}

/// A workflow's agent step reads the run's record beside its events. It is
/// told nothing while the required handler works, and a failure when it
/// fails: the step never goes on as completed.
#[tokio::test]
async fn a_step_waiting_on_a_run_whose_required_handler_fails_is_told_failed() {
    let tenant = crate::domain::iam::resolve_effective_tenant(None, None);
    let agent = handled_agent(None);
    let handler = HeldHandler::new(true);
    let runtime = Arc::new(TestRuntime::default());
    let node = node(&tenant, &agent, runtime, Some(handler.clone())).await;
    let validation = Arc::new(ValidationService::new(
        node.bus.clone(),
        node.service.clone(),
        node.agents.clone(),
    ));
    let step = AegisRuntimeService::new(node.service.clone(), validation);

    let mut stream = step
        .execute_agent(tonic::Request::new(ExecuteAgentRequest {
            agent_id: agent.id.0.to_string(),
            input: "work".to_string(),
            security_context_name: Some("test-ctx".to_string()),
            ..Default::default()
        }))
        .await
        .expect("the step starts")
        .into_inner();
    let mut end = std::pin::pin!(async move {
        while let Some(event) = stream.next().await {
            match event.expect("an event").event {
                Some(execution_event::Event::ExecutionCompleted(_)) => return "completed",
                Some(execution_event::Event::ExecutionFailed(_)) => return "failed",
                _ => {}
            }
        }
        "nothing"
    });

    tokio::select! {
        told = &mut end => panic!("the step was told {told} before its handler was called"),
        _ = handler.at_work() => {}
    }
    let early = timeout(Duration::from_millis(800), &mut end).await;
    assert!(early.is_err(), "the step was told {early:?} too early");
    handler.release.notify_one();
    assert_eq!(timeout(SOON, &mut end).await, Ok("failed"));
}

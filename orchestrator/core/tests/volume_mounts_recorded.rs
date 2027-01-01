// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A container's mounts are on record before it is created and off it once
//! it is gone, and work whose mounts cannot be recorded does not start
//! (AEGIS ADR-032, Update of 2026-12-23).

use aegis_orchestrator_core::application::volume_mounts::{
    MountRecordingRuntime, MountRecordingStepRunner, VolumeMountRecorder,
};
use aegis_orchestrator_core::domain::agent::{ExecutionStrategy, ImagePullPolicy};
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::repository::RepositoryError;
use aegis_orchestrator_core::domain::runtime::{
    AgentRuntime, ContainerResources, ContainerStepConfig, ContainerStepError, ContainerStepResult,
    ContainerStepRunner, ContainerVolumeMount, InstanceId, InstanceStatus, LeftStep,
    ResourceLimits, RuntimeConfig, RuntimeError, StepCall, TaskInput, TaskOutput,
};
use aegis_orchestrator_core::domain::step_output::KeptOutput;
use aegis_orchestrator_core::domain::volume::{AccessMode, FilerEndpoint, VolumeId, VolumeMount};
use aegis_orchestrator_core::domain::volume_mount::{
    DeleteStart, MountKind, MountRefused, MountingWork, RecordedMount, VolumeHeld,
    VolumeMountRepository,
};
use aegis_orchestrator_core::domain::workflow::StateName;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use async_trait::async_trait;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The mounts on record, or a record that refuses every one.
#[derive(Default)]
struct Record {
    refuses: bool,
    on_record: Mutex<Vec<(MountingWork, RecordedMount)>>,
}

impl Record {
    fn works(&self) -> Vec<MountingWork> {
        let on_record = self.on_record.lock().unwrap();
        on_record.iter().map(|(work, _)| *work).collect()
    }

    fn volumes(&self) -> Vec<VolumeId> {
        let on_record = self.on_record.lock().unwrap();
        on_record.iter().map(|(_, mount)| mount.volume_id).collect()
    }

    fn take(&self, gone: impl Fn(&MountingWork, &RecordedMount) -> bool) -> Vec<RecordedMount> {
        let mut on_record = self.on_record.lock().unwrap();
        let (removed, kept): (Vec<_>, Vec<_>) = on_record
            .drain(..)
            .partition(|(work, mount)| gone(work, mount));
        *on_record = kept;
        removed.into_iter().map(|(_, mount)| mount).collect()
    }
}

#[async_trait]
impl VolumeMountRepository for Record {
    async fn record(
        &self,
        work: MountingWork,
        volumes: &[VolumeId],
    ) -> Result<Vec<RecordedMount>, MountRefused> {
        if self.refuses {
            return Err(MountRefused::BeingDeleted(volumes[0]));
        }
        let mounts: Vec<RecordedMount> = volumes
            .iter()
            .map(|volume_id| RecordedMount {
                id: uuid::Uuid::new_v4(),
                volume_id: *volume_id,
            })
            .collect();
        let mut on_record = self.on_record.lock().unwrap();
        on_record.extend(mounts.iter().map(|mount| (work, *mount)));
        Ok(mounts)
    }

    async fn remove(&self, ids: &[uuid::Uuid]) -> Result<Vec<RecordedMount>, RepositoryError> {
        Ok(self.take(|_, mount| ids.contains(&mount.id)))
    }

    async fn remove_of_work(
        &self,
        execution_id: ExecutionId,
        kind: MountKind,
    ) -> Result<Vec<RecordedMount>, RepositoryError> {
        Ok(self.take(|work, _| work.execution_id == execution_id && work.kind == kind))
    }

    async fn held(&self, _: VolumeId) -> Result<Option<VolumeHeld>, RepositoryError> {
        unreachable!("nothing here deletes a volume")
    }

    async fn start_delete(&self, _: VolumeId) -> Result<DeleteStart, RepositoryError> {
        unreachable!("nothing here deletes a volume")
    }

    async fn sweep(&self) -> Result<Vec<RecordedMount>, RepositoryError> {
        unreachable!("nothing here sweeps")
    }
}

/// The engine: keeps what was on record each time it was asked for a
/// container, and starts one or does not.
struct Engine {
    record: Arc<Record>,
    starts: bool,
    asked: Mutex<Vec<Vec<MountingWork>>>,
    /// The worker's call each step was started for, and its attempt.
    calls: Mutex<Vec<Option<(String, u32)>>>,
    /// The step containers a dead process left.
    left: Mutex<Vec<LeftStep>>,
}

impl Engine {
    fn new(record: &Arc<Record>, starts: bool) -> Arc<Self> {
        Arc::new(Self {
            record: record.clone(),
            starts,
            asked: Mutex::new(Vec::new()),
            calls: Mutex::new(Vec::new()),
            left: Mutex::new(Vec::new()),
        })
    }

    fn asked(&self) -> Vec<Vec<MountingWork>> {
        self.asked.lock().unwrap().clone()
    }

    fn ask(&self) -> bool {
        self.asked.lock().unwrap().push(self.record.works());
        self.starts
    }
}

#[async_trait]
impl AgentRuntime for Engine {
    async fn spawn(&self, _: RuntimeConfig) -> Result<InstanceId, RuntimeError> {
        if self.ask() {
            Ok(InstanceId::new("container-1"))
        } else {
            Err(RuntimeError::SpawnFailed("no engine".to_string()))
        }
    }

    async fn execute(&self, _: &InstanceId, _: TaskInput) -> Result<TaskOutput, RuntimeError> {
        unreachable!("no test executes")
    }

    async fn terminate(&self, _: &InstanceId) -> Result<(), RuntimeError> {
        self.ask();
        Ok(())
    }

    async fn status(&self, _: &InstanceId) -> Result<InstanceStatus, RuntimeError> {
        unreachable!("no test asks for a status")
    }
}

#[async_trait]
impl ContainerStepRunner for Engine {
    async fn run_step(
        &self,
        _: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        if self.ask() {
            Ok(ContainerStepResult {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: 1,
                collected: Vec::new(),
            })
        } else {
            Err(ContainerStepError::DockerError("no engine".to_string()))
        }
    }

    async fn resume_step(
        &self,
        _: &str,
        config: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        self.run_step(config).await
    }

    async fn run_step_called(
        &self,
        config: ContainerStepConfig,
        _: ExecutionId,
        call: Option<StepCall<'_>>,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        let call = call.map(|call| (call.call.to_string(), call.attempt));
        self.calls.lock().unwrap().push(call);
        self.run_step(config).await
    }

    async fn left_steps(&self, _: uuid::Uuid) -> Vec<LeftStep> {
        self.left.lock().unwrap().clone()
    }

    async fn take_over_step(
        &self,
        _: &LeftStep,
        config: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        self.run_step(config).await
    }

    async fn remove_left(&self, left: &LeftStep) {
        let mut kept = self.left.lock().unwrap();
        kept.retain(|step| step.container != left.container);
    }
}

fn recorder(record: &Arc<Record>) -> VolumeMountRecorder {
    VolumeMountRecorder::new(record.clone(), Arc::new(EventBus::new(16)))
}

fn agent(execution_id: ExecutionId, timeout_seconds: Option<u64>) -> RuntimeConfig {
    RuntimeConfig {
        language: "python".to_string(),
        version: "3.12".to_string(),
        isolation: "docker".to_string(),
        env: HashMap::new(),
        issued_env: Default::default(),
        image_pull_policy: ImagePullPolicy::IfNotPresent,
        resources: ResourceLimits {
            cpu_millis: None,
            memory_bytes: None,
            disk_bytes: None,
            timeout_seconds,
        },
        execution: ExecutionStrategy::default(),
        volumes: vec![VolumeMount::new(
            VolumeId::new(),
            PathBuf::from("/workspace"),
            AccessMode::ReadWrite,
            FilerEndpoint::new("http://localhost:8888").unwrap(),
            "/aegis/volumes/one".to_string(),
        )],
        container_uid: 1000,
        container_gid: 1000,
        keep_container_on_failure: false,
        image: "python:3.12".to_string(),
        bootstrap_path: None,
        execution_id,
        workflow_execution_id: None,
        program_files: Vec::new(),
        program_input: None,
        filesystem: None,
    }
}

fn step(execution_id: ExecutionId, run: Option<uuid::Uuid>) -> ContainerStepConfig {
    ContainerStepConfig {
        name: "build".to_string(),
        image: "alpine:3".to_string(),
        image_pull_policy: ImagePullPolicy::IfNotPresent,
        entrypoint: None,
        command: vec!["true".to_string()],
        stdin: None,
        env: HashMap::new(),
        workdir: None,
        volumes: vec![ContainerVolumeMount {
            name: VolumeId::new().0.to_string(),
            mount_path: "/workspace".to_string(),
            read_only: false,
        }],
        resources: Some(ContainerResources {
            cpu: None,
            memory: None,
            timeout: Some(Duration::from_secs(60)),
        }),
        registry_credentials: None,
        tenant_id: None,
        execution_id,
        state_name: StateName::new("BUILD").unwrap(),
        read_only_root_filesystem: false,
        run_as_user: None,
        network_mode: None,
        run_endpoint: None,
        workflow_execution_id: run,
        files: Vec::new(),
        restore: Vec::new(),
        collect: Vec::new(),
        output: KeptOutput::beginning(),
    }
}

#[tokio::test]
async fn an_agents_mount_is_on_record_from_before_its_container_until_it_is_gone() {
    let record = Arc::new(Record::default());
    let engine = Engine::new(&record, true);
    let runtime = MountRecordingRuntime::new(engine.clone(), recorder(&record));
    let execution_id = ExecutionId::new();

    let container = runtime
        .spawn(agent(execution_id, Some(90)))
        .await
        .expect("the container starts");
    let work = MountingWork {
        execution_id,
        kind: MountKind::AgentExecution,
        time_limit: Some(Duration::from_secs(90)),
    };
    assert_eq!(record.works(), vec![work]);

    runtime.terminate(&container).await.expect("it ends");
    assert_eq!(
        engine.asked(),
        vec![vec![work], vec![work]],
        "on record when the container was created, and while it was removed"
    );
    assert!(record.works().is_empty(), "off the record once it is gone");
}

/// A judge mounts its worker's volume under an id of its own, which is no
/// volume's: the worker's volume is the one held.
#[tokio::test]
async fn a_mount_under_another_id_holds_the_volume_it_is_of() {
    let record = Arc::new(Record::default());
    let runtime = MountRecordingRuntime::new(Engine::new(&record, true), recorder(&record));
    let workers = VolumeId::new();
    let mut judge = agent(ExecutionId::new(), None);
    judge.volumes = judge
        .volumes
        .into_iter()
        .map(|mount| mount.standing_for(workers))
        .collect();

    runtime.spawn(judge).await.expect("the judge starts");
    assert_eq!(record.volumes(), vec![workers]);
}

#[tokio::test]
async fn an_agent_that_names_no_limit_is_held_to_the_supervisors_own() {
    let record = Arc::new(Record::default());
    let runtime = MountRecordingRuntime::new(Engine::new(&record, true), recorder(&record));
    runtime
        .spawn(agent(ExecutionId::new(), None))
        .await
        .expect("the container starts");
    assert_eq!(
        record.works()[0].time_limit,
        Some(Duration::from_secs(
            aegis_orchestrator_core::domain::supervisor::DEFAULT_EXECUTION_TIMEOUT_SECONDS
        ))
    );
}

#[tokio::test]
async fn an_agent_whose_mount_cannot_be_recorded_does_not_start() {
    let record = Arc::new(Record {
        refuses: true,
        ..Default::default()
    });
    let engine = Engine::new(&record, true);
    let runtime = MountRecordingRuntime::new(engine.clone(), recorder(&record));
    let refused = runtime.spawn(agent(ExecutionId::new(), None)).await;
    assert!(
        matches!(refused, Err(RuntimeError::VolumeMountFailed { .. })),
        "{refused:?}"
    );
    assert!(engine.asked().is_empty(), "no container was asked for");
}

#[tokio::test]
async fn a_container_that_never_started_leaves_no_mount_on_record() {
    let record = Arc::new(Record::default());
    let engine = Engine::new(&record, false);
    let runtime = MountRecordingRuntime::new(engine.clone(), recorder(&record));
    runtime
        .spawn(agent(ExecutionId::new(), None))
        .await
        .expect_err("the engine starts nothing");
    let steps = MountRecordingStepRunner::new(engine, recorder(&record), MountKind::ContainerStep);
    steps
        .run_step(step(ExecutionId::new(), None))
        .await
        .expect_err("the engine starts nothing");
    assert!(record.works().is_empty());
}

#[tokio::test]
async fn a_steps_mount_names_its_run_and_goes_with_its_container() {
    let record = Arc::new(Record::default());
    let engine = Engine::new(&record, true);
    let steps =
        MountRecordingStepRunner::new(engine.clone(), recorder(&record), MountKind::ContainerStep);
    let run = uuid::Uuid::new_v4();
    steps
        .run_step(step(ExecutionId::new(), Some(run)))
        .await
        .expect("the step runs");
    assert_eq!(
        engine.asked(),
        vec![vec![MountingWork {
            execution_id: ExecutionId(run),
            kind: MountKind::ContainerStep,
            time_limit: Some(Duration::from_secs(60)),
        }]]
    );
    assert!(record.works().is_empty());
}

#[tokio::test]
async fn a_step_whose_mount_cannot_be_recorded_does_not_start() {
    let record = Arc::new(Record {
        refuses: true,
        ..Default::default()
    });
    let engine = Engine::new(&record, true);
    let steps =
        MountRecordingStepRunner::new(engine.clone(), recorder(&record), MountKind::ContainerStep);
    let refused = steps.run_step(step(ExecutionId::new(), None)).await;
    assert!(
        matches!(refused, Err(ContainerStepError::VolumeMountFailed { .. })),
        "{refused:?}"
    );
    assert!(engine.asked().is_empty(), "no container was asked for");
}

/// A step's container outlives its core: the runner behind the record is
/// told the worker's call, finds what a dead core left, takes it over and
/// removes it (zaru ITEM-1946).
#[tokio::test]
async fn a_left_steps_container_is_found_taken_over_and_removed_behind_the_record() {
    let record = Arc::new(Record::default());
    let engine = Engine::new(&record, true);
    let steps =
        MountRecordingStepRunner::new(engine.clone(), recorder(&record), MountKind::ContainerStep);
    let run = uuid::Uuid::new_v4();
    let config = step(ExecutionId(run), Some(run));
    let call = StepCall {
        call: "call-1",
        attempt: 2,
        ends_at: None,
    };
    steps
        .run_step_called(config.clone(), ExecutionId::new(), Some(call))
        .await
        .expect("the step ends");
    assert_eq!(
        *engine.calls.lock().unwrap(),
        vec![Some(("call-1".to_string(), 2))]
    );
    assert_eq!(engine.asked()[0].len(), 1, "its mount was on record");
    assert!(record.works().is_empty());

    let left = LeftStep {
        container: "container-1".to_string(),
        state_name: "BUILD".to_string(),
        step_name: "build".to_string(),
        call: Some("call-1".to_string()),
        attempt: Some(2),
        mounts: ExecutionId::new(),
        volumes: Vec::new(),
        endpoint: None,
        started: true,
        ends_at: chrono::Utc::now(),
    };
    engine.left.lock().unwrap().push(left.clone());
    assert_eq!(steps.left_steps(run).await, vec![left.clone()]);
    steps
        .take_over_step(&left, config)
        .await
        .expect("the left step ends");
    steps.remove_left(&left).await;
    assert!(steps.left_steps(run).await.is_empty());
}

/// A harness child outlives its node's process: the next one takes its
/// container up, and takes off the record what the last one put on it.
#[tokio::test]
async fn a_harness_child_taken_up_again_leaves_no_mount_on_record() {
    let record = Arc::new(Record::default());
    let child = ExecutionId::new();
    let work = MountingWork {
        execution_id: child,
        kind: MountKind::HarnessChild,
        time_limit: Some(Duration::from_secs(60)),
    };
    record
        .record(work, &[VolumeId::new()])
        .await
        .expect("the last process recorded it");
    let engine = Engine::new(&record, true);
    let harness =
        MountRecordingStepRunner::new(engine.clone(), recorder(&record), MountKind::HarnessChild);
    harness
        .resume_step("container-1", step(child, None))
        .await
        .expect("the child ends");
    assert_eq!(engine.asked(), vec![vec![work]]);
    assert!(record.works().is_empty());
}

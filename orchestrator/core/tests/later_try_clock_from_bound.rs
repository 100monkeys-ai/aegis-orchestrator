// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A later try's clock is derived from what is left of the execution's bound
//! (CORRECTION hub-and-spoke-3-C9).
//!
//! In execution `a1571b52` the generator's first try failed at about 404 s of
//! its 600 s bound and the execution ended "a further try does not fit: 181 s
//! left under the 600 s bound, under the 1200 s a try needs": a whole try
//! (`iteration_timeout` 600 s and its judges' 600 s) was over the bound
//! itself, so no retry could ever run. A later try now runs on the time left,
//! its clock and its judges' time in their configured proportion, and is
//! refused only when that clock would be under `LATER_TRY_FLOOR`.

use aegis_orchestrator_core::domain::agent::{ExecutionStrategy, ImagePullPolicy};
use aegis_orchestrator_core::domain::execution::{ExecutionId, ExecutionInput};
use aegis_orchestrator_core::domain::runtime::{
    AgentRuntime, InstanceId, InstanceStatus, ResourceLimits, RuntimeConfig, RuntimeError,
    TaskInput, TaskOutput,
};
use aegis_orchestrator_core::domain::supervisor::{
    later_try_clock, later_try_needs, Supervisor, SupervisorObserver,
};
use aegis_orchestrator_core::domain::validation::ValidationResults;
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// The first try fails at 404 s; every later try answers after
/// `later_answers_after`, or never.
struct ScriptedRuntime {
    executes: Mutex<u32>,
    later_answers_after: Option<Duration>,
}

impl ScriptedRuntime {
    fn new(later_answers_after: Option<Duration>) -> Self {
        Self {
            executes: Mutex::new(0),
            later_answers_after,
        }
    }
}

#[async_trait]
impl AgentRuntime for ScriptedRuntime {
    async fn spawn(&self, _config: RuntimeConfig) -> Result<InstanceId, RuntimeError> {
        Ok(InstanceId::new(format!(
            "instance-{}",
            *self.executes.lock().await + 1
        )))
    }

    async fn execute(
        &self,
        _id: &InstanceId,
        _input: TaskInput,
    ) -> Result<TaskOutput, RuntimeError> {
        let n = {
            let mut executes = self.executes.lock().await;
            *executes += 1;
            *executes
        };
        if n == 1 {
            tokio::time::sleep(Duration::from_secs(404)).await;
            return Err(RuntimeError::ExecutionFailed(
                "Orchestrator returned HTTP 502: upstream_provider: empty generation".to_string(),
            ));
        }
        match self.later_answers_after {
            Some(after) => {
                tokio::time::sleep(after).await;
                Ok(TaskOutput {
                    result: serde_json::Value::String("the agent's manifest".to_string()),
                    logs: vec![],
                    tool_calls: vec![],
                    exit_code: 0,
                    trajectory: vec![],
                })
            }
            None => {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                Err(RuntimeError::ExecutionFailed("late".to_string()))
            }
        }
    }

    async fn terminate(&self, _id: &InstanceId) -> Result<(), RuntimeError> {
        Ok(())
    }

    async fn status(&self, id: &InstanceId) -> Result<InstanceStatus, RuntimeError> {
        Ok(InstanceStatus {
            id: id.clone(),
            state: "running".to_string(),
            uptime_seconds: 0,
            memory_usage_mb: 0,
            cpu_usage_percent: 0.0,
        })
    }
}

struct QuietObserver;

#[async_trait]
impl SupervisorObserver for QuietObserver {
    async fn on_iteration_start(&self, _iteration: u8, _prompt: &str) {}
    async fn on_console_output(&self, _iteration: u8, _stream: &str, _content: &str) {}
    async fn on_iteration_complete(&self, _iteration: u8, _result: &str, _exit_code: i64) {}
    async fn on_iteration_fail(&self, _iteration: u8, _error: &str) {}
    async fn on_instance_spawned(&self, _iteration: u8, _instance_id: &InstanceId) {}
    async fn on_instance_terminated(&self, _iteration: u8, _instance_id: &InstanceId) {}
    async fn on_validation_complete(
        &self,
        _iteration: u8,
        _results: &ValidationResults,
        _passed: bool,
    ) {
    }
}

/// The generator's clocks: `iteration_timeout` 600 s (the default), one
/// semantic judge of 600 s, under a 600 s bound.
fn generator_strategy() -> ExecutionStrategy {
    serde_yaml::from_str(
        r#"mode: iterative
max_retries: 3
llm_timeout_seconds: 600
validation:
  - type: semantic
    judge_agent: agent-generator-judge
    criteria: The manifest is valid.
    timeout_seconds: 600
"#,
    )
    .expect("the strategy parses")
}

fn config() -> RuntimeConfig {
    RuntimeConfig {
        language: "python".to_string(),
        version: "3.12".to_string(),
        isolation: "process".to_string(),
        env: HashMap::new(),
        issued_env: Default::default(),
        image_pull_policy: ImagePullPolicy::IfNotPresent,
        container_uid: 1000,
        container_gid: 1000,
        resources: ResourceLimits {
            cpu_millis: None,
            memory_bytes: None,
            disk_bytes: None,
            timeout_seconds: Some(600),
        },
        execution: generator_strategy(),
        volumes: Vec::new(),
        keep_container_on_failure: false,
        image: "python:3.12".to_string(),
        bootstrap_path: None,
        execution_id: ExecutionId::new(),
        workflow_execution_id: None,
        program_files: Vec::new(),
        program_input: None,
        filesystem: None,
    }
}

fn input() -> ExecutionInput {
    ExecutionInput {
        intent: Some("Generate an agent".to_string()),
        input: serde_json::json!({}),
        workspace_volume_id: None,
        workspace_volume_mount_path: None,
        workspace_remote_path: None,
        workflow_execution_id: None,
        attachments: Vec::new(),
    }
}

#[test]
fn the_clock_is_derived_from_the_time_left_in_the_configured_proportion() {
    let strategy = generator_strategy();
    assert_eq!(
        later_try_clock(&strategy, Duration::from_secs(1200)),
        Some(Duration::from_secs(600)),
        "a whole try left: the try's own clock"
    );
    assert_eq!(
        later_try_clock(&strategy, Duration::from_secs(181)).map(|c| c.as_secs()),
        Some(90),
        "181 s left: half of it, as clock and judges are 600 s each"
    );
    assert_eq!(
        later_try_clock(&strategy, Duration::from_secs(159)),
        None,
        "under the floor"
    );
    assert_eq!(later_try_needs(&strategy), Duration::from_secs(160));
}

/// The reproduction of execution `a1571b52`: 181 s left after the first try
/// and its wait; the second try runs and its answer ends the execution.
#[tokio::test(start_paused = true)]
async fn a_retry_runs_on_what_is_left_of_the_bound() {
    let runtime = Arc::new(ScriptedRuntime::new(Some(Duration::from_secs(60))));
    let result = Supervisor::new(runtime.clone())
        .run_loop(
            config(),
            input(),
            3,
            Arc::new(QuietObserver),
            CancellationToken::new(),
            None,
        )
        .await;
    assert_eq!(*runtime.executes.lock().await, 2, "the second try ran");
    assert!(
        result.is_ok(),
        "the second try's answer ends it: {result:?}"
    );
}

/// The second try is held to its derived clock (90 s of the 181 s left),
/// not to its 600 s `iteration_timeout`; then 60 s are left, under the 160 s
/// a later try needs, and the execution ends saying so.
#[tokio::test(start_paused = true)]
async fn a_retry_is_held_to_its_derived_clock() {
    let runtime = Arc::new(ScriptedRuntime::new(None));
    let started = tokio::time::Instant::now();
    let result = Supervisor::new(runtime.clone())
        .run_loop(
            config(),
            input(),
            3,
            Arc::new(QuietObserver),
            CancellationToken::new(),
            None,
        )
        .await;
    let ended_after = started.elapsed();
    assert_eq!(*runtime.executes.lock().await, 2, "two tries ran");
    let reason = match &result {
        Err(RuntimeError::ExecutionFailed(reason)) => reason.clone(),
        other => panic!("expected the execution to end refusing a third try, got {other:?}"),
    };
    assert!(
        reason.contains("ran past its time limit of 90 s")
            && reason.contains("a further try does not fit:")
            && reason.contains("under the 600 s bound, under the 160 s a try needs"),
        "got: {reason}"
    );
    assert!(
        ended_after < Duration::from_secs(560),
        "the execution ended at once, not at its bound: {ended_after:?}"
    );
}

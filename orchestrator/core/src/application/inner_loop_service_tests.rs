// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The supervisor and the inner loop as the daemon builds them, driven end to
//! end with the model and the container doubled (retry-knows-what-failed:
//! AEGIS ADR-005 "Context Injection", ADR-040's output cap, ADR-131 U16a and
//! U19).
//!
//! The container double plays the agent's bootstrap: it posts the generate
//! request to the inner loop, runs each dispatched command through the real
//! `assets/bootstrap.py` `run_dispatch` (a real shell, a real timeout), posts
//! the result back, and ends on the final answer. The model double answers
//! from a script and records every conversation it was sent.

use super::*;
use crate::application::agent::AgentLifecycleService;
use crate::application::dispatch_capability::{as_judge, DispatchCapabilities, DispatchGrant};
use crate::domain::agent::{Agent, AgentManifest, AgentStatus};
use crate::domain::events::ExecutionEvent;
use crate::domain::execution::{Execution, ExecutionInput, Iteration, IterationError};
use crate::domain::goal::{AliasTableJudgeContext, JudgeContextSource};
use crate::domain::llm::{
    ChatResponse, ChatToolCall, FinishReason, GenerationResponse, LLMError, LLMProvider, TokenUsage,
};
use crate::domain::node_config::LLMProviderConfig;
use crate::domain::repository::AgentVersion;
use crate::domain::runtime::{
    AgentRuntime, InstanceId, InstanceStatus, ResourceLimits, RuntimeConfig, RuntimeError,
    TaskInput, TaskOutput,
};
use crate::domain::security_context::repository::SecurityContextRepository;
use crate::domain::security_context::SecurityContext;
use crate::domain::supervisor::{Supervisor, SupervisorObserver};
use crate::domain::validation::{
    GradientResult, GradientValidator, ValidationContext, ValidationPipeline, ValidationResults,
    ValidatorEntry, ValidatorKind,
};
use crate::infrastructure::event_bus::{DomainEvent, EventBus};
use async_trait::async_trait;
use futures::Stream;
use serde_json::json;
use std::pin::Pin;
use std::sync::Mutex as StdMutex;
use tokio_util::sync::CancellationToken;

const CONTEXT: &str = "inner-loop-test-context";
/// The alias the test registry maps (`ProviderRegistry::new_for_test`).
const ALIAS: &str = "default";
/// The alias's room in the test alias table: a prompt limit of 120,000
/// bytes, so a command's output enters the conversation as at most 15,000.
const CONTEXT_WINDOW: u32 = 128_000;
const MAX_OUTPUT_TOKENS: u32 = 8_000;
const BOUND: usize = 15_000;

// ---------------------------------------------------------------------------
// The orchestrator's records
// ---------------------------------------------------------------------------

/// The executions, as the execution service holds them: the trajectory the
/// inner loop stores lands on the iteration it names; and the execution
/// events the inner loop publishes, in the order it published them.
#[derive(Default)]
struct Records(
    StdMutex<HashMap<ExecutionId, Execution>>,
    StdMutex<Vec<ExecutionEvent>>,
    /// Whether each child run asked for was started as a judge.
    StdMutex<Vec<Option<bool>>>,
);

impl Records {
    fn get(&self, id: ExecutionId) -> Execution {
        self.0.lock().unwrap().get(&id).cloned().expect("execution")
    }
    fn update(&self, id: ExecutionId, f: impl FnOnce(&mut Execution)) {
        let mut map = self.0.lock().unwrap();
        f(map.get_mut(&id).expect("execution"));
    }
    /// Each published event as its variant's name and its fields, in order.
    fn events(&self) -> Vec<(String, Value)> {
        self.1
            .lock()
            .unwrap()
            .iter()
            .map(|event| {
                let value = serde_json::to_value(event).expect("an event serialises");
                let (name, fields) = value
                    .as_object()
                    .and_then(|o| o.iter().next())
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .expect("an externally tagged event");
                (name, fields)
            })
            .collect()
    }
    /// The published events of one variant, in order.
    fn events_named(&self, name: &str) -> Vec<Value> {
        self.events()
            .into_iter()
            .filter(|(n, _)| n == name)
            .map(|(_, fields)| fields)
            .collect()
    }
}

#[async_trait]
impl ExecutionService for Records {
    async fn start_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&UserIdentity>,
    ) -> anyhow::Result<ExecutionId> {
        anyhow::bail!("not exercised")
    }
    async fn start_execution_with_id(
        &self,
        execution_id: ExecutionId,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&UserIdentity>,
    ) -> anyhow::Result<ExecutionId> {
        Ok(execution_id)
    }
    async fn start_child_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: ExecutionId,
    ) -> anyhow::Result<ExecutionId> {
        let id = ExecutionId::new();
        let _grant = DispatchCapabilities::global().mint(id, TenantId::default());
        let mark = DispatchCapabilities::global().started_as_judge(&id);
        self.2.lock().unwrap().push(mark);
        anyhow::bail!("no child is run here")
    }
    async fn get_execution_for_tenant(
        &self,
        _: &TenantId,
        id: ExecutionId,
    ) -> anyhow::Result<Execution> {
        self.get_execution_unscoped(id).await
    }
    async fn get_execution_unscoped(&self, id: ExecutionId) -> anyhow::Result<Execution> {
        self.0
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("execution not found"))
    }
    async fn get_iterations_for_tenant(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> anyhow::Result<Vec<Iteration>> {
        anyhow::bail!("not exercised")
    }
    async fn cancel_execution_for_tenant(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> anyhow::Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn stream_execution(
        &self,
        _: ExecutionId,
    ) -> anyhow::Result<Pin<Box<dyn Stream<Item = anyhow::Result<ExecutionEvent>> + Send>>> {
        anyhow::bail!("not exercised")
    }
    async fn stream_agent_events(
        &self,
        _: AgentId,
    ) -> anyhow::Result<Pin<Box<dyn Stream<Item = anyhow::Result<DomainEvent>> + Send>>> {
        anyhow::bail!("not exercised")
    }
    async fn list_executions_for_tenant(
        &self,
        _: &TenantId,
        _: Option<AgentId>,
        _: Option<crate::domain::workflow::WorkflowId>,
        _: usize,
        _: usize,
    ) -> anyhow::Result<Vec<Execution>> {
        anyhow::bail!("not exercised")
    }
    async fn delete_execution_for_tenant(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> anyhow::Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn record_llm_interaction(
        &self,
        _: ExecutionId,
        _: u8,
        _: crate::domain::execution::LlmInteraction,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn store_iteration_trajectory(
        &self,
        execution_id: ExecutionId,
        iteration: u8,
        trajectory: Vec<TrajectoryStep>,
    ) -> anyhow::Result<()> {
        let mut map = self.0.lock().unwrap();
        if let Some(exec) = map.get_mut(&execution_id) {
            let _ = exec.store_iteration_trajectory(iteration, trajectory);
        }
        Ok(())
    }
    async fn record_refinement(
        &self,
        execution_id: ExecutionId,
        iteration: u8,
        refinement: crate::domain::execution::CodeDiff,
    ) -> anyhow::Result<()> {
        let mut map = self.0.lock().unwrap();
        if let Some(exec) = map.get_mut(&execution_id) {
            let _ = exec.store_refinement(iteration, refinement);
        }
        Ok(())
    }
    async fn record_constructed_history(
        &self,
        execution_id: ExecutionId,
        iteration: u8,
        exhaustion: crate::domain::execution::Exhaustion,
    ) -> anyhow::Result<()> {
        let mut map = self.0.lock().unwrap();
        if let Some(exec) = map.get_mut(&execution_id) {
            let _ = exec.store_constructed_history(iteration, exhaustion);
        }
        Ok(())
    }
    async fn record_execution_event(&self, event: ExecutionEvent) {
        self.1.lock().unwrap().push(event);
    }
}

/// The same records as the execution repository the daemon gives the
/// supervisor (`server.rs`, `Supervisor::new(..).with_execution_repository`).
#[async_trait]
impl crate::domain::repository::ExecutionRepository for Records {
    async fn save_for_tenant(
        &self,
        _: &TenantId,
        execution: &Execution,
    ) -> Result<(), crate::domain::repository::RepositoryError> {
        self.0
            .lock()
            .unwrap()
            .insert(execution.id, execution.clone());
        Ok(())
    }
    async fn end_for_tenant(
        &self,
        _: &TenantId,
        execution: &Execution,
    ) -> Result<bool, crate::domain::repository::RepositoryError> {
        let mut records = self.0.lock().unwrap();
        if records.get(&execution.id).is_some_and(|e| e.is_completed()) {
            return Ok(false);
        }
        records.insert(execution.id, execution.clone());
        Ok(true)
    }
    async fn find_by_id_for_tenant(
        &self,
        _: &TenantId,
        id: ExecutionId,
    ) -> Result<Option<Execution>, crate::domain::repository::RepositoryError> {
        Ok(self.0.lock().unwrap().get(&id).cloned())
    }
    async fn find_by_agent_for_tenant(
        &self,
        _: &TenantId,
        _: AgentId,
        _: usize,
        _: usize,
    ) -> Result<Vec<Execution>, crate::domain::repository::RepositoryError> {
        Ok(vec![])
    }
    async fn find_by_workflow_for_tenant(
        &self,
        _: &TenantId,
        _: crate::domain::workflow::WorkflowId,
        _: usize,
        _: usize,
    ) -> Result<Vec<Execution>, crate::domain::repository::RepositoryError> {
        Ok(vec![])
    }
    async fn find_by_workflow_execution_for_tenant(
        &self,
        _: &TenantId,
        _: uuid::Uuid,
    ) -> Result<Vec<Execution>, crate::domain::repository::RepositoryError> {
        Ok(vec![])
    }
    async fn find_recent_for_tenant(
        &self,
        _: &TenantId,
        _: usize,
        _: usize,
    ) -> Result<Vec<Execution>, crate::domain::repository::RepositoryError> {
        Ok(vec![])
    }
    async fn list_recent_all_paginated(
        &self,
        _: usize,
        _: usize,
    ) -> Result<Vec<Execution>, crate::domain::repository::RepositoryError> {
        Ok(vec![])
    }
    async fn delete_for_tenant(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> Result<(), crate::domain::repository::RepositoryError> {
        Ok(())
    }
    async fn count_by_agent_for_tenant(
        &self,
        _: &TenantId,
        _: AgentId,
    ) -> Result<i64, crate::domain::repository::RepositoryError> {
        Ok(0)
    }
    async fn find_by_id_unscoped(
        &self,
        id: ExecutionId,
    ) -> Result<Option<Execution>, crate::domain::repository::RepositoryError> {
        Ok(self.0.lock().unwrap().get(&id).cloned())
    }
    async fn count_running(
        &self,
        _: &TenantId,
    ) -> Result<u64, crate::domain::repository::RepositoryError> {
        Ok(0)
    }
}

/// The supervisor's observer as the execution service is to the record: an
/// iteration started, failed or completed on the execution.
struct RecordingObserver {
    records: Arc<Records>,
    execution_id: ExecutionId,
}

#[async_trait]
impl SupervisorObserver for RecordingObserver {
    async fn on_iteration_start(&self, _iteration: u8, prompt: &str) {
        self.records.update(self.execution_id, |e| {
            e.start_iteration(prompt.to_string())
                .expect("iteration starts");
        });
    }
    async fn on_console_output(&self, _iteration: u8, _stream: &str, _content: &str) {}
    async fn on_iteration_complete(&self, _iteration: u8, result: &str, _exit_code: i64) {
        self.records.update(self.execution_id, |e| {
            e.complete_iteration(result.to_string())
        });
    }
    async fn on_iteration_fail(&self, _iteration: u8, error: &str) {
        self.records.update(self.execution_id, |e| {
            e.fail_iteration(IterationError {
                message: error.to_string(),
                details: None,
            })
        });
    }
    async fn on_instance_spawned(&self, _iteration: u8, _instance_id: &InstanceId) {}
    async fn on_instance_terminated(&self, _iteration: u8, _instance_id: &InstanceId) {}
    async fn on_validation_complete(&self, _: u8, _: &ValidationResults, _: bool) {}
    /// As the execution monitor: the iteration recorded exhausted, with the
    /// history the next try is opened from.
    async fn on_iteration_exhausted(
        &self,
        iteration: u8,
        by: crate::domain::execution::ExhaustedBy,
    ) {
        self.records.update(self.execution_id, |e| {
            let constructed = crate::domain::execution::ConstructedHistory::after(
                &e.iterations,
                iteration,
                chrono::Utc::now(),
            );
            e.store_constructed_history(
                iteration,
                crate::domain::execution::Exhaustion {
                    by,
                    constructed: Some(constructed),
                },
            )
            .expect("the iteration exists");
        });
    }
}

struct OneAgent(Agent);

#[async_trait]
impl AgentLifecycleService for OneAgent {
    async fn list_agent_versions_by_name(
        &self,
        _: &crate::domain::tenant::TenantId,
        _: &str,
    ) -> anyhow::Result<Vec<crate::domain::agent::Agent>> {
        Ok(Vec::new())
    }

    async fn change_agent_status(
        &self,
        _: &crate::domain::tenant::TenantId,
        _: &str,
        _: Option<&str>,
        _: crate::domain::agent::AgentStatus,
    ) -> anyhow::Result<crate::domain::repository::StatusChange<crate::domain::agent::Agent>> {
        Ok(crate::domain::repository::StatusChange::NotFound)
    }

    async fn deploy_agent_for_tenant(
        &self,
        _: &TenantId,
        _: AgentManifest,
        _: bool,
        _: crate::domain::agent::AgentScope,
        _: Option<&UserIdentity>,
    ) -> anyhow::Result<AgentId> {
        anyhow::bail!("not exercised")
    }
    async fn get_agent_for_tenant(&self, _: &TenantId, _: AgentId) -> anyhow::Result<Agent> {
        Ok(self.0.clone())
    }
    async fn update_agent_for_tenant(
        &self,
        _: &TenantId,
        _: AgentId,
        _: AgentManifest,
    ) -> anyhow::Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn list_agents_for_tenant(&self, _: &TenantId) -> anyhow::Result<Vec<Agent>> {
        Ok(vec![self.0.clone()])
    }
    async fn lookup_agent_for_tenant(
        &self,
        _: &TenantId,
        _: &str,
    ) -> anyhow::Result<Option<AgentId>> {
        Ok(Some(self.0.id))
    }
    async fn lookup_agent_visible_for_tenant(
        &self,
        _: &TenantId,
        _: &str,
    ) -> anyhow::Result<Option<AgentId>> {
        Ok(Some(self.0.id))
    }
    async fn lookup_agent_for_tenant_with_version(
        &self,
        _: &TenantId,
        _: &str,
        _: &str,
    ) -> anyhow::Result<Option<AgentId>> {
        anyhow::bail!("not exercised")
    }
    async fn list_agents_visible_for_tenant(&self, _: &TenantId) -> anyhow::Result<Vec<Agent>> {
        Ok(vec![self.0.clone()])
    }
    async fn list_versions_for_tenant(
        &self,
        _: &TenantId,
        _: AgentId,
    ) -> anyhow::Result<Vec<AgentVersion>> {
        Ok(vec![])
    }
}

struct NoOpPublisher;

#[async_trait]
impl crate::domain::fsal::EventPublisher for NoOpPublisher {
    async fn publish_storage_event(&self, _event: crate::domain::events::StorageEvent) {}
}

fn agent(iteration_timeout: &str, llm_timeout_seconds: u64) -> Agent {
    let manifest: AgentManifest = serde_yaml::from_str(&format!(
        r#"
apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: inner-loop-test-agent
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
    isolation: inherit
    model: {ALIAS}
  execution:
    mode: iterative
    max_retries: 2
    iteration_timeout: "{iteration_timeout}"
    llm_timeout_seconds: {llm_timeout_seconds}
  tools: []
"#
    ))
    .unwrap();
    Agent {
        id: AgentId::new(),
        tenant_id: TenantId::default(),
        scope: crate::domain::agent::AgentScope::default(),
        name: manifest.metadata.name.clone(),
        manifest,
        status: AgentStatus::Active,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

fn every_tool_context() -> SecurityContext {
    SecurityContext {
        name: CONTEXT.to_string(),
        description: "inner loop test".to_string(),
        capabilities: vec![crate::domain::security_context::Capability {
            tool_pattern: "*".to_string(),
            path_allowlist: None,
            command_allowlist: None,
            subcommand_allowlist: None,
            domain_allowlist: None,
            max_response_size: None,
            rate_limit: None,
            max_concurrent: None,
            env_var_denylist: None,
        }],
        deny_list: vec![],
        metadata: crate::domain::security_context::SecurityContextMetadata {
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            version: 1,
        },
    }
}

/// The alias table the daemon hands its judges, with the test alias's room.
fn alias_table() -> Arc<dyn JudgeContextSource> {
    let providers: Vec<LLMProviderConfig> = serde_yaml::from_str(&format!(
        r#"- name: test
  type: openai-compatible
  endpoint: "https://api.example.invalid/v1"
  enabled: true
  models:
    - alias: {ALIAS}
      model: test-model
      capabilities: ["chat"]
      context_window: {CONTEXT_WINDOW}
      max_output_tokens: {MAX_OUTPUT_TOKENS}
"#
    ))
    .expect("provider block parses");
    Arc::new(AliasTableJudgeContext::from_providers(&providers))
}

// ---------------------------------------------------------------------------
// The model
// ---------------------------------------------------------------------------

type Turn = Box<dyn Fn(&[ChatMessage]) -> Result<ChatResponse, LLMError> + Send + Sync>;

/// Answers the n-th call with the n-th turn; records each conversation.
struct ScriptedModel {
    turns: Vec<Turn>,
    calls: StdMutex<Vec<Vec<ChatMessage>>>,
    /// Each call's structured output schema and the number of tools it
    /// offered, in call order.
    asked: StdMutex<Vec<(Option<Value>, usize)>>,
    /// The calls (by index) that never answer, as a silent model does.
    silent: Vec<usize>,
}

impl ScriptedModel {
    fn conversation(&self, call: usize) -> Vec<ChatMessage> {
        self.calls.lock().unwrap()[call].clone()
    }
}

#[async_trait]
impl LLMProvider for ScriptedModel {
    async fn generate(
        &self,
        _prompt: &str,
        _options: &GenerationOptions,
    ) -> Result<crate::domain::llm::GenerationResponse, LLMError> {
        unimplemented!("not used by the inner loop")
    }
    async fn generate_chat(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSchema],
        options: &GenerationOptions,
    ) -> Result<ChatResponse, LLMError> {
        self.asked
            .lock()
            .unwrap()
            .push((options.structured_output.clone(), tools.len()));
        let n = {
            let mut calls = self.calls.lock().unwrap();
            calls.push(messages.to_vec());
            calls.len() - 1
        };
        if self.silent.contains(&n) {
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        }
        let turn = self
            .turns
            .get(n)
            .unwrap_or_else(|| panic!("the model was called {} times", n + 1));
        turn(messages)
    }
    async fn health_check(&self) -> Result<(), LLMError> {
        Ok(())
    }
}

fn run_command(args: serde_json::Value) -> Turn {
    Box::new(move |_| {
        Ok(ChatResponse::ToolCalls {
            calls: vec![ChatToolCall {
                id: format!("call-{}", uuid::Uuid::new_v4()),
                name: "cmd.run".to_string(),
                arguments: args.clone(),
            }],
            usage: TokenUsage::default(),
        })
    })
}

/// The model calls `tool` with `args`.
fn call_tool(tool: &str, args: serde_json::Value) -> Turn {
    let tool = tool.to_string();
    Box::new(move |_| {
        Ok(ChatResponse::ToolCalls {
            calls: vec![ChatToolCall {
                id: format!("call-{}", uuid::Uuid::new_v4()),
                name: tool.clone(),
                arguments: args.clone(),
            }],
            usage: TokenUsage::default(),
        })
    })
}

fn answer(text: &str) -> Turn {
    let text = text.to_string();
    Box::new(move |_| {
        Ok(ChatResponse::FinalText(GenerationResponse {
            text: text.clone(),
            usage: TokenUsage::default(),
            provider: "test".to_string(),
            model: "test-model".to_string(),
            finish_reason: FinishReason::Stop,
        }))
    })
}

fn fails(text: &str) -> Turn {
    let text = text.to_string();
    Box::new(move |_| Err(LLMError::Network(text.clone())))
}

/// The provider ends the generation at its time limit after 120.5 s, as
/// Workers AI did in execution eea195cd (HTTP 408, code 3046), in the error
/// the adapter builds for it.
fn ended_at_the_time_limit() -> Turn {
    Box::new(|_| {
        Err(
            crate::infrastructure::llm::openai::provider_time_limit_error(
                "test-model",
                120_500,
                r#"{"errors":[{"message":"AiError: AiError: Request timeout","code":3046}]}"#,
            ),
        )
    })
}

// ---------------------------------------------------------------------------
// The container
// ---------------------------------------------------------------------------

/// Runs one dispatch message through the real bootstrap's `run_dispatch`.
async fn bootstrap_run_dispatch(message: &OrchestratorMessage, execution_id: &str) -> Value {
    let bootstrap = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../assets/bootstrap.py")
        .canonicalize()
        .expect("assets/bootstrap.py");
    let script = format!(
        "import importlib.util, json, sys\n\
         sys.dont_write_bytecode = True\n\
         spec = importlib.util.spec_from_file_location('b', {path:?})\n\
         b = importlib.util.module_from_spec(spec); spec.loader.exec_module(b)\n\
         msg = json.loads(sys.stdin.read())\n\
         sys.stdout.write(json.dumps(b.run_dispatch(msg, sys.argv[1])))\n",
        path = bootstrap.to_string_lossy()
    );
    let mut child = tokio::process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(execution_id)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("python3 runs the bootstrap");
    {
        use tokio::io::AsyncWriteExt;
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(serde_json::to_string(message).unwrap().as_bytes())
            .await
            .unwrap();
    }
    let out = child.wait_with_output().await.unwrap();
    assert!(
        out.status.success(),
        "run_dispatch failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("a dispatch_result")
}

/// The agent's container: its bootstrap's loop against the inner loop.
struct BootstrapContainer {
    inner_loop: Arc<InnerLoopService>,
    agent_id: AgentId,
    execution_id: ExecutionId,
    iteration: StdMutex<u8>,
}

#[async_trait]
impl AgentRuntime for BootstrapContainer {
    async fn spawn(&self, config: RuntimeConfig) -> Result<InstanceId, RuntimeError> {
        let n = config
            .env
            .get("AEGIS_ITERATION")
            .and_then(|s| s.parse().ok())
            .unwrap_or(1);
        *self.iteration.lock().unwrap() = n;
        Ok(InstanceId::new(format!("container-{n}")))
    }

    async fn execute(
        &self,
        _id: &InstanceId,
        input: TaskInput,
    ) -> Result<TaskOutput, RuntimeError> {
        let iteration = *self.iteration.lock().unwrap();
        let execution_id = self.execution_id.to_string();
        // As the container runtime tells a bootstrap that exited non-zero.
        let failed = |e: anyhow::Error| RuntimeError::ExecutionFailedWithLogs {
            error: format!("the orchestrator answered an error: {e}"),
            logs: vec![],
            exit_code: Some(1),
        };
        let mut message = self
            .inner_loop
            .handle_agent_message(AgentMessage::Generate {
                agent_id: self.agent_id.to_string(),
                execution_id: execution_id.clone(),
                iteration_number: iteration,
                prompt: input.prompt.clone(),
                messages: Vec::new(),
                model_alias: ALIAS.to_string(),
            })
            .await
            .map_err(failed)?;
        loop {
            match message {
                OrchestratorMessage::Dispatch { dispatch_id, .. } => {
                    let result = bootstrap_run_dispatch(&message, &execution_id).await;
                    message = self
                        .inner_loop
                        .handle_agent_message(AgentMessage::DispatchResult {
                            execution_id: execution_id.clone(),
                            dispatch_id,
                            exit_code: result["exit_code"].as_i64().unwrap() as i32,
                            stdout: result["stdout"].as_str().unwrap().to_string(),
                            stderr: result["stderr"].as_str().unwrap().to_string(),
                            duration_ms: result["duration_ms"].as_u64().unwrap(),
                            truncated: result["truncated"].as_bool().unwrap(),
                        })
                        .await
                        .map_err(failed)?;
                }
                OrchestratorMessage::Final { content, .. } => {
                    return Ok(TaskOutput {
                        result: Value::String(content),
                        logs: vec![],
                        tool_calls: vec![],
                        exit_code: 0,
                        trajectory: vec![],
                    });
                }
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

/// A judge that passes every output and keeps what it was given.
#[derive(Default)]
struct RecordingJudge {
    given: Arc<StdMutex<Vec<ValidationContext>>>,
}

#[async_trait]
impl GradientValidator for RecordingJudge {
    async fn validate(&self, ctx: &ValidationContext) -> anyhow::Result<GradientResult> {
        self.given.lock().unwrap().push(ctx.clone());
        Ok(GradientResult {
            score: 1.0,
            confidence: 1.0,
            reasoning: "ok".to_string(),
            signals: vec![],
            metadata: HashMap::new(),
        })
    }
}

/// A judge that fails the first answer it is given and passes every later
/// one: a try the loop answered for is followed by the next.
#[derive(Default)]
struct RejectsTheFirstAnswer {
    judged: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl GradientValidator for RejectsTheFirstAnswer {
    async fn validate(&self, _ctx: &ValidationContext) -> anyhow::Result<GradientResult> {
        let first = self
            .judged
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            == 0;
        Ok(GradientResult {
            score: if first { 0.0 } else { 1.0 },
            confidence: 1.0,
            reasoning: if first { "not yet" } else { "ok" }.to_string(),
            signals: vec![],
            metadata: HashMap::new(),
        })
    }
}

/// A pipeline of one [`RejectsTheFirstAnswer`].
fn rejecting_the_first_answer() -> Arc<ValidationPipeline> {
    Arc::new(ValidationPipeline::new(vec![ValidatorEntry {
        kind: ValidatorKind::Semantic,
        validator: Box::new(RejectsTheFirstAnswer::default()),
        min_score: 0.5,
        min_confidence: 0.0,
    }]))
}

// ---------------------------------------------------------------------------
// The daemon's world
// ---------------------------------------------------------------------------

struct World {
    records: Arc<Records>,
    inner_loop: Arc<InnerLoopService>,
    model: Arc<ScriptedModel>,
    agent: Agent,
    execution_id: ExecutionId,
    /// The volumes the file tools find for an execution.
    volumes: crate::application::nfs_gateway::NfsVolumeRegistry,
    /// The volume records the file system layer reads.
    volume_records: Arc<crate::infrastructure::repositories::InMemoryVolumeRepository>,
    /// The bus the tool events are published on.
    tool_events: Arc<EventBus>,
    /// The run's grant on the dispatch gateway, which its launch mints.
    grant: Option<DispatchGrant>,
}

async fn world(agent: Agent, turns: Vec<Turn>) -> World {
    world_full(agent, turns, Vec::new(), every_tool_context()).await
}

/// [`world`], with the model silent on the calls `silent` names.
async fn world_with_silent_calls(agent: Agent, turns: Vec<Turn>, silent: Vec<usize>) -> World {
    world_full(agent, turns, silent, every_tool_context()).await
}

/// A world whose execution runs under `context`.
async fn world_in(agent: Agent, turns: Vec<Turn>, context: SecurityContext) -> World {
    world_full(agent, turns, Vec::new(), context).await
}

/// A world with the model silent on the calls `silent` names, whose
/// execution runs under `context`.
async fn world_full(
    agent: Agent,
    turns: Vec<Turn>,
    silent: Vec<usize>,
    context: SecurityContext,
) -> World {
    let records = Arc::new(Records::default());
    let mut execution = Execution::new_with_id(
        ExecutionId::new(),
        agent.id,
        ExecutionInput {
            intent: Some("count the ticks".to_string()),
            input: json!({}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        },
        5,
        CONTEXT.to_string(),
    );
    execution.tenant_id = agent.tenant_id.clone();
    let execution_id = execution.id;
    records.0.lock().unwrap().insert(execution_id, execution);

    let contexts =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    contexts.save(context).await.unwrap();
    let storage_root =
        std::env::temp_dir().join(format!("aegis-inner-loop-tests-{}", uuid::Uuid::new_v4()));
    let volume_records =
        Arc::new(crate::infrastructure::repositories::InMemoryVolumeRepository::new());
    let fsal = Arc::new(crate::domain::fsal::AegisFSAL::new(
        Arc::new(
            crate::infrastructure::storage::LocalHostStorageProvider::new(&storage_root).unwrap(),
        ),
        volume_records.clone(),
        Arc::new(parking_lot::RwLock::new(HashMap::new())),
        Arc::new(NoOpPublisher),
    ));
    let volumes = crate::application::nfs_gateway::NfsVolumeRegistry::new();
    let tool_events = Arc::new(EventBus::new(64));
    let tools = ToolInvocationService::new(
        Arc::new(
            crate::infrastructure::seal::session_repository::InMemorySealSessionRepository::new(),
        ),
        contexts,
        Arc::new(crate::infrastructure::seal::middleware::SealMiddleware::new()),
        Arc::new(crate::infrastructure::tool_router::ToolRouter::new(
            crate::infrastructure::tool_router::ToolRouter::builtin_dispatchers(),
        )),
        fsal,
        volumes.clone(),
        Arc::new(OneAgent(agent.clone())),
        records.clone(),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        tool_events.clone(),
        None,
    );
    let model = Arc::new(ScriptedModel {
        turns,
        calls: StdMutex::new(Vec::new()),
        asked: StdMutex::new(Vec::new()),
        silent,
    });
    // The test alias declares `structured_output`, as production's `judge`
    // does, so the schema a call asks for reaches the model.
    let registry = ProviderRegistry::new_for_test(model.clone(), None, 1, 0)
        .with_structured_output_alias(ALIAS);
    let inner_loop = Arc::new(
        InnerLoopService::new(Arc::new(tools), records.clone(), Arc::new(registry))
            .with_context_source(alias_table()),
    );
    let grant = DispatchCapabilities::global().mint(execution_id, agent.tenant_id.clone());
    World {
        records,
        inner_loop,
        model,
        agent,
        execution_id,
        volumes,
        volume_records,
        tool_events,
        grant: Some(grant),
    }
}

impl World {
    /// The supervisor's loop over this world's container, as the execution
    /// service runs it for the agent.
    async fn run(
        &self,
        validation: Option<Arc<ValidationPipeline>>,
    ) -> Result<String, RuntimeError> {
        let container = Arc::new(BootstrapContainer {
            inner_loop: self.inner_loop.clone(),
            agent_id: self.agent.id,
            execution_id: self.execution_id,
            iteration: StdMutex::new(0),
        });
        let mut env = HashMap::new();
        env.insert(
            "AEGIS_EXECUTION_ID".to_string(),
            self.execution_id.to_string(),
        );
        let config = RuntimeConfig {
            language: "python".to_string(),
            version: "3.12".to_string(),
            isolation: "process".to_string(),
            env,
            issued_env: Default::default(),
            image_pull_policy: crate::domain::agent::ImagePullPolicy::IfNotPresent,
            container_uid: 1000,
            container_gid: 1000,
            resources: ResourceLimits {
                cpu_millis: None,
                memory_bytes: None,
                disk_bytes: None,
                timeout_seconds: None,
            },
            execution: self
                .agent
                .manifest
                .spec
                .execution
                .clone()
                .unwrap_or_default(),
            volumes: Vec::new(),
            keep_container_on_failure: false,
            image: "python:3.12".to_string(),
            bootstrap_path: None,
            execution_id: self.execution_id,
            workflow_execution_id: None,
            program_files: Vec::new(),
            program_input: None,
            filesystem: None,
        };
        let max_retries = config.execution.max_retries;
        Supervisor::new(container)
            .with_execution_repository(self.records.clone())
            .run_loop(
                config,
                ExecutionInput {
                    intent: Some("count the ticks".to_string()),
                    input: json!({}),
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                },
                max_retries,
                Arc::new(RecordingObserver {
                    records: self.records.clone(),
                    execution_id: self.execution_id,
                }),
                CancellationToken::new(),
                validation,
            )
            .await
    }
}

/// The future of a tool call does not hold the future of each tool it may
/// dispatch to. In a build without optimisation a poll also keeps a copy of
/// what it awaits on the thread's stack, and one that held them all overflowed
/// a thread of 2 MiB.
#[tokio::test]
async fn a_tool_calls_future_does_not_hold_its_dispatch() {
    let w = world(agent("60s", 30), vec![answer("done")]).await;
    let tools = w.inner_loop.tool_invocation_service.clone();
    let call = tools.invoke_tool_internal(
        &w.agent.id,
        w.execution_id,
        w.agent.tenant_id.clone(),
        1,
        Vec::new(),
        "cmd.run".to_string(),
        json!({}),
    );
    let bytes = std::mem::size_of_val(&call);
    assert!(
        bytes <= 16 * 1024,
        "a tool call's future holds {bytes} bytes"
    );
}

/// DEC-35: a fault of the platform's own is one sentence with a request id
/// for the model, the try's step, the dispatch event and the tool event.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_platform_fault_is_one_sentence_with_a_request_id() {
    // This world has no tool catalog, so the listing is not served.
    let w = world(
        agent("60s", 30),
        vec![
            call_tool("aegis.tools.list", json!({})),
            answer("I could not list them"),
        ],
    )
    .await;
    w.records.update(w.execution_id, |e| {
        e.start_iteration("count the ticks".to_string()).unwrap();
    });
    let mut tool_events = w.tool_events.subscribe();
    let answered = w.generate().await;
    assert!(
        matches!(answered, Ok(OrchestratorMessage::Final { .. })),
        "the try answered {answered:?}"
    );

    let record = w.records.get(w.execution_id);
    let steps = record.iterations[0].trajectory.clone().unwrap_or_default();
    let step = steps.first().and_then(|s| s.error.clone()).unwrap();
    let dispatched = w.records.events_named("ToolDispatched");
    assert_eq!(dispatched[0]["status"], "failed", "{dispatched:?}");
    assert_eq!(dispatched[0]["sentence"], step.as_str());
    assert_eq!(
        last_tool_message(&w.model.conversation(1)),
        format!("Tool execution error: {step}")
    );
    let mut failed = Vec::new();
    while let Ok(event) = tool_events.try_recv() {
        if let DomainEvent::MCP(crate::domain::events::MCPToolEvent::InvocationFailed {
            invocation_id,
            error,
            ..
        }) = event
        {
            assert!(
                error
                    .message
                    .ends_with(&format!("(request id {})", invocation_id.0)),
                "{}",
                error.message
            );
            failed.push(error.message);
        }
    }
    assert_eq!(failed.len(), 1, "{failed:?}");
    for shown in [&step, &failed[0]] {
        assert!(shown.contains("Nothing was done"), "{shown}");
        assert!(shown.contains("(request id "), "{shown}");
        assert!(!shown.contains("catalog"), "{shown}");
    }
}

/// The text the model was shown as the result of its last tool call.
fn last_tool_message(conversation: &[ChatMessage]) -> String {
    conversation
        .iter()
        .rev()
        .find(|m| m.role == "tool")
        .map(|m| m.content.as_text())
        .expect("a tool message")
}

fn first_user_message(conversation: &[ChatMessage]) -> String {
    conversation
        .iter()
        .find(|m| m.role == "user")
        .map(|m| m.content.as_text())
        .expect("a user message")
}

const TICKS: &str = "for i in $(seq 1 100); do echo tick $i; sleep 1; done";

// ---------------------------------------------------------------------------
// The tests
// ---------------------------------------------------------------------------

/// The reproduction of 2026-10-05: a try's command left at its default
/// timeout would run to the try's own end, the container would be ended with
/// it, and the next try was told only "timed out". Now the command's timeout
/// is lowered below the time left in the try, the command ends first with
/// its own timeout result and its output so far, inside the same try, and
/// the result says the timeout was lowered; and when the try still fails,
/// the next try is told what it ran, with that result.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_past_its_tries_time_ends_first_and_the_next_try_is_told_what_it_did() {
    // An 8 s try; a model call bounded at 30 s, so 4 s (half the try) are
    // kept after a command for the model to read its result.
    let w = world(
        agent("8s", 30),
        vec![
            run_command(json!({"command": TICKS, "cwd": "/tmp"})),
            fails("model call failed: 502"),
            answer("the ticks were counted"),
        ],
    )
    .await;

    let started = std::time::Instant::now();
    let outcome = w.run(None).await;
    assert_eq!(
        outcome.expect("the second try answers"),
        "the ticks were counted"
    );

    // Try 1: the command ended inside the try with its own result.
    let seen = last_tool_message(&w.model.conversation(1));
    assert!(seen.contains("tick 1"), "its output so far: {seen}");
    assert!(
        seen.contains("[AEGIS] Command timed out after"),
        "its own timeout result: {seen}"
    );
    assert!(
        seen.contains("lowered from 600 s"),
        "the cap is stated where it bit: {seen}"
    );
    let try_one = w.records.get(w.execution_id).iterations[0].clone();
    let error = try_one.error.expect("try 1 failed").message;
    assert!(
        !error.contains("timed out after 8"),
        "the command, not the try's clock, ended first: {error}"
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(30));

    // Try 2 is told what try 1 did.
    let told = first_user_message(&w.model.conversation(2));
    assert!(told.contains("What the previous tries did"), "{told}");
    assert!(told.contains("Try 1"), "{told}");
    assert!(told.contains("seq 1 100"), "the command it ran: {told}");
    assert!(told.contains("tick 1"), "its output so far: {told}");
    assert!(
        told.contains("[AEGIS] Command timed out after"),
        "its result: {told}"
    );
    assert!(
        told.contains("model call failed: 502"),
        "how it ended: {told}"
    );
}

/// A 300,000-byte output (the size the run of 2026-10-05 sent whole) enters
/// the model's conversation as its head and its tail under the bound, an
/// eighth of the alias's prompt limit, with the cut stated in words; the
/// output as produced is stored whole in the trajectory the judges are given
/// (U19 unchanged).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_output_enters_the_conversation_as_head_and_tail_and_is_kept_whole() {
    let w = world(
        agent("120s", 30),
        vec![
            run_command(json!({
                "command": "python3 -c \"import sys; sys.stdout.write('HEAD' + 'x' * 299992 + 'TAIL')\"",
                "cwd": "/tmp"
            })),
            answer("done"),
        ],
    )
    .await;
    assert_eq!(w.inner_loop.conversation_output_bound(ALIAS), BOUND);

    let judge = RecordingJudge::default();
    let given = judge.given.clone();
    let pipeline = Arc::new(ValidationPipeline::new(vec![ValidatorEntry {
        kind: ValidatorKind::Semantic,
        validator: Box::new(judge),
        min_score: 0.5,
        min_confidence: 0.0,
    }]));
    assert_eq!(w.run(Some(pipeline)).await.expect("answered"), "done");

    let seen = last_tool_message(&w.model.conversation(1));
    assert!(
        seen.len() <= BOUND + 2_000,
        "the conversation's copy is {} bytes against a bound of {BOUND}",
        seen.len()
    );
    let seen_json: Value = serde_json::from_str(&seen).expect("the tool message is JSON");
    let stdout = seen_json["stdout"].as_str().unwrap();
    assert!(stdout.starts_with("HEAD"), "{}", &stdout[..40]);
    assert!(stdout.ends_with("TAIL"), "{}", &stdout[stdout.len() - 40..]);
    assert!(stdout.contains("300000 bytes"), "the true size is stated");
    let notice = seen_json["context_notice"].as_str().unwrap_or_default();
    assert!(
        notice.contains("trajectory") && notice.contains("/workspace"),
        "where the whole output is: {notice}"
    );

    // The judges are given the output as it was produced, whole.
    let given = given.lock().unwrap();
    assert_eq!(given.len(), 1);
    let step = &given[0].tool_trajectory[0];
    let stored: Value = serde_json::from_str(step.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(stored["stdout"].as_str().unwrap().len(), 300_000);
    assert!(stored.get("context_notice").is_none());
}

/// A world whose try started 4 s ago under an 8 s bound: 4 s left, more
/// than the 2 s a model call keeps for its answer's way back, so the model is
/// called, and not more than the 4 s a try keeps after a command for the
/// model, so the try clock refuses the command the model asks for.
async fn a_try_with_no_time_left(turns: Vec<Turn>) -> World {
    let w = world(agent("8s", 30), turns).await;
    w.records.update(w.execution_id, |e| {
        e.start_iteration("count the ticks".to_string()).unwrap();
        e.iterations[0].started_at = chrono::Utc::now() - chrono::Duration::seconds(4);
    });
    w
}

impl World {
    /// The try's first generate request, as the bootstrap sends it.
    async fn generate(&self) -> anyhow::Result<OrchestratorMessage> {
        self.inner_loop
            .handle_agent_message(AgentMessage::Generate {
                agent_id: self.agent.id.to_string(),
                execution_id: self.execution_id.to_string(),
                iteration_number: 1,
                prompt: "count the ticks".to_string(),
                messages: Vec::new(),
                model_alias: ALIAS.to_string(),
            })
            .await
    }
}

/// AEGIS ADR-141, Update of 2026-10-15 (`try-end-answers-from-facts`),
/// amending Question 2's ruling of the Update of 2026-10-14: the first
/// command the try clock refuses is not run, and the try ends there,
/// exhausted by the try clock, with the loop's own answer written from the
/// try's facts in R3's form: "Files written:" and each file the execution
/// created or changed, with its bytes and content. The model is not called
/// again; the refusal's sentence stays in the step's record and its event.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_try_clock_refusal_ends_the_try_with_the_loops_answer() {
    let w = a_try_with_no_time_left(vec![
        call_tool(
            "fs.write",
            json!({"path": "/workspace/r/a.py", "content": LEFT_CONTENT}),
        ),
        run_command(json!({"command": "echo never", "cwd": "/tmp"})),
        answer("as far as I got"),
    ])
    .await
    .with_a_writable_workspace()
    .await;
    let outcome = w.generate().await;
    let mut complaints = Vec::new();
    let expected = format!(
        "Files written:\n/workspace/r/a.py ({} bytes)\n```\n{LEFT_CONTENT}\n```",
        LEFT_CONTENT.len()
    );
    match &outcome {
        Ok(OrchestratorMessage::Final { content, .. }) if *content == expected => {}
        other => complaints.push(format!(
            "the try did not end with the loop's answer {expected:?}: {other:?}"
        )),
    }
    let calls = w.model.calls.lock().unwrap().len();
    if calls != 2 {
        complaints.push(format!(
            "the model was called after the try clock refused its command: {calls} calls"
        ));
    }
    let statuses = w.dispatch_statuses();
    if statuses != ["succeeded", "refused try_time_limit"] {
        complaints.push(format!("the calls were {statuses:?}"));
    }
    let record = w.records.get(w.execution_id);
    let steps = record.iterations[0].trajectory.clone().unwrap_or_default();
    match steps.as_slice() {
        [written, refused]
            if written.status == "succeeded"
                && refused.status == "refused"
                && refused.error.as_deref().is_some_and(|e| {
                    e.starts_with("[AEGIS] cmd.run was not run: this try has")
                        && e.ends_with("The try ends here.")
                }) => {}
        other => complaints.push(format!("the try's trajectory is {other:?}")),
    }
    match &record.iterations[0].exhausted {
        Some(crate::domain::execution::Exhaustion {
            by: crate::domain::execution::ExhaustedBy::TryClock,
            constructed: Some(history),
        }) if history.files == ["/workspace/r/a.py"] => {}
        other => complaints.push(format!("the iteration's end is {other:?}")),
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// The Update of 2026-10-15 (`try-end-answers-from-facts`), clause 1: a try
/// that wrote nothing and that the try clock ends answers so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_try_clock_refusal_after_no_write_answers_that_no_file_was_written() {
    let w = a_try_with_no_time_left(vec![
        run_command(json!({"command": "echo never", "cwd": "/tmp"})),
        answer("as far as I got"),
    ])
    .await;
    let outcome = w.generate().await;
    match &outcome {
        Ok(OrchestratorMessage::Final { content, .. })
            if content == "No file was written or changed in this try." => {}
        other => panic!("the try did not end with the loop's answer: {other:?}"),
    }
    assert_eq!(w.model.calls.lock().unwrap().len(), 1);
}

/// A try of 900 s whose model calls are bounded at 120 s keeps 130 s after a
/// command: one model call and the result's way back (the Forge's tester).
#[test]
fn a_900_s_try_with_120_s_model_calls_keeps_130_s_after_a_command() {
    assert_eq!(
        command_margin_secs(120, std::time::Duration::from_secs(900)),
        130
    );
}

/// AEGIS ADR-131 U34, U34a: the try clock's refusal is an event of the
/// execution's log carrying its sentence, its layer, the try and the
/// arguments as the model wrote them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_try_clock_refusal_is_an_event_with_its_sentence_and_layer() {
    let w = a_try_with_no_time_left(vec![
        run_command(json!({"command": "echo never", "cwd": "/tmp"})),
        answer("as far as I got"),
    ])
    .await;
    let _ = w.generate().await;
    let dispatched = w.records.events_named("ToolDispatched");
    let mut complaints = Vec::new();
    match dispatched.as_slice() {
        [event] => {
            if event["status"] != "refused" {
                complaints.push(format!("status {}", event["status"]));
            }
            if event["refused_by"] != "try_time_limit" {
                complaints.push(format!("refused_by {}", event["refused_by"]));
            }
            let sentence = event["sentence"].as_str().unwrap_or_default();
            if !(sentence.contains("cmd.run was not run") && sentence.contains("s left")) {
                complaints.push(format!("sentence {:?}", event["sentence"]));
            }
            if event["tool"] != "cmd.run" || event["iteration_number"] != 1 {
                complaints.push(format!(
                    "tool {} in try {}",
                    event["tool"], event["iteration_number"]
                ));
            }
            if event["arguments"] != json!({"command": "echo never", "cwd": "/tmp"}) {
                complaints.push(format!("arguments {}", event["arguments"]));
            }
            if event["stdin_given"] != false {
                complaints.push(format!("stdin_given {}", event["stdin_given"]));
            }
        }
        other => complaints.push(format!(
            "the refused command is {} ToolDispatched events: {other:?}",
            other.len()
        )),
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// AEGIS ADR-131 U34, U34a, U34b: a call the execution's security context
/// refuses is a `refused` event with the security context's sentence and
/// layer, and a `refused` step of the trajectory.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_security_context_refusal_is_a_refused_event_and_a_refused_step() {
    let mut context = every_tool_context();
    context.deny_list = vec!["cmd.run".to_string()];
    let w = world_in(
        agent("60s", 30),
        vec![
            run_command(json!({"command": "rm -rf /tmp/x", "cwd": "/tmp"})),
            answer("I could not run it"),
        ],
        context,
    )
    .await;
    w.records.update(w.execution_id, |e| {
        e.start_iteration("count the ticks".to_string()).unwrap();
    });
    let answered = w.generate().await;
    let mut complaints = Vec::new();
    if !matches!(answered, Ok(OrchestratorMessage::Final { .. })) {
        complaints.push(format!("the try answered {answered:?}"));
    }
    let dispatched = w.records.events_named("ToolDispatched");
    match dispatched.as_slice() {
        [event] => {
            if event["status"] != "refused" || event["refused_by"] != "security_context" {
                complaints.push(format!(
                    "status {} refused_by {}",
                    event["status"], event["refused_by"]
                ));
            }
            let sentence = event["sentence"].as_str().unwrap_or_default();
            if !sentence.contains("explicitly denied") {
                complaints.push(format!("sentence {:?}", event["sentence"]));
            }
            if event["arguments"] != json!({"command": "rm -rf /tmp/x", "cwd": "/tmp"}) {
                complaints.push(format!("arguments {}", event["arguments"]));
            }
        }
        other => complaints.push(format!(
            "the refused call is {} ToolDispatched events: {other:?}",
            other.len()
        )),
    }
    let record = w.records.get(w.execution_id);
    let steps = record.iterations[0].trajectory.clone().unwrap_or_default();
    if steps.first().map(|s| s.status.as_str()) != Some("refused") {
        complaints.push(format!("the trajectory's step is {steps:?}"));
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// AEGIS DEC-44 clause 4: an agent from a custom image is held to its
/// security context as any other is. The call is refused by the orchestrator
/// and never handed to the container.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_custom_images_call_outside_its_context_is_refused() {
    let mut custom = agent("60s", 30);
    custom.manifest.spec.runtime.language = None;
    custom.manifest.spec.runtime.version = None;
    custom.manifest.spec.runtime.image = Some("ghcr.io/example/custom:v1".to_string());
    assert_eq!(
        custom.manifest.spec.runtime.runtime_type(),
        crate::domain::agent::RuntimeType::Custom
    );
    let mut context = every_tool_context();
    context.deny_list = vec!["cmd.run".to_string()];
    let w = world_in(
        custom,
        vec![
            run_command(json!({"command": "rm -rf /tmp/x", "cwd": "/tmp"})),
            answer("I could not run it"),
        ],
        context,
    )
    .await;
    w.records.update(w.execution_id, |e| {
        e.start_iteration("remove the directory".to_string())
            .unwrap();
    });

    let answered = w.generate().await;

    assert!(
        matches!(answered, Ok(OrchestratorMessage::Final { .. })),
        "{answered:?}"
    );
    let dispatched = w.records.events_named("ToolDispatched");
    assert_eq!(dispatched.len(), 1, "{dispatched:?}");
    assert_eq!(dispatched[0]["status"], "refused", "{dispatched:?}");
    assert_eq!(
        dispatched[0]["refused_by"], "security_context",
        "{dispatched:?}"
    );
}

/// AEGIS ADR-131 U34: each dispatch of a try is an event, in order, with the
/// arguments as the model wrote them (a relative `fs.write` path, before the
/// orchestrator makes it absolute); a command handed to the container is
/// `dispatched`, then ends `failed` with its exit code and its error output's
/// last line, or `succeeded`; every generation before them is an
/// `LlmInteraction`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_dispatch_is_an_event_in_order_with_the_models_arguments() {
    let w = world(
        agent("60s", 30),
        vec![
            call_tool(
                "fs.write",
                json!({"path": "notes.txt", "content": "seven and a half"}),
            ),
            run_command(json!({"command": "echo out; echo bad >&2; exit 3", "cwd": "/tmp"})),
            run_command(json!({"command": "printf ok", "cwd": "/tmp"})),
            answer("done"),
        ],
    )
    .await;
    let _ = w.run(None).await;
    let events = w.records.events();
    let kinds: Vec<String> = events
        .iter()
        .map(|(name, fields)| match name.as_str() {
            "ToolDispatched" => format!(
                "ToolDispatched {} {}",
                fields["tool"].as_str().unwrap_or_default(),
                fields["status"].as_str().unwrap_or_default()
            ),
            "ToolDispatchEnded" => format!(
                "ToolDispatchEnded {}",
                fields["status"].as_str().unwrap_or_default()
            ),
            other => other.to_string(),
        })
        .collect();
    let fs_write_status = events
        .iter()
        .find(|(n, f)| n == "ToolDispatched" && f["tool"] == "fs.write")
        .and_then(|(_, f)| f["status"].as_str().map(str::to_string))
        .unwrap_or_else(|| "none".to_string());
    let expected: Vec<String> = [
        "LlmInteraction".to_string(),
        format!("ToolDispatched fs.write {fs_write_status}"),
        "LlmInteraction".to_string(),
        "ToolDispatched cmd.run dispatched".to_string(),
        "ToolDispatchEnded failed".to_string(),
        "LlmInteraction".to_string(),
        "ToolDispatched cmd.run dispatched".to_string(),
        "ToolDispatchEnded succeeded".to_string(),
        "LlmInteraction".to_string(),
    ]
    .to_vec();
    let mut complaints = Vec::new();
    if kinds != expected {
        complaints.push(format!(
            "the events are {kinds:?}, not in the order of the try's dispatches {expected:?}"
        ));
    }
    let dispatched = w.records.events_named("ToolDispatched");
    let arguments: Vec<Value> = dispatched.iter().map(|e| e["arguments"].clone()).collect();
    let written = vec![
        json!({"path": "notes.txt", "content": "seven and a half"}),
        json!({"command": "echo out; echo bad >&2; exit 3", "cwd": "/tmp"}),
        json!({"command": "printf ok", "cwd": "/tmp"}),
    ];
    if arguments != written {
        complaints.push(format!(
            "the arguments are {arguments:?}, not as the model wrote them"
        ));
    }
    let indexes: Vec<Value> = dispatched.iter().map(|e| e["call_index"].clone()).collect();
    if indexes != vec![json!(0), json!(1), json!(2)] {
        complaints.push(format!("the call indexes are {indexes:?}"));
    }
    let ended = w.records.events_named("ToolDispatchEnded");
    match ended.as_slice() {
        [failed, succeeded] => {
            if failed["exit_code"] != 3
                || failed["sentence"] != "exited with code 3: bad"
                || failed["call_index"] != 1
            {
                complaints.push(format!("the failed command ended {failed}"));
            }
            if succeeded["exit_code"] != 0
                || succeeded.get("sentence").is_some()
                || succeeded["call_index"] != 2
            {
                complaints.push(format!("the succeeded command ended {succeeded}"));
            }
            if failed["dispatch_id"]
                != dispatched
                    .get(1)
                    .map(|d| d["dispatch_id"].clone())
                    .unwrap_or_default()
            {
                complaints.push("the failed command's end names another dispatch".to_string());
            }
        }
        other => complaints.push(format!("the commands ended as {other:?}")),
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// AEGIS ADR-131 U34c: a `cmd.run`'s standard input is named given, and its
/// text is kept out of the event.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commands_stdin_is_named_given_and_its_text_kept_out() {
    let w = world(
        agent("60s", 30),
        vec![
            // `wc -c` reads its input and writes only its length, so no
            // output carries the text either.
            run_command(json!({"command": "wc -c", "cwd": "/tmp", "stdin": "the secret words"})),
            answer("done"),
        ],
    )
    .await;
    let _ = w.run(None).await;
    let dispatched = w.records.events_named("ToolDispatched");
    let mut complaints = Vec::new();
    match dispatched.as_slice() {
        [event] => {
            if event["stdin_given"] != true {
                complaints.push(format!("stdin_given {}", event["stdin_given"]));
            }
            if event["arguments"] != json!({"command": "wc -c", "cwd": "/tmp"}) {
                complaints.push(format!("arguments {}", event["arguments"]));
            }
        }
        other => complaints.push(format!("the command is {} events: {other:?}", other.len())),
    }
    let all = serde_json::to_string(&w.records.events()).unwrap();
    if all.contains("the secret words") {
        complaints.push("an event carries the standard input's text".to_string());
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// AEGIS ADR-131 U34, U34d: every generation of a try is an `LlmInteraction`
/// with its text: the first with the try's prompt and the calls it made, the
/// next with the results it was given and its answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_generation_is_an_llm_interaction_with_its_text() {
    let w = world(
        agent("60s", 30),
        vec![
            run_command(json!({"command": "printf seventeen", "cwd": "/tmp"})),
            answer("all done: seventeen"),
        ],
    )
    .await;
    let _ = w.run(None).await;
    let generations = w.records.events_named("LlmInteraction");
    let mut complaints = Vec::new();
    match generations.as_slice() {
        [first, second] => {
            let prompt = first["prompt"].as_str().unwrap_or_default();
            if !prompt.contains("count the ticks") {
                complaints.push(format!("the first prompt is {prompt:?}"));
            }
            let calls: Value = serde_json::from_str(first["response"].as_str().unwrap_or_default())
                .unwrap_or(Value::Null);
            if calls[0]["name"] != "cmd.run" || calls[0]["id"].as_str().is_none() {
                complaints.push(format!("the first response is {}", first["response"]));
            }
            if !second["prompt"]
                .as_str()
                .unwrap_or_default()
                .contains("seventeen")
            {
                complaints.push(format!("the second prompt is {}", second["prompt"]));
            }
            if second["response"] != "all done: seventeen" {
                complaints.push(format!("the second response is {}", second["response"]));
            }
            if first["iteration_number"] != 1 || second["iteration_number"] != 1 {
                complaints.push("a generation names another try".to_string());
            }
        }
        other => complaints.push(format!(
            "the try's two generations are {} LlmInteraction events: {other:?}",
            other.len()
        )),
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// A command still running when its try was cut off is named in the next
/// try's history as such, with how long it had run.
#[test]
fn a_command_still_running_when_the_try_was_cut_off_is_named_with_how_long_it_ran() {
    let started = chrono::Utc::now() - chrono::Duration::seconds(700);
    let mut try_one = Execution::new_with_id(
        ExecutionId::new(),
        AgentId::new(),
        ExecutionInput {
            intent: None,
            input: json!({}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        },
        5,
        CONTEXT.to_string(),
    );
    try_one.start_iteration("task".to_string()).unwrap();
    try_one.fail_iteration(IterationError {
        message: "Execution failed: Execution timed out after 600 seconds".to_string(),
        details: None,
    });
    let iteration = &mut try_one.iterations[0];
    iteration.ended_at = Some(started + chrono::Duration::seconds(600));
    iteration.trajectory = Some(vec![
        TrajectoryStep {
            tool_name: "fs.write".to_string(),
            arguments_json: json!({"path": "/workspace/solve.py", "content": "print(1)"})
                .to_string(),
            status: "succeeded".to_string(),
            result_json: Some(json!({"written": true}).to_string()),
            error: None,
        },
        TrajectoryStep {
            tool_name: "cmd.run".to_string(),
            arguments_json: json!({"command": "python /workspace/solve.py"}).to_string(),
            status: "dispatched".to_string(),
            result_json: Some(
                json!({"running_since": started.to_rfc3339(), "timeout_secs": 600}).to_string(),
            ),
            error: None,
        },
    ]);
    let told = previous_tries_section(&try_one.iterations, 2, BOUND);
    assert!(told.contains("python /workspace/solve.py"), "{told}");
    assert!(told.contains("still running"), "{told}");
    assert!(told.contains("600 s"), "how long it ran: {told}");
    assert!(told.contains("/workspace/solve.py"), "{told}");
    assert!(told.contains("timed out after 600 seconds"), "{told}");
}

// ---------------------------------------------------------------------------
// AEGIS ADR-135 D5, ADR-005 O7e: a text answer where a tool call was required
// ---------------------------------------------------------------------------

/// An agent of one try whose `spec` ends with `tail`.
fn requiring_agent(tail: &str) -> Agent {
    let manifest: AgentManifest = serde_yaml::from_str(&format!(
        r#"
apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: requiring-agent
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
    isolation: inherit
    model: {ALIAS}
  tools:
    - cmd.run
{tail}
"#
    ))
    .unwrap();
    Agent {
        id: AgentId::new(),
        tenant_id: TenantId::default(),
        scope: crate::domain::agent::AgentScope::default(),
        name: manifest.metadata.name.clone(),
        manifest,
        status: AgentStatus::Active,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

const ONE_TRY: &str = "  execution:\n    mode: iterative\n    max_retries: 1\n    iteration_timeout: \"60s\"\n    llm_timeout_seconds: 30\n";

const PROGRAM_RUN: &str = "printf 7.5";

fn carrying_a_program() -> Agent {
    requiring_agent(&format!(
        "{ONE_TRY}  program:\n    files:\n      - path: solve.py\n        content: print(7.5)\n    run: {PROGRAM_RUN}\n"
    ))
}

fn the_users_after_the_prompt(conversation: &[ChatMessage]) -> Vec<String> {
    conversation
        .iter()
        .filter(|m| m.role == "user")
        .skip(1)
        .map(|m| m.content.as_text())
        .collect()
}

/// T6: an agent carrying a program answers text, is sent back once with the
/// requirement, answers text again, and the try fails with D5's sentence;
/// a command that is not the program's does not meet the requirement.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_where_the_program_had_to_run_is_sent_back_once_then_fails_the_try() {
    let mut complaints = Vec::new();
    let w = world(
        carrying_a_program(),
        vec![
            run_command(json!({"command": "printf other", "cwd": "/tmp"})),
            answer("the total is 7.5"),
            answer("the total is still 7.5"),
        ],
    )
    .await;
    let outcome = w.run(None).await;
    if outcome.is_ok() {
        complaints.push(format!("the run completed: {outcome:?}"));
    }
    let calls = w.model.calls.lock().unwrap().len();
    if calls != 3 {
        complaints.push(format!(
            "the model was called {calls} times; the text answer was to be sent back once"
        ));
    } else {
        let reminded = the_users_after_the_prompt(&w.model.conversation(2));
        let expected_reminder = format!(
            "You answered with text, but this agent must run its program before it answers. \
             Call cmd.run with the command \"{PROGRAM_RUN}\" now, then present its output."
        );
        if reminded != vec![expected_reminder] {
            complaints.push(format!("the model was sent back with {reminded:?}"));
        }
    }
    let record = w.records.get(w.execution_id);
    match record.iterations.first().and_then(|i| i.error.clone()) {
        Some(error) if error.message.contains(TEXT_WHERE_A_TOOL_CALL_WAS_REQUIRED) => {}
        other => complaints.push(format!("the try ended with {other:?}")),
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// T6: sent back once, the model runs the program's command and the try
/// completes with its answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_before_the_program_ran_completes_once_the_program_runs() {
    let w = world(
        carrying_a_program(),
        vec![
            answer("the total is 7.5"),
            run_command(json!({"command": "printf", "args": ["7.5"], "cwd": "/tmp"})),
            answer("7.5"),
        ],
    )
    .await;
    let outcome = w.run(None).await;
    assert_eq!(outcome.expect("the try completes"), "7.5");
    assert!(
        last_tool_message(&w.model.conversation(2)).contains("7.5"),
        "the program's output was the tool result"
    );
}

/// T6: an executor declaring `require_tool_call` that answers text twice
/// fails the try; one that calls a tool completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_executor_that_must_call_a_tool_fails_on_text_and_completes_after_a_call() {
    let tail = format!("{ONE_TRY}    require_tool_call: true\n");
    let w = world(
        requiring_agent(&tail),
        vec![answer("done"), answer("done, really")],
    )
    .await;
    let outcome = w.run(None).await;
    let record = w.records.get(w.execution_id);
    let error = record.iterations[0].error.clone().map(|e| e.message);
    assert!(
        outcome.is_err()
            && error
                .as_deref()
                .is_some_and(|m| m.contains(TEXT_WHERE_A_TOOL_CALL_WAS_REQUIRED)),
        "outcome {outcome:?}, try error {error:?}"
    );

    let w = world(
        requiring_agent(&tail),
        vec![
            run_command(json!({"command": "printf ok", "cwd": "/tmp"})),
            answer("ok"),
        ],
    )
    .await;
    assert_eq!(w.run(None).await.expect("the try completes"), "ok");
}

// ---------------------------------------------------------------------------
// The provider's time limit refines the next try's prompt
// ---------------------------------------------------------------------------

/// The refinement after a time limit of 120.5 s, word for word.
const REFINEMENT_AFTER_120_5_S: &str = "Your previous answer exceeded the model provider's time \
     limit: the provider ended it after 120.5 s, before it finished, so none of it was kept. \
     Answer this time with a tool call that runs a program to compute the result; do not write \
     the computed result in your text.";

/// The refinement after a time limit of 120.5 s for a run whose call offered
/// no tools, word for word.
const REFINEMENT_WITHOUT_TOOLS_AFTER_120_5_S: &str = "Your previous answer exceeded the model \
     provider's time limit: the provider ended it after 120.5 s, before it finished, so none of \
     it was kept. Give a shorter answer this time.";

/// Two tries for an agent that declares `cmd.run`.
const TWO_TRIES: &str = "  execution:\n    mode: iterative\n    max_retries: 2\n    iteration_timeout: \"60s\"\n    llm_timeout_seconds: 30\n";

/// The header paragraph of the previous-tries section, as it ends.
const SECTION_HEADER_END: &str = "Each result is shown as the model saw it then.\n\n";

/// The reproduction of execution eea195cd: the provider ends try 1's model
/// call at its time limit; the next try is not sent the same request with
/// the raw error alone. Its prompt carries the refinement naming the limit,
/// right after the previous-tries section's header and before `## Try 1`,
/// and try 1's record carries the same refinement for `RefinementApplied`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_time_limit_refines_the_next_try_with_the_limit() {
    let w = world(
        requiring_agent(TWO_TRIES),
        vec![ended_at_the_time_limit(), answer("solved by the program")],
    )
    .await;
    let outcome = w.run(None).await;
    assert_eq!(
        outcome.expect("the second try answers"),
        "solved by the program"
    );
    let asked = w.model.asked.lock().unwrap().clone();
    assert!(
        asked.iter().all(|(_, tools)| *tools > 0),
        "every call of this agent must offer tools: {asked:?}"
    );

    let told = first_user_message(&w.model.conversation(1));
    assert!(
        told.contains(&format!(
            "{SECTION_HEADER_END}{REFINEMENT_AFTER_120_5_S}\n\n## Try 1"
        )),
        "try 2's prompt must carry the refinement naming the limit after the section's header and before ## Try 1: {told}"
    );
    let try_one = w.records.get(w.execution_id).iterations[0].clone();
    let refinement = try_one
        .code_changes
        .expect("try 1's record must carry the refinement it was given");
    assert_eq!(
        refinement.diff, REFINEMENT_AFTER_120_5_S,
        "try 1's refinement must be the sentence try 2 was sent"
    );
}

/// Judge execution 718df32b (zaru ITEM-830): the provider ended the first
/// call of a judge that declares no tools at its time limit, the next try was
/// told to answer with a tool call, and the model wrote tool-call syntax as
/// its verdict. A run whose call offered no tools is told the limit and asked
/// for a shorter answer, and no tool call is named.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_time_limit_asks_a_run_without_tools_for_a_shorter_answer() {
    let w = world(
        agent("60s", 30),
        vec![ended_at_the_time_limit(), answer("a short verdict")],
    )
    .await;
    assert_eq!(
        w.run(None).await.expect("the second try answers"),
        "a short verdict"
    );
    let asked = w.model.asked.lock().unwrap().clone();
    assert_eq!(
        asked,
        vec![(None, 0), (None, 0)],
        "no call of this agent offers a tool"
    );

    let try_one = w.records.get(w.execution_id).iterations[0].clone();
    let refinement = try_one
        .code_changes
        .expect("try 1's record must carry the refinement it was given");
    assert!(
        !refinement.diff.contains("tool call"),
        "a run offered no tools must not be asked for a tool call: {}",
        refinement.diff
    );
    assert_eq!(refinement.diff, REFINEMENT_WITHOUT_TOOLS_AFTER_120_5_S);
    let told = first_user_message(&w.model.conversation(1));
    assert!(
        told.contains(&format!(
            "{SECTION_HEADER_END}{REFINEMENT_WITHOUT_TOOLS_AFTER_120_5_S}\n\n## Try 1"
        )),
        "try 2's prompt must carry the refinement try 1's record holds: {told}"
    );
}

/// Another provider error keeps today's path: no refinement on the record
/// and the previous-tries section as it was, the header then `## Try 1`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_provider_error_leaves_the_refinement_as_today() {
    let w = world(
        agent("60s", 30),
        vec![
            Box::new(|_| Err(LLMError::Provider("HTTP 500: upstream boom".to_string()))),
            answer("done"),
        ],
    )
    .await;
    assert_eq!(w.run(None).await.expect("the second try answers"), "done");

    let told = first_user_message(&w.model.conversation(1));
    assert!(
        told.contains(&format!("{SECTION_HEADER_END}## Try 1")),
        "the section must read as today, the header then ## Try 1: {told}"
    );
    assert!(
        told.contains("HTTP 500: upstream boom"),
        "how it ended: {told}"
    );
    assert!(
        !told.contains("exceeded the model provider's time limit"),
        "another provider error must not be told the time limit: {told}"
    );
    let try_one = w.records.get(w.execution_id).iterations[0].clone();
    assert!(
        try_one.code_changes.is_none(),
        "another provider error must leave no refinement, got {:?}",
        try_one.code_changes
    );
}

/// A model silent until the agent's own `llm_timeout_seconds` is not the
/// provider's time limit: no refinement, and the next try is not told one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_primary_is_not_the_providers_time_limit() {
    let w = world_with_silent_calls(
        agent("60s", 1),
        vec![answer("never sent"), answer("done")],
        vec![0],
    )
    .await;
    assert_eq!(w.run(None).await.expect("the second try answers"), "done");

    let told = first_user_message(&w.model.conversation(1));
    assert!(told.contains("llm_timeout_seconds"), "how it ended: {told}");
    assert!(
        !told.contains("exceeded the model provider's time limit"),
        "a silent primary must not be told the provider's limit: {told}"
    );
    let try_one = w.records.get(w.execution_id).iterations[0].clone();
    assert!(
        try_one.code_changes.is_none(),
        "a silent primary must leave no refinement, got {:?}",
        try_one.code_changes
    );
}

/// The refinement's sentences without the seconds, where the provider's
/// error states none, with tools offered and without.
#[test]
fn the_refinement_without_seconds_says_the_provider_ended_it() {
    let limit = crate::infrastructure::llm::registry::ProviderTimeLimit { seconds: None };
    assert_eq!(
        time_limit_refinement(limit, true),
        "Your previous answer exceeded the model provider's time limit: the provider ended it \
         before it finished, so none of it was kept. Answer this time with a tool call that \
         runs a program to compute the result; do not write the computed result in your text."
    );
    assert_eq!(
        time_limit_refinement(limit, false),
        "Your previous answer exceeded the model provider's time limit: the provider ended it \
         before it finished, so none of it was kept. Give a shorter answer this time."
    );
}

// ---------------------------------------------------------------------------
// The repeated-call guard and the deadline at the dispatch site
// ---------------------------------------------------------------------------

/// The sentence a call answered twice alike gets in place of a third run.
const RAN_TWICE_ALIKE: &str =
    "This call was already run 2 times in this try with the same answer; it is not run again.";

/// The search the requirements analyst of run `ea6d7814` (child `e5f2d38f`)
/// ran about fourteen times in one try, 0 matches each time.
fn the_analysts_grep() -> Turn {
    call_tool(
        "fs.grep",
        json!({
            "path": "/workspace/aegis-examples/repo",
            "pattern": "The Forge is AEGIS's built-in development workflow"
        }),
    )
}

impl World {
    /// Gives this world's execution a `/workspace` volume the file tools
    /// find; nothing is stored in it, so `fs.grep` answers 0 matches.
    fn with_an_empty_workspace(self) -> Self {
        self.volumes
            .register(crate::application::nfs_gateway::VolumeRegistration {
                volume_id: crate::domain::volume::VolumeId::new(),
                execution_id: self.execution_id,
                workflow_execution_id: None,
                run_repository: None,
                container_uid: 1000,
                container_gid: 1000,
                policy: crate::domain::fsal::FsalAccessPolicy {
                    read: vec!["/**".to_string()],
                    write: vec!["/**".to_string()],
                },
                mount_point: std::path::PathBuf::from("/workspace"),
                remote_path: String::new(),
            });
        self
    }

    /// Gives this world's execution a `/workspace` volume the file tools
    /// write to and read from, recorded as the file system layer reads it.
    /// (On a host directory a second file created in one directory is
    /// refused, `host-path-create-file-refuses-existing-dir`, so the tests
    /// write each file in a directory of its own.)
    async fn with_a_writable_workspace(self) -> Self {
        use crate::domain::repository::VolumeRepository;
        use crate::domain::volume::{StorageClass, Volume, VolumeBackend, VolumeOwnership};
        let mut volume = Volume::new(
            "workspace".to_string(),
            self.agent.tenant_id.clone(),
            StorageClass::persistent(),
            VolumeBackend::HostPath {
                path: std::path::PathBuf::from("/placeholder"),
            },
            64 * 1024 * 1024,
            VolumeOwnership::execution(self.execution_id),
        )
        .expect("volume");
        volume.backend = VolumeBackend::HostPath {
            path: std::path::PathBuf::from(format!("/hosts/{}", volume.id)),
        };
        volume.mark_available().expect("available");
        self.volume_records.save(&volume).await.expect("saved");
        self.volumes
            .register(crate::application::nfs_gateway::VolumeRegistration {
                volume_id: volume.id,
                execution_id: self.execution_id,
                workflow_execution_id: None,
                run_repository: None,
                container_uid: 1000,
                container_gid: 1000,
                policy: crate::domain::fsal::FsalAccessPolicy {
                    read: vec!["/**".to_string()],
                    write: vec!["/**".to_string()],
                },
                mount_point: std::path::PathBuf::from("/workspace"),
                remote_path: String::new(),
            });
        self
    }

    /// Each `ToolDispatched` event as its status and the layer that refused
    /// it, if any.
    fn dispatch_statuses(&self) -> Vec<String> {
        self.records
            .events_named("ToolDispatched")
            .iter()
            .map(|e| match e["refused_by"].as_str() {
                Some(layer) => format!("{} {layer}", e["status"].as_str().unwrap_or_default()),
                None => e["status"].as_str().unwrap_or_default().to_string(),
            })
            .collect()
    }
}

/// The loop of run `ea6d7814`: the same `fs.grep` four times in one try,
/// each answered 0 matches. The first two run; the third and the fourth are
/// not run, the model is given the guard's sentence in their answer's place,
/// and the try goes on to the model's answer. Each refused call is a
/// `refused` event naming the guard, with the sentence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_answered_twice_alike_is_not_run_a_third_time() {
    let w = world(
        agent("60s", 30),
        vec![
            the_analysts_grep(),
            the_analysts_grep(),
            the_analysts_grep(),
            the_analysts_grep(),
            answer("the sentence is not in the repository"),
        ],
    )
    .await
    .with_an_empty_workspace();
    w.records.update(w.execution_id, |e| {
        e.start_iteration("count the ticks".to_string()).unwrap();
    });
    let answered = w.generate().await;
    let mut complaints = Vec::new();
    if !matches!(answered, Ok(OrchestratorMessage::Final { .. })) {
        complaints.push(format!("the try answered {answered:?}"));
    }
    let statuses = w.dispatch_statuses();
    let expected = vec![
        "succeeded".to_string(),
        "succeeded".to_string(),
        "refused repeated_call".to_string(),
        "refused repeated_call".to_string(),
    ];
    if statuses != expected {
        complaints.push(format!(
            "the four calls were {statuses:?}, not {expected:?}"
        ));
    }
    for (call, seen) in [(1, "0 matches"), (2, "0 matches")] {
        let told = last_tool_message(&w.model.conversation(call));
        if !told.contains("\"count\":0") {
            complaints.push(format!("call {call} was not answered {seen}: {told}"));
        }
    }
    for call in [3, 4] {
        let told = last_tool_message(&w.model.conversation(call));
        if told != RAN_TWICE_ALIKE {
            complaints.push(format!(
                "repeat {} was answered {told:?}, not the guard's sentence",
                call
            ));
        }
    }
    for event in w.records.events_named("ToolDispatched").iter().skip(2) {
        if event["sentence"] != RAN_TWICE_ALIKE {
            complaints.push(format!(
                "the refused event's sentence is {}",
                event["sentence"]
            ));
        }
    }
    let record = w.records.get(w.execution_id);
    let steps: Vec<String> = record.iterations[0]
        .trajectory
        .clone()
        .unwrap_or_default()
        .iter()
        .map(|s| s.status.clone())
        .collect();
    if steps != ["succeeded", "succeeded", "refused", "refused"] {
        complaints.push(format!("the try's trajectory is {steps:?}"));
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// The same call whose answers differ is no repeat: a command printing the
/// clock, asked for four times in one try, runs four times.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_call_answered_differently_runs_every_time() {
    let clock = || run_command(json!({"command": "date +%s%N", "cwd": "/tmp"}));
    let w = world(
        agent("60s", 30),
        vec![clock(), clock(), clock(), clock(), answer("four readings")],
    )
    .await;
    assert_eq!(w.run(None).await.expect("answered"), "four readings");
    let statuses = w.dispatch_statuses();
    assert_eq!(
        statuses,
        vec!["dispatched"; 4],
        "four calls with four different answers were {statuses:?}"
    );
    assert_eq!(w.records.events_named("ToolDispatchEnded").len(), 4);
}

/// Once the execution's time is up nothing more runs (run `ea6d7814`
/// dispatched tool calls for two minutes after its 900 s ran out): since the
/// Update of 2026-10-16 (`tests-load-before-code-2026-10-16`, clause 3) the
/// model is not called with no more of the try left than the seconds kept
/// for its answer's way back, so the try ends before any call is asked for,
/// with the loop's answer, exhausted by its clock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn once_the_executions_time_is_up_the_model_is_not_called() {
    let w = world(
        agent("60s", 30),
        vec![the_analysts_grep(), answer("as far as I got")],
    )
    .await
    .with_an_empty_workspace();
    w.records.update(w.execution_id, |e| {
        e.timeout_seconds = Some(5);
        e.started_at = chrono::Utc::now() - chrono::Duration::seconds(10);
        e.start_iteration("count the ticks".to_string()).unwrap();
        e.iterations[0].started_at = chrono::Utc::now() - chrono::Duration::seconds(10);
    });
    let outcome = w.generate().await;
    let mut complaints = Vec::new();
    match &outcome {
        Ok(OrchestratorMessage::Final { content, .. })
            if content == "No file was written or changed in this try." => {}
        other => complaints.push(format!(
            "the try did not end with the loop's answer: {other:?}"
        )),
    }
    let statuses = w.dispatch_statuses();
    if !statuses.is_empty() {
        complaints.push(format!(
            "calls were dispatched after the deadline: {statuses:?}"
        ));
    }
    let calls = w.model.calls.lock().unwrap().len();
    if calls != 0 {
        complaints.push(format!("the model was called {calls} times"));
    }
    let record = w.records.get(w.execution_id);
    let steps = record.iterations[0].trajectory.clone().unwrap_or_default();
    if !steps.is_empty() {
        complaints.push(format!("the try's trajectory is {steps:?}"));
    }
    match &record.iterations[0].exhausted {
        Some(crate::domain::execution::Exhaustion {
            by: crate::domain::execution::ExhaustedBy::Clock,
            ..
        }) => {}
        other => complaints.push(format!("the iteration's end is {other:?}")),
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// AEGIS ADR-141, Update of 2026-10-16 `tests-load-before-code-2026-10-16`,
/// clause 3 and Trigger (c): a model call is bounded by the try's time left
/// less the seconds kept for its answer's way back (10 s, at most half the
/// try). On run `e7f2c2aa` the coder's last call was still running when the
/// supervisor ended the try at its clock, and the loop's answer from the
/// try's facts was never reached. Here the model never answers its call
/// made with 15 s of a 60 s try left: the loop ends the call 5 s in and
/// answers from the try's facts, and the try is recorded exhausted by its
/// clock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_model_call_the_tries_time_ends_ends_the_try_with_the_loops_answer() {
    let w = world_with_silent_calls(
        agent("60s", 300),
        vec![answer("never: the model is silent here")],
        vec![0],
    )
    .await
    .with_an_empty_workspace();
    w.records.update(w.execution_id, |e| {
        e.start_iteration("change the README".to_string()).unwrap();
        e.iterations[0].started_at = chrono::Utc::now() - chrono::Duration::seconds(45);
    });
    let started = std::time::Instant::now();
    let outcome = w.generate().await;
    let took = started.elapsed();
    let mut complaints = Vec::new();
    match &outcome {
        Ok(OrchestratorMessage::Final { content, .. })
            if content == "No file was written or changed in this try."
                || content.starts_with("Files written:") => {}
        other => complaints.push(format!(
            "the try did not end with the loop's answer: {other:?}"
        )),
    }
    if took > std::time::Duration::from_secs(8) {
        complaints.push(format!(
            "the call ran {took:?}, past the try's time left less 10 s"
        ));
    }
    let calls = w.model.calls.lock().unwrap().len();
    if calls != 1 {
        complaints.push(format!("the model was called {calls} times"));
    }
    match &w.records.get(w.execution_id).iterations[0].exhausted {
        Some(crate::domain::execution::Exhaustion {
            by: crate::domain::execution::ExhaustedBy::Clock,
            ..
        }) => {}
        other => complaints.push(format!("the iteration's end is {other:?}")),
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// The answer a `cmd.run` naming a shell as its program and a program as the
/// shell's first argument gets in place of running.
const SHELL_AS_COMMAND: &str = "[AEGIS] cmd.run was not run: \"bash tail\" would run tail as a shell script. To run the program tail, send command \"tail\" and its arguments as args; to run a shell line, send command \"sh\" and args [\"-c\", \"<line>\"].";

/// On Forge run `c0d37ca8` the coder sent `command: "bash"` with
/// `args: ["tail", …]`: bash read `tail` as a script and each call exited
/// 126, "cannot execute binary file". Such a call is not run: its result is
/// the sentence naming the call to send, the call is a `refused` step and
/// event, and the model is called again in the same try.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shell_given_a_program_as_its_script_is_refused_with_the_call_to_send() {
    let w = world(
        agent("60s", 30),
        vec![
            run_command(json!({"command": "bash", "args": ["tail", "-c", "20", "x"]})),
            answer("I will send tail itself"),
        ],
    )
    .await;
    w.records.update(w.execution_id, |e| {
        e.start_iteration("count the ticks".to_string()).unwrap();
    });
    let outcome = w.generate().await;
    let mut complaints = Vec::new();
    match &outcome {
        Ok(OrchestratorMessage::Final { content, .. }) if content == "I will send tail itself" => {}
        other => complaints.push(format!(
            "the try did not go on to the model's answer: {other:?}"
        )),
    }
    let calls = w.model.calls.lock().unwrap().len();
    if calls != 2 {
        complaints.push(format!("the model was called {calls} times"));
    } else {
        let given = last_tool_message(&w.model.conversation(1));
        if given != SHELL_AS_COMMAND {
            complaints.push(format!("the refused call's result is {given:?}"));
        }
    }
    let record = w.records.get(w.execution_id);
    let steps = record.iterations[0].trajectory.clone().unwrap_or_default();
    if steps.len() != 1 || steps[0].status != "refused" {
        complaints.push(format!("the try's trajectory is {steps:?}"));
    }
    let dispatched = w.records.events_named("ToolDispatched");
    if dispatched.len() != 1
        || dispatched[0]["status"] != "refused"
        || dispatched[0]["sentence"] != SHELL_AS_COMMAND
    {
        complaints.push(format!("the dispatch events are {dispatched:?}"));
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// A shell given a flag (`-c`) or a script (`./run.sh`), and a program sent
/// as the command itself, are handed to the container as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shell_line_a_script_and_a_program_are_dispatched() {
    let mut complaints = Vec::new();
    for args in [
        json!({"command": "bash", "args": ["-c", "echo ok"]}),
        json!({"command": "bash", "args": ["./run.sh"]}),
        json!({"command": "tail", "args": ["-c", "20", "x"]}),
    ] {
        let w = world(agent("60s", 30), vec![run_command(args.clone())]).await;
        w.records.update(w.execution_id, |e| {
            e.start_iteration("count the ticks".to_string()).unwrap();
        });
        match w.generate().await {
            Ok(OrchestratorMessage::Dispatch { .. }) => {}
            other => complaints.push(format!("{args} was answered {other:?}")),
        }
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

// ---------------------------------------------------------------------------
// AEGIS ADR-141, Update of 2026-10-14, R4: a try's call budget
// ---------------------------------------------------------------------------

/// An agent of one 60 s try whose `spec.execution` adds `extra` (each line
/// indented four spaces).
fn agent_executing(extra: &str) -> Agent {
    let manifest: AgentManifest = serde_yaml::from_str(&format!(
        r#"
apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: budget-test-agent
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
    isolation: inherit
    model: {ALIAS}
  execution:
    mode: iterative
    max_retries: 1
    iteration_timeout: "60s"
    llm_timeout_seconds: 30
{extra}
  tools: []
"#
    ))
    .unwrap();
    Agent {
        id: AgentId::new(),
        tenant_id: TenantId::default(),
        scope: crate::domain::agent::AgentScope::default(),
        name: manifest.metadata.name.clone(),
        manifest,
        status: AgentStatus::Active,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

// ---------------------------------------------------------------------------
// How long a judge's command may run (AEGIS ADR-049 D4, ADR-040)
// ---------------------------------------------------------------------------

/// The agent of a one-hour try, so its clock leaves a command its time.
fn an_hours_agent() -> Agent {
    agent("3600s", 30)
}

fn labelled_judge(mut agent: Agent) -> Agent {
    agent
        .manifest
        .metadata
        .labels
        .insert("role".to_string(), "judge".to_string());
    agent
}

/// A world whose model runs one command with `args` beside its line.
async fn asking_for(agent: Agent, args: Value) -> World {
    let mut call = json!({"command": "echo done", "cwd": "/tmp"});
    call.as_object_mut()
        .unwrap()
        .extend(args.as_object().unwrap().clone());
    let w = world(agent, vec![run_command(call)]).await;
    w.records.update(w.execution_id, |e| {
        e.start_iteration("count the ticks".to_string()).unwrap();
    });
    w
}

impl World {
    /// This world's run, launched by a judge's start.
    async fn started_as_judge(mut self) -> Self {
        let id = self.execution_id;
        let customer = self.agent.tenant_id.clone();
        // The first grant goes first: dropping it revokes the run's entry.
        drop(self.grant.take());
        let launch = async { DispatchCapabilities::global().mint(id, customer) };
        self.grant = Some(as_judge(launch).await);
        self
    }

    /// The seconds the command the model asks for is given.
    async fn seconds_given(&self) -> u32 {
        match self.generate().await.expect("the command is dispatched") {
            OrchestratorMessage::Dispatch {
                action: DispatchAction::Exec { timeout_secs, .. },
                ..
            } => timeout_secs,
            other => panic!("no command was dispatched: {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_started_as_a_judge_is_given_at_most_300_s_for_a_command() {
    for (asked, given) in [
        (json!({}), 300),
        (json!({"timeout_secs": 5000}), 300),
        (json!({"timeout_secs": 60}), 60),
    ] {
        // No label says that this agent judges.
        let w = asking_for(an_hours_agent(), asked.clone())
            .await
            .started_as_judge()
            .await;
        assert_eq!(w.seconds_given().await, given, "asked {asked}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_labelled_a_judge_is_given_at_most_300_s_for_a_command() {
    for asked in [json!({}), json!({"timeout_secs": 5000})] {
        let w = asking_for(labelled_judge(an_hours_agent()), asked.clone()).await;
        assert_eq!(w.seconds_given().await, 300, "asked {asked}");
    }
}

/// A child run that judges nothing keeps the times it had, whatever its
/// caller wrote into its input.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_child_run_is_given_the_time_it_asks_for() {
    for (asked, given) in [(json!({}), 600), (json!({"timeout_secs": 1200}), 1200)] {
        let w = asking_for(an_hours_agent(), asked.clone()).await;
        w.records.update(w.execution_id, |e| {
            let parent = crate::domain::execution::ExecutionHierarchy::root(ExecutionId::new());
            e.hierarchy =
                crate::domain::execution::ExecutionHierarchy::child(&parent, e.id).unwrap();
            e.input.input = json!({"validation_context": "semantic_judge"});
        });
        assert_eq!(w.seconds_given().await, given, "asked {asked}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_judges_command_still_ends_inside_its_try() {
    let w = asking_for(agent("200s", 30), json!({}))
        .await
        .started_as_judge()
        .await;
    let given = w.seconds_given().await;
    assert!((100..=160).contains(&given), "{given} s of a 200 s try");
}

/// Without its grant the loop cannot tell what a run was started as, so its
/// command is not run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_without_its_grant_is_given_no_command() {
    let mut w = asking_for(an_hours_agent(), json!({})).await;
    drop(w.grant.take());
    let refused = w.generate().await.expect_err("a command was dispatched");
    assert!(
        refused.to_string().contains("holds no dispatch token"),
        "{refused}"
    );
}

#[test]
fn a_judge_is_told_why_its_command_was_stopped() {
    let asked = DispatchAction::Exec {
        command: "make test".to_string(),
        args: Vec::new(),
        cwd: "/workspace".to_string(),
        env_additions: HashMap::new(),
        timeout_secs: 600,
        max_output_bytes: 1024,
        stdin: None,
    };
    let (_, pending) = fit_command_to_try(asked, None, 0, chrono::Utc::now(), true).unwrap();
    let stderr =
        "[AEGIS] Command timed out after 300s and was ended; its output until then is above.";
    let stopped = command_result_as_produced(-1, "", stderr, false, Some(&pending));
    assert_eq!(
        stopped["timeout_notice"],
        "[AEGIS] This command was stopped at 300 s, the longest a judge's command may run."
    );
    let ended = command_result_as_produced(0, "ok", "", false, Some(&pending));
    assert!(ended.get("timeout_notice").is_none(), "{ended}");
}

/// The judge the tool gate asks before a call is started as a judge. It is
/// told the agent's task, so the agent has one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_tool_gates_judge_is_started_as_a_judge() {
    let w = world(
        agent_executing(
            "    tool_validation:\n      - type: semantic\n        judge_agent: the-judge\n        criteria: sound\n  task:\n    instruction: count the ticks",
        ),
        vec![
            run_command(json!({"command": "echo done", "cwd": "/tmp"})),
            answer("not judged"),
        ],
    )
    .await;
    // The judge does not run here, so what the try answers is not asked.
    let _ = w.generate().await;
    assert_eq!(*w.records.2.lock().unwrap(), vec![Some(true)]);
}

/// A search of the empty workspace for `pattern`: a distinct call per
/// pattern, answered 0 matches, never a repeat.
fn grep_args(pattern: &str) -> serde_json::Value {
    json!({"path": "/workspace", "pattern": pattern})
}

/// The model asks for every call of `calls` in one turn.
fn calls_in_one_turn(calls: Vec<(&str, serde_json::Value)>) -> Turn {
    let calls: Vec<(String, serde_json::Value)> = calls
        .into_iter()
        .map(|(tool, args)| (tool.to_string(), args))
        .collect();
    Box::new(move |_| {
        Ok(ChatResponse::ToolCalls {
            calls: calls
                .iter()
                .map(|(tool, args)| ChatToolCall {
                    id: format!("call-{}", uuid::Uuid::new_v4()),
                    name: tool.clone(),
                    arguments: args.clone(),
                })
                .collect(),
            usage: TokenUsage::default(),
        })
    })
}

/// The sentence a call past a budget of `budget` calls is refused with.
fn past_the_budget(tool: &str, budget: u32) -> String {
    format!(
        "[AEGIS] {tool} was not run: this try has made its {budget} tool calls, the most one \
         try makes. The try ends here."
    )
}

impl World {
    /// The world's execution with its first iteration started, as the
    /// supervisor leaves it before the try's first generate request.
    fn with_the_first_try_started(self) -> Self {
        self.records.update(self.execution_id, |e| {
            e.start_iteration("count the ticks".to_string()).unwrap();
        });
        self
    }
}

/// R4: with `max_tool_calls: 3` the model's fourth call is not run: it is a
/// refused `ToolDispatched` naming the call budget, the try ends with the
/// refusal's sentence, and the model is not called again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_past_the_budget_is_refused_not_run_and_ends_the_try() {
    let w = world(
        agent_executing("    max_tool_calls: 3"),
        vec![
            call_tool("fs.grep", grep_args("one")),
            call_tool("fs.grep", grep_args("two")),
            call_tool("fs.grep", grep_args("three")),
            call_tool("fs.grep", grep_args("four")),
            answer("never reached"),
        ],
    )
    .await
    .with_an_empty_workspace()
    .with_the_first_try_started();
    let outcome = w.generate().await;
    let mut complaints = Vec::new();
    let sentence = past_the_budget("fs.grep", 3);
    match &outcome {
        Ok(OrchestratorMessage::Final { content, .. })
            if content == "No file was written or changed in this try." => {}
        other => complaints.push(format!(
            "the try did not end with the loop's answer: {other:?}"
        )),
    }
    let calls = w.model.calls.lock().unwrap().len();
    if calls != 4 {
        complaints.push(format!("the model was called {calls} times, not 4"));
    }
    let statuses = w.dispatch_statuses();
    let expected = ["succeeded", "succeeded", "succeeded", "refused call_budget"];
    if statuses != expected {
        complaints.push(format!("the calls were {statuses:?}, not {expected:?}"));
    }
    if let Some(event) = w.records.events_named("ToolDispatched").get(3) {
        if event["sentence"] != sentence.as_str() {
            complaints.push(format!(
                "the refused event's sentence is {}",
                event["sentence"]
            ));
        }
    }
    let steps: Vec<String> = w.records.get(w.execution_id).iterations[0]
        .trajectory
        .clone()
        .unwrap_or_default()
        .iter()
        .map(|s| s.status.clone())
        .collect();
    if steps != ["succeeded", "succeeded", "succeeded", "refused"] {
        complaints.push(format!("the try's trajectory is {steps:?}"));
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// R4: two calls asked for in one turn count two: with `max_tool_calls: 3`,
/// two turns of two calls run three and refuse the fourth.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_calls_in_one_turn_count_two_against_the_budget() {
    let w = world(
        agent_executing("    max_tool_calls: 3"),
        vec![
            calls_in_one_turn(vec![
                ("fs.grep", grep_args("one")),
                ("fs.grep", grep_args("two")),
            ]),
            calls_in_one_turn(vec![
                ("fs.grep", grep_args("three")),
                ("fs.grep", grep_args("four")),
            ]),
            answer("never reached"),
        ],
    )
    .await
    .with_an_empty_workspace()
    .with_the_first_try_started();
    let outcome = w.generate().await;
    let mut complaints = Vec::new();
    if !matches!(&outcome, Ok(OrchestratorMessage::Final { .. })) {
        complaints.push(format!("the try ended {outcome:?}"));
    }
    let statuses = w.dispatch_statuses();
    let expected = ["succeeded", "succeeded", "succeeded", "refused call_budget"];
    if statuses != expected {
        complaints.push(format!("the calls were {statuses:?}, not {expected:?}"));
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// R4, a guard of the default: a manifest that sets no budget runs 50 calls
/// (here 25 turns of two) and refuses the 51st.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unset_budget_runs_fifty_calls_and_refuses_the_fifty_first() {
    let mut turns: Vec<Turn> = (0..25)
        .map(|n| {
            calls_in_one_turn(vec![
                ("fs.grep", grep_args(&format!("a{n}"))),
                ("fs.grep", grep_args(&format!("b{n}"))),
            ])
        })
        .collect();
    turns.push(call_tool("fs.grep", grep_args("the fifty-first")));
    turns.push(answer("never reached"));
    let w = world(agent_executing(""), turns)
        .await
        .with_an_empty_workspace()
        .with_the_first_try_started();
    let outcome = w.generate().await;
    let mut complaints = Vec::new();
    if !matches!(&outcome, Ok(OrchestratorMessage::Final { .. })) {
        complaints.push(format!("the try ended {outcome:?}"));
    }
    let statuses = w.dispatch_statuses();
    let ran = statuses.iter().filter(|s| *s == "succeeded").count();
    if ran != 50 || statuses.last().map(String::as_str) != Some("refused call_budget") {
        complaints.push(format!(
            "{ran} calls ran; the last was {:?}",
            statuses.last()
        ));
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

// ---------------------------------------------------------------------------
// AEGIS ADR-141, Update of 2026-10-14, R2: a try that runs out of its budget
// is followed by one opened from a constructed history
// ---------------------------------------------------------------------------

/// The content try 1 writes to the file it leaves.
const LEFT_CONTENT: &str = "def test_readme():\n    assert True\n";

/// The fourteenth proof's shape, shortened: try 1 writes `a.py`, writes and
/// deletes `b.py`, lists `a.py`'s directory eleven times (two run, nine
/// refused as repeats), and its clock ends it while the model is silent. Try
/// 2 opens with the prompt as try 1 had it, then a constructed `fs.list` of
/// `a.py`'s directory and a constructed `fs.read` of `a.py` with its true
/// content, as its own completed calls (correction C3): no replay of try 1,
/// no paragraph naming it, nothing about how it ended, nothing of `b.py` or
/// of the refusals. The facts stay on the record. The opening ends with the
/// prefilled assistant turn "Files written:\n" (the R2 amendment
/// `r2-iteration-owns-prior-work-2026-10-14`), and the model's reply is the
/// rest of that answer: the try answers "Files written:\n" then the reply.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_try_after_an_exhausted_one_opens_from_a_constructed_history() {
    let mut turns: Vec<Turn> = vec![
        call_tool(
            "fs.write",
            json!({"path": "/workspace/t/a.py", "content": LEFT_CONTENT}),
        ),
        call_tool(
            "fs.write",
            json!({"path": "/workspace/u/b.py", "content": "print(2)\n"}),
        ),
        call_tool("fs.delete", json!({"path": "/workspace/u/b.py"})),
    ];
    for _ in 0..11 {
        turns.push(call_tool("fs.list", json!({"path": "/workspace/t"})));
    }
    turns.push(answer("never: the model is silent here"));
    turns.push(answer("the tests are written"));
    let w = world_with_silent_calls(agent("8s", 30), turns, vec![14])
        .await
        .with_a_writable_workspace()
        .await;

    let outcome = w.run(Some(rejecting_the_first_answer())).await;
    let mut complaints = Vec::new();
    if !matches!(
        outcome.as_deref(),
        Ok("Files written:\nthe tests are written")
    ) {
        complaints.push(format!("the execution ended {outcome:?}"));
    }
    let record = w.records.get(w.execution_id);
    match record.iterations.first().and_then(|i| i.exhausted.as_ref()) {
        Some(e) if e.by == crate::domain::execution::ExhaustedBy::Clock => {}
        other => complaints.push(format!("try 1's end is {other:?}")),
    }
    let calls = w.model.calls.lock().unwrap().len();
    if calls != 16 {
        complaints.push(format!("the model was called {calls} times, not 16"));
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }
    // A guard: the first try's opening carries no prefill.
    let first = w.model.conversation(0);
    if first.last().map(|m| m.role.as_str()) != Some("user") {
        complaints.push(format!(
            "try 1 opened ending with {:?}",
            first.last().map(|m| (&m.role, m.content.as_text()))
        ));
    }
    let opening = w.model.conversation(15);
    let roles: Vec<&str> = opening.iter().map(|m| m.role.as_str()).collect();
    if roles
        != [
            "system",
            "user",
            "assistant",
            "tool",
            "assistant",
            "tool",
            "assistant",
        ]
    {
        complaints.push(format!("try 2 opened with the messages {roles:?}"));
    }
    match opening.last() {
        Some(m)
            if m.role == "assistant"
                && m.content.as_text() == "Files written:\n"
                && m.tool_calls.is_none() => {}
        other => complaints.push(format!("try 2's opening ends with {other:?}")),
    }
    // Correction C3: the try owns the earlier tries' work; its user message
    // is the prompt as the first try had it, and nothing names another try.
    let user = first_user_message(&opening);
    if user != "count the ticks" {
        complaints.push(format!("the user message is {user:?}"));
    }
    let constructed: Vec<(String, Value)> = opening
        .iter()
        .filter_map(|m| m.tool_calls.as_ref())
        .flatten()
        .map(|c| (c.name.clone(), c.arguments.clone()))
        .collect();
    let expected = vec![
        ("fs.list".to_string(), json!({"path": "/workspace/t"})),
        ("fs.read".to_string(), json!({"path": "/workspace/t/a.py"})),
    ];
    if constructed != expected {
        complaints.push(format!("the constructed calls are {constructed:?}"));
    }
    let results: Vec<String> = opening
        .iter()
        .filter(|m| m.role == "tool")
        .map(|m| m.content.as_text())
        .collect();
    if !results.first().is_some_and(|r| r.contains("a.py")) {
        complaints.push(format!("the listing is {:?}", results.first()));
    }
    let read: Option<Value> = results.get(1).and_then(|r| serde_json::from_str(r).ok());
    if read.as_ref().map(|r| r["content"].clone()) != Some(json!(LEFT_CONTENT)) {
        complaints.push(format!("the read is {:?}", results.get(1)));
    }
    let whole: String = opening
        .iter()
        .map(|m| m.content.as_text())
        .collect::<Vec<_>>()
        .join("\n");
    for absent in [
        "Previous Attempts",
        "What the previous tries did",
        "timed out",
        "Try 1",
        "This task so far",
        "b.py",
        "already run",
    ] {
        if whole.contains(absent) {
            complaints.push(format!("try 2's opening holds {absent:?}"));
        }
    }
    // The facts stay on the record, for the person and the narrative.
    match w.records.get(w.execution_id).iterations[0]
        .exhausted
        .clone()
        .and_then(|e| e.constructed)
    {
        Some(history)
            if history.files == ["/workspace/t/a.py"]
                && history
                    .facts
                    .starts_with("# This task so far\nTry 1 ran 14 tool calls in ")
                && history.facts.ends_with(
                    ": fs.list 11, fs.write 2, fs.delete 1. Files it left: /workspace/t/a.py.",
                ) => {}
        other => complaints.push(format!("the record's constructed history is {other:?}")),
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// The prefill opens the answer of the opening's own turn only: when the
/// model calls a tool instead, the prefill is gone from the conversation
/// that follows, and the try's later answer is the model's text as it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_prefill_is_gone_once_the_model_calls_a_tool_instead() {
    let mut turns: Vec<Turn> = vec![call_tool(
        "fs.write",
        json!({"path": "/workspace/t/a.py", "content": LEFT_CONTENT}),
    )];
    for _ in 0..3 {
        turns.push(call_tool("fs.list", json!({"path": "/workspace/t"})));
    }
    turns.push(answer("never: the model is silent here"));
    turns.push(call_tool("fs.read", json!({"path": "/workspace/t/a.py"})));
    turns.push(answer("done"));
    let w = world_with_silent_calls(agent("8s", 30), turns, vec![4])
        .await
        .with_a_writable_workspace()
        .await;

    let outcome = w.run(Some(rejecting_the_first_answer())).await;
    let mut complaints = Vec::new();
    if !matches!(outcome.as_deref(), Ok("done")) {
        complaints.push(format!("the execution ended {outcome:?}"));
    }
    let calls = w.model.calls.lock().unwrap().len();
    if calls != 7 {
        complaints.push(format!("the model was called {calls} times, not 7"));
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }
    if w.model.conversation(5).last().map(|m| m.content.as_text())
        != Some("Files written:\n".to_string())
    {
        complaints.push("try 2's opening carries no prefill".to_string());
    }
    let after = w.model.conversation(6);
    if after
        .iter()
        .any(|m| m.role == "assistant" && m.content.as_text() == "Files written:\n")
    {
        complaints.push(format!(
            "the prefill is still in the conversation after the tool call: {:?}",
            after.iter().map(|m| m.role.as_str()).collect::<Vec<_>>()
        ));
    }
    if after.last().map(|m| m.role.as_str()) != Some("tool") {
        complaints.push(format!(
            "the second call of try 2 ends with {:?}",
            after.last().map(|m| m.role.as_str())
        ));
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// R2, a guard: a try that ended another way (here its model call failed)
/// keeps today's opening for the next try, the replay of what it did, and
/// is not recorded exhausted; the replay carries no imperative sentence
/// (correction C2, the Update's Question 4).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_try_after_one_that_failed_otherwise_keeps_the_replay() {
    let w = world(
        agent("60s", 30),
        vec![
            run_command(json!({"command": "echo one", "cwd": "/tmp"})),
            fails("model call failed: 502"),
            answer("done"),
        ],
    )
    .await;
    let outcome = w.run(None).await;
    let mut complaints = Vec::new();
    if !matches!(outcome.as_deref(), Ok("done")) {
        complaints.push(format!("the execution ended {outcome:?}"));
    }
    let told = first_user_message(&w.model.conversation(2));
    if !told.contains("What the previous tries did") || told.contains("# This task so far") {
        complaints.push(format!("try 2 was told {told:?}"));
    }
    // The prefill is for the try after an exhausted one only.
    if w.model.conversation(2).last().map(|m| m.role.as_str()) != Some("user") {
        complaints.push("try 2's opening ends with other than its user message".to_string());
    }
    // Correction C2 (Question 4): the replay carries facts only, no
    // imperative sentence.
    if told.contains("Build on what worked") || told.contains("do not repeat what failed") {
        complaints.push(format!(
            "the replay carries the imperative sentence: {told:?}"
        ));
    }
    if w.records.get(w.execution_id).iterations[0]
        .exhausted
        .is_some()
    {
        complaints.push("try 1 was recorded exhausted".to_string());
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// R2 and R4: a try its call budget ends is recorded exhausted by the call
/// budget, with the history the next try is opened from, before the try
/// fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_try_its_call_budget_ends_is_recorded_exhausted() {
    let w = world(
        agent_executing("    max_tool_calls: 2"),
        vec![
            call_tool(
                "fs.write",
                json!({"path": "/workspace/t/a.py", "content": LEFT_CONTENT}),
            ),
            call_tool("fs.grep", grep_args("one")),
            call_tool("fs.grep", grep_args("two")),
            answer("never reached"),
        ],
    )
    .await
    .with_a_writable_workspace()
    .await
    .with_the_first_try_started();
    let outcome = w.generate().await;
    let mut complaints = Vec::new();
    if !matches!(&outcome, Ok(OrchestratorMessage::Final { .. })) {
        complaints.push(format!("the try ended {outcome:?}"));
    }
    match &w.records.get(w.execution_id).iterations[0].exhausted {
        Some(crate::domain::execution::Exhaustion {
            by: crate::domain::execution::ExhaustedBy::CallBudget,
            constructed: Some(history),
        }) if history.calls == 3
            && history.files == ["/workspace/t/a.py"]
            && history
                .facts
                .ends_with(": fs.grep 2, fs.write 1. Files it left: /workspace/t/a.py.") => {}
        other => complaints.push(format!("the iteration's end is {other:?}")),
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

// ---------------------------------------------------------------------------
// AEGIS ADR-141, Update of 2026-10-15 (`try-end-answers-from-facts`): a try
// the loop ends answers from its facts, and the run goes on to its judge
// ---------------------------------------------------------------------------

/// The try's world for the call budget's end: `max_tool_calls: 2`, a try
/// that writes `/workspace/r/a.py`, searches once, and asks for a third call.
async fn a_try_that_writes_then_spends_its_budget() -> World {
    world(
        agent_executing("    max_tool_calls: 2"),
        vec![
            call_tool(
                "fs.write",
                json!({"path": "/workspace/r/a.py", "content": LEFT_CONTENT}),
            ),
            call_tool("fs.grep", grep_args("one")),
            call_tool("fs.grep", grep_args("two")),
            answer("never reached"),
        ],
    )
    .await
    .with_a_writable_workspace()
    .await
}

/// The loop's answer for a try that left `/workspace/r/a.py` holding
/// `LEFT_CONTENT`.
fn the_answer_naming_a_py() -> String {
    format!(
        "Files written:\n/workspace/r/a.py ({} bytes)\n```\n{LEFT_CONTENT}\n```",
        LEFT_CONTENT.len()
    )
}

/// Clause 1 for the call budget: the call past the budget is not run, the
/// try ends exhausted by the call budget, and the loop answers from the
/// try's facts; the model is not called again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_past_the_budget_ends_the_try_with_the_loops_answer() {
    let w = a_try_that_writes_then_spends_its_budget()
        .await
        .with_the_first_try_started();
    let outcome = w.generate().await;
    let mut complaints = Vec::new();
    let expected = the_answer_naming_a_py();
    match &outcome {
        Ok(OrchestratorMessage::Final { content, .. }) if *content == expected => {}
        other => complaints.push(format!(
            "the try did not end with the loop's answer {expected:?}: {other:?}"
        )),
    }
    let calls = w.model.calls.lock().unwrap().len();
    if calls != 3 {
        complaints.push(format!("the model was called {calls} times, not 3"));
    }
    let statuses = w.dispatch_statuses();
    if statuses != ["succeeded", "succeeded", "refused call_budget"] {
        complaints.push(format!("the calls were {statuses:?}"));
    }
    let record = w.records.get(w.execution_id);
    let last = record.iterations[0]
        .trajectory
        .clone()
        .unwrap_or_default()
        .last()
        .cloned();
    if last.as_ref().and_then(|s| s.error.clone()) != Some(past_the_budget("fs.grep", 2)) {
        complaints.push(format!("the refused step is {last:?}"));
    }
    match &record.iterations[0].exhausted {
        Some(crate::domain::execution::Exhaustion {
            by: crate::domain::execution::ExhaustedBy::CallBudget,
            ..
        }) => {}
        other => complaints.push(format!("the iteration's end is {other:?}")),
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// Clauses 2 and 3: on the agent's last try (`max_retries: 1`), a try its
/// call budget ends completes: the container ends normally on the loop's
/// answer, the validation judge is given that answer, and the execution ends
/// with it, never "Max retries exceeded".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_last_try_its_call_budget_ends_is_judged_on_the_loops_answer() {
    let w = a_try_that_writes_then_spends_its_budget().await;
    let judge = RecordingJudge::default();
    let given = judge.given.clone();
    let pipeline = Arc::new(ValidationPipeline::new(vec![ValidatorEntry {
        kind: ValidatorKind::Semantic,
        validator: Box::new(judge),
        min_score: 0.5,
        min_confidence: 0.0,
    }]));
    let started = std::time::Instant::now();
    let outcome = w.run(Some(pipeline)).await;
    let mut complaints = Vec::new();
    let expected = the_answer_naming_a_py();
    if outcome.as_deref().ok() != Some(expected.as_str()) {
        complaints.push(format!("the execution ended {outcome:?}"));
    }
    let given = given.lock().unwrap();
    if given.iter().map(|c| c.output.as_str()).collect::<Vec<_>>() != [expected.as_str()] {
        complaints.push(format!(
            "the judge was given {:?}",
            given.iter().map(|c| &c.output).collect::<Vec<_>>()
        ));
    }
    if started.elapsed() >= std::time::Duration::from_secs(15) {
        complaints.push(format!(
            "the try waited as a failed execution does: {:?}",
            started.elapsed()
        ));
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

// ---------------------------------------------------------------------------
// AEGIS ADR-141, Update of 2026-10-14, R3: an agent declares when its work is
// done, and the loop ends the try on it
// ---------------------------------------------------------------------------

const DONE_WHEN_TWO_UNDER_THE_REPOSITORY: &str = "    done_when:\n      new_files:\n        under: \"{{repository.path}}\"\n        count: \"2\"";

impl World {
    /// The execution's input carries `context_overrides`, the workflow's
    /// blackboard, with the repository at `/workspace/r`.
    fn on_a_blackboard_naming_the_repository(self) -> Self {
        self.records.update(self.execution_id, |e| {
            e.input.input = json!({
                "context_overrides": {"repository": {"path": "/workspace/r"}}
            });
        });
        self
    }
}

fn write_turn(path: &str, content: &str) -> Turn {
    call_tool("fs.write", json!({"path": path, "content": content}))
}

/// R3: with `done_when: {new_files: {under: "{{repository.path}}", count:
/// "2"}}` rendered against the blackboard, the try ends after the second
/// file written under the repository, with the answer the loop writes
/// ("Files written:" then each file's path, bytes and content), and the
/// model is not called again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn done_when_ends_the_try_with_the_files_written() {
    let w = world(
        agent_executing(DONE_WHEN_TWO_UNDER_THE_REPOSITORY),
        vec![
            write_turn("/workspace/r/one/x_test.py", "assert 1\n"),
            write_turn("/workspace/r/two/y_test.py", "assert 2\n"),
            answer("the model should not be called again"),
        ],
    )
    .await
    .with_a_writable_workspace()
    .await
    .on_a_blackboard_naming_the_repository()
    .with_the_first_try_started();
    let outcome = w.generate().await;
    let mut complaints = Vec::new();
    let expected = "Files written:\n/workspace/r/one/x_test.py (9 bytes)\n```\nassert 1\n\n```\n/workspace/r/two/y_test.py (9 bytes)\n```\nassert 2\n\n```";
    match &outcome {
        Ok(OrchestratorMessage::Final { content, .. }) if content == expected => {}
        other => complaints.push(format!("the try ended {other:?}")),
    }
    let calls = w.model.calls.lock().unwrap().len();
    if calls != 2 {
        complaints.push(format!("the model was called {calls} times, not 2"));
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// `done_when` is its agent's author's text: it renders apart from the thread
/// that serves the try.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn done_when_renders_apart_from_the_serving_thread() {
    use crate::infrastructure::template_rendering::rendered_on_this_thread;
    let w = world(
        agent_executing(DONE_WHEN_TWO_UNDER_THE_REPOSITORY),
        vec![answer("nothing to write")],
    )
    .await
    .with_a_writable_workspace()
    .await
    .on_a_blackboard_naming_the_repository()
    .with_the_first_try_started();
    let before = rendered_on_this_thread();
    w.generate().await.expect("the try ends");
    assert_eq!(rendered_on_this_thread(), before);
}

/// R3: a file written then deleted does not count; the try ends when two
/// files the execution created exist, and the answer names those two.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn done_when_does_not_count_a_file_written_then_deleted() {
    let w = world(
        agent_executing(DONE_WHEN_TWO_UNDER_THE_REPOSITORY),
        vec![
            write_turn("/workspace/r/one/x_test.py", "assert 1\n"),
            call_tool("fs.delete", json!({"path": "/workspace/r/one/x_test.py"})),
            write_turn("/workspace/r/two/y_test.py", "assert 2\n"),
            write_turn("/workspace/r/three/z_test.py", "assert 3\n"),
            answer("the model should not be called again"),
        ],
    )
    .await
    .with_a_writable_workspace()
    .await
    .on_a_blackboard_naming_the_repository()
    .with_the_first_try_started();
    let outcome = w.generate().await;
    let mut complaints = Vec::new();
    match &outcome {
        Ok(OrchestratorMessage::Final { content, .. })
            if content.starts_with("Files written:\n/workspace/r/two/y_test.py (9 bytes)")
                && content.contains("/workspace/r/three/z_test.py (9 bytes)")
                && !content.contains("x_test.py") => {}
        other => complaints.push(format!("the try ended {other:?}")),
    }
    let calls = w.model.calls.lock().unwrap().len();
    if calls != 4 {
        complaints.push(format!("the model was called {calls} times, not 4"));
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// R3, a guard: a manifest without `done_when` keeps today's end: after the
/// same two files the model is called again and its text is the answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_done_when_the_model_answers() {
    let w = world(
        agent_executing(""),
        vec![
            write_turn("/workspace/r/one/x_test.py", "assert 1\n"),
            write_turn("/workspace/r/two/y_test.py", "assert 2\n"),
            answer("two tests written"),
        ],
    )
    .await
    .with_a_writable_workspace()
    .await
    .on_a_blackboard_naming_the_repository()
    .with_the_first_try_started();
    let outcome = w.generate().await;
    assert!(
        matches!(&outcome, Ok(OrchestratorMessage::Final { content, .. }) if content == "two tests written"),
        "the try ended {outcome:?}"
    );
    assert_eq!(w.model.calls.lock().unwrap().len(), 3);
}

/// AEGIS ADR-141, Update of 2026-10-15 `upstream-rate-limit-spends-no-try`,
/// clause 2: a try whose model call the provider's rate limit still ends,
/// once the call's retries inside the try's time are spent, is recorded on
/// its iteration exhausted by it, with the history the next try is opened
/// from, and the gateway still sees the rate limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_try_a_rate_limit_ends_is_recorded_exhausted_by_upstream() {
    let rate_limited: Vec<Turn> = (0..60)
        .map(|_| -> Turn { Box::new(|_| Err(LLMError::RateLimit(None))) })
        .collect();
    let w = world(agent("8s", 30), rate_limited).await;
    w.records.update(w.execution_id, |e| {
        e.start_iteration("count the ticks".to_string()).unwrap();
        e.iterations[0].started_at = chrono::Utc::now() - chrono::Duration::seconds(4);
    });

    let outcome = w.generate().await;

    let mut complaints = Vec::new();
    match &outcome {
        Err(e) if e.to_string() == "Rate limit exceeded" => {}
        other => complaints.push(format!("the try did not end on the rate limit: {other:?}")),
    }
    match &w.records.get(w.execution_id).iterations[0].exhausted {
        Some(crate::domain::execution::Exhaustion {
            by: crate::domain::execution::ExhaustedBy::Upstream,
            constructed: Some(_),
        }) => {}
        other => complaints.push(format!("the iteration's end is {other:?}")),
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// The same model error again, for a scripted model's every turn.
fn the_same_error(e: &LLMError) -> LLMError {
    match e {
        LLMError::Network(s) => LLMError::Network(s.clone()),
        LLMError::Authentication(s) => LLMError::Authentication(s.clone()),
        LLMError::RateLimit(d) => LLMError::RateLimit(*d),
        LLMError::ModelNotFound(s) => LLMError::ModelNotFound(s.clone()),
        LLMError::Provider(s) => LLMError::Provider(s.clone()),
        LLMError::InvalidInput(s) => LLMError::InvalidInput(s.clone()),
        LLMError::ServiceUnavailable(s) => LLMError::ServiceUnavailable(s.clone()),
    }
}

/// AEGIS ADR-141, Update of 2026-10-15 `upstream-rate-limit-spends-no-try`,
/// amendment `upstream-rate-limit-spends-no-try-amend-provider-5xx-2026-10-15`:
/// a try whose model call Workers AI's HTTP 500 code 4009 still ends, as the
/// OpenAI adapter reads that answer, is recorded on its iteration exhausted
/// upstream, so the supervisor does not count it (Forge proof 20, run
/// `5c024c91`: CODE's tries were counted and the run failed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_try_ended_by_a_provider_internal_error_is_recorded_upstream() {
    let mut server = mockito::Server::new_async().await;
    let _mock = server
        .mock("POST", "/chat/completions")
        .with_status(500)
        .with_body(r#"{"errors":[{"message":"AiError: AiError: An internal server error occured. (x)","code":4009}],"success":false,"result":{},"messages":[]}"#)
        .create_async()
        .await;
    let adapter = crate::infrastructure::llm::openai::OpenAIAdapter::new(
        server.url(),
        "test-key".to_string(),
        "test-model".to_string(),
        reqwest::header::HeaderMap::new(),
    );
    let answer = LLMProvider::generate_chat(&adapter, &[], &[], &GenerationOptions::default())
        .await
        .expect_err("the provider answers HTTP 500");
    let turns: Vec<Turn> = (0..60)
        .map(|_| -> Turn {
            let answer = the_same_error(&answer);
            Box::new(move |_| Err(the_same_error(&answer)))
        })
        .collect();
    let w = world(agent("8s", 30), turns).await;
    w.records.update(w.execution_id, |e| {
        e.start_iteration("count the ticks".to_string()).unwrap();
        e.iterations[0].started_at = chrono::Utc::now() - chrono::Duration::seconds(4);
    });

    let outcome = w.generate().await;

    let mut complaints = Vec::new();
    if outcome.is_ok() {
        complaints.push(format!(
            "the try did not end on the provider's error: {outcome:?}"
        ));
    }
    match &w.records.get(w.execution_id).iterations[0].exhausted {
        Some(crate::domain::execution::Exhaustion {
            by: crate::domain::execution::ExhaustedBy::Upstream,
            ..
        }) => {}
        other => complaints.push(format!("the iteration's end is {other:?}")),
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// AEGIS ADR-141, Update of 2026-10-15 `upstream-rate-limit-spends-no-try`,
/// amendment `upstream-rate-limit-spends-no-try-amend-bound-2026-10-15`: a
/// try a rate limit ends is answered to the agent's bootstrap, and from it
/// to the task log as the try's failure, with the sentence naming it ended
/// upstream and not counted; the gateway still sees the rate limit (Forge
/// proof 20, run `5c024c91`: the task log read only "upstream_rate_limit:
/// Rate limit exceeded").
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upstream_ended_try_is_on_the_task_log() {
    let rate_limited: Vec<Turn> = (0..60)
        .map(|_| -> Turn { Box::new(|_| Err(LLMError::RateLimit(None))) })
        .collect();
    let w = world(agent("8s", 30), rate_limited).await;
    w.records.update(w.execution_id, |e| {
        e.start_iteration("count the ticks".to_string()).unwrap();
        e.iterations[0].started_at = chrono::Utc::now() - chrono::Duration::seconds(4);
    });

    let outcome = w.generate().await;

    let e = outcome.expect_err("the try ends on the rate limit");
    let failure = e
        .downcast_ref::<crate::infrastructure::llm::registry::ModelCallFailure>()
        .unwrap_or_else(|| panic!("the gateway reads a model call failure, got {e:?}"));
    assert!(
        matches!(failure.error, LLMError::RateLimit(_)),
        "the gateway still sees the rate limit, got {:?}",
        failure.error
    );
    let sentence = failure.client_sentence();
    let opening = format!("The model on alias '{ALIAS}' was over its rate limit for ");
    assert!(
        sentence.starts_with(&opening)
            && sentence.ends_with(" s of retries; this try ended there and is not counted."),
        "the try's failure names it ended upstream and not counted, got {sentence:?}"
    );
}

// ---------------------------------------------------------------------------
// Every reply's tokens are charged (ADR-072, aegis-architecture ITEM-732)
// ---------------------------------------------------------------------------

/// A provider's wire format, for a stand-in that answers in it.
#[derive(Debug, Clone, Copy)]
enum Wire {
    OpenAi,
    /// The tool call written into the message's text, as small models do.
    OpenAiText,
    Anthropic,
    Gemini,
    Ollama,
}

impl Wire {
    /// The provider's `n`-th answer, counted from 1: a tool call, and from
    /// the third on the final text. It used 100 tokens in and 10 out, `n`
    /// times each.
    fn answer(self, n: u32) -> Value {
        let (tokens_in, tokens_out) = (100 * n, 10 * n);
        let arguments = grep_args(&format!("pattern {n}"));
        let calls_a_tool = n < 3;
        match self {
            Wire::OpenAi | Wire::OpenAiText => {
                let call = json!({
                    "function": {"name": "fs.grep", "arguments": arguments.to_string()},
                    "id": format!("call_{n}"),
                    "type": "function"
                });
                let message = match (self, calls_a_tool) {
                    (_, false) => json!({"role": "assistant", "content": "done"}),
                    (Wire::OpenAiText, true) => json!({
                        "role": "assistant",
                        "content": format!(
                            "[{{\"function\":{},\"id\":\"call_{n}\"}}]",
                            call["function"]
                        )
                    }),
                    (_, true) => {
                        json!({"role": "assistant", "content": null, "tool_calls": [call]})
                    }
                };
                json!({
                    "choices": [{"message": message, "finish_reason": "stop"}],
                    "usage": {
                        "prompt_tokens": tokens_in,
                        "completion_tokens": tokens_out,
                        "total_tokens": tokens_in + tokens_out
                    }
                })
            }
            Wire::Anthropic => {
                let block = if calls_a_tool {
                    json!({
                        "type": "tool_use", "id": format!("toolu_{n}"),
                        "name": "fs.grep", "input": arguments
                    })
                } else {
                    json!({"type": "text", "text": "done"})
                };
                json!({
                    "content": [block],
                    "usage": {"input_tokens": tokens_in, "output_tokens": tokens_out},
                    "stop_reason": "end_turn"
                })
            }
            Wire::Gemini => {
                let part = if calls_a_tool {
                    json!({"functionCall": {"name": "fs.grep", "args": arguments}})
                } else {
                    json!({"text": "done"})
                };
                json!({
                    "candidates": [{
                        "content": {"role": "model", "parts": [part]},
                        "finishReason": "STOP"
                    }],
                    "usageMetadata": {
                        "promptTokenCount": tokens_in,
                        "candidatesTokenCount": tokens_out,
                        "totalTokenCount": tokens_in + tokens_out
                    }
                })
            }
            Wire::Ollama => {
                let message = if calls_a_tool {
                    json!({
                        "role": "assistant", "content": "",
                        "tool_calls": [{"function": {"name": "fs.grep", "arguments": arguments}}]
                    })
                } else {
                    json!({"role": "assistant", "content": "done"})
                };
                json!({
                    "message": message, "done": true,
                    "prompt_eval_count": tokens_in, "eval_count": tokens_out
                })
            }
        }
    }

    /// The daemon's adapter for this provider, asking a stand-in on the
    /// loopback interface that gives [`Self::answer`] to each request.
    async fn adapter(self) -> Arc<dyn LLMProvider> {
        use crate::infrastructure::llm::{anthropic, gemini, ollama, openai};
        let asked = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let app = axum::Router::new().fallback(move || {
            let n = asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            async move { axum::Json(self.answer(n)) }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback port");
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.expect("the stand-in") });
        let (key, model) = ("test-key".to_string(), "test-model".to_string());
        match self {
            Wire::OpenAi | Wire::OpenAiText => Arc::new(openai::OpenAIAdapter::new(
                endpoint,
                key,
                model,
                reqwest::header::HeaderMap::new(),
            )),
            Wire::Anthropic => Arc::new(anthropic::AnthropicAdapter::new(endpoint, key, model)),
            Wire::Gemini => Arc::new(gemini::GeminiAdapter::new(endpoint, key, model)),
            Wire::Ollama => Arc::new(ollama::OllamaAdapter::new(endpoint, model)),
        }
    }
}

/// Keeps the model tokens that are counted. With `used_up`, the token limit
/// has no room, so a check counts nothing, as the stored windows do.
#[derive(Default)]
struct CountedTokens {
    used_up: bool,
    counted: StdMutex<Vec<u64>>,
}

#[async_trait]
impl crate::domain::rate_limit::RateLimitEnforcer for CountedTokens {
    async fn check_and_increment(
        &self,
        scope: &crate::domain::rate_limit::RateLimitScope,
        policy: &crate::domain::rate_limit::RateLimitPolicy,
        cost: u64,
    ) -> Result<
        crate::domain::rate_limit::RateLimitDecision,
        crate::domain::rate_limit::RateLimitError,
    > {
        use crate::domain::rate_limit::{RateLimitDecision, RateLimitResourceType};
        let tokens = policy.resource_type == RateLimitResourceType::LlmToken;
        let allowed = !(tokens && self.used_up);
        if tokens && allowed {
            self.counted.lock().unwrap().push(cost);
        }
        Ok(RateLimitDecision {
            allowed,
            resource_type: policy.resource_type.clone(),
            scope: scope.clone(),
            exhausted_bucket: None,
            retry_after_seconds: None,
            remaining: HashMap::new(),
        })
    }

    async fn give_back(
        &self,
        _: &crate::domain::rate_limit::RateLimitScope,
        _: &crate::domain::rate_limit::RateLimitPolicy,
        _: u64,
        _: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), crate::domain::rate_limit::RateLimitError> {
        Ok(())
    }

    async fn remaining(
        &self,
        _: &crate::domain::rate_limit::RateLimitScope,
        _: &crate::domain::rate_limit::RateLimitPolicy,
    ) -> Result<
        HashMap<crate::domain::rate_limit::RateLimitBucket, u64>,
        crate::domain::rate_limit::RateLimitError,
    > {
        Ok(HashMap::new())
    }

    async fn record_report(
        &self,
        _: &crate::domain::rate_limit::RateLimitScope,
        charges: &[(&crate::domain::rate_limit::RateLimitPolicy, u64)],
        _: &str,
    ) -> Result<bool, crate::domain::rate_limit::RateLimitError> {
        let mut counted = self.counted.lock().unwrap();
        counted.extend(charges.iter().map(|(_, cost)| *cost));
        Ok(true)
    }
}

/// The tokens counted for a try of two tool calls and a final text, its model
/// answering over `wire`; on the person's own key with `own_key`.
async fn tokens_counted(wire: Wire, own_key: bool, used_up: bool) -> Vec<u64> {
    let mut w = world(agent("60s", 30), Vec::new())
        .await
        .with_an_empty_workspace()
        .with_the_first_try_started();
    let counted = Arc::new(CountedTokens {
        used_up,
        ..Default::default()
    });
    let mut registry = ProviderRegistry::new_for_test(wire.adapter().await, None, 1, 0);
    if own_key {
        registry = registry.with_a_persons_key(ALIAS);
    }
    w.inner_loop = Arc::new(
        InnerLoopService::new(
            w.inner_loop.tool_invocation_service.clone(),
            w.records.clone(),
            Arc::new(registry),
        )
        .with_context_source(alias_table())
        .with_rate_limiting(
            counted.clone(),
            Arc::new(crate::domain::rate_limit::test_support::TenAMinute),
        ),
    );
    let outcome = w.generate().await;
    assert!(
        matches!(&outcome, Ok(OrchestratorMessage::Final { content, .. }) if content == "done"),
        "{wire:?}: the try ended {outcome:?}"
    );
    let tokens = counted.counted.lock().unwrap().clone();
    tokens
}

/// A reply that calls tools used tokens as a final text does: each provider's
/// usage is kept, and each reply of the try is charged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_that_calls_tools_is_charged_its_tokens_on_every_provider() {
    let mut complaints = Vec::new();
    for wire in [
        Wire::OpenAi,
        Wire::OpenAiText,
        Wire::Anthropic,
        Wire::Gemini,
        Wire::Ollama,
    ] {
        let tokens = tokens_counted(wire, false, false).await;
        if tokens != [110, 220, 330] {
            complaints.push(format!("{wire:?} was charged {tokens:?}"));
        }
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// Tokens are counted once they are spent: a used-up token limit drops none
/// of them from the count, and it ends no try.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tokens_spent_past_the_limit_are_counted_too() {
    assert_eq!(
        tokens_counted(Wire::OpenAi, false, true).await,
        [110, 220, 330]
    );
}

/// A call on a person's own key uses none of the platform's tokens.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_on_a_persons_own_key_is_charged_no_tokens() {
    assert!(tokens_counted(Wire::OpenAi, true, false).await.is_empty());
}

// ---------------------------------------------------------------------------
// A judge's call asks for its verdict schema (zaru ITEM-666)
// ---------------------------------------------------------------------------

/// The verdict schema the judges here declare in their `json_schema` step.
fn verdict_schema() -> Value {
    json!({
        "type": "object",
        "required": ["score", "confidence", "reasoning"],
        "properties": {
            "score": {"type": "number", "minimum": 0.0, "maximum": 1.0},
            "confidence": {"type": "number", "minimum": 0.0, "maximum": 1.0},
            "reasoning": {"type": "string", "minLength": 1}
        }
    })
}

/// An agent with `role` as its label (none when `None`), `tools` as its
/// declared tools, and a `json_schema` validation step holding
/// [`verdict_schema`].
fn validated_agent(role: Option<&str>, tools: &[&str]) -> Agent {
    let labels = role
        .map(|role| format!("  labels:\n    role: \"{role}\"\n"))
        .unwrap_or_default();
    let tools = if tools.is_empty() {
        "  tools: []\n".to_string()
    } else {
        format!(
            "  tools:\n{}",
            tools
                .iter()
                .map(|t| format!("    - {t}\n"))
                .collect::<String>()
        )
    };
    let schema = serde_yaml::to_string(&verdict_schema()).unwrap();
    let schema: String = schema
        .lines()
        .map(|line| format!("          {line}\n"))
        .collect();
    let manifest: AgentManifest = serde_yaml::from_str(&format!(
        r#"
apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: validated-agent
  version: "1.0.0"
{labels}spec:
  runtime:
    language: python
    version: "3.11"
    isolation: inherit
    model: {ALIAS}
{tools}  execution:
    mode: iterative
    max_retries: 1
    iteration_timeout: "60s"
    llm_timeout_seconds: 30
    validation:
      - type: json_schema
        schema:
{schema}"#
    ))
    .unwrap_or_else(|e| panic!("the test agent parses: {e}"));
    Agent {
        id: AgentId::new(),
        tenant_id: TenantId::default(),
        scope: crate::domain::agent::AgentScope::default(),
        name: manifest.metadata.name.clone(),
        manifest,
        status: AgentStatus::Active,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

const A_VERDICT: &str = r#"{"score": 0.9, "confidence": 0.9, "reasoning": "It holds."}"#;

/// Execution 718df32b (2026-12-18): `code-quality-judge` on gemma-4-26b
/// answered `<|tool_call>call:shell {...}` three tries running, and each was
/// refused as "not valid JSON ... line 1 column 1". A judge declares no
/// tools, so its call offers none, and it asks the provider for its declared
/// verdict schema as structured output.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_judges_call_asks_for_its_verdict_schema() {
    let w = world(validated_agent(Some("judge"), &[]), vec![answer(A_VERDICT)]).await;
    let _ = w.run(None).await;
    let asked = w.model.asked.lock().unwrap().clone();
    assert_eq!(asked, vec![(Some(verdict_schema()), 0)], "{asked:?}");
}

/// An agent that is not a judge keeps its answer free, whatever its
/// validation steps: only a judge's verdict is asked for by schema.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_that_is_not_a_judge_asks_for_no_schema() {
    let w = world(validated_agent(None, &[]), vec![answer(A_VERDICT)]).await;
    let _ = w.run(None).await;
    let asked = w.model.asked.lock().unwrap().clone();
    assert_eq!(asked, vec![(None, 0)], "{asked:?}");
}

/// A judge that declares tools is offered them, and its calls ask for no
/// schema: measured 2026-12-19 on `@cf/google/gemma-4-26b-a4b-it`, a call
/// with tools and a `json_schema` response format answered the schema and
/// never called the tool it had to read the work with.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_judge_offered_tools_asks_for_no_schema() {
    let w = world(
        validated_agent(Some("judge"), &["cmd.run"]),
        vec![answer(A_VERDICT)],
    )
    .await;
    let _ = w.run(None).await;
    let asked = w.model.asked.lock().unwrap().clone();
    assert!(
        matches!(asked.as_slice(), [(None, tools)] if *tools > 0),
        "{asked:?}"
    );
}

// ---------------------------------------------------------------------------
// AEGIS ADR-131 U40: the shown form of a tool call's arguments
// ---------------------------------------------------------------------------

/// A text these tests write in one place only: the user part of
/// [`ADDRESS_WRITTEN`].
const MADE_UP: &str = "made-up-9f3a-value";
/// An address as a model may write it.
const ADDRESS_WRITTEN: &str = "https://name:made-up-9f3a-value@git.example.invalid/o/r.git";
/// The same address by the rule of `RedactedUrl`.
const ADDRESS_SHOWN: &str = "https://git.example.invalid/o/r.git";

/// The model clones a repository by [`ADDRESS_WRITTEN`].
fn clone_by_address() -> Turn {
    call_tool(
        "aegis.git.clone",
        json!({"repo_url": ADDRESS_WRITTEN, "label": "r"}),
    )
}

impl World {
    /// The arguments of each step stored on the execution's first try.
    fn stored_arguments(&self) -> Vec<Value> {
        self.records
            .get(self.execution_id)
            .iterations
            .first()
            .and_then(|iteration| iteration.trajectory.clone())
            .unwrap_or_default()
            .iter()
            .map(|step| serde_json::from_str(&step.arguments_json).unwrap_or(Value::Null))
            .collect()
    }
}

/// AEGIS ADR-131 U40, U40a (2) and (3), U40b: the address of an
/// `aegis.git.clone` is kept by the rule of `RedactedUrl`, in the call's
/// event and on the step stored on its try; its other argument is kept as the
/// model wrote it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_marked_address_is_kept_in_its_shown_form() {
    let w = world(agent("60s", 30), vec![clone_by_address(), answer("done")]).await;
    w.records.update(w.execution_id, |e| {
        e.start_iteration("count the ticks".to_string()).unwrap();
    });
    let _ = w.generate().await;
    let shown = json!({"repo_url": ADDRESS_SHOWN, "label": "r"});
    let mut complaints = Vec::new();
    match w.records.events_named("ToolDispatched").as_slice() {
        [event] => {
            if event["arguments"] != shown {
                complaints.push(format!("the event's arguments are {}", event["arguments"]));
            }
        }
        other => complaints.push(format!(
            "the call is {} ToolDispatched events: {other:?}",
            other.len()
        )),
    }
    match w.stored_arguments().as_slice() {
        [kept] => {
            if *kept != shown {
                complaints.push(format!("the stored step's arguments are {kept}"));
            }
        }
        other => complaints.push(format!("the try's stored steps are {other:?}")),
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// AEGIS ADR-131 U40c: on the step stored on the try, the place of a
/// `cmd.run`'s standard input holds `[REDACTED]`; the command itself read the
/// input whole (`wc -c` counts its 16 bytes).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commands_stdin_is_not_kept_on_the_stored_step_and_the_command_reads_it_whole() {
    let w = world(
        agent("60s", 30),
        vec![
            run_command(json!({"command": "wc -c", "cwd": "/tmp", "stdin": "the secret words"})),
            answer("done"),
        ],
    )
    .await;
    let _ = w.run(None).await;
    let mut complaints = Vec::new();
    match w.stored_arguments().as_slice() {
        [kept] => {
            if *kept != json!({"command": "wc -c", "cwd": "/tmp", "stdin": "[REDACTED]"}) {
                complaints.push(format!("the stored step's arguments are {kept}"));
            }
        }
        other => complaints.push(format!("the try's stored steps are {other:?}")),
    }
    let record = w.records.get(w.execution_id);
    let counted = record
        .iterations
        .first()
        .and_then(|iteration| iteration.trajectory.as_deref())
        .and_then(|steps| steps.first())
        .and_then(|step| step.result_json.as_deref())
        .and_then(|result| serde_json::from_str::<Value>(result).ok())
        .and_then(|result| result["stdout"].as_str().map(|out| out.trim().to_string()));
    if counted.as_deref() != Some("16") {
        complaints.push(format!(
            "the command counted {counted:?} bytes of input, not 16"
        ));
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// AEGIS ADR-131 U40e: the guard against repeated calls compares the
/// arguments as the model wrote them. Of four `wc -c` whose inputs are
/// `aaaa`, `bbbb`, `aaaa` and `aaaa`, each answered 4, the third runs, since
/// only one call before it was the same, and the fourth is not run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_calls_that_differ_only_in_their_stdin_are_two_calls() {
    let count =
        |input: &str| run_command(json!({"command": "wc -c", "cwd": "/tmp", "stdin": input}));
    let w = world(
        agent("60s", 30),
        vec![
            count("aaaa"),
            count("bbbb"),
            count("aaaa"),
            count("aaaa"),
            answer("four each time"),
        ],
    )
    .await;
    let _ = w.run(None).await;
    let statuses = w.dispatch_statuses();
    assert_eq!(
        statuses,
        vec![
            "dispatched".to_string(),
            "dispatched".to_string(),
            "dispatched".to_string(),
            "refused repeated_call".to_string(),
        ],
        "the four calls were {statuses:?}"
    );
}

/// AEGIS ADR-131 U40d: the log line written before a call is invoked carries
/// the tool's name and, for each argument, its name and the size in bytes of
/// its value; it carries no value.
#[test]
fn the_log_line_before_a_call_carries_argument_names_and_sizes_and_no_value() {
    let ((), logs) = crate::presentation::test_log_capture::capture_logs(async {
        let w = world(agent("60s", 30), vec![clone_by_address(), answer("done")]).await;
        w.records.update(w.execution_id, |e| {
            e.start_iteration("count the ticks".to_string()).unwrap();
        });
        let _ = w.generate().await;
    });
    let lines: Vec<&str> = logs
        .lines()
        .filter(|line| line.contains("Invoking tool"))
        .collect();
    let mut complaints = Vec::new();
    match lines.as_slice() {
        [line] => {
            if line.contains(MADE_UP) || line.contains("git.example.invalid") {
                complaints.push(format!("the line carries a value: {line}"));
            }
            if !line.contains("aegis.git.clone") {
                complaints.push(format!("the line does not name the tool: {line}"));
            }
            for (name, bytes) in [("repo_url", ADDRESS_WRITTEN.len()), ("label", 1)] {
                if !line.contains(&format!("\"{name}\":{bytes}")) {
                    complaints.push(format!(
                        "the line does not give {name} as {bytes} bytes: {line}"
                    ));
                }
            }
        }
        other => complaints.push(format!(
            "the call's \"Invoking tool\" lines are {}: {other:?}",
            other.len()
        )),
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

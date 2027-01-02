use super::workflows::{collect_thresholded_transition_semantic_violations, sanitize_segment};
use super::*;
use crate::application::nfs_gateway::NfsVolumeRegistry;
use crate::domain::events::StorageEvent;
use crate::domain::execution::ExecutionId;
use crate::domain::fsal::{AegisFSAL, EventPublisher};
use crate::domain::node_config::{BuiltinDispatcherConfig, CapabilityConfig};
use crate::domain::repository::AgentVersion;
use crate::domain::seal_session::SealSession;
use crate::domain::secrets::SensitiveString;
use crate::domain::security_context::SecurityContext;
use crate::infrastructure::repositories::InMemoryVolumeRepository;
use crate::infrastructure::seal::session_repository::InMemorySealSessionRepository;
use crate::infrastructure::storage::LocalHostStorageProvider;
use crate::infrastructure::tool_router::ToolRouter;
use async_trait::async_trait;

struct NoOpEventPublisher;

#[async_trait]
impl EventPublisher for NoOpEventPublisher {
    async fn publish_storage_event(&self, _event: StorageEvent) {}
}

/// Create test FSAL dependencies and empty NFS volume registry.
///
/// Returns the storage root path as the third tuple element so callers (and the
/// helper's own regression test) can verify per-invocation isolation. Each call
/// produces a unique on-disk root keyed by process id and a nanosecond timestamp
/// so concurrent test runs cannot collide on shared state under temp_dir.
fn test_fsal_deps() -> (Arc<AegisFSAL>, NfsVolumeRegistry, std::path::PathBuf) {
    let unique_suffix = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time is before UNIX_EPOCH")
            .as_nanos()
    );
    let storage_root =
        std::env::temp_dir().join(format!("aegis-tool-invocation-tests-{unique_suffix}"));
    let storage = Arc::new(
        LocalHostStorageProvider::new(&storage_root)
            .expect("failed to initialize LocalHostStorageProvider for tests"),
    );
    let vol_repo = Arc::new(InMemoryVolumeRepository::new());
    let publisher = Arc::new(NoOpEventPublisher);
    let fsal = Arc::new(AegisFSAL::new(
        storage,
        vol_repo,
        Arc::new(parking_lot::RwLock::new(std::collections::HashMap::new())),
        publisher,
    ));
    let registry = NfsVolumeRegistry::new();
    (fsal, registry, storage_root)
}

#[test]
fn test_fsal_deps_returns_unique_storage_roots() {
    // Regression: prior to this fix, `test_fsal_deps` reused a single shared
    // path under `std::env::temp_dir()`, which caused parallel test runs to
    // collide on the same on-disk state. Each invocation must now yield a
    // distinct storage root.
    let (_fsal_a, _reg_a, root_a) = test_fsal_deps();
    let (_fsal_b, _reg_b, root_b) = test_fsal_deps();
    assert_ne!(
        root_a, root_b,
        "test_fsal_deps must return a unique storage_root per invocation to avoid cross-test collisions"
    );
}

/// Build a permissive default `TenantScope` for tests. Tests that need to
/// exercise tenant-mismatch behavior construct their own scope inline. The
/// `ServiceAccount` identity_kind allows tests that previously passed
/// `tenant_id` in args to keep doing so without triggering `TenantMismatch`.
fn test_tenant_scope() -> crate::domain::iam::TenantScope {
    crate::domain::iam::TenantScope::new(
        TenantId::default(),
        crate::domain::iam::IdentityKind::ServiceAccount {
            client_id: "aegis-test".to_string(),
        },
    )
}

fn make_fake_token(agent_id: AgentId) -> String {
    use base64::Engine;
    let claims = serde_json::json!({"agent_id": agent_id.0.to_string()});
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(&claims).unwrap_or_default());
    format!("eyJhbGciOiJSUzI1NiJ9.{}.sig", payload)
}

struct DummyEnvelope {
    valid: bool,
    token: SensitiveString,
}

impl DummyEnvelope {
    fn for_agent(valid: bool, agent_id: AgentId) -> Self {
        Self {
            valid,
            token: make_fake_token(agent_id).into(),
        }
    }
}

impl EnvelopeVerifier for DummyEnvelope {
    fn security_token(&self) -> &SensitiveString {
        &self.token
    }

    fn verify_signature(&self, _public_key_bytes: &[u8]) -> Result<(), SealSessionError> {
        if self.valid {
            Ok(())
        } else {
            Err(SealSessionError::SignatureVerificationFailed(
                "invalid sig".to_string(),
            ))
        }
    }
    fn extract_tool_name(&self) -> Option<String> {
        Some("test_tool".to_string())
    }
    fn extract_arguments(&self) -> Option<Value> {
        Some(serde_json::json!({}))
    }
    fn replay_nonce(&self) -> String {
        format!("dummy-nonce-{}", self.token.expose())
    }
}

use crate::domain::agent::{Agent, AgentManifest, AgentStatus};
use crate::domain::events::ExecutionEvent;
use crate::domain::execution::{Execution, ExecutionInput, ExecutionStatus, Iteration};
use crate::domain::repository::{WorkflowExecutionRepository, WorkflowRepository};
use crate::domain::workflow::WorkflowExecutionEventRecord;
use crate::infrastructure::event_bus::DomainEvent;
use crate::infrastructure::repositories::{
    InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
};
use futures::Stream;
use std::collections::HashMap;
use std::pin::Pin;
use tokio::sync::Mutex;
use tokio::sync::RwLock;

fn test_agent_with_tools(tools: &[&str]) -> Agent {
    let tools_yaml = if tools.is_empty() {
        "  tools: []".to_string()
    } else {
        let entries = tools
            .iter()
            .map(|tool| format!("    - {tool}"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("  tools:\n{entries}")
    };
    let manifest_yaml = format!(
        r#"
apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: test-agent
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
    isolation: inherit
    model: smart
{tools_yaml}
"#
    );
    let manifest: AgentManifest = serde_yaml::from_str(&manifest_yaml).unwrap();
    Agent {
        id: AgentId::new(),
        tenant_id: crate::domain::tenant::TenantId::default(),
        scope: crate::domain::agent::AgentScope::default(),
        name: manifest.metadata.name.clone(),
        manifest,
        status: AgentStatus::Active,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

#[test]
fn test_agent_with_tools_empty_yields_empty_tools_list() {
    let agent = test_agent_with_tools(&[]);
    assert!(
        agent.manifest.spec.tools.is_empty(),
        "expected empty tools list for empty input, got: {:?}",
        agent.manifest.spec.tools
    );
}

#[test]
fn test_agent_with_tools_non_empty_preserves_entries() {
    let agent = test_agent_with_tools(&["foo", "bar"]);
    assert_eq!(
        agent.manifest.spec.tools,
        vec!["foo".to_string(), "bar".to_string()]
    );
}

struct TestAgentLifecycleService;
#[async_trait]
impl AgentLifecycleService for TestAgentLifecycleService {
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
        _tenant_id: &TenantId,
        _manifest: AgentManifest,
        _force: bool,
        _scope: crate::domain::agent::AgentScope,
        _caller_identity: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<AgentId> {
        anyhow::bail!(
            "TestAgentLifecycleService::deploy_agent_for_tenant not exercised in this test"
        )
    }

    async fn get_agent_for_tenant(&self, _tenant_id: &TenantId, _id: AgentId) -> Result<Agent> {
        Ok(test_agent_with_tools(&[]))
    }

    async fn update_agent_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _id: AgentId,
        _manifest: AgentManifest,
    ) -> Result<()> {
        anyhow::bail!(
            "TestAgentLifecycleService::update_agent_for_tenant not exercised in this test"
        )
    }

    async fn list_agents_for_tenant(&self, _tenant_id: &TenantId) -> Result<Vec<Agent>> {
        anyhow::bail!(
            "TestAgentLifecycleService::list_agents_for_tenant not exercised in this test"
        )
    }

    async fn lookup_agent_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _name: &str,
    ) -> Result<Option<AgentId>> {
        anyhow::bail!(
            "TestAgentLifecycleService::lookup_agent_for_tenant not exercised in this test"
        )
    }

    async fn lookup_agent_visible_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _name: &str,
    ) -> Result<Option<AgentId>> {
        anyhow::bail!(
            "TestAgentLifecycleService::lookup_agent_visible_for_tenant not exercised in this test"
        )
    }

    async fn lookup_agent_for_tenant_with_version(
        &self,
        _tenant_id: &TenantId,
        _name: &str,
        _version: &str,
    ) -> Result<Option<AgentId>> {
        anyhow::bail!(
            "TestAgentLifecycleService::lookup_agent_for_tenant_with_version not exercised in this test"
        )
    }

    async fn list_agents_visible_for_tenant(&self, _tenant_id: &TenantId) -> Result<Vec<Agent>> {
        Ok(vec![])
    }

    async fn list_versions_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _agent_id: AgentId,
    ) -> Result<Vec<AgentVersion>> {
        Ok(vec![])
    }
}

struct FilteringAgentLifecycleService {
    agent: Agent,
    /// The one workspace the agent lives in; `None` lets every tenant read
    /// it. An agent of one workspace is found from no other, the system
    /// tenant included.
    owner: Option<TenantId>,
}

impl FilteringAgentLifecycleService {
    fn holds(&self, tenant_id: &TenantId) -> bool {
        self.owner.as_ref().is_none_or(|owner| owner == tenant_id)
    }
}

#[async_trait]
impl AgentLifecycleService for FilteringAgentLifecycleService {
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
        _tenant_id: &TenantId,
        _manifest: AgentManifest,
        _force: bool,
        _scope: crate::domain::agent::AgentScope,
        _caller_identity: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<AgentId> {
        anyhow::bail!(
            "FilteringAgentLifecycleService::deploy_agent_for_tenant not exercised in this test"
        )
    }

    async fn get_agent_for_tenant(&self, tenant_id: &TenantId, id: AgentId) -> Result<Agent> {
        if id == self.agent.id && self.holds(tenant_id) {
            Ok(self.agent.clone())
        } else {
            anyhow::bail!("agent not found")
        }
    }

    async fn update_agent_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _id: AgentId,
        _manifest: AgentManifest,
    ) -> Result<()> {
        anyhow::bail!(
            "FilteringAgentLifecycleService::update_agent_for_tenant not exercised in this test"
        )
    }

    async fn list_agents_for_tenant(&self, _tenant_id: &TenantId) -> Result<Vec<Agent>> {
        Ok(vec![self.agent.clone()])
    }

    async fn lookup_agent_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<AgentId>> {
        Ok((name == self.agent.name && self.holds(tenant_id)).then_some(self.agent.id))
    }

    async fn lookup_agent_visible_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<AgentId>> {
        self.lookup_agent_for_tenant(tenant_id, name).await
    }

    async fn lookup_agent_for_tenant_with_version(
        &self,
        tenant_id: &TenantId,
        name: &str,
        _version: &str,
    ) -> Result<Option<AgentId>> {
        // Delegate to name-only lookup for existing tests
        self.lookup_agent_for_tenant(tenant_id, name).await
    }

    async fn list_agents_visible_for_tenant(&self, _tenant_id: &TenantId) -> Result<Vec<Agent>> {
        Ok(vec![])
    }

    async fn list_versions_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _agent_id: AgentId,
    ) -> Result<Vec<AgentVersion>> {
        Ok(vec![])
    }
}

struct TestExecutionService;
#[async_trait]
impl ExecutionService for TestExecutionService {
    async fn start_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<ExecutionId> {
        anyhow::bail!("TestExecutionService::start_execution not exercised in this test")
    }
    async fn start_execution_with_id(
        &self,
        execution_id: ExecutionId,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<ExecutionId> {
        Ok(execution_id)
    }
    async fn start_child_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: ExecutionId,
    ) -> Result<ExecutionId> {
        anyhow::bail!("TestExecutionService::start_child_execution not exercised in this test")
    }
    async fn get_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<Execution> {
        anyhow::bail!("TestExecutionService::get_execution_for_tenant not exercised in this test")
    }
    async fn get_execution_unscoped(&self, _: ExecutionId) -> Result<Execution> {
        anyhow::bail!("TestExecutionService::get_execution_unscoped not exercised in this test")
    }
    async fn get_iterations_for_tenant(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> Result<Vec<Iteration>> {
        anyhow::bail!("TestExecutionService::get_iterations_for_tenant not exercised in this test")
    }
    async fn cancel_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<()> {
        anyhow::bail!("TestExecutionService::cancel_execution not exercised in this test")
    }
    async fn stream_execution(
        &self,
        _: ExecutionId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ExecutionEvent>> + Send>>> {
        anyhow::bail!("TestExecutionService::stream_execution not exercised in this test")
    }
    async fn stream_agent_events(
        &self,
        _: AgentId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<DomainEvent>> + Send>>> {
        anyhow::bail!("TestExecutionService::stream_agent_events not exercised in this test")
    }
    async fn list_executions_for_tenant(
        &self,
        _: &TenantId,
        _: Option<AgentId>,
        _: Option<crate::domain::workflow::WorkflowId>,
        _: usize,
        _: usize,
    ) -> Result<Vec<Execution>> {
        anyhow::bail!("TestExecutionService::list_executions_for_tenant not exercised in this test")
    }
    async fn delete_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<()> {
        anyhow::bail!("TestExecutionService::delete_execution not exercised in this test")
    }
    async fn record_llm_interaction(
        &self,
        _: ExecutionId,
        _: u8,
        _: crate::domain::execution::LlmInteraction,
    ) -> Result<()> {
        anyhow::bail!("TestExecutionService::record_llm_interaction not exercised in this test")
    }
    async fn store_iteration_trajectory(
        &self,
        _: ExecutionId,
        _: u8,
        _: Vec<crate::domain::execution::TrajectoryStep>,
    ) -> Result<()> {
        anyhow::bail!("TestExecutionService::store_iteration_trajectory not exercised in this test")
    }
}

struct LogsTestExecutionService {
    execution: Execution,
}

#[async_trait]
impl ExecutionService for LogsTestExecutionService {
    async fn start_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<ExecutionId> {
        anyhow::bail!("LogsTestExecutionService::start_execution not exercised in this test")
    }

    async fn start_execution_with_id(
        &self,
        execution_id: ExecutionId,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<ExecutionId> {
        Ok(execution_id)
    }

    async fn start_child_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: ExecutionId,
    ) -> Result<ExecutionId> {
        anyhow::bail!("LogsTestExecutionService::start_child_execution not exercised in this test")
    }

    async fn get_execution_for_tenant(&self, _: &TenantId, id: ExecutionId) -> Result<Execution> {
        if self.execution.id == id {
            Ok(self.execution.clone())
        } else {
            anyhow::bail!("execution not found")
        }
    }

    async fn get_execution_unscoped(&self, id: ExecutionId) -> Result<Execution> {
        if self.execution.id == id {
            Ok(self.execution.clone())
        } else {
            anyhow::bail!("execution not found")
        }
    }

    async fn get_iterations_for_tenant(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> Result<Vec<Iteration>> {
        anyhow::bail!(
            "LogsTestExecutionService::get_iterations_for_tenant not exercised in this test"
        )
    }

    async fn cancel_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<()> {
        anyhow::bail!("LogsTestExecutionService::cancel_execution not exercised in this test")
    }

    async fn stream_execution(
        &self,
        _: ExecutionId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ExecutionEvent>> + Send>>> {
        anyhow::bail!("LogsTestExecutionService::stream_execution not exercised in this test")
    }

    async fn stream_agent_events(
        &self,
        _: AgentId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<DomainEvent>> + Send>>> {
        anyhow::bail!("LogsTestExecutionService::stream_agent_events not exercised in this test")
    }

    async fn list_executions_for_tenant(
        &self,
        _: &TenantId,
        _: Option<AgentId>,
        _: Option<crate::domain::workflow::WorkflowId>,
        _: usize,
        _: usize,
    ) -> Result<Vec<Execution>> {
        anyhow::bail!(
            "LogsTestExecutionService::list_executions_for_tenant not exercised in this test"
        )
    }

    async fn delete_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<()> {
        anyhow::bail!("LogsTestExecutionService::delete_execution not exercised in this test")
    }

    async fn record_llm_interaction(
        &self,
        _: ExecutionId,
        _: u8,
        _: crate::domain::execution::LlmInteraction,
    ) -> Result<()> {
        anyhow::bail!("LogsTestExecutionService::record_llm_interaction not exercised in this test")
    }

    async fn store_iteration_trajectory(
        &self,
        _: ExecutionId,
        _: u8,
        _: Vec<crate::domain::execution::TrajectoryStep>,
    ) -> Result<()> {
        anyhow::bail!(
            "LogsTestExecutionService::store_iteration_trajectory not exercised in this test"
        )
    }
}

#[derive(Default)]
struct StubWorkflowExecutionRepository {
    events: RwLock<HashMap<ExecutionId, Vec<WorkflowExecutionEventRecord>>>,
}

impl StubWorkflowExecutionRepository {
    fn with_events(execution_id: ExecutionId, events: Vec<WorkflowExecutionEventRecord>) -> Self {
        let mut by_execution = HashMap::new();
        by_execution.insert(execution_id, events);
        Self {
            events: RwLock::new(by_execution),
        }
    }
}

#[async_trait]
impl WorkflowExecutionRepository for StubWorkflowExecutionRepository {
    async fn add_running_state(
        &self,
        _tenant_id: &crate::domain::tenant::TenantId,
        _execution_id: crate::domain::execution::ExecutionId,
        _state: &crate::domain::workflow::StateName,
    ) -> Result<(), crate::domain::repository::RepositoryError> {
        Ok(())
    }

    async fn remove_running_state(
        &self,
        _tenant_id: &crate::domain::tenant::TenantId,
        _execution_id: crate::domain::execution::ExecutionId,
        _state: &crate::domain::workflow::StateName,
    ) -> Result<(), crate::domain::repository::RepositoryError> {
        Ok(())
    }
    async fn find_tenant_id_by_execution(
        &self,
        _id: crate::domain::execution::ExecutionId,
    ) -> Result<Option<TenantId>, crate::domain::repository::RepositoryError> {
        Ok(None)
    }

    async fn save_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _execution: &crate::domain::workflow::WorkflowExecution,
    ) -> Result<(), crate::domain::repository::RepositoryError> {
        Ok(())
    }

    async fn find_by_id_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _id: ExecutionId,
    ) -> Result<
        Option<crate::domain::workflow::WorkflowExecution>,
        crate::domain::repository::RepositoryError,
    > {
        Ok(None)
    }

    async fn find_active_for_tenant(
        &self,
        _tenant_id: &TenantId,
    ) -> Result<
        Vec<crate::domain::workflow::WorkflowExecution>,
        crate::domain::repository::RepositoryError,
    > {
        Ok(vec![])
    }

    async fn find_by_workflow_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _workflow_id: crate::domain::workflow::WorkflowId,
        _limit: usize,
        _offset: usize,
    ) -> Result<
        Vec<crate::domain::workflow::WorkflowExecution>,
        crate::domain::repository::RepositoryError,
    > {
        Ok(vec![])
    }

    async fn count_by_workflow_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _workflow_id: crate::domain::workflow::WorkflowId,
    ) -> Result<i64, crate::domain::repository::RepositoryError> {
        Ok(0)
    }

    async fn list_paginated_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _limit: usize,
        _offset: usize,
    ) -> Result<
        Vec<crate::domain::workflow::WorkflowExecution>,
        crate::domain::repository::RepositoryError,
    > {
        Ok(vec![])
    }

    async fn list_paginated_all(
        &self,
        _limit: usize,
        _offset: usize,
    ) -> Result<
        Vec<crate::domain::workflow::WorkflowExecution>,
        crate::domain::repository::RepositoryError,
    > {
        Ok(vec![])
    }

    async fn update_temporal_linkage_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _execution_id: ExecutionId,
        _temporal_workflow_id: &str,
        _temporal_run_id: &str,
    ) -> Result<(), crate::domain::repository::RepositoryError> {
        Ok(())
    }

    async fn append_event(
        &self,
        execution_id: ExecutionId,
        sequence_number: i64,
        event_type: String,
        payload: serde_json::Value,
        iteration_number: Option<u8>,
    ) -> Result<(), crate::domain::repository::RepositoryError> {
        let mut events = self.events.write().await;
        events
            .entry(execution_id)
            .or_default()
            .push(WorkflowExecutionEventRecord {
                sequence: sequence_number,
                event_type,
                state_name: None,
                iteration_number,
                payload,
                recorded_at: chrono::Utc::now(),
            });
        Ok(())
    }

    async fn find_events_by_execution(
        &self,
        id: ExecutionId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<WorkflowExecutionEventRecord>, crate::domain::repository::RepositoryError> {
        let events = self
            .events
            .read()
            .await
            .get(&id)
            .cloned()
            .unwrap_or_default();
        Ok(events.into_iter().skip(offset).take(limit).collect())
    }
}

#[derive(Default)]
struct TestStartWorkflowExecutionUseCase {
    last_request:
        Mutex<Option<crate::application::start_workflow_execution::StartWorkflowExecutionRequest>>,
    /// The started execution this use case answered last, so a test can
    /// compare a tool's answer with the run it started.
    last_started:
        Mutex<Option<crate::application::start_workflow_execution::StartedWorkflowExecution>>,
    /// The subject of the identity the last run was started as (`None`
    /// inside: started with no identity).
    last_identity: Mutex<Option<Option<String>>>,
    /// Where each started run is recorded, as a run of the platform's
    /// `builtin-workflow-create`, so the run's step finds it.
    runs: Option<CreateRuns>,
}

/// The stores a create run's step reads: the run, in its tenant, and the
/// platform's `builtin-workflow-create`, in the system tenant.
struct CreateRuns {
    executions: Arc<crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository>,
    workflows: Arc<InMemoryWorkflowRepository>,
}

impl TestStartWorkflowExecutionUseCase {
    /// Record `run` as a run of `workflow`, in `tenant`, started by `person`.
    async fn record_run(
        &self,
        tenant: &TenantId,
        workflow: &crate::domain::workflow::Workflow,
        run: ExecutionId,
        person: Option<&str>,
    ) {
        self.record_run_holding(tenant, workflow, run, person, None)
            .await;
    }

    /// [`Self::record_run`], started by a key holding `key_scopes`.
    async fn record_run_holding(
        &self,
        tenant: &TenantId,
        workflow: &crate::domain::workflow::Workflow,
        run: ExecutionId,
        person: Option<&str>,
        key_scopes: Option<Vec<String>>,
    ) {
        let runs = self.runs.as_ref().expect("the use case records runs");
        let mut execution = crate::domain::workflow::WorkflowExecution::new(
            workflow,
            run,
            serde_json::json!({}),
            "aegis-system-operator".to_string(),
        );
        execution.tenant_id = tenant.clone();
        execution.initiating_user_sub = person.map(str::to_string);
        execution.key_scopes = key_scopes;
        runs.executions
            .save_for_tenant(tenant, &execution)
            .await
            .expect("the run is recorded");
    }

    /// The platform's `builtin-workflow-create`, registered in the system
    /// tenant once.
    async fn the_builtin_create_run(&self) -> crate::domain::workflow::Workflow {
        let runs = self.runs.as_ref().expect("the use case records runs");
        let system = TenantId::system();
        if let Some(builtin) = runs
            .workflows
            .find_by_name_for_tenant(&system, WORKFLOW_CREATE_RUN)
            .await
            .unwrap()
        {
            return builtin;
        }
        let builtin = crate::infrastructure::workflow_parser::WorkflowParser::parse_yaml(
            &test_workflow_manifest_yaml(WORKFLOW_CREATE_RUN),
        )
        .expect("the stand-in built-in parses");
        runs.workflows
            .save_for_tenant(&system, &builtin)
            .await
            .expect("the built-in is registered");
        builtin
    }
}

#[async_trait]
impl StartWorkflowExecutionUseCase for TestStartWorkflowExecutionUseCase {
    async fn start_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        mut request: crate::application::start_workflow_execution::StartWorkflowExecutionRequest,
        identity: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<crate::application::start_workflow_execution::StartedWorkflowExecution> {
        request.tenant_id = Some(tenant_id.clone());
        *self.last_identity.lock().await = Some(identity.map(|id| id.sub.clone()));
        *self.last_request.lock().await = Some(request.clone());

        let run = ExecutionId::new();
        if self.runs.is_some() && request.workflow_id == WORKFLOW_CREATE_RUN {
            let builtin = self.the_builtin_create_run().await;
            self.record_run_holding(
                tenant_id,
                &builtin,
                run,
                identity.map(|id| id.sub.as_str()),
                request.key_scopes.clone(),
            )
            .await;
        }
        let started = crate::application::start_workflow_execution::StartedWorkflowExecution {
            execution_id: run.to_string(),
            workflow: format!("{}@1.0.0", request.workflow_id),
            workflow_id: request.workflow_id,
            temporal_run_id: "temporal-run-id".to_string(),
            status: "started".to_string(),
            started_at: chrono::Utc::now(),
        };
        *self.last_started.lock().await = Some(started.clone());
        Ok(started)
    }
}

fn test_workflow_manifest_yaml(name: &str) -> String {
    format!(
        r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: {name}
  version: "1.0.0"
spec:
  initial_state: START
  states:
    START:
      kind: Agent
      agent: builder
      input: "{{{{input}}}}"
      transitions:
        - condition: always
          target: END
    END:
      kind: Action
      action: update_blackboard
      args:
        note: echo "done"
      transitions: []
"#
    )
}

fn cyclic_workflow_manifest_yaml(name: &str) -> String {
    format!(
        r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: {name}
  version: "1.0.0"
spec:
  initial_state: FIRST
  states:
    FIRST:
      kind: Agent
      agent: builder
      input: "{{{{input}}}}"
      transitions:
        - condition: always
          target: SECOND
    SECOND:
      kind: Agent
      agent: builder
      input: "{{{{input}}}}"
      transitions:
        - condition: always
          target: FIRST
"#
    )
}

fn build_test_workflow(name: &str) -> crate::domain::workflow::Workflow {
    WorkflowParser::parse_yaml(&test_workflow_manifest_yaml(name))
        .expect("test workflow manifest should parse")
}

fn thresholded_validator_manifest_yaml(name: &str, validation_transitions: &str) -> String {
    format!(
        r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: {name}
  version: "1.0.0"
spec:
  initial_state: VALIDATE
  states:
    VALIDATE:
      kind: Agent
      agent: validator
      input: "{{{{input}}}}"
      transitions:
{validation_transitions}
    SUCCESS:
      kind: Action
      action: update_blackboard
      args:
        note: echo "success"
      transitions: []
    PARTIAL_PASS:
      kind: Action
      action: update_blackboard
      args:
        note: echo "partial"
      transitions: []
    VALIDATION_FAILED:
      kind: Action
      action: update_blackboard
      args:
        note: echo "failed"
      transitions: []
    VALIDATION_ERROR:
      kind: Action
      action: update_blackboard
      args:
        note: echo "error"
      transitions: []
"#
    )
}

#[tokio::test]
async fn test_invoke_tool_no_session() {
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let router = Arc::new(ToolRouter::new(vec![]));
    let middleware = Arc::new(SealMiddleware::new());

    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    let service = ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(TestAgentLifecycleService),
        Arc::new(TestExecutionService),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    );
    let agent_id = AgentId::new();
    let envelope = DummyEnvelope::for_agent(true, agent_id);

    let result = service.invoke_tool(&envelope).await;
    assert!(matches!(result, Err(SealSessionError::SessionInactive(_))));
}

#[tokio::test]
async fn test_invoke_tool_bad_signature() {
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let agent_id = AgentId::new();
    let exec_id = ExecutionId::new();

    let context = SecurityContext {
        name: "test".to_string(),
        description: "".to_string(),
        capabilities: vec![],
        deny_list: vec![],
        metadata: crate::domain::security_context::SecurityContextMetadata {
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            version: 1,
        },
    };

    let session_token = make_fake_token(agent_id);
    let session = SealSession::new(
        agent_id,
        exec_id,
        vec![],
        session_token,
        context,
        crate::domain::tenant::TenantId::consumer(),
    );
    let _ = repo.save(session).await;

    let router = Arc::new(ToolRouter::new(vec![]));
    let middleware = Arc::new(SealMiddleware::new());

    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    let service = ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(TestAgentLifecycleService),
        Arc::new(TestExecutionService),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    );
    let envelope = DummyEnvelope::for_agent(false, agent_id);

    let result = service.invoke_tool(&envelope).await;
    assert!(matches!(
        result,
        Err(SealSessionError::SignatureVerificationFailed(_))
    ));
}

#[tokio::test]
async fn workflow_validate_tool_returns_success_for_valid_manifest() {
    let router = Arc::new(ToolRouter::new(vec![]));
    let middleware = Arc::new(SealMiddleware::new());
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();

    let service = ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(TestAgentLifecycleService),
        Arc::new(TestExecutionService),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    );

    let result = service
        .invoke_aegis_workflow_validate_tool(&serde_json::json!({
            "manifest_yaml": test_workflow_manifest_yaml("validate-me"),
        }))
        .await
        .expect("workflow validate should return a result");

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };

    assert_eq!(payload["tool"], "aegis.workflow.validate");
    assert_eq!(payload["valid"], true);
    assert_eq!(payload["deterministic_validation"]["passed"], true);
    assert_eq!(payload["workflow"]["name"], "validate-me");
}

#[tokio::test]
async fn workflow_update_tool_returns_failure_with_deterministic_validation_details_for_cycle() {
    let router = Arc::new(ToolRouter::new(vec![]));
    let middleware = Arc::new(SealMiddleware::new());
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();

    let service = ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(TestAgentLifecycleService),
        Arc::new(TestExecutionService),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    );

    let mut update_args = serde_json::json!({
        "manifest_yaml": cyclic_workflow_manifest_yaml("cycle-update"),
    });
    let result = service
        .invoke_aegis_workflow_update_tool(
            &mut update_args,
            ExecutionId::new(),
            AgentId::new(),
            None,
            "zaru-pro",
            None,
            &test_tenant_scope(),
        )
        .await
        .expect("workflow update should return a result");

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };

    assert_eq!(payload["tool"], "aegis.workflow.update");
    assert_eq!(payload["updated"], false);
    assert_eq!(payload["deterministic_validation"]["passed"], false);
    assert_eq!(
        payload["deterministic_validation"]["error"],
        "Workflow cycle validation failed: Workflow execution error: Circular reference detected in workflow"
    );
    assert_eq!(
        payload["error"],
        payload["deterministic_validation"]["error"]
    );
}

#[test]
fn thresholded_transition_semantic_guard_allows_explicit_score_below() {
    let workflow = WorkflowParser::parse_yaml(&thresholded_validator_manifest_yaml(
        "explicit-score-below",
        r#"        - condition: score_and_confidence_above
          threshold: 0.8
          target: SUCCESS
        - condition: score_above
          threshold: 0.6
          target: PARTIAL_PASS
        - condition: score_below
          threshold: 0.6
          target: VALIDATION_FAILED
        - condition: on_failure
          target: VALIDATION_ERROR"#,
    ))
    .expect("workflow should parse");

    let violations = collect_thresholded_transition_semantic_violations(&workflow);

    assert!(
        violations.is_empty(),
        "expected explicit low-score routing to pass, got {violations:?}"
    );
}

#[test]
fn thresholded_transition_semantic_guard_rejects_missing_score_below() {
    let workflow = WorkflowParser::parse_yaml(&thresholded_validator_manifest_yaml(
        "missing-score-below",
        r#"        - condition: score_and_confidence_above
          threshold: 0.8
          target: SUCCESS
        - condition: score_above
          threshold: 0.6
          target: PARTIAL_PASS
        - condition: on_failure
          target: VALIDATION_ERROR"#,
    ))
    .expect("workflow should parse");

    let violations = collect_thresholded_transition_semantic_violations(&workflow);

    assert_eq!(violations.len(), 1);
    assert!(violations[0].contains("has no explicit `score_below` branch"));
}

#[tokio::test]
async fn workflow_create_semantic_validation_rejects_ambiguous_thresholded_success_fallback() {
    let router = Arc::new(ToolRouter::new(vec![]));
    let middleware = Arc::new(SealMiddleware::new());
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();

    let service = ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(TestAgentLifecycleService),
        Arc::new(TestExecutionService),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    );

    let mut create_args = serde_json::json!({
        "manifest_yaml": thresholded_validator_manifest_yaml(
            "ambiguous-threshold-routing",
            r#"        - condition: score_and_confidence_above
          threshold: 0.8
          target: SUCCESS
        - condition: score_above
          threshold: 0.6
          target: PARTIAL_PASS
        - condition: on_success
          target: VALIDATION_FAILED
        - condition: on_failure
          target: VALIDATION_ERROR"#
        ),
    });
    let result = service
        .invoke_aegis_workflow_create_tool(
            &mut create_args,
            ExecutionId::new(),
            AgentId::new(),
            1,
            &[],
            None,
            "zaru-pro",
            None,
            &test_tenant_scope(),
        )
        .await
        .expect("workflow create should return a result");

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };

    assert_eq!(payload["tool"], "aegis.workflow.create");
    assert_eq!(payload["deterministic_validation"]["passed"], true);
    assert_eq!(payload["semantic_validation"]["passed"], false);
    assert_eq!(payload["deployed"], false);
    let violations = payload["semantic_validation"]["violations"]
        .as_array()
        .expect("violations should be an array");
    assert_eq!(violations.len(), 2);
    assert!(violations.iter().any(|violation| {
        violation
            .as_str()
            .is_some_and(|text| text.contains("mixes `on_success` with score-based transitions"))
    }));
    assert!(violations.iter().any(|violation| {
        violation
            .as_str()
            .is_some_and(|text| text.contains("has no explicit `score_below` branch"))
    }));
}

// =============================================================================
// `aegis.workflow.create` registers the manifest for the caller's tenant, as
// `aegis.workflow.update` does (AEGIS row `workflow-create-tenant-unscoped`).
// =============================================================================

/// A judge verdict that clears the create tool's default thresholds.
const PASSING_JUDGE_VERDICT: &str =
    r#"{"valid": true, "score": 1.0, "confidence": 1.0, "feedback": "The workflow is sound."}"#;

/// Every child execution it starts has already completed with
/// [`PASSING_JUDGE_VERDICT`], so a workflow's semantic validation passes.
struct PassingJudgeExecutionService;

#[async_trait]
impl ExecutionService for PassingJudgeExecutionService {
    async fn start_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<ExecutionId> {
        anyhow::bail!("PassingJudgeExecutionService::start_execution not exercised in this test")
    }
    async fn start_execution_with_id(
        &self,
        execution_id: ExecutionId,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<ExecutionId> {
        Ok(execution_id)
    }
    async fn start_child_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: ExecutionId,
    ) -> Result<ExecutionId> {
        Ok(ExecutionId::new())
    }
    async fn get_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<Execution> {
        let mut exec = Execution::new(
            AgentId::new(),
            ExecutionInput {
                intent: None,
                input: serde_json::Value::Null,
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: None,
                attachments: Vec::new(),
            },
            3,
            "aegis-system-operator".to_string(),
        );
        exec.start();
        exec.start_iteration("validate".to_string()).unwrap();
        exec.complete_iteration(PASSING_JUDGE_VERDICT.to_string());
        exec.complete();
        Ok(exec)
    }
    async fn get_execution_unscoped(&self, _: ExecutionId) -> Result<Execution> {
        anyhow::bail!(
            "PassingJudgeExecutionService::get_execution_unscoped not exercised in this test"
        )
    }
    async fn get_iterations_for_tenant(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> Result<Vec<Iteration>> {
        anyhow::bail!(
            "PassingJudgeExecutionService::get_iterations_for_tenant not exercised in this test"
        )
    }
    async fn cancel_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<()> {
        anyhow::bail!("PassingJudgeExecutionService::cancel_execution not exercised in this test")
    }
    async fn stream_execution(
        &self,
        _: ExecutionId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ExecutionEvent>> + Send>>> {
        anyhow::bail!("PassingJudgeExecutionService::stream_execution not exercised in this test")
    }
    async fn stream_agent_events(
        &self,
        _: AgentId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<DomainEvent>> + Send>>> {
        anyhow::bail!(
            "PassingJudgeExecutionService::stream_agent_events not exercised in this test"
        )
    }
    async fn list_executions_for_tenant(
        &self,
        _: &TenantId,
        _: Option<AgentId>,
        _: Option<crate::domain::workflow::WorkflowId>,
        _: usize,
        _: usize,
    ) -> Result<Vec<Execution>> {
        anyhow::bail!(
            "PassingJudgeExecutionService::list_executions_for_tenant not exercised in this test"
        )
    }
    async fn delete_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<()> {
        anyhow::bail!("PassingJudgeExecutionService::delete_execution not exercised in this test")
    }
    async fn record_llm_interaction(
        &self,
        _: ExecutionId,
        _: u8,
        _: crate::domain::execution::LlmInteraction,
    ) -> Result<()> {
        anyhow::bail!(
            "PassingJudgeExecutionService::record_llm_interaction not exercised in this test"
        )
    }
    async fn store_iteration_trajectory(
        &self,
        _: ExecutionId,
        _: u8,
        _: Vec<crate::domain::execution::TrajectoryStep>,
    ) -> Result<()> {
        anyhow::bail!(
            "PassingJudgeExecutionService::store_iteration_trajectory not exercised in this test"
        )
    }
}

/// Registers a manifest into a workflow repository for the tenant it is given,
/// as the standard use case persists it, without a workflow engine. Its
/// tenant-less `register_workflow` is the trait's own.
struct RepositoryRegisterWorkflowUseCase {
    repository: Arc<InMemoryWorkflowRepository>,
}

#[async_trait]
impl crate::application::register_workflow::RegisterWorkflowUseCase
    for RepositoryRegisterWorkflowUseCase
{
    async fn register_workflow_for_tenant(
        &self,
        tenant_id: &TenantId,
        yaml_manifest: &str,
        _force: bool,
        scope: crate::domain::workflow::WorkflowScope,
        _consent: &crate::domain::workflow::RegistrationConsent,
    ) -> Result<crate::application::register_workflow::RegisteredWorkflow> {
        let mut workflow = WorkflowParser::parse_yaml(yaml_manifest)?;
        workflow.scope = scope;
        workflow.tenant_id = tenant_id.clone();
        self.repository
            .save_for_tenant(tenant_id, &workflow)
            .await?;
        Ok(crate::application::register_workflow::RegisteredWorkflow {
            workflow_id: workflow.id.to_string(),
            name: workflow.metadata.name.clone(),
            version: workflow.metadata.version.clone().unwrap_or_default(),
            status: "registered".to_string(),
            registered_at: chrono::Utc::now(),
            warnings: Vec::new(),
        })
    }
}

/// A tool service whose workflow authoring registers into `repository` and
/// whose semantic validation passes with the judge `test-agent`.
fn workflow_authoring_service(
    repository: Arc<InMemoryWorkflowRepository>,
) -> ToolInvocationService {
    workflow_authoring_service_over(repository, Arc::new(PassingJudgeExecutionService))
}

/// [`workflow_authoring_service`] whose judges run on `execution_service`.
fn workflow_authoring_service_over(
    repository: Arc<InMemoryWorkflowRepository>,
    execution_service: Arc<dyn ExecutionService>,
) -> ToolInvocationService {
    workflow_authoring_service_judged_by(
        repository,
        execution_service,
        test_agent_with_tools(&[]),
        None,
    )
}

/// [`workflow_authoring_service_over`] whose one agent is `judge`, living in
/// `owner`'s workspace alone when one is given.
fn workflow_authoring_service_judged_by(
    repository: Arc<InMemoryWorkflowRepository>,
    execution_service: Arc<dyn ExecutionService>,
    judge: Agent,
    owner: Option<TenantId>,
) -> ToolInvocationService {
    workflow_creating_service_judged_by(repository, execution_service, judge, owner).0
}

/// [`workflow_authoring_service_judged_by`] with the use case its workflow
/// runs start on, so a test reads the run `aegis.workflow.create` started.
fn workflow_creating_service_judged_by(
    repository: Arc<InMemoryWorkflowRepository>,
    execution_service: Arc<dyn ExecutionService>,
    judge: Agent,
    owner: Option<TenantId>,
) -> (
    ToolInvocationService,
    Arc<TestStartWorkflowExecutionUseCase>,
) {
    let executions =
        Arc::new(crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new());
    let starts = Arc::new(TestStartWorkflowExecutionUseCase {
        runs: Some(CreateRuns {
            executions: executions.clone(),
            workflows: repository.clone(),
        }),
        ..Default::default()
    });
    let lifecycle: Arc<dyn AgentLifecycleService> = Arc::new(FilteringAgentLifecycleService {
        agent: judge,
        owner,
    });
    let event_bus = Arc::new(crate::infrastructure::event_bus::EventBus::new(1024));
    let validation_service = Arc::new(
        crate::application::validation_service::ValidationService::new(
            event_bus.clone(),
            execution_service.clone(),
            lifecycle.clone(),
        ),
    );
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    let service = ToolInvocationService::new(
        Arc::new(InMemorySealSessionRepository::new()),
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new()),
        Arc::new(SealMiddleware::new()),
        Arc::new(ToolRouter::new(vec![])),
        fsal,
        volume_registry,
        lifecycle,
        execution_service,
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        event_bus,
        None,
    )
    .with_workflow_authoring(
        Arc::new(RepositoryRegisterWorkflowUseCase {
            repository: repository.clone(),
        }),
        validation_service,
    )
    .with_workflow_repository(repository)
    .with_workflow_execution_repo(executions)
    .with_workflow_execution(starts.clone());
    (service, starts)
}

/// The built-in workflow `aegis.workflow.create` starts to judge and
/// register a manifest.
const WORKFLOW_CREATE_RUN: &str = "builtin-workflow-create";

impl ToolInvocationService {
    /// A workflow's creation as its caller sees it end to end:
    /// `aegis.workflow.create` answers at once with the run of
    /// [`WORKFLOW_CREATE_RUN`] it started, and that run's `workflow_create`
    /// step judges and registers the manifest; the step's result is the
    /// creation's answer. A create refused before a run starts answers as it
    /// was refused.
    #[allow(clippy::too_many_arguments)]
    async fn create_through_its_run(
        &self,
        starts: &TestStartWorkflowExecutionUseCase,
        args: &mut Value,
        execution_id: ExecutionId,
        agent_id: AgentId,
        iteration_number: u8,
        tool_audit_history: &[crate::domain::execution::TrajectoryStep],
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        security_context_name: &str,
        conversation: Option<&str>,
        scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let answered = self
            .invoke_aegis_workflow_create_tool(
                args,
                execution_id,
                agent_id,
                iteration_number,
                tool_audit_history,
                caller_identity,
                security_context_name,
                conversation,
                scope,
            )
            .await?;
        let ToolInvocationResult::Direct(answer) = answered else {
            return Ok(answered);
        };
        if answer["status"] != "started" {
            return Ok(ToolInvocationResult::Direct(answer));
        }
        let request = starts
            .last_request
            .lock()
            .await
            .clone()
            .expect("aegis.workflow.create answered a run it did not start");
        assert_eq!(request.workflow_id, WORKFLOW_CREATE_RUN);
        let run = answer["execution_id"]
            .as_str()
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .unwrap_or_else(|| panic!("the run's id is answered: {answer}"));
        let tenant = request.tenant_id.clone().expect("the run's tenant");
        let step = self
            .run_host_action(
                &tenant,
                run,
                None,
                "workflow_create",
                &serde_json::json!({ "request": request.input["request"] }).to_string(),
            )
            .await;
        Ok(ToolInvocationResult::Direct(step.result))
    }
}

/// `aegis.workflow.create` answers at once, before any judge is asked: it
/// starts the built-in run that judges and registers the manifest, as its
/// caller, and answers that run's id with the plain instruction to wait on
/// it. Nothing is registered until the run's step registers it.
#[tokio::test]
async fn workflow_create_answers_at_once_with_the_run_that_judges_and_registers() {
    let repository = Arc::new(InMemoryWorkflowRepository::new());
    let (service, starts) = workflow_creating_service_judged_by(
        repository.clone(),
        Arc::new(PassingJudgeExecutionService),
        test_agent_with_tools(&[]),
        None,
    );
    let alice = TenantId::for_consumer_user("alice-sub").unwrap();
    let manifest = test_workflow_manifest_yaml("alices-later-flow");
    let mut args = serde_json::json!({
        "manifest_yaml": manifest,
        "judge_agents": ["test-agent"],
        "min_score": 0.6,
    });
    let caller = calling_person("alice-sub");

    let answer = match service
        .invoke_aegis_workflow_create_tool(
            &mut args,
            ExecutionId::new(),
            AgentId::new(),
            1,
            &[],
            Some(&caller),
            "zaru-pro",
            None,
            &consumer_tenant_scope(alice.clone()),
        )
        .await
    {
        Ok(ToolInvocationResult::Direct(answer)) => answer,
        other => panic!("expected a direct answer, got {other:?}"),
    };

    assert_eq!(answer["status"], "started", "{answer}");
    let started = starts
        .last_started
        .lock()
        .await
        .clone()
        .expect("a run was started");
    assert_eq!(answer["execution_id"], started.execution_id, "{answer}");
    assert!(
        answer.to_string().contains("aegis.workflow.wait"),
        "the answer tells the caller to wait on the run: {answer}"
    );
    let request = starts
        .last_request
        .lock()
        .await
        .clone()
        .expect("the run's request");
    assert_eq!(request.workflow_id, WORKFLOW_CREATE_RUN);
    assert_eq!(request.tenant_id.as_ref(), Some(&alice));
    assert_eq!(
        *starts.last_identity.lock().await,
        Some(Some("alice-sub".to_string())),
        "the run is started as its caller"
    );
    let carried: Value = serde_json::from_str(
        request.input["request"]
            .as_str()
            .unwrap_or_else(|| panic!("the run's input carries the request: {:?}", request.input)),
    )
    .expect("the request is JSON");
    assert_eq!(carried["manifest_yaml"], manifest);
    assert_eq!(carried["judge_agents"], serde_json::json!(["test-agent"]));
    assert_eq!(carried["min_score"], 0.6);
    assert!(
        repository
            .find_by_name_for_tenant(&alice, "alices-later-flow")
            .await
            .unwrap()
            .is_none(),
        "nothing is registered before the run's step judges it"
    );
}

/// A run's `workflow_create` step judges only with judges its own tenant
/// sees: a request naming another workspace's judge, by its id, registers
/// nothing.
#[tokio::test]
async fn a_workflow_create_step_is_judged_only_by_judges_its_tenant_sees() {
    let repository = Arc::new(InMemoryWorkflowRepository::new());
    let bob = TenantId::for_consumer_user("bob-sub").unwrap();
    let alice = TenantId::for_consumer_user("alice-sub").unwrap();
    let judge = test_agent_with_tools(&[]);
    let bobs_judge = judge.id.0.to_string();
    let (service, starts) = workflow_creating_service_judged_by(
        repository.clone(),
        Arc::new(PassingJudgeExecutionService),
        judge,
        Some(bob),
    );
    let run = ExecutionId::new();
    let builtin = starts.the_builtin_create_run().await;
    starts
        .record_run(&alice, &builtin, run, Some("alice-sub"))
        .await;
    let request = serde_json::json!({
        "manifest_yaml": test_workflow_manifest_yaml("judged-by-bobs"),
        "judge_agents": [bobs_judge],
    })
    .to_string();

    let step = service
        .run_host_action(
            &alice,
            run.0,
            None,
            "workflow_create",
            &serde_json::json!({ "request": request }).to_string(),
        )
        .await;

    assert!(!step.ok, "{:?}", step.result);
    let sentence = step.sentence.unwrap_or_default();
    assert!(sentence.contains("not found"), "{sentence}");
    assert!(
        repository
            .find_by_name_for_tenant(&alice, "judged-by-bobs")
            .await
            .unwrap()
            .is_none(),
        "nothing is registered"
    );
}

/// aa ITEM-417: a workflow a key's generate run makes is stored only as a new
/// one: never over a name that exists, never with `force`, and by no run that
/// was not started to generate it.
#[tokio::test]
async fn a_generate_run_stores_its_workflow_only_as_a_new_one() {
    use crate::domain::api_scope::{with_mark, GENERATES_WORKFLOW, STORES_GENERATED_WORKFLOW};
    let repository = Arc::new(InMemoryWorkflowRepository::new());
    let (service, starts) = workflow_creating_service_judged_by(
        repository.clone(),
        Arc::new(PassingJudgeExecutionService),
        test_agent_with_tools(&[]),
        None,
    );
    let alice = TenantId::for_consumer_user("alice-sub").unwrap();
    let caller = calling_person("alice-sub");
    let held = vec!["workflow:generate".to_string()];
    let marked = with_mark(Some(&held), GENERATES_WORKFLOW);
    let mut answers = Vec::new();
    for (name, force, key_scopes) in [
        ("made-by-the-run", false, marked.clone()),
        ("made-by-the-run", false, marked.clone()),
        ("forced-by-the-run", true, marked),
        ("made-by-another-run", false, Some(held.clone())),
    ] {
        let answer = service
            .create_through_its_run(
                &starts,
                &mut serde_json::json!({
                    "manifest_yaml": test_workflow_manifest_yaml(name),
                    "judge_agents": ["test-agent"],
                    "min_score": 0.6,
                    "force": force,
                }),
                ExecutionId::new(),
                AgentId::new(),
                1,
                &[],
                Some(&caller),
                "zaru-pro",
                None,
                &consumer_tenant_scope(alice.clone()).with_key_scopes(key_scopes),
            )
            .await;
        answers.push(match answer {
            Ok(ToolInvocationResult::Direct(answer)) => answer,
            other => panic!("expected a direct answer, got {other:?}"),
        });
    }
    let error = |n: usize| answers[n]["error"].as_str().unwrap_or_default().to_string();
    assert_eq!(answers[0]["deployed"], true, "{answers:#?}");
    assert!(error(1).contains("exists already"), "{answers:#?}");
    assert!(error(2).contains("force"), "{answers:#?}");
    assert!(error(3).contains("workflow:deploy"), "{answers:#?}");
    // The run that judged and stored it may store that, and generates nothing.
    let started = starts.last_request.lock().await.clone().unwrap();
    assert_eq!(
        started.key_scopes,
        with_mark(Some(&held), STORES_GENERATED_WORKFLOW)
    );
    for name in ["forced-by-the-run", "made-by-another-run"] {
        let stored = repository.find_by_name_for_tenant(&alice, name).await;
        assert!(stored.unwrap().is_none(), "{name} was stored");
    }

    // The step holds to the same, whatever its run was started with.
    let builtin = starts.the_builtin_create_run().await;
    for (name, key_scopes, sentence) in [
        (
            "made-by-the-run",
            with_mark(Some(&held), STORES_GENERATED_WORKFLOW),
            "exists already",
        ),
        ("a-new-one", Some(held.clone()), "workflow:deploy"),
    ] {
        let run = ExecutionId::new();
        starts
            .record_run_holding(&alice, &builtin, run, Some("alice-sub"), key_scopes)
            .await;
        let request = serde_json::json!({
            "manifest_yaml": test_workflow_manifest_yaml(name),
            "judge_agents": ["test-agent"],
        })
        .to_string();
        let step = service
            .run_host_action(
                &alice,
                run.0,
                None,
                "workflow_create",
                &serde_json::json!({ "request": request }).to_string(),
            )
            .await;
        assert!(!step.ok, "{:?}", step.result);
        let said = step.sentence.unwrap_or_default();
        assert!(said.contains(sentence), "{name}: {said}");
    }
}

/// aa ITEM-417: a workflow's `agent_create` step is held to the scopes of the
/// key that started the run; a generate run's leave does not reach it.
#[tokio::test]
async fn an_agent_create_step_is_held_to_the_scopes_of_its_run() {
    use crate::domain::api_scope::{with_mark, GENERATES_WORKFLOW};
    let alice = TenantId::for_consumer_user("alice-sub").unwrap();
    let (service, starts) = workflow_creating_service_judged_by(
        Arc::new(InMemoryWorkflowRepository::new()),
        Arc::new(PassingJudgeExecutionService),
        test_agent_with_tools(&[]),
        None,
    );
    let builtin = starts.the_builtin_create_run().await;
    let held = vec!["workflow:run".to_string()];
    for key_scopes in [
        Some(held.clone()),
        with_mark(Some(&held), GENERATES_WORKFLOW),
    ] {
        let run = ExecutionId::new();
        starts
            .record_run_holding(&alice, &builtin, run, Some("alice-sub"), key_scopes)
            .await;
        let step = service
            .run_host_action(
                &alice,
                run.0,
                None,
                "agent_create",
                &serde_json::json!({ "manifest": "name: made" }).to_string(),
            )
            .await;
        assert!(!step.ok, "{:?}", step.result);
        let said = step.sentence.unwrap_or_default();
        assert!(said.contains("agent:deploy"), "{said}");
    }
}

/// aa ITEM-417: a key holding only the generate scope starts its generate
/// run, which carries the key's scopes and leave to store what it makes.
#[tokio::test]
async fn a_generate_run_starts_with_leave_to_store_what_it_makes() {
    use crate::domain::api_scope::{
        with_mark, GENERATES_AGENT, GENERATES_WORKFLOW, KEY_SCOPES_INPUT_KEY,
    };
    let held = vec!["agent:generate".to_string()];
    let (service, captured) =
        build_attachments_capturing_service("agent-creator-agent", AgentId::new());
    service
        .invoke_aegis_agent_generate_tool(
            &mut serde_json::json!({ "input": "build me a bot" }),
            &empty_security_context(),
            None,
            &test_tenant_scope().with_key_scopes(Some(held.clone())),
        )
        .await
        .expect("aegis.agent.generate answers");
    let started = captured.lock().unwrap().clone().expect("a run started");
    assert_eq!(
        started.input[KEY_SCOPES_INPUT_KEY],
        serde_json::json!(with_mark(Some(&held), GENERATES_AGENT))
    );

    let held = vec!["workflow:generate".to_string()];
    let (service, starts) = workflow_creating_service_judged_by(
        Arc::new(InMemoryWorkflowRepository::new()),
        Arc::new(PassingJudgeExecutionService),
        test_agent_with_tools(&[]),
        None,
    );
    let alice = TenantId::for_consumer_user("alice-sub").unwrap();
    for (key_scopes, carried) in [
        (
            Some(held.clone()),
            with_mark(Some(&held), GENERATES_WORKFLOW),
        ),
        (None, None),
    ] {
        service
            .invoke_aegis_workflow_generate_tool(
                &mut serde_json::json!({ "input": "a workflow that greets" }),
                Some(&calling_person("alice-sub")),
                &consumer_tenant_scope(alice.clone()).with_key_scopes(key_scopes),
            )
            .await
            .expect("aegis.workflow.generate answers");
        let started = starts.last_request.lock().await.clone().unwrap();
        assert_eq!(started.key_scopes, carried);
    }
}

/// `workflow_create` registers a workflow only as the step of the
/// platform's `builtin-workflow-create`, the run `aegis.workflow.create`
/// starts after its checks: a person's own workflow, even one named
/// `builtin-workflow-create`, cannot use it to register a workflow past the
/// tool's admission.
#[tokio::test]
async fn workflow_create_runs_only_as_the_step_of_the_platforms_create_run() {
    let repository = Arc::new(InMemoryWorkflowRepository::new());
    let alice = TenantId::for_consumer_user("alice-sub").unwrap();
    let (service, starts) = workflow_creating_service_judged_by(
        repository.clone(),
        Arc::new(PassingJudgeExecutionService),
        test_agent_with_tools(&[]),
        None,
    );
    starts.the_builtin_create_run().await;
    let alices_own = crate::infrastructure::workflow_parser::WorkflowParser::parse_yaml(
        &test_workflow_manifest_yaml(WORKFLOW_CREATE_RUN),
    )
    .unwrap();
    repository
        .save_for_tenant(&alice, &alices_own)
        .await
        .unwrap();
    let run = ExecutionId::new();
    starts
        .record_run(&alice, &alices_own, run, Some("alice-sub"))
        .await;
    let request = serde_json::json!({
        "manifest_yaml": test_workflow_manifest_yaml("past-the-admission"),
        "judge_agents": ["test-agent"],
    })
    .to_string();

    let step = service
        .run_host_action(
            &alice,
            run.0,
            None,
            "workflow_create",
            &serde_json::json!({ "request": request }).to_string(),
        )
        .await;

    assert!(!step.ok, "{:?}", step.result);
    let sentence = step.sentence.unwrap_or_default();
    assert!(sentence.contains(WORKFLOW_CREATE_RUN), "{sentence}");
    assert!(
        repository
            .find_by_name_for_tenant(&alice, "past-the-admission")
            .await
            .unwrap()
            .is_none(),
        "nothing is registered"
    );

    // Nor a run named in another tenant than its own.
    let bob = TenantId::for_consumer_user("bob-sub").unwrap();
    let builtin = starts.the_builtin_create_run().await;
    let alices_run = ExecutionId::new();
    starts
        .record_run(&alice, &builtin, alices_run, Some("alice-sub"))
        .await;
    let step = service
        .run_host_action(
            &bob,
            alices_run.0,
            None,
            "workflow_create",
            &serde_json::json!({ "request": request }).to_string(),
        )
        .await;
    assert!(!step.ok, "{:?}", step.result);
    assert!(
        repository
            .find_by_name_for_tenant(&bob, "past-the-admission")
            .await
            .unwrap()
            .is_none(),
        "nothing is registered in a tenant the run is not of"
    );
}

#[tokio::test]
async fn workflow_create_registers_for_the_callers_tenant() {
    let repository = Arc::new(InMemoryWorkflowRepository::new());
    let (service, starts) = workflow_creating_service_judged_by(
        repository.clone(),
        Arc::new(PassingJudgeExecutionService),
        test_agent_with_tools(&[]),
        None,
    );
    let alice = TenantId::for_consumer_user("alice-sub").unwrap();
    let bob = TenantId::for_consumer_user("bob-sub").unwrap();

    let mut args = serde_json::json!({
        "manifest_yaml": test_workflow_manifest_yaml("alices-flow"),
        "judge_agents": ["test-agent"],
    });
    let result = service
        .create_through_its_run(
            &starts,
            &mut args,
            ExecutionId::new(),
            AgentId::new(),
            1,
            &[],
            None,
            "zaru-pro",
            None,
            &consumer_tenant_scope(alice.clone()),
        )
        .await
        .expect("workflow create should return a result");

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };
    assert_eq!(payload["deployed"], true, "payload: {payload}");
    assert!(
        repository
            .find_by_name_for_tenant(&alice, "alices-flow")
            .await
            .unwrap()
            .is_some(),
        "a workflow created from Alice's scope must be registered in Alice's tenant"
    );
    assert!(
        repository
            .find_by_name_for_tenant(&bob, "alices-flow")
            .await
            .unwrap()
            .is_none(),
        "a workflow created from Alice's scope must not be visible to Bob's tenant"
    );
    assert!(
        repository
            .find_by_name_for_tenant(&TenantId::consumer(), "alices-flow")
            .await
            .unwrap()
            .is_none(),
        "a workflow created from Alice's scope must not land in the shared consumer tenant"
    );
}

/// A person's own judge, an agent of their own workspace, judges a manifest
/// they create: it is read where the caller stands, not in the system
/// tenant, where it does not exist.
#[tokio::test]
async fn workflow_create_is_judged_by_a_judge_of_the_callers_own_workspace() {
    let repository = Arc::new(InMemoryWorkflowRepository::new());
    let alice = TenantId::for_consumer_user("alice-sub").unwrap();
    let (service, starts) = workflow_creating_service_judged_by(
        repository.clone(),
        Arc::new(PassingJudgeExecutionService),
        test_agent_with_tools(&[]),
        Some(alice.clone()),
    );
    let mut args = serde_json::json!({
        "manifest_yaml": test_workflow_manifest_yaml("judged-by-my-own"),
        "judge_agents": ["test-agent"],
    });
    let result = service
        .create_through_its_run(
            &starts,
            &mut args,
            ExecutionId::new(),
            AgentId::new(),
            1,
            &[],
            None,
            "zaru-pro",
            None,
            &consumer_tenant_scope(alice),
        )
        .await
        .expect("workflow create should return a result");
    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };
    assert_eq!(
        payload["deployed"], true,
        "a judge of the caller's own workspace did not judge the manifest: {payload}"
    );
}

/// `judge_agents` takes a judge by its agent id as well as by its name.
#[tokio::test]
async fn workflow_create_takes_a_judge_by_its_agent_id() {
    let repository = Arc::new(InMemoryWorkflowRepository::new());
    let alice = TenantId::for_consumer_user("alice-sub").unwrap();
    let judge = test_agent_with_tools(&[]);
    let judge_id = judge.id.0.to_string();
    let (service, starts) = workflow_creating_service_judged_by(
        repository.clone(),
        Arc::new(PassingJudgeExecutionService),
        judge,
        Some(alice.clone()),
    );
    let mut args = serde_json::json!({
        "manifest_yaml": test_workflow_manifest_yaml("judged-by-id"),
        "judge_agents": [judge_id],
    });
    let payload = match service
        .create_through_its_run(
            &starts,
            &mut args,
            ExecutionId::new(),
            AgentId::new(),
            1,
            &[],
            None,
            "zaru-pro",
            None,
            &consumer_tenant_scope(alice),
        )
        .await
    {
        Ok(ToolInvocationResult::Direct(payload)) => payload,
        Ok(_) => panic!("expected direct payload"),
        Err(e) => panic!("a judge named by its agent id was refused: {e:?}"),
    };
    assert_eq!(
        payload["deployed"], true,
        "a judge named by its agent id did not judge the manifest: {payload}"
    );
}

#[tokio::test]
async fn workflow_create_refuses_a_tenant_the_caller_cannot_name() {
    let repository = Arc::new(InMemoryWorkflowRepository::new());
    let service = workflow_authoring_service(repository.clone());
    let alice = TenantId::for_consumer_user("alice-sub").unwrap();
    let bob = TenantId::for_consumer_user("bob-sub").unwrap();

    let mut args = serde_json::json!({
        "manifest_yaml": test_workflow_manifest_yaml("named-elsewhere"),
        "judge_agents": ["test-agent"],
        "tenant_id": bob.as_str(),
    });
    let err = service
        .invoke_aegis_workflow_create_tool(
            &mut args,
            ExecutionId::new(),
            AgentId::new(),
            1,
            &[],
            None,
            "zaru-pro",
            None,
            &consumer_tenant_scope(alice.clone()),
        )
        .await
        .expect_err("a create naming another tenant must be refused");
    assert!(
        matches!(err, SealSessionError::TenantMismatch { .. }),
        "expected TenantMismatch, got {err:?}"
    );

    let mut update_args = serde_json::json!({
        "manifest_yaml": test_workflow_manifest_yaml("named-elsewhere"),
        "tenant_id": bob.as_str(),
    });
    let update_err = service
        .invoke_aegis_workflow_update_tool(
            &mut update_args,
            ExecutionId::new(),
            AgentId::new(),
            None,
            "zaru-pro",
            None,
            &consumer_tenant_scope(alice.clone()),
        )
        .await
        .expect_err("an update naming another tenant is refused");
    assert_eq!(
        std::mem::discriminant(&err),
        std::mem::discriminant(&update_err),
        "create must refuse as update refuses"
    );

    for tenant in [&alice, &bob, &TenantId::consumer()] {
        assert!(
            repository
                .find_by_name_for_tenant(tenant, "named-elsewhere")
                .await
                .unwrap()
                .is_none(),
            "a refused create must register nothing (tenant {tenant})"
        );
    }
}

// =============================================================================
// `aegis.workflow.create` from a Zaru chat session, whose execution id is
// minted at attestation and stored nowhere (AEGIS row
// `workflow-create-internal-error`).
// =============================================================================

/// Stores no execution, as a chat session's minted id is stored nowhere: a
/// child of any parent is refused as the standard service refuses it, and the
/// unscoped lookup answers none. A top-level judge start succeeds; the judge
/// then completes with [`PASSING_JUDGE_VERDICT`], or fails when
/// `judge_fails`.
#[derive(Default)]
struct ChatSessionJudgeExecutionService {
    judge_fails: bool,
    /// The verdict the judge completes with in place of
    /// [`PASSING_JUDGE_VERDICT`].
    judge_verdict: Option<&'static str>,
    /// How long the judge takes to give its verdict, on tokio's clock: it
    /// reads running until then. `None`: at once.
    judge_takes: Option<std::time::Duration>,
    started: std::sync::Mutex<Option<tokio::time::Instant>>,
}

#[async_trait]
impl ExecutionService for ChatSessionJudgeExecutionService {
    async fn start_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<ExecutionId> {
        *self.started.lock().unwrap() = Some(tokio::time::Instant::now());
        Ok(ExecutionId::new())
    }
    async fn start_execution_with_id(
        &self,
        execution_id: ExecutionId,
        agent_id: AgentId,
        input: ExecutionInput,
        security_context_name: String,
        identity: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<ExecutionId> {
        *self.started.lock().unwrap() = Some(tokio::time::Instant::now());
        PassingJudgeExecutionService
            .start_execution_with_id(
                execution_id,
                agent_id,
                input,
                security_context_name,
                identity,
            )
            .await
    }
    async fn start_child_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        parent_execution_id: ExecutionId,
    ) -> Result<ExecutionId> {
        anyhow::bail!("Parent execution {parent_execution_id} not found")
    }
    async fn get_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<Execution> {
        let started = *self.started.lock().unwrap();
        if let (Some(takes), Some(started)) = (self.judge_takes, started) {
            if started.elapsed() < takes {
                let mut running = Execution::new(
                    AgentId::new(),
                    ExecutionInput {
                        intent: None,
                        input: serde_json::Value::Null,
                        workspace_volume_id: None,
                        workspace_volume_mount_path: None,
                        workspace_remote_path: None,
                        workflow_execution_id: None,
                        attachments: Vec::new(),
                    },
                    3,
                    "aegis-system-operator".to_string(),
                );
                running.start();
                return Ok(running);
            }
        }
        let mut exec = PassingJudgeExecutionService
            .get_execution_for_tenant(tenant_id, id)
            .await?;
        if self.judge_fails {
            exec.fail("the judge's model was unreachable".to_string());
        } else if let Some(verdict) = self.judge_verdict {
            let mut judged = Execution::new(
                AgentId::new(),
                exec.input.clone(),
                3,
                "aegis-system-operator".to_string(),
            );
            judged.start();
            judged.start_iteration("validate".to_string()).unwrap();
            judged.complete_iteration(verdict.to_string());
            judged.complete();
            return Ok(judged);
        }
        Ok(exec)
    }
    async fn get_execution_unscoped(&self, _: ExecutionId) -> Result<Execution> {
        anyhow::bail!("Execution not found")
    }
    async fn get_iterations_for_tenant(
        &self,
        tenant_id: &TenantId,
        exec_id: ExecutionId,
    ) -> Result<Vec<Iteration>> {
        PassingJudgeExecutionService
            .get_iterations_for_tenant(tenant_id, exec_id)
            .await
    }
    async fn cancel_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<()> {
        PassingJudgeExecutionService
            .cancel_execution_for_tenant(tenant_id, id)
            .await
    }
    async fn stream_execution(
        &self,
        id: ExecutionId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ExecutionEvent>> + Send>>> {
        PassingJudgeExecutionService.stream_execution(id).await
    }
    async fn stream_agent_events(
        &self,
        id: AgentId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<DomainEvent>> + Send>>> {
        PassingJudgeExecutionService.stream_agent_events(id).await
    }
    async fn list_executions_for_tenant(
        &self,
        tenant_id: &TenantId,
        agent_id: Option<AgentId>,
        workflow_id: Option<crate::domain::workflow::WorkflowId>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>> {
        PassingJudgeExecutionService
            .list_executions_for_tenant(tenant_id, agent_id, workflow_id, limit, offset)
            .await
    }
    async fn delete_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<()> {
        PassingJudgeExecutionService
            .delete_execution_for_tenant(tenant_id, id)
            .await
    }
    async fn record_llm_interaction(
        &self,
        execution_id: ExecutionId,
        iteration: u8,
        interaction: crate::domain::execution::LlmInteraction,
    ) -> Result<()> {
        PassingJudgeExecutionService
            .record_llm_interaction(execution_id, iteration, interaction)
            .await
    }
    async fn store_iteration_trajectory(
        &self,
        execution_id: ExecutionId,
        iteration: u8,
        trajectory: Vec<crate::domain::execution::TrajectoryStep>,
    ) -> Result<()> {
        PassingJudgeExecutionService
            .store_iteration_trajectory(execution_id, iteration, trajectory)
            .await
    }
}

#[tokio::test]
async fn workflow_create_from_a_chat_session_with_an_unstored_execution_id_deploys() {
    let repository = Arc::new(InMemoryWorkflowRepository::new());
    let (service, starts) = workflow_creating_service_judged_by(
        repository.clone(),
        Arc::new(ChatSessionJudgeExecutionService::default()),
        test_agent_with_tools(&[]),
        None,
    );
    let alice = TenantId::for_consumer_user("alice-sub").unwrap();

    let mut args = serde_json::json!({
        "manifest_yaml": test_workflow_manifest_yaml("chat-deployed-flow"),
        "judge_agents": ["test-agent"],
    });
    let result = service
        .create_through_its_run(
            &starts,
            &mut args,
            ExecutionId::new(),
            AgentId::new(),
            1,
            &[],
            None,
            "zaru-pro",
            None,
            &consumer_tenant_scope(alice.clone()),
        )
        .await
        .expect("a create from a chat session must answer, not fail");

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };
    assert_eq!(payload["deployed"], true, "payload: {payload}");
    assert_eq!(
        payload["semantic_validation"]["passed"], true,
        "payload: {payload}"
    );
    assert!(
        repository
            .find_by_name_for_tenant(&alice, "chat-deployed-flow")
            .await
            .unwrap()
            .is_some(),
        "the workflow must be registered in Alice's tenant"
    );
}

/// A judge whose own manifest bounds it at 300 s, and whose model takes
/// 120 s to answer, as the `judge` alias does at times: the create run's step waits for it within its own bound and
/// registers the workflow, never ending it as timed out at 90 s.
#[tokio::test(start_paused = true)]
async fn workflow_create_waits_for_each_judge_within_its_own_bound() {
    let repository = Arc::new(InMemoryWorkflowRepository::new());
    let mut judge = test_agent_with_tools(&[]);
    judge.manifest = serde_yaml::from_str(
        r#"
apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: test-agent
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
    isolation: inherit
    model: judge
  tools: []
  security:
    resources:
      timeout: "300s"
"#,
    )
    .unwrap();
    let (service, starts) = workflow_creating_service_judged_by(
        repository.clone(),
        Arc::new(ChatSessionJudgeExecutionService {
            judge_takes: Some(std::time::Duration::from_secs(120)),
            ..Default::default()
        }),
        judge,
        None,
    );
    let alice = TenantId::for_consumer_user("alice-sub").unwrap();

    let mut args = serde_json::json!({
        "manifest_yaml": test_workflow_manifest_yaml("judged-slowly-flow"),
        "judge_agents": ["test-agent"],
    });
    let result = service
        .create_through_its_run(
            &starts,
            &mut args,
            ExecutionId::new(),
            AgentId::new(),
            1,
            &[],
            None,
            "zaru-pro",
            None,
            &consumer_tenant_scope(alice.clone()),
        )
        .await
        .unwrap();

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };
    assert_eq!(payload["deployed"], true, "payload: {payload}");
    assert!(
        repository
            .find_by_name_for_tenant(&alice, "judged-slowly-flow")
            .await
            .unwrap()
            .is_some(),
        "the workflow is registered once its judge answers"
    );
}

#[tokio::test]
async fn workflow_create_answers_a_failed_judge_as_a_failed_semantic_validation() {
    let repository = Arc::new(InMemoryWorkflowRepository::new());
    let (service, starts) = workflow_creating_service_judged_by(
        repository.clone(),
        Arc::new(ChatSessionJudgeExecutionService {
            judge_fails: true,
            ..Default::default()
        }),
        test_agent_with_tools(&[]),
        None,
    );
    let alice = TenantId::for_consumer_user("alice-sub").unwrap();

    let mut args = serde_json::json!({
        "manifest_yaml": test_workflow_manifest_yaml("judged-badly-flow"),
        "judge_agents": ["test-agent"],
    });
    let result = service
        .create_through_its_run(
            &starts,
            &mut args,
            ExecutionId::new(),
            AgentId::new(),
            1,
            &[],
            None,
            "zaru-pro",
            None,
            &consumer_tenant_scope(alice.clone()),
        )
        .await
        .expect("a judge failure must be answered to the caller, not raised as an internal error");

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };
    assert_eq!(payload["deployed"], false, "payload: {payload}");
    assert_eq!(
        payload["deterministic_validation"]["passed"], true,
        "payload: {payload}"
    );
    assert_eq!(
        payload["semantic_validation"]["passed"], false,
        "payload: {payload}"
    );
    let error = payload["semantic_validation"]["error"]
        .as_str()
        .unwrap_or_else(|| panic!("the judges' words must be answered: {payload}"));
    assert!(
        error.contains("Insufficient judges succeeded: 0 of 1 required"),
        "error: {error}"
    );
    // zaru ITEM-757: a judge that could not produce a verdict is not a
    // verdict. The answer says the judges were not heard, and its error
    // carries the judge's own failure.
    assert_eq!(
        payload["semantic_validation"]["judged"], false,
        "payload: {payload}"
    );
    assert!(
        payload["semantic_validation"].get("score").is_none(),
        "a judge that gave no verdict gives no score: {payload}"
    );
    assert!(
        error.contains("the judge's model was unreachable"),
        "the judge's own failure is carried: {error}"
    );
    assert!(
        repository
            .find_by_name_for_tenant(&alice, "judged-badly-flow")
            .await
            .unwrap()
            .is_none(),
        "a workflow its judges did not pass must not be registered"
    );
}

/// zaru ITEM-757: judges that gave a verdict below the thresholds are
/// answered with that verdict, marked judged, and no judge error.
#[tokio::test]
async fn workflow_create_answers_a_verdict_below_the_thresholds_as_judged() {
    let repository = Arc::new(InMemoryWorkflowRepository::new());
    let (service, starts) = workflow_creating_service_judged_by(
        repository.clone(),
        Arc::new(ChatSessionJudgeExecutionService {
            judge_verdict: Some(
                r#"{"valid": false, "score": 0.2, "confidence": 0.9, "feedback": "The workflow loops forever."}"#,
            ),
            ..Default::default()
        }),
        test_agent_with_tools(&[]),
        None,
    );
    let alice = TenantId::for_consumer_user("alice-sub").unwrap();

    let mut args = serde_json::json!({
        "manifest_yaml": test_workflow_manifest_yaml("judged-low-flow"),
        "judge_agents": ["test-agent"],
    });
    let result = service
        .create_through_its_run(
            &starts,
            &mut args,
            ExecutionId::new(),
            AgentId::new(),
            1,
            &[],
            None,
            "zaru-pro",
            None,
            &consumer_tenant_scope(alice.clone()),
        )
        .await
        .expect("a verdict below the thresholds is answered to the caller");

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };
    let semantic = &payload["semantic_validation"];
    assert_eq!(payload["deployed"], false, "payload: {payload}");
    assert_eq!(semantic["passed"], false, "payload: {payload}");
    assert_eq!(semantic["judged"], true, "payload: {payload}");
    assert_eq!(semantic["score"], 0.2, "payload: {payload}");
    assert!(semantic.get("error").is_none(), "payload: {payload}");
    assert!(
        repository
            .find_by_name_for_tenant(&alice, "judged-low-flow")
            .await
            .unwrap()
            .is_none(),
        "a workflow its judges scored below the thresholds is not registered"
    );
}

#[test]
fn build_tool_audit_history_includes_schema_validate_and_get_evidence() {
    let execution_id = ExecutionId::new();
    let tool_audit_history = vec![
            crate::domain::execution::TrajectoryStep {
                tool_name: "aegis.schema.get".to_string(),
                arguments_json: r#"{"key":"workflow/manifest/v1"}"#.to_string(),
                status: "completed".to_string(),
                result_json: Some(
                    r#"{"title":"Workflow Manifest","type":"object","properties":{"states":{"type":"array"}}}"#
                        .to_string(),
                ),
                error: None,
            },
            crate::domain::execution::TrajectoryStep {
                tool_name: "aegis.schema.validate".to_string(),
                arguments_json:
                    r#"{"kind":"workflow","manifest_yaml":"apiVersion: 100monkeys.ai/v1\nkind: Workflow"}"#
                        .to_string(),
                status: "completed".to_string(),
                result_json: Some(r#"{"valid":true,"errors":[]}"#.to_string()),
                error: None,
            },
        ];

    let audit_history =
        ToolInvocationService::build_tool_audit_history(execution_id, 1, &tool_audit_history);

    assert_eq!(audit_history["execution_id"], execution_id.to_string());
    assert_eq!(audit_history["available"], true);
    assert_eq!(audit_history["iteration_number"], 1);
    assert_eq!(audit_history["tool_calls"].as_array().unwrap().len(), 2);
    assert_eq!(
        audit_history["tool_calls"][0]["tool_name"],
        "aegis.schema.get"
    );
    assert_eq!(
        audit_history["tool_calls"][0]["arguments_summary"]["key"],
        "workflow/manifest/v1"
    );
    assert_eq!(
        audit_history["tool_calls"][0]["result_summary"]["schema_key"],
        "workflow/manifest/v1"
    );
    assert_eq!(
        audit_history["tool_calls"][0]["result_summary"]["result_kind"],
        "schema"
    );
    assert_eq!(
        audit_history["tool_calls"][1]["tool_name"],
        "aegis.schema.validate"
    );
    assert_eq!(
        audit_history["tool_calls"][1]["arguments_summary"]["kind"],
        "workflow"
    );
    assert_eq!(
        audit_history["tool_calls"][1]["arguments_summary"]["manifest_present"],
        true
    );
    assert_eq!(
        audit_history["tool_calls"][1]["result_summary"]["valid"],
        true
    );
    assert_eq!(
        audit_history["latest_schema_get"]["tool_name"],
        "aegis.schema.get"
    );
    assert_eq!(
        audit_history["latest_schema_validate"]["tool_name"],
        "aegis.schema.validate"
    );
    assert!(audit_history.get("schema_get_evidence").is_none());
    assert!(audit_history.get("schema_validate_evidence").is_none());
}

#[test]
fn build_semantic_judge_payload_includes_tool_audit_history() {
    let execution_id = ExecutionId::new();
    let tool_audit_history = vec![
            crate::domain::execution::TrajectoryStep {
                tool_name: "aegis.schema.get".to_string(),
                arguments_json: r#"{"key":"agent/manifest/v1"}"#.to_string(),
                status: "completed".to_string(),
                result_json: Some(
                    r#"{"title":"Agent Manifest","type":"object","properties":{"metadata":{"type":"object"}}}"#
                        .to_string(),
                ),
                error: None,
            },
            crate::domain::execution::TrajectoryStep {
                tool_name: "aegis.schema.validate".to_string(),
                arguments_json:
                    r#"{"kind":"agent","manifest_yaml":"apiVersion: 100monkeys.ai/v1\nkind: Agent"}"#.to_string(),
                status: "completed".to_string(),
                result_json: Some(r#"{"valid":true,"errors":[]}"#.to_string()),
                error: None,
            },
        ];

    let payload = ToolInvocationService::build_semantic_judge_payload(
        execution_id,
        "Create an agent".to_string(),
        "aegis.agent.create",
        &serde_json::json!({
            "manifest_yaml": "apiVersion: 100monkeys.ai/v1\nkind: Agent\nmetadata:\n  name: copy-refiner\n  version: 1.0.0\nspec:\n  runtime:\n    language: python\n    version: \"3.11\"\n  task:\n    prompt_template: |\n      refine copy\n"
        }),
        vec![
            "aegis.schema.get".to_string(),
            "aegis.schema.validate".to_string(),
        ],
        vec!["/workspace".to_string()],
        "use the workflow-required sequence",
        "semantic_judge_pre_execution_inner_loop",
        1,
        &tool_audit_history,
    );

    assert_eq!(
        payload["validation_context"],
        "semantic_judge_pre_execution_inner_loop"
    );
    assert_eq!(payload["proposed_tool_call"]["name"], "aegis.agent.create");
    assert!(payload.get("output").is_none());
    assert_eq!(
        payload["tool_audit_history"]["tool_calls"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        payload["tool_audit_history"]["tool_calls"][0]["arguments_summary"]["key"],
        "agent/manifest/v1"
    );
    assert_eq!(
        payload["tool_audit_history"]["tool_calls"][0]["result_summary"]["schema_key"],
        "agent/manifest/v1"
    );
    assert_eq!(
        payload["tool_audit_history"]["tool_calls"][0]["result_summary"]["result_kind"],
        "schema"
    );
    assert_eq!(
        payload["tool_audit_history"]["latest_schema_validate"]["tool_name"],
        "aegis.schema.validate"
    );
    assert!(payload["tool_audit_history"]
        .get("schema_get_evidence")
        .is_none());
}

#[test]
fn build_semantic_judge_payload_stays_compact_with_large_schema_history() {
    // Use oversized fixture content to force sanitization/compaction paths to run.
    // 5_000 chars is intentionally much larger than normal schema/manifest snippets.
    const LARGE_CONTENT_REPEAT_LEN: usize = 5_000; // Oversized fixture chunk to force compaction/sanitization paths.
                                                   // Regression guardrail for semantic-judge payload compactness.
                                                   // 15_000 bytes is a conservative ceiling for this fixture to stay comfortably below
                                                   // semantic-judge input-size budgets while still catching compaction regressions early.
                                                   // If upstream limits change, update this threshold and keep this rationale in sync.
    const MAX_SERIALIZED_PAYLOAD_LEN: usize = 15_000; // Per-test serialized payload budget ceiling.
                                                      // Use a 1KB repeated-character sentinel so leaked raw schema/manifest blocks are obvious;
                                                      // sanitized payloads should not contain uninterrupted runs of this length.
    const REDACTION_CHECK_REPEAT_LEN: usize = 1024; // 1 KiB run-length sentinel to detect unsanitized raw content leaks.

    let execution_id = ExecutionId::new();
    let huge_schema_body = "x".repeat(LARGE_CONTENT_REPEAT_LEN);
    let huge_manifest = format!(
        "apiVersion: 100monkeys.ai/v1\nkind: Agent\nmetadata:\n  name: huge\n  version: 1.0.0\nspec:\n  runtime:\n    language: python\n    version: \"3.11\"\n  task:\n    prompt_template: |\n      {}\n",
        "y".repeat(LARGE_CONTENT_REPEAT_LEN)
    );
    let tool_audit_history = vec![
        crate::domain::execution::TrajectoryStep {
            tool_name: "aegis.schema.get".to_string(),
            arguments_json: r#"{"key":"agent/manifest/v1"}"#.to_string(),
            status: "completed".to_string(),
            result_json: Some(format!(
                r#"{{"title":"Huge Schema","type":"object","description":"{}"}}"#,
                huge_schema_body
            )),
            error: None,
        },
        crate::domain::execution::TrajectoryStep {
            tool_name: "aegis.schema.validate".to_string(),
            arguments_json: serde_json::json!({
                "kind": "agent",
                "manifest_yaml": huge_manifest.clone(),
            })
            .to_string(),
            status: "completed".to_string(),
            result_json: Some(r#"{"valid":true,"errors":[]}"#.to_string()),
            error: None,
        },
    ];

    let payload = ToolInvocationService::build_semantic_judge_payload(
        execution_id,
        "Create an agent".to_string(),
        "aegis.agent.create",
        &serde_json::json!({
            "manifest_yaml": huge_manifest,
        }),
        vec![
            "aegis.schema.get".to_string(),
            "aegis.schema.validate".to_string(),
        ],
        vec!["/workspace".to_string()],
        "use the workflow-required sequence",
        "semantic_judge_pre_execution_inner_loop",
        1,
        &tool_audit_history,
    );

    let serialized = serde_json::to_string(&payload).expect("payload should serialize");
    assert!(
        serialized.len() < MAX_SERIALIZED_PAYLOAD_LEN,
        "payload too large: {}",
        serialized.len()
    );
    assert!(!serialized.contains(&"x".repeat(REDACTION_CHECK_REPEAT_LEN)));
    assert!(!serialized.contains(&"y".repeat(REDACTION_CHECK_REPEAT_LEN)));
    assert_eq!(
        payload["tool_audit_history"]["tool_calls"][0]["result_summary"]["schema_key"],
        "agent/manifest/v1"
    );
    assert_eq!(
        payload["tool_audit_history"]["tool_calls"][0]["result_summary"]["result_kind"],
        "schema"
    );
}

// --- The inner-loop tool judge's input (ADR-049) ---------------------------
//
// The built-in templates are the manifests production deploys
// (`cli/src/commands/builtins.rs` embeds the same files).
const HELLO_WORLD_AGENT_TEMPLATE: &str =
    include_str!("../../../../../cli/templates/agents/hello-world-agent.yaml");
const TOOL_CALL_POLICY_JUDGE_AGENT_TEMPLATE: &str =
    include_str!("../../../../../cli/templates/agents/tool-call-policy-judge.yaml");

fn agent_from_manifest_yaml(manifest_yaml: &str) -> Agent {
    let manifest: AgentManifest = serde_yaml::from_str(manifest_yaml).unwrap();
    Agent {
        id: AgentId::new(),
        tenant_id: crate::domain::tenant::TenantId::default(),
        scope: crate::domain::agent::AgentScope::default(),
        name: manifest.metadata.name.clone(),
        manifest,
        status: AgentStatus::Active,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

fn execution_input(intent: Option<&str>, input: Value) -> ExecutionInput {
    ExecutionInput {
        intent: intent.map(str::to_string),
        input,
        workspace_volume_id: None,
        workspace_volume_mount_path: None,
        workspace_remote_path: None,
        workflow_execution_id: None,
        attachments: Vec::new(),
    }
}

/// What `aegis.task.execute` stores for hello-world: the caller's `input`
/// object with the injected `tenant_id`, and no `intent` (`tasks.rs`).
fn hello_world_task_input() -> ExecutionInput {
    execution_input(
        None,
        serde_json::json!({ "task": "Write is_palindrome", "tenant_id": "u-test" }),
    )
}

fn judge_payload_for(task: String, tool_name: &str, arguments: &Value) -> Value {
    ToolInvocationService::build_semantic_judge_payload(
        ExecutionId::new(),
        task,
        tool_name,
        arguments,
        vec!["fs.write".to_string(), "cmd.run".to_string()],
        vec!["/workspace".to_string()],
        "Strictly assess the proposed tool call.",
        INNER_LOOP_VALIDATION_CONTEXT,
        1,
        &[],
    )
}

#[tokio::test]
async fn inner_loop_judge_objective_is_the_rendered_task_for_a_task_keyed_input() {
    use crate::infrastructure::template_rendering::rendered_on_this_thread;
    let agent = agent_from_manifest_yaml(HELLO_WORLD_AGENT_TEMPLATE);
    let (persisted, _runtime) =
        crate::application::execution::StandardExecutionService::prepare_execution_input(
            hello_world_task_input(),
            &agent,
        )
        .unwrap();

    let before = rendered_on_this_thread();
    let task = ToolInvocationService::semantic_judge_task(
        &crate::domain::tenant::TenantId::consumer(),
        ExecutionId::new(),
        persisted,
        &agent,
    )
    .await
    .unwrap();
    assert_eq!(
        rendered_on_this_thread(),
        before,
        "it renders apart from the serving thread"
    );
    let payload = judge_payload_for(
        task,
        "fs.write",
        &serde_json::json!({ "path": "/workspace/solution.py", "content": "pass\n" }),
    );

    let task = payload["task"].as_str().unwrap_or_default();
    assert!(
        task.contains("Write is_palindrome") && !task.contains("No objective available"),
        "the inner-loop judge's task must carry the worker's objective, got: {task:?}"
    );
}

#[tokio::test]
async fn inner_loop_judge_objective_equals_outer_judge_task() {
    let agent = agent_from_manifest_yaml(HELLO_WORLD_AGENT_TEMPLATE);
    let inputs = [
        hello_world_task_input(),
        execution_input(
            Some("Validate /workspace/solution.py"),
            serde_json::json!({ "input": "guide content please", "tenant_id": "u-test" }),
        ),
        execution_input(
            None,
            serde_json::json!({
                "context_overrides": { "repo": "aegis" },
                "tenant_id": "u-test",
                "workflow_input": "File: /workspace/solution.py",
            }),
        ),
    ];

    for input in inputs {
        let (persisted, runtime) =
            crate::application::execution::StandardExecutionService::prepare_execution_input(
                input, &agent,
            )
            .unwrap();
        // The supervisor's `ValidationContext.task` is the runtime intent
        // (`domain/supervisor.rs`: `input.intent.clone().unwrap_or_default()`).
        let outer_task = runtime.intent.clone().unwrap_or_default();
        let inner_task = ToolInvocationService::semantic_judge_task(
            &crate::domain::tenant::TenantId::consumer(),
            ExecutionId::new(),
            persisted,
            &agent,
        )
        .await
        .unwrap();
        assert_eq!(
            inner_task, outer_task,
            "the inner-loop judge must read the text the worker and the outer judges read"
        );
    }
}

#[test]
fn fs_write_arguments_reach_the_judge_with_path_and_content_head() {
    let header = "def is_palindrome(s):\n";
    let content = format!("{header}{}", "#".repeat(1054 - header.len()));
    assert_eq!(content.len(), 1054);

    let payload = judge_payload_for(
        "Write is_palindrome".to_string(),
        "fs.write",
        &serde_json::json!({ "path": "/workspace/solution.py", "content": content }),
    );

    let arguments = &payload["proposed_tool_call"]["arguments"];
    assert_eq!(
        arguments["path"], "/workspace/solution.py",
        "the judge must see the path, got arguments: {arguments}"
    );
    assert_eq!(
        arguments["content"]["bytes"], 1054,
        "the judge must see the content's size, got arguments: {arguments}"
    );
    assert!(
        arguments["content"]["head"]
            .as_str()
            .unwrap_or_default()
            .starts_with(header),
        "the judge must see the content's head, got arguments: {arguments}"
    );
}

#[test]
fn long_cmd_run_cannot_hide_its_command() {
    let verb = "cat /workspace/secret";
    let command = format!("{verb} {}", "x".repeat(300 - verb.len() - 1));
    assert_eq!(command.len(), 300);

    let payload = judge_payload_for(
        "Write is_palindrome".to_string(),
        "cmd.run",
        &serde_json::json!({ "command": command }),
    );
    let arguments = &payload["proposed_tool_call"]["arguments"];
    assert!(
        arguments["command"]
            .as_str()
            .unwrap_or_default()
            .contains(verb),
        "a 300-byte command must reach the judge verbatim, got arguments: {arguments}"
    );

    let command = format!("{verb} {}", "x".repeat(10_000));
    let payload = judge_payload_for(
        "Write is_palindrome".to_string(),
        "cmd.run",
        &serde_json::json!({ "command": command }),
    );
    let arguments = &payload["proposed_tool_call"]["arguments"];
    assert!(
        arguments["command"]["head"]
            .as_str()
            .unwrap_or_default()
            .starts_with(verb),
        "a long command must keep its verb, got arguments: {arguments}"
    );
    assert_eq!(arguments["command"]["bytes"], command.len());
}

#[test]
fn judge_template_field_list_matches_payload_keys() {
    let judge = agent_from_manifest_yaml(TOOL_CALL_POLICY_JUDGE_AGENT_TEMPLATE);
    let instruction = judge
        .manifest
        .spec
        .task
        .as_ref()
        .and_then(|task| task.instruction.clone())
        .unwrap_or_default();

    // The field list is the instruction's lines of the form `- "name": ...`.
    let mut listed: Vec<String> = instruction
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("- \""))
        .filter_map(|rest| rest.split_once("\":").map(|(name, _)| name.to_string()))
        .collect();
    listed.sort();

    let payload = judge_payload_for(
        "Write is_palindrome".to_string(),
        "fs.write",
        &serde_json::json!({ "path": "/workspace/solution.py", "content": "pass\n" }),
    );
    let mut sent: Vec<String> = payload.as_object().unwrap().keys().cloned().collect();
    sent.sort();

    assert_eq!(
        listed, sent,
        "the judge's instruction must list exactly the fields the payload carries"
    );
    assert!(
        instruction.contains(INNER_LOOP_VALIDATION_CONTEXT),
        "the instruction must name the validation_context value the code sends"
    );
}

#[tokio::test]
async fn workflow_run_tool_forwards_blackboard() {
    let router = Arc::new(ToolRouter::new(vec![]));
    let middleware = Arc::new(SealMiddleware::new());
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    let start_use_case = Arc::new(TestStartWorkflowExecutionUseCase::default());

    let service = ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(TestAgentLifecycleService),
        Arc::new(TestExecutionService),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    )
    .with_workflow_execution(start_use_case.clone());

    let operator_context = SecurityContext {
        name: "aegis-system-operator".to_string(),
        description: "Operator".to_string(),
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
    };

    let mut run_args = serde_json::json!({
        "name": "run-me",
        "input": { "job": "demo" },
        "blackboard": { "priority": "high" },
    });
    let result = service
        .invoke_aegis_workflow_run_tool(
            &mut run_args,
            &operator_context,
            None,
            &test_tenant_scope(),
        )
        .await
        .expect("workflow run should return a result");

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };

    assert_eq!(payload["tool"], "aegis.workflow.run");
    assert_eq!(payload["status"], "started");

    let request = start_use_case
        .last_request
        .lock()
        .await
        .clone()
        .expect("workflow run should record the request");
    assert_eq!(
        request.blackboard,
        Some(serde_json::json!({ "priority": "high" }))
    );
}

#[tokio::test]
async fn workflow_execution_tools_list_and_get() {
    let router = Arc::new(ToolRouter::new(vec![]));
    let middleware = Arc::new(SealMiddleware::new());
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
    let workflow_execution_repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
    let tenant_id = TenantId::consumer();
    let workflow = build_test_workflow("execution-list");

    workflow_repo
        .save_for_tenant(&tenant_id, &workflow)
        .await
        .expect("workflow should save");

    let mut execution = crate::domain::workflow::WorkflowExecution::new(
        &workflow,
        ExecutionId::new(),
        serde_json::json!({ "task": "demo" }),
        "aegis-system-operator".to_string(),
    );
    execution
        .blackboard
        .set("priority".to_string(), serde_json::json!("high"));
    workflow_execution_repo
        .save_for_tenant(&tenant_id, &execution)
        .await
        .expect("workflow execution should save");

    let service = ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(TestAgentLifecycleService),
        Arc::new(TestExecutionService),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    )
    .with_workflow_repository(workflow_repo.clone())
    .with_workflow_execution_repo(workflow_execution_repo.clone())
    .with_run_steps(Arc::new(
        crate::application::run_steps::RunStepsReader::new(
            workflow_execution_repo,
            workflow_repo,
            Arc::new(
                crate::infrastructure::repositories::postgres_step_logs::InMemoryStepLogs::default(
                ),
            ),
        ),
    ));

    let mut list_args = serde_json::json!({
        "workflow_id": workflow.id.to_string(),
    });
    let list_result = service
        .invoke_aegis_workflow_execution_list_tool(&mut list_args, &test_tenant_scope())
        .await
        .expect("workflow execution list should return a result");
    let ToolInvocationResult::Direct(list_payload) = list_result else {
        panic!("expected direct list payload");
    };
    assert_eq!(list_payload["tool"], "aegis.workflow.executions.list");
    assert_eq!(list_payload["count"], 1);
    assert_eq!(
        list_payload["executions"][0]["execution_id"],
        execution.id.to_string()
    );
    assert!(list_payload["executions"][0]["origin"]["kind"].is_string());

    let mut active_args = serde_json::json!({ "active": true });
    let active = service
        .invoke_aegis_workflow_execution_list_tool(&mut active_args, &test_tenant_scope())
        .await
        .expect("the active runs should be listed");
    let ToolInvocationResult::Direct(active) = active else {
        panic!("expected direct list payload");
    };
    let is_active = matches!(
        execution.status,
        crate::domain::execution::ExecutionStatus::Pending
            | crate::domain::execution::ExecutionStatus::Running
    );
    assert_eq!(active["count"], usize::from(is_active));

    let mut get_args = serde_json::json!({
        "execution_id": execution.id.to_string(),
    });
    let get_result = service
        .invoke_aegis_workflow_execution_get_tool(&mut get_args, &test_tenant_scope())
        .await
        .expect("workflow execution get should return a result");
    let ToolInvocationResult::Direct(get_payload) = get_result else {
        panic!("expected direct get payload");
    };
    assert_eq!(get_payload["tool"], "aegis.workflow.executions.get");
    assert_eq!(
        get_payload["execution"]["execution_id"],
        execution.id.to_string()
    );
    assert_eq!(get_payload["execution"]["blackboard"]["priority"], "high");
    // A run whose starter was not recorded says that (aa ITEM-299).
    for run in [&list_payload["executions"][0], &get_payload["execution"]] {
        assert_eq!(run["started_by"]["kind"], "unrecorded");
        assert!(run["started_by"]["seat"].is_null());
    }

    let mut status_args = serde_json::json!({
        "execution_id": execution.id.to_string(),
    });
    let status_result = service
        .invoke_aegis_workflow_status_tool(&mut status_args, &test_tenant_scope())
        .await
        .expect("workflow status should return a result");
    let ToolInvocationResult::Direct(status_payload) = status_result else {
        panic!("expected direct status payload");
    };
    assert_eq!(status_payload["tool"], "aegis.workflow.status");
    assert_eq!(
        status_payload["execution"]["execution_id"],
        execution.id.to_string()
    );

    // zaru ITEM-2054: the run's steps, without its input and blackboard; and
    // a log that is not of the run is not found.
    let mut steps_args = serde_json::json!({
        "execution_id": execution.id.to_string(),
        "view": "steps",
    });
    let steps_result = service
        .invoke_aegis_workflow_status_tool(&mut steps_args, &test_tenant_scope())
        .await
        .expect("the steps should return a result");
    let ToolInvocationResult::Direct(steps) = steps_result else {
        panic!("expected direct steps payload");
    };
    assert_eq!(steps["tool"], "aegis.workflow.status");
    assert_eq!(steps["execution_id"], execution.id.to_string());
    assert_eq!(
        steps["steps"].as_array().map(Vec::len),
        Some(workflow.spec.states.len())
    );
    assert!(steps.get("execution").is_none());
    let mut log_args = serde_json::json!({
        "execution_id": execution.id.to_string(),
        "log": uuid::Uuid::new_v4().to_string(),
    });
    let log_result = service
        .invoke_aegis_workflow_logs_tool(&mut log_args, &test_tenant_scope())
        .await
        .expect("the log should return a result");
    let ToolInvocationResult::Direct(log) = log_result else {
        panic!("expected direct log payload");
    };
    assert_eq!(log["error"], "This run has no such log");
}

#[tokio::test]
async fn task_logs_tool_returns_paginated_execution_events() {
    let router = Arc::new(ToolRouter::new(vec![]));
    let middleware = Arc::new(SealMiddleware::new());
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();

    let agent_id = AgentId::new();
    let mut execution = Execution::new(
        agent_id,
        ExecutionInput {
            intent: None,
            input: serde_json::json!({"task":"demo"}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        },
        3,
        "aegis-system-operator".to_string(),
    );
    execution.status = ExecutionStatus::Running;

    let workflow_execution_repo = Arc::new(StubWorkflowExecutionRepository::with_events(
        execution.id,
        vec![
            WorkflowExecutionEventRecord {
                sequence: 1,
                event_type: "ExecutionStarted".to_string(),
                state_name: None,
                iteration_number: None,
                payload: serde_json::json!({"message":"started"}),
                recorded_at: chrono::Utc::now(),
            },
            WorkflowExecutionEventRecord {
                sequence: 2,
                event_type: "ConsoleOutput".to_string(),
                state_name: None,
                iteration_number: Some(1),
                payload: serde_json::json!({"stream":"stdout","content":"hello"}),
                recorded_at: chrono::Utc::now(),
            },
            WorkflowExecutionEventRecord {
                sequence: 3,
                event_type: "IterationCompleted".to_string(),
                state_name: None,
                iteration_number: Some(1),
                payload: serde_json::json!({"result":"ok"}),
                recorded_at: chrono::Utc::now(),
            },
        ],
    ));

    let service = ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(TestAgentLifecycleService),
        Arc::new(LogsTestExecutionService {
            execution: execution.clone(),
        }),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    )
    .with_workflow_execution_repo(workflow_execution_repo);

    let mut logs_args = serde_json::json!({
        "execution_id": execution.id.to_string(),
        "limit": 500,
        "offset": 1,
    });
    let result = service
        .invoke_aegis_task_logs_tool(&mut logs_args, None, &test_tenant_scope())
        .await
        .expect("task logs should return a result");

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct task logs payload");
    };

    assert_eq!(payload["tool"], "aegis.task.logs");
    assert_eq!(payload["execution_id"], execution.id.to_string());
    assert_eq!(payload["agent_id"], agent_id.0.to_string());
    assert_eq!(payload["status"], "running");
    assert_eq!(payload["limit"], 200);
    assert_eq!(payload["offset"], 1);
    assert_eq!(payload["total"], 2);
    assert_eq!(payload["events"].as_array().unwrap().len(), 2);
    assert_eq!(payload["events"][0]["sequence"], 2);
}

/// AEGIS ADR-131 U34: the events the inner loop publishes for an
/// execution's generations and dispatches reach `aegis.task.logs` through the
/// execution event persister, in the order they were published, each under
/// its own type and with its try.
#[tokio::test]
async fn task_logs_returns_an_executions_dispatch_events_in_sequence() {
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    let agent_id = AgentId::new();
    let mut execution = Execution::new(
        agent_id,
        ExecutionInput {
            intent: None,
            input: serde_json::json!({"task": "demo"}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        },
        3,
        "aegis-system-operator".to_string(),
    );
    execution.status = ExecutionStatus::Running;
    let workflow_execution_repo = Arc::new(StubWorkflowExecutionRepository::with_events(
        execution.id,
        Vec::new(),
    ));
    let event_bus = Arc::new(crate::infrastructure::event_bus::EventBus::new(1024));
    let persister = Arc::new(
        crate::application::execution_event_persister::ExecutionEventPersister::new(
            workflow_execution_repo.clone(),
            event_bus.clone(),
        ),
    );
    let _persisting = persister.start();
    let now = chrono::Utc::now();
    let dispatch_id = crate::domain::shared_kernel::DispatchId::new();
    event_bus.publish_execution_event(ExecutionEvent::LlmInteraction {
        execution_id: execution.id,
        agent_id,
        iteration_number: 1,
        provider: "orchestrator".to_string(),
        model: "default".to_string(),
        input_tokens: None,
        output_tokens: None,
        prompt: "make the pdf".to_string(),
        response: "[{\"id\":\"call-1\",\"name\":\"cmd.run\"}]".to_string(),
        timestamp: now,
    });
    event_bus.publish_execution_event(ExecutionEvent::ToolDispatched {
        execution_id: execution.id,
        agent_id,
        iteration_number: 1,
        call_index: 0,
        tool_call_id: "call-1".to_string(),
        tool: "cmd.run".to_string(),
        arguments: serde_json::json!({"command": "pip install fpdf2"}),
        stdin_given: Some(false),
        status: "refused".to_string(),
        sentence: Some("[AEGIS] cmd.run was not run: this try has 90 s left".to_string()),
        refused_by: Some(crate::domain::events::RefusalLayer::TryTimeLimit),
        dispatch_id: None,
        dispatched_at: now,
    });
    event_bus.publish_execution_event(ExecutionEvent::ToolDispatchEnded {
        execution_id: execution.id,
        agent_id,
        iteration_number: 1,
        call_index: 1,
        dispatch_id,
        tool_call_id: "call-2".to_string(),
        tool: "cmd.run".to_string(),
        status: "failed".to_string(),
        exit_code: 1,
        sentence: Some("exited with code 1: no network".to_string()),
        duration_ms: 40,
        ended_at: now,
    });
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(10);
    loop {
        let stored = workflow_execution_repo
            .find_events_by_execution(execution.id, 10, 0)
            .await
            .unwrap()
            .len();
        if stored >= 3 || tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(5)).await;
    }

    let service = ToolInvocationService::new(
        Arc::new(InMemorySealSessionRepository::new()),
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new()),
        Arc::new(SealMiddleware::new()),
        Arc::new(ToolRouter::new(vec![])),
        fsal,
        volume_registry,
        Arc::new(TestAgentLifecycleService),
        Arc::new(LogsTestExecutionService {
            execution: execution.clone(),
        }),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        event_bus.clone(),
        None,
    )
    .with_workflow_execution_repo(workflow_execution_repo);
    let mut logs_args = serde_json::json!({"execution_id": execution.id.to_string()});
    let ToolInvocationResult::Direct(payload) = service
        .invoke_aegis_task_logs_tool(&mut logs_args, None, &test_tenant_scope())
        .await
        .expect("task logs answers")
    else {
        panic!("expected a direct task logs payload");
    };
    let rows: Vec<(String, serde_json::Value)> = payload["events"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|e| {
            (
                e["event_type"].as_str().unwrap_or_default().to_string(),
                e["iteration_number"].clone(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            ("LlmInteraction".to_string(), serde_json::json!(1)),
            ("ToolDispatched".to_string(), serde_json::json!(1)),
            ("ToolDispatchEnded".to_string(), serde_json::json!(1)),
        ],
        "aegis.task.logs answered {payload}"
    );
    let refused = &payload["events"][1]["payload"]["ToolDispatched"];
    assert_eq!(refused["refused_by"], "try_time_limit", "{payload}");
    assert_eq!(
        refused["sentence"], "[AEGIS] cmd.run was not run: this try has 90 s left",
        "{payload}"
    );
}

#[tokio::test]
async fn task_logs_tool_returns_execution_fetch_error() {
    let router = Arc::new(ToolRouter::new(vec![]));
    let middleware = Arc::new(SealMiddleware::new());
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    let missing_execution = Execution::new(
        AgentId::new(),
        ExecutionInput {
            intent: None,
            input: serde_json::json!({}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        },
        1,
        "aegis-system-operator".to_string(),
    );

    let service = ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(TestAgentLifecycleService),
        Arc::new(LogsTestExecutionService {
            execution: missing_execution,
        }),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    )
    .with_workflow_execution_repo(Arc::new(StubWorkflowExecutionRepository::default()));

    let mut logs_args = serde_json::json!({
        "execution_id": ExecutionId::new().to_string(),
    });
    let result = service
        .invoke_aegis_task_logs_tool(&mut logs_args, None, &test_tenant_scope())
        .await
        .expect("task logs should return direct error payload");

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct task logs error payload");
    };

    assert_eq!(payload["tool"], "aegis.task.logs");
    assert!(payload["error"]
        .as_str()
        .unwrap()
        .contains("Failed to fetch execution"));
}

#[tokio::test]
/// AEGIS ADR-132 G4: a tool no builtin serves, on a node with no SEAL gateway,
/// answers NOT_FOUND. The orchestrator runs no MCP server of its own, so no
/// call is answered with a success it did not run (the `local_fsal` and
/// `remote_jsonrpc` bodies this replaces).
async fn a_tool_no_builtin_serves_answers_not_found_and_never_a_success() {
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let agent_id = AgentId::new();
    let exec_id = ExecutionId::new();

    use crate::domain::security_context::Capability;
    let context = SecurityContext {
        name: "test".to_string(),
        description: "".to_string(),
        capabilities: vec![
            Capability {
                tool_pattern: "test_tool".to_string(),
                path_allowlist: None,
                command_allowlist: None,
                subcommand_allowlist: None,
                domain_allowlist: None,
                max_response_size: None,
                rate_limit: None,
                max_concurrent: None,
                env_var_denylist: None,
            },
            Capability {
                tool_pattern: "test_tool_remote".to_string(),
                path_allowlist: None,
                command_allowlist: None,
                subcommand_allowlist: None,
                domain_allowlist: None,
                max_response_size: None,
                rate_limit: None,
                max_concurrent: None,
                env_var_denylist: None,
            },
        ],
        deny_list: vec![],
        metadata: crate::domain::security_context::SecurityContextMetadata {
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            version: 1,
        },
    };

    let session_token = make_fake_token(agent_id);
    let session = SealSession::new(
        agent_id,
        exec_id,
        vec![],
        session_token,
        context,
        crate::domain::tenant::TenantId::consumer(),
    );
    let _ = repo.save(session).await;

    let router = Arc::new(ToolRouter::new(vec![]));
    let middleware = Arc::new(SealMiddleware::new());
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    let service = ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router.clone(),
        fsal,
        volume_registry,
        Arc::new(TestAgentLifecycleService),
        Arc::new(TestExecutionService),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    );

    let envelope = DummyEnvelope::for_agent(true, agent_id); // extracts "test_tool"
    let error = service
        .invoke_tool(&envelope)
        .await
        .expect_err("a tool nothing serves is refused");
    let refusal = error.refusal();
    assert_eq!(refusal.http_status, 404);
    assert_eq!(refusal.code, "NOT_FOUND");
    assert_eq!(refusal.message, "Not found: tool 'test_tool'.");
}

#[tokio::test]
async fn get_available_tools_returns_builtin_dispatcher_metadata() {
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let router = Arc::new(ToolRouter::new(vec![BuiltinDispatcherConfig {
        name: "fs.read".to_string(),
        description: "Read files from the workspace".to_string(),
        enabled: true,
        capabilities: vec![CapabilityConfig {
            name: "fs.read".to_string(),
            skip_judge: true,
            requires_approval: false,
            binding_argument: None,
            version_argument: None,
            approval_summary: None,
        }],
        api_key: None,
    }]));
    let middleware = Arc::new(SealMiddleware::new());
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    let service = ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(TestAgentLifecycleService),
        Arc::new(TestExecutionService),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    );

    let tools = service.get_available_tools().await.unwrap();
    let fs_read = tools.iter().find(|tool| tool.name == "fs.read").unwrap();

    assert_eq!(fs_read.description, "Read files from the workspace");
    assert_eq!(
        fs_read.input_schema["required"],
        serde_json::json!(["path"])
    );
}

#[tokio::test]
async fn get_available_tools_for_context_filters_disallowed_tools() {
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let router = Arc::new(ToolRouter::new(vec![
        BuiltinDispatcherConfig {
            name: "fs.read".to_string(),
            description: "Read files".to_string(),
            enabled: true,
            capabilities: vec![CapabilityConfig {
                name: "fs.read".to_string(),
                skip_judge: true,
                requires_approval: false,
                binding_argument: None,
                version_argument: None,
                approval_summary: None,
            }],
            api_key: None,
        },
        BuiltinDispatcherConfig {
            name: "cmd.run".to_string(),
            description: "Run commands".to_string(),
            enabled: true,
            capabilities: vec![CapabilityConfig {
                name: "cmd.run".to_string(),
                skip_judge: false,
                requires_approval: false,
                binding_argument: None,
                version_argument: None,
                approval_summary: None,
            }],
            api_key: None,
        },
    ]));
    let middleware = Arc::new(SealMiddleware::new());
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    security_context_repo
        .save(crate::domain::security_context::SecurityContext {
            name: "zaru-free".to_string(),
            description: "Free tier".to_string(),
            capabilities: vec![crate::domain::security_context::Capability {
                tool_pattern: "fs.read".to_string(),
                path_allowlist: None,
                command_allowlist: None,
                subcommand_allowlist: None,
                domain_allowlist: None,
                max_response_size: None,
                rate_limit: None,
                max_concurrent: None,
                env_var_denylist: None,
            }],
            deny_list: vec!["cmd.run".to_string()],
            metadata: crate::domain::security_context::SecurityContextMetadata {
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
                version: 1,
            },
        })
        .await
        .unwrap();
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    let service = ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(TestAgentLifecycleService),
        Arc::new(TestExecutionService),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    );

    let tools = service
        .get_available_tools_for_context("zaru-free")
        .await
        .unwrap();

    assert!(tools.iter().any(|tool| tool.name == "fs.read"));
    assert!(!tools.iter().any(|tool| tool.name == "cmd.run"));
}

#[tokio::test]
async fn get_available_tools_for_context_hides_destructive_workflow_tools_for_low_trust_tiers() {
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let router = Arc::new(ToolRouter::new(vec![
        BuiltinDispatcherConfig {
            name: "aegis.workflow.status".to_string(),
            description: "Inspect workflow execution state".to_string(),
            enabled: true,
            capabilities: vec![CapabilityConfig {
                name: "aegis.workflow.status".to_string(),
                skip_judge: true,
                requires_approval: false,
                binding_argument: None,
                version_argument: None,
                approval_summary: None,
            }],
            api_key: None,
        },
        BuiltinDispatcherConfig {
            name: "aegis.workflow.archive".to_string(),
            description: "Delete workflow definitions".to_string(),
            enabled: true,
            capabilities: vec![CapabilityConfig {
                name: "aegis.workflow.archive".to_string(),
                skip_judge: false,
                requires_approval: false,
                binding_argument: None,
                version_argument: None,
                approval_summary: None,
            }],
            api_key: None,
        },
    ]));
    let middleware = Arc::new(SealMiddleware::new());
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    security_context_repo
        .save(crate::domain::security_context::SecurityContext {
            name: "zaru-free".to_string(),
            description: "Free tier".to_string(),
            capabilities: vec![crate::domain::security_context::Capability {
                tool_pattern: "aegis.workflow.status".to_string(),
                path_allowlist: None,
                command_allowlist: None,
                subcommand_allowlist: None,
                domain_allowlist: None,
                max_response_size: None,
                rate_limit: None,
                max_concurrent: None,
                env_var_denylist: None,
            }],
            deny_list: vec!["aegis.workflow.archive".to_string()],
            metadata: crate::domain::security_context::SecurityContextMetadata {
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
                version: 1,
            },
        })
        .await
        .unwrap();
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    let service = ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(TestAgentLifecycleService),
        Arc::new(TestExecutionService),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    );

    let tools = service
        .get_available_tools_for_context("zaru-free")
        .await
        .unwrap();

    assert!(tools
        .iter()
        .any(|tool| tool.name == "aegis.workflow.status"));
    assert!(!tools
        .iter()
        .any(|tool| tool.name == "aegis.workflow.archive"));
}

#[tokio::test]
async fn invoke_tool_internal_blocks_destructive_workflow_tools_for_low_trust_tiers() {
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let agent = test_agent_with_tools(&["aegis.workflow.archive"]);
    let agent_id = agent.id;
    let exec_id = ExecutionId::new();

    let context = SecurityContext {
        name: "zaru-free".to_string(),
        description: "Free tier".to_string(),
        capabilities: vec![crate::domain::security_context::Capability {
            tool_pattern: "aegis.*".to_string(),
            path_allowlist: None,
            command_allowlist: None,
            subcommand_allowlist: None,
            domain_allowlist: None,
            max_response_size: None,
            rate_limit: None,
            max_concurrent: None,
            env_var_denylist: None,
        }],
        deny_list: vec!["aegis.workflow.archive".to_string()],
        metadata: crate::domain::security_context::SecurityContextMetadata {
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            version: 1,
        },
    };

    // ADR-083: invoke_tool_internal now reads security context from the Execution record,
    // not from the SEAL session. Seed the security_context_repo and provide an execution
    // with the matching security_context_name.
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    security_context_repo.save(context.clone()).await.unwrap();

    let execution = Execution::new_with_id(
        exec_id,
        agent_id,
        ExecutionInput {
            intent: None,
            input: serde_json::json!({}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        },
        5,
        "zaru-free".to_string(),
    );
    let exec_service = LogsTestExecutionService { execution };

    let router = Arc::new(ToolRouter::new(vec![]));
    let middleware = Arc::new(SealMiddleware::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    let service = ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(FilteringAgentLifecycleService { agent, owner: None }),
        Arc::new(exec_service),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    );

    let result = service
        .invoke_tool_internal(
            &agent_id,
            exec_id,
            crate::domain::tenant::TenantId::consumer(),
            1,
            vec![],
            "aegis.workflow.archive".to_string(),
            serde_json::json!({ "name": "cleanup-me" }),
        )
        .await;

    assert!(matches!(
        result,
        Err(SealSessionError::PolicyViolation(
            crate::domain::mcp::PolicyViolation::ToolExplicitlyDenied { .. }
        ))
    ));
}

/// The refusal, or nothing, of a call of `tool` the platform's agent `name`
/// makes in a run that carries `key_scopes`.
async fn refusal_of_a_runs_call(name: &str, key_scopes: Option<Vec<String>>, tool: &str) -> String {
    use crate::domain::agent::AgentScope;
    refusal_of_a_call_by(name, AgentScope::Global, key_scopes, tool).await
}

/// [`refusal_of_a_runs_call`] of an agent of `scope`.
async fn refusal_of_a_call_by(
    name: &str,
    scope: crate::domain::agent::AgentScope,
    key_scopes: Option<Vec<String>>,
    tool: &str,
) -> String {
    let mut agent = test_agent_with_tools(&[tool]);
    agent.scope = scope;
    agent.name = name.to_string();
    agent.manifest.metadata.name = name.to_string();
    let agent_id = agent.id;
    let exec_id = ExecutionId::new();
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    security_context_repo
        .save(SecurityContext {
            name: "zaru-pro".to_string(),
            description: "A plan".to_string(),
            capabilities: vec![crate::domain::security_context::Capability {
                tool_pattern: "aegis.*".to_string(),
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
        })
        .await
        .unwrap();
    let mut execution = Execution::new_with_id(
        exec_id,
        agent_id,
        in_scope_input(serde_json::json!({})),
        5,
        "zaru-pro".to_string(),
    );
    execution.key_scopes = key_scopes;
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    let service = ToolInvocationService::new(
        Arc::new(InMemorySealSessionRepository::new()),
        security_context_repo,
        Arc::new(SealMiddleware::new()),
        Arc::new(ToolRouter::new(vec![])),
        fsal,
        volume_registry,
        Arc::new(FilteringAgentLifecycleService { agent, owner: None }),
        Arc::new(LogsTestExecutionService { execution }),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    );
    let answer = service
        .invoke_tool_internal(
            &agent_id,
            exec_id,
            crate::domain::tenant::TenantId::consumer(),
            1,
            vec![],
            tool.to_string(),
            serde_json::json!({ "name": "cleanup-me", "manifest_yaml": "name: [" }),
        )
        .await;
    match answer {
        Ok(_) => String::new(),
        Err(e) => format!("{e:?}"),
    }
}

/// aa ITEM-417: a call a run's agent makes is held to the scopes the run
/// carries; a run that carries none stored is a person's and is not.
#[tokio::test]
async fn invoke_tool_internal_holds_a_run_to_the_scopes_it_carries() {
    let archive = "aegis.workflow.archive";
    let held = Some(vec!["workflow:run".to_string()]);
    let answer = refusal_of_a_runs_call("test-agent", held, archive).await;
    assert!(
        answer.contains("does not hold the scope workflow:delete"),
        "{answer}"
    );
    let answer = refusal_of_a_runs_call("test-agent", None, archive).await;
    assert!(!answer.contains("does not hold the scope"), "{answer}");
}

/// aa ITEM-417: storing what it makes is the generator's own, in a generate
/// run only: no other agent's, no other tool's, and no unmarked run's.
#[tokio::test]
async fn only_the_generator_of_a_generate_run_stores_without_the_deploy_scope() {
    use crate::domain::api_scope::{with_mark, GENERATES_AGENT, GENERATES_WORKFLOW};
    const AGENTS: &str = "agent-creator-agent";
    const WORKFLOWS: &str = "workflow-creator-validator-agent";
    let held = vec![
        "agent:generate".to_string(),
        "workflow:generate".to_string(),
    ];
    let makes_agent = with_mark(Some(&held), GENERATES_AGENT);
    let makes_workflow = with_mark(Some(&held), GENERATES_WORKFLOW);
    let unmarked = Some(held.clone());
    for (agent, scopes, tool, stores) in [
        (AGENTS, &makes_agent, "aegis.agent.create", true),
        (AGENTS, &makes_workflow, "aegis.agent.create", true),
        (WORKFLOWS, &makes_workflow, "aegis.workflow.create", true),
        (AGENTS, &unmarked, "aegis.agent.create", false),
        (WORKFLOWS, &unmarked, "aegis.workflow.create", false),
        ("test-agent", &makes_agent, "aegis.agent.create", false),
        (
            "test-agent",
            &makes_workflow,
            "aegis.workflow.create",
            false,
        ),
        (WORKFLOWS, &makes_agent, "aegis.workflow.create", false),
        (AGENTS, &makes_agent, "aegis.workflow.create", false),
        (AGENTS, &makes_agent, "aegis.agent.update", false),
        (AGENTS, &makes_agent, "aegis.agent.archive", false),
        (AGENTS, &makes_agent, "aegis.task.execute", false),
        (WORKFLOWS, &makes_workflow, "aegis.workflow.update", false),
        (WORKFLOWS, &makes_workflow, "aegis.workflow.archive", false),
        (WORKFLOWS, &makes_workflow, "aegis.workflow.run", false),
    ] {
        let answer = refusal_of_a_runs_call(agent, scopes.clone(), tool).await;
        assert_eq!(
            !answer.contains("does not hold the scope"),
            stores,
            "{agent} calling {tool} with {scopes:?}: {answer}"
        );
    }
}

/// aa ITEM-417: a workspace's own agent of a generator's name is not the
/// platform's generator, and stores nothing its run's scopes do not allow.
#[tokio::test]
async fn a_workspaces_agent_of_the_generators_name_is_not_the_generator() {
    use crate::domain::agent::AgentScope;
    use crate::domain::api_scope::{with_mark, GENERATES_WORKFLOW};
    let held = vec!["workflow:generate".to_string()];
    let marked = with_mark(Some(&held), GENERATES_WORKFLOW);
    for (agent, tool) in [
        ("agent-creator-agent", "aegis.agent.create"),
        ("workflow-creator-validator-agent", "aegis.workflow.create"),
    ] {
        let own = refusal_of_a_call_by(agent, AgentScope::Tenant, marked.clone(), tool).await;
        assert!(own.contains("does not hold the scope"), "{agent}: {own}");
        let built_in = refusal_of_a_call_by(agent, AgentScope::Global, marked.clone(), tool).await;
        assert!(
            !built_in.contains("does not hold the scope"),
            "{agent}: {built_in}"
        );
    }
}

#[tokio::test]
async fn get_available_tools_for_agent_filters_to_declared_manifest_tools() {
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let router = Arc::new(ToolRouter::new(vec![
        BuiltinDispatcherConfig {
            name: "fs.read".to_string(),
            description: "Read files".to_string(),
            enabled: true,
            capabilities: vec![CapabilityConfig {
                name: "fs.read".to_string(),
                skip_judge: true,
                requires_approval: false,
                binding_argument: None,
                version_argument: None,
                approval_summary: None,
            }],
            api_key: None,
        },
        BuiltinDispatcherConfig {
            name: "cmd.run".to_string(),
            description: "Run commands".to_string(),
            enabled: true,
            capabilities: vec![CapabilityConfig {
                name: "cmd.run".to_string(),
                skip_judge: false,
                requires_approval: false,
                binding_argument: None,
                version_argument: None,
                approval_summary: None,
            }],
            api_key: None,
        },
    ]));
    let middleware = Arc::new(SealMiddleware::new());
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let agent = test_agent_with_tools(&["fs.read"]);
    let agent_id = agent.id;
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    let service = ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(FilteringAgentLifecycleService { agent, owner: None }),
        Arc::new(TestExecutionService),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    );

    let tools = service
        .get_available_tools_for_agent(&crate::domain::tenant::TenantId::system(), agent_id)
        .await
        .unwrap();

    assert!(tools.iter().any(|tool| tool.name == "fs.read"));
    assert!(!tools.iter().any(|tool| tool.name == "cmd.run"));
}

#[test]
fn sanitize_segment_handles_empty_and_whitespace() {
    assert_eq!(sanitize_segment(""), "unversioned");
    assert_eq!(sanitize_segment("   "), "unversioned");
}

#[test]
fn sanitize_segment_blocks_traversal_patterns() {
    assert_eq!(sanitize_segment("."), "unversioned");
    assert_eq!(sanitize_segment(".."), "unversioned");
    assert_eq!(sanitize_segment("..hidden"), "unversioned");
    assert_eq!(sanitize_segment("hidden.."), "unversioned");
    assert_eq!(sanitize_segment("a..b"), "unversioned");
    assert_eq!(sanitize_segment("version..1"), "unversioned");
}

#[test]
fn sanitize_segment_replaces_special_characters() {
    assert_eq!(sanitize_segment("foo/bar"), "foo_bar");
    assert_eq!(sanitize_segment("foo\\bar"), "foo_bar");
    assert_eq!(sanitize_segment("foo:bar"), "foo_bar");
    assert_eq!(sanitize_segment("foo bar"), "foo_bar");
    assert_eq!(sanitize_segment("name@domain.com"), "name_domain.com");
}

#[test]
fn sanitize_segment_preserves_safe_mixed_alphanumeric() {
    assert_eq!(sanitize_segment("validName-123"), "validName-123");
    assert_eq!(sanitize_segment("v1.2.3-beta_01"), "v1.2.3-beta_01");
}

// ---------------------------------------------------------------------------
// Version-qualified lookup tests
// ---------------------------------------------------------------------------

/// Mock that resolves a specific agent name + version pair.
struct VersionAwareAgentLifecycleService {
    agent_name: String,
    agent_version: String,
    agent_id: AgentId,
}

#[async_trait]
impl AgentLifecycleService for VersionAwareAgentLifecycleService {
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
        _tenant_id: &TenantId,
        _manifest: AgentManifest,
        _force: bool,
        _scope: crate::domain::agent::AgentScope,
        _caller_identity: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<AgentId> {
        anyhow::bail!("not exercised")
    }

    async fn get_agent_for_tenant(&self, _tenant_id: &TenantId, _id: AgentId) -> Result<Agent> {
        anyhow::bail!("not exercised")
    }

    async fn update_agent_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _id: AgentId,
        _manifest: AgentManifest,
    ) -> Result<()> {
        anyhow::bail!("not exercised")
    }

    async fn list_agents_for_tenant(&self, _tenant_id: &TenantId) -> Result<Vec<Agent>> {
        anyhow::bail!("not exercised")
    }

    async fn lookup_agent_for_tenant(
        &self,
        _tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<AgentId>> {
        Ok((name == self.agent_name).then_some(self.agent_id))
    }

    async fn lookup_agent_visible_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<AgentId>> {
        self.lookup_agent_for_tenant(tenant_id, name).await
    }

    async fn lookup_agent_for_tenant_with_version(
        &self,
        _tenant_id: &TenantId,
        name: &str,
        version: &str,
    ) -> Result<Option<AgentId>> {
        Ok((name == self.agent_name && version == self.agent_version).then_some(self.agent_id))
    }

    async fn list_agents_visible_for_tenant(&self, _tenant_id: &TenantId) -> Result<Vec<Agent>> {
        Ok(vec![])
    }

    async fn list_versions_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _agent_id: AgentId,
    ) -> Result<Vec<AgentVersion>> {
        Ok(vec![])
    }
}

#[tokio::test]
async fn lookup_agent_with_version_returns_expected_agent_id() {
    let agent_id = AgentId::new();
    let agent_name = "example-agent";
    let agent_version = "1.2.3";

    let service = VersionAwareAgentLifecycleService {
        agent_name: agent_name.to_string(),
        agent_version: agent_version.to_string(),
        agent_id,
    };
    let tenant_id = TenantId::consumer();

    // Matching name and version returns Some(agent_id).
    let result = service
        .lookup_agent_for_tenant_with_version(&tenant_id, agent_name, agent_version)
        .await
        .expect("lookup_agent_for_tenant_with_version should succeed");
    assert_eq!(result, Some(agent_id));

    // Correct name, wrong version returns None.
    let result = service
        .lookup_agent_for_tenant_with_version(&tenant_id, agent_name, "9.9.9")
        .await
        .expect("lookup_agent_for_tenant_with_version should succeed");
    assert_eq!(result, None);

    // Wrong name, correct version returns None.
    let result = service
        .lookup_agent_for_tenant_with_version(&tenant_id, "other-agent", agent_version)
        .await
        .expect("lookup_agent_for_tenant_with_version should succeed");
    assert_eq!(result, None);
}

/// Helper: build a `ToolInvocationService` backed by a `VersionAwareAgentLifecycleService`.
fn build_version_aware_service(
    agent_name: &str,
    agent_version: &str,
    agent_id: AgentId,
) -> ToolInvocationService {
    let router = Arc::new(ToolRouter::new(vec![]));
    let middleware = Arc::new(SealMiddleware::new());
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    let start_use_case = Arc::new(TestStartWorkflowExecutionUseCase::default());

    ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(VersionAwareAgentLifecycleService {
            agent_name: agent_name.to_string(),
            agent_version: agent_version.to_string(),
            agent_id,
        }),
        Arc::new(TestExecutionService),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    )
    .with_workflow_execution(start_use_case)
}

#[tokio::test]
async fn task_execute_with_version_on_name_lookup_uses_versioned_resolution() {
    let agent_id = AgentId::new();
    let service = build_version_aware_service("my-agent", "2.0.0", agent_id);

    // Should resolve using version-qualified lookup and fail to start
    // (TestExecutionService always bails), but the point is that it reaches
    // the execution phase — meaning the version lookup succeeded.
    let context = SecurityContext {
        name: "test".to_string(),
        description: "".to_string(),
        capabilities: vec![],
        deny_list: vec![],
        metadata: crate::domain::security_context::SecurityContextMetadata {
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            version: 1,
        },
    };
    let mut exec_args = serde_json::json!({
        "agent_id": "my-agent",
        "version": "2.0.0",
        "input": { "task": "hello" },
    });
    let result = service
        .invoke_aegis_task_execute_tool(&mut exec_args, &context, None, &test_tenant_scope())
        .await
        .expect("should return a direct result");

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };

    assert_eq!(payload["tool"], "aegis.task.execute");
    // TestExecutionService bails with an error, so the response should contain
    // the "Failed to start task execution" error — proving agent resolution succeeded.
    assert!(
        payload.get("error").is_some() || payload.get("execution_id").is_some(),
        "expected either an execution_id (success) or error (from test mock), got: {payload}"
    );
}

#[tokio::test]
async fn task_execute_with_version_on_name_lookup_returns_not_found_for_wrong_version() {
    let agent_id = AgentId::new();
    let service = build_version_aware_service("my-agent", "2.0.0", agent_id);

    let context = SecurityContext {
        name: "test".to_string(),
        description: "".to_string(),
        capabilities: vec![],
        deny_list: vec![],
        metadata: crate::domain::security_context::SecurityContextMetadata {
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            version: 1,
        },
    };
    let mut exec_args = serde_json::json!({
        "agent_id": "my-agent",
        "version": "9.9.9",
        "input": {},
    });
    let result = service
        .invoke_aegis_task_execute_tool(&mut exec_args, &context, None, &test_tenant_scope())
        .await
        .expect("should return a direct result");

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };

    assert_eq!(payload["tool"], "aegis.task.execute");
    let error = payload["error"].as_str().expect("should have error field");
    assert!(
        error.contains("my-agent") && error.contains("9.9.9") && error.contains("not found"),
        "error should mention agent name, version, and 'not found': {error}"
    );
}

#[tokio::test]
async fn task_execute_with_version_on_uuid_returns_error() {
    let agent_id = AgentId::new();
    let service = build_version_aware_service("my-agent", "1.0.0", agent_id);

    let context = SecurityContext {
        name: "test".to_string(),
        description: "".to_string(),
        capabilities: vec![],
        deny_list: vec![],
        metadata: crate::domain::security_context::SecurityContextMetadata {
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            version: 1,
        },
    };
    let mut exec_args = serde_json::json!({
        "agent_id": agent_id.0.to_string(),
        "version": "1.0.0",
        "input": {},
    });
    let result = service
        .invoke_aegis_task_execute_tool(&mut exec_args, &context, None, &test_tenant_scope())
        .await
        .expect("should return a direct result");

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };

    assert_eq!(payload["tool"], "aegis.task.execute");
    let error = payload["error"].as_str().expect("should have error field");
    assert!(
        error.contains("only supported when identifying agents by name"),
        "error should explain version is only for name lookups: {error}"
    );
}

/// A service whose workflow starts are answered by `start_use_case`, and an
/// operator context that admits every tool.
fn workflow_start_service(
    start_use_case: Arc<TestStartWorkflowExecutionUseCase>,
) -> (ToolInvocationService, SecurityContext) {
    let agent_id = AgentId::new();
    let router = Arc::new(ToolRouter::new(vec![]));
    let middleware = Arc::new(SealMiddleware::new());
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    let service = ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(VersionAwareAgentLifecycleService {
            agent_name: "unused".to_string(),
            agent_version: "unused".to_string(),
            agent_id,
        }),
        Arc::new(TestExecutionService),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    )
    .with_workflow_execution(start_use_case);
    let operator_context = SecurityContext {
        name: "aegis-system-operator".to_string(),
        description: "Operator".to_string(),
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
    };
    (service, operator_context)
}

/// AEGIS operations/known-defects-7: `aegis.workflow.run` answered the
/// workflow definition's id as `execution_id`, so `aegis.workflow.wait` on
/// it found no execution. It answers the workflow execution it started.
#[tokio::test]
async fn aegis_workflow_run_answers_the_started_execution_id() {
    let start_use_case = Arc::new(TestStartWorkflowExecutionUseCase::default());
    let (service, operator_context) = workflow_start_service(start_use_case.clone());
    let mut args = serde_json::json!({ "name": "my-workflow", "input": {} });
    let ToolInvocationResult::Direct(payload) = service
        .invoke_aegis_workflow_run_tool(&mut args, &operator_context, None, &test_tenant_scope())
        .await
        .expect("workflow run should return a result")
    else {
        panic!("expected direct payload");
    };
    let started = start_use_case
        .last_started
        .lock()
        .await
        .clone()
        .expect("the run was started");
    assert_eq!(payload["execution_id"], started.execution_id);
    assert_ne!(payload["execution_id"], started.workflow_id);
}

/// AEGIS operations/known-defects-7: `aegis.workflow.generate` answered the
/// generator workflow's id as `execution_id`. It answers the workflow
/// execution it started, the one `aegis.workflow.wait` reads.
#[tokio::test]
async fn aegis_workflow_generate_answers_the_started_execution_id() {
    let start_use_case = Arc::new(TestStartWorkflowExecutionUseCase::default());
    let (service, _operator_context) = workflow_start_service(start_use_case.clone());
    let mut args = serde_json::json!({ "input": "a workflow that greets" });
    let ToolInvocationResult::Direct(payload) = service
        .invoke_aegis_workflow_generate_tool(&mut args, None, &test_tenant_scope())
        .await
        .expect("workflow generate should return a result")
    else {
        panic!("expected direct payload");
    };
    let started = start_use_case
        .last_started
        .lock()
        .await
        .clone()
        .expect("the generation was started");
    assert_eq!(payload["execution_id"], started.execution_id);
    assert_ne!(payload["execution_id"], started.workflow_id);
}

/// A person calling a tool, as the SEAL session builds them.
fn calling_person(sub: &str) -> crate::domain::iam::UserIdentity {
    crate::domain::iam::UserIdentity {
        sub: sub.to_string(),
        realm_slug: "zaru-consumer".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: crate::domain::iam::IdentityKind::ConsumerUser {
            zaru_tier: crate::domain::iam::ZaruTier::Pro,
            tenant_id: TenantId::default(),
        },
    }
}

/// AEGIS ADR-132 H6 (the retired arc's open finding): `aegis.workflow.generate`
/// starts the builtin generator workflow as the person who called the tool,
/// so its agents act for that person; it started it with no initiator.
#[tokio::test]
async fn aegis_workflow_generate_records_its_caller_as_the_initiator() {
    let start_use_case = Arc::new(TestStartWorkflowExecutionUseCase::default());
    let (service, _operator_context) = workflow_start_service(start_use_case.clone());
    let person = calling_person("user-1");
    let mut args = serde_json::json!({ "input": "a workflow that greets" });
    service
        .invoke_aegis_workflow_generate_tool(&mut args, Some(&person), &test_tenant_scope())
        .await
        .expect("workflow generate should return a result");
    assert_eq!(
        start_use_case.last_identity.lock().await.clone(),
        Some(Some("user-1".to_string()))
    );
}

/// AEGIS ADR-132 H6: `aegis.execute.intent` (as Zaru chat calls it) starts
/// `builtin-intent-to-execution` as the person who called the tool; it
/// started it with no initiator.
#[tokio::test]
async fn aegis_execute_intent_records_its_caller_as_the_initiator() {
    let start_use_case = Arc::new(TestStartWorkflowExecutionUseCase::default());
    let (service, _operator_context) = workflow_start_service(start_use_case.clone());
    let person = calling_person("user-1");
    let mut args = serde_json::json!({ "intent": "add two numbers" });
    let ToolInvocationResult::Direct(answer) = service
        .invoke_aegis_execute_intent_for_goal(
            &mut args,
            &make_security_context("zaru-pro"),
            Some(&person),
            &test_tenant_scope(),
        )
        .await
        .expect("the pipeline starts")
    else {
        panic!("expected a direct answer");
    };
    assert_eq!(answer["status"], "started", "{answer}");
    let request = start_use_case.last_request.lock().await.clone().unwrap();
    assert_eq!(request.workflow_id, "builtin-intent-to-execution");
    assert_eq!(
        start_use_case.last_identity.lock().await.clone(),
        Some(Some("user-1".to_string()))
    );
}

#[tokio::test]
async fn workflow_run_with_version_passes_version_through() {
    let agent_id = AgentId::new();
    let router = Arc::new(ToolRouter::new(vec![]));
    let middleware = Arc::new(SealMiddleware::new());
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    let start_use_case = Arc::new(TestStartWorkflowExecutionUseCase::default());

    let service = ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(VersionAwareAgentLifecycleService {
            agent_name: "unused".to_string(),
            agent_version: "unused".to_string(),
            agent_id,
        }),
        Arc::new(TestExecutionService),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    )
    .with_workflow_execution(start_use_case.clone());

    let operator_context = SecurityContext {
        name: "aegis-system-operator".to_string(),
        description: "Operator".to_string(),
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
    };

    let mut run_args = serde_json::json!({
        "name": "my-workflow",
        "version": "3.1.0",
        "input": { "task": "demo" },
    });
    let result = service
        .invoke_aegis_workflow_run_tool(
            &mut run_args,
            &operator_context,
            None,
            &test_tenant_scope(),
        )
        .await
        .expect("workflow run should return a result");

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };

    assert_eq!(payload["tool"], "aegis.workflow.run");
    assert_eq!(payload["status"], "started");

    let request = start_use_case
        .last_request
        .lock()
        .await
        .clone()
        .expect("workflow run should record the request");
    assert_eq!(request.version, Some("3.1.0".to_string()));
    assert_eq!(request.workflow_id, "my-workflow");
}

// ── ADR-087 D4: Free tier volume_id rejection ──────────────────────────────

fn make_security_context(name: &str) -> SecurityContext {
    SecurityContext {
        name: name.to_string(),
        description: String::new(),
        capabilities: vec![],
        deny_list: vec![],
        metadata: crate::domain::security_context::SecurityContextMetadata {
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            version: 1,
        },
    }
}

fn make_execute_intent_service() -> ToolInvocationService {
    let router = Arc::new(ToolRouter::new(vec![]));
    let middleware = Arc::new(SealMiddleware::new());
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(TestAgentLifecycleService),
        Arc::new(TestExecutionService),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    )
}

/// ADR-087 D4: Free tier caller + volume_id Some → InvalidArguments before any
/// WorkflowExecution is created.
#[tokio::test]
async fn test_free_tier_volume_id_rejected() {
    let service = make_execute_intent_service();
    let free_ctx = make_security_context("zaru-free");

    let mut intent_args = serde_json::json!({
        "intent": "run something",
        "volume_id": "vol-abc123",
    });
    let result = service
        .invoke_aegis_execute_intent_tool(&mut intent_args, &free_ctx, None, &test_tenant_scope())
        .await;

    assert!(
        matches!(result, Err(SealSessionError::InvalidArguments(ref msg)) if msg.contains("volume_id")),
        "expected InvalidArguments about volume_id, got {result:?}"
    );
}

/// ADR-087 D4: Free tier caller + no volume_id → passes the tier check and proceeds.
/// The service has no workflow execution use case configured so it returns a Direct
/// error payload rather than panicking — the gate does not fire.
#[tokio::test]
async fn test_free_tier_no_volume_id_allowed() {
    let service = make_execute_intent_service();
    let free_ctx = make_security_context("zaru-free");

    let mut intent_args = serde_json::json!({
        "intent": "run something",
    });
    let result = service
        .invoke_aegis_execute_intent_tool(&mut intent_args, &free_ctx, None, &test_tenant_scope())
        .await;

    // The tier check passes; the call falls through to the unconfigured use-case
    // branch, which returns a Direct JSON payload (not an Err).
    assert!(
        result.is_ok(),
        "expected Ok (tier check passed), got {result:?}"
    );
    if let Ok(ToolInvocationResult::Direct(payload)) = result {
        assert_eq!(
            payload["error"], "Workflow execution service not configured",
            "unexpected payload: {payload}"
        );
    }
}

/// ADR-087 D4: Non-Free tier caller + volume_id Some → passes the tier check.
/// Uses `zaru-pro` as a representative paid tier.
#[tokio::test]
async fn test_paid_tier_volume_id_allowed() {
    let service = make_execute_intent_service();
    let pro_ctx = make_security_context("zaru-pro");

    let mut intent_args = serde_json::json!({
        "intent": "run something",
        "volume_id": "vol-abc123",
    });
    let result = service
        .invoke_aegis_execute_intent_tool(&mut intent_args, &pro_ctx, None, &test_tenant_scope())
        .await;

    // The tier check passes; the call falls through to the unconfigured use-case
    // branch, which returns a Direct JSON payload (not an Err).
    assert!(
        result.is_ok(),
        "expected Ok (tier check passed), got {result:?}"
    );
    if let Ok(ToolInvocationResult::Direct(payload)) = result {
        assert_eq!(
            payload["error"], "Workflow execution service not configured",
            "unexpected payload: {payload}"
        );
    }
}

// =============================================================================
// Regression tests: builtin tool discovery via reconciliation pass
// =============================================================================

/// Regression: aegis.workflow.wait must appear in list_tools() even when
/// builtin_dispatchers is empty. Before the fix, tools only appeared if they
/// were present in the dispatcher vec passed at construction time.
#[tokio::test]
async fn list_tools_includes_aegis_workflow_wait() {
    let router = ToolRouter::new(vec![]);

    let tools = router.list_tools().await.expect("list_tools failed");
    let found = tools.iter().find(|t| t.name == "aegis.workflow.wait");
    assert!(
        found.is_some(),
        "aegis.workflow.wait missing from list_tools output"
    );
    let schema = &found.unwrap().input_schema;
    assert_eq!(
        schema["required"],
        serde_json::json!(["execution_id"]),
        "aegis.workflow.wait schema missing required execution_id"
    );
}

/// Regression: aegis.execute.wait must appear in list_tools() even when
/// builtin_dispatchers is empty.
#[tokio::test]
async fn list_tools_includes_aegis_execute_wait() {
    let router = ToolRouter::new(vec![]);

    let tools = router.list_tools().await.expect("list_tools failed");
    let found = tools.iter().find(|t| t.name == "aegis.execute.wait");
    assert!(
        found.is_some(),
        "aegis.execute.wait missing from list_tools output"
    );
    let schema = &found.unwrap().input_schema;
    assert_eq!(
        schema["required"],
        serde_json::json!(["execution_id"]),
        "aegis.execute.wait schema missing required execution_id"
    );
}

/// Regression: aegis.workflow.search must appear in list_tools(). Before the
/// fix it was filtered out by should_advertise_builtin_tool() because
/// is_supported_builtin_workflow_tool() did not include it.
#[tokio::test]
async fn list_tools_includes_aegis_workflow_search() {
    let router = ToolRouter::new(vec![]);

    let tools = router.list_tools().await.expect("list_tools failed");
    let found = tools.iter().find(|t| t.name == "aegis.workflow.search");
    assert!(
        found.is_some(),
        "aegis.workflow.search missing from list_tools output"
    );
    let schema = &found.unwrap().input_schema;
    assert_eq!(
        schema["required"],
        serde_json::json!(["query"]),
        "aegis.workflow.search schema missing required query"
    );
}

/// Regression: `invoke_tool_internal` must propagate `initiating_user_sub` from
/// the parent execution to the `identity` argument of `start_execution` so that
/// user-scoped rate-limit counters are written for child executions.
///
/// Before the fix, `start_execution` was always called with `None` identity,
/// meaning child executions started via tool invocations had no rate-limit subject.
#[tokio::test]
async fn tool_invocation_propagates_initiating_user_sub_to_child_execution() {
    use std::sync::Mutex as StdMutex;

    // --- Capturing execution service ---
    struct CapturingExecutionService {
        execution: Execution,
        // Held to keep the agent identifier alive for service construction
        // even though the field itself is not read after init.
        #[allow(dead_code)]
        agent_id_for_new_exec: AgentId,
        captured_identity: Arc<StdMutex<Option<Option<String>>>>,
    }

    #[async_trait]
    impl ExecutionService for CapturingExecutionService {
        async fn start_execution(
            &self,
            _agent_id: AgentId,
            _input: ExecutionInput,
            _security_context_name: String,
            identity: Option<&crate::domain::iam::UserIdentity>,
        ) -> Result<ExecutionId> {
            *self.captured_identity.lock().unwrap() = Some(identity.map(|id| id.sub.clone()));
            Ok(ExecutionId::new())
        }

        async fn start_execution_with_id(
            &self,
            execution_id: ExecutionId,
            _: AgentId,
            _: ExecutionInput,
            _: String,
            _: Option<&crate::domain::iam::UserIdentity>,
        ) -> Result<ExecutionId> {
            Ok(execution_id)
        }

        async fn start_child_execution(
            &self,
            _: AgentId,
            _: ExecutionInput,
            _: ExecutionId,
        ) -> Result<ExecutionId> {
            anyhow::bail!("not exercised")
        }

        async fn get_execution_for_tenant(
            &self,
            _: &TenantId,
            id: ExecutionId,
        ) -> Result<Execution> {
            if self.execution.id == id {
                Ok(self.execution.clone())
            } else {
                anyhow::bail!("execution not found")
            }
        }

        async fn get_execution_unscoped(&self, id: ExecutionId) -> Result<Execution> {
            if self.execution.id == id {
                Ok(self.execution.clone())
            } else {
                anyhow::bail!("execution not found")
            }
        }

        async fn get_iterations_for_tenant(
            &self,
            _: &TenantId,
            _: ExecutionId,
        ) -> Result<Vec<Iteration>> {
            anyhow::bail!("not exercised")
        }

        async fn cancel_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<()> {
            anyhow::bail!("not exercised")
        }

        async fn stream_execution(
            &self,
            _: ExecutionId,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ExecutionEvent>> + Send>>> {
            anyhow::bail!("not exercised")
        }

        async fn stream_agent_events(
            &self,
            _: AgentId,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<DomainEvent>> + Send>>> {
            anyhow::bail!("not exercised")
        }

        async fn list_executions_for_tenant(
            &self,
            _: &TenantId,
            _: Option<AgentId>,
            _: Option<crate::domain::workflow::WorkflowId>,
            _: usize,
            _: usize,
        ) -> Result<Vec<Execution>> {
            anyhow::bail!("not exercised")
        }

        async fn delete_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<()> {
            anyhow::bail!("not exercised")
        }

        async fn record_llm_interaction(
            &self,
            _: ExecutionId,
            _: u8,
            _: crate::domain::execution::LlmInteraction,
        ) -> Result<()> {
            anyhow::bail!("not exercised")
        }

        async fn store_iteration_trajectory(
            &self,
            _: ExecutionId,
            _: u8,
            _: Vec<crate::domain::execution::TrajectoryStep>,
        ) -> Result<()> {
            anyhow::bail!("not exercised")
        }
    }

    // --- Agent lifecycle that resolves the agent for aegis.task.execute ---
    struct ResolvingAgentLifecycleService {
        agent: Agent,
    }

    #[async_trait]
    impl AgentLifecycleService for ResolvingAgentLifecycleService {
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
        ) -> anyhow::Result<crate::domain::repository::StatusChange<crate::domain::agent::Agent>>
        {
            Ok(crate::domain::repository::StatusChange::NotFound)
        }

        async fn deploy_agent_for_tenant(
            &self,
            _: &TenantId,
            _: AgentManifest,
            _: bool,
            _: crate::domain::agent::AgentScope,
            _: Option<&crate::domain::iam::UserIdentity>,
        ) -> Result<AgentId> {
            anyhow::bail!("not exercised")
        }

        async fn get_agent_for_tenant(&self, _: &TenantId, _: AgentId) -> Result<Agent> {
            Ok(self.agent.clone())
        }

        async fn update_agent_for_tenant(
            &self,
            _: &TenantId,
            _: AgentId,
            _: AgentManifest,
        ) -> Result<()> {
            anyhow::bail!("not exercised")
        }

        async fn list_agents_for_tenant(&self, _: &TenantId) -> Result<Vec<Agent>> {
            anyhow::bail!("not exercised")
        }

        async fn lookup_agent_for_tenant(&self, _: &TenantId, _: &str) -> Result<Option<AgentId>> {
            anyhow::bail!("not exercised")
        }

        async fn lookup_agent_visible_for_tenant(
            &self,
            _: &TenantId,
            _: &str,
        ) -> Result<Option<AgentId>> {
            Ok(Some(self.agent.id))
        }

        async fn lookup_agent_for_tenant_with_version(
            &self,
            _: &TenantId,
            _: &str,
            _: &str,
        ) -> Result<Option<AgentId>> {
            anyhow::bail!("not exercised")
        }

        async fn list_agents_visible_for_tenant(&self, _: &TenantId) -> Result<Vec<Agent>> {
            Ok(vec![self.agent.clone()])
        }

        async fn list_versions_for_tenant(
            &self,
            _: &TenantId,
            _: AgentId,
        ) -> Result<Vec<AgentVersion>> {
            Ok(vec![])
        }
    }

    // --- Setup ---
    let parent_agent = test_agent_with_tools(&["aegis.task.execute"]);
    let parent_agent_id = parent_agent.id;
    let exec_id = ExecutionId::new();
    let target_agent = test_agent_with_tools(&[]);
    let target_agent_id = target_agent.id;

    let context = SecurityContext {
        name: "aegis-system-operator".to_string(),
        description: "operator".to_string(),
        capabilities: vec![crate::domain::security_context::Capability {
            tool_pattern: "aegis.*".to_string(),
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
    };

    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    security_context_repo.save(context).await.unwrap();

    // Parent execution with initiating_user_sub set
    let mut parent_execution = Execution::new_with_id(
        exec_id,
        parent_agent_id,
        ExecutionInput {
            intent: None,
            input: serde_json::json!({}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        },
        5,
        "aegis-system-operator".to_string(),
    );
    parent_execution.initiating_user_sub = Some("test-user-123".to_string());

    let captured_identity = Arc::new(StdMutex::new(None));
    let exec_service = Arc::new(CapturingExecutionService {
        execution: parent_execution,
        agent_id_for_new_exec: target_agent_id,
        captured_identity: Arc::clone(&captured_identity),
    });

    let repo = Arc::new(InMemorySealSessionRepository::new());
    let router = Arc::new(ToolRouter::new(vec![]));
    let middleware = Arc::new(SealMiddleware::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();

    let service = ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(ResolvingAgentLifecycleService {
            agent: target_agent,
        }),
        exec_service,
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    );

    let result = service
        .invoke_tool_internal(
            &parent_agent_id,
            exec_id,
            crate::domain::tenant::TenantId::consumer(),
            0,
            vec![],
            "aegis.task.execute".to_string(),
            serde_json::json!({ "agent_id": target_agent_id.0.to_string() }),
        )
        .await;

    assert!(result.is_ok(), "invoke_tool_internal failed: {result:?}");

    let captured = captured_identity.lock().unwrap().clone();
    assert!(
        captured.is_some(),
        "start_execution was not called — aegis.task.execute did not reach start_execution"
    );
    let identity_sub = captured.unwrap();
    assert_eq!(
        identity_sub,
        Some("test-user-123".to_string()),
        "start_execution was called with identity={identity_sub:?}, expected Some(\"test-user-123\")"
    );
}

/// Regression: when a tool is already present in the builtin_dispatchers vec,
/// the reconciliation pass must not duplicate it in the output.
#[tokio::test]
async fn list_tools_does_not_duplicate_when_dispatchers_present() {
    // Provide aegis.workflow.wait as an explicit dispatcher entry
    let dispatchers = vec![BuiltinDispatcherConfig {
        name: "aegis.workflow.wait".to_string(),
        description: "test dispatcher".to_string(),
        enabled: true,
        capabilities: vec![CapabilityConfig {
            name: "aegis.workflow.wait".to_string(),
            skip_judge: true,
            requires_approval: false,
            binding_argument: None,
            version_argument: None,
            approval_summary: None,
        }],
        api_key: None,
    }];
    let router = ToolRouter::new(dispatchers);

    let tools = router.list_tools().await.expect("list_tools failed");
    let count = tools
        .iter()
        .filter(|t| t.name == "aegis.workflow.wait")
        .count();
    assert_eq!(
        count, 1,
        "aegis.workflow.wait appeared {count} times, expected exactly 1"
    );
}

// ============================================================================
// Regression tests: SEAL Tooling Gateway timeout decoupling.
//
// Production bug: orchestrator hangs after "SEAL envelope verified successfully"
// when the SEAL Tooling Gateway is unresponsive. The pre-dispatch semantic
// judge in `dispatch_tool_core` calls `get_available_tools_for_agent` →
// `fetch_gateway_tools_grpc` → `list_tools(...).await` with no application-
// level timeout, so a hung gateway prevents BUILT-IN `aegis.*` tools from
// ever dispatching.
//
// Per ADR-053 / ADR-038 / BC-14, the SEAL Tooling Gateway is a SEPARATE
// tooling layer — orchestrator built-ins must remain available regardless
// of gateway health.
// ============================================================================

mod agent_create_action;
pub(super) mod edge_hub_tools;
mod provider_reads;
mod provider_state_tools;
mod registration_card_conversation;
mod registration_consent;
mod state_abilities;

mod gateway_timeout_regression {
    use super::*;
    use crate::infrastructure::seal_gateway_proto::gateway_invocation_service_server::{
        GatewayInvocationService as GrpcGatewayInvocationService, GatewayInvocationServiceServer,
    };
    use crate::infrastructure::seal_gateway_proto::{
        CallApiOperationRequest, CallApiOperationResponse, DescribeApiRequest, DescribeApiResponse,
        ExploreApiRequest, ExploreApiResponse, InvokeCliRequest as PbInvokeCliRequest,
        InvokeCliResponse, InvokeToolRequest as PbInvokeToolRequest, InvokeToolResponse,
        InvokeWorkflowRequest as PbInvokeWorkflowRequest, InvokeWorkflowResponse,
        ListToolsRequest as PbListToolsRequest, ListToolsResponse,
    };
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;
    use tokio_stream::wrappers::TcpListenerStream;

    /// Stub SEAL gateway whose `list_tools` blocks forever; all other RPCs
    /// likewise hang. Used to simulate the production hang condition.
    struct HungGateway {
        list_tools_observed: Arc<AtomicBool>,
    }

    #[tonic::async_trait]
    impl GrpcGatewayInvocationService for HungGateway {
        async fn invoke_workflow(
            &self,
            _req: tonic::Request<PbInvokeWorkflowRequest>,
        ) -> Result<tonic::Response<InvokeWorkflowResponse>, tonic::Status> {
            futures::future::pending::<()>().await;
            unreachable!("hung gateway");
        }
        async fn invoke_cli(
            &self,
            _req: tonic::Request<PbInvokeCliRequest>,
        ) -> Result<tonic::Response<InvokeCliResponse>, tonic::Status> {
            futures::future::pending::<()>().await;
            unreachable!("hung gateway");
        }
        async fn explore_api(
            &self,
            _req: tonic::Request<ExploreApiRequest>,
        ) -> Result<tonic::Response<ExploreApiResponse>, tonic::Status> {
            futures::future::pending::<()>().await;
            unreachable!("hung gateway");
        }
        async fn call_api_operation(
            &self,
            _req: tonic::Request<CallApiOperationRequest>,
        ) -> Result<tonic::Response<CallApiOperationResponse>, tonic::Status> {
            futures::future::pending::<()>().await;
            unreachable!("hung gateway");
        }
        async fn describe_api(
            &self,
            _req: tonic::Request<DescribeApiRequest>,
        ) -> Result<tonic::Response<DescribeApiResponse>, tonic::Status> {
            futures::future::pending::<()>().await;
            unreachable!("hung gateway");
        }
        async fn list_tools(
            &self,
            _req: tonic::Request<PbListToolsRequest>,
        ) -> Result<tonic::Response<ListToolsResponse>, tonic::Status> {
            self.list_tools_observed.store(true, Ordering::SeqCst);
            futures::future::pending::<()>().await;
            unreachable!("hung gateway");
        }
        async fn invoke_tool(
            &self,
            _req: tonic::Request<PbInvokeToolRequest>,
        ) -> Result<tonic::Response<InvokeToolResponse>, tonic::Status> {
            futures::future::pending::<()>().await;
            unreachable!("hung gateway");
        }
    }

    /// Stub SEAL gateway whose `list_tools` returns an error immediately.
    struct ErroringGateway;

    #[tonic::async_trait]
    impl GrpcGatewayInvocationService for ErroringGateway {
        async fn invoke_workflow(
            &self,
            _req: tonic::Request<PbInvokeWorkflowRequest>,
        ) -> Result<tonic::Response<InvokeWorkflowResponse>, tonic::Status> {
            Err(tonic::Status::internal("boom"))
        }
        async fn invoke_cli(
            &self,
            _req: tonic::Request<PbInvokeCliRequest>,
        ) -> Result<tonic::Response<InvokeCliResponse>, tonic::Status> {
            Err(tonic::Status::internal("boom"))
        }
        async fn explore_api(
            &self,
            _req: tonic::Request<ExploreApiRequest>,
        ) -> Result<tonic::Response<ExploreApiResponse>, tonic::Status> {
            Err(tonic::Status::internal("boom"))
        }
        async fn call_api_operation(
            &self,
            _req: tonic::Request<CallApiOperationRequest>,
        ) -> Result<tonic::Response<CallApiOperationResponse>, tonic::Status> {
            Err(tonic::Status::internal("boom"))
        }
        async fn describe_api(
            &self,
            _req: tonic::Request<DescribeApiRequest>,
        ) -> Result<tonic::Response<DescribeApiResponse>, tonic::Status> {
            Err(tonic::Status::internal("boom"))
        }
        async fn list_tools(
            &self,
            _req: tonic::Request<PbListToolsRequest>,
        ) -> Result<tonic::Response<ListToolsResponse>, tonic::Status> {
            Err(tonic::Status::internal("list_tools failed"))
        }
        async fn invoke_tool(
            &self,
            _req: tonic::Request<PbInvokeToolRequest>,
        ) -> Result<tonic::Response<InvokeToolResponse>, tonic::Status> {
            Err(tonic::Status::internal("boom"))
        }
    }

    /// Spawn a tonic server hosting `svc` on a random localhost port. Returns
    /// the gateway URL and a shutdown signal sender.
    async fn spawn_gateway<S>(svc: S) -> (String, oneshot::Sender<()>)
    where
        S: GrpcGatewayInvocationService,
    {
        // Bind a tokio listener once and hand it to tonic via
        // `serve_with_incoming_shutdown`. This eliminates the drop-then-rebind
        // window that allowed another process to claim the port and made the
        // helper flaky under parallel test execution.
        // Prefer IPv4 loopback, but fall back to IPv6 loopback for environments
        // where IPv4 localhost is unavailable (for example, IPv6-only CI).
        let listener = match TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(ipv4_err) => match TcpListener::bind("[::1]:0").await {
                Ok(listener) => listener,
                Err(ipv6_err) => panic!(
                    "Failed to bind test gateway to both IPv4 (127.0.0.1:0) and IPv6 ([::1]:0) loopback addresses; ipv4 error: {ipv4_err}; ipv6 error: {ipv6_err}"
                ),
            },
        };
        let addr: SocketAddr = listener.local_addr().expect("local_addr");
        let url = format!("http://{addr}");

        let (tx, rx) = oneshot::channel::<()>();
        let (ready_tx, ready_rx) = oneshot::channel::<()>();

        tokio::spawn(async move {
            let incoming = TcpListenerStream::new(listener);
            // With TcpListenerStream the kernel accept queue is open as soon
            // as `bind` returns, so signaling here is effectively immediate;
            // we keep it as an explicit readiness gate so callers never race
            // the server task.
            let _ = ready_tx.send(());
            let _ = tonic::transport::Server::builder()
                .add_service(GatewayInvocationServiceServer::new(svc))
                .serve_with_incoming_shutdown(incoming, async {
                    let _ = rx.await;
                })
                .await;
        });

        ready_rx
            .await
            .expect("gateway server task dropped before signaling readiness");
        (url, tx)
    }

    fn make_service(seal_gateway_url: Option<String>) -> ToolInvocationService {
        let repo = Arc::new(InMemorySealSessionRepository::new());
        let router = Arc::new(ToolRouter::new(vec![BuiltinDispatcherConfig {
            name: "fs.read".to_string(),
            description: "Read files from the workspace".to_string(),
            enabled: true,
            capabilities: vec![CapabilityConfig {
                name: "fs.read".to_string(),
                skip_judge: true,
                requires_approval: false,
                binding_argument: None,
                version_argument: None,
                approval_summary: None,
            }],
            api_key: None,
        }]));
        let middleware = Arc::new(SealMiddleware::new());
        let security_context_repo = Arc::new(
            crate::infrastructure::security_context::InMemorySecurityContextRepository::new(),
        );
        let (fsal, volume_registry, _storage_root) = test_fsal_deps();
        ToolInvocationService::new(
            repo,
            security_context_repo,
            middleware,
            router,
            fsal,
            volume_registry,
            Arc::new(TestAgentLifecycleService),
            Arc::new(TestExecutionService),
            Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
            seal_gateway_url,
        )
    }

    /// Regression: a hung gateway must NOT block enumeration.
    /// `fetch_gateway_tools_grpc` returns Ok(empty) within ~6 seconds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fetch_gateway_tools_grpc_returns_empty_when_gateway_hangs() {
        // The production code applies a 5s internal `list_tools` timeout.
        // We assert elapsed lands within a tolerance window around that 5s so
        // the test proves the *internal* timeout fired (not some faster path
        // and not a runaway hang). The outer guard is a backstop only.
        const EXPECTED_INTERNAL_TIMEOUT_SECS: u64 = 5;
        const TIMEOUT_TOLERANCE_MILLIS: u64 = 1500;
        const OUTER_TIMEOUT_SECS: u64 = 7;

        let observed = Arc::new(AtomicBool::new(false));
        let (url, _shutdown) = spawn_gateway(HungGateway {
            list_tools_observed: observed.clone(),
        })
        .await;
        let service = make_service(Some(url));

        let start = std::time::Instant::now();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(OUTER_TIMEOUT_SECS),
            service.fetch_gateway_tools_grpc(),
        )
        .await
        .expect("fetch_gateway_tools_grpc must not hang past 7s");
        let elapsed = start.elapsed();

        let tools = result.expect("hang must downgrade to Ok(empty), not error");
        assert!(
            tools.is_empty(),
            "expected empty tool list on gateway hang, got {} tools",
            tools.len()
        );
        assert!(
            observed.load(Ordering::SeqCst),
            "stub gateway should have received the list_tools call"
        );
        let min_expected = std::time::Duration::from_millis(
            EXPECTED_INTERNAL_TIMEOUT_SECS * 1000 - TIMEOUT_TOLERANCE_MILLIS,
        );
        let max_expected = std::time::Duration::from_millis(
            EXPECTED_INTERNAL_TIMEOUT_SECS * 1000 + TIMEOUT_TOLERANCE_MILLIS,
        );
        assert!(
            elapsed >= min_expected,
            "gateway enumeration returned too quickly for timeout path (expected >= {:?}, got {:?})",
            min_expected,
            elapsed
        );
        assert!(
            elapsed <= max_expected,
            "gateway enumeration exceeded expected 5s timeout window (expected <= {:?}, got {:?})",
            max_expected,
            elapsed
        );
    }

    /// A SEAL gateway call that fails answers the agent with an error, and
    /// the agent's model provider reads it. The error names the gateway by
    /// its address and never carries a credential written into the
    /// configured URL, whether the URL cannot be used or the gateway cannot
    /// be reached.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn seal_gateway_errors_carry_no_credential_from_the_gateway_url() {
        for url in [
            // Nothing listens on port 1: the connect fails.
            "http://Mk7-gw-user:Mk7-gw-token@127.0.0.1:1",
            // A space in the host: the URL cannot be used.
            "http://Mk7-gw-user:Mk7-gw-token@bad host:1",
        ] {
            let service = make_service(Some(url.to_string()));
            let err = service
                .invoke_seal_gateway_internal_grpc(
                    crate::domain::execution::ExecutionId::new(),
                    "gateway.tool",
                    serde_json::json!({}),
                    &TenantId::default(),
                    &super::super::gateway::GatewayActing {
                        user_id: None,
                        agent_id: AgentId::new(),
                        workflow_id: None,
                        contexts: Default::default(),
                        has_execution_record: true,
                        app: None,
                    },
                    "",
                )
                .await
                .expect_err("the gateway call fails");
            let shown = err.to_string();
            assert!(
                !shown.contains("Mk7-gw"),
                "the gateway error the agent reads carries the URL's credential: {shown}"
            );
        }
    }

    /// Regression: an erroring gateway returns Ok(empty) — best-effort,
    /// errors must NOT propagate from the enumeration path.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fetch_gateway_tools_grpc_returns_empty_when_gateway_errors() {
        let (url, _shutdown) = spawn_gateway(ErroringGateway).await;
        let service = make_service(Some(url));

        let tools = service
            .fetch_gateway_tools_grpc()
            .await
            .expect("erroring gateway must downgrade to Ok(empty)");
        assert!(
            tools.is_empty(),
            "expected empty tool list on gateway error"
        );
    }

    /// Regression: `get_available_tools` must succeed (returning the
    /// locally-known built-in tools) even when the gateway hangs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn get_available_tools_returns_builtins_when_gateway_hangs() {
        let observed = Arc::new(AtomicBool::new(false));
        let (url, _shutdown) = spawn_gateway(HungGateway {
            list_tools_observed: observed.clone(),
        })
        .await;
        let service = make_service(Some(url));

        let start = std::time::Instant::now();
        let tools = tokio::time::timeout(
            std::time::Duration::from_secs(8),
            service.get_available_tools(),
        )
        .await
        .expect("get_available_tools must not hang past 8s")
        .expect("get_available_tools must succeed");
        let elapsed = start.elapsed();

        // The built-in `fs.read` from the dispatcher config above must be
        // present even though the gateway hung.
        assert!(
            tools.iter().any(|t| t.name == "fs.read"),
            "built-in fs.read must be present despite gateway hang; got {:?}",
            tools.iter().map(|t| &t.name).collect::<Vec<_>>()
        );
        assert!(
            elapsed < std::time::Duration::from_secs(7),
            "get_available_tools must respect the 5s gateway list_tools timeout (took {:?})",
            elapsed
        );
    }

    /// Regression: gateway invocation MUST fail fast with a clear error
    /// rather than hang. The connect timeout (3s) bounds an unreachable
    /// address; an in-flight call timeout (30s) bounds a hung server.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn invoke_seal_gateway_internal_grpc_times_out_on_unreachable_address() {
        // RFC 5737 TEST-NET-1: guaranteed unroutable.
        let url = "http://192.0.2.1:1".to_string();
        let service = make_service(Some(url));

        let start = std::time::Instant::now();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(6),
            service.invoke_seal_gateway_internal_grpc(
                crate::domain::execution::ExecutionId::new(),
                "some.tool",
                serde_json::json!({}),
                &TenantId::default(),
                &super::super::gateway::GatewayActing {
                    user_id: None,
                    agent_id: AgentId::new(),
                    workflow_id: None,
                    contexts: Default::default(),
                    has_execution_record: true,
                    app: None,
                },
                "",
            ),
        )
        .await
        .expect("invocation must not hang past 6s on unreachable address");

        let err = result.expect_err("unreachable gateway must yield an error");
        match err {
            SealSessionError::InternalError(msg) => {
                assert!(
                    msg.contains("seal tooling gateway"),
                    "error must clearly identify the gateway: {msg}"
                );
            }
            other => panic!("expected InternalError, got {other:?}"),
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "connect timeout (3s) must bound the call"
        );
    }
}

// ---------------------------------------------------------------------------
// Regression: IntentExecutionInput schema (ADR-087 + ADR-113 boundary).
//
// ADR-113 added an `attachments` field to `domain::execution::ExecutionInput`.
// A pattern-match pass during the ADR-113 implementation accidentally inserted
// `attachments: Vec::new()` into the `IntentExecutionInput` literal in
// tool_invocation_service/execute.rs as well, breaking the build.
//
// `IntentExecutionInput` (in `domain::workflow`) is the input schema for the
// intent-to-execution pipeline (ADR-087) — it is pipeline-shaped, not
// agent-input-shaped, and MUST NOT carry an `attachments` field.
//
// The test below constructs an `IntentExecutionInput`, serializes it, and
// asserts the JSON object's key set is exactly the ADR-087 schema. If anyone
// re-introduces a stray `attachments` field on this struct, this test fails
// (and the offending construction site fails to compile).
// ---------------------------------------------------------------------------
#[test]
fn intent_execution_input_schema_has_no_attachments_field() {
    let pipeline_input = crate::domain::workflow::IntentExecutionInput {
        intent: "compute fibonacci(10)".to_string(),
        inputs: serde_json::json!({"n": 10}),
        volume_id: None,
        language: crate::domain::workflow::ExecutionLanguage::Python,
        timeout_seconds: Some(30),
    };

    let value =
        serde_json::to_value(&pipeline_input).expect("IntentExecutionInput must serialize cleanly");
    let obj = value
        .as_object()
        .expect("IntentExecutionInput must serialize as a JSON object");

    let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    keys.sort_unstable();

    assert_eq!(
        keys,
        vec![
            "inputs",
            "intent",
            "language",
            "timeout_seconds",
            "volume_id"
        ],
        "IntentExecutionInput schema drift — attachments belongs on \
         domain::execution::ExecutionInput, NOT on IntentExecutionInput"
    );

    assert!(
        !obj.contains_key("attachments"),
        "IntentExecutionInput must not have an `attachments` field; it is \
         pipeline-shaped (ADR-087), not agent-input-shaped (ADR-113)"
    );
}

// ---------------------------------------------------------------------------
// Regression: ADR-113 attachment routing on the SEAL JSON-RPC invoke path.
//
// Before this fix, `aegis.task.execute` and `aegis.agent.generate` invoked
// via SEAL JSON-RPC dropped any `attachments` array on the floor: the tool
// handlers built `ExecutionInput { attachments: Vec::new(), .. }` regardless
// of what the caller supplied. The merge in
// `StandardExecutionService::prepare_execution_input` only sees what the
// handler passed, so `input.attachments` was never populated for SEAL
// dispatches and agents read an empty attachments list. Confirmed in the
// wild via execution 15c95da4-... — `document-summarizer-agent` responded
// "I was not provided with a document to summarize" because attachments
// never reached the agent's prompt context.
//
// The fix routes both handlers (and `aegis.execute.intent`) through a
// shared `parse_attachments` helper that deserializes the JSON into typed
// `Vec<AttachmentRef>` so the existing downstream merge does its job.
// ---------------------------------------------------------------------------

/// Capturing `ExecutionService` that records the `ExecutionInput` passed to
/// `start_execution` so a test can assert the SEAL handler propagated
/// attachments onto the dispatched input.
struct AttachmentsCapturingExecutionService {
    captured_input: Arc<std::sync::Mutex<Option<ExecutionInput>>>,
}

#[async_trait]
impl ExecutionService for AttachmentsCapturingExecutionService {
    async fn start_execution(
        &self,
        _: AgentId,
        input: ExecutionInput,
        _: String,
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<ExecutionId> {
        *self.captured_input.lock().unwrap() = Some(input);
        Ok(ExecutionId::new())
    }
    async fn start_execution_with_id(
        &self,
        execution_id: ExecutionId,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<ExecutionId> {
        Ok(execution_id)
    }
    async fn start_child_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: ExecutionId,
    ) -> Result<ExecutionId> {
        anyhow::bail!("not exercised")
    }
    async fn get_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<Execution> {
        anyhow::bail!("not exercised")
    }
    async fn get_execution_unscoped(&self, _: ExecutionId) -> Result<Execution> {
        anyhow::bail!("not exercised")
    }
    async fn get_iterations_for_tenant(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> Result<Vec<Iteration>> {
        anyhow::bail!("not exercised")
    }
    async fn cancel_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn stream_execution(
        &self,
        _: ExecutionId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ExecutionEvent>> + Send>>> {
        anyhow::bail!("not exercised")
    }
    async fn stream_agent_events(
        &self,
        _: AgentId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<DomainEvent>> + Send>>> {
        anyhow::bail!("not exercised")
    }
    async fn list_executions_for_tenant(
        &self,
        _: &TenantId,
        _: Option<AgentId>,
        _: Option<crate::domain::workflow::WorkflowId>,
        _: usize,
        _: usize,
    ) -> Result<Vec<Execution>> {
        anyhow::bail!("not exercised")
    }
    async fn delete_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn record_llm_interaction(
        &self,
        _: ExecutionId,
        _: u8,
        _: crate::domain::execution::LlmInteraction,
    ) -> Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn store_iteration_trajectory(
        &self,
        _: ExecutionId,
        _: u8,
        _: Vec<crate::domain::execution::TrajectoryStep>,
    ) -> Result<()> {
        anyhow::bail!("not exercised")
    }
}

fn build_attachments_capturing_service(
    agent_name: &str,
    agent_id: AgentId,
) -> (
    ToolInvocationService,
    Arc<std::sync::Mutex<Option<ExecutionInput>>>,
) {
    let router = Arc::new(ToolRouter::new(vec![]));
    let middleware = Arc::new(SealMiddleware::new());
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();

    let captured = Arc::new(std::sync::Mutex::new(None));
    let exec_service = Arc::new(AttachmentsCapturingExecutionService {
        captured_input: Arc::clone(&captured),
    });

    let service = ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(VersionAwareAgentLifecycleService {
            agent_name: agent_name.to_string(),
            agent_version: "1.0.0".to_string(),
            agent_id,
        }),
        exec_service,
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    );
    (service, captured)
}

fn empty_security_context() -> SecurityContext {
    SecurityContext {
        name: "test".to_string(),
        description: String::new(),
        capabilities: vec![],
        deny_list: vec![],
        metadata: crate::domain::security_context::SecurityContextMetadata {
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            version: 1,
        },
    }
}

#[tokio::test]
async fn task_execute_seal_invoke_carries_attachments_into_execution_input() {
    let agent_id = AgentId::new();
    let (service, captured) = build_attachments_capturing_service("doc-summarizer", agent_id);
    let context = empty_security_context();
    let volume_id = uuid::Uuid::new_v4();

    // SEAL JSON-RPC tool call payload — exactly the shape the MCP server forwards.
    let mut args = serde_json::json!({
        "agent_id": "doc-summarizer",
        "intent": "summarize the attached document",
        "input": {},
        "attachments": [
            {
                "volume_id": volume_id.to_string(),
                "path": "/uploads/doc.txt",
                "name": "doc.txt",
                "mime_type": "text/plain",
                "size": 123,
            }
        ],
    });

    let result = service
        .invoke_aegis_task_execute_tool(&mut args, &context, None, &test_tenant_scope())
        .await
        .expect("tool invocation should succeed");
    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };
    assert_eq!(payload["tool"], "aegis.task.execute");
    assert!(
        payload.get("execution_id").is_some(),
        "expected execution_id (capturing harness returns Ok); got: {payload}"
    );

    let captured = captured
        .lock()
        .unwrap()
        .clone()
        .expect("start_execution must be called");

    // Typed `attachments` carried through onto `ExecutionInput`.
    assert_eq!(
        captured.attachments.len(),
        1,
        "attachments should be carried"
    );
    assert_eq!(captured.attachments[0].volume_id.0, volume_id);
    assert_eq!(captured.attachments[0].path, "/uploads/doc.txt");
    assert_eq!(captured.attachments[0].name, "doc.txt");
    assert_eq!(captured.attachments[0].mime_type, "text/plain");
    assert_eq!(captured.attachments[0].size, 123);
}

#[tokio::test]
async fn agent_generate_seal_invoke_carries_attachments_into_execution_input() {
    let agent_id = AgentId::new();
    let (service, captured) = build_attachments_capturing_service("agent-creator-agent", agent_id);
    let context = empty_security_context();
    let volume_id = uuid::Uuid::new_v4();

    let mut args = serde_json::json!({
        "input": "build me a bot",
        "attachments": [
            {
                "volume_id": volume_id.to_string(),
                "path": "/uploads/spec.md",
                "name": "spec.md",
                "mime_type": "text/markdown",
                "size": 99,
            }
        ],
    });

    let result = service
        .invoke_aegis_agent_generate_tool(&mut args, &context, None, &test_tenant_scope())
        .await
        .expect("tool invocation should succeed");
    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };
    assert_eq!(payload["tool"], "aegis.agent.generate");
    assert!(
        payload.get("execution_id").is_some(),
        "expected execution_id; got: {payload}"
    );

    let captured = captured
        .lock()
        .unwrap()
        .clone()
        .expect("start_execution must be called");

    assert_eq!(captured.attachments.len(), 1);
    assert_eq!(captured.attachments[0].volume_id.0, volume_id);
    assert_eq!(captured.attachments[0].path, "/uploads/spec.md");
}

/// The file `upload.txt` in a volume of `u-owner`'s in the tenant of a team:
/// the team, the volume and the file service over it.
async fn attachment_in_a_team() -> (
    TenantId,
    crate::domain::volume::VolumeId,
    Arc<crate::application::file_operations_service::FileOperationsService>,
) {
    use crate::domain::volume::{StorageClass, Volume, VolumeBackend, VolumeOwnership};
    use crate::infrastructure::repositories::{
        InMemoryAgentRepository, InMemoryExecutionRepository,
    };

    let team = TenantId::new("t-team").unwrap();
    let (fsal, _registry, storage_root) = test_fsal_deps();
    let mut volume = Volume::new(
        "chat-attachments".to_string(),
        team.clone(),
        StorageClass::persistent(),
        VolumeBackend::HostPath {
            path: "/hosts/owner-files".into(),
        },
        1024 * 1024,
        VolumeOwnership::persistent("u-owner"),
    )
    .unwrap();
    volume.mark_available().unwrap();
    fsal.volume_repository().save(&volume).await.unwrap();
    let dir = storage_root.join("hosts/owner-files");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("upload.txt"), "the owner's words").unwrap();

    let files = Arc::new(
        crate::application::file_operations_service::FileOperationsService::new(
            fsal,
            Arc::new(InMemoryExecutionRepository::new()),
            Arc::new(InMemoryAgentRepository::new()),
        ),
    );
    (team, volume.id, files)
}

/// In a team's tenant `aegis.attachment.read` reads an attachment for its
/// owner. To another member, and with no person, it is answered as one in a
/// volume that does not exist.
#[tokio::test]
async fn an_attachment_in_a_team_is_read_by_its_owner() {
    let (team, volume, files) = attachment_in_a_team().await;
    let unknown = crate::domain::volume::VolumeId::new();
    let read = |person: Option<&'static str>, id: crate::domain::volume::VolumeId| {
        let (team, files) = (team.clone(), files.clone());
        async move {
            let args = serde_json::json!({ "volume_id": id.to_string(), "path": "upload.txt" });
            let answered =
                super::attachments::invoke_aegis_attachment_read_tool(&files, &team, person, &args)
                    .await
                    .expect("answered");
            let ToolInvocationResult::Direct(answer) = answered else {
                panic!("expected a direct answer");
            };
            answer
        }
    };

    let own = read(Some("u-owner"), volume).await;
    assert_eq!(own["content"], "the owner's words", "{own}");
    for person in [Some("u-other"), None] {
        let named = read(person, volume).await.to_string();
        let none = read(person, unknown).await.to_string();
        assert_eq!(
            named.replace(&volume.to_string(), "<id>"),
            none.replace(&unknown.to_string(), "<id>"),
            "asked by {person:?}"
        );
    }
}

/// A turn's own read of an attachment goes by its owner as the tool's does,
/// and the sentence its note carries is the one for a volume that does not
/// exist.
#[tokio::test]
async fn a_turn_reads_an_attachment_in_a_team_for_its_owner() {
    let (team, volume, files) = attachment_in_a_team().await;
    let unknown = crate::domain::volume::VolumeId::new();
    let (service, _captured) = build_attachments_capturing_service("reader", AgentId::new());
    let service = service.with_file_operations_service(files);
    let attachment = |volume_id| crate::domain::execution::AttachmentRef {
        volume_id,
        path: "upload.txt".to_string(),
        name: "upload.txt".to_string(),
        mime_type: "text/plain".to_string(),
        size: 17,
        sha256: None,
    };

    let own = service
        .read_turn_attachment(&team, Some("u-owner"), &attachment(volume))
        .await;
    assert_eq!(own.unwrap(), b"the owner's words");
    for person in [Some("u-other"), None] {
        let named = service
            .read_turn_attachment(&team, person, &attachment(volume))
            .await
            .expect_err("another person's attachment is not read");
        let none = service
            .read_turn_attachment(&team, person, &attachment(unknown))
            .await
            .expect_err("there is no such volume");
        assert_eq!(
            named.replace(&volume.to_string(), "<id>"),
            none.replace(&unknown.to_string(), "<id>"),
            "asked by {person:?}"
        );
    }
}

#[tokio::test]
async fn task_execute_seal_invoke_rejects_malformed_attachments() {
    let agent_id = AgentId::new();
    let (service, _captured) = build_attachments_capturing_service("doc-summarizer", agent_id);
    let context = empty_security_context();

    // attachments is the wrong shape (object instead of array).
    let mut args = serde_json::json!({
        "agent_id": "doc-summarizer",
        "intent": "x",
        "input": {},
        "attachments": {"not": "an array"},
    });

    let err = service
        .invoke_aegis_task_execute_tool(&mut args, &context, None, &test_tenant_scope())
        .await
        .expect_err("malformed attachments must surface as an error");

    let msg = err.to_string();
    assert!(msg.contains("attachments"), "msg={msg}");
}

// =============================================================================
// ITEM-116 (aegis-architecture; security review s06, 2026-12-22): a tenant the
// caller planted inside `input` never becomes the run's tenant.
//
// `aegis.task.execute` and `aegis.agent.generate` bound the top-level
// `tenant_id` with `enforce_tenant_arg`, then wrote it into the started
// input with `entry("tenant_id").or_insert_with(..)`, which keeps a
// `tenant_id` the caller already put inside `input`. `do_start_execution`
// takes the run's tenant from that key, so a caller in tenant A could start a
// run, and everything its agent's tools touch, in tenant B (ADR-097: the
// tenant comes only from authentication, or from an ADR-100 delegation).
// =============================================================================

fn started_tenant(captured: &Arc<std::sync::Mutex<Option<ExecutionInput>>>) -> Value {
    let started = captured
        .lock()
        .unwrap()
        .clone()
        .expect("start_execution must be called");
    started
        .input
        .get("tenant_id")
        .cloned()
        .unwrap_or(Value::Null)
}

#[tokio::test]
async fn task_execute_starts_in_the_callers_tenant_whatever_input_tenant_id_says() {
    let (service, captured) = build_attachments_capturing_service("doc-summarizer", AgentId::new());
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    let tenant_b = TenantId::for_consumer_user("user-b-sub").unwrap();
    let mut args = serde_json::json!({
        "agent_id": "doc-summarizer",
        "input": { "tenant_id": tenant_b.to_string(), "topic": "units" },
    });

    service
        .invoke_aegis_task_execute_tool(
            &mut args,
            &empty_security_context(),
            None,
            &consumer_tenant_scope(tenant_a.clone()),
        )
        .await
        .expect("tool invocation should succeed");

    assert_eq!(
        started_tenant(&captured),
        Value::String(tenant_a.to_string()),
        "a caller in tenant A planted tenant B in input.tenant_id and the run was started in it"
    );
}

#[tokio::test]
async fn agent_generate_starts_in_the_callers_tenant_whatever_input_tenant_id_says() {
    let (service, captured) =
        build_attachments_capturing_service("agent-creator-agent", AgentId::new());
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    let tenant_b = TenantId::for_consumer_user("user-b-sub").unwrap();
    let mut args = serde_json::json!({
        "input": { "tenant_id": tenant_b.to_string(), "input": "Create an agent named x" },
    });

    service
        .invoke_aegis_agent_generate_tool(
            &mut args,
            &empty_security_context(),
            None,
            &consumer_tenant_scope(tenant_a.clone()),
        )
        .await
        .expect("tool invocation should succeed");

    assert_eq!(
        started_tenant(&captured),
        Value::String(tenant_a.to_string()),
        "a caller in tenant A planted tenant B in input.tenant_id and the generation was started in it"
    );
}

#[tokio::test]
async fn task_execute_delegation_names_the_tenant_by_the_argument_never_by_input() {
    // ADR-100: a service account delegates by the top-level `tenant_id`; a
    // different tenant planted inside `input` is overwritten by it.
    let (service, captured) = build_attachments_capturing_service("doc-summarizer", AgentId::new());
    let home = TenantId::for_consumer_user("worker-home-sub").unwrap();
    let delegated = TenantId::for_consumer_user("user-b-sub").unwrap();
    let planted = TenantId::for_consumer_user("user-c-sub").unwrap();
    let mut args = serde_json::json!({
        "agent_id": "doc-summarizer",
        "tenant_id": delegated.to_string(),
        "input": { "tenant_id": planted.to_string() },
    });

    service
        .invoke_aegis_task_execute_tool(
            &mut args,
            &empty_security_context(),
            None,
            &service_account_scope(home),
        )
        .await
        .expect("tool invocation should succeed");

    assert_eq!(
        started_tenant(&captured),
        Value::String(delegated.to_string()),
        "the delegated tenant must be the one the run starts in, not the one planted in input"
    );
}

// =============================================================================
// ITEM-174 (ITEM-116 part b): `ExecutionService::start_execution_in_scope`
// admits the run's input tenant only as `enforce_tenant_arg` admits a tenant
// argument: the scope's own, an ADR-100 delegation, or an ADR-129 D17
// escalated `aegis:admin`'s named tenant. Anything else is refused before
// anything starts, so no start site can begin a run in a tenant its caller
// never proved, whatever it wrote into the input.
// =============================================================================

fn in_scope_service() -> (
    AttachmentsCapturingExecutionService,
    Arc<std::sync::Mutex<Option<ExecutionInput>>>,
) {
    let captured = Arc::new(std::sync::Mutex::new(None));
    (
        AttachmentsCapturingExecutionService {
            captured_input: Arc::clone(&captured),
        },
        captured,
    )
}

fn in_scope_input(input: Value) -> ExecutionInput {
    ExecutionInput {
        intent: None,
        input,
        workspace_volume_id: None,
        workspace_volume_mount_path: None,
        workspace_remote_path: None,
        workflow_execution_id: None,
        attachments: Vec::new(),
    }
}

#[tokio::test]
async fn start_execution_in_scope_refuses_an_input_tenant_the_scope_never_proved() {
    let (executions, captured) = in_scope_service();
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    let tenant_b = TenantId::for_consumer_user("user-b-sub").unwrap();
    let mut wrong = Vec::new();
    for key in ["tenant_id", "tenant"] {
        let started = executions
            .start_execution_in_scope(
                AgentId::new(),
                in_scope_input(serde_json::json!({ key: tenant_b.to_string() })),
                "aegis-system-agent-runtime".to_string(),
                None,
                &consumer_tenant_scope(tenant_a.clone()),
            )
            .await;
        match started {
            Err(e)
                if matches!(
                    e.downcast_ref::<crate::domain::execution::ExecutionError>(),
                    Some(crate::domain::execution::ExecutionError::Refused(_))
                ) => {}
            other => wrong.push(format!("input.{key} = B from a scope in A: {other:?}")),
        }
    }
    if captured.lock().unwrap().is_some() {
        wrong.push("a refused run reached start_execution".to_string());
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
async fn start_execution_in_scope_fills_the_scopes_tenant_when_the_input_names_none() {
    let (executions, captured) = in_scope_service();
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    executions
        .start_execution_in_scope(
            AgentId::new(),
            in_scope_input(serde_json::json!({ "topic": "units" })),
            "aegis-system-agent-runtime".to_string(),
            None,
            &consumer_tenant_scope(tenant_a.clone()),
        )
        .await
        .expect("a run in the caller's own tenant starts");
    assert_eq!(
        started_tenant(&captured),
        Value::String(tenant_a.to_string())
    );
}

/// aa ITEM-417: the run is stamped with the scope's key scopes, over any the
/// caller wrote; a person's scope leaves none.
#[tokio::test]
async fn start_execution_in_scope_stamps_the_scopes_of_the_key() {
    let tenant = TenantId::for_consumer_user("user-a-sub").unwrap();
    for (held, stamped) in [
        (
            Some(vec!["agent:execute".to_string()]),
            Some(serde_json::json!(["agent:execute"])),
        ),
        (Some(Vec::new()), Some(serde_json::json!([]))),
        (None, None),
    ] {
        let (executions, captured) = in_scope_service();
        executions
            .start_execution_in_scope(
                AgentId::new(),
                in_scope_input(serde_json::json!({
                    "topic": "units",
                    crate::domain::api_scope::KEY_SCOPES_INPUT_KEY: ["agent:deploy"],
                })),
                "aegis-system-agent-runtime".to_string(),
                None,
                &consumer_tenant_scope(tenant.clone()).with_key_scopes(held),
            )
            .await
            .expect("a run in the caller's own tenant starts");
        let started = captured.lock().unwrap().clone().expect("the run started");
        assert_eq!(
            started
                .input
                .get(crate::domain::api_scope::KEY_SCOPES_INPUT_KEY)
                .cloned(),
            stamped
        );
    }
}

#[tokio::test]
async fn start_execution_in_scope_admits_a_delegation_and_an_escalated_admin() {
    use crate::domain::iam::tenant_scope::EscalationScope;
    use crate::domain::iam::{AegisRole, IdentityKind, TenantScope};

    let home = TenantId::for_consumer_user("worker-home-sub").unwrap();
    let named = TenantId::for_consumer_user("user-b-sub").unwrap();
    let escalated_admin = TenantScope::new(
        home.clone(),
        IdentityKind::Operator {
            aegis_role: AegisRole::Admin,
        },
    )
    .with_operator_escalation(EscalationScope {
        aegis_role: AegisRole::Admin,
    });
    let mut wrong = Vec::new();
    for (who, scope) in [
        (
            "an ADR-100 service account",
            service_account_scope(home.clone()),
        ),
        ("an ADR-129 D17 escalated aegis:admin", escalated_admin),
    ] {
        let (executions, captured) = in_scope_service();
        let started = executions
            .start_execution_in_scope(
                AgentId::new(),
                in_scope_input(serde_json::json!({ "tenant_id": named.to_string() })),
                "aegis-system-agent-runtime".to_string(),
                None,
                &scope,
            )
            .await;
        if let Err(e) = started {
            wrong.push(format!("{who} naming B was refused: {e}"));
        } else if started_tenant(&captured) != Value::String(named.to_string()) {
            wrong.push(format!(
                "{who} naming B started in {}",
                started_tenant(&captured)
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

// =============================================================================
// Regression tests — ADR-097 tenant scope enforcement on aegis.* tool dispatch.
//
// Each test below corresponds to the leak documented in
// `plans/it-appears-that-the-indexed-steele.md` §1: caller-supplied
// `tenant_id` arguments were trusted by handlers without comparison to the
// authenticated `TenantScope`. After the fix, handlers reject any non-matching
// tenant supplied in args (`SealSessionError::TenantMismatch`) unless the
// caller is a `ServiceAccount` (ADR-100 delegation).
// =============================================================================

/// Build a minimal service whose `list_agents_visible_for_tenant` returns an
/// empty list — sufficient to exercise the tenant-scope guard before the
/// repository call fires.
fn build_minimal_tool_invocation_service() -> ToolInvocationService {
    let router = Arc::new(ToolRouter::new(vec![]));
    let middleware = Arc::new(SealMiddleware::new());
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(TestAgentLifecycleService),
        Arc::new(TestExecutionService),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    )
}

fn consumer_tenant_scope(tenant: TenantId) -> crate::domain::iam::TenantScope {
    crate::domain::iam::TenantScope::new(
        tenant.clone(),
        crate::domain::iam::IdentityKind::ConsumerUser {
            zaru_tier: crate::domain::iam::ZaruTier::Free,
            tenant_id: tenant,
        },
    )
}

fn service_account_scope(tenant: TenantId) -> crate::domain::iam::TenantScope {
    crate::domain::iam::TenantScope::new(
        tenant,
        crate::domain::iam::IdentityKind::ServiceAccount {
            client_id: "aegis-temporal-worker".to_string(),
        },
    )
}

#[tokio::test]
async fn aegis_agent_list_rejects_cross_tenant_args() {
    let service = build_minimal_tool_invocation_service();
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    let scope = consumer_tenant_scope(tenant_a);
    let mut args = serde_json::json!({ "tenant_id": "u-other-user-sub" });

    let err = service
        .invoke_aegis_agent_list_tool(&mut args, &scope)
        .await
        .expect_err("cross-tenant request must be rejected");

    assert!(
        matches!(err, SealSessionError::TenantMismatch { .. }),
        "expected TenantMismatch, got {err:?}"
    );
}

#[tokio::test]
async fn aegis_agent_list_defaults_to_session_tenant() {
    let service = build_minimal_tool_invocation_service();
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    let scope = consumer_tenant_scope(tenant_a.clone());
    let mut args = serde_json::json!({});

    let result = service
        .invoke_aegis_agent_list_tool(&mut args, &scope)
        .await
        .expect("absent tenant_id must be injected, not rejected");

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };
    assert_eq!(payload["tool"], "aegis.agent.list");
    // After enforcement the canonical tenant_id must appear on args.
    assert_eq!(args["tenant_id"], serde_json::json!(tenant_a.as_str()));
}

#[tokio::test]
async fn service_account_may_delegate_via_args() {
    let service = build_minimal_tool_invocation_service();
    let scope = service_account_scope(TenantId::system());
    let delegated = TenantId::for_consumer_user("delegated-user").unwrap();
    let mut args = serde_json::json!({ "tenant_id": delegated.as_str() });

    let result = service
        .invoke_aegis_agent_list_tool(&mut args, &scope)
        .await
        .expect("service account delegation must succeed (ADR-100)");

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };
    assert_eq!(payload["tool"], "aegis.agent.list");
    assert_eq!(args["tenant_id"], serde_json::json!(delegated.as_str()));
}

#[tokio::test]
async fn aegis_workflow_list_rejects_cross_tenant_args() {
    let service = build_minimal_tool_invocation_service();
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    let scope = consumer_tenant_scope(tenant_a);
    let mut args = serde_json::json!({ "tenant_id": "u-other-user-sub" });

    let err = service
        .invoke_aegis_workflow_list_tool(&mut args, &scope)
        .await
        .expect_err("cross-tenant request must be rejected");

    assert!(
        matches!(err, SealSessionError::TenantMismatch { .. }),
        "expected TenantMismatch, got {err:?}"
    );
}

#[tokio::test]
async fn aegis_task_list_rejects_cross_tenant_args() {
    let service = build_minimal_tool_invocation_service();
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    let scope = consumer_tenant_scope(tenant_a);
    let mut args = serde_json::json!({ "tenant_id": "u-other-user-sub" });

    let err = service
        .invoke_aegis_task_list_tool(&mut args, Some(&calling_person("user-a-sub")), &scope)
        .await
        .expect_err("cross-tenant request must be rejected");

    assert!(
        matches!(err, SealSessionError::TenantMismatch { .. }),
        "expected TenantMismatch, got {err:?}"
    );
}

#[tokio::test]
async fn aegis_execute_status_rejects_cross_tenant_args() {
    let service = build_minimal_tool_invocation_service();
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    let scope = consumer_tenant_scope(tenant_a);
    let mut args = serde_json::json!({
        "pipeline_execution_id": uuid::Uuid::new_v4().to_string(),
        "tenant_id": "u-other-user-sub",
    });

    let err = service
        .invoke_aegis_execute_status_tool(&mut args, &scope)
        .await
        .expect_err("cross-tenant request must be rejected");

    assert!(
        matches!(err, SealSessionError::TenantMismatch { .. }),
        "expected TenantMismatch, got {err:?}"
    );
}

#[tokio::test]
async fn aegis_agent_search_rejects_cross_tenant_args() {
    let service = build_minimal_tool_invocation_service();
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    let scope = consumer_tenant_scope(tenant_a);
    let context = SecurityContext {
        name: "zaru-free".to_string(),
        description: String::new(),
        capabilities: vec![],
        deny_list: vec![],
        metadata: crate::domain::security_context::SecurityContextMetadata {
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            version: 1,
        },
    };
    let mut args = serde_json::json!({
        "query": "anything",
        "tenant_id": "u-other-user-sub",
    });

    let err = service
        .invoke_aegis_agent_search_tool(&mut args, &context, None, &scope)
        .await
        .expect_err("cross-tenant request must be rejected");

    assert!(
        matches!(err, SealSessionError::TenantMismatch { .. }),
        "expected TenantMismatch, got {err:?}"
    );
}

#[tokio::test]
async fn aegis_workflow_search_rejects_cross_tenant_args() {
    let service = build_minimal_tool_invocation_service();
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    let scope = consumer_tenant_scope(tenant_a);
    let context = SecurityContext {
        name: "zaru-free".to_string(),
        description: String::new(),
        capabilities: vec![],
        deny_list: vec![],
        metadata: crate::domain::security_context::SecurityContextMetadata {
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            version: 1,
        },
    };
    let mut args = serde_json::json!({
        "query": "anything",
        "tenant_id": "u-other-user-sub",
    });

    let err = service
        .invoke_aegis_workflow_search_tool(&mut args, &context, None, &scope)
        .await
        .expect_err("cross-tenant request must be rejected");

    assert!(
        matches!(err, SealSessionError::TenantMismatch { .. }),
        "expected TenantMismatch, got {err:?}"
    );
}

/// AEGIS ITEM-81: an index that answers the caller's resource, another
/// tenant's resource and a platform template — what Cortex answered when a
/// status or label filter dropped its tenant condition. The search tools must
/// answer only the caller's tenant, and platform templates only when asked.
struct MixedTenantIndex {
    caller: String,
}

impl MixedTenantIndex {
    fn response(
        &self,
        kind: crate::domain::discovery::DiscoveryResourceKind,
    ) -> crate::domain::discovery::DiscoveryResponse {
        let result = |id: &str, tenant: &str, is_platform_template: bool| {
            crate::domain::discovery::DiscoveryResult {
                resource_id: id.to_string(),
                kind,
                name: id.to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
                labels: std::collections::HashMap::new(),
                similarity_score: 0.9,
                relevance_score: 0.9,
                tenant_id: tenant.to_string(),
                updated_at: chrono::Utc::now(),
                is_platform_template,
                input_schema: None,
            }
        };
        crate::domain::discovery::DiscoveryResponse {
            results: vec![
                result("own-resource", self.caller.as_str(), false),
                result("foreign-resource", "u-other-user-sub", false),
                result("platform-template", "platform", true),
            ],
            total_indexed: 3,
            query_time_ms: 1,
            search_mode: crate::domain::discovery::SearchMode::Semantic,
        }
    }
}

#[async_trait]
impl crate::application::discovery_service::DiscoveryService for MixedTenantIndex {
    async fn search_agents(
        &self,
        _tenant_id: &TenantId,
        _tier: &crate::domain::iam::ZaruTier,
        _query: crate::domain::discovery::DiscoveryQuery,
    ) -> anyhow::Result<crate::domain::discovery::DiscoveryResponse> {
        Ok(self.response(crate::domain::discovery::DiscoveryResourceKind::Agent))
    }

    async fn search_workflows(
        &self,
        _tenant_id: &TenantId,
        _tier: &crate::domain::iam::ZaruTier,
        _query: crate::domain::discovery::DiscoveryQuery,
    ) -> anyhow::Result<crate::domain::discovery::DiscoveryResponse> {
        Ok(self.response(crate::domain::discovery::DiscoveryResourceKind::Workflow))
    }

    async fn find_similar_agents(
        &self,
        _tenant_id: &TenantId,
        _description: &str,
        _threshold: f64,
    ) -> anyhow::Result<Vec<crate::domain::discovery::DiscoveryResult>> {
        Ok(vec![])
    }

    async fn find_similar_workflows(
        &self,
        _tenant_id: &TenantId,
        _description: &str,
        _threshold: f64,
    ) -> anyhow::Result<Vec<crate::domain::discovery::DiscoveryResult>> {
        Ok(vec![])
    }
}

fn discovery_search_context() -> SecurityContext {
    SecurityContext {
        name: "zaru-free".to_string(),
        description: String::new(),
        capabilities: vec![],
        deny_list: vec![],
        metadata: crate::domain::security_context::SecurityContextMetadata {
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            version: 1,
        },
    }
}

/// Run one search tool for consumer `user-a-sub` over [`MixedTenantIndex`] and
/// answer the ids it returned, in order.
async fn discovery_search_ids(tool: &str, mut args: serde_json::Value) -> Vec<String> {
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    let service = build_minimal_tool_invocation_service().with_discovery_service(Arc::new(
        MixedTenantIndex {
            caller: tenant_a.as_str().to_string(),
        },
    ));
    let scope = consumer_tenant_scope(tenant_a);
    let context = discovery_search_context();
    let (result, id_key) = match tool {
        "aegis.agent.search" => (
            service
                .invoke_aegis_agent_search_tool(&mut args, &context, None, &scope)
                .await,
            "agent_id",
        ),
        "aegis.workflow.search" => (
            service
                .invoke_aegis_workflow_search_tool(&mut args, &context, None, &scope)
                .await,
            "workflow_id",
        ),
        other => panic!("no search tool {other}"),
    };
    let ToolInvocationResult::Direct(payload) = result.expect("the search answers") else {
        panic!("{tool} must answer directly");
    };
    payload["results"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|r| r[id_key].as_str().unwrap_or_default().to_string())
        .collect()
}

#[tokio::test]
async fn aegis_agent_search_with_status_and_no_templates_answers_only_the_callers_tenant() {
    let ids = discovery_search_ids(
        "aegis.agent.search",
        serde_json::json!({
            "query": "anything",
            "include_platform_templates": false,
            "status": "active",
            "labels": { "team": "x" },
        }),
    )
    .await;
    assert_eq!(ids, vec!["own-resource".to_string()]);
}

#[tokio::test]
async fn aegis_agent_search_with_templates_answers_the_callers_tenant_and_templates() {
    let ids = discovery_search_ids(
        "aegis.agent.search",
        serde_json::json!({ "query": "anything", "status": "active" }),
    )
    .await;
    assert_eq!(
        ids,
        vec!["own-resource".to_string(), "platform-template".to_string()]
    );
}

#[tokio::test]
async fn aegis_workflow_search_with_labels_and_no_templates_answers_only_the_callers_tenant() {
    let ids = discovery_search_ids(
        "aegis.workflow.search",
        serde_json::json!({
            "query": "anything",
            "include_platform_templates": false,
            "labels": { "team": "x" },
        }),
    )
    .await;
    assert_eq!(ids, vec!["own-resource".to_string()]);
}

#[tokio::test]
async fn aegis_workflow_search_with_templates_answers_the_callers_tenant_and_templates() {
    let ids = discovery_search_ids(
        "aegis.workflow.search",
        serde_json::json!({ "query": "anything", "labels": { "team": "x" } }),
    )
    .await;
    assert_eq!(
        ids,
        vec!["own-resource".to_string(), "platform-template".to_string()]
    );
}

// =============================================================================
// Regression tests — residual tenant-isolation leaks closed alongside ADR-097
// follow-up. Each test corresponds to one of the five leaks in
// `plans/close-residual-tenant-leaks.md`: handlers that previously took no
// `tenant_scope` argument and dispatched to the workflow control / agent
// activity ports without binding the caller's tenant. After the fix, every
// such handler routes through `enforce_tenant_arg` first and rejects any
// cross-tenant argument with `SealSessionError::TenantMismatch` (unless the
// caller is a `ServiceAccount`, per ADR-100 delegation).
// =============================================================================

#[tokio::test]
async fn aegis_agent_logs_rejects_cross_tenant_args() {
    let service = build_minimal_tool_invocation_service();
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    let scope = consumer_tenant_scope(tenant_a);
    let mut args = serde_json::json!({
        "agent_id": uuid::Uuid::new_v4().to_string(),
        "tenant_id": "u-other-user-sub",
    });

    let err = service
        .invoke_aegis_agent_logs_tool(&mut args, None, &scope)
        .await
        .expect_err("cross-tenant request must be rejected");

    assert!(
        matches!(err, SealSessionError::TenantMismatch { .. }),
        "expected TenantMismatch, got {err:?}"
    );
}

#[tokio::test]
async fn aegis_workflow_cancel_rejects_cross_tenant_args() {
    let service = build_minimal_tool_invocation_service();
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    let scope = consumer_tenant_scope(tenant_a);
    let mut args = serde_json::json!({
        "execution_id": uuid::Uuid::new_v4().to_string(),
        "tenant_id": "u-other-user-sub",
    });

    let err = service
        .invoke_aegis_workflow_cancel_tool(&mut args, &scope)
        .await
        .expect_err("cross-tenant request must be rejected");

    assert!(
        matches!(err, SealSessionError::TenantMismatch { .. }),
        "expected TenantMismatch, got {err:?}"
    );
}

#[tokio::test]
async fn aegis_workflow_signal_rejects_cross_tenant_args() {
    let service = build_minimal_tool_invocation_service();
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    let scope = consumer_tenant_scope(tenant_a);
    let mut args = serde_json::json!({
        "execution_id": uuid::Uuid::new_v4().to_string(),
        "response": "approved",
        "tenant_id": "u-other-user-sub",
    });

    let err = service
        .invoke_aegis_workflow_signal_tool(&mut args, None, &scope)
        .await
        .expect_err("cross-tenant request must be rejected");

    assert!(
        matches!(err, SealSessionError::TenantMismatch { .. }),
        "expected TenantMismatch, got {err:?}"
    );
}

/// Records each signal's `(response, feedback, answered_by)`, as the
/// daemon's port would forward it.
#[derive(Default)]
struct RecordedSignals(std::sync::Mutex<Vec<RecordedSignal>>);

/// One signal's `(response, feedback, answered_by)`.
type RecordedSignal = (String, Option<String>, Option<String>);

#[async_trait]
impl crate::application::ports::WorkflowExecutionControlPort for RecordedSignals {
    async fn cancel_workflow_execution(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Err("not exercised".into())
    }
    async fn signal_workflow_execution(
        &self,
        _: &TenantId,
        _: ExecutionId,
        response: &str,
        feedback: Option<&str>,
        answered_by: Option<&str>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.0.lock().unwrap().push((
            response.to_string(),
            feedback.map(str::to_string),
            answered_by.map(str::to_string),
        ));
        Ok(())
    }
    async fn remove_workflow_execution(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Err("not exercised".into())
    }
}

/// A gate answered through `aegis.workflow.signal` names who answered: the
/// person's sub, a service account's client id, or nobody.
#[tokio::test]
async fn aegis_workflow_signal_names_who_answered() {
    let tenant = TenantId::for_consumer_user("user-a-sub").unwrap();
    let person = crate::domain::iam::UserIdentity {
        sub: "user-a-sub".to_string(),
        realm_slug: "zaru-consumer".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: crate::domain::iam::IdentityKind::ConsumerUser {
            zaru_tier: crate::domain::iam::ZaruTier::Free,
            tenant_id: tenant.clone(),
        },
    };
    let service_account = crate::domain::iam::UserIdentity {
        sub: "service-account-sub".to_string(),
        realm_slug: "aegis-system".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: crate::domain::iam::IdentityKind::ServiceAccount {
            client_id: "the-client".to_string(),
        },
    };
    for (identity, expected) in [
        (Some(&person), Some("user-a-sub")),
        (Some(&service_account), Some("the-client")),
        (None, None),
    ] {
        let signals = Arc::new(RecordedSignals::default());
        let service = build_minimal_tool_invocation_service()
            .with_workflow_execution_control(signals.clone());
        let scope = consumer_tenant_scope(tenant.clone());
        let mut args = serde_json::json!({
            "execution_id": uuid::Uuid::new_v4().to_string(),
            "response": "yes",
            "feedback": "their words",
        });

        let answer = service
            .invoke_aegis_workflow_signal_tool(&mut args, identity, &scope)
            .await
            .unwrap();

        assert!(
            matches!(&answer, ToolInvocationResult::Direct(value) if value["signalled"] == serde_json::json!(true)),
            "the signal was not sent: {answer:?}"
        );
        assert_eq!(
            *signals.0.lock().unwrap(),
            vec![(
                "yes".to_string(),
                Some("their words".to_string()),
                expected.map(str::to_string),
            )],
            "the signal does not name its answerer as {expected:?}"
        );
    }
}

/// Records each run a cancel reached.
#[derive(Default)]
struct RecordedCancels(std::sync::Mutex<Vec<ExecutionId>>);

#[async_trait]
impl crate::application::ports::WorkflowExecutionControlPort for RecordedCancels {
    async fn cancel_workflow_execution(
        &self,
        _: &TenantId,
        execution_id: ExecutionId,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.0.lock().unwrap().push(execution_id);
        Ok(())
    }
    async fn signal_workflow_execution(
        &self,
        _: &TenantId,
        _: ExecutionId,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Err("not exercised".into())
    }
    async fn remove_workflow_execution(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Err("not exercised".into())
    }
}

/// A workload cancels only a run its own binding started (AEGIS ADR-140,
/// Update of 2026-12-23 (2)). Any other run of its tenant is answered as one
/// that does not exist: a person's, a schedule's, and another binding's of the
/// same issuer, whose subject is the same.
#[tokio::test]
async fn a_workload_cancels_only_the_runs_its_own_binding_started() {
    use crate::domain::workload_identity_exchange::{MachineTokenBinding, WorkloadInitiator};
    let tenant = TenantId::for_consumer_user("user-a-sub").unwrap();
    let issuer = uuid::Uuid::new_v4();
    let workload = |binding: uuid::Uuid, revision: i64| WorkloadInitiator {
        binding: MachineTokenBinding {
            id: binding,
            revision,
        },
        issuer,
        src: serde_json::json!({}),
    };
    let binding = uuid::Uuid::new_v4();
    let caller = workload(binding, 2);
    let subject = caller.subject(&tenant);
    let kind = caller.identity(&subject, &tenant).identity_kind;
    // A session names its workload; an agent such a session started directly
    // is recorded with the workload's kind alone.
    let scopes = [
        crate::domain::iam::TenantScope::new(tenant.clone(), kind.clone())
            .with_workload(Some(caller)),
        crate::domain::iam::TenantScope::new(tenant.clone(), kind),
    ];

    for scope in &scopes {
        for (whose, starter, initiator, cancelled) in [
            ("its own", Some(&subject), Some(workload(binding, 1)), true),
            (
                "another binding's",
                Some(&subject),
                Some(workload(uuid::Uuid::new_v4(), 1)),
                false,
            ),
            ("a person's", Some(&"user-a-sub".to_string()), None, false),
            ("a schedule's", None, None, false),
        ] {
            let mut run = crate::domain::workflow::WorkflowExecution::new(
                &build_test_workflow("ci"),
                ExecutionId::new(),
                serde_json::json!({}),
                "zaru-business".to_string(),
            );
            run.initiating_user_sub = starter.cloned();
            run.workload_initiator = initiator;
            let runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
            runs.save_for_tenant(&tenant, &run).await.expect("saved");
            let cancels = Arc::new(RecordedCancels::default());
            let service = build_minimal_tool_invocation_service()
                .with_workflow_execution_repo(runs)
                .with_workflow_execution_control(cancels.clone());
            let mut answers = Vec::new();
            for id in [run.id, ExecutionId::new()] {
                let mut args = serde_json::json!({ "execution_id": id.to_string() });
                let answer = service
                    .invoke_aegis_workflow_cancel_tool(&mut args, scope)
                    .await
                    .expect("answered");
                let ToolInvocationResult::Direct(answer) = answer else {
                    panic!("expected a direct answer, got {answer:?}");
                };
                answers.push(answer.to_string().replace(&id.to_string(), "<id>"));
            }

            let reached = cancels.0.lock().unwrap().clone();
            let expected = if cancelled { vec![run.id] } else { vec![] };
            assert_eq!(reached, expected, "{whose}: {answers:?}");
            // `answers[1]` is for a run that does not exist.
            let unknown = answers[0] == answers[1];
            assert_eq!(unknown, !cancelled, "{whose}: {answers:?}");
        }
    }
}

/// A Human gate is answered by the person who started the run, or by an
/// operator (security W93): in a team tenant several people share, another
/// member's `aegis.workflow.signal` is answered as a run it cannot see, and
/// no signal reaches the run.
#[tokio::test]
async fn aegis_workflow_signal_answers_only_the_runs_starter_or_an_operator() {
    let team = TenantId::from_realm_slug(format!("t-{}", uuid::Uuid::new_v4())).unwrap();
    let member = |sub: &str| crate::domain::iam::UserIdentity {
        sub: sub.to_string(),
        realm_slug: "zaru-consumer".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: crate::domain::iam::IdentityKind::ConsumerUser {
            zaru_tier: crate::domain::iam::ZaruTier::Pro,
            tenant_id: TenantId::for_consumer_user(sub).unwrap(),
        },
    };
    let member_a = member("member-a-sub");
    let member_b = member("member-b-sub");
    let operator_kind = crate::domain::iam::IdentityKind::Operator {
        aegis_role: crate::domain::iam::AegisRole::Operator,
    };
    let operator = crate::domain::iam::UserIdentity {
        sub: "operator-sub".to_string(),
        realm_slug: "aegis-system".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: operator_kind.clone(),
    };
    let member_scope = || {
        crate::domain::iam::TenantScope::new(
            team.clone(),
            crate::domain::iam::IdentityKind::ConsumerUser {
                zaru_tier: crate::domain::iam::ZaruTier::Pro,
                tenant_id: team.clone(),
            },
        )
    };

    for (who, identity, scope, delivered) in [
        ("another member", &member_b, member_scope(), false),
        ("the run's starter", &member_a, member_scope(), true),
        (
            "an operator",
            &operator,
            crate::domain::iam::TenantScope::new(team.clone(), operator_kind.clone()),
            true,
        ),
    ] {
        let executions = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let workflow = build_test_workflow("gated");
        let mut execution = crate::domain::workflow::WorkflowExecution::new(
            &workflow,
            ExecutionId::new(),
            serde_json::json!({}),
            "member-a-sub".to_string(),
        );
        execution.initiating_user_sub = Some("member-a-sub".to_string());
        executions
            .save_for_tenant(&team, &execution)
            .await
            .expect("workflow execution should save");
        let signals = Arc::new(RecordedSignals::default());
        let service = build_minimal_tool_invocation_service()
            .with_workflow_execution_repo(executions)
            .with_workflow_execution_control(signals.clone());
        let mut args = serde_json::json!({
            "execution_id": execution.id.to_string(),
            "response": "approved",
        });

        let answer = service
            .invoke_aegis_workflow_signal_tool(&mut args, Some(identity), &scope)
            .await
            .unwrap();

        let ToolInvocationResult::Direct(value) = &answer else {
            panic!("{who}: the answer is not direct: {answer:?}");
        };
        assert_eq!(
            value["signalled"],
            serde_json::json!(delivered),
            "{who}: signalled is not {delivered}: {value}"
        );
        assert_eq!(
            signals.0.lock().unwrap().len(),
            usize::from(delivered),
            "{who}: the signals that reached the run are wrong"
        );
        if !delivered {
            assert_eq!(
                value["error"],
                serde_json::json!(format!("Workflow execution '{}' not found", execution.id)),
                "{who}: the refusal must read as a run it cannot see"
            );
        }
    }
}

/// Who manages a team: `manager-sub` alone.
struct OneTeamManager;

#[async_trait]
impl crate::application::workload_identity_service::TeamManagers for OneTeamManager {
    async fn manages(&self, _: &TenantId, user_sub: &str) -> anyhow::Result<bool> {
        Ok(user_sub == "manager-sub")
    }
}

/// A Human gate of a run a workload started is answered over
/// `aegis.workflow.signal` by the workspace's approvers, as the workload's
/// gated calls are: a team's manager, and not another member, who is
/// answered as for a run they cannot see.
#[tokio::test]
async fn aegis_workflow_signal_answers_a_workloads_run_for_the_teams_managers() {
    use crate::domain::workload_identity_exchange::{MachineTokenBinding, WorkloadInitiator};
    let team = TenantId::from_realm_slug(format!("t-{}", uuid::Uuid::new_v4())).unwrap();
    let workload = WorkloadInitiator {
        binding: MachineTokenBinding {
            id: uuid::Uuid::new_v4(),
            revision: 1,
        },
        issuer: uuid::Uuid::new_v4(),
        src: serde_json::json!({}),
    };
    for (sub, delivered) in [("manager-sub", true), ("member-sub", false)] {
        let kind = crate::domain::iam::IdentityKind::ConsumerUser {
            zaru_tier: crate::domain::iam::ZaruTier::Pro,
            tenant_id: TenantId::for_consumer_user(sub).unwrap(),
        };
        let caller = crate::domain::iam::UserIdentity {
            sub: sub.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: kind.clone(),
        };
        let mut run = crate::domain::workflow::WorkflowExecution::new(
            &build_test_workflow("gated"),
            ExecutionId::new(),
            serde_json::json!({}),
            "zaru-business".to_string(),
        );
        run.initiating_user_sub = Some(workload.subject(&team));
        run.workload_initiator = Some(workload.clone());
        let runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
        runs.save_for_tenant(&team, &run).await.expect("saved");
        let approvals = crate::application::tool_approval_service::ToolApprovalService::new(
            Arc::new(
                crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository::new(),
            ),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
        )
        .with_workload_approvers(Arc::new(
            crate::application::workload_identity_service::RegistryApprovers {
                managers: Arc::new(OneTeamManager),
            },
        ));
        let signals = Arc::new(RecordedSignals::default());
        let service = build_minimal_tool_invocation_service()
            .with_tool_approvals(Arc::new(approvals))
            .with_workflow_execution_repo(runs)
            .with_workflow_execution_control(signals.clone());
        let scope = crate::domain::iam::TenantScope::new(team.clone(), kind);
        let mut args = serde_json::json!({
            "execution_id": run.id.to_string(),
            "response": "yes",
        });

        let answer = service
            .invoke_aegis_workflow_signal_tool(&mut args, Some(&caller), &scope)
            .await
            .unwrap();

        let ToolInvocationResult::Direct(value) = &answer else {
            panic!("{sub}: the answer is not direct: {answer:?}");
        };
        assert_eq!(value["signalled"], serde_json::json!(delivered), "{value}");
        let sent: Vec<Option<String>> = signals
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(_, _, answered_by)| answered_by.clone())
            .collect();
        let expected = if delivered {
            vec![Some(sub.to_string())]
        } else {
            assert_eq!(
                value["error"],
                serde_json::json!(format!("Workflow execution '{}' not found", run.id))
            );
            vec![]
        };
        assert_eq!(sent, expected, "{sub}");
    }
}

/// The one execution a call is made in, or a store that does not answer.
struct CallingExecution {
    held: Option<Execution>,
}

#[async_trait]
impl ExecutionService for CallingExecution {
    async fn start_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<ExecutionId> {
        anyhow::bail!("not exercised")
    }
    async fn start_execution_with_id(
        &self,
        _: ExecutionId,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<ExecutionId> {
        anyhow::bail!("not exercised")
    }
    async fn start_child_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: ExecutionId,
    ) -> Result<ExecutionId> {
        anyhow::bail!("not exercised")
    }
    async fn get_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<Execution> {
        anyhow::bail!("not exercised")
    }
    async fn get_execution_unscoped(&self, id: ExecutionId) -> Result<Execution> {
        match &self.held {
            Some(execution) if execution.id == id => Ok(execution.clone()),
            Some(_) => anyhow::bail!("Execution not found"),
            None => Err(crate::domain::repository::RepositoryError::Database(
                "the store does not answer".to_string(),
            )
            .into()),
        }
    }
    async fn get_iterations_for_tenant(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> Result<Vec<Iteration>> {
        anyhow::bail!("not exercised")
    }
    async fn cancel_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn stream_execution(
        &self,
        _: ExecutionId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ExecutionEvent>> + Send>>> {
        anyhow::bail!("not exercised")
    }
    async fn stream_agent_events(
        &self,
        _: AgentId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<DomainEvent>> + Send>>> {
        anyhow::bail!("not exercised")
    }
    async fn list_executions_for_tenant(
        &self,
        _: &TenantId,
        _: Option<AgentId>,
        _: Option<crate::domain::workflow::WorkflowId>,
        _: usize,
        _: usize,
    ) -> Result<Vec<Execution>> {
        anyhow::bail!("not exercised")
    }
    async fn delete_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn record_llm_interaction(
        &self,
        _: ExecutionId,
        _: u8,
        _: crate::domain::execution::LlmInteraction,
    ) -> Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn store_iteration_trajectory(
        &self,
        _: ExecutionId,
        _: u8,
        _: Vec<crate::domain::execution::TrajectoryStep>,
    ) -> Result<()> {
        anyhow::bail!("not exercised")
    }
}

/// What `aegis.workflow.signal` answers the starter of a waiting run in a
/// call made in `calling`, and how many signals reached that run.
/// `calling_run`: the node also holds `calling` as a workflow run.
async fn gate_answered_in(
    calling: ExecutionId,
    executions: Option<CallingExecution>,
    calling_run: bool,
) -> (Value, usize) {
    const STARTER: &str = "user-a-sub";
    let tenant = TenantId::for_consumer_user(STARTER).unwrap();
    let runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
    let workflow = build_test_workflow("gated");
    let waiting = ExecutionId::new();
    let mut held = vec![waiting];
    if calling_run {
        held.push(calling);
    }
    for id in held {
        let mut run = crate::domain::workflow::WorkflowExecution::new(
            &workflow,
            id,
            serde_json::json!({}),
            STARTER.to_string(),
        );
        run.initiating_user_sub = Some(STARTER.to_string());
        runs.save_for_tenant(&tenant, &run)
            .await
            .expect("the run should save");
    }
    let signals = Arc::new(RecordedSignals::default());
    let mut service = build_minimal_tool_invocation_service()
        .with_workflow_execution_repo(runs)
        .with_workflow_execution_control(signals.clone());
    if let Some(executions) = executions {
        service.execution_service = Arc::new(executions);
    }
    let starter = crate::domain::iam::UserIdentity {
        sub: STARTER.to_string(),
        realm_slug: "zaru-consumer".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: crate::domain::iam::IdentityKind::ConsumerUser {
            zaru_tier: crate::domain::iam::ZaruTier::Free,
            tenant_id: tenant.clone(),
        },
    };
    let mut args = serde_json::json!({
        "execution_id": waiting.to_string(),
        "response": "approved",
    });
    let answer = service
        .try_dispatch_aegis_tool(
            "aegis.workflow.signal",
            &mut args,
            calling,
            AgentId::new(),
            0,
            &[],
            &make_security_context("zaru-free"),
            Some(&starter),
            &consumer_tenant_scope(tenant),
            None,
            None,
            &crate::domain::execution::ProfileChain::default(),
            None,
        )
        .await
        .expect("the tool is dispatched")
        .expect("the tool answers");
    let ToolInvocationResult::Direct(value) = &answer else {
        panic!("the answer is not direct: {answer:?}");
    };
    let sent = signals.0.lock().unwrap().len();
    (value.clone(), sent)
}

/// An execution of the waiting run's starter: a child of `parent`, if any.
fn starters_execution(parent: Option<&Execution>) -> Execution {
    let input = ExecutionInput {
        intent: None,
        input: serde_json::json!({}),
        workspace_volume_id: None,
        workspace_volume_mount_path: None,
        workspace_remote_path: None,
        workflow_execution_id: None,
        attachments: Vec::new(),
    };
    let mut execution = match parent {
        Some(parent) => {
            Execution::new_child(AgentId::new(), input, 1, parent).expect("within the depth limit")
        }
        None => Execution::new(AgentId::new(), input, 1, "zaru-free".to_string()),
    };
    execution.initiating_user_sub = Some("user-a-sub".to_string());
    execution
}

/// A Human gate is answered by its person (AEGIS ADR-141 CLAUSE-1158): a call
/// made in an execution or a run is told so, though it acts for the person
/// who started the waiting run, and the gate stays open.
#[tokio::test]
async fn aegis_workflow_signal_made_in_a_run_leaves_the_gate_to_its_person() {
    let agent = starters_execution(None);
    let child = starters_execution(Some(&agent));
    for (who, calling, held) in [
        ("an agent", agent.id, Some(agent.clone())),
        ("a child of an agent", child.id, Some(child.clone())),
        ("a workflow run", ExecutionId::new(), None),
    ] {
        let calling_run = held.is_none();
        let executions = held.map(|execution| CallingExecution {
            held: Some(execution),
        });
        let (answer, sent) = gate_answered_in(calling, executions, calling_run).await;
        assert_eq!(sent, 0, "{who}: a signal reached the run: {answer}");
        assert_eq!(answer["signalled"], serde_json::json!(false), "{who}");
        let error = answer["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("a person must answer"),
            "{who}: the answer does not say who answers the step: {answer}"
        );
    }
}

/// Where the call was made has to be known: a store that does not answer
/// leaves the gate open.
#[tokio::test]
async fn aegis_workflow_signal_leaves_the_gate_open_when_the_caller_cannot_be_read() {
    let unreadable = CallingExecution { held: None };
    let (answer, sent) = gate_answered_in(ExecutionId::new(), Some(unreadable), false).await;
    assert_eq!(sent, 0, "a signal reached the run: {answer}");
    assert_eq!(answer["signalled"], serde_json::json!(false));
    let error = answer["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("could not be read"),
        "the answer does not say why: {answer}"
    );
}

/// A person's own session has no execution record, and answers.
#[tokio::test]
async fn aegis_workflow_signal_made_in_a_persons_session_answers_the_gate() {
    let (answer, sent) = gate_answered_in(ExecutionId::new(), None, false).await;
    assert_eq!(answer["signalled"], serde_json::json!(true), "{answer}");
    assert_eq!(sent, 1);
}

#[tokio::test]
async fn aegis_workflow_remove_rejects_cross_tenant_args() {
    let service = build_minimal_tool_invocation_service();
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    let scope = consumer_tenant_scope(tenant_a);
    let mut args = serde_json::json!({
        "execution_id": uuid::Uuid::new_v4().to_string(),
        "tenant_id": "u-other-user-sub",
    });

    let err = service
        .invoke_aegis_workflow_remove_tool(&mut args, None, &scope)
        .await
        .expect_err("cross-tenant request must be rejected");

    assert!(
        matches!(err, SealSessionError::TenantMismatch { .. }),
        "expected TenantMismatch, got {err:?}"
    );
}

/// The daemon's removal, of runs that have not ended: it records each run it
/// is asked to remove, and refuses.
#[derive(Default)]
struct RunningRuns(std::sync::Mutex<Vec<ExecutionId>>);

#[async_trait]
impl crate::application::ports::WorkflowExecutionControlPort for RunningRuns {
    async fn cancel_workflow_execution(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Err("not exercised".into())
    }
    async fn signal_workflow_execution(
        &self,
        _: &TenantId,
        _: ExecutionId,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Err("not exercised".into())
    }
    async fn remove_workflow_execution(
        &self,
        _: &TenantId,
        execution_id: ExecutionId,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.0.lock().unwrap().push(execution_id);
        Err(crate::domain::execution::ExecutionError::NotEnded.into())
    }
}

/// Who asks a tool to remove a run `starter` started in the team `team`, the
/// scope they ask in, and whether they may.
fn removal_callers(
    team: &TenantId,
) -> Vec<(
    &'static str,
    Option<crate::domain::iam::UserIdentity>,
    crate::domain::iam::TenantScope,
    bool,
)> {
    use crate::domain::iam::tenant_scope::EscalationScope;
    use crate::domain::iam::{AegisRole, IdentityKind, TenantScope, UserIdentity, ZaruTier};
    let person = IdentityKind::ConsumerUser {
        zaru_tier: ZaruTier::Pro,
        tenant_id: team.clone(),
    };
    let operator = IdentityKind::Operator {
        aegis_role: AegisRole::Operator,
    };
    let reader = IdentityKind::Operator {
        aegis_role: AegisRole::Readonly,
    };
    let service = IdentityKind::ServiceAccount {
        client_id: "aegis-temporal-worker".to_string(),
    };
    let workload = IdentityKind::Workload {
        tenant_id: team.clone(),
        binding: uuid::Uuid::nil(),
        issuer: uuid::Uuid::nil(),
    };
    let caller = |sub: &str, kind: &IdentityKind| {
        let identity = UserIdentity {
            sub: sub.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: kind.clone(),
        };
        (Some(identity), TenantScope::new(team.clone(), kind.clone()))
    };
    let (starter, in_team) = caller("starter", &person);
    let (colleague, _) = caller("colleague", &person);
    let escalation = EscalationScope {
        aegis_role: AegisRole::Operator,
    };
    let escalated = in_team.clone().with_operator_escalation(escalation);
    let (operator, as_operator) = caller("operator", &operator);
    let (reader, as_reader) = caller("reader", &reader);
    let (service, as_service) = caller("service", &service);
    let (workload, as_workload) = caller("starter", &workload);
    vec![
        ("the starter", starter, in_team.clone(), true),
        ("another member", colleague.clone(), in_team.clone(), false),
        ("nobody", None, in_team, false),
        ("an escalated member", colleague, escalated, true),
        ("an operator", operator, as_operator, true),
        ("a read-only operator", reader, as_reader, false),
        ("a service account", service, as_service, true),
        ("a workload", workload, as_workload, false),
    ]
}

/// `aegis.workflow.remove` asks the right to the run first and whether it
/// has ended second: to a caller who may not remove it, a running run is one
/// that does not exist.
#[tokio::test]
async fn aegis_workflow_remove_tells_nobody_else_of_a_running_run() {
    let team = TenantId::from_realm_slug(format!("t-{}", uuid::Uuid::new_v4())).unwrap();
    for (who, identity, scope, may) in removal_callers(&team) {
        let mut run = crate::domain::workflow::WorkflowExecution::new(
            &build_test_workflow("ci"),
            ExecutionId::new(),
            serde_json::json!({}),
            "zaru-business".to_string(),
        );
        run.initiating_user_sub = Some("starter".to_string());
        run.status = ExecutionStatus::Running;
        let runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
        runs.save_for_tenant(&team, &run).await.expect("saved");
        let removals = Arc::new(RunningRuns::default());
        let service = build_minimal_tool_invocation_service()
            .with_workflow_execution_repo(runs)
            .with_workflow_execution_control(removals.clone());
        let mut answers = Vec::new();
        for id in [run.id, ExecutionId::new()] {
            let mut args = serde_json::json!({ "execution_id": id.to_string() });
            let answer = service
                .invoke_aegis_workflow_remove_tool(&mut args, identity.as_ref(), &scope)
                .await
                .expect("answered");
            let ToolInvocationResult::Direct(answer) = answer else {
                panic!("{who}: expected a direct answer, got {answer:?}");
            };
            assert_eq!(answer["removed"], false, "{who}: {answer}");
            answers.push(answer.to_string().replace(&id.to_string(), "<id>"));
        }

        let reached = removals.0.lock().unwrap().clone();
        // `answers[1]` is for a run that does not exist.
        if may {
            assert_eq!(reached, vec![run.id], "{who}: {answers:?}");
            assert!(
                answers[0].contains("The run has not ended yet. Cancel it first."),
                "{who}: {answers:?}"
            );
        } else {
            assert!(reached.is_empty(), "{who}: {answers:?}");
            assert_eq!(answers[0], answers[1], "{who}");
        }
    }
}

/// `aegis.task.remove` too asks the right to the run first: a caller who may
/// not remove it never reaches the removal, and is answered as for a run
/// that does not exist.
#[tokio::test]
async fn aegis_task_remove_tells_nobody_else_of_a_running_run() {
    let team = TenantId::from_realm_slug(format!("t-{}", uuid::Uuid::new_v4())).unwrap();
    for (who, identity, scope, may) in removal_callers(&team) {
        let mut run = make_execution_with_tenant(team.clone());
        run.initiating_user_sub = Some("starter".to_string());
        run.start();
        let id = run.id;
        let runs = Arc::new(TenantScopedTaskExecutionService::new(team.clone(), run));
        let service = build_task_service_with(runs.clone());
        let mut answers = Vec::new();
        for id in [ExecutionId::new(), id] {
            *runs.delete_called.lock().unwrap() = None;
            let mut args = serde_json::json!({ "execution_id": id.to_string() });
            let answer = service
                .invoke_aegis_task_remove_tool(&mut args, identity.as_ref(), &scope)
                .await
                .expect("answered");
            let ToolInvocationResult::Direct(answer) = answer else {
                panic!("{who}: expected a direct answer, got {answer:?}");
            };
            answers.push(answer);
        }

        let reached = runs.delete_called.lock().unwrap().clone();
        // `answers[0]` is for a run that does not exist.
        assert_eq!(answers[0]["removed"], false, "{who}: {answers:?}");
        if may {
            assert_eq!(reached, Some((team.clone(), id)), "{who}: {answers:?}");
            assert_eq!(answers[1]["removed"], true, "{who}: {answers:?}");
        } else {
            assert_eq!(reached, None, "{who}: {answers:?}");
            assert_eq!(answers[1], answers[0], "{who}");
        }
    }
}

/// One ended agent run of `starter`, and who archived it.
struct OneEndedRun {
    team: TenantId,
    id: uuid::Uuid,
    archived_by: std::sync::Mutex<Vec<String>>,
}

#[async_trait]
impl crate::domain::run_archive::RunArchive for OneEndedRun {
    async fn find(
        &self,
        tenant_id: &TenantId,
        _: crate::domain::run_archive::RunKind,
        id: uuid::Uuid,
    ) -> Result<
        Option<crate::domain::run_archive::RunRecord>,
        crate::domain::repository::RepositoryError,
    > {
        let found = *tenant_id == self.team && id == self.id;
        Ok(found.then(|| crate::domain::run_archive::RunRecord {
            started_by: Some("starter".to_string()),
        }))
    }
    async fn set(
        &self,
        change: &crate::domain::run_archive::ArchiveChange,
    ) -> Result<crate::domain::run_archive::SetArchived, crate::domain::repository::RepositoryError>
    {
        self.archived_by.lock().unwrap().push(change.by.clone());
        Ok(crate::domain::run_archive::SetArchived::Done)
    }
    async fn list(
        &self,
        _: &TenantId,
        _: crate::domain::run_archive::RunKind,
        _: Option<&str>,
        _: usize,
        _: usize,
    ) -> Result<
        Vec<crate::domain::run_archive::ArchivedRun>,
        crate::domain::repository::RepositoryError,
    > {
        Ok(vec![crate::domain::run_archive::ArchivedRun {
            execution_id: self.id,
            target_id: uuid::Uuid::nil(),
            status: "completed".to_string(),
            started_at: chrono::Utc::now(),
            started_by: Some("starter".to_string()),
            archived_at: chrono::Utc::now(),
            archived_by: Some("starter".to_string()),
        }])
    }
}

struct NobodyManages;

#[async_trait]
impl crate::domain::workspace_secrets::TeamRoles for NobodyManages {
    async fn is_owner_or_admin(&self, _: &TenantId, _: &str) -> Result<bool> {
        Ok(false)
    }
}

/// `aegis.task.archive` is for the person who started the run. Whoever else
/// sees the run is told who may; a workload, which sees none, is told that
/// there is no such run, and is listed none.
#[tokio::test]
async fn aegis_task_archive_is_the_starters_and_others_are_told_what_they_may_know() {
    let team = TenantId::from_realm_slug(format!("t-{}", uuid::Uuid::new_v4())).unwrap();
    for (who, identity, scope, _) in removal_callers(&team) {
        let runs = Arc::new(OneEndedRun {
            team: team.clone(),
            id: uuid::Uuid::new_v4(),
            archived_by: std::sync::Mutex::default(),
        });
        let archive = crate::application::run_archive_service::RunArchiveService::new(
            runs.clone(),
            Arc::new(NobodyManages),
        );
        let below = make_execution_with_tenant(team.clone());
        let service = build_task_service_with(Arc::new(TenantScopedTaskExecutionService::new(
            team.clone(),
            below,
        )))
        .with_run_archive(Arc::new(archive));

        let mut args = serde_json::json!({ "execution_id": runs.id.to_string() });
        let answer = service
            .invoke_run_archive_tool(
                "aegis.task.archive",
                &mut args,
                ExecutionId::new(),
                identity.as_ref(),
                &scope,
            )
            .await;
        let archived_by = runs.archived_by.lock().unwrap().clone();
        let refused = match who {
            "the starter" => None,
            "nobody" => Some("this call names none"),
            "a workload" => Some("This workspace has no such run."),
            _ => Some("Only the person who started the run"),
        };
        match refused {
            None => {
                assert!(answer.is_ok(), "{who}: {answer:?}");
                assert_eq!(archived_by, ["starter"], "{who}");
            }
            Some(words) => {
                let told = answer.expect_err(who).to_string();
                assert!(told.contains(words), "{who}: {told}");
                assert!(archived_by.is_empty(), "{who}");
            }
        }

        let mut args = serde_json::json!({ "archived": true });
        let listed = service
            .invoke_archived_runs_tool("aegis.task.list", &mut args, identity.as_ref(), &scope)
            .await
            .expect("answered");
        let ToolInvocationResult::Direct(listed) = listed else {
            panic!("{who}: expected a direct answer, got {listed:?}");
        };
        let shown = if matches!(who, "nobody" | "a workload") {
            0
        } else {
            1
        };
        assert_eq!(listed["count"], shown, "{who}: {listed}");
    }
}

// =============================================================================
// Regression coverage: list responses surface a derived `summary` from intent.
// =============================================================================

/// `ExecutionService` stub that returns a fixed list from `list_executions`.
struct CannedListExecutionService {
    executions: Vec<Execution>,
}

#[async_trait]
impl ExecutionService for CannedListExecutionService {
    async fn start_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<ExecutionId> {
        anyhow::bail!("not exercised")
    }
    async fn start_execution_with_id(
        &self,
        execution_id: ExecutionId,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<ExecutionId> {
        Ok(execution_id)
    }
    async fn start_child_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: ExecutionId,
    ) -> Result<ExecutionId> {
        anyhow::bail!("not exercised")
    }
    async fn get_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<Execution> {
        anyhow::bail!("not exercised")
    }
    async fn get_execution_unscoped(&self, _: ExecutionId) -> Result<Execution> {
        anyhow::bail!("not exercised")
    }
    async fn get_iterations_for_tenant(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> Result<Vec<Iteration>> {
        anyhow::bail!("not exercised")
    }
    async fn cancel_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn stream_execution(
        &self,
        _: ExecutionId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ExecutionEvent>> + Send>>> {
        anyhow::bail!("not exercised")
    }
    async fn stream_agent_events(
        &self,
        _: AgentId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<DomainEvent>> + Send>>> {
        anyhow::bail!("not exercised")
    }
    async fn list_executions_for_tenant(
        &self,
        _: &TenantId,
        _: Option<AgentId>,
        _: Option<crate::domain::workflow::WorkflowId>,
        _: usize,
        _: usize,
    ) -> Result<Vec<Execution>> {
        Ok(self.executions.clone())
    }
    async fn delete_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn record_llm_interaction(
        &self,
        _: ExecutionId,
        _: u8,
        _: crate::domain::execution::LlmInteraction,
    ) -> Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn store_iteration_trajectory(
        &self,
        _: ExecutionId,
        _: u8,
        _: Vec<crate::domain::execution::TrajectoryStep>,
    ) -> Result<()> {
        anyhow::bail!("not exercised")
    }
}

fn build_task_list_service_with_executions(executions: Vec<Execution>) -> ToolInvocationService {
    let router = Arc::new(ToolRouter::new(vec![]));
    let middleware = Arc::new(SealMiddleware::new());
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(TestAgentLifecycleService),
        Arc::new(CannedListExecutionService { executions }),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    )
}

fn make_task_execution_with_intent(intent: Option<String>) -> Execution {
    Execution::new(
        AgentId::new(),
        ExecutionInput {
            intent,
            input: serde_json::json!({}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        },
        3,
        "aegis-system-operator".to_string(),
    )
}

async fn invoke_task_list(service: &ToolInvocationService) -> Value {
    let mut args = serde_json::json!({});
    let result = service
        .invoke_aegis_task_list_tool(&mut args, None, &test_tenant_scope())
        .await
        .expect("task list should return a result");
    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };
    payload
}

#[tokio::test]
async fn aegis_task_list_emits_summary_from_intent() {
    let exec =
        make_task_execution_with_intent(Some("Generate a Satisfactory beginner guide".to_string()));
    let service = build_task_list_service_with_executions(vec![exec]);
    let payload = invoke_task_list(&service).await;
    assert_eq!(payload["tool"], "aegis.task.list");
    assert_eq!(payload["count"], 1);
    assert_eq!(
        payload["executions"][0]["summary"],
        "Generate a Satisfactory beginner guide"
    );
}

#[tokio::test]
async fn aegis_task_list_emits_null_summary_when_intent_missing() {
    let exec = make_task_execution_with_intent(None);
    let service = build_task_list_service_with_executions(vec![exec]);
    let payload = invoke_task_list(&service).await;
    let summary = &payload["executions"][0]["summary"];
    assert!(
        summary.is_null(),
        "summary must serialize as Value::Null when intent is missing, got {summary:?}"
    );
    assert!(
        payload["executions"][0]
            .as_object()
            .expect("execution entry is an object")
            .contains_key("summary"),
        "summary key must be present in the response item"
    );
}

#[tokio::test]
async fn aegis_task_list_truncates_long_intent_to_160_chars() {
    let long_intent: String = "a".repeat(500);
    let exec = make_task_execution_with_intent(Some(long_intent));
    let service = build_task_list_service_with_executions(vec![exec]);
    let payload = invoke_task_list(&service).await;
    let summary = payload["executions"][0]["summary"]
        .as_str()
        .expect("summary should be a string");
    assert_eq!(
        summary.chars().count(),
        161,
        "summary char count should be 160 source chars + trailing ellipsis"
    );
    assert!(
        summary.ends_with('…'),
        "truncated summary must end with the ellipsis marker"
    );
}

#[tokio::test]
async fn aegis_task_list_collapses_whitespace_in_summary() {
    let exec = make_task_execution_with_intent(Some("  hello\n\n  world\t  ".to_string()));
    let service = build_task_list_service_with_executions(vec![exec]);
    let payload = invoke_task_list(&service).await;
    assert_eq!(payload["executions"][0]["summary"], "hello world");
}

/// REGRESSION: `aegis.task.list` summary MUST reflect the caller's
/// per-call intent (e.g. "Generate a Satisfactory beginner guide"), not
/// the agent manifest's static `task.instruction` (e.g. "You are an AEGIS
/// task monitoring agent…"). Previously `prepare_execution_input`
/// overwrote `Execution.input.intent` with the rendered Handlebars prompt
/// — which prepends `{{instruction}}` — so every execution by the same
/// agent surfaced the same manifest text as its summary regardless of
/// what the user actually asked for.
#[tokio::test]
async fn aegis_task_list_summary_reflects_caller_intent_not_manifest() {
    let caller_intent = "Generate a Satisfactory beginner guide";
    let exec = make_task_execution_with_intent(Some(caller_intent.to_string()));
    let service = build_task_list_service_with_executions(vec![exec]);
    let payload = invoke_task_list(&service).await;

    let summary = payload["executions"][0]["summary"]
        .as_str()
        .expect("summary must be present and stringy");
    assert_eq!(
        summary, caller_intent,
        "summary must mirror caller's per-call intent verbatim"
    );
    // Negative assertion: the failure mode we're guarding against is the
    // manifest instruction text bleeding into the summary.
    assert!(
        !summary.contains("You are an AEGIS task monitoring agent"),
        "summary must not contain the agent's manifest instruction text, got: {summary}"
    );
    assert!(
        !summary.contains("You evaluate outputs from agent generation flows"),
        "summary must not contain a judge-agent manifest instruction, got: {summary}"
    );
}

/// REGRESSION: `aegis.task.list` MUST surface `ended_at`, `tenant_id`, and
/// `iteration_count` on every execution entry alongside the previously
/// emitted fields. Operators rely on these fields to render duration,
/// disambiguate cross-tenant rows in admin views, and gate UI actions on
/// progress without an extra `aegis.task.status` round trip.
///
/// In-progress executions surface `ended_at: null`; completed executions
/// surface a concrete RFC3339 timestamp. `iteration_count` matches the
/// number of attempted iterations on the execution at list time.
#[tokio::test]
async fn aegis_task_list_emits_ended_at_tenant_id_and_iteration_count() {
    use crate::domain::tenant::TenantId;

    let mut in_progress = make_task_execution_with_intent(Some("in-progress task".to_string()));
    in_progress.tenant_id = TenantId::consumer();
    in_progress.start();
    in_progress
        .start_iteration("first attempt".to_string())
        .expect("start iteration");
    // Leave the iteration running and the execution un-completed so
    // ended_at remains None on the wire.

    let mut completed = make_task_execution_with_intent(Some("completed task".to_string()));
    completed.tenant_id = TenantId::consumer();
    completed.start();
    completed
        .start_iteration("first attempt".to_string())
        .expect("start iteration");
    completed.complete_iteration("done".to_string());
    completed
        .start_iteration("second attempt".to_string())
        .expect("start iteration 2");
    completed.complete_iteration("done again".to_string());
    completed.complete();

    let service =
        build_task_list_service_with_executions(vec![in_progress.clone(), completed.clone()]);
    let payload = invoke_task_list(&service).await;
    let entries = payload["executions"]
        .as_array()
        .expect("executions array present");
    assert_eq!(entries.len(), 2);

    // Every entry must carry the new fields as keys, even when nullable.
    for entry in entries {
        let obj = entry.as_object().expect("entry is an object");
        assert!(obj.contains_key("ended_at"), "ended_at key must be present");
        assert!(
            obj.contains_key("tenant_id"),
            "tenant_id key must be present"
        );
        assert!(
            obj.contains_key("iteration_count"),
            "iteration_count key must be present"
        );
    }

    // In-progress execution: ended_at null, iteration_count = 1.
    let in_progress_entry = entries
        .iter()
        .find(|e| e["id"] == serde_json::json!(in_progress.id.0.to_string()))
        .expect("in-progress entry");
    assert!(
        in_progress_entry["ended_at"].is_null(),
        "in-progress ended_at must serialize as null, got {:?}",
        in_progress_entry["ended_at"]
    );
    assert_eq!(in_progress_entry["iteration_count"], 1);
    assert_eq!(
        in_progress_entry["tenant_id"],
        serde_json::json!(TenantId::consumer().as_str())
    );

    // Completed execution: ended_at populated, iteration_count = 2.
    let completed_entry = entries
        .iter()
        .find(|e| e["id"] == serde_json::json!(completed.id.0.to_string()))
        .expect("completed entry");
    assert!(
        completed_entry["ended_at"].is_string(),
        "completed ended_at must serialize as an RFC3339 string, got {:?}",
        completed_entry["ended_at"]
    );
    assert_eq!(completed_entry["iteration_count"], 2);
    assert_eq!(
        completed_entry["tenant_id"],
        serde_json::json!(TenantId::consumer().as_str())
    );
}

/// A page of `aegis.task.list` holds at most 200 executions, whatever
/// `limit` asks, and says where the next page begins.
#[tokio::test]
async fn aegis_task_list_answers_a_page_and_where_the_next_begins() {
    let executions: Vec<Execution> = (0..250)
        .map(|_| make_task_execution_with_intent(Some("work".to_string())))
        .collect();
    let service = build_task_list_service_with_executions(executions);
    let mut args = serde_json::json!({ "limit": 10_000 });
    let result = service
        .invoke_aegis_task_list_tool(&mut args, None, &test_tenant_scope())
        .await
        .expect("task list should return a result");
    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };
    assert_eq!(payload["count"], 200, "a page holds at most 200 executions");
    assert_eq!(payload["limit"], 200, "the page says its own limit");
    assert_eq!(payload["offset"], 0);
    assert_eq!(payload["next_offset"], 200, "the next page begins at 200");
}

/// The last page of `aegis.task.list` names no next one.
#[tokio::test]
async fn aegis_task_lists_last_page_names_no_next_one() {
    let exec = make_task_execution_with_intent(Some("work".to_string()));
    let service = build_task_list_service_with_executions(vec![exec]);
    let payload = invoke_task_list(&service).await;
    assert_eq!(payload["count"], 1);
    assert_eq!(payload.get("next_offset"), Some(&Value::Null));
}

/// `aegis.workflow.executions.list` says on its last page that there is no
/// next one.
#[tokio::test]
async fn aegis_workflow_execution_lists_last_page_names_no_next_one() {
    let (service, _) =
        build_workflow_list_service_with_input(serde_json::json!({"intent": "work"})).await;
    let mut args = serde_json::json!({ "limit": 1 });
    let result = service
        .invoke_aegis_workflow_execution_list_tool(&mut args, &test_tenant_scope())
        .await
        .expect("workflow execution list should return a result");
    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct list payload");
    };
    assert_eq!(payload["limit"], 1);
    assert_eq!(payload.get("next_offset"), Some(&Value::Null));
}

/// A page of the active runs holds none that has ended and says where the
/// next one begins; each row says where its run came from.
#[tokio::test]
async fn aegis_workflow_execution_list_pages_the_active_runs_with_their_origin() {
    use crate::domain::execution::ExecutionStatus;
    let mut ids = Vec::new();
    let (service, workflow_id) = build_workflow_list_service_with_runs(|workflow| {
        let from_carbon = serde_json::json!({
            "password": "not for the list",
            "carbon_pipeline": {"run_id": "r-1", "tree": "repos/app", "revision_id": 42}
        });
        let runs: Vec<_> = [
            (ExecutionStatus::Running, from_carbon),
            (ExecutionStatus::Completed, serde_json::json!({})),
            (ExecutionStatus::Pending, serde_json::json!({})),
            (ExecutionStatus::Failed, serde_json::json!({})),
            (ExecutionStatus::Running, serde_json::json!({})),
        ]
        .into_iter()
        .enumerate()
        .map(|(at, (status, input))| {
            let mut run = crate::domain::workflow::WorkflowExecution::new(
                workflow,
                ExecutionId::new(),
                input,
                "aegis-system-operator".to_string(),
            );
            run.status = status;
            run.started_at -= chrono::Duration::minutes(at as i64);
            run
        })
        .collect();
        ids.extend(runs.iter().map(|run| run.id.to_string()));
        runs
    })
    .await;
    for workflow in [None, Some(workflow_id.to_string())] {
        for (offset, expected, next) in [
            (0, vec![&ids[0], &ids[2]], serde_json::json!(2)),
            (2, vec![&ids[4]], Value::Null),
        ] {
            let mut args = serde_json::json!({ "active": true, "limit": 2, "offset": offset });
            if let Some(workflow) = &workflow {
                args["workflow_id"] = serde_json::json!(workflow);
            }
            let result = service
                .invoke_aegis_workflow_execution_list_tool(&mut args, &test_tenant_scope())
                .await
                .expect("the active runs should be listed");
            let ToolInvocationResult::Direct(payload) = result else {
                panic!("expected direct list payload");
            };
            let rows = payload["executions"].as_array().expect("rows");
            let listed: Vec<&str> = rows
                .iter()
                .map(|row| row["execution_id"].as_str().expect("an id"))
                .collect();
            assert_eq!(listed, expected, "offset {offset}");
            assert_eq!(payload.get("next_offset"), Some(&next), "offset {offset}");
            let origin = if offset == 0 {
                serde_json::json!({
                    "kind": "carbon_forge", "run_id": "r-1", "tree": "repos/app", "revision": 42
                })
            } else {
                serde_json::json!({"kind": "other"})
            };
            assert_eq!(rows[0]["origin"], origin);
            assert!(!payload.to_string().contains("not for the list"));
        }
    }
}

async fn build_workflow_list_service_with_input(
    input_params: serde_json::Value,
) -> (ToolInvocationService, crate::domain::workflow::WorkflowId) {
    build_workflow_list_service_with_runs(|workflow| {
        vec![crate::domain::workflow::WorkflowExecution::new(
            workflow,
            ExecutionId::new(),
            input_params,
            "aegis-system-operator".to_string(),
        )]
    })
    .await
}

/// A service whose store holds one workflow and the runs `runs` makes of it.
async fn build_workflow_list_service_with_runs(
    runs: impl FnOnce(
        &crate::domain::workflow::Workflow,
    ) -> Vec<crate::domain::workflow::WorkflowExecution>,
) -> (ToolInvocationService, crate::domain::workflow::WorkflowId) {
    let router = Arc::new(ToolRouter::new(vec![]));
    let middleware = Arc::new(SealMiddleware::new());
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    let workflow_repo = Arc::new(InMemoryWorkflowRepository::new());
    let workflow_execution_repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
    let tenant_id = TenantId::default();
    let workflow = build_test_workflow("summary-list");
    workflow_repo
        .save_for_tenant(&tenant_id, &workflow)
        .await
        .expect("workflow should save");

    let workflow_id = workflow.id;
    for execution in runs(&workflow) {
        workflow_execution_repo
            .save_for_tenant(&tenant_id, &execution)
            .await
            .expect("workflow execution should save");
    }

    let service = ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(TestAgentLifecycleService),
        Arc::new(TestExecutionService),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    )
    .with_workflow_repository(workflow_repo)
    .with_workflow_execution_repo(workflow_execution_repo);

    (service, workflow_id)
}

#[tokio::test]
async fn aegis_workflow_execution_list_emits_summary_from_input_intent() {
    let (service, workflow_id) = build_workflow_list_service_with_input(
        serde_json::json!({"intent": "Plan factory layout"}),
    )
    .await;

    let mut args = serde_json::json!({ "workflow_id": workflow_id.to_string() });
    let result = service
        .invoke_aegis_workflow_execution_list_tool(&mut args, &test_tenant_scope())
        .await
        .expect("workflow execution list should return a result");
    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct list payload");
    };
    assert_eq!(payload["tool"], "aegis.workflow.executions.list");
    assert_eq!(payload["count"], 1);
    assert_eq!(payload["executions"][0]["summary"], "Plan factory layout");
}

#[tokio::test]
async fn aegis_workflow_execution_list_emits_null_summary_when_input_has_no_intent() {
    let (service, workflow_id) =
        build_workflow_list_service_with_input(serde_json::json!({"task": "demo"})).await;

    let mut args = serde_json::json!({ "workflow_id": workflow_id.to_string() });
    let result = service
        .invoke_aegis_workflow_execution_list_tool(&mut args, &test_tenant_scope())
        .await
        .expect("workflow execution list should return a result");
    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct list payload");
    };
    assert_eq!(payload["count"], 1);
    let summary = &payload["executions"][0]["summary"];
    assert!(
        summary.is_null(),
        "summary must serialize as Value::Null when input has no intent, got {summary:?}"
    );
    assert!(
        payload["executions"][0]
            .as_object()
            .expect("execution entry is an object")
            .contains_key("summary"),
        "summary key must be present in the response item"
    );
}

// =============================================================================
// Regression tests — `aegis.task.*` handlers must scope every query/mutation
// by the caller's authenticated tenant.
//
// Two distinct bug classes are exercised here:
//
//  1. `aegis.task.list` previously gated the args via `enforce_tenant_arg`
//     but then discarded the captured tenant and called the unscoped
//     `list_executions(agent_id, limit)`, which routed to
//     `list_executions_for_tenant(&TenantId::consumer(), ...)` — leaking
//     every consumer-tier execution across all callers.
//
//  2. `aegis.task.status / wait / logs / cancel / remove` had no tenant
//     gate at all and called the unscoped `*_unscoped` repository
//     methods directly. Any caller could read, cancel, or delete any
//     tenant's execution by guessing its UUID.
//
// The mocks below assert that the handlers now thread the caller's
// tenant into every repository call. The `_for_tenant` repository
// methods enforce ownership and return an `anyhow::Error` (surfaced as
// "Failed to fetch execution" / "Failed to cancel execution" /
// "Failed to remove execution" payload errors) when a foreign-tenant
// UUID is presented — these tests document the chosen semantics.
// =============================================================================

/// `ExecutionService` stub that owns a single seeded execution stamped
/// with a specific `TenantId`. All `_for_tenant` accessors enforce the
/// stored tenant and return `not found` for any other tenant — exactly
/// like the real `find_by_id_for_tenant` Postgres path. The capture
/// fields let us assert which tenant the handler actually queried with.
struct TenantScopedTaskExecutionService {
    stored_tenant: TenantId,
    execution: Execution,
    /// Further executions of the same tenant, for its reads and its lists.
    others: Vec<Execution>,
    cancel_called: std::sync::Mutex<Option<(TenantId, ExecutionId)>>,
    delete_called: std::sync::Mutex<Option<(TenantId, ExecutionId)>>,
    list_called_with: std::sync::Mutex<Option<TenantId>>,
    /// The runs below the execution that a cancel of it leaves going.
    left_below: std::sync::Mutex<Vec<ExecutionId>>,
}

impl TenantScopedTaskExecutionService {
    fn new(stored_tenant: TenantId, execution: Execution) -> Self {
        Self {
            stored_tenant,
            execution,
            others: Vec::new(),
            cancel_called: std::sync::Mutex::new(None),
            delete_called: std::sync::Mutex::new(None),
            list_called_with: std::sync::Mutex::new(None),
            left_below: std::sync::Mutex::default(),
        }
    }
}

#[async_trait]
impl ExecutionService for TenantScopedTaskExecutionService {
    async fn start_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<ExecutionId> {
        anyhow::bail!("not exercised")
    }
    async fn start_execution_with_id(
        &self,
        execution_id: ExecutionId,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<ExecutionId> {
        Ok(execution_id)
    }
    async fn start_child_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: ExecutionId,
    ) -> Result<ExecutionId> {
        anyhow::bail!("not exercised")
    }
    async fn get_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<Execution> {
        std::iter::once(&self.execution)
            .chain(&self.others)
            .find(|run| *tenant_id == self.stored_tenant && run.id == id)
            .cloned()
            // The words of `StandardExecutionService`.
            .ok_or_else(|| anyhow::anyhow!("Execution not found"))
    }
    /// The rows as `StandardExecutionService` answers them: its store's.
    async fn list_execution_rows(
        &self,
        of: &crate::domain::repository::ExecutionsOf,
        with_intent: bool,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<crate::domain::repository::ExecutionListRow>> {
        use crate::domain::repository::{ExecutionRepository, ExecutionsOf};
        if let ExecutionsOf::Tenant(tenant) = of {
            *self.list_called_with.lock().unwrap() = Some(tenant.clone());
        }
        let store = crate::infrastructure::repositories::InMemoryExecutionRepository::new();
        for run in std::iter::once(&self.execution).chain(&self.others) {
            store.save_for_tenant(&self.stored_tenant, run).await?;
        }
        Ok(store.list_rows(of, with_intent, limit, offset).await?)
    }
    async fn get_execution_unscoped(&self, _: ExecutionId) -> Result<Execution> {
        anyhow::bail!("get_execution_unscoped must not be reached from aegis.task.* handlers")
    }
    async fn get_iterations_for_tenant(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> Result<Vec<Iteration>> {
        anyhow::bail!("not exercised")
    }
    async fn cancel_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<()> {
        *self.cancel_called.lock().unwrap() = Some((tenant_id.clone(), id));
        if *tenant_id == self.stored_tenant && self.execution.id == id {
            let left = self.left_below.lock().unwrap().clone();
            if !left.is_empty() {
                return Err(crate::application::cluster::LeftBelow {
                    execution_id: id,
                    left,
                }
                .into());
            }
            Ok(())
        } else {
            anyhow::bail!("execution not found")
        }
    }
    async fn stream_execution(
        &self,
        _: ExecutionId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ExecutionEvent>> + Send>>> {
        anyhow::bail!("not exercised")
    }
    async fn stream_agent_events(
        &self,
        _: AgentId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<DomainEvent>> + Send>>> {
        anyhow::bail!("not exercised")
    }
    async fn list_executions_for_tenant(
        &self,
        tenant_id: &TenantId,
        _: Option<AgentId>,
        _: Option<crate::domain::workflow::WorkflowId>,
        _: usize,
        _: usize,
    ) -> Result<Vec<Execution>> {
        *self.list_called_with.lock().unwrap() = Some(tenant_id.clone());
        if *tenant_id == self.stored_tenant {
            Ok(vec![self.execution.clone()])
        } else {
            Ok(vec![])
        }
    }
    async fn delete_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<()> {
        *self.delete_called.lock().unwrap() = Some((tenant_id.clone(), id));
        if *tenant_id == self.stored_tenant && self.execution.id == id {
            Ok(())
        } else {
            anyhow::bail!("execution not found")
        }
    }
    async fn record_llm_interaction(
        &self,
        _: ExecutionId,
        _: u8,
        _: crate::domain::execution::LlmInteraction,
    ) -> Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn store_iteration_trajectory(
        &self,
        _: ExecutionId,
        _: u8,
        _: Vec<crate::domain::execution::TrajectoryStep>,
    ) -> Result<()> {
        anyhow::bail!("not exercised")
    }
}

fn make_execution_with_tenant(tenant_id: TenantId) -> Execution {
    let mut exec = Execution::new(
        AgentId::new(),
        ExecutionInput {
            intent: Some("regression seed".to_string()),
            input: serde_json::json!({}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        },
        3,
        "aegis-system-operator".to_string(),
    );
    exec.tenant_id = tenant_id;
    exec
}

fn build_task_service_with(
    execution_service: Arc<TenantScopedTaskExecutionService>,
) -> ToolInvocationService {
    let router = Arc::new(ToolRouter::new(vec![]));
    let middleware = Arc::new(SealMiddleware::new());
    let repo = Arc::new(InMemorySealSessionRepository::new());
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    ToolInvocationService::new(
        repo,
        security_context_repo,
        middleware,
        router,
        fsal,
        volume_registry,
        Arc::new(TestAgentLifecycleService),
        execution_service,
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    )
    .with_workflow_execution_repo(Arc::new(StubWorkflowExecutionRepository::default()))
}

/// Bug 1 — `aegis.task.list` regression: with EMPTY args (no `tenant_id`
/// supplied) the handler must invoke the repository with the caller's
/// authenticated tenant, NOT the global `TenantId::consumer()` singleton.
/// Before the fix this returned every consumer-tier execution.
#[tokio::test]
async fn aegis_task_list_returns_only_callers_tenant_executions() {
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    let tenant_b = TenantId::for_consumer_user("user-b-sub").unwrap();
    let exec_b = make_execution_with_tenant(tenant_b.clone());
    let svc = Arc::new(TenantScopedTaskExecutionService::new(
        tenant_b.clone(),
        exec_b,
    ));
    let service = build_task_service_with(svc.clone());

    // Caller authenticates as tenant_a, sends EMPTY args (no tenant_id).
    let scope = consumer_tenant_scope(tenant_a.clone());
    let mut args = serde_json::json!({});
    let result = service
        .invoke_aegis_task_list_tool(&mut args, Some(&calling_person("user-a-sub")), &scope)
        .await
        .expect("task.list with empty args must succeed");

    // The handler MUST query the repository with tenant_a (the caller's
    // authenticated tenant), not the global consumer singleton or tenant_b.
    let queried = svc
        .list_called_with
        .lock()
        .unwrap()
        .clone()
        .expect("list_executions_for_tenant must have been called");
    assert_eq!(
        queried, tenant_a,
        "handler invoked repo with {queried:?} instead of caller tenant {tenant_a:?}"
    );
    assert_ne!(
        queried,
        TenantId::consumer(),
        "handler must NOT fall back to TenantId::consumer() singleton"
    );

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };
    assert_eq!(payload["tool"], "aegis.task.list");
    // tenant_a owns no executions in the mock — the cross-tenant exec
    // belongs to tenant_b and must NOT appear in tenant_a's response.
    assert_eq!(payload["count"], 0, "tenant_a must not see tenant_b's exec");
}

/// Bug 2 — `aegis.task.status` regression: a caller in tenant A presenting
/// the UUID of an execution owned by tenant B must NOT receive that
/// execution. Before the fix the handler called `get_execution_unscoped`
/// and leaked it.
///
/// Semantics: the `_for_tenant` repository method returns
/// `Err(anyhow!("Execution not found"))` for cross-tenant access; the
/// handler surfaces this as `{"error": "Failed to get execution: ..."}`.
#[tokio::test]
async fn aegis_task_status_rejects_cross_tenant_execution_id() {
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    let tenant_b = TenantId::for_consumer_user("user-b-sub").unwrap();
    let exec_b = make_execution_with_tenant(tenant_b.clone());
    let exec_b_id = exec_b.id;
    let svc = Arc::new(TenantScopedTaskExecutionService::new(tenant_b, exec_b));
    let service = build_task_service_with(svc);

    let scope = consumer_tenant_scope(tenant_a);
    let mut args = serde_json::json!({ "execution_id": exec_b_id.0.to_string() });
    let result = service
        .invoke_aegis_task_status_tool(&mut args, Some(&calling_person("user-a-sub")), &scope)
        .await
        .expect("status tool returns a Direct payload (not an Err)");

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };
    assert_eq!(payload["tool"], "aegis.task.status");
    let err = payload["error"]
        .as_str()
        .expect("cross-tenant access must surface as a payload error");
    assert!(
        err.contains("Failed to get execution"),
        "expected NotFound surfaced as 'Failed to get execution', got {err}"
    );
    // Critically: NO leaked fields from the foreign-tenant execution.
    assert!(
        payload.get("agent_id").is_none(),
        "agent_id must not leak across tenants"
    );
    assert!(
        payload.get("status").is_none(),
        "status must not leak across tenants"
    );
}

/// aegis-architecture ITEM-616: `aegis.task.list` and `aegis.task.status` say
/// who started an execution, as the workflow tools do, and say so when its
/// record names nobody.
#[tokio::test]
async fn aegis_task_list_and_status_say_who_started_an_execution() {
    let tenant = TenantId::for_consumer_user("user-a-sub").unwrap();
    let mut a_persons = make_execution_with_tenant(tenant.clone());
    a_persons.initiating_user_sub = Some("user-a-sub".to_string());
    let nobodys = make_execution_with_tenant(tenant.clone());
    for (exec, kind, person) in [
        (a_persons, "person", Some("user-a-sub")),
        (nobodys, "unrecorded", None),
    ] {
        let starter = serde_json::json!({
            "kind": kind, "person": person, "carbon_user": null, "seat": null
        });
        let exec_id = exec.id;
        let svc = Arc::new(TenantScopedTaskExecutionService::new(tenant.clone(), exec));
        let service = build_task_service_with(svc);
        let scope = consumer_tenant_scope(tenant.clone());

        let listed = service
            .invoke_aegis_task_list_tool(
                &mut serde_json::json!({}),
                Some(&calling_person("user-a-sub")),
                &scope,
            )
            .await
            .expect("the list answers");
        let ToolInvocationResult::Direct(listed) = listed else {
            panic!("expected direct payload");
        };
        assert_eq!(listed["executions"][0]["started_by"], starter, "{listed}");

        let mut args = serde_json::json!({ "execution_id": exec_id.0.to_string() });
        let status = service
            .invoke_aegis_task_status_tool(&mut args, Some(&calling_person("user-a-sub")), &scope)
            .await
            .expect("the status answers");
        let ToolInvocationResult::Direct(status) = status else {
            panic!("expected direct payload");
        };
        assert_eq!(status["started_by"], starter, "{status}");
    }
}

/// What `tool` answers `caller` in `scope`, dispatched as a call is.
async fn task_tool_answer(
    service: &ToolInvocationService,
    tool: &str,
    mut args: Value,
    caller: Option<&crate::domain::iam::UserIdentity>,
    scope: &crate::domain::iam::TenantScope,
) -> Value {
    let answer = service
        .try_dispatch_aegis_tool(
            tool,
            &mut args,
            ExecutionId::new(),
            AgentId::new(),
            0,
            &[],
            &make_security_context("zaru-free"),
            caller,
            scope,
            None,
            None,
            &crate::domain::execution::ProfileChain::default(),
            None,
        )
        .await
        .expect("the tool is dispatched")
        .expect("the tool answers");
    let ToolInvocationResult::Direct(answer) = answer else {
        panic!("{tool}: the answer is not direct: {answer:?}");
    };
    answer
}

/// A run of `agent` that `person` started `minutes` ago and that has ended.
fn ended_run(tenant: &TenantId, agent: AgentId, minutes: i64, person: Option<&str>) -> Execution {
    let mut run = make_execution_with_tenant(tenant.clone());
    run.agent_id = agent;
    run.initiating_user_sub = person.map(str::to_string);
    run.start();
    run.start_iteration("act".to_string()).unwrap();
    run.complete_iteration("Done.".to_string());
    run.complete();
    run.started_at = chrono::Utc::now() - chrono::Duration::minutes(minutes);
    run
}

/// The ids on a page of `aegis.task.list`.
fn listed_ids(page: &Value) -> Vec<String> {
    page["executions"]
        .as_array()
        .unwrap_or_else(|| panic!("no executions: {page}"))
        .iter()
        .map(|row| row["id"].as_str().unwrap_or_default().to_string())
        .collect()
}

/// The task tools answer the runs their caller is shown, and any other run as
/// one that does not exist: in a company's own tenant a person's own; of a
/// workload those of its binding, wherever it is; and everybody's in a team,
/// in a person's own workspace, for a service account and for an operator.
#[tokio::test]
async fn the_task_tools_answer_the_runs_their_caller_is_shown() {
    use crate::domain::iam::{AegisRole, IdentityKind, TenantScope, UserIdentity, ZaruTier};
    use crate::domain::workload_identity_exchange::{MachineTokenBinding, WorkloadInitiator};

    const ADA: &str = "11110000-2222-4333-8444-555500001111";
    const BOB: &str = "22220000-2222-4333-8444-555500002222";
    let company = TenantId::from_realm_slug("acme").unwrap();
    let team = TenantId::new("t-3f2a9c1e-7b4d-4e8a-9c5f-1d2e3f4a5b6c").unwrap();
    let own = TenantId::for_consumer_user(ADA).unwrap();
    let initiator = WorkloadInitiator {
        binding: MachineTokenBinding {
            id: uuid::Uuid::new_v4(),
            revision: 1,
        },
        issuer: uuid::Uuid::new_v4(),
        src: serde_json::json!({}),
    };
    let operator = IdentityKind::Operator {
        aegis_role: AegisRole::Admin,
    };
    let machine = IdentityKind::ServiceAccount {
        client_id: "aegis-test".to_string(),
    };
    let plain = |tenant: &TenantId| {
        let kind = IdentityKind::ConsumerUser {
            zaru_tier: ZaruTier::Free,
            tenant_id: tenant.clone(),
        };
        TenantScope::new(tenant.clone(), kind)
    };
    let working = |tenant: &TenantId| plain(tenant).with_workload(Some(initiator.clone()));
    let as_machine = plain(&company).with_recorded_kind(Some(machine));
    let as_operator = TenantScope::new(company.clone(), operator);
    let every: [usize; 4] = [0, 1, 2, 3];

    // Who calls, in which scope, as which person, and the runs they are shown.
    for (who, scope, person, shown) in [
        ("a company's Ada", plain(&company), Some(ADA), &every[..1]),
        ("a company's Bob", plain(&company), Some(BOB), &every[1..2]),
        ("a company's nobody", plain(&company), None, &every[..0]),
        ("its workload", working(&company), Some("wi"), &every[2..3]),
        ("a service account", as_machine, Some(BOB), &every[..]),
        ("an operator", as_operator, Some(BOB), &every[..]),
        ("a team's Bob", plain(&team), Some(BOB), &every[..]),
        ("a team's nobody", plain(&team), None, &every[..]),
        (
            "a team's workload",
            working(&team),
            Some("wi"),
            &every[2..3],
        ),
        ("Ada at home", plain(&own), Some(ADA), &every[..]),
    ] {
        let tenant = &scope.authenticated_tenant;
        let agent = AgentId::new();
        let mut runs: Vec<Execution> = [Some(ADA), Some(BOB), Some("wi"), None]
            .into_iter()
            .zip(1..)
            .map(|(starter, minutes)| ended_run(tenant, agent, minutes, starter))
            .collect();
        runs[2].workload_initiator = Some(initiator.clone());
        let mut held = TenantScopedTaskExecutionService::new(tenant.clone(), runs[0].clone());
        held.others = runs[1..].to_vec();
        let service = build_task_service_with(Arc::new(held));

        let caller = person.map(|sub| UserIdentity {
            sub: sub.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: scope.identity_kind.clone(),
        });

        for tool in [
            "aegis.task.status",
            "aegis.task.wait",
            "aegis.agent.wait",
            "aegis.task.logs",
        ] {
            let nowhere = ExecutionId::new();
            let mut answers = Vec::new();
            for id in std::iter::once(nowhere).chain(runs.iter().map(|run| run.id)) {
                let args = serde_json::json!({ "execution_id": id.to_string() });
                let answer = task_tool_answer(&service, tool, args, caller.as_ref(), &scope).await;
                answers.push(answer.to_string().replace(&id.to_string(), "<id>"));
            }
            let missing = answers.remove(0);
            assert!(missing.contains("not found"), "{who}, {tool}: {missing}");
            for (at, answer) in answers.iter().enumerate() {
                if shown.contains(&at) {
                    let of_agent = answer.contains(&agent.0.to_string());
                    assert!(of_agent, "{who}, {tool}, run {at}: {answer}");
                } else {
                    assert_eq!(answer, &missing, "{who}, {tool}, run {at}");
                }
            }
        }

        let expected: Vec<String> = shown.iter().map(|at| runs[*at].id.to_string()).collect();
        for args in [
            serde_json::json!({}),
            serde_json::json!({ "agent_id": agent.0.to_string() }),
        ] {
            let tool = "aegis.task.list";
            let page = task_tool_answer(&service, tool, args, caller.as_ref(), &scope).await;
            assert_eq!(listed_ids(&page), expected, "{who}: {page}");
            assert_eq!(page["count"], expected.len(), "{who}: {page}");
        }
    }
}

/// A page of `aegis.task.list` is filled from the runs its caller is shown,
/// however many newer ones there are, and `next_offset` counts those alone.
#[tokio::test]
async fn a_page_of_the_task_list_is_filled_from_the_callers_runs() {
    let company = TenantId::from_realm_slug("acme").unwrap();
    let agent = AgentId::new();
    let mut runs: Vec<Execution> = (1..=25)
        .map(|minutes| ended_run(&company, agent, minutes, Some("bob")))
        .collect();
    let adas: Vec<Execution> = (26..=28)
        .map(|minutes| ended_run(&company, agent, minutes, Some("ada")))
        .collect();
    runs.extend(adas.iter().cloned());
    let mut held = TenantScopedTaskExecutionService::new(company.clone(), runs.remove(0));
    held.others = runs;
    let service = build_task_service_with(Arc::new(held));
    let scope = consumer_tenant_scope(company);
    let mut ada = calling_person("ada");
    ada.identity_kind = scope.identity_kind.clone();

    let ids: Vec<String> = adas.iter().map(|run| run.id.to_string()).collect();
    for (offset, expected, next) in [
        (0, &ids[..2], serde_json::json!(2)),
        (2, &ids[2..], Value::Null),
    ] {
        let args = serde_json::json!({ "limit": 2, "offset": offset });
        let page = task_tool_answer(&service, "aegis.task.list", args, Some(&ada), &scope).await;
        assert_eq!(listed_ids(&page), expected, "{page}");
        assert_eq!(page["next_offset"], next, "{page}");
    }
}

/// T11: `aegis.task.status` answers an undeclared produced file with
/// `declared: false`, beside a declared one answered without the key.
#[tokio::test]
async fn aegis_task_status_answers_an_undeclared_produced_file() {
    let tenant = TenantId::for_consumer_user("user-a-sub").unwrap();
    let mut exec = make_execution_with_tenant(tenant.clone());
    exec.start();
    exec.start_iteration("act".to_string()).unwrap();
    exec.complete_iteration("The itinerary is in /workspace/itinerary.md.".to_string());
    let file = |path: &str, declared: bool| crate::domain::execution::ProducedFile {
        path: path.to_string(),
        size_bytes: 19,
        content_type: "text/markdown".to_string(),
        volume_id: Some(crate::domain::shared_kernel::VolumeId::new()),
        path_in_volume: Some(path.trim_start_matches("/workspace").to_string()),
        declared,
    };
    let last = exec.iterations().last().map(|i| i.number).unwrap();
    exec.store_produced_files(
        last,
        vec![
            file("/workspace/report.md", true),
            file("/workspace/itinerary.md", false),
        ],
    )
    .unwrap();
    exec.complete();
    let exec_id = exec.id;
    let svc = Arc::new(TenantScopedTaskExecutionService::new(tenant.clone(), exec));
    let service = build_task_service_with(svc);

    let scope = consumer_tenant_scope(tenant);
    let mut args = serde_json::json!({ "execution_id": exec_id.0.to_string() });
    let result = service
        .invoke_aegis_task_status_tool(&mut args, Some(&calling_person("user-a-sub")), &scope)
        .await
        .expect("status tool returns a Direct payload");
    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };
    println!(
        "aegis.task.status produced_files {}",
        payload["produced_files"]
    );
    let expected = serde_json::json!([
        {"path": "/workspace/report.md", "size_bytes": 19, "content_type": "text/markdown"},
        {"path": "/workspace/itinerary.md", "size_bytes": 19, "content_type": "text/markdown", "declared": false}
    ]);
    assert_eq!(
        payload["produced_files"], expected,
        "aegis.task.status did not answer the undeclared file with declared: false"
    );
}

/// AEGIS ADR-141, Update of 2026-10-21, clause 15: `aegis.task.status` and
/// `aegis.task.wait` answered the last iteration's error, never the
/// execution's, so execution `1c86c074` answered `failed` with no reason.
/// They answer `error`, the execution's own reason, and `answer_rejected`.
const ENDED_AFTER_A_REJECTION: &str = "Execution ended after 1 try: the last attempt's \
    output was rejected: Validation score 0.00 below minimum 0.70: the reply answers none of \
    the questions; a further try does not fit: 666 s left under the 900 s bound, under the \
    780 s a try needs";

/// An execution whose one try answered and whose judge rejected the answer.
fn execution_rejected_by_its_judge(tenant: TenantId) -> Execution {
    let mut exec = make_execution_with_tenant(tenant);
    exec.start();
    exec.start_iteration("act".to_string()).unwrap();
    exec.complete_iteration("Dear Ana, thank you for your note.".to_string());
    exec.store_validation_results(
        1,
        crate::domain::validation::ValidationResults {
            system: None,
            output: None,
            semantic: Some(crate::domain::validation::SemanticValidationResult {
                success: false,
                score: 0.0,
                reasoning: "the reply answers none of the questions".to_string(),
            }),
            gradients: vec![],
            consensus: None,
            stopped: false,
        },
    )
    .unwrap();
    exec.fail(ENDED_AFTER_A_REJECTION.to_string());
    exec
}

/// An execution whose one try failed before it answered.
fn execution_whose_try_failed(tenant: TenantId) -> Execution {
    let mut exec = make_execution_with_tenant(tenant);
    exec.start();
    exec.start_iteration("act".to_string()).unwrap();
    exec.fail_iteration(crate::domain::execution::IterationError {
        message: "the container exited 1".to_string(),
        details: None,
    });
    exec.fail(
        "Max retries exceeded after 1 attempt; the last attempt failed: the container exited 1"
            .to_string(),
    );
    exec
}

/// Trigger (r): a failed execution answers `error` equal to
/// `Execution.error` on `aegis.task.status` and `aegis.task.wait`, and
/// `answer_rejected: true` after a judge's rejection of its answer, false
/// otherwise; the status stays `failed` and `last_output` the answer.
#[tokio::test]
async fn aegis_task_status_and_wait_answer_the_executions_error_and_a_rejected_answer() {
    let tenant = TenantId::for_consumer_user("user-a-sub").unwrap();
    let mut complaints = Vec::new();
    for (exec, rejected) in [
        (execution_rejected_by_its_judge(tenant.clone()), true),
        (execution_whose_try_failed(tenant.clone()), false),
    ] {
        let exec_id = exec.id;
        let expected_error = exec.error.clone();
        let expected_output = exec.iterations().last().and_then(|i| i.output.clone());
        let svc = Arc::new(TenantScopedTaskExecutionService::new(tenant.clone(), exec));
        let service = build_task_service_with(svc);
        let scope = consumer_tenant_scope(tenant.clone());

        let status = service
            .invoke_aegis_task_status_tool(
                &mut serde_json::json!({ "execution_id": exec_id.0.to_string() }),
                Some(&calling_person("user-a-sub")),
                &scope,
            )
            .await
            .expect("status tool returns a Direct payload");
        let wait = service
            .invoke_aegis_task_wait_tool(
                &mut serde_json::json!({
                    "execution_id": exec_id.0.to_string(),
                    "poll_interval_seconds": 1,
                    "timeout_seconds": 1,
                }),
                Some(&calling_person("user-a-sub")),
                &scope,
            )
            .await
            .expect("wait tool returns a Direct payload");
        for (tool, result) in [("aegis.task.status", status), ("aegis.task.wait", wait)] {
            let ToolInvocationResult::Direct(payload) = result else {
                panic!("expected direct payload");
            };
            if payload["error"].as_str() != expected_error.as_deref() {
                complaints.push(format!(
                    "{tool} answered error {}, expected {expected_error:?}",
                    payload["error"]
                ));
            }
            if payload["answer_rejected"] != serde_json::json!(rejected) {
                complaints.push(format!(
                    "{tool} answered answer_rejected {}, expected {rejected}",
                    payload["answer_rejected"]
                ));
            }
            if payload["status"] != "failed" {
                complaints.push(format!("{tool} answered status {}", payload["status"]));
            }
            if payload["last_output"].as_str() != expected_output.as_deref() {
                complaints.push(format!(
                    "{tool} answered last_output {}, expected {expected_output:?}",
                    payload["last_output"]
                ));
            }
        }
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// Bug 2 — `aegis.task.wait` regression: same as task.status, but for the
/// blocking-poll handler. The first poll must short-circuit on the
/// tenant-scoped lookup failure rather than entering the wait loop.
#[tokio::test]
async fn aegis_task_wait_rejects_cross_tenant_execution_id() {
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    let tenant_b = TenantId::for_consumer_user("user-b-sub").unwrap();
    let exec_b = make_execution_with_tenant(tenant_b.clone());
    let exec_b_id = exec_b.id;
    let svc = Arc::new(TenantScopedTaskExecutionService::new(tenant_b, exec_b));
    let service = build_task_service_with(svc);

    let scope = consumer_tenant_scope(tenant_a);
    let mut args = serde_json::json!({
        "execution_id": exec_b_id.0.to_string(),
        // Force a fast bail if the loop ever enters — it must not.
        "poll_interval_seconds": 1,
        "timeout_seconds": 1,
    });
    let result = service
        .invoke_aegis_task_wait_tool(&mut args, Some(&calling_person("user-a-sub")), &scope)
        .await
        .expect("wait tool returns a Direct payload");

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };
    assert_eq!(payload["tool"], "aegis.task.wait");
    let err = payload["error"]
        .as_str()
        .expect("cross-tenant access must surface as a payload error");
    assert!(
        err.contains("Failed to get execution"),
        "expected NotFound surfaced as 'Failed to get execution', got {err}"
    );
}

/// Bug 2 — `aegis.task.logs` regression: a caller in tenant A presenting
/// the UUID of an execution owned by tenant B must not receive any
/// execution metadata or events. The tenant gate is enforced via the
/// `get_execution_for_tenant` lookup before any events query fires.
#[tokio::test]
async fn aegis_task_logs_rejects_cross_tenant_execution_id() {
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    let tenant_b = TenantId::for_consumer_user("user-b-sub").unwrap();
    let exec_b = make_execution_with_tenant(tenant_b.clone());
    let exec_b_id = exec_b.id;
    let svc = Arc::new(TenantScopedTaskExecutionService::new(tenant_b, exec_b));
    let service = build_task_service_with(svc);

    let scope = consumer_tenant_scope(tenant_a);
    let mut args = serde_json::json!({ "execution_id": exec_b_id.0.to_string() });
    let result = service
        .invoke_aegis_task_logs_tool(&mut args, Some(&calling_person("user-a-sub")), &scope)
        .await
        .expect("logs tool returns a Direct payload");

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };
    assert_eq!(payload["tool"], "aegis.task.logs");
    let err = payload["error"]
        .as_str()
        .expect("cross-tenant access must surface as a payload error");
    assert!(
        err.contains("Failed to fetch execution"),
        "expected NotFound surfaced as 'Failed to fetch execution', got {err}"
    );
    assert!(
        payload.get("events").is_none(),
        "events must not leak across tenants"
    );
}

/// Bug 2 — `aegis.task.cancel` regression: a caller in tenant A must not
/// be able to cancel an execution owned by tenant B by guessing its
/// UUID. Asserts that the repository was invoked with tenant A (gate in
/// place) and that the foreign execution is reported as not-cancelled.
#[tokio::test]
async fn aegis_task_cancel_rejects_cross_tenant_execution_id() {
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    let tenant_b = TenantId::for_consumer_user("user-b-sub").unwrap();
    let exec_b = make_execution_with_tenant(tenant_b.clone());
    let exec_b_id = exec_b.id;
    let svc = Arc::new(TenantScopedTaskExecutionService::new(
        tenant_b.clone(),
        exec_b,
    ));
    let service = build_task_service_with(svc.clone());

    let scope = consumer_tenant_scope(tenant_a.clone());
    let mut args = serde_json::json!({ "execution_id": exec_b_id.0.to_string() });
    let result = service
        .invoke_aegis_task_cancel_tool(&mut args, &scope)
        .await
        .expect("cancel tool returns a Direct payload");

    let (called_tenant, called_id) = svc
        .cancel_called
        .lock()
        .unwrap()
        .clone()
        .expect("cancel_execution_for_tenant must have been invoked with the caller's tenant");
    assert_eq!(
        called_tenant, tenant_a,
        "handler invoked cancel with {called_tenant:?} instead of caller tenant {tenant_a:?}"
    );
    assert_eq!(called_id, exec_b_id);

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };
    assert_eq!(payload["tool"], "aegis.task.cancel");
    assert_eq!(
        payload["cancelled"], false,
        "cross-tenant cancel must not succeed"
    );
    let err = payload["error"]
        .as_str()
        .expect("cross-tenant cancel must surface a payload error");
    assert!(
        err.contains("Failed to cancel execution"),
        "expected NotFound surfaced as 'Failed to cancel execution', got {err}"
    );
}

/// `aegis.task.cancel` of an execution the orchestrator's restart pass
/// already failed answers with its terminal state: not cancelled, status
/// failed.
#[tokio::test]
async fn aegis_task_cancel_of_an_ended_execution_answers_with_its_terminal_state() {
    let tenant = TenantId::for_consumer_user("cancel-ended-sub").unwrap();
    let mut exec = make_execution_with_tenant(tenant.clone());
    exec.start();
    exec.fail_cut_by_restart();
    let exec_id = exec.id;
    let svc = Arc::new(TenantScopedTaskExecutionService::new(tenant.clone(), exec));
    let service = build_task_service_with(svc);

    let scope = consumer_tenant_scope(tenant);
    let mut args = serde_json::json!({ "execution_id": exec_id.0.to_string() });
    let ToolInvocationResult::Direct(payload) = service
        .invoke_aegis_task_cancel_tool(&mut args, &scope)
        .await
        .expect("cancel tool returns a Direct payload")
    else {
        panic!("expected direct payload");
    };
    assert_eq!(payload["cancelled"], false, "payload: {payload}");
    assert_eq!(payload["status"], "failed", "payload: {payload}");
}

/// `aegis.task.cancel` of an execution that has stopped while a run below it
/// goes on says both: cancelled, and which run is left.
#[tokio::test]
async fn aegis_task_cancel_names_the_runs_it_left_below_a_cancelled_execution() {
    let tenant = TenantId::for_consumer_user("cancel-left-sub").unwrap();
    let mut exec = make_execution_with_tenant(tenant.clone());
    exec.status = crate::domain::execution::ExecutionStatus::Cancelled;
    let exec_id = exec.id;
    let left = ExecutionId::new();
    let svc = Arc::new(TenantScopedTaskExecutionService::new(tenant.clone(), exec));
    svc.left_below.lock().unwrap().push(left);
    let service = build_task_service_with(svc);

    let scope = consumer_tenant_scope(tenant);
    let mut args = serde_json::json!({ "execution_id": exec_id.0.to_string() });
    let ToolInvocationResult::Direct(payload) = service
        .invoke_aegis_task_cancel_tool(&mut args, &scope)
        .await
        .expect("cancel tool returns a Direct payload")
    else {
        panic!("expected direct payload");
    };
    assert_eq!(payload["cancelled"], true, "payload: {payload}");
    assert_eq!(payload["status"], "cancelled", "payload: {payload}");
    assert_eq!(
        payload["left_running"],
        serde_json::json!([left.to_string()]),
        "payload: {payload}"
    );
    assert!(
        payload["error"]
            .as_str()
            .is_some_and(|e| e.contains("has stopped") && e.contains(&left.to_string())),
        "payload: {payload}"
    );
}

/// Bug 2 — `aegis.task.remove` regression: a caller in tenant A must not
/// be able to delete an execution owned by tenant B by guessing its
/// UUID. Asserts both that the removal is never reached for a run the
/// caller's tenant does not hold and that the foreign execution is reported
/// as not-removed.
#[tokio::test]
async fn aegis_task_remove_rejects_cross_tenant_execution_id() {
    let tenant_a = TenantId::for_consumer_user("user-a-sub").unwrap();
    let tenant_b = TenantId::for_consumer_user("user-b-sub").unwrap();
    let exec_b = make_execution_with_tenant(tenant_b.clone());
    let exec_b_id = exec_b.id;
    let svc = Arc::new(TenantScopedTaskExecutionService::new(
        tenant_b.clone(),
        exec_b,
    ));
    let service = build_task_service_with(svc.clone());

    let scope = consumer_tenant_scope(tenant_a.clone());
    let mut args = serde_json::json!({ "execution_id": exec_b_id.0.to_string() });
    let result = service
        .invoke_aegis_task_remove_tool(&mut args, None, &scope)
        .await
        .expect("remove tool returns a Direct payload");

    assert_eq!(*svc.delete_called.lock().unwrap(), None);

    let ToolInvocationResult::Direct(payload) = result else {
        panic!("expected direct payload");
    };
    assert_eq!(payload["tool"], "aegis.task.remove");
    assert_eq!(
        payload["removed"], false,
        "cross-tenant remove must not succeed"
    );
    let err = payload["error"]
        .as_str()
        .expect("cross-tenant remove must surface a payload error");
    assert!(
        err.contains("Failed to remove execution"),
        "expected NotFound surfaced as 'Failed to remove execution', got {err}"
    );
}

/// `aegis.system.config` answers an agent, and so the agent's model provider.
/// It must never hand over a secret written literally in the node's
/// configuration file.
mod system_config_tool {
    use super::*;

    /// A node configuration with a literal marker secret in every field that
    /// can hold a secret: each secret-typed value, each map of credentials,
    /// headers or environment, and the user info of each URL. Each marker
    /// names its field, so a failure says which field leaked.
    const CONFIG_WITH_LITERAL_SECRETS: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: NodeConfig
metadata:
  name: marker-node
spec:
  node:
    id: marker-node
    type: orchestrator
  registry_credentials:
    - registry: ghcr.io
      username: someone
      password: "Mk5-registry-password"
  llm_providers:
    - name: primary
      type: openai-compatible
      endpoint: "https://u:Mk5-llm-endpoint@llm.example.invalid/v1"
      api_key: "Mk5-llm-api-key"
      models:
        - alias: default
          model: some-model
          capabilities: [chat]
          context_window: 8192
  runtime:
    orchestrator_url: "http://u:Mk5-runtime-orchestrator-url@aegis-runtime:8088"
    fuse_daemon_endpoint: "http://u:Mk5-runtime-fuse-endpoint@fuse:50070"
  network:
    orchestrator_endpoint: "wss://u:Mk5-network-orchestrator-endpoint@edge.example.invalid/ws"
  observability:
    logging:
      otlp_endpoint: "https://u:Mk5-logging-otlp-endpoint@otlp.example.invalid"
      otlp_headers:
        authorization: "Mk5-logging-otlp-header"
  storage:
    backend: seaweedfs
    seaweedfs:
      filer_url: "http://u:Mk5-seaweedfs-filer-url@filer:8888"
      s3_endpoint: "http://u:Mk5-seaweedfs-s3-endpoint@s3:8333"
    opendal:
      provider: s3
      options:
        secret_access_key: "Mk5-opendal-option"
  builtin_dispatchers:
    - name: web.search
      description: search
      api_key: "Mk5-dispatcher-api-key"
  database:
    url: "postgresql://aegis:Mk5-database-url@db:5432/aegis"
  temporal:
    address: "u:Mk5-temporal-address@temporal:7233"
    worker_http_endpoint: "http://u:Mk5-temporal-worker-endpoint@worker:3000"
  cortex:
    grpc_url: "http://u:Mk5-cortex-grpc-url@cortex:50052"
    api_key: "Mk5-cortex-api-key"
  secrets:
    backend:
      address: "https://u:Mk5-secrets-address@openbao:8200"
      approle:
        role_id: some-role
  cluster:
    enabled: true
    role: worker
    controller:
      endpoint: "http://u:Mk5-cluster-controller-endpoint@controller:50056"
      token: "Mk5-cluster-controller-token"
    peers:
      - "http://u:Mk5-cluster-peer@peer:50056"
    relay_coordinator_endpoint: "http://u:Mk5-cluster-relay-endpoint@relay:50056"
    ingress:
      public_endpoint: "https://u:Mk5-cluster-ingress-endpoint@relay.example.invalid"
  iam:
    realms:
      - slug: zaru-consumer
        issuer_url: "https://u:Mk5-iam-issuer-url@auth.example.invalid/realms/zaru-consumer"
        jwks_uri: "https://u:Mk5-iam-jwks-uri@auth.example.invalid/realms/zaru-consumer/certs"
        audience: account
        kind: consumer
    keycloak_admin:
      host: "https://u:Mk5-keycloak-host@auth.example.invalid"
      admin_username: admin
      admin_password: "Mk5-keycloak-admin-password"
  seal_gateway:
    url: "http://u:Mk5-seal-gateway-url@gateway:50055"
  zaru:
    public_url: "https://u:Mk5-zaru-public-url@zaru.example.invalid"
    internal_secret: "Mk5-zaru-internal-secret"
  billing:
    stripe_secret_key: "Mk5-billing-stripe-secret-key"
    stripe_webhook_secret: "Mk5-billing-stripe-webhook-secret"
    invitation_hmac_key: "Mk5-billing-invitation-hmac-key"
"#;

    fn service_reading(path: std::path::PathBuf) -> ToolInvocationService {
        let router = Arc::new(ToolRouter::new(vec![]));
        let (fsal, volume_registry, _storage_root) = test_fsal_deps();
        ToolInvocationService::new(
            Arc::new(InMemorySealSessionRepository::new()),
            Arc::new(
                crate::infrastructure::security_context::InMemorySecurityContextRepository::new(),
            ),
            Arc::new(SealMiddleware::new()),
            router,
            fsal,
            volume_registry,
            Arc::new(TestAgentLifecycleService),
            Arc::new(TestExecutionService),
            Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
            None,
        )
        .with_node_config_path(Some(path))
    }

    async fn answer_for(config_text: &str) -> Value {
        let dir = tempfile::tempdir().expect("temporary directory");
        let path = dir.path().join("aegis-config.yaml");
        std::fs::write(&path, config_text).expect("configuration written");
        match service_reading(path)
            .invoke_aegis_system_config_tool()
            .await
            .expect("the tool answers")
        {
            ToolInvocationResult::Direct(value) => value,
            _ => panic!("the tool answers directly"),
        }
    }

    /// The markers in the fixture, each named by the field it sits in.
    fn markers() -> Vec<String> {
        CONFIG_WITH_LITERAL_SECRETS
            .split('"')
            .flat_map(|part| part.split(['@', ':']))
            .filter(|part| part.starts_with("Mk5-"))
            .map(ToOwned::to_owned)
            .collect()
    }

    #[test]
    fn every_marker_is_read_into_the_configuration() {
        // Guards the fixture: a marker under a key the configuration does not
        // have would be dropped when the file is parsed, and the test below
        // would pass without testing that field.
        let parsed = crate::domain::node_config::NodeConfigManifest::from_yaml_str(
            CONFIG_WITH_LITERAL_SECRETS,
        )
        .expect("the fixture is a node configuration");
        let ordinary = serde_json::to_string(&parsed).expect("serialises");
        let markers = markers();
        assert_eq!(
            markers.len(),
            33,
            "the fixture has {} markers",
            markers.len()
        );
        let dropped: Vec<&String> = markers
            .iter()
            .filter(|m| !ordinary.contains(m.as_str()))
            .collect();
        assert!(
            dropped.is_empty(),
            "markers not read into the configuration: {dropped:?}"
        );
    }

    #[tokio::test]
    async fn system_config_answer_holds_no_literal_secret_from_the_file() {
        let answer = answer_for(CONFIG_WITH_LITERAL_SECRETS).await;
        let text = answer.to_string();
        let leaked: Vec<String> = markers()
            .into_iter()
            .filter(|m| text.contains(m.as_str()))
            .collect();
        assert!(
            leaked.is_empty(),
            "the configuration the agent reads holds literal secrets from: {leaked:?}"
        );
        assert!(
            answer.get("content_yaml").is_none(),
            "the answer carries the file's text"
        );
        let spec = &answer["config"]["spec"];
        assert_eq!(spec["billing"]["stripe_secret_key"], "[REDACTED]");
        assert_eq!(
            spec["database"]["url"],
            "postgresql://[REDACTED]@db:5432/aegis"
        );
        assert_eq!(spec["node"]["id"], "marker-node", "settings are shown");
    }

    #[tokio::test]
    async fn system_config_answer_shows_references_as_written() {
        let config = r#"
apiVersion: 100monkeys.ai/v1
kind: NodeConfig
metadata:
  name: reference-node
spec:
  node:
    id: reference-node
    type: orchestrator
  database:
    url: "env:AEGIS_DATABASE_URL"
  billing:
    stripe_secret_key: "env:STRIPE_SECRET_KEY"
"#;
        let answer = answer_for(config).await;
        let spec = &answer["config"]["spec"];
        assert_eq!(spec["database"]["url"], "env:AEGIS_DATABASE_URL");
        assert_eq!(
            spec["billing"]["stripe_secret_key"],
            "env:STRIPE_SECRET_KEY"
        );
    }

    #[tokio::test]
    async fn system_config_error_does_not_repeat_the_file() {
        // A secret written into a field of the wrong type makes the parser's
        // own message quote it.
        let config = r#"
apiVersion: 100monkeys.ai/v1
kind: NodeConfig
metadata:
  name: broken-node
spec:
  node:
    id: broken-node
    type: orchestrator
  network:
    port: "Mk5-in-the-wrong-field"
"#;
        let answer = answer_for(config).await;
        let text = answer.to_string();
        assert!(
            !text.contains("Mk5"),
            "the answer to a configuration that does not parse repeats its text: {text}"
        );
        assert!(
            answer.get("error").is_some(),
            "the answer says it failed: {text}"
        );
    }
}

// ============================================================================
// AEGIS ADR-005 I9 (P4): the workflow wait tools answer the files each
// completed step execution produced, each entry naming its execution.
// ============================================================================

/// A workflow execution of `status` with three step executions: two
/// completed, each with its produced files, and one failed. The service
/// reads them from `executions`.
async fn workflow_with_three_steps(
    status: ExecutionStatus,
) -> (ToolInvocationService, ExecutionId, Vec<ExecutionId>) {
    use crate::domain::repository::ExecutionRepository;
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    let workflow_execution_repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
    let executions =
        Arc::new(crate::infrastructure::repositories::InMemoryExecutionRepository::new());
    let tenant_id = TenantId::consumer();
    let workflow = build_test_workflow("produced-files-wait");
    let mut workflow_execution = crate::domain::workflow::WorkflowExecution::new(
        &workflow,
        ExecutionId::new(),
        serde_json::json!({}),
        "aegis-system-operator".to_string(),
    );
    workflow_execution.status = status;
    workflow_execution_repo
        .save_for_tenant(&tenant_id, &workflow_execution)
        .await
        .unwrap();

    let started = chrono::Utc::now();
    let file = |path: &str, size: u64| crate::domain::execution::ProducedFile {
        path: path.to_string(),
        size_bytes: size,
        content_type: "application/pdf".to_string(),
        volume_id: Some(crate::domain::shared_kernel::VolumeId::new()),
        path_in_volume: Some(path.trim_start_matches("/workspace").to_string()),
        declared: true,
    };
    let steps: Vec<(Vec<crate::domain::execution::ProducedFile>, bool)> = vec![
        (vec![file("/workspace/draft.pdf", 11)], true),
        (
            vec![
                file("/workspace/final.pdf", 22),
                file("/workspace/cover.pdf", 33),
            ],
            true,
        ),
        (Vec::new(), false),
    ];
    let mut ids = Vec::new();
    // Saved newest first, so the answer's order is the steps' start order
    // and not the order they were stored in.
    for (index, (produced, completed)) in steps.into_iter().enumerate().rev() {
        let mut step = Execution::new(
            AgentId::new(),
            ExecutionInput {
                intent: None,
                input: serde_json::json!({}),
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: Some(workflow_execution.id.0),
                attachments: Vec::new(),
            },
            1,
            "aegis-system-operator".to_string(),
        );
        step.tenant_id = tenant_id.clone();
        step.start();
        step.started_at = started + chrono::Duration::seconds(index as i64);
        step.start_iteration("act".to_string()).unwrap();
        step.complete_iteration("done".to_string());
        if !produced.is_empty() {
            step.store_produced_files(1, produced).unwrap();
        }
        if completed {
            step.complete();
        } else {
            step.fail("the step failed".to_string());
        }
        executions.save_for_tenant(&tenant_id, &step).await.unwrap();
        ids.push((index, step.id));
    }
    ids.sort_by_key(|(index, _)| *index);
    // An execution of another workflow execution lists nothing here.
    let mut stranger = Execution::new(
        AgentId::new(),
        ExecutionInput {
            intent: None,
            input: serde_json::json!({}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: Some(uuid::Uuid::new_v4()),
            attachments: Vec::new(),
        },
        1,
        "aegis-system-operator".to_string(),
    );
    stranger.start();
    stranger.start_iteration("act".to_string()).unwrap();
    stranger.complete_iteration("done".to_string());
    stranger
        .store_produced_files(1, vec![file("/workspace/stranger.pdf", 44)])
        .unwrap();
    stranger.complete();
    executions
        .save_for_tenant(&tenant_id, &stranger)
        .await
        .unwrap();

    let service = ToolInvocationService::new(
        Arc::new(InMemorySealSessionRepository::new()),
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new()),
        Arc::new(SealMiddleware::new()),
        Arc::new(ToolRouter::new(vec![])),
        fsal,
        volume_registry,
        Arc::new(TestAgentLifecycleService),
        Arc::new(TestExecutionService),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    )
    .with_workflow_execution_repo(workflow_execution_repo)
    .with_execution_repository(executions);
    (
        service,
        workflow_execution.id,
        ids.into_iter().map(|(_, id)| id).collect(),
    )
}

#[tokio::test]
async fn the_workflow_wait_tools_answer_each_completed_steps_files_with_its_execution() {
    let mut complaints: Vec<String> = Vec::new();
    // `aegis.workflow.wait` and `aegis.execute.wait` are both served by this
    // one handler (facade.rs, the two dispatch arms).
    {
        let tool = "invoke_aegis_workflow_wait_tool";
        let (service, workflow_execution_id, steps) =
            workflow_with_three_steps(ExecutionStatus::Completed).await;
        let mut args = serde_json::json!({
            "execution_id": workflow_execution_id.to_string(),
            "timeout_seconds": 5,
            "poll_interval_seconds": 1,
        });
        let ToolInvocationResult::Direct(payload) = service
            .invoke_aegis_workflow_wait_tool(&mut args, &test_tenant_scope())
            .await
            .expect("the wait answers")
        else {
            panic!("expected a direct payload");
        };
        println!("{tool}: produced_files {}", payload["produced_files"]);
        let expected = serde_json::json!([
            {"execution_id": steps[0].to_string(), "path": "/workspace/draft.pdf",
             "size_bytes": 11, "content_type": "application/pdf"},
            {"execution_id": steps[1].to_string(), "path": "/workspace/final.pdf",
             "size_bytes": 22, "content_type": "application/pdf"},
            {"execution_id": steps[1].to_string(), "path": "/workspace/cover.pdf",
             "size_bytes": 33, "content_type": "application/pdf"},
        ]);
        if payload["produced_files"] != expected {
            complaints.push(format!(
                "I9: {tool} did not answer each completed step's files with its execution, \
                 in order: {}",
                payload["produced_files"]
            ));
        }
    }

    // A failed workflow still lists the files its completed steps made.
    let (service, workflow_execution_id, steps) =
        workflow_with_three_steps(ExecutionStatus::Failed).await;
    let mut args = serde_json::json!({ "execution_id": workflow_execution_id.to_string() });
    let ToolInvocationResult::Direct(payload) = service
        .invoke_aegis_workflow_wait_tool(&mut args, &test_tenant_scope())
        .await
        .expect("the wait answers")
    else {
        panic!("expected a direct payload");
    };
    println!(
        "failed workflow: produced_files {}",
        payload["produced_files"]
    );
    if payload["produced_files"][0]["execution_id"] != steps[0].to_string() {
        complaints.push(format!(
            "I9: a failed workflow's answer did not list its completed steps' files: {payload}"
        ));
    }

    // A wait that times out answers no record of files at all.
    let (service, workflow_execution_id, _) =
        workflow_with_three_steps(ExecutionStatus::Running).await;
    let mut args = serde_json::json!({
        "execution_id": workflow_execution_id.to_string(),
        "timeout_seconds": 0,
    });
    let ToolInvocationResult::Direct(payload) = service
        .invoke_aegis_workflow_wait_tool(&mut args, &test_tenant_scope())
        .await
        .expect("the wait answers")
    else {
        panic!("expected a direct payload");
    };
    println!(
        "timed out: timed_out {}, produced_files key present {}",
        payload["timed_out"],
        payload.get("produced_files").is_some()
    );
    if payload["timed_out"] != true || payload.get("produced_files").is_some() {
        complaints.push(format!(
            "I9: a timed-out wait answered a produced_files key: {payload}"
        ));
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// A node with no execution store answers no `produced_files` key: no
/// record was read, so the answer does not say "no files" (I9, P4).
#[tokio::test]
async fn the_workflow_wait_answers_no_files_key_without_an_execution_store() {
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    let workflow_execution_repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
    let workflow = build_test_workflow("produced-files-no-store");
    let mut workflow_execution = crate::domain::workflow::WorkflowExecution::new(
        &workflow,
        ExecutionId::new(),
        serde_json::json!({}),
        "aegis-system-operator".to_string(),
    );
    workflow_execution.status = ExecutionStatus::Completed;
    workflow_execution_repo
        .save_for_tenant(&TenantId::consumer(), &workflow_execution)
        .await
        .unwrap();
    let service = ToolInvocationService::new(
        Arc::new(InMemorySealSessionRepository::new()),
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new()),
        Arc::new(SealMiddleware::new()),
        Arc::new(ToolRouter::new(vec![])),
        fsal,
        volume_registry,
        Arc::new(TestAgentLifecycleService),
        Arc::new(TestExecutionService),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    )
    .with_workflow_execution_repo(workflow_execution_repo);
    let mut args = serde_json::json!({ "execution_id": workflow_execution.id.to_string() });
    let ToolInvocationResult::Direct(payload) = service
        .invoke_aegis_workflow_wait_tool(&mut args, &test_tenant_scope())
        .await
        .expect("the wait answers")
    else {
        panic!("expected a direct payload");
    };
    println!("no execution store: {payload}");
    assert_eq!(payload["status"], "completed", "{payload}");
    assert!(
        payload.get("produced_files").is_none(),
        "I9: answered produced_files with no execution store: {payload}"
    );
}

// Zaru ADR-0055 D14: each starting tool carries its call's `contexts` into
// the input it starts, in the reserved key `contexts`, and refuses any other
// shape before anything starts.

const CHOSEN_BINDING: &str = "4f6b1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e";

fn chosen_contexts() -> serde_json::Value {
    serde_json::json!({ "nuclear-notes": CHOSEN_BINDING, "elsewhere": null })
}

#[tokio::test]
async fn each_starting_tool_carries_the_calls_contexts_into_the_input_it_starts() {
    let mut complaints = Vec::new();

    // The two agent starts.
    for (tool, agent_name, mut args) in [
        (
            "aegis.task.execute",
            "doc-summarizer",
            serde_json::json!({
                "agent_id": "doc-summarizer",
                "input": { "topic": "units" },
                "contexts": chosen_contexts(),
            }),
        ),
        (
            "aegis.agent.generate",
            "agent-creator-agent",
            serde_json::json!({ "input": "build me a bot", "contexts": chosen_contexts() }),
        ),
    ] {
        let (service, captured) = build_attachments_capturing_service(agent_name, AgentId::new());
        let context = empty_security_context();
        let answer = if tool == "aegis.task.execute" {
            service
                .invoke_aegis_task_execute_tool(&mut args, &context, None, &test_tenant_scope())
                .await
        } else {
            service
                .invoke_aegis_agent_generate_tool(&mut args, &context, None, &test_tenant_scope())
                .await
        };
        if let Err(e) = answer {
            complaints.push(format!("{tool}: {e}"));
            continue;
        }
        let started = captured.lock().unwrap().clone();
        match started {
            Some(input) if input.input.get("contexts") == Some(&chosen_contexts()) => {}
            Some(input) => complaints.push(format!("{tool} started {}", input.input)),
            None => complaints.push(format!("{tool} started nothing")),
        }
    }

    // The three workflow starts.
    for tool in [
        "aegis.execute.intent",
        "aegis.workflow.generate",
        "aegis.workflow.run",
    ] {
        let start_use_case = Arc::new(TestStartWorkflowExecutionUseCase::default());
        let (service, operator_context) = workflow_start_service(start_use_case.clone());
        let answer = match tool {
            "aegis.execute.intent" => {
                let mut args = serde_json::json!({
                    "intent": "add two numbers",
                    "contexts": chosen_contexts(),
                });
                service
                    .invoke_aegis_execute_intent_tool(
                        &mut args,
                        &make_security_context("zaru-pro"),
                        None,
                        &test_tenant_scope(),
                    )
                    .await
            }
            "aegis.workflow.generate" => {
                let mut args = serde_json::json!({
                    "input": "a workflow that greets",
                    "contexts": chosen_contexts(),
                });
                service
                    .invoke_aegis_workflow_generate_tool(&mut args, None, &test_tenant_scope())
                    .await
            }
            _ => {
                let mut args = serde_json::json!({
                    "name": "my-workflow",
                    "input": { "topic": "units" },
                    "contexts": chosen_contexts(),
                });
                service
                    .invoke_aegis_workflow_run_tool(
                        &mut args,
                        &operator_context,
                        None,
                        &test_tenant_scope(),
                    )
                    .await
            }
        };
        if let Err(e) = answer {
            complaints.push(format!("{tool}: {e}"));
            continue;
        }
        let started = start_use_case.last_request.lock().await.clone();
        match started {
            Some(request) if request.input.get("contexts") == Some(&chosen_contexts()) => {}
            Some(request) => complaints.push(format!("{tool} started {}", request.input)),
            None => complaints.push(format!("{tool} started nothing")),
        }
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

// AEGIS ADR-126, Update of 2026-10-07 (2), clauses 3 and 3a: each starting
// tool keeps the conversation the facade wrote into its `args` in the input
// it starts, under the reserved key `conversation_id`, and only that one.

const RUN_CONVERSATION: &str = "6c1f0b52-8a3e-4d7b-9f21-0e5d4c3b2a19";
const PLANTED_CONVERSATION: &str = "0b0b0b0b-1c1c-4d4d-8e8e-2f2f2f2f2f2f";

/// What each of the five starting tools started from `args`: the input it
/// started, or a complaint.
async fn started_inputs(
    args_for: impl Fn(&str) -> serde_json::Value,
) -> Vec<(&'static str, Result<serde_json::Value, String>)> {
    let mut answers = Vec::new();
    for (tool, agent_name) in [
        ("aegis.task.execute", "doc-summarizer"),
        ("aegis.agent.generate", "agent-creator-agent"),
    ] {
        let (service, captured) = build_attachments_capturing_service(agent_name, AgentId::new());
        let context = empty_security_context();
        let mut args = args_for(tool);
        let answer = if tool == "aegis.task.execute" {
            service
                .invoke_aegis_task_execute_tool(&mut args, &context, None, &test_tenant_scope())
                .await
        } else {
            service
                .invoke_aegis_agent_generate_tool(&mut args, &context, None, &test_tenant_scope())
                .await
        };
        let started = captured.lock().unwrap().clone();
        answers.push((
            tool,
            match (answer, started) {
                (Err(e), _) => Err(e.to_string()),
                (Ok(_), Some(input)) => Ok(input.input),
                (Ok(_), None) => Err("started nothing".to_string()),
            },
        ));
    }
    for tool in [
        "aegis.execute.intent",
        "aegis.workflow.generate",
        "aegis.workflow.run",
    ] {
        let start_use_case = Arc::new(TestStartWorkflowExecutionUseCase::default());
        let (service, operator_context) = workflow_start_service(start_use_case.clone());
        let mut args = args_for(tool);
        let answer = match tool {
            "aegis.execute.intent" => {
                service
                    .invoke_aegis_execute_intent_tool(
                        &mut args,
                        &make_security_context("zaru-pro"),
                        None,
                        &test_tenant_scope(),
                    )
                    .await
            }
            "aegis.workflow.generate" => {
                service
                    .invoke_aegis_workflow_generate_tool(&mut args, None, &test_tenant_scope())
                    .await
            }
            _ => {
                service
                    .invoke_aegis_workflow_run_tool(
                        &mut args,
                        &operator_context,
                        None,
                        &test_tenant_scope(),
                    )
                    .await
            }
        };
        let started = start_use_case.last_request.lock().await.clone();
        answers.push((
            tool,
            match (answer, started) {
                (Err(e), _) => Err(e.to_string()),
                (Ok(_), Some(request)) => Ok(request.input),
                (Ok(_), None) => Err("started nothing".to_string()),
            },
        ));
    }
    answers
}

/// The arguments of a call of `tool`, with `extra` merged in at the top.
fn starting_args(
    tool: &str,
    input: serde_json::Value,
    extra: serde_json::Value,
) -> serde_json::Value {
    let mut args = match tool {
        "aegis.task.execute" => serde_json::json!({ "agent_id": "doc-summarizer", "input": input }),
        "aegis.agent.generate" => serde_json::json!({ "input": input }),
        "aegis.execute.intent" => serde_json::json!({ "intent": "add two numbers" }),
        "aegis.workflow.generate" => serde_json::json!({ "input": "a workflow that greets" }),
        _ => serde_json::json!({ "name": "my-workflow", "input": input }),
    };
    if let (Some(map), serde_json::Value::Object(extra)) = (args.as_object_mut(), extra) {
        map.extend(extra);
    }
    args
}

#[tokio::test]
async fn each_starting_tool_keeps_its_conversation_in_the_input_it_starts() {
    let answers = started_inputs(|tool| {
        starting_args(
            tool,
            serde_json::json!({ "topic": "units" }),
            serde_json::json!({ "conversation_id": RUN_CONVERSATION }),
        )
    })
    .await;
    let complaints: Vec<String> = answers
        .into_iter()
        .filter_map(|(tool, started)| match started {
            Ok(input)
                if input.get("conversation_id") == Some(&serde_json::json!(RUN_CONVERSATION)) =>
            {
                None
            }
            Ok(input) => Some(format!(
                "{tool} did not keep its conversation under conversation_id: started {input}"
            )),
            Err(e) => Some(format!("{tool}: {e}")),
        })
        .collect();
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

#[tokio::test]
async fn a_start_given_no_conversation_carries_none_and_drops_a_planted_one() {
    let answers = started_inputs(|tool| {
        starting_args(
            tool,
            serde_json::json!({ "topic": "units", "conversation_id": PLANTED_CONVERSATION }),
            serde_json::json!({}),
        )
    })
    .await;
    let complaints: Vec<String> = answers
        .into_iter()
        .filter_map(|(tool, started)| match started {
            Ok(input) if input.get("conversation_id").is_none() => None,
            Ok(input) => Some(format!("{tool} given no conversation started one: {input}")),
            Err(e) => Some(format!("{tool}: {e}")),
        })
        .collect();
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

#[tokio::test]
async fn a_starting_tool_refuses_contexts_of_another_shape_and_starts_nothing() {
    let (service, captured) = build_attachments_capturing_service("doc-summarizer", AgentId::new());
    let context = empty_security_context();
    let mut args = serde_json::json!({
        "agent_id": "doc-summarizer",
        "input": {},
        "contexts": { "nuclear-notes": "my-token" },
    });
    match service
        .invoke_aegis_task_execute_tool(&mut args, &context, None, &test_tenant_scope())
        .await
    {
        Err(SealSessionError::InvalidArguments(message)) => assert_eq!(
            message,
            "'contexts' must be an object naming, for each server, a binding id, a list of binding ids, or null"
        ),
        other => panic!("contexts of another shape were not refused: {other:?}"),
    }
    assert!(captured.lock().unwrap().is_none(), "an execution started");
}

// =============================================================================
// aegis.document.render: a document rendered by the built-in renderer agent's
// fixed program, answered as the file it produced.
// =============================================================================

const RENDERER_AGENT: &str = "aegis-document-renderer-agent";

/// The renderer agent by name, and the calling agent by id.
struct RenderLifecycle {
    caller: Agent,
    renderer: AgentId,
}

#[async_trait]
impl AgentLifecycleService for RenderLifecycle {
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
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<AgentId> {
        anyhow::bail!("not exercised")
    }
    async fn get_agent_for_tenant(&self, _: &TenantId, id: AgentId) -> Result<Agent> {
        if id == self.caller.id {
            Ok(self.caller.clone())
        } else {
            anyhow::bail!("agent not found")
        }
    }
    async fn update_agent_for_tenant(
        &self,
        _: &TenantId,
        _: AgentId,
        _: AgentManifest,
    ) -> Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn list_agents_for_tenant(&self, _: &TenantId) -> Result<Vec<Agent>> {
        Ok(vec![self.caller.clone()])
    }
    async fn lookup_agent_for_tenant(&self, _: &TenantId, name: &str) -> Result<Option<AgentId>> {
        Ok((name == RENDERER_AGENT).then_some(self.renderer))
    }
    async fn lookup_agent_visible_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<AgentId>> {
        self.lookup_agent_for_tenant(tenant_id, name).await
    }
    async fn lookup_agent_for_tenant_with_version(
        &self,
        tenant_id: &TenantId,
        name: &str,
        _: &str,
    ) -> Result<Option<AgentId>> {
        self.lookup_agent_for_tenant(tenant_id, name).await
    }
    async fn list_agents_visible_for_tenant(&self, _: &TenantId) -> Result<Vec<Agent>> {
        Ok(vec![])
    }
    async fn list_versions_for_tenant(
        &self,
        _: &TenantId,
        _: AgentId,
    ) -> Result<Vec<AgentVersion>> {
        Ok(vec![])
    }
}

/// Serves the calling execution, and runs each started execution to
/// completion at once with `produced` as its last iteration's files, as the
/// supervisor records them; keeps what each start was given.
struct RenderExecutionService {
    caller: Execution,
    produced: Vec<crate::domain::execution::ProducedFile>,
    rendered: std::sync::Mutex<Option<Execution>>,
    started: std::sync::Mutex<Vec<(AgentId, ExecutionInput, String)>>,
}

#[async_trait]
impl ExecutionService for RenderExecutionService {
    async fn start_execution(
        &self,
        agent_id: AgentId,
        input: ExecutionInput,
        security_context_name: String,
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<ExecutionId> {
        self.started
            .lock()
            .unwrap()
            .push((agent_id, input.clone(), security_context_name.clone()));
        let mut execution = Execution::new(agent_id, input, 1, security_context_name);
        execution.tenant_id = self.caller.tenant_id.clone();
        execution.start();
        execution.start_iteration("render".to_string()).unwrap();
        execution.complete_iteration("{}".to_string());
        execution
            .store_produced_files(1, self.produced.clone())
            .unwrap();
        execution.complete();
        let id = execution.id;
        *self.rendered.lock().unwrap() = Some(execution);
        Ok(id)
    }
    async fn start_execution_with_id(
        &self,
        _: ExecutionId,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<ExecutionId> {
        anyhow::bail!("not exercised")
    }
    async fn start_child_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: ExecutionId,
    ) -> Result<ExecutionId> {
        anyhow::bail!("not exercised")
    }
    async fn get_execution_for_tenant(&self, _: &TenantId, id: ExecutionId) -> Result<Execution> {
        match self.rendered.lock().unwrap().as_ref() {
            Some(execution) if execution.id == id => Ok(execution.clone()),
            _ => anyhow::bail!("execution not found"),
        }
    }
    async fn get_execution_unscoped(&self, id: ExecutionId) -> Result<Execution> {
        if id == self.caller.id {
            Ok(self.caller.clone())
        } else {
            anyhow::bail!("execution not found")
        }
    }
    async fn get_iterations_for_tenant(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> Result<Vec<Iteration>> {
        anyhow::bail!("not exercised")
    }
    async fn cancel_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn stream_execution(
        &self,
        _: ExecutionId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ExecutionEvent>> + Send>>> {
        anyhow::bail!("not exercised")
    }
    async fn stream_agent_events(
        &self,
        _: AgentId,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<DomainEvent>> + Send>>> {
        anyhow::bail!("not exercised")
    }
    async fn list_executions_for_tenant(
        &self,
        _: &TenantId,
        _: Option<AgentId>,
        _: Option<crate::domain::workflow::WorkflowId>,
        _: usize,
        _: usize,
    ) -> Result<Vec<Execution>> {
        Ok(vec![])
    }
    async fn delete_execution_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn record_llm_interaction(
        &self,
        _: ExecutionId,
        _: u8,
        _: crate::domain::execution::LlmInteraction,
    ) -> Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn store_iteration_trajectory(
        &self,
        _: ExecutionId,
        _: u8,
        _: Vec<crate::domain::execution::TrajectoryStep>,
    ) -> Result<()> {
        anyhow::bail!("not exercised")
    }
}

/// Calls `aegis.document.render` as a calling agent's tool call, through the
/// facade's dispatch, with `produced` as the files the render leaves; answers
/// the call's result and what each start was given.
async fn call_render(
    args: Value,
    produced: Vec<crate::domain::execution::ProducedFile>,
) -> (
    Result<ToolInvocationResult, SealSessionError>,
    Vec<(AgentId, ExecutionInput, String)>,
    AgentId,
) {
    let caller = test_agent_with_tools(&["aegis.document.render"]);
    let caller_id = caller.id;
    let renderer = AgentId::new();
    let context = SecurityContext {
        name: "zaru-free".to_string(),
        description: "Free tier".to_string(),
        capabilities: vec![crate::domain::security_context::Capability {
            tool_pattern: "aegis.document.render".to_string(),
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
    };
    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    security_context_repo.save(context).await.unwrap();
    let mut caller_execution = make_execution_with_tenant(TenantId::consumer());
    caller_execution.agent_id = caller_id;
    caller_execution.security_context_name = "zaru-free".to_string();
    let caller_execution_id = caller_execution.id;
    let executions = Arc::new(RenderExecutionService {
        caller: caller_execution,
        produced,
        rendered: std::sync::Mutex::new(None),
        started: std::sync::Mutex::new(Vec::new()),
    });
    let (fsal, volume_registry, _storage_root) = test_fsal_deps();
    let service = ToolInvocationService::new(
        Arc::new(InMemorySealSessionRepository::new()),
        security_context_repo,
        Arc::new(SealMiddleware::new()),
        Arc::new(ToolRouter::new(ToolRouter::builtin_dispatchers())),
        fsal,
        volume_registry,
        Arc::new(RenderLifecycle { caller, renderer }),
        executions.clone(),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(1024)),
        None,
    );
    let result = service
        .invoke_tool_internal(
            &caller_id,
            caller_execution_id,
            TenantId::consumer(),
            1,
            vec![],
            "aegis.document.render".to_string(),
            args,
        )
        .await;
    let started = executions.started.lock().unwrap().clone();
    (result, started, renderer)
}

/// The call's direct answer, or a sentence saying what came back instead.
fn direct_answer(result: &Result<ToolInvocationResult, SealSessionError>) -> Result<Value, String> {
    match result {
        Ok(ToolInvocationResult::Direct(value)) => Ok(value.clone()),
        other => Err(format!(
            "aegis.document.render did not answer directly: {other:?}"
        )),
    }
}

#[tokio::test]
async fn the_render_tool_is_listed_with_content_and_format_required_and_four_formats() {
    let router = ToolRouter::new(ToolRouter::builtin_dispatchers());
    let tools = router.list_tools().await.unwrap();
    let Some(render) = tools.iter().find(|t| t.name == "aegis.document.render") else {
        panic!("aegis.document.render is not listed");
    };
    let schema = &render.input_schema;
    let mut complaints = Vec::new();
    if schema["required"] != serde_json::json!(["content", "format"]) {
        complaints.push(format!("its schema requires {}", schema["required"]));
    }
    if schema["properties"]["format"]["enum"] != serde_json::json!(["pdf", "docx", "html", "md"]) {
        complaints.push(format!(
            "its schema's formats are {}",
            schema["properties"]["format"]["enum"]
        ));
    }
    for optional in ["title", "filename"] {
        if schema["properties"][optional]["type"] != "string" {
            complaints.push(format!("its schema has no {optional} string"));
        }
    }
    if router.is_skip_judge("aegis.document.render").await
        != router.is_skip_judge("aegis.task.wait").await
    {
        complaints.push("its judge choice is not aegis.task.wait's".to_string());
    }
    let required = crate::domain::mcp::ToolInputContract::required_fields("aegis.document.render");
    if required != ["content", "format"] {
        complaints.push(format!("its input contract requires {required:?}"));
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

#[tokio::test]
async fn the_render_tool_refuses_a_format_outside_the_four_and_starts_nothing() {
    let (result, started, _) = call_render(
        serde_json::json!({ "content": "# Notes", "format": "odt" }),
        vec![],
    )
    .await;
    let answer = direct_answer(&result).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        answer["error"], "format must be one of pdf, docx, html, md; got 'odt'",
        "the refusal is not the program's sentence: {answer}"
    );
    assert!(started.is_empty(), "an execution started for format odt");
}

#[tokio::test]
async fn the_render_tool_answers_the_produced_files_path_size_format_and_execution() {
    let produced = vec![crate::domain::execution::ProducedFile {
        path: "/workspace/Quarterly-report.pdf".to_string(),
        size_bytes: 25211,
        content_type: "application/pdf".to_string(),
        volume_id: None,
        path_in_volume: None,
        declared: true,
    }];
    let (result, started, renderer) = call_render(
        serde_json::json!({
            "content": "# Quarterly report\n\n日本語の文書です。",
            "format": "pdf",
            "title": "Quarterly report",
        }),
        produced,
    )
    .await;
    let answer = direct_answer(&result).unwrap_or_else(|e| panic!("{e}"));
    let mut complaints = Vec::new();
    match started.as_slice() {
        [(agent, input, context)] => {
            if *agent != renderer {
                complaints.push("the execution is not the renderer agent's".to_string());
            }
            if context != "aegis-system-agent-runtime" {
                complaints.push(format!("the execution runs in {context}"));
            }
            let given = &input.input;
            if given["content"] != "# Quarterly report\n\n日本語の文書です。"
                || given["format"] != "pdf"
                || given["title"] != "Quarterly report"
            {
                complaints.push(format!("the renderer was not given the document: {given}"));
            }
            if !given["created_at"].is_u64() {
                complaints.push(format!("the renderer was given no created_at: {given}"));
            }
            if given["outputs"]
                != serde_json::json!([{
                    "path": "/workspace/Quarterly-report.pdf",
                    "min_bytes": 1,
                    "magic": "%PDF"
                }])
            {
                complaints.push(format!(
                    "the execution does not declare the file it writes: {}",
                    given["outputs"]
                ));
            }
        }
        other => complaints.push(format!("{} executions started", other.len())),
    }
    let execution_id = started
        .first()
        .map(|_| answer["execution_id"].clone())
        .unwrap_or(Value::Null);
    if !execution_id.is_string() {
        complaints.push(format!("the answer names no execution: {answer}"));
    }
    for (key, expected) in [
        ("path", serde_json::json!("/workspace/Quarterly-report.pdf")),
        ("size_bytes", serde_json::json!(25211)),
        ("format", serde_json::json!("pdf")),
    ] {
        if answer[key] != expected {
            complaints.push(format!(
                "the answer's {key} is {}, not {expected}",
                answer[key]
            ));
        }
    }
    assert!(
        complaints.is_empty(),
        "{}\nanswer: {answer}",
        complaints.join("\n")
    );
}

fn runtime_list_registry() -> crate::domain::runtime_registry::StandardRuntimeRegistry {
    crate::domain::runtime_registry::StandardRuntimeRegistry::from_yaml_str(
        r#"
apiVersion: aegis.ai/v1
kind: RuntimeRegistry
metadata:
  name: runtime-list-tests
spec:
  registry_url: "docker.io"
  runtimes:
    python:
      "3.10":
        image: "registry.example/python:3.10"
        description: "Python 3.10"
      "3.9":
        image: "registry.example/python:3.9"
        description: "Python 3.9"
        deprecated: true
    bash:
      "5":
        image: "registry.example/bash:5"
        description: "Bash 5"
"#,
    )
    .expect("the test registry loads")
}

async fn call_runtime_list(args: Value) -> Value {
    let answer = build_minimal_tool_invocation_service()
        .with_runtime_registry(Arc::new(runtime_list_registry()))
        .invoke_aegis_runtime_list_tool(&args)
        .await;
    match answer {
        Ok(ToolInvocationResult::Direct(value)) => value,
        other => panic!("aegis.runtime.list did not answer directly: {other:?}"),
    }
}

/// AEGIS ADR-094: without a language the tool answers every pair the runtime
/// registry holds, each with the image the registry resolves it to, languages
/// by name and versions by number, and says that a custom runtime is allowed.
#[tokio::test]
async fn runtime_list_answers_every_pair_of_the_registry_with_its_image() {
    let registry = runtime_list_registry();
    let mut expected = Vec::new();
    for language in registry.supported_languages() {
        for version in registry.supported_versions(&language) {
            let entry = registry
                .resolve_entry(&language, &version)
                .expect("the registry resolves its own pair");
            expected.push(serde_json::json!({
                "language": language,
                "version": version,
                "image": entry.image,
                "description": entry.metadata.description,
                "deprecated": entry.metadata.deprecated,
            }));
        }
    }
    assert_eq!(expected.len(), 3, "the test registry holds three pairs");

    assert_eq!(
        call_runtime_list(serde_json::json!({})).await,
        serde_json::json!({
            "tool": "aegis.runtime.list",
            "runtimes": expected,
            "custom_runtime_supported": true,
        })
    );
}

/// AEGIS ADR-094: with a language the tool answers that language's pairs
/// only, and none for a language the registry does not hold.
#[tokio::test]
async fn runtime_list_answers_only_the_language_asked_for() {
    let mut complaints = Vec::new();
    for (language, versions) in [("python", vec!["3.9", "3.10"]), ("cobol", vec![])] {
        let answer = call_runtime_list(serde_json::json!({ "language": language })).await;
        let pairs: Vec<(&str, &str)> = answer["runtimes"]
            .as_array()
            .expect("runtimes is an array")
            .iter()
            .filter_map(|r| Some((r["language"].as_str()?, r["version"].as_str()?)))
            .collect();
        let expected: Vec<(&str, &str)> = versions.iter().map(|v| (language, *v)).collect();
        if pairs != expected {
            complaints.push(format!("{language} answers {pairs:?}"));
        }
        if answer["custom_runtime_supported"] != true {
            complaints.push(format!(
                "{language}: a custom runtime is not said to be allowed"
            ));
        }
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// AEGIS ADR-131 U39: the three cancel tools are served with the clause's
/// descriptions, so the model reads that cancelling one execution keeps the
/// person's goal open and that only `aegis.goal.cancel` ends the request.
#[tokio::test]
async fn the_cancel_tools_are_described_as_one_executions_cancel_keeping_the_goal_open() {
    let router = ToolRouter::new(ToolRouter::builtin_dispatchers());
    let tools = router.list_tools().await.unwrap();
    let described = |name: &str| {
        tools
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("{name} is listed"))
            .description
            .clone()
    };
    let expected = [
        (
            "aegis.task.cancel",
            "Cancel one running agent execution by its id. The person's goal stays open, so you can start the corrected execution next. To end the whole request, call aegis.goal.cancel.",
        ),
        (
            "aegis.workflow.cancel",
            "Cancel one running workflow execution by its id. The person's goal stays open, so you can start the corrected run next. To end the whole request, call aegis.goal.cancel.",
        ),
        (
            "aegis.goal.cancel",
            "End the person's whole request: no further round, every execution still running for it cancelled, and the goal closed cancelled with the reason given. Call it only when the person asks to stop. To stop one execution and go on, cancel that execution instead.",
        ),
    ];
    let complaints: Vec<String> = expected
        .iter()
        .filter_map(|(name, text)| {
            let served = described(name);
            (served != *text).then(|| format!("{name} is described {served:?}"))
        })
        .collect();
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

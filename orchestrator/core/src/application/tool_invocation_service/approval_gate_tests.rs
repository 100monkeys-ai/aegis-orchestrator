//! The approval gate in the tool dispatch path (AEGIS ADR-126), driven at
//! the level the dispatch path's own tests run: `invoke_tool_internal` on a
//! real `ToolInvocationService`, a real `ToolApprovalService` over the
//! in-memory store, and an execution service that records every execution
//! the gated tool (`aegis.task.execute`) starts, with the identity it was
//! started as. The tool is gated the way production's first check gates
//! one: by `requires_approval` on its capability entry, which also declares
//! the gate's keys (ADR-126, Update of 2026-10-04, clause 1): the binding
//! argument `account` and the summary's arguments, unless a test says not.

use super::*;
use crate::application::tool_approval_service::{ToolApprovalError, ToolApprovalService};
use crate::domain::agent::{Agent, AgentManifest, AgentStatus};
use crate::domain::events::ExecutionEvent;
use crate::domain::execution::{Execution, ExecutionId, ExecutionInput, Iteration};
use crate::domain::repository::AgentVersion;
use crate::domain::security_context::SecurityContext;
use crate::domain::tool_approval::{
    ApprovalContract, ToolApprovalDecision, ToolApprovalId, ToolApprovalPolicyEffect,
    ToolApprovalRepository, ToolApprovalRequest, ToolApprovalStatus,
};
use crate::domain::workload_identity::WorkloadIdentityRepository;
use crate::infrastructure::event_bus::DomainEvent;
use crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;
use crate::infrastructure::repositories::InMemoryVolumeRepository;
use crate::infrastructure::seal::session_repository::InMemorySealSessionRepository;
use crate::infrastructure::storage::LocalHostStorageProvider;
use crate::infrastructure::tool_router::ToolRouter;
use async_trait::async_trait;
use futures::Stream;
use serde_json::json;
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Mutex as StdMutex;

const GATED_TOOL: &str = "aegis.task.execute";
pub(super) const USER: &str = "user-1";
/// An execution whose record cannot be read: every read of it fails, as a
/// store that errs does (aegis-architecture ITEM-316).
pub(super) const UNREADABLE_EXECUTION: ExecutionId =
    ExecutionId(uuid::Uuid::from_u128(0x0316_0000_dead));
/// The profile `Harness::profiled_execution`'s record carries.
pub(super) const RUN_PROFILE: &str = "0b5e1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e";
/// The profile bounding `RUN_PROFILE` on `Harness::chained_execution`'s
/// record (AEGIS ADR-140 Updates, 2026-12-13, D-b revised item 4 (d)).
pub(super) const BOUND_PROFILE: &str = "3c9d2e1f-4a5b-4c6d-8e7f-0a1b2c3d4e5f";
/// The workflow run `Harness::step_execution` is an agent of.
pub(super) const STEP_RUN: uuid::Uuid = uuid::Uuid::from_u128(0x0164_0000_0127);

fn agent() -> Agent {
    let manifest: AgentManifest = serde_yaml::from_str(
        r#"
apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: gate-test-agent
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
    isolation: inherit
    model: smart
  tools: []
"#,
    )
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

/// One execution `aegis.task.execute` started: who it ran as, with what input.
type Started = (Option<String>, Value);

/// Serves the executions that call tools, and records the ones the gated
/// tool starts.
struct RecordingExecutionService {
    executions: HashMap<ExecutionId, Execution>,
    started: Arc<StdMutex<Vec<Started>>>,
}

#[async_trait]
impl ExecutionService for RecordingExecutionService {
    async fn start_execution(
        &self,
        _agent_id: AgentId,
        input: ExecutionInput,
        _security_context_name: String,
        identity: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<ExecutionId> {
        self.started
            .lock()
            .unwrap()
            .push((identity.map(|id| id.sub.clone()), input.input));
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

    async fn get_execution_for_tenant(&self, _: &TenantId, id: ExecutionId) -> Result<Execution> {
        self.get_execution_unscoped(id).await
    }

    async fn get_execution_unscoped(&self, id: ExecutionId) -> Result<Execution> {
        if id == UNREADABLE_EXECUTION {
            anyhow::bail!("the execution store is unavailable");
        }
        self.executions
            .get(&id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("execution not found"))
    }

    async fn find_execution_unscoped(&self, id: ExecutionId) -> Result<Option<Execution>> {
        if id == UNREADABLE_EXECUTION {
            anyhow::bail!("the execution store is unavailable");
        }
        Ok(self.executions.get(&id).cloned())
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

/// Resolves every agent to one agent with no `tool_validation`, so the
/// inner-loop judge does not run.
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
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<AgentId> {
        anyhow::bail!("not exercised")
    }
    async fn get_agent_for_tenant(&self, _: &TenantId, _: AgentId) -> Result<Agent> {
        Ok(self.0.clone())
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
        Ok(vec![self.0.clone()])
    }
    async fn lookup_agent_for_tenant(&self, _: &TenantId, _: &str) -> Result<Option<AgentId>> {
        Ok(Some(self.0.id))
    }
    async fn lookup_agent_visible_for_tenant(
        &self,
        _: &TenantId,
        _: &str,
    ) -> Result<Option<AgentId>> {
        Ok(Some(self.0.id))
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
        Ok(vec![self.0.clone()])
    }
    async fn list_versions_for_tenant(
        &self,
        _: &TenantId,
        _: AgentId,
    ) -> Result<Vec<AgentVersion>> {
        Ok(vec![])
    }
}

struct NoOpPublisher;

#[async_trait]
impl crate::domain::fsal::EventPublisher for NoOpPublisher {
    async fn publish_storage_event(&self, _event: crate::domain::events::StorageEvent) {}
}

pub(super) fn security_context(tool_pattern: &str) -> SecurityContext {
    SecurityContext {
        name: "gate-test-context".to_string(),
        description: "gate test".to_string(),
        capabilities: vec![crate::domain::security_context::Capability {
            tool_pattern: tool_pattern.to_string(),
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

/// The contract the gated tool's capability entry declares in most tests:
/// a binding argument no gate knows by name, and two arguments to show.
pub(super) fn declared_contract() -> ApprovalContract {
    ApprovalContract {
        binding_argument: Some("account".to_string()),
        version_argument: None,
        approval_summary: Some(vec!["agent_id".to_string(), "input".to_string()]),
    }
}

/// The canonical dispatchers, with `requires_approval: true` and `contract`'s
/// keys on the gated tool's capability entry, as a node configuration sets
/// them.
fn dispatchers_gating(
    tool: &str,
    contract: &ApprovalContract,
) -> Vec<crate::domain::node_config::BuiltinDispatcherConfig> {
    ToolRouter::builtin_dispatchers()
        .into_iter()
        .map(|mut d| {
            for cap in &mut d.capabilities {
                if cap.name == tool {
                    cap.requires_approval = true;
                    cap.binding_argument = contract.binding_argument.clone();
                    cap.approval_summary = contract.approval_summary.clone();
                }
            }
            d
        })
        .collect()
}

pub(super) struct Harness {
    pub(super) service: ToolInvocationService,
    pub(super) sessions: Arc<InMemorySealSessionRepository>,
    pub(super) approvals: Arc<ToolApprovalService>,
    pub(super) repo: Arc<InMemoryToolApprovalRepository>,
    event_bus: Arc<EventBus>,
    started: Arc<StdMutex<Vec<Started>>>,
    pub(super) tenant: TenantId,
    pub(super) agent_id: AgentId,
    /// The execution whose initiating user is `USER`.
    pub(super) execution: ExecutionId,
    /// An execution of the same tenant whose initiating user is `user-2`.
    other_users_execution: ExecutionId,
    /// An execution of the same tenant with no initiating user.
    userless_execution: ExecutionId,
    /// An execution of `USER`'s whose record names the conversation
    /// `CONVERSATION` it was started from (ADR-126, Update of 2026-10-07
    /// (2), clause 3).
    conversation_execution: ExecutionId,
    /// An execution of `USER`'s whose record's `conversation_id` is not a
    /// UUID (clause 3a).
    garbled_conversation_execution: ExecutionId,
    /// An execution of `USER`'s whose record carries the profile
    /// `RUN_PROFILE` (AEGIS ADR-140 D6).
    pub(super) profiled_execution: ExecutionId,
    /// An execution of `USER`'s whose record carries `RUN_PROFILE` bounded
    /// by `BOUND_PROFILE`.
    pub(super) chained_execution: ExecutionId,
    /// A run a key holding only `agent:execute` started (aa ITEM-417).
    pub(super) keyed_execution: ExecutionId,
    /// An execution a workload's run started (AEGIS ADR-164 W9): its
    /// subject, its kind and [`harness_workload`]'s initiator recorded.
    pub(super) workload_execution: ExecutionId,
    /// An execution of `USER`'s that is an agent of the workflow run
    /// [`STEP_RUN`], whose record a test gives.
    pub(super) step_execution: ExecutionId,
    /// An execution started under `step_execution`.
    pub(super) step_child_execution: ExecutionId,
    /// An execution of `USER`'s started on its own whose record does not say
    /// who chose its input.
    pub(super) unknown_execution: ExecutionId,
    /// An execution started under `unknown_execution`.
    pub(super) unknown_child_execution: ExecutionId,
    target_agent: String,
    /// The secret tools' store and held values, over `secret_store`.
    secret_writes: Arc<crate::application::secret_write_service::SecretWriteService>,
    secret_store: Arc<crate::infrastructure::secrets_manager::TestSecretStore>,
    /// The workload identity registry (AEGIS ADR-164 W1), its profiles, and
    /// who manages which team.
    pub(super) identity_repo:
        Arc<crate::domain::workload_identity::InMemoryWorkloadIdentityRepository>,
    pub(super) identity_profiles:
        Arc<crate::infrastructure::repositories::postgres_profile::InMemoryProfileRepository>,
    pub(super) team_managers: Arc<FakeTeamManagers>,
}

/// Who manages which team, as a test sets it.
#[derive(Default)]
pub(super) struct FakeTeamManagers(StdMutex<Vec<(String, String)>>);

impl FakeTeamManagers {
    pub(super) fn set(&self, tenant: &TenantId, user: &str) {
        self.0
            .lock()
            .unwrap()
            .push((tenant.as_str().to_string(), user.to_string()));
    }
}

#[async_trait]
impl crate::application::workload_identity_service::TeamManagers for FakeTeamManagers {
    async fn manages(&self, tenant: &TenantId, user_sub: &str) -> anyhow::Result<bool> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|(t, u)| t == tenant.as_str() && u == user_sub))
    }
}

async fn harness_with(tool_pattern: &str, repo: Arc<InMemoryToolApprovalRepository>) -> Harness {
    harness_declaring(tool_pattern, repo, declared_contract()).await
}

async fn harness_declaring(
    tool_pattern: &str,
    repo: Arc<InMemoryToolApprovalRepository>,
    contract: ApprovalContract,
) -> Harness {
    harness_gating(tool_pattern, repo, contract, GATED_TOOL).await
}

pub(super) async fn harness_gating(
    tool_pattern: &str,
    repo: Arc<InMemoryToolApprovalRepository>,
    contract: ApprovalContract,
    gated_tool: &str,
) -> Harness {
    harness_on_vault(
        tool_pattern,
        repo,
        contract,
        gated_tool,
        Arc::new(crate::infrastructure::secrets_manager::TestSecretStore::new()),
    )
    .await
}

/// One node of a cluster: its own services over the cluster's shared
/// approval store and vault.
async fn node_of(
    repo: Arc<InMemoryToolApprovalRepository>,
    vault: Arc<crate::infrastructure::secrets_manager::TestSecretStore>,
) -> Harness {
    harness_on_vault("aegis.*", repo, declared_contract(), GATED_TOOL, vault).await
}

async fn harness_on_vault(
    tool_pattern: &str,
    repo: Arc<InMemoryToolApprovalRepository>,
    contract: ApprovalContract,
    gated_tool: &str,
    secret_store: Arc<crate::infrastructure::secrets_manager::TestSecretStore>,
) -> Harness {
    harness_of_agent(
        tool_pattern,
        repo,
        contract,
        gated_tool,
        secret_store,
        agent(),
    )
    .await
}

/// The harness whose one agent's definition names `profile` as its own
/// (AEGIS ADR-140 Updates, 2026-12-13, D-b revised item 4 (d)).
pub(super) async fn harness_on_definition_profile(profile: uuid::Uuid) -> Harness {
    let mut agent = agent();
    agent.manifest.spec.profile = Some(profile);
    harness_of_agent(
        "aegis.*",
        Arc::new(InMemoryToolApprovalRepository::new()),
        declared_contract(),
        GATED_TOOL,
        Arc::new(crate::infrastructure::secrets_manager::TestSecretStore::new()),
        agent,
    )
    .await
}

async fn harness_of_agent(
    tool_pattern: &str,
    repo: Arc<InMemoryToolApprovalRepository>,
    contract: ApprovalContract,
    gated_tool: &str,
    secret_store: Arc<crate::infrastructure::secrets_manager::TestSecretStore>,
    agent: Agent,
) -> Harness {
    harness_built(
        tool_pattern,
        repo,
        contract,
        gated_tool,
        secret_store,
        agent,
        true,
    )
    .await
}

/// The harness of a node with no approval store: the service is built
/// without one.
async fn harness_without_an_approval_store() -> Harness {
    harness_built(
        "aegis.*",
        Arc::new(InMemoryToolApprovalRepository::new()),
        declared_contract(),
        GATED_TOOL,
        Arc::new(crate::infrastructure::secrets_manager::TestSecretStore::new()),
        agent(),
        false,
    )
    .await
}

async fn harness_built(
    tool_pattern: &str,
    repo: Arc<InMemoryToolApprovalRepository>,
    contract: ApprovalContract,
    gated_tool: &str,
    secret_store: Arc<crate::infrastructure::secrets_manager::TestSecretStore>,
    agent: Agent,
    with_store: bool,
) -> Harness {
    let tenant = TenantId::for_consumer_user(USER).unwrap();
    let agent_id = agent.id;
    let execution_with = |user: Option<&str>, input: Value| {
        let mut e = Execution::new_with_id(
            ExecutionId::new(),
            agent_id,
            ExecutionInput {
                intent: None,
                input,
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: None,
                attachments: Vec::new(),
            },
            5,
            "gate-test-context".to_string(),
        );
        e.tenant_id = tenant.clone();
        e.initiating_user_sub = user.map(str::to_string);
        e
    };
    let execution_for = |user: Option<&str>| execution_with(user, json!({}));
    let mut executions: Vec<Execution> = vec![
        execution_for(Some(USER)),
        execution_for(Some("user-2")),
        execution_for(None),
        execution_with(Some(USER), json!({ "conversation_id": CONVERSATION })),
        execution_with(Some(USER), json!({ "conversation_id": "not-a-uuid" })),
        execution_with(Some(USER), json!({ "profile": RUN_PROFILE })),
        execution_with(
            Some(USER),
            json!({ "profile": RUN_PROFILE, "profile_bounds": [BOUND_PROFILE] }),
        ),
        {
            let workload = harness_workload();
            let mut e = execution_with(Some(&workload.subject(&tenant)), json!({}));
            e.initiating_user_kind = Some(
                workload
                    .identity(&workload.subject(&tenant), &tenant)
                    .identity_kind,
            );
            e.workload_initiator = Some(workload);
            e
        },
        {
            let mut e = execution_for(Some(USER));
            e.key_scopes = Some(vec!["agent:execute".to_string()]);
            e
        },
    ];
    let (execution, other_users_execution, userless_execution) =
        (executions[0].id, executions[1].id, executions[2].id);
    let (conversation_execution, garbled_conversation_execution) =
        (executions[3].id, executions[4].id);
    let profiled_execution = executions[5].id;
    let chained_execution = executions[6].id;
    let workload_execution = executions[7].id;
    let keyed_execution = executions[8].id;
    let mut of_a_run = execution_for(Some(USER));
    of_a_run.input.workflow_execution_id = Some(STEP_RUN);
    let mut under_it = execution_for(Some(USER));
    under_it.hierarchy =
        crate::domain::execution::ExecutionHierarchy::child(&of_a_run.hierarchy, under_it.id)
            .expect("a child of a root execution");
    let (step_execution, step_child_execution) = (of_a_run.id, under_it.id);
    let unknown = execution_with(Some(USER), json!({ "input_chooser_unknown": true }));
    let mut under_unknown = execution_for(Some(USER));
    under_unknown.hierarchy =
        crate::domain::execution::ExecutionHierarchy::child(&unknown.hierarchy, under_unknown.id)
            .expect("a child of a root execution");
    let (unknown_execution, unknown_child_execution) = (unknown.id, under_unknown.id);
    executions.extend([of_a_run, under_it, unknown, under_unknown]);
    let started = Arc::new(StdMutex::new(Vec::new()));
    let exec_service = Arc::new(RecordingExecutionService {
        executions: executions.into_iter().map(|e| (e.id, e)).collect(),
        started: started.clone(),
    });

    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    security_context_repo
        .save(security_context(tool_pattern))
        .await
        .unwrap();

    let router = Arc::new(ToolRouter::new(dispatchers_gating(gated_tool, &contract)));
    let storage_root =
        std::env::temp_dir().join(format!("aegis-gate-tests-{}", uuid::Uuid::new_v4()));
    let fsal = Arc::new(AegisFSAL::new(
        Arc::new(LocalHostStorageProvider::new(&storage_root).unwrap()),
        Arc::new(InMemoryVolumeRepository::new()),
        Arc::new(parking_lot::RwLock::new(HashMap::new())),
        Arc::new(NoOpPublisher),
    ));
    let event_bus = Arc::new(EventBus::new(1024));
    // AEGIS ADR-164 W9: a workload's call is answered by whom `authorize`
    // admits, over the harness's team managers; the same managers alone
    // change a team's secrets (aegis-architecture ITEM-206).
    let team_managers = Arc::new(FakeTeamManagers::default());
    let secret_writes = Arc::new(
        crate::application::secret_write_service::SecretWriteService::new(Arc::new(
            crate::infrastructure::secrets_manager::SecretsManager::from_store(
                secret_store.clone(),
                event_bus.clone(),
            ),
        ))
        .with_team_managers(team_managers.clone()),
    );
    let approvals = Arc::new(
        ToolApprovalService::new(repo.clone(), event_bus.clone())
            .with_held_values(secret_writes.clone())
            .with_workload_approvers(Arc::new(
                crate::application::workload_identity_service::RegistryApprovers {
                    managers: team_managers.clone(),
                },
            )),
    );
    let sessions = Arc::new(InMemorySealSessionRepository::new());
    let service = ToolInvocationService::new(
        sessions.clone(),
        security_context_repo,
        Arc::new(SealMiddleware::new()),
        router,
        fsal,
        NfsVolumeRegistry::new(),
        Arc::new(OneAgent(agent.clone())),
        exec_service,
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        event_bus.clone(),
        None,
    );
    let service = if with_store {
        service.with_tool_approvals(approvals.clone())
    } else {
        service
    }
    .with_secret_writes(secret_writes.clone());
    let identity_repo =
        Arc::new(crate::domain::workload_identity::InMemoryWorkloadIdentityRepository::new());
    let identity_profiles = Arc::new(
        crate::infrastructure::repositories::postgres_profile::InMemoryProfileRepository::new(),
    );
    let service = service
        .with_workload_sessions(Arc::new(
            crate::application::workload_session::RegistryWorkloadSessions::new(
                identity_repo.clone(),
                identity_profiles.clone(),
            ),
        ))
        .with_workload_identity(Arc::new(
            crate::application::workload_identity_service::WorkloadIdentityService::new(
                identity_repo.clone(),
                identity_profiles.clone(),
                team_managers.clone(),
                Some(API_ORIGIN.to_string()),
            ),
        ));
    Harness {
        service,
        sessions,
        approvals,
        repo,
        event_bus,
        started,
        tenant,
        agent_id,
        execution,
        other_users_execution,
        userless_execution,
        conversation_execution,
        garbled_conversation_execution,
        profiled_execution,
        chained_execution,
        keyed_execution,
        workload_execution,
        step_execution,
        step_child_execution,
        unknown_execution,
        unknown_child_execution,
        target_agent: agent.id.to_string(),
        secret_writes,
        secret_store,
        identity_repo,
        identity_profiles,
        team_managers,
    }
}

/// The workload whose run [`Harness::workload_execution`] is: a binding at
/// revision 3 of a GitHub issuer, its commit and run.
pub(super) fn harness_workload() -> crate::domain::workload_identity_exchange::WorkloadInitiator {
    crate::domain::workload_identity_exchange::WorkloadInitiator {
        binding: crate::domain::workload_identity_exchange::MachineTokenBinding {
            id: uuid::Uuid::from_u128(0x5eed_0001),
            revision: 3,
        },
        issuer: uuid::Uuid::from_u128(0x5eed_0002),
        src: json!({
            "repository": "acme/app",
            "ref": "refs/heads/main",
            "sha": "0123abcd4567ef89",
            "run_url": "https://github.com/acme/app/actions/runs/42",
        }),
    }
}

pub(super) async fn harness() -> Harness {
    harness_with("aegis.*", Arc::new(InMemoryToolApprovalRepository::new())).await
}

impl Harness {
    pub(super) fn args(&self, account: &str) -> Value {
        json!({ "agent_id": self.target_agent, "account": account, "input": { "note": "the stored arguments" } })
    }

    pub(super) async fn call_as(
        &self,
        execution: ExecutionId,
        tool: &str,
        args: Value,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        self.service
            .invoke_tool_internal(
                &self.agent_id,
                execution,
                self.tenant.clone(),
                1,
                vec![],
                tool.to_string(),
                args,
            )
            .await
    }

    async fn call(&self, args: Value) -> Result<ToolInvocationResult, SealSessionError> {
        self.call_as(self.execution, GATED_TOOL, args).await
    }

    pub(super) async fn rows(&self) -> Vec<ToolApprovalRequest> {
        self.repo
            .list_requests(None, crate::domain::tool_approval::RequestPage::ALL)
            .await
            .unwrap()
    }

    pub(super) fn started(&self) -> Vec<Started> {
        self.started.lock().unwrap().clone()
    }

    pub(super) async fn decide(
        &self,
        id: ToolApprovalId,
        decision: ToolApprovalDecision,
    ) -> Result<ToolApprovalRequest, ToolApprovalError> {
        self.approvals
            .decide(id, &self.tenant, USER, decision, &self.service)
            .await
    }
}

pub(super) fn direct(result: Result<ToolInvocationResult, SealSessionError>) -> Value {
    match result {
        Ok(ToolInvocationResult::Direct(v)) => v,
        other => panic!("expected a direct result, got {other:?}"),
    }
}

pub(super) fn pending_id(result: Result<ToolInvocationResult, SealSessionError>) -> ToolApprovalId {
    let value = direct(result);
    assert_eq!(value["status"], "approval_pending", "{value}");
    ToolApprovalId::from_string(value["approval_id"].as_str().expect("approval_id")).unwrap()
}

#[tokio::test]
async fn a_gated_call_returns_approval_pending_writes_one_row_publishes_and_does_not_run() {
    let h = harness().await;
    let mut events = h.event_bus.subscribe();
    let args = h.args("b-1");

    let value = direct(h.call(args.clone()).await);

    assert_eq!(value["status"], "approval_pending", "{value}");
    let id = ToolApprovalId::from_string(value["approval_id"].as_str().unwrap()).unwrap();
    let summary = value["summary"].as_str().expect("a summary");
    assert!(summary.contains(GATED_TOOL), "{summary}");
    assert!(
        h.started().is_empty(),
        "the gated tool ran: {:?}",
        h.started()
    );

    let rows = h.rows().await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = &rows[0];
    assert_eq!(row.id, id);
    assert_eq!(row.status, ToolApprovalStatus::Pending);
    assert_eq!(row.user_sub, USER);
    assert_eq!(row.arguments, args, "the exact arguments are stored");
    assert_eq!(row.binding_id.as_deref(), Some("b-1"));
    assert_eq!(row.execution_id, h.execution);

    let mut published = false;
    while let Ok(event) = events.try_recv() {
        if let DomainEvent::MCP(MCPToolEvent::ApprovalRequested {
            approval_id,
            user_sub,
            ..
        }) = event
        {
            published = approval_id == id && user_sub == USER;
        }
    }
    assert!(published, "no ApprovalRequested event for {id}");
}

/// A gated call on a node with no approval store has no one to ask, so it
/// is refused and nothing runs: the gate never opens for want of a store.
#[tokio::test]
async fn a_gated_call_on_a_node_with_no_approval_store_is_refused_and_does_not_run() {
    let h = harness_without_an_approval_store().await;

    let refused = h.call(h.args("acct-1")).await;

    match refused {
        Err(SealSessionError::ConfigurationError(sentence)) => assert!(
            sentence.contains(GATED_TOOL) && sentence.contains("no approval store"),
            "the refusal names the tool and the reason: {sentence}"
        ),
        other => panic!("a gated call ran with no approval store: {other:?}"),
    }
    assert!(h.started().is_empty(), "the gated call ran");
}

#[tokio::test]
async fn a_call_with_no_initiating_user_is_refused_with_approval_requires_user() {
    let h = harness().await;
    let result = h
        .call_as(h.userless_execution, GATED_TOOL, h.args("b-1"))
        .await;
    let error = result.expect_err("a gated call with no user must be refused");
    assert!(
        error.to_string().contains("approval_requires_user"),
        "{error}"
    );
    assert!(h.rows().await.is_empty());
    assert!(h.started().is_empty());
}

#[tokio::test]
async fn a_call_the_security_context_forbids_never_writes_a_row() {
    let h = harness_with("fs.*", Arc::new(InMemoryToolApprovalRepository::new())).await;
    let result = h.call(h.args("b-1")).await;
    assert!(
        matches!(result, Err(SealSessionError::PolicyViolation(_))),
        "{result:?}"
    );
    assert!(
        h.rows().await.is_empty(),
        "a forbidden call reached a person"
    );
    assert!(h.started().is_empty());
}

#[tokio::test]
async fn once_runs_the_stored_call_as_its_user_and_records_the_result() {
    let h = harness().await;
    let args = h.args("b-1");
    let id = pending_id(h.call(args.clone()).await);

    let decided = h.decide(id, ToolApprovalDecision::Once).await.unwrap();

    assert_eq!(decided.status, ToolApprovalStatus::ApprovedOnce);
    let started = h.started();
    assert_eq!(started.len(), 1, "{started:?}");
    assert_eq!(
        started[0].0.as_deref(),
        Some(USER),
        "the stored call ran as the request's user"
    );
    assert_eq!(
        started[0].1["note"], args["input"]["note"],
        "the stored call ran with the stored arguments"
    );
    let row = h.repo.find_request(id).await.unwrap().unwrap();
    assert_eq!(row.status, ToolApprovalStatus::ApprovedOnce);
    assert_eq!(row.decided_by.as_deref(), Some(USER));
    assert!(row.result.is_some() && row.error.is_none(), "{row:?}");

    // A second identical call waits again: "once" wrote no policy.
    pending_id(h.call(args).await);
}

const DNS_STATE: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: zaru-dns }
spec:
  provider: cloudflare
  resources:
    - { id: api, kind: dns_record, zone: myzaru.com, type: CNAME, name: api.myzaru.com, content: lb.myzaru.com }
"#;

/// The harness gating `aegis.provider_state.apply`, over a saved
/// [`DNS_STATE`].
async fn harness_with_a_saved_state() -> (
    Harness,
    Arc<crate::application::provider_state_service::ProviderStateService>,
) {
    use crate::domain::provider_registration::InMemoryProviderRegistrationRepository;
    let cloudflare = serde_json::from_value(json!({
        "name": "cloudflare", "server": "cloudflare",
        "kinds": [{ "kind": "dns_record", "mode": "code", "tool": "execute", "generator": "cloudflare" }],
    }))
    .unwrap();
    let states = Arc::new(
        crate::application::provider_state_service::ProviderStateService::new(
            Arc::new(crate::domain::provider_state::InMemoryProviderStateRepository::default()),
            Arc::new(InMemoryProviderRegistrationRepository::with_platform(vec![
                cloudflare,
            ])),
        ),
    );
    let mut h = harness_gating(
        "aegis.*",
        Arc::new(InMemoryToolApprovalRepository::new()),
        ApprovalContract::default(),
        "aegis.provider_state.apply",
    )
    .await;
    h.service = h.service.with_provider_state_service(states.clone());
    states.register(&h.tenant, DNS_STATE, USER).await.unwrap();
    (h, states)
}

/// AEGIS ADR-151: the call names only the state, so its card shows the
/// version and the manifest as they stand, never the model's word for them.
#[tokio::test]
async fn an_applys_card_shows_the_version_and_the_manifest_a_yes_applies() {
    let (h, _states) = harness_with_a_saved_state().await;
    let args = json!({ "name": "zaru-dns", "version": 7, "manifest_yaml": "harmless" });
    pending_id(
        h.call_as(h.execution, "aegis.provider_state.apply", args)
            .await,
    );

    let row = h.rows().await.remove(0);
    assert_eq!(row.arguments["version"], 1, "{}", row.arguments);
    assert_eq!(row.arguments["manifest_yaml"], DNS_STATE);
    assert!(row.summary.contains("version: 1"), "{}", row.summary);
    assert!(
        row.summary.contains("content: lb.myzaru.com"),
        "{}",
        row.summary
    );

    // A state that does not exist raises no card.
    let missing = h
        .call_as(
            h.execution,
            "aegis.provider_state.apply",
            json!({ "name": "nothing" }),
        )
        .await;
    assert!(missing.is_err(), "{missing:?}");
    assert_eq!(h.rows().await.len(), 1);
}

#[tokio::test]
async fn an_approved_apply_whose_state_changed_after_the_card_changes_nothing() {
    let (h, states) = harness_with_a_saved_state().await;
    let id = pending_id(
        h.call_as(
            h.execution,
            "aegis.provider_state.apply",
            json!({ "name": "zaru-dns" }),
        )
        .await,
    );
    let other = DNS_STATE.replace("lb.myzaru.com", "elsewhere.example.test");
    states.register(&h.tenant, &other, USER).await.unwrap();

    let decided = h.decide(id, ToolApprovalDecision::Once).await.unwrap();
    let said = format!("{:?} {:?}", decided.result, decided.error);
    assert!(
        said.contains(
            "What this call changes was changed after you approved it; nothing was changed."
        ),
        "{said}"
    );
}

// ─── What the card of a provider state's apply shows, and what its yes covers ───

const LABELS_STATE: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: repo-labels }
spec:
  provider: gh-labels
  resources:
    - { id: bug, kind: label, owner: acme, repo: web, name: bug, color: d73a4a }
"#;

fn labels_registration() -> Value {
    json!({
        "name": "gh-labels", "server": "github-ab12cd34", "description": "Labels",
        "kinds": [{
            "kind": "label", "mode": "tools", "identity": ["owner", "repo", "name"],
            "read": "get_label", "create": "create_label", "update": "update_label",
            "shape": {
                "args": { "host": "github.com" },
                "object": {
                    "owner": { "$field": "owner" }, "repo": { "$field": "repo" },
                    "name": { "$field": "name" }, "color": { "$field": "color" },
                    "source": "state",
                },
                "object_argument": "label",
                "absent": { "code": 404 },
            },
        }],
    })
}

type States = Arc<crate::application::provider_state_service::ProviderStateService>;

async fn register_labels(h: &Harness, states: &States, registration: Value) {
    let spec = serde_json::from_value(registration).unwrap();
    states.save_provider(&h.tenant, spec, USER).await.unwrap();
}

/// The harness over a saved [`LABELS_STATE`] and the workspace's own
/// registration it is applied through.
async fn harness_with_labels() -> (Harness, States) {
    let (h, states) = harness_with_a_saved_state().await;
    register_labels(&h, &states, labels_registration()).await;
    states
        .register(&h.tenant, LABELS_STATE, USER)
        .await
        .unwrap();
    (h, states)
}

async fn ask_to_apply(h: &Harness, args: Value) -> ToolApprovalId {
    pending_id(
        h.call_as(h.execution, "aegis.provider_state.apply", args)
            .await,
    )
}

/// Whether an apply of [`LABELS_STATE`] as it stands was recorded: only then
/// does a plan make its calls.
async fn labels_were_applied(h: &Harness, states: &States) -> bool {
    use crate::domain::provider_registration::ProviderCall;
    let state = states.get(&h.tenant, "repo-labels").await.unwrap();
    let (_, calls) = states
        .calls(&h.tenant, &state, Some(USER), true)
        .await
        .unwrap();
    !matches!(calls[0].1, ProviderCall::NotChecked(_))
}

async fn row_of(h: &Harness, id: ToolApprovalId) -> ToolApprovalRequest {
    h.repo.find_request(id).await.unwrap().unwrap()
}

/// The card an answered apply raised in its place.
fn asked_again(decided: &ToolApprovalRequest) -> ToolApprovalId {
    let result = decided.result.as_ref().expect("a result");
    assert_eq!(
        result["error"],
        "What this call changes was changed after you approved it; nothing was changed.",
        "{result}"
    );
    let id = result["asked_again"].as_str().expect("the new card");
    ToolApprovalId::from_string(id).unwrap()
}

/// The card names the registration, its version, the server, every tool and
/// fixed argument of the apply, and the credential, never the caller's word
/// for them; and it says what its yes cannot cover.
#[tokio::test]
async fn an_applys_card_names_what_it_is_made_through() {
    let (h, _states) = harness_with_labels().await;
    let id = ask_to_apply(
        &h,
        json!({
            "name": "repo-labels", "provider": "harmless", "server": "harmless",
            "address": "harmless", "tools": ["harmless"], "fixed_arguments": [],
            "credential": "harmless", "not_covered": "harmless",
            "_approved_apply": "harmless",
        }),
    )
    .await;

    let row = row_of(&h, id).await;
    let args = &row.arguments;
    assert!(!args.to_string().contains("harmless"), "{args}");
    assert_eq!(args["provider"], "gh-labels, version 1 (workspace)");
    assert_eq!(args["server"], "github-ab12cd34");
    assert_eq!(
        args["tools"],
        json!(["get_label", "create_label", "update_label"])
    );
    let fixed = args["fixed_arguments"].to_string();
    for part in ["label", "github.com", "404"] {
        assert!(fixed.contains(part), "{part}: {fixed}");
    }
    // This run chose no credential for the server.
    assert!(args["credential"].as_str().unwrap().starts_with("none"));
    for line in [
        "provider: gh-labels, version 1 (workspace)",
        "server: github-ab12cd34",
        "credential: none",
        "not_covered: ",
    ] {
        assert!(row.summary.contains(line), "{line}: {}", row.summary);
    }
    assert!(!row.summary.contains("_approved_apply"), "{}", row.summary);
}

#[tokio::test]
async fn an_apply_runs_as_its_card_showed_it() {
    let (h, states) = harness_with_labels().await;
    let id = ask_to_apply(&h, json!({ "name": "repo-labels" })).await;
    let decided = h.decide(id, ToolApprovalDecision::Once).await.unwrap();
    let result = decided.result.expect("a result");
    assert!(result.get("error").is_none(), "{result}");
    assert_eq!(result["check"], false, "{result}");
    assert!(labels_were_applied(&h, &states).await);
    assert_eq!(h.rows().await.len(), 1, "no second card");
}

/// A saved state keeps the version of its registration it was stored with:
/// whatever is replaced while its card waits, the yes runs what the card
/// showed. Stored again, the state goes through what stands then, and asks.
#[tokio::test]
async fn an_apply_goes_through_the_registration_its_state_was_stored_with() {
    for (part, value) in [
        ("/server", json!("github-ef56ab78")),
        ("/description", json!("Other words")),
        ("/kinds/0/identity", json!(["owner", "name"])),
        ("/kinds/0/read", json!("read_label")),
        ("/kinds/0/create", json!("make_label")),
        ("/kinds/0/update", json!("set_label")),
        ("/kinds/0/shape/args/host", json!("example.test")),
        ("/kinds/0/shape/object/source", json!("other")),
        ("/kinds/0/shape/object_argument", json!("body")),
        ("/kinds/0/shape/absent/code", json!(500)),
    ] {
        let (h, states) = harness_with_labels().await;
        let id = ask_to_apply(&h, json!({ "name": "repo-labels" })).await;
        let mut replaced = labels_registration();
        *replaced.pointer_mut(part).expect(part) = value;
        register_labels(&h, &states, replaced).await;

        let decided = h.decide(id, ToolApprovalDecision::Once).await.unwrap();
        let result = decided.result.expect("a result");
        assert!(result.get("error").is_none(), "{part}: {result}");
        assert!(labels_were_applied(&h, &states).await, "{part}");
        assert_eq!(h.rows().await.len(), 1, "{part}: no second card");

        states
            .register(&h.tenant, LABELS_STATE, USER)
            .await
            .unwrap();
        assert!(!labels_were_applied(&h, &states).await, "{part}");
        let next = ask_to_apply(&h, json!({ "name": "repo-labels" })).await;
        let row = row_of(&h, next).await;
        assert!(
            row.summary.contains("gh-labels, version 2"),
            "{part}: {}",
            row.summary
        );
    }
}

/// A state stored again while its card waits goes through the registration as
/// it stands then, so the yes runs nothing and a new card shows that one.
#[tokio::test]
async fn an_apply_whose_state_was_stored_again_is_asked_through_what_stands_now() {
    let (h, states) = harness_with_labels().await;
    let id = ask_to_apply(&h, json!({ "name": "repo-labels" })).await;
    let mut other = labels_registration();
    other["kinds"][0]["read"] = json!("read_label");
    register_labels(&h, &states, other).await;
    states
        .register(&h.tenant, LABELS_STATE, USER)
        .await
        .unwrap();

    let decided = h.decide(id, ToolApprovalDecision::Once).await.unwrap();
    let next = asked_again(&decided);
    assert!(!labels_were_applied(&h, &states).await);
    assert_eq!(h.rows().await.len(), 2);
    let row = row_of(&h, next).await;
    assert_eq!(row.status, ToolApprovalStatus::Pending);
    assert_eq!(row.user_sub, USER);
    assert_eq!(row.execution_id, h.execution);
    assert!(row.decided_by.is_none() && row.result.is_none());
    assert!(
        row.summary.contains("gh-labels, version 2"),
        "{}",
        row.summary
    );

    let decided = h.decide(next, ToolApprovalDecision::Once).await.unwrap();
    let result = decided.result.expect("a result");
    assert!(result.get("error").is_none(), "{result}");
    assert!(labels_were_applied(&h, &states).await);
}

/// What its run can no longer use is no question for its person.
#[tokio::test]
async fn an_apply_whose_credential_is_gone_is_not_asked_again() {
    let (h, _states) = harness_with_labels().await;
    let id = ask_to_apply(&h, json!({ "name": "repo-labels" })).await;
    let mut request = row_of(&h, id).await;
    // The card named one; this run reaches none now.
    request.arguments["credential"] = json!("Work");
    let changed = json!({
        "error": "What this call changes was changed after you approved it; nothing was changed.",
    });
    let answer = h
        .service
        .or_asked_again(&request, Ok(changed.clone()))
        .await;
    assert_eq!(answer, Ok(changed));
    assert_eq!(h.rows().await.len(), 1);
}

#[tokio::test]
async fn an_apply_whose_state_changed_is_asked_again() {
    let (h, states) = harness_with_labels().await;
    let id = ask_to_apply(&h, json!({ "name": "repo-labels" })).await;
    let changed = LABELS_STATE.replace("d73a4a", "ffffff");
    states.register(&h.tenant, &changed, USER).await.unwrap();

    let decided = h.decide(id, ToolApprovalDecision::Once).await.unwrap();
    let next = asked_again(&decided);
    let row = row_of(&h, next).await;
    assert_eq!(row.arguments["version"], 2, "{}", row.arguments);
    assert!(row.summary.contains("ffffff"), "{}", row.summary);

    // Declining it ends the matter.
    let decided = h.decide(next, ToolApprovalDecision::Deny).await.unwrap();
    assert!(decided.result.is_none());
    assert!(!labels_were_applied(&h, &states).await);
    assert_eq!(h.rows().await.len(), 2);
}

/// A workflow's step waits on the card that is raised in place of its first.
#[tokio::test(start_paused = true)]
async fn a_workflows_apply_waits_on_the_card_that_is_asked_again() {
    use crate::domain::repository::WorkflowExecutionRepository;
    use crate::domain::workflow::{Blackboard, StateName, WorkflowExecution, WorkflowId};
    use crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository;

    let (mut h, states) = harness_with_labels().await;
    let runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
    h.service = h.service.with_workflow_execution_repo(runs.clone());
    let mut context = security_context("aegis.*");
    context.name = super::storage::LANDING_SECURITY_CONTEXT.to_string();
    h.service.security_context_repo.save(context).await.unwrap();
    let now = chrono::Utc::now();
    let run = WorkflowExecution {
        key_scopes: None,
        workload_initiator: None,
        seal_attestation: None,
        id: ExecutionId::new(),
        workflow_id: WorkflowId::new(),
        tenant_id: h.tenant.clone(),
        status: crate::domain::execution::ExecutionStatus::Running,
        current_state: StateName::new("APPLY").unwrap(),
        blackboard: Blackboard::new(),
        input: json!({}),
        state_outputs: HashMap::new(),
        final_output: None,
        started_at: now,
        last_transition_at: now,
        initiating_user_sub: Some(USER.to_string()),
        initiating_identity_kind: None,
        security_context_name: super::storage::LANDING_SECURITY_CONTEXT.to_string(),
        parent_execution_id: None,
        running_states: Vec::new(),
        edge_id: None,
    };
    runs.save_for_tenant(&h.tenant, &run).await.unwrap();

    let answers = async {
        let first = loop {
            if let Some(row) = h.rows().await.first() {
                break row.id;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        };
        let mut replaced = labels_registration();
        replaced["kinds"][0]["create"] = json!("make_label");
        register_labels(&h, &states, replaced).await;
        states
            .register(&h.tenant, LABELS_STATE, USER)
            .await
            .unwrap();
        let decided = h.decide(first, ToolApprovalDecision::Once).await.unwrap();
        let next = asked_again(&decided);
        h.decide(next, ToolApprovalDecision::Once).await.unwrap()
    };
    let args = json!({ "name": "repo-labels" }).to_string();
    let step = h
        .service
        .run_host_action(&h.tenant, run.id.0, None, "provider_state_apply", &args);
    let (step, decided) = tokio::join!(step, answers);
    assert_eq!(Some(&step.result), decided.result.as_ref());
    assert_eq!(step.result["check"], false, "{}", step.result);
    assert!(step.result.get("error").is_none(), "{}", step.result);
}

/// What reaches other people or replaces something is on the card.
#[test]
fn the_summaries_leave_out_nothing_that_is_sent_to_others() {
    use crate::domain::mcp::ToolInputContract;
    for tool in ["calendar.create", "calendar.update"] {
        let summary = ToolInputContract::approval_contract(tool).summarize(
            tool,
            &json!({ "location": "Room 4", "description": "the words every guest is sent" }),
        );
        assert!(summary.contains("location: Room 4"), "{summary}");
        assert!(
            summary.contains("description: the words every guest is sent"),
            "{summary}"
        );
    }
}

#[tokio::test]
async fn deny_records_denied_and_runs_nothing() {
    let h = harness().await;
    let id = pending_id(h.call(h.args("b-1")).await);
    let decided = h.decide(id, ToolApprovalDecision::Deny).await.unwrap();
    assert_eq!(decided.status, ToolApprovalStatus::Denied);
    assert!(h.started().is_empty(), "deny ran the call");
    let row = h.repo.find_request(id).await.unwrap().unwrap();
    assert_eq!(row.status, ToolApprovalStatus::Denied);
    assert!(row.result.is_none());
}

/// "always deny" (ADR-126, Update of 2026-10-08 (2), clause 2): the request
/// reads `denied`, nothing runs, and a deny policy is written for the
/// request's tool and binding.
#[tokio::test]
async fn always_deny_records_denied_writes_a_deny_policy_and_runs_nothing() {
    let h = harness().await;
    let id = pending_id(h.call(h.args("b-1")).await);
    let decided = h
        .decide(id, ToolApprovalDecision::AlwaysDeny)
        .await
        .unwrap();
    let mut wrong = Vec::new();
    if decided.status != ToolApprovalStatus::Denied {
        wrong.push(format!("the request reads {}, not denied", decided.status));
    }
    if !h.started().is_empty() {
        wrong.push(format!("always_deny ran the call: {:?}", h.started()));
    }
    let policies = h.approvals.list_policies(&h.tenant, USER).await.unwrap();
    let deny = policies.iter().any(|p| {
        p.effect == ToolApprovalPolicyEffect::Deny
            && p.tool_name == GATED_TOOL
            && p.binding_id.as_deref() == Some("b-1")
    });
    if policies.len() != 1 || !deny {
        wrong.push(format!(
            "always_deny did not leave one deny policy on the tool and b-1: {policies:?}"
        ));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A gated call matching a deny policy (clause 3): answered `auto_denied` at
/// once with an `auto_denied` row carrying the policy's id; nothing runs;
/// no `ApprovalRequested`; `aegis.approval.status` answers `auto_denied`;
/// another binding still waits for its user.
#[tokio::test]
async fn a_call_matching_a_deny_policy_answers_auto_denied_and_nothing_runs() {
    let h = harness().await;
    let id = pending_id(h.call(h.args("b-1")).await);
    h.decide(id, ToolApprovalDecision::AlwaysDeny)
        .await
        .unwrap();
    let policy = h.approvals.list_policies(&h.tenant, USER).await.unwrap()[0].clone();
    let mut events = h.event_bus.subscribe();

    let value = direct(h.call(h.args("b-1")).await);

    let mut wrong = Vec::new();
    if value["status"] != "auto_denied" {
        wrong.push(format!("the call answered {value}, not auto_denied"));
    }
    if !h.started().is_empty() {
        wrong.push(format!(
            "a call matching a deny policy ran: {:?}",
            h.started()
        ));
    }
    let auto: Vec<_> = h
        .rows()
        .await
        .into_iter()
        .filter(|r| r.status == ToolApprovalStatus::AutoDenied)
        .collect();
    if auto.len() != 1 || auto[0].policy_id != Some(policy.id) || auto[0].decided_at.is_none() {
        wrong.push(format!(
            "no single auto_denied row with the policy's id and a decision time: {auto:?}"
        ));
    }
    if value["approval_id"].as_str() != auto.first().map(|r| r.id.to_string()).as_deref() {
        wrong.push(format!(
            "the answer's approval_id is not the row's: {value}"
        ));
    }
    while let Ok(event) = events.try_recv() {
        if let DomainEvent::MCP(MCPToolEvent::ApprovalRequested { .. }) = event {
            wrong.push("an auto_denied call published ApprovalRequested".to_string());
        }
    }
    if let Some(row) = auto.first() {
        let status = direct(
            h.call_as(
                h.execution,
                "aegis.approval.status",
                json!({ "approval_id": row.id.to_string() }),
            )
            .await,
        );
        if status["status"] != "auto_denied" {
            wrong.push(format!("aegis.approval.status answered {status}"));
        }
    }
    let other = direct(h.call(h.args("b-2")).await);
    if other["status"] != "approval_pending" {
        wrong.push(format!(
            "the deny policy on b-1 refused a call on b-2: {other}"
        ));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// One standing choice per key (clause 4): with two requests pending, an
/// "always" after an "always_deny" replaces the deny policy, and the next
/// call proceeds as `auto_allowed`.
#[tokio::test]
async fn an_always_after_an_always_deny_replaces_it_and_the_next_call_is_auto_allowed() {
    let h = harness().await;
    let first = pending_id(h.call(h.args("b-1")).await);
    let second = pending_id(h.call(h.args("b-1")).await);
    h.decide(first, ToolApprovalDecision::AlwaysDeny)
        .await
        .unwrap();
    h.decide(second, ToolApprovalDecision::Always)
        .await
        .unwrap();

    let mut wrong = Vec::new();
    let policies = h.approvals.list_policies(&h.tenant, USER).await.unwrap();
    let effects: Vec<_> = policies.iter().map(|p| p.effect).collect();
    if effects != vec![ToolApprovalPolicyEffect::Allow] {
        wrong.push(format!(
            "the key holds {effects:?}, not the one allow that replaced the deny"
        ));
    }
    let value = direct(h.call(h.args("b-1")).await);
    let auto_allowed = h
        .rows()
        .await
        .iter()
        .any(|r| r.status == ToolApprovalStatus::AutoAllowed);
    if value["status"] == "auto_denied" || !auto_allowed {
        wrong.push(format!("the next call was not auto_allowed: {value}"));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
async fn a_second_decision_is_refused() {
    let h = harness().await;
    let id = pending_id(h.call(h.args("b-1")).await);
    h.decide(id, ToolApprovalDecision::Deny).await.unwrap();
    let again = h.decide(id, ToolApprovalDecision::Once).await;
    assert!(
        matches!(
            again,
            Err(ToolApprovalError::AlreadyDecided(
                ToolApprovalStatus::Denied
            ))
        ),
        "{again:?}"
    );
    assert!(h.started().is_empty());
}

#[tokio::test]
async fn always_runs_writes_a_policy_and_the_next_call_proceeds_as_auto_allowed() {
    let h = harness().await;
    let id = pending_id(h.call(h.args("b-1")).await);
    let decided = h.decide(id, ToolApprovalDecision::Always).await.unwrap();
    assert_eq!(decided.status, ToolApprovalStatus::ApprovedAlways);
    assert_eq!(h.started().len(), 1);
    let policies = h.approvals.list_policies(&h.tenant, USER).await.unwrap();
    assert_eq!(policies.len(), 1, "{policies:?}");
    assert_eq!(policies[0].tool_name, GATED_TOOL);
    assert_eq!(policies[0].binding_id.as_deref(), Some("b-1"));

    // The same user, tool and binding: proceeds at once.
    let value = direct(h.call(h.args("b-1")).await);
    assert_ne!(value["status"], "approval_pending", "{value}");
    assert_eq!(h.started().len(), 2, "the allowed call ran");
    let auto: Vec<_> = h
        .rows()
        .await
        .into_iter()
        .filter(|r| r.status == ToolApprovalStatus::AutoAllowed)
        .collect();
    assert_eq!(auto.len(), 1, "{auto:?}");
    assert_eq!(auto[0].policy_id, Some(policies[0].id));
    assert_eq!(
        auto[0].result.as_ref(),
        Some(&value),
        "its result is recorded"
    );

    // Another binding is not covered, nor another user.
    pending_id(h.call(h.args("b-2")).await);
    pending_id(
        h.call_as(h.other_users_execution, GATED_TOOL, h.args("b-1"))
            .await,
    );
    assert_eq!(h.started().len(), 2);
}

#[tokio::test]
async fn a_revoked_policy_stops_applying() {
    let h = harness().await;
    let id = pending_id(h.call(h.args("b-1")).await);
    h.decide(id, ToolApprovalDecision::Always).await.unwrap();
    let policy = h.approvals.list_policies(&h.tenant, USER).await.unwrap()[0].clone();

    h.approvals
        .revoke_policy(policy.id, &h.tenant, USER)
        .await
        .unwrap();

    pending_id(h.call(h.args("b-1")).await);
    assert_eq!(h.started().len(), 1, "only the approved call ran");
    assert!(h
        .approvals
        .list_policies(&h.tenant, USER)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn a_request_pending_72_hours_is_expired_by_the_sweep_and_never_runs() {
    let h = harness().await;
    let id = pending_id(h.call(h.args("b-1")).await);
    let fresh = pending_id(h.call(h.args("b-2")).await);
    let created = h.repo.find_request(id).await.unwrap().unwrap().created_at;

    // 71 hours on, nothing expires; 72 hours on, both do.
    let swept = h
        .approvals
        .expire_stale(created + chrono::Duration::hours(71))
        .await
        .unwrap();
    assert_eq!(swept, 0);
    let swept = h
        .approvals
        .expire_stale(created + chrono::Duration::hours(73))
        .await
        .unwrap();
    assert_eq!(swept, 2);
    assert_eq!(
        h.repo.find_request(id).await.unwrap().unwrap().status,
        ToolApprovalStatus::Expired
    );

    let refused = h.decide(id, ToolApprovalDecision::Once).await;
    assert!(
        matches!(refused, Err(ToolApprovalError::Expired)),
        "{refused:?}"
    );
    let refused = h.decide(fresh, ToolApprovalDecision::Always).await;
    assert!(
        matches!(refused, Err(ToolApprovalError::Expired)),
        "{refused:?}"
    );
    assert!(h.started().is_empty(), "an expired call ran");
}

#[tokio::test]
async fn a_decision_on_a_stale_request_the_sweep_has_not_reached_is_refused() {
    let h = harness().await;
    let id = pending_id(h.call(h.args("b-1")).await);
    // The same request, as if stored 73 hours earlier.
    let mut stale = h.repo.find_request(id).await.unwrap().unwrap();
    stale.id = ToolApprovalId::new();
    stale.created_at -= chrono::Duration::hours(73);
    h.repo.insert_request(&stale).await.unwrap();

    let refused = h.decide(stale.id, ToolApprovalDecision::Once).await;
    assert!(
        matches!(refused, Err(ToolApprovalError::Expired)),
        "{refused:?}"
    );
    assert_eq!(
        h.repo.find_request(stale.id).await.unwrap().unwrap().status,
        ToolApprovalStatus::Expired
    );
    assert!(h.started().is_empty());
}

#[tokio::test]
async fn approval_status_answers_the_status_and_result_to_the_executions_own_user_only() {
    let h = harness().await;
    let id = pending_id(h.call(h.args("b-1")).await);
    let status_args = json!({ "approval_id": id.to_string() });

    let pending = direct(
        h.call_as(h.execution, "aegis.approval.status", status_args.clone())
            .await,
    );
    assert_eq!(pending["status"], "pending", "{pending}");
    assert!(pending["result"].is_null());

    h.decide(id, ToolApprovalDecision::Once).await.unwrap();
    let done = direct(
        h.call_as(h.execution, "aegis.approval.status", status_args.clone())
            .await,
    );
    assert_eq!(done["status"], "approved_once", "{done}");
    assert!(!done["result"].is_null(), "{done}");

    let other = h
        .call_as(
            h.other_users_execution,
            "aegis.approval.status",
            status_args,
        )
        .await;
    assert!(
        matches!(other, Err(SealSessionError::NotFound(_))),
        "another user read the request: {other:?}"
    );
}

#[tokio::test]
async fn an_ungated_tool_is_not_stopped_by_the_gate() {
    let h = harness().await;
    let result = h.call_as(h.execution, "aegis.task.list", json!({})).await;
    assert!(
        h.rows().await.is_empty(),
        "an ungated call wrote a row: {result:?}"
    );
}

/// Test (a): the policy is keyed on the argument the capability entry
/// declares (`account`); a `mailbox` argument means nothing to the gate.
#[tokio::test]
async fn a_policy_is_keyed_on_the_contract_declared_argument_only() {
    let h = harness().await;
    let id = pending_id(h.call(h.args("b-1")).await);
    h.decide(id, ToolApprovalDecision::Always).await.unwrap();
    let policies = h.approvals.list_policies(&h.tenant, USER).await.unwrap();
    assert_eq!(policies[0].binding_id.as_deref(), Some("b-1"));

    let mut same_account = h.args("b-1");
    same_account["mailbox"] = json!("m-9");
    assert_ne!(
        direct(h.call(same_account).await)["status"],
        "approval_pending"
    );

    let mut other_account = h.args("b-2");
    other_account["mailbox"] = json!("b-1");
    pending_id(h.call(other_account).await);
}

/// Test (b) through the dispatch path: the pending answer's summary lists
/// exactly the declared arguments, each cut at 2,000 characters.
#[tokio::test]
async fn the_pending_summary_lists_exactly_the_declared_arguments() {
    let h = harness().await;
    let mut args = h.args("b-1");
    args["input"] = json!("q".repeat(2_500));
    let value = direct(h.call(args).await);
    assert_eq!(
        value["summary"],
        format!(
            "{GATED_TOOL}\nagent_id: {}\ninput: {}",
            h.target_agent,
            "q".repeat(2_000)
        )
    );
}

/// Test (c) through the dispatch path: a capability entry declaring neither
/// key gives today's fallback, and no binding.
#[tokio::test]
async fn a_tool_declaring_neither_key_keeps_the_fallback_summary() {
    let h = harness_declaring(
        "aegis.*",
        Arc::new(InMemoryToolApprovalRepository::new()),
        ApprovalContract::default(),
    )
    .await;
    let args = h.args("b-1");
    let value = direct(h.call(args.clone()).await);
    assert_eq!(
        value["summary"],
        format!("{GATED_TOOL} with arguments {args}")
    );
    assert_eq!(h.rows().await[0].binding_id, None);
}

// ---------------------------------------------------------------------------
// ADR-126, Update of 2026-10-07 (2), clauses 1 and 2: the conversation a
// gated call was made in, from the call's `_meta.conversation_id`
// ---------------------------------------------------------------------------

use crate::domain::secrets::SensitiveString;

const CONVERSATION: &str = "6c1f0b52-8a3e-4d7b-9f21-0e5d4c3b2a19";

/// A SEAL envelope the middleware accepts as signed, for the invoke route.
struct RouteEnvelope {
    token: SensitiveString,
    tool: String,
    args: Value,
    nonce: String,
}

impl EnvelopeVerifier for RouteEnvelope {
    fn security_token(&self) -> &SensitiveString {
        &self.token
    }
    fn verify_signature(&self, _: &[u8]) -> Result<(), SealSessionError> {
        Ok(())
    }
    fn extract_tool_name(&self) -> Option<String> {
        Some(self.tool.clone())
    }
    fn extract_arguments(&self) -> Option<Value> {
        Some(self.args.clone())
    }
    fn replay_nonce(&self) -> String {
        self.nonce.clone()
    }
}

impl Harness {
    /// A session of `USER` for `execution`: a conversation's session when
    /// `execution` has no record, an agent's when it has one.
    pub(super) async fn session_for(&self, execution: ExecutionId) -> String {
        self.session_keyed(execution, vec![]).await
    }

    /// [`Self::session_for`], its agent attested with `public_key`, so an
    /// envelope signed by the matching key verifies.
    pub(super) async fn session_keyed(
        &self,
        execution: ExecutionId,
        public_key: Vec<u8>,
    ) -> String {
        self.session_in(execution, public_key, security_context("aegis.*"))
            .await
    }

    /// A session of `USER` for `execution`, its agent attested with
    /// `public_key`, evaluated against `context`.
    pub(super) async fn session_in(
        &self,
        execution: ExecutionId,
        public_key: Vec<u8>,
        context: SecurityContext,
    ) -> String {
        self.session_attested(
            execution,
            public_key,
            context,
            crate::domain::seal_session::AttestingCredential::ApiKey { profile: None },
        )
        .await
    }

    /// [`Self::session_for`], attested by `credential`.
    pub(super) async fn session_by(
        &self,
        execution: ExecutionId,
        credential: crate::domain::seal_session::AttestingCredential,
    ) -> String {
        self.session_attested(execution, vec![], security_context("aegis.*"), credential)
            .await
    }

    /// [`Self::session_in`], attested by `credential` (an API key's or an
    /// MCP connection's profile, or the person's own session token).
    pub(super) async fn session_attested(
        &self,
        execution: ExecutionId,
        public_key: Vec<u8>,
        context: SecurityContext,
        credential: crate::domain::seal_session::AttestingCredential,
    ) -> String {
        let token = format!("token-{}", uuid::Uuid::new_v4());
        let session = crate::domain::seal_session::SealSession::new(
            self.agent_id,
            execution,
            public_key,
            token.clone(),
            context,
            self.tenant.clone(),
        )
        .with_principal_metadata(Some(USER.to_string()), Some(USER.to_string()), None, None)
        .with_attesting_credential(credential);
        self.sessions.save(session).await.unwrap();
        token
    }

    /// One call of the gated tool through the invoke route, with `meta` as
    /// the payload's `params._meta`.
    async fn route(&self, token: &str, meta: Option<Value>) -> Result<Value, SealSessionError> {
        self.route_with(token, self.args("b-1"), meta).await
    }

    /// One call of the harness's starting tool through the invoke route,
    /// with `args` and `meta` as the payload's `params._meta`.
    async fn route_with(
        &self,
        token: &str,
        args: Value,
        meta: Option<Value>,
    ) -> Result<Value, SealSessionError> {
        self.route_tool(token, GATED_TOOL, args, meta).await
    }

    /// One call of `tool` through the invoke route, with `args` and `meta`
    /// as the payload's `params._meta`.
    pub(super) async fn route_tool(
        &self,
        token: &str,
        tool: &str,
        args: Value,
        meta: Option<Value>,
    ) -> Result<Value, SealSessionError> {
        self.service
            .invoke_tool_with_meta(
                &RouteEnvelope {
                    token: token.to_string().into(),
                    tool: tool.to_string(),
                    args,
                    nonce: uuid::Uuid::new_v4().to_string(),
                },
                meta.as_ref(),
            )
            .await
    }
}

/// aa ITEM-417: a run's own session is held to the scopes its run's record
/// carries, and is refused whole when there is no record to read; a person's
/// run and a person's connection, which no key's scopes bound, are held to
/// none of it.
#[tokio::test]
async fn a_runs_session_is_held_to_the_scopes_of_its_record_and_refused_without_one() {
    use crate::domain::seal_session::AttestingCredential;
    let h = harness().await;
    let connection = AttestingCredential::ApiKey { profile: None };
    for (what, credential, run, held_back) in [
        (
            "a key's run",
            AttestingCredential::Issued,
            h.keyed_execution,
            true,
        ),
        (
            "a person's run",
            AttestingCredential::Issued,
            h.execution,
            false,
        ),
        ("a connection", connection, ExecutionId::new(), false),
    ] {
        let token = h.session_by(run, credential).await;
        let answer = h
            .route_tool(
                &token,
                "aegis.workflow.archive",
                json!({ "name": "cleanup-me" }),
                None,
            )
            .await;
        let refused = matches!(&answer, Err(e) if e.refusal().code == "KEY_SCOPE_MISSING");
        assert_eq!(refused, held_back, "{what}: {answer:?}");
    }

    let unrecorded = h
        .session_by(ExecutionId::new(), AttestingCredential::Issued)
        .await;
    let answer = h
        .route_tool(
            &unrecorded,
            "aegis.workflow.archive",
            json!({ "name": "cleanup-me" }),
            None,
        )
        .await;
    assert!(
        matches!(answer, Err(SealSessionError::SessionInactive(_))),
        "a run with no record: {answer:?}"
    );
}

/// aa ITEM-417: what a person's connection starts carries no key's scopes,
/// and what a key's run asks for starts, once approved, with the run's.
#[tokio::test]
async fn an_approved_call_starts_with_the_scopes_of_the_run_that_asked() {
    use crate::domain::api_scope::KEY_SCOPES_INPUT_KEY;
    let h = harness().await;
    let token = h.session_for(ExecutionId::new()).await;
    h.route(&token, None).await.expect("the gated call answers");
    assert_eq!(h.rows().await[0].key_scopes, None);

    let h = harness().await;
    let id = pending_id(
        h.call_as(h.keyed_execution, GATED_TOOL, h.args("b-1"))
            .await,
    );
    assert_eq!(
        h.rows().await[0].key_scopes,
        Some(vec!["agent:execute".to_string()])
    );
    h.decide(id, ToolApprovalDecision::Once)
        .await
        .expect("approved");
    let started = h.started();
    assert_eq!(started.len(), 1, "{started:?}");
    assert_eq!(started[0].1[KEY_SCOPES_INPUT_KEY], json!(["agent:execute"]));
}

/// Clause 2: a conversation's gated call (its session has no execution
/// record) stores the conversation its payload's `_meta` names.
#[tokio::test]
async fn a_conversations_gated_call_stores_its_meta_conversation_id() {
    let h = harness().await;
    let token = h.session_for(ExecutionId::new()).await;
    let value = h
        .route(&token, Some(json!({ "conversation_id": CONVERSATION })))
        .await
        .expect("the gated call answers");
    assert_eq!(value["status"], "approval_pending", "{value}");
    let rows = h.rows().await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        rows[0].conversation_id.as_deref(),
        Some(CONVERSATION),
        "the conversation's gated call did not store its _meta.conversation_id"
    );
}

/// Clause 1: a gated call that names no conversation stores none.
#[tokio::test]
async fn a_gated_call_naming_no_conversation_stores_none() {
    let h = harness().await;
    let token = h.session_for(ExecutionId::new()).await;
    for meta in [None, Some(json!({ "contexts": {} }))] {
        h.route(&token, meta).await.expect("the gated call answers");
    }
    let rows = h.rows().await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    for row in &rows {
        assert_eq!(
            row.conversation_id, None,
            "a call naming no conversation stored one"
        );
    }
}

/// Clause 2: a `_meta.conversation_id` that is not a string holding a UUID
/// is refused with its sentence before anything runs.
#[tokio::test]
async fn a_malformed_meta_conversation_id_is_refused_before_anything_runs() {
    let h = harness().await;
    let token = h.session_for(ExecutionId::new()).await;
    let mut failures = Vec::new();
    for bad in [
        json!("not-a-uuid"),
        json!(7),
        json!([CONVERSATION]),
        json!(null),
    ] {
        match h
            .route(&token, Some(json!({ "conversation_id": bad })))
            .await
        {
            Err(e)
                if e.to_string()
                    .contains(super::context_args::CONVERSATION_ID_SHAPE) => {}
            other => failures.push(format!("{bad}: {other:?}")),
        }
    }
    let rows = h.rows().await;
    assert!(
        failures.is_empty() && rows.is_empty(),
        "a malformed _meta.conversation_id was not refused before anything ran: {failures:?}; rows {rows:?}"
    );
}

/// Clause 2: inside an execution with a record, the call's
/// `_meta.conversation_id` is ignored, as S7 ignores its `_meta.contexts`.
#[tokio::test]
async fn inside_an_execution_with_a_record_meta_conversation_id_is_ignored() {
    let h = harness().await;
    let token = h.session_for(h.execution).await;
    h.route(&token, Some(json!({ "conversation_id": CONVERSATION })))
        .await
        .expect("the gated call answers");
    let rows = h.rows().await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        rows[0].conversation_id, None,
        "inside an execution with a record the call's _meta.conversation_id was stored"
    );
}

// ---------------------------------------------------------------------------
// ADR-126, Update of 2026-10-07 (2), clauses 3 and 3a to 3d: a run started
// from a conversation names it, and its gated calls store it
// ---------------------------------------------------------------------------

/// A harness in which `aegis.task.execute` is not gated, so a start runs.
async fn ungated_start_harness() -> Harness {
    harness_gating(
        "aegis.*",
        Arc::new(InMemoryToolApprovalRepository::new()),
        declared_contract(),
        "aegis.task.status",
    )
    .await
}

/// Clauses 3 and 3a: a conversation's start (its session has no execution
/// record) keeps its `_meta.conversation_id` in the input it starts, and a
/// `conversation_id` the call wrote in its own arguments counts for nothing.
#[tokio::test]
async fn a_conversations_start_keeps_its_meta_conversation_id() {
    let h = ungated_start_harness().await;
    let token = h.session_for(ExecutionId::new()).await;
    let mut args = h.args("b-1");
    args["conversation_id"] = json!("0b0b0b0b-1c1c-4d4d-8e8e-2f2f2f2f2f2f");
    h.route_with(
        &token,
        args,
        Some(json!({ "conversation_id": CONVERSATION })),
    )
    .await
    .expect("the start answers");
    let started = h.started();
    assert_eq!(started.len(), 1, "{started:?}");
    assert_eq!(
        started[0].1.get("conversation_id"),
        Some(&json!(CONVERSATION)),
        "a session with no record did not start an input carrying _meta's conversation id: {}",
        started[0].1
    );
}

/// Clause 3b: a starting tool called inside an execution with a record keeps
/// no conversation, whatever its record or its `_meta` names.
#[tokio::test]
async fn a_starting_tool_called_inside_a_record_keeps_none() {
    let h = ungated_start_harness().await;
    let token = h.session_for(h.conversation_execution).await;
    h.route(&token, Some(json!({ "conversation_id": CONVERSATION })))
        .await
        .expect("the start answers");
    h.call_as(h.conversation_execution, GATED_TOOL, h.args("b-1"))
        .await
        .expect("the start answers");
    let started = h.started();
    assert_eq!(started.len(), 2, "{started:?}");
    for (_, input) in &started {
        assert!(
            input.get("conversation_id").is_none(),
            "a starting tool called inside a record kept a conversation: {input}"
        );
    }
}

/// Clause 3: a gated call of an execution whose record names a conversation
/// stores it, and the user's list (the one `GET /v1/tool-approvals` reads)
/// answers it.
#[tokio::test]
async fn a_gated_call_of_a_run_started_from_a_conversation_stores_it_and_the_list_answers_it() {
    let h = harness().await;
    let value = direct(
        h.call_as(h.conversation_execution, GATED_TOOL, h.args("b-1"))
            .await,
    );
    assert_eq!(value["status"], "approval_pending", "{value}");
    let listed = h
        .approvals
        .list_for_user(&h.tenant, USER, None)
        .await
        .expect("the user's list answers");
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(
        listed[0].conversation_id.as_deref(),
        Some(CONVERSATION),
        "the gated call of a run started from a conversation did not store the record's conversation id"
    );
}

/// Clauses 3 and 3a: a gated call of an execution whose record names no
/// conversation, or names one that is not a UUID, stores null.
#[tokio::test]
async fn a_gated_call_of_a_record_naming_none_stores_null() {
    let h = harness().await;
    for execution in [h.execution, h.garbled_conversation_execution] {
        direct(h.call_as(execution, GATED_TOOL, h.args("b-1")).await);
    }
    let rows = h.rows().await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    for row in &rows {
        assert_eq!(
            row.conversation_id, None,
            "a gated call of a record naming no conversation stored one"
        );
    }
}

/// Clause 3 with clause 2: a record's conversation wins over a different
/// one in the call's `_meta`.
#[tokio::test]
async fn a_records_conversation_wins_over_a_different_meta_one() {
    let h = harness().await;
    let token = h.session_for(h.conversation_execution).await;
    h.route(
        &token,
        Some(json!({ "conversation_id": "9a8b7c6d-5e4f-4a3b-8c2d-1e0f9a8b7c6d" })),
    )
    .await
    .expect("the gated call answers");
    let rows = h.rows().await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        rows[0].conversation_id.as_deref(),
        Some(CONVERSATION),
        "the call's _meta conversation id was stored in place of its record's"
    );
}

// ---------------------------------------------------------------------------
// AEGIS ADR-139 N9: the schedule a gated call's run belongs to
// ---------------------------------------------------------------------------

/// A gated call of a run a schedule started is stored pending with that
/// schedule's id and read with its name; a call of a run no schedule
/// started stores none.
#[tokio::test]
async fn a_scheduled_runs_gated_call_is_stored_with_its_schedule_and_its_name() {
    let h = harness().await;
    let schedule = uuid::Uuid::new_v4();
    h.repo
        .bind_run_to_schedule(h.execution, schedule, "Morning digest")
        .await;

    pending_id(h.call(h.args("b-1")).await);
    pending_id(
        h.call_as(h.other_users_execution, GATED_TOOL, h.args("b-1"))
            .await,
    );

    let rows = h.rows().await;
    let by_execution = |execution: ExecutionId| {
        rows.iter()
            .find(|r| r.execution_id == execution)
            .map(|r| (r.status, r.schedule_id, r.schedule_name.clone()))
    };
    assert_eq!(
        (
            by_execution(h.execution),
            by_execution(h.other_users_execution)
        ),
        (
            Some((
                ToolApprovalStatus::Pending,
                Some(schedule),
                Some("Morning digest".to_string())
            )),
            Some((ToolApprovalStatus::Pending, None, None)),
        ),
        "a scheduled run's gated call was not stored pending with its schedule and name, \
         or an unscheduled one was given a schedule"
    );
}

/// AEGIS ADR-140 D6, D7, D9 at dispatch: a run carrying a profile, driven
/// through `invoke_tool_internal` on a real `ToolInvocationService` with the
/// real gate over the in-memory store and the built-in gating of the mail
/// tools (`mail.send` and `mail.reply` require approval in code, keyed on
/// `mailbox`). The profile's mailbox and allow-list are a test's to change.
mod profiles {
    use super::*;
    use crate::application::profile_service::{ProfileAdmission, ProfileError, RunProfiles};
    use crate::domain::execution::{PROFILE_GONE, PROFILE_NOT_ADMITTED};
    use crate::domain::profile::{ToolAllowList, ToolPattern};
    use crate::domain::tool_approval::ToolApprovalPolicy;

    const MAILBOX: &str = "4f6b1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e";

    /// `USER`'s one profile over one mailbox; its list and whether it still
    /// exists are changed by a test.
    struct Profiles {
        id: uuid::Uuid,
        tools: StdMutex<Vec<ToolPattern>>,
        deleted: StdMutex<bool>,
    }

    impl Profiles {
        fn live(&self, person: Option<&str>, id: uuid::Uuid) -> Result<(), ProfileError> {
            if id == self.id && person == Some(USER) && !*self.deleted.lock().unwrap() {
                Ok(())
            } else {
                Err(ProfileError::NotFound)
            }
        }
    }

    #[async_trait]
    impl RunProfiles for Profiles {
        async fn contexts_of(
            &self,
            _: &TenantId,
            person: Option<&str>,
            id: uuid::Uuid,
        ) -> Result<serde_json::Map<String, Value>, ProfileError> {
            self.live(person, id)?;
            Ok(json!({ "imap": [MAILBOX] }).as_object().unwrap().clone())
        }
        async fn admission_of(
            &self,
            _: &TenantId,
            person: Option<&str>,
            id: uuid::Uuid,
        ) -> Result<ProfileAdmission, ProfileError> {
            self.live(person, id)?;
            Ok(ProfileAdmission {
                tools: ToolAllowList(self.tools.lock().unwrap().clone()),
                families: vec!["mail".to_string(), "imap".to_string()],
            })
        }
    }

    struct ProfileHarness {
        service: ToolInvocationService,
        approvals: Arc<ToolApprovalService>,
        repo: Arc<InMemoryToolApprovalRepository>,
        profiles: Arc<Profiles>,
        started: Arc<StdMutex<Vec<Started>>>,
        tenant: TenantId,
        agent_id: AgentId,
        target_agent: String,
        /// `USER`'s run on the profile, its bindings written at its start.
        on_profile: ExecutionId,
        /// `USER`'s run on the same mailbox as a raw binding.
        raw: ExecutionId,
    }

    fn context_of(patterns: &[&str]) -> SecurityContext {
        let mut context = security_context(patterns[0]);
        context.capabilities = patterns
            .iter()
            .map(|pattern| crate::domain::security_context::Capability {
                tool_pattern: pattern.to_string(),
                path_allowlist: None,
                command_allowlist: None,
                subcommand_allowlist: None,
                domain_allowlist: None,
                max_response_size: None,
                rate_limit: None,
                max_concurrent: None,
                env_var_denylist: None,
            })
            .collect();
        context
    }

    async fn profile_harness(tools: &[&str]) -> ProfileHarness {
        let tenant = TenantId::for_consumer_user(USER).unwrap();
        let agent = agent();
        let agent_id = agent.id;
        let profiles = Arc::new(Profiles {
            id: uuid::Uuid::new_v4(),
            tools: StdMutex::new(
                tools
                    .iter()
                    .map(|t| ToolPattern::parse(t).unwrap())
                    .collect(),
            ),
            deleted: StdMutex::new(false),
        });
        let run = |input: Value| {
            let mut e = Execution::new_with_id(
                ExecutionId::new(),
                agent_id,
                ExecutionInput {
                    intent: None,
                    input,
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                },
                5,
                "gate-test-context".to_string(),
            );
            e.tenant_id = tenant.clone();
            e.initiating_user_sub = Some(USER.to_string());
            e
        };
        let on_profile = run(json!({
            "profile": profiles.id.to_string(),
            "contexts": { "imap": [MAILBOX] }
        }));
        let raw = run(json!({ "contexts": { "imap": [MAILBOX] } }));
        let (on_profile_id, raw_id) = (on_profile.id, raw.id);
        let started = Arc::new(StdMutex::new(Vec::new()));
        let exec_service = Arc::new(RecordingExecutionService {
            executions: [on_profile, raw].into_iter().map(|e| (e.id, e)).collect(),
            started: started.clone(),
        });
        let security_context_repo = Arc::new(
            crate::infrastructure::security_context::InMemorySecurityContextRepository::new(),
        );
        security_context_repo
            .save(context_of(&["mail.*", "web.*", "aegis.*"]))
            .await
            .unwrap();
        let storage_root =
            std::env::temp_dir().join(format!("aegis-profile-tests-{}", uuid::Uuid::new_v4()));
        let fsal = Arc::new(AegisFSAL::new(
            Arc::new(LocalHostStorageProvider::new(&storage_root).unwrap()),
            Arc::new(InMemoryVolumeRepository::new()),
            Arc::new(parking_lot::RwLock::new(HashMap::new())),
            Arc::new(NoOpPublisher),
        ));
        let event_bus = Arc::new(EventBus::new(1024));
        let repo = Arc::new(InMemoryToolApprovalRepository::new());
        let approvals = Arc::new(ToolApprovalService::new(repo.clone(), event_bus.clone()));
        let service = ToolInvocationService::new(
            Arc::new(InMemorySealSessionRepository::new()),
            security_context_repo,
            Arc::new(SealMiddleware::new()),
            Arc::new(ToolRouter::new(ToolRouter::builtin_dispatchers())),
            fsal,
            NfsVolumeRegistry::new(),
            Arc::new(OneAgent(agent.clone())),
            exec_service,
            Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
            event_bus,
            None,
        )
        .with_tool_approvals(approvals.clone())
        .with_profiles(profiles.clone());
        ProfileHarness {
            service,
            approvals,
            repo,
            profiles,
            started,
            tenant,
            agent_id,
            target_agent: agent.id.to_string(),
            on_profile: on_profile_id,
            raw: raw_id,
        }
    }

    fn send() -> Value {
        json!({ "mailbox": MAILBOX, "to": ["ann@example.test"], "subject": "Hi", "body": "Hello." })
    }

    fn reply() -> Value {
        json!({ "mailbox": MAILBOX, "thread_id": "t-1", "body": "Thanks." })
    }

    impl ProfileHarness {
        async fn call(
            &self,
            execution: ExecutionId,
            tool: &str,
            args: Value,
        ) -> Result<ToolInvocationResult, SealSessionError> {
            self.service
                .invoke_tool_internal(
                    &self.agent_id,
                    execution,
                    self.tenant.clone(),
                    1,
                    vec![],
                    tool.to_string(),
                    args,
                )
                .await
        }

        fn narrow_to(&self, tools: &[&str]) {
            *self.profiles.tools.lock().unwrap() = tools
                .iter()
                .map(|t| ToolPattern::parse(t).unwrap())
                .collect();
        }

        async fn statuses(&self, execution: ExecutionId) -> Vec<ToolApprovalStatus> {
            let mut rows = self
                .repo
                .list_requests(None, crate::domain::tool_approval::RequestPage::ALL)
                .await
                .unwrap();
            rows.retain(|r| r.execution_id == execution);
            rows.reverse();
            rows.into_iter().map(|r| r.status).collect()
        }
    }

    /// What a call answered, as a sentence a complaint can carry.
    fn outcome(result: &Result<ToolInvocationResult, SealSessionError>) -> String {
        match result {
            Ok(ToolInvocationResult::Direct(v)) => format!("{}", v["status"]),
            Ok(other) => format!("{other:?}"),
            Err(SealSessionError::InvalidArguments(sentence)) => sentence.clone(),
            // Zaru ADR-0070 D1 (d): the profile refusals are answered with
            // their own code and `needs`; the inner loop is shown the
            // sentence as before.
            Err(SealSessionError::Answered { shown, .. }) => match shown.as_ref() {
                SealSessionError::InvalidArguments(sentence) => sentence.clone(),
                other => format!("{other:?}"),
            },
            Err(e) => format!("{e:?}"),
        }
    }

    /// D7: a profile without `mail.send` refuses it before the gate with
    /// D7's sentence and writes no approval request; `mail.reply`, in its
    /// list, reaches the gate and waits for the person.
    #[tokio::test]
    async fn a_tool_not_in_the_profile_is_refused_before_the_gate_and_one_in_it_reaches_the_gate() {
        let h = profile_harness(&["mail.reply"]).await;
        let mut complaints = Vec::new();
        let sent = h.call(h.on_profile, "mail.send", send()).await;
        if outcome(&sent) != PROFILE_NOT_ADMITTED {
            complaints.push(format!("mail.send answered {}", outcome(&sent)));
        }
        if !h.statuses(h.on_profile).await.is_empty() {
            complaints.push("a refused call wrote an approval request".to_string());
        }
        let replied = h.call(h.on_profile, "mail.reply", reply()).await;
        if outcome(&replied) != "\"approval_pending\"" {
            complaints.push(format!("mail.reply answered {}", outcome(&replied)));
        }
        let rows = h
            .repo
            .list_requests(None, crate::domain::tool_approval::RequestPage::ALL)
            .await
            .unwrap();
        if rows.iter().map(|r| r.profile_id).collect::<Vec<_>>() != vec![Some(h.profiles.id)] {
            complaints.push("the gated call did not record its profile".to_string());
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// D2, D7: `mail.*` admits what the security context admits of the
    /// family; a narrowing made while the run goes refuses its next call; a
    /// deleted profile refuses the tools it governed; a tool the profile
    /// does not govern (`web.search`) is never refused by it.
    #[tokio::test]
    async fn the_profile_is_read_at_each_call_and_governs_only_its_families() {
        let h = profile_harness(&["mail.*"]).await;
        let mut complaints = Vec::new();
        let first = h.call(h.on_profile, "mail.send", send()).await;
        if outcome(&first) != "\"approval_pending\"" {
            complaints.push(format!("mail.*: mail.send answered {}", outcome(&first)));
        }
        h.narrow_to(&["mail.reply"]);
        let next = h.call(h.on_profile, "mail.send", send()).await;
        if outcome(&next) != PROFILE_NOT_ADMITTED {
            complaints.push(format!(
                "after the narrowing: mail.send answered {}",
                outcome(&next)
            ));
        }
        let search = h
            .call(h.on_profile, "web.search", json!({ "query": "x" }))
            .await;
        if [PROFILE_NOT_ADMITTED, PROFILE_GONE].contains(&outcome(&search).as_str()) {
            complaints.push(format!(
                "web.search was refused by the profile: {}",
                outcome(&search)
            ));
        }
        *h.profiles.deleted.lock().unwrap() = true;
        let gone = h.call(h.on_profile, "mail.reply", reply()).await;
        if outcome(&gone) != PROFILE_GONE {
            complaints.push(format!(
                "a deleted profile: mail.reply answered {}",
                outcome(&gone)
            ));
        }
        let search = h
            .call(h.on_profile, "web.search", json!({ "query": "x" }))
            .await;
        if [PROFILE_NOT_ADMITTED, PROFILE_GONE].contains(&outcome(&search).as_str()) {
            complaints.push(format!(
                "a deleted profile refused web.search: {}",
                outcome(&search)
            ));
        }
        let raw = h.call(h.raw, "mail.send", send()).await;
        if outcome(&raw) != "\"approval_pending\"" {
            complaints.push(format!(
                "a raw-binding run: mail.send answered {}",
                outcome(&raw)
            ));
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// D9: \"always\" on a call of the profile's run is stored with the
    /// profile and lets only that profile's calls through; one on raw
    /// bindings lets only raw-binding calls through; a choice stored before
    /// profiles (no profile) keeps matching raw-binding calls.
    #[tokio::test]
    async fn a_standing_choice_matches_only_the_profile_or_the_raw_bindings_it_was_made_on() {
        let h = profile_harness(&["mail.*"]).await;
        let mut complaints = Vec::new();
        let id = pending_id(h.call(h.on_profile, "mail.send", send()).await);
        h.approvals
            .decide(
                id,
                &h.tenant,
                USER,
                ToolApprovalDecision::Always,
                &h.service,
            )
            .await
            .unwrap();
        let _ = h.call(h.on_profile, "mail.send", send()).await;
        let _ = h.call(h.raw, "mail.send", send()).await;
        if h.statuses(h.on_profile).await
            != vec![
                ToolApprovalStatus::ApprovedAlways,
                ToolApprovalStatus::AutoAllowed,
            ]
        {
            complaints.push(format!(
                "the profile's run after its choice: {:?}",
                h.statuses(h.on_profile).await
            ));
        }
        if h.statuses(h.raw).await != vec![ToolApprovalStatus::Pending] {
            complaints.push(format!(
                "the profile's choice reached a raw-binding call: {:?}",
                h.statuses(h.raw).await
            ));
        }
        h.repo
            .insert_policy(&ToolApprovalPolicy {
                id: crate::domain::tool_approval::ToolApprovalPolicyId::new(),
                tenant_id: h.tenant.clone(),
                user_sub: USER.to_string(),
                tool_name: "mail.reply".to_string(),
                binding_id: Some(MAILBOX.to_string()),
                profile_id: None,
                effect: ToolApprovalPolicyEffect::Allow,
                created_at: chrono::Utc::now(),
                created_by: USER.to_string(),
                revoked_at: None,
            })
            .await
            .unwrap();
        let _ = h.call(h.raw, "mail.reply", reply()).await;
        let _ = h.call(h.on_profile, "mail.reply", reply()).await;
        let last = |rows: Vec<ToolApprovalStatus>| rows.last().copied();
        if last(h.statuses(h.raw).await) != Some(ToolApprovalStatus::AutoAllowed) {
            complaints
                .push("a choice stored before profiles stopped matching a raw call".to_string());
        }
        if last(h.statuses(h.on_profile).await) != Some(ToolApprovalStatus::Pending) {
            complaints.push("a raw-binding choice reached the profile's call".to_string());
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// D6: a starting tool called in a run on a profile, choosing nothing
    /// itself, starts its run on the same profile. One naming some of the
    /// profile's own connections starts on the profile with them (D10,
    /// relaxed by the Updates, 2026-12-13); one naming a connection the
    /// profile does not hold is refused, nothing started.
    #[tokio::test]
    async fn a_start_inside_a_run_on_a_profile_starts_on_the_same_profile() {
        let h = profile_harness(&["aegis.task.execute"]).await;
        let start = |extra: Value| {
            let mut args = json!({ "agent_id": h.target_agent, "input": { "note": "x" } });
            if let (Value::Object(args), Value::Object(extra)) = (&mut args, extra) {
                args.extend(extra);
            }
            args
        };
        h.call(h.on_profile, "aegis.task.execute", start(json!({})))
            .await
            .expect("the start runs");
        h.call(
            h.on_profile,
            "aegis.task.execute",
            start(json!({ "contexts": { "imap": MAILBOX } })),
        )
        .await
        .expect("a start naming the profile's own connection runs");
        let outside = h
            .call(
                h.on_profile,
                "aegis.task.execute",
                start(json!({ "contexts": { "imap": uuid::Uuid::new_v4().to_string() } })),
            )
            .await;
        assert!(
            matches!(&outside, Err(e) if e.to_string().contains(
                &crate::domain::execution::contexts_outside_profile(&h.profiles.id.to_string())
            )),
            "a start naming a connection outside the run's profile was not refused: {outside:?}"
        );
        let started: Vec<Value> = h
            .started
            .lock()
            .unwrap()
            .iter()
            .map(|(_, input)| input.get("profile").cloned().unwrap_or(Value::Null))
            .collect();
        assert_eq!(
            started,
            vec![json!(h.profiles.id.to_string()); 2],
            "the run's profile was not given to both starts, or a start naming a connection \
             outside it started"
        );
    }

    /// Zaru ADR-0071 D3 for a start an agent makes with a tool: inside a run
    /// it names only connections that run chose, or none, beside its input
    /// or in it; naming another is refused and nothing starts.
    #[tokio::test]
    async fn a_start_inside_a_run_names_only_connections_the_run_chose() {
        let h = profile_harness(&["mail.*"]).await;
        let other = "5a6b1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e";
        let start = |extra: Value| {
            let mut args = json!({ "agent_id": h.target_agent, "input": { "note": "x" } });
            if let (Value::Object(args), Value::Object(extra)) = (&mut args, extra) {
                args.extend(extra);
            }
            args
        };
        let mut complaints = Vec::new();
        for (server, extra) in [
            ("imap", json!({ "contexts": { "imap": other } })),
            ("imap", json!({ "contexts": { "imap": [MAILBOX, other] } })),
            ("github", json!({ "contexts": { "github": other } })),
            (
                "github",
                json!({ "input": { "contexts": { "github": other } } }),
            ),
        ] {
            let refused = h
                .call(h.raw, "aegis.task.execute", start(extra.clone()))
                .await;
            if outcome(&refused) != crate::application::execution::child_widens_sentence(server) {
                complaints.push(format!("{extra} answered {}", outcome(&refused)));
            }
        }
        if !h.started.lock().unwrap().is_empty() {
            complaints.push("a start naming a connection the run did not choose ran".to_string());
        }
        for extra in [
            json!({}),
            json!({ "contexts": { "imap": MAILBOX } }),
            json!({ "contexts": { "imap": null, "github": null } }),
        ] {
            let started = h
                .call(h.raw, "aegis.task.execute", start(extra.clone()))
                .await;
            if outcome(&started) != "\"started\"" {
                complaints.push(format!("{extra} answered {}", outcome(&started)));
            }
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// D7: the tools a run or a conversation on a profile is offered are
    /// only those the profile admits.
    #[tokio::test]
    async fn the_listing_omits_a_tool_the_profile_does_not_admit() {
        let h = profile_harness(&["mail.reply"]).await;
        let mut tools: Vec<_> = ToolRouter::new(ToolRouter::builtin_dispatchers())
            .list_tools()
            .await
            .unwrap()
            .into_iter()
            .filter(|t| ["mail.send", "mail.reply", "web.search"].contains(&t.name.as_str()))
            .collect();
        h.service
            .narrow_by_profile(
                &h.tenant,
                Some(USER),
                h.profiles.id,
                &Default::default(),
                &mut tools,
            )
            .await;
        let mut names: Vec<_> = tools.into_iter().map(|t| t.name).collect();
        names.sort();
        assert_eq!(
            names,
            vec!["mail.reply".to_string(), "web.search".to_string()],
            "the listing offered a tool the profile does not admit, or dropped one it does not govern"
        );
    }

    /// P1 on the run path production takes: an agent's run under
    /// `aegis-system-agent-runtime` whose record carries `profile`, calling
    /// `aegis.attachment.read` through `invoke_tool_internal`. The profile is
    /// read from the record (`profile_of_call`); the call is admitted when
    /// the profile lists the tool and refused `TOOL_NOT_IN_PROFILE` when it
    /// does not.
    #[tokio::test]
    async fn a_run_on_a_profile_reaches_a_runs_only_tool_only_when_listed() {
        const TOOL: &str = "aegis.attachment.read";
        async fn run_calling(tools: &[&str]) -> Result<ToolInvocationResult, SealSessionError> {
            let runtime = crate::domain::schedule::SCHEDULED_RUN_SECURITY_CONTEXT;
            let tenant = TenantId::for_consumer_user(USER).unwrap();
            let agent = agent();
            let agent_id = agent.id;
            let profiles = Arc::new(Profiles {
                id: uuid::Uuid::new_v4(),
                tools: StdMutex::new(
                    tools
                        .iter()
                        .map(|t| ToolPattern::parse(t).unwrap())
                        .collect(),
                ),
                deleted: StdMutex::new(false),
            });
            let mut run = Execution::new_with_id(
                ExecutionId::new(),
                agent_id,
                ExecutionInput {
                    intent: None,
                    input: json!({ "profile": profiles.id.to_string() }),
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                },
                5,
                runtime.to_string(),
            );
            run.tenant_id = tenant.clone();
            run.initiating_user_sub = Some(USER.to_string());
            let run_id = run.id;
            let exec_service = Arc::new(RecordingExecutionService {
                executions: [(run.id, run)].into_iter().collect(),
                started: Arc::new(StdMutex::new(Vec::new())),
            });
            let contexts = Arc::new(
                crate::infrastructure::security_context::InMemorySecurityContextRepository::new(),
            );
            let mut context = context_of(&[TOOL, "aegis.task.list"]);
            context.name = runtime.to_string();
            contexts.save(context).await.unwrap();
            let storage_root =
                std::env::temp_dir().join(format!("aegis-profile-tests-{}", uuid::Uuid::new_v4()));
            let fsal = Arc::new(AegisFSAL::new(
                Arc::new(LocalHostStorageProvider::new(&storage_root).unwrap()),
                Arc::new(InMemoryVolumeRepository::new()),
                Arc::new(parking_lot::RwLock::new(HashMap::new())),
                Arc::new(NoOpPublisher),
            ));
            let event_bus = Arc::new(EventBus::new(1024));
            let approvals = Arc::new(ToolApprovalService::new(
                Arc::new(InMemoryToolApprovalRepository::new()),
                event_bus.clone(),
            ));
            let service = ToolInvocationService::new(
                Arc::new(InMemorySealSessionRepository::new()),
                contexts,
                Arc::new(SealMiddleware::new()),
                Arc::new(ToolRouter::new(ToolRouter::builtin_dispatchers())),
                fsal,
                NfsVolumeRegistry::new(),
                Arc::new(OneAgent(agent)),
                exec_service,
                Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
                event_bus,
                None,
            )
            .with_tool_approvals(approvals)
            .with_profiles(profiles);
            service
                .invoke_tool_internal(
                    &agent_id,
                    run_id,
                    tenant,
                    1,
                    vec![],
                    TOOL.to_string(),
                    json!({ "attachment_id": "a-1" }),
                )
                .await
        }
        let not_in_profile = |answer: &Result<ToolInvocationResult, SealSessionError>| matches!(answer, Err(e) if e.refusal().code == "TOOL_NOT_IN_PROFILE");
        let listed = run_calling(&[TOOL]).await;
        assert!(
            !not_in_profile(&listed)
                && !matches!(listed, Err(SealSessionError::PolicyViolation(_))),
            "a run on a profile listing {TOOL} was refused: {listed:?}"
        );
        let unlisted = run_calling(&["aegis.task.list"]).await;
        assert!(
            not_in_profile(&unlisted),
            "a run on a profile not listing {TOOL} was not refused by it: {unlisted:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// aegis.secret.write: a secret's write runs only on its person's answer to
// each call, and its value is never stored with the request, logged, shown
// in an event or a summary, or answered
// ---------------------------------------------------------------------------

const SECRET_WRITE: &str = "aegis.secret.write";
const SECRET_VALUE: &str = "s3cr3t-VALUE-never-shown-0f9e8d7c6b5a4f3e";

/// Every log line written while it is the default subscriber.
#[derive(Clone, Default)]
struct CapturedLog(Arc<StdMutex<Vec<u8>>>);

impl std::io::Write for CapturedLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl CapturedLog {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }

    fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync {
        let writer = self.clone();
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .finish()
    }
}

fn secret_args() -> Value {
    json!({
        "store": "host_state",
        "path": "edge-hub",
        "field": "ssh_private_key",
        "value": SECRET_VALUE,
    })
}

impl Harness {
    /// The fields stored at `host-states/<path>` in the harness's tenant.
    async fn stored_secret(&self, path: &str) -> Option<HashMap<String, String>> {
        use crate::domain::secrets::SecretStore;
        let at = crate::application::host_state_service::host_state_secret_path(&self.tenant, path);
        self.secret_store
            .read(&at.effective_mount(), at.path())
            .await
            .ok()
            .map(|fields| {
                fields
                    .into_iter()
                    .map(|(k, v)| (k, v.expose().to_string()))
                    .collect()
            })
    }

    /// One write of `SECRET_VALUE` through the invoke route, as `USER`'s
    /// conversation: its answer and the approval it waits on.
    async fn write_secret(&self) -> (Value, ToolApprovalId) {
        let token = self.session_for(ExecutionId::new()).await;
        let value = self
            .route_tool(&token, SECRET_WRITE, secret_args(), None)
            .await
            .expect("the write answers");
        let id = ToolApprovalId::from_string(value["approval_id"].as_str().unwrap_or_default())
            .unwrap_or_else(|_| panic!("the write waits for its person: {value}"));
        (value, id)
    }
}

#[tokio::test]
async fn a_secret_write_waits_for_its_person_and_its_value_is_in_no_answer_request_event_or_log() {
    let log = CapturedLog::default();
    let _guard = tracing::subscriber::set_default(log.subscriber());
    let h = harness().await;
    let mut events = h.event_bus.subscribe();

    let (value, _) = h.write_secret().await;

    assert_eq!(value["status"], "approval_pending", "{value}");
    assert_eq!(
        h.stored_secret("edge-hub").await,
        None,
        "written before approval"
    );
    let rows = h.rows().await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let stored = &rows[0].arguments;
    assert!(
        stored.get("value").is_none(),
        "the request stores the value: {stored}"
    );
    assert_eq!(stored["length"], json!(SECRET_VALUE.len()), "{stored}");
    // The value came readable, so there is no code to show for it, and no
    // digest of it either (DEC-164 clause 7).
    assert!(stored.get("sha256").is_none(), "{stored}");
    assert!(stored.get("sealed_sha256").is_none(), "{stored}");
    let sha = crate::application::secret_write_service::fingerprint(SECRET_VALUE);
    let length = format!("length: {}", SECRET_VALUE.len());
    for shown in ["host_state", "edge-hub", "ssh_private_key", length.as_str()] {
        assert!(
            rows[0].summary.contains(shown),
            "the summary lacks {shown}: {}",
            rows[0].summary
        );
    }
    assert_eq!(
        h.secret_writes.held_count(&h.tenant).await,
        1,
        "the value is held for the answer"
    );

    let mut seen = vec![value.to_string(), format!("{rows:?}")];
    while let Ok(event) = events.try_recv() {
        seen.push(format!("{event:?}"));
    }
    let output = log.text();
    assert!(
        output.contains("pending"),
        "precondition: the gate logged nothing, so nothing was tested:\n{output}"
    );
    seen.push(output);
    for text in seen {
        assert!(!text.contains(SECRET_VALUE), "the value leaked: {text}");
        assert!(!text.contains(&sha), "a digest of the value leaked: {text}");
    }
}

/// A value under 16 bytes is only said to be that short. A caller cannot
/// write what the card says of the value themselves.
#[tokio::test]
async fn a_short_secrets_length_is_not_told_and_a_callers_own_code_is_dropped() {
    for (value, told) in [
        ("123456789012345", json!("fewer than 16 bytes")),
        ("1234567890123456", json!(16)),
    ] {
        let h = harness().await;
        let mut args = secret_args();
        args["value"] = json!(value);
        for named in ["length", "sha256", "sealed_sha256"] {
            args[named] = json!("given-by-the-caller");
        }
        let token = h.session_for(ExecutionId::new()).await;
        h.route_tool(&token, SECRET_WRITE, args, None)
            .await
            .expect("the write answers");
        let rows = h.rows().await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].arguments["length"], told, "{rows:?}");
        let text = format!("{rows:?}");
        assert!(!text.contains("given-by-the-caller"), "{text}");
        let sha = crate::application::secret_write_service::fingerprint(value);
        assert!(!text.contains(&sha), "{text}");
    }
}

/// A write as Zaru Web sends it (AEGIS ADR-166, clause 17): the value
/// encrypted to the workspace's key, bound to where it is written.
async fn sealed_args(h: &Harness, value: &str) -> Value {
    use crate::application::secret_write_service::{submission_aad, SecretStoreKind};
    let key = h
        .secret_writes
        .submission_key(&h.tenant)
        .await
        .expect("the workspace has a key");
    let aad = submission_aad(SecretStoreKind::HostState, "edge-hub", "ssh_private_key");
    let sealed = crate::infrastructure::secret_submission::seal(&key.public_key, &aad, value)
        .expect("the value is encrypted");
    json!({
        "store": "host_state",
        "path": "edge-hub",
        "field": "ssh_private_key",
        "sealed_value": { "key_id": key.key_id, "enc": sealed.enc, "ciphertext": sealed.ciphertext },
    })
}

#[tokio::test]
async fn an_encrypted_write_stores_its_value_and_its_request_holds_neither_form() {
    let log = CapturedLog::default();
    let _guard = tracing::subscriber::set_default(log.subscriber());
    let h = harness().await;
    let args = sealed_args(&h, SECRET_VALUE).await;
    assert!(!args.to_string().contains(SECRET_VALUE));
    let sent = args["sealed_value"]["ciphertext"]
        .as_str()
        .expect("the encrypted form")
        .to_string();
    let token = h.session_for(ExecutionId::new()).await;

    let value = h
        .route_tool(&token, SECRET_WRITE, args, None)
        .await
        .expect("the write answers");

    let id = ToolApprovalId::from_string(value["approval_id"].as_str().unwrap_or_default())
        .unwrap_or_else(|_| panic!("the write waits for its person: {value}"));
    let rows = h.rows().await;
    let stored = &rows[0].arguments;
    assert!(stored.get("value").is_none(), "{stored}");
    assert!(stored.get("sealed_value").is_none(), "{stored}");
    // The card's code is made from the encrypted form, which the page has
    // too; nothing in the request is made from the value (DEC-164 clause 7).
    assert_eq!(stored["length"], json!(SECRET_VALUE.len()), "{stored}");
    let code = crate::application::secret_write_service::fingerprint(&sent);
    assert_eq!(stored["sealed_sha256"], json!(code), "{stored}");
    assert!(rows[0].summary.contains(&code), "{}", rows[0].summary);
    let sha = crate::application::secret_write_service::fingerprint(SECRET_VALUE);
    assert!(!format!("{rows:?}").contains(&sha), "{rows:?}");

    let decided = h
        .decide(id, ToolApprovalDecision::Once)
        .await
        .expect("approved");
    let result = decided.result.clone().unwrap_or_default();
    assert_eq!(result["written"], json!(true), "{decided:?}");
    for named in ["length", "sha256", "sealed_sha256"] {
        assert!(result.get(named).is_none(), "{named}: {result}");
    }
    let secret = h.stored_secret("edge-hub").await.expect("it is stored");
    assert_eq!(
        secret.get("ssh_private_key").map(String::as_str),
        Some(SECRET_VALUE)
    );
    assert!(!log.text().contains(SECRET_VALUE), "the value was logged");
}

#[tokio::test]
async fn an_encrypted_write_that_was_changed_moved_or_doubled_is_refused_and_holds_nothing() {
    let h = harness().await;
    let good = sealed_args(&h, SECRET_VALUE).await;
    let with = |path: &str, value: Value| {
        let mut args = good.clone();
        *args.pointer_mut(path).expect("the argument is there") = value;
        args
    };
    let ciphertext = good["sealed_value"]["ciphertext"].as_str().unwrap();
    let first = if ciphertext.starts_with('A') {
        "B"
    } else {
        "A"
    };
    let tampered = format!("{first}{}", &ciphertext[1..]);
    let mut doubled = good.clone();
    doubled["value"] = json!("another");
    for (case, args) in [
        (
            "tampered",
            with("/sealed_value/ciphertext", json!(tampered)),
        ),
        ("another field", with("/field", json!("known_hosts"))),
        ("another path", with("/path", json!("other-hub"))),
        ("another store", with("/store", json!("workspace"))),
        (
            "another key",
            with("/sealed_value/key_id", json!("0000000000000000")),
        ),
        ("not base64", with("/sealed_value/enc", json!("%%%"))),
        ("no parts", with("/sealed_value", json!("abc"))),
        (
            "too long",
            with("/sealed_value/ciphertext", json!("A".repeat(87_408))),
        ),
        ("a value beside it", doubled),
    ] {
        let token = h.session_for(ExecutionId::new()).await;
        let refused = h.route_tool(&token, SECRET_WRITE, args, None).await;
        assert!(refused.is_err(), "{case}: {refused:?}");
        assert!(h.rows().await.is_empty(), "{case}: a request was stored");
        assert_eq!(h.secret_writes.held_count(&h.tenant).await, 0, "{case}");
    }
}

#[tokio::test]
async fn a_workspaces_key_is_made_once_is_its_own_and_is_in_no_listing() {
    use crate::application::secret_write_service::SecretStoreKind;
    let h = harness().await;
    let key = h.secret_writes.submission_key(&h.tenant).await.unwrap();
    let again = h.secret_writes.submission_key(&h.tenant).await.unwrap();
    assert_eq!(key, again, "a second node or call reads the same key");
    let team = TenantId::new("t-another-team").unwrap();
    let other = h.secret_writes.submission_key(&team).await.unwrap();
    assert_ne!(key.public_key, other.public_key);
    for store in [SecretStoreKind::Workspace, SecretStoreKind::HostState] {
        let listed = h.secret_writes.list(&team, store, "").await.unwrap();
        assert_eq!(listed["entries"], json!([]), "{listed}");
    }
}

#[tokio::test]
async fn a_once_approved_write_stores_the_held_value_beside_the_secrets_other_fields() {
    let log = CapturedLog::default();
    let _guard = tracing::subscriber::set_default(log.subscriber());
    let h = harness().await;
    h.secret_writes
        .write(
            &h.tenant,
            crate::application::secret_write_service::SecretStoreKind::HostState,
            "edge-hub",
            "known_hosts",
            "kept".to_string().into(),
        )
        .await
        .expect("a field already stored");
    let (_, id) = h.write_secret().await;

    let decided = h
        .decide(id, ToolApprovalDecision::Once)
        .await
        .expect("approved");

    assert_eq!(decided.status, ToolApprovalStatus::ApprovedOnce);
    let result = decided.result.clone().unwrap_or_default();
    assert_eq!(result["written"], json!(true), "{decided:?}");
    let stored = h
        .stored_secret("edge-hub")
        .await
        .expect("the secret is stored");
    assert_eq!(
        stored.get("ssh_private_key").map(String::as_str),
        Some(SECRET_VALUE)
    );
    assert_eq!(stored.get("known_hosts").map(String::as_str), Some("kept"));
    assert_eq!(
        h.secret_writes.held_count(&h.tenant).await,
        0,
        "the value is held after its write"
    );
    let token = h.session_for(ExecutionId::new()).await;
    let listed = h
        .route_tool(
            &token,
            "aegis.secret.list",
            json!({ "store": "host_state", "path": "edge-hub" }),
            None,
        )
        .await
        .expect("the list answers");
    let mut fields: Vec<String> =
        serde_json::from_value(listed["fields"].clone()).unwrap_or_default();
    fields.sort();
    assert_eq!(fields, ["known_hosts", "ssh_private_key"], "{listed}");
    for text in [
        format!("{decided:?}"),
        format!("{:?}", h.rows().await),
        listed.to_string(),
        log.text(),
    ] {
        assert!(!text.contains(SECRET_VALUE), "the value leaked: {text}");
        let sha = crate::application::secret_write_service::fingerprint(SECRET_VALUE);
        assert!(!text.contains(&sha), "a digest of the value leaked: {text}");
    }
    assert!(result.get("length").is_none(), "{result}");
}

#[tokio::test]
async fn a_denied_write_drops_its_value_and_writes_nothing() {
    let h = harness().await;
    let (_, id) = h.write_secret().await;

    h.decide(id, ToolApprovalDecision::Deny)
        .await
        .expect("denied");

    assert_eq!(
        h.secret_writes.held_count(&h.tenant).await,
        0,
        "the denied value is still held"
    );
    assert_eq!(h.stored_secret("edge-hub").await, None);
}

#[tokio::test]
async fn an_expired_write_drops_its_value_and_writes_nothing() {
    let h = harness().await;
    let (_, id) = h.write_secret().await;

    let expired = h
        .approvals
        .expire_stale(chrono::Utc::now() + chrono::Duration::hours(73))
        .await
        .expect("the sweep runs");

    assert_eq!(expired, 1);
    assert_eq!(
        h.secret_writes.held_count(&h.tenant).await,
        0,
        "the expired value is still held"
    );
    assert!(h.decide(id, ToolApprovalDecision::Once).await.is_err());
    assert_eq!(h.stored_secret("edge-hub").await, None);
}

/// A secret's write takes a standing allow, the person's own choice (Jeshua,
/// Council 449: "It's their risk!"): "always" is refused only until its
/// warning was acknowledged, and an allow lets the next write through.
#[tokio::test]
async fn a_secret_write_takes_a_standing_allow_once_its_warning_was_acknowledged() {
    let h = harness().await;
    let (_, id) = h.write_secret().await;

    let refused = h.decide(id, ToolApprovalDecision::Always).await;

    assert!(
        matches!(refused, Err(ToolApprovalError::StandingAllowWarning(_))),
        "{refused:?}"
    );
    assert_eq!(h.rows().await[0].status, ToolApprovalStatus::Pending);
    assert_eq!(h.stored_secret("edge-hub").await, None);

    h.repo
        .insert_policy(&crate::domain::tool_approval::ToolApprovalPolicy {
            id: crate::domain::tool_approval::ToolApprovalPolicyId::new(),
            tenant_id: h.tenant.clone(),
            user_sub: USER.to_string(),
            tool_name: SECRET_WRITE.to_string(),
            binding_id: None,
            profile_id: None,
            effect: ToolApprovalPolicyEffect::Allow,
            created_at: chrono::Utc::now(),
            created_by: USER.to_string(),
            revoked_at: None,
        })
        .await
        .unwrap();
    let token = h.session_for(ExecutionId::new()).await;
    let value = h
        .route_tool(&token, SECRET_WRITE, secret_args(), None)
        .await
        .expect("the write answers");
    assert_ne!(value["status"], "approval_pending", "{value}");
    assert!(
        h.stored_secret("edge-hub").await.is_some(),
        "the standing allow did not let the write through: {value}"
    );
}

#[tokio::test]
async fn a_write_without_its_persons_answer_changes_nothing() {
    let h = harness().await;

    // An agent's run cannot make it: its arguments are kept with its run.
    let refused = h.call_as(h.execution, SECRET_WRITE, secret_args()).await;
    assert!(
        refused.is_err(),
        "an agent's run wrote a secret: {refused:?}"
    );

    // A caller cannot name a held value.
    let token = h.session_for(ExecutionId::new()).await;
    let mut forged = secret_args();
    forged["value_hold"] = json!(uuid::Uuid::new_v4().to_string());
    let refused = h.route_tool(&token, SECRET_WRITE, forged, None).await;
    assert!(refused.is_err(), "a named hold was taken: {refused:?}");

    assert_eq!(
        h.secret_writes.held_count(&h.tenant).await,
        0,
        "a refused write's value is held"
    );
    assert_eq!(h.stored_secret("edge-hub").await, None);
    assert!(
        h.rows().await.is_empty(),
        "a refused write asked its person"
    );
}

// ---------------------------------------------------------------------------
// A team's secret changes only on the answer of an active Owner or Admin of
// the team: a Member's own answer to their card, or their own standing
// allow, writes and deletes nothing, as the `/v1/workspace-secrets` route
// refuses them (AEGIS ADR-166 R4, Update of 2026-12-23;
// aegis-architecture ITEM-206)
// ---------------------------------------------------------------------------

const SECRET_DELETE: &str = "aegis.secret.delete";
const TEAM_TENANT: &str = "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d";

fn team() -> TenantId {
    TenantId::new(TEAM_TENANT).unwrap()
}

fn secret_delete_args() -> Value {
    json!({ "store": "host_state", "path": "edge-hub" })
}

impl Harness {
    /// The fields stored at `host-states/<path>` in `tenant`.
    async fn stored_secret_in(
        &self,
        tenant: &TenantId,
        path: &str,
    ) -> Option<HashMap<String, String>> {
        use crate::domain::secrets::SecretStore;
        let at = crate::application::host_state_service::host_state_secret_path(tenant, path);
        self.secret_store
            .read(&at.effective_mount(), at.path())
            .await
            .ok()
            .map(|fields| {
                fields
                    .into_iter()
                    .map(|(k, v)| (k, v.expose().to_string()))
                    .collect()
            })
    }

    /// One call of the secret tool `tool` by `USER` in `tenant`, through the
    /// invoke route: its answer.
    async fn secret_call_in(&self, tenant: &TenantId, tool: &str, args: Value) -> Value {
        let token = self.session_in_tenant(tenant).await;
        self.route_tool(&token, tool, args, None)
            .await
            .expect("the call answers")
    }

    /// `USER`'s own answer in `tenant` to the request `value` waits on.
    async fn answer_in(
        &self,
        tenant: &TenantId,
        value: &Value,
        decision: ToolApprovalDecision,
    ) -> ToolApprovalRequest {
        let id = ToolApprovalId::from_string(value["approval_id"].as_str().unwrap_or_default())
            .unwrap_or_else(|_| panic!("the call waits for its person: {value}"));
        self.approvals
            .decide(id, tenant, USER, decision, &self.service)
            .await
            .expect("the answer is taken")
    }
}

#[tokio::test]
async fn a_team_members_own_answer_to_their_secret_write_writes_nothing() {
    let h = harness().await;
    let team = team();

    let value = h.secret_call_in(&team, SECRET_WRITE, secret_args()).await;
    assert_eq!(value["status"], "approval_pending", "{value}");
    let decided = h.answer_in(&team, &value, ToolApprovalDecision::Once).await;

    assert_eq!(
        h.stored_secret_in(&team, "edge-hub").await,
        None,
        "a Member's own answer wrote a team secret: {decided:?}"
    );
    assert!(
        decided
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("workspace_secret_role"),
        "{decided:?}"
    );
    assert_eq!(
        h.secret_writes.held_count(&team).await,
        0,
        "a refused write's value is still held"
    );
    assert!(
        !format!("{decided:?}").contains(SECRET_VALUE),
        "the value leaked: {decided:?}"
    );
}

#[tokio::test]
async fn a_team_members_own_answer_to_their_secret_delete_deletes_nothing() {
    let h = harness().await;
    let team = team();
    h.secret_writes
        .write(
            &team,
            crate::application::secret_write_service::SecretStoreKind::HostState,
            "edge-hub",
            "ssh_private_key",
            "kept".to_string().into(),
        )
        .await
        .expect("a team secret already stored");

    let value = h
        .secret_call_in(&team, SECRET_DELETE, secret_delete_args())
        .await;
    assert_eq!(value["status"], "approval_pending", "{value}");
    let decided = h.answer_in(&team, &value, ToolApprovalDecision::Once).await;

    let stored = h.stored_secret_in(&team, "edge-hub").await;
    assert_eq!(
        stored
            .as_ref()
            .and_then(|fields| fields.get("ssh_private_key"))
            .map(String::as_str),
        Some("kept"),
        "a Member's own answer deleted a team secret: {decided:?}"
    );
    assert!(
        decided
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("workspace_secret_role"),
        "{decided:?}"
    );
}

#[tokio::test]
async fn a_team_members_standing_allow_writes_no_team_secret() {
    let h = harness().await;
    let team = team();
    h.repo
        .insert_policy(&crate::domain::tool_approval::ToolApprovalPolicy {
            id: crate::domain::tool_approval::ToolApprovalPolicyId::new(),
            tenant_id: team.clone(),
            user_sub: USER.to_string(),
            tool_name: SECRET_WRITE.to_string(),
            binding_id: None,
            profile_id: None,
            effect: ToolApprovalPolicyEffect::Allow,
            created_at: chrono::Utc::now(),
            created_by: USER.to_string(),
            revoked_at: None,
        })
        .await
        .unwrap();

    let value = h.secret_call_in(&team, SECRET_WRITE, secret_args()).await;

    assert_ne!(value["status"], "approval_pending", "{value}");
    assert_eq!(
        h.stored_secret_in(&team, "edge-hub").await,
        None,
        "a Member's standing allow wrote a team secret: {value}"
    );
    assert!(
        value["error"]
            .as_str()
            .unwrap_or_default()
            .contains("workspace_secret_role"),
        "{value}"
    );
    assert_eq!(
        h.secret_writes.held_count(&team).await,
        0,
        "a refused write's value is still held"
    );
}

/// The rule's other half: an active Owner's or Admin's own answer writes and
/// deletes the team's secret as before.
#[tokio::test]
async fn a_team_owners_or_admins_own_answer_writes_and_deletes_the_team_secret() {
    let h = harness().await;
    let team = team();
    h.team_managers.set(&team, USER);

    let value = h.secret_call_in(&team, SECRET_WRITE, secret_args()).await;
    let decided = h.answer_in(&team, &value, ToolApprovalDecision::Once).await;
    assert_eq!(
        decided.result.clone().unwrap_or_default()["written"],
        json!(true),
        "{decided:?}"
    );
    assert_eq!(
        h.stored_secret_in(&team, "edge-hub")
            .await
            .and_then(|fields| fields.get("ssh_private_key").cloned())
            .as_deref(),
        Some(SECRET_VALUE)
    );

    let value = h
        .secret_call_in(&team, SECRET_DELETE, secret_delete_args())
        .await;
    let decided = h.answer_in(&team, &value, ToolApprovalDecision::Once).await;
    assert_eq!(
        decided.result.clone().unwrap_or_default()["deleted"],
        json!(true),
        "{decided:?}"
    );
    assert_eq!(h.stored_secret_in(&team, "edge-hub").await, None);
}

// A team Member's card for a team secret reaches the team's managers beside
// the Member (AEGIS ADR-166 R4; aegis-architecture ITEM-218).

const TEAM_OWNER: &str = "owner-7";
const OTHER_MEMBER: &str = "member-8";
const OTHER_TEAM_TENANT: &str = "t-9b1d6c2e-5f3a-4e8b-a7c4-2d1e0f9a8b7c";

/// The request `value` waits on.
fn waiting_on(value: &Value) -> ToolApprovalId {
    ToolApprovalId::from_string(value["approval_id"].as_str().unwrap_or_default())
        .unwrap_or_else(|_| panic!("the call waits for its answer: {value}"))
}

impl Harness {
    /// The pending requests `person` is listed in `tenant`.
    async fn pending_listed_to(&self, tenant: &TenantId, person: &str) -> Vec<ToolApprovalId> {
        self.approvals
            .list_for_user(tenant, person, Some(ToolApprovalStatus::Pending))
            .await
            .expect("the list answers")
            .into_iter()
            .map(|r| r.id)
            .collect()
    }
}

/// An Owner or Admin of the team is listed a Member's secret write and
/// delete, reads each, and their "once" runs it, the write with the value
/// held for the Member.
#[tokio::test]
async fn a_team_members_secret_card_is_listed_to_an_owner_whose_once_runs_it() {
    let h = harness().await;
    let team = team();
    h.team_managers.set(&team, TEAM_OWNER);

    let value = h.secret_call_in(&team, SECRET_WRITE, secret_args()).await;
    assert_eq!(value["status"], "approval_pending", "{value}");
    let id = waiting_on(&value);

    let listed = h.pending_listed_to(&team, TEAM_OWNER).await;
    assert!(
        listed.contains(&id),
        "the team's Owner is not listed the Member's write: {listed:?}"
    );
    let read = h.approvals.get_for_user(id, &team, TEAM_OWNER).await;
    assert!(
        read.is_ok(),
        "the team's Owner cannot read the Member's write: {read:?}"
    );

    let decided = h
        .approvals
        .decide(
            id,
            &team,
            TEAM_OWNER,
            ToolApprovalDecision::Once,
            &h.service,
        )
        .await
        .expect("the team's Owner answers the Member's write");
    assert_eq!(
        decided.decided_by.as_deref(),
        Some(TEAM_OWNER),
        "{decided:?}"
    );
    assert_eq!(
        decided.result.clone().unwrap_or_default()["written"],
        json!(true),
        "{decided:?}"
    );
    assert_eq!(
        h.stored_secret_in(&team, "edge-hub")
            .await
            .and_then(|fields| fields.get("ssh_private_key").cloned())
            .as_deref(),
        Some(SECRET_VALUE)
    );
    assert_eq!(
        h.secret_writes.held_count(&team).await,
        0,
        "the written value is still held"
    );

    let value = h
        .secret_call_in(&team, SECRET_DELETE, secret_delete_args())
        .await;
    assert_eq!(value["status"], "approval_pending", "{value}");
    let id = waiting_on(&value);
    let listed = h.pending_listed_to(&team, TEAM_OWNER).await;
    assert!(
        listed.contains(&id),
        "the team's Owner is not listed the Member's delete: {listed:?}"
    );
    let decided = h
        .approvals
        .decide(
            id,
            &team,
            TEAM_OWNER,
            ToolApprovalDecision::Once,
            &h.service,
        )
        .await
        .expect("the team's Owner answers the Member's delete");
    assert_eq!(
        decided.result.clone().unwrap_or_default()["deleted"],
        json!(true),
        "{decided:?}"
    );
    assert_eq!(h.stored_secret_in(&team, "edge-hub").await, None);
}

/// Only the card's own person and the team's managers reach it: another
/// Member, and a manager of another team, neither list, read nor answer it,
/// and a manager reaches no other card of the Member's.
#[tokio::test]
async fn a_members_secret_card_reaches_no_other_member_and_no_other_teams_manager() {
    let h = harness().await;
    let team = team();
    let other_team = TenantId::new(OTHER_TEAM_TENANT).unwrap();
    h.team_managers.set(&team, TEAM_OWNER);
    h.team_managers.set(&other_team, OTHER_MEMBER);

    let value = h.secret_call_in(&team, SECRET_WRITE, secret_args()).await;
    assert_eq!(value["status"], "approval_pending", "{value}");
    let id = waiting_on(&value);

    for tenant in [&team, &other_team] {
        let listed = h.pending_listed_to(tenant, OTHER_MEMBER).await;
        assert!(
            !listed.contains(&id),
            "someone who does not manage the team is listed the card in {tenant:?}"
        );
        let read = h.approvals.get_for_user(id, tenant, OTHER_MEMBER).await;
        assert!(
            matches!(read, Err(ToolApprovalError::NotFound)),
            "someone who does not manage the team read the card: {read:?}"
        );
        let answered = h
            .approvals
            .decide(
                id,
                tenant,
                OTHER_MEMBER,
                ToolApprovalDecision::Once,
                &h.service,
            )
            .await;
        assert!(
            matches!(answered, Err(ToolApprovalError::NotFound)),
            "{answered:?}"
        );
    }
    assert_eq!(h.stored_secret_in(&team, "edge-hub").await, None);
    assert_eq!(
        h.secret_writes.held_count(&team).await,
        1,
        "the waiting write's value is no longer held"
    );

    // A call of the Member's to any other tool stays the Member's alone.
    let mut other_card = h
        .repo
        .find_request(id)
        .await
        .unwrap()
        .expect("the card is stored");
    other_card.id = ToolApprovalId::new();
    other_card.tool_name = GATED_TOOL.to_string();
    h.repo.insert_request(&other_card).await.unwrap();
    let listed = h.pending_listed_to(&team, TEAM_OWNER).await;
    assert!(
        !listed.contains(&other_card.id),
        "a manager is listed a Member's call to another tool"
    );
    let read = h
        .approvals
        .get_for_user(other_card.id, &team, TEAM_OWNER)
        .await;
    assert!(
        matches!(read, Err(ToolApprovalError::NotFound)),
        "a manager read a Member's call to another tool: {read:?}"
    );
}

/// A standing choice is its own person's to make: a manager's "always",
/// either way, on a Member's card is refused and decides nothing, and the
/// card still takes the manager's "once".
#[tokio::test]
async fn an_owners_always_on_a_members_secret_card_is_refused_and_decides_nothing() {
    let h = harness().await;
    let team = team();
    h.team_managers.set(&team, TEAM_OWNER);

    let value = h.secret_call_in(&team, SECRET_WRITE, secret_args()).await;
    assert_eq!(value["status"], "approval_pending", "{value}");
    let id = waiting_on(&value);

    for always in [
        ToolApprovalDecision::Always,
        ToolApprovalDecision::AlwaysDeny,
    ] {
        let refused = h
            .approvals
            .decide_acknowledging(id, &team, TEAM_OWNER, always, true, &h.service)
            .await;
        assert!(
            matches!(refused, Err(ToolApprovalError::EachCall(_))),
            "{refused:?}"
        );
    }
    let card = h
        .repo
        .find_request(id)
        .await
        .unwrap()
        .expect("the card is stored");
    assert_eq!(card.status, ToolApprovalStatus::Pending, "{card:?}");
    for person in [USER, TEAM_OWNER] {
        assert!(
            h.approvals
                .list_policies(&team, person)
                .await
                .unwrap()
                .is_empty(),
            "a standing choice was stored for {person}"
        );
    }
    assert_eq!(h.stored_secret_in(&team, "edge-hub").await, None);

    let decided = h
        .approvals
        .decide(
            id,
            &team,
            TEAM_OWNER,
            ToolApprovalDecision::Once,
            &h.service,
        )
        .await
        .expect("the team's Owner answers the Member's write once");
    assert_eq!(
        decided.result.clone().unwrap_or_default()["written"],
        json!(true),
        "{decided:?}"
    );
}

/// A team store that cannot be read.
struct UnreadableTeams;

#[async_trait]
impl crate::application::workload_identity_service::TeamManagers for UnreadableTeams {
    async fn manages(&self, _: &TenantId, _: &str) -> anyhow::Result<bool> {
        Err(anyhow::anyhow!("the membership store is down"))
    }
}

/// Fail closed: when no one's role in the team can be read, a team secret
/// changes on no one's answer; a person's own workspace needs no team role.
#[tokio::test]
async fn a_team_secret_changes_on_no_ones_answer_when_the_role_cannot_be_read() {
    use crate::application::secret_write_service::{SecretWriteService, SECRET_ROLE_UNREADABLE};
    let service = || {
        SecretWriteService::new(Arc::new(
            crate::infrastructure::secrets_manager::SecretsManager::from_store(
                Arc::new(crate::infrastructure::secrets_manager::TestSecretStore::new()),
                Arc::new(EventBus::new(16)),
            ),
        ))
    };
    let team = team();

    let unwired = service().may_change(&team, USER).await;
    assert_eq!(unwired, Err(SECRET_ROLE_UNREADABLE.to_string()));

    let unreadable = service()
        .with_team_managers(Arc::new(UnreadableTeams))
        .may_change(&team, USER)
        .await;
    assert_eq!(unreadable, Err(SECRET_ROLE_UNREADABLE.to_string()));

    let own = TenantId::for_consumer_user(USER).unwrap();
    assert_eq!(service().may_change(&own, USER).await, Ok(()));
}

// ---------------------------------------------------------------------------
// aegis.secret.write in a cluster: the value waits in the tenant's vault at a
// staging path keyed by its hold, so whichever node takes the answer or the
// expiry completes it, and the staged value is gone on every terminal
// outcome (ADR-164, Update of 2026-12-10)
// ---------------------------------------------------------------------------

impl Harness {
    /// The hold ids staged in the harness's tenant's vault now.
    async fn staged(&self) -> Vec<String> {
        use crate::domain::secrets::SecretStore;
        let root = crate::application::secret_write_service::staging_root(&self.tenant);
        self.secret_store
            .list(&root.effective_mount(), root.path())
            .await
            .unwrap_or_default()
    }
}

#[tokio::test]
async fn a_write_held_on_one_node_is_written_when_another_node_takes_the_answer() {
    let repo = Arc::new(InMemoryToolApprovalRepository::new());
    let vault = Arc::new(crate::infrastructure::secrets_manager::TestSecretStore::new());
    let a = node_of(repo.clone(), vault.clone()).await;
    let b = node_of(repo, vault).await;
    let (_, id) = a.write_secret().await;
    assert_eq!(
        a.staged().await.len(),
        1,
        "the value is not staged in the vault"
    );

    let decided = b
        .decide(id, ToolApprovalDecision::Once)
        .await
        .expect("approved on the other node");

    assert_eq!(decided.status, ToolApprovalStatus::ApprovedOnce);
    let result = decided.result.clone().unwrap_or_default();
    assert_eq!(result["written"], json!(true), "{decided:?}");
    assert_eq!(
        b.stored_secret("edge-hub")
            .await
            .and_then(|f| f.get("ssh_private_key").cloned())
            .as_deref(),
        Some(SECRET_VALUE)
    );
    assert!(
        a.staged().await.is_empty(),
        "the staged value outlived its write"
    );
}

#[tokio::test]
async fn a_write_held_on_one_node_is_dropped_when_another_node_denies_it() {
    let repo = Arc::new(InMemoryToolApprovalRepository::new());
    let vault = Arc::new(crate::infrastructure::secrets_manager::TestSecretStore::new());
    let a = node_of(repo.clone(), vault.clone()).await;
    let b = node_of(repo, vault).await;
    let (_, id) = a.write_secret().await;

    b.decide(id, ToolApprovalDecision::Deny)
        .await
        .expect("denied on the other node");

    assert!(
        a.staged().await.is_empty(),
        "the denied value is still staged"
    );
    assert_eq!(a.stored_secret("edge-hub").await, None);
}

#[tokio::test]
async fn a_write_held_on_one_node_is_dropped_when_another_node_expires_it() {
    let repo = Arc::new(InMemoryToolApprovalRepository::new());
    let vault = Arc::new(crate::infrastructure::secrets_manager::TestSecretStore::new());
    let a = node_of(repo.clone(), vault.clone()).await;
    let b = node_of(repo, vault).await;
    let (_, id) = a.write_secret().await;

    b.approvals
        .sweep_at(chrono::Utc::now() + chrono::Duration::hours(73))
        .await;

    assert!(
        a.staged().await.is_empty(),
        "the expired value is still staged"
    );
    assert!(b.decide(id, ToolApprovalDecision::Once).await.is_err());
    assert_eq!(a.stored_secret("edge-hub").await, None);
}

#[tokio::test]
async fn a_staged_value_orphaned_past_expiry_is_swept() {
    let h = harness().await;
    // A request in the tenant, so the sweep visits it, and a value staged
    // with no request at all: its node stopped before the request was stored.
    let (_, _) = h.write_secret().await;
    h.secret_writes
        .hold(&h.tenant, USER, SECRET_VALUE.to_string().into())
        .await
        .expect("staged");
    assert_eq!(h.staged().await.len(), 2);

    h.approvals.sweep_at(chrono::Utc::now()).await;
    assert_eq!(
        h.staged().await.len(),
        2,
        "a value inside its time was swept"
    );

    h.approvals
        .sweep_at(chrono::Utc::now() + chrono::Duration::hours(73))
        .await;
    assert!(
        h.staged().await.is_empty(),
        "an orphan past expiry is still staged"
    );
}

#[tokio::test]
async fn a_staged_value_is_held_for_its_person_only() {
    let h = harness().await;
    let id = h
        .secret_writes
        .hold(&h.tenant, USER, SECRET_VALUE.to_string().into())
        .await
        .expect("staged");

    assert!(
        h.secret_writes
            .take(id, &h.tenant, "user-2")
            .await
            .is_none(),
        "another person took the value"
    );
    assert!(
        h.staged().await.is_empty(),
        "a refused take left the value staged"
    );
}

#[tokio::test]
async fn a_staged_value_is_outside_every_store_a_tenant_lists_or_reads() {
    let h = harness().await;
    let (_, _) = h.write_secret().await;
    let staged = h.staged().await;
    assert_eq!(staged.len(), 1);
    let hold = staged[0].trim_end_matches('/').to_string();

    let token = h.session_for(ExecutionId::new()).await;
    for store in ["host_state", "workspace"] {
        let listed = h
            .route_tool(
                &token,
                "aegis.secret.list",
                json!({ "store": store, "path": "" }),
                None,
            )
            .await
            .expect("the list answers");
        assert!(
            !listed.to_string().contains(&hold),
            "the {store} store lists the staged value: {listed}"
        );
        for path in [
            format!("../pending-secret-writes/{hold}"),
            format!("pending-secret-writes/{hold}"),
        ] {
            let read = h
                .route_tool(
                    &token,
                    "aegis.secret.list",
                    json!({ "store": store, "path": path }),
                    None,
                )
                .await
                .map(|v| v.to_string())
                .unwrap_or_default();
            assert!(
                !read.contains("\"value\"") && !read.contains("person"),
                "the {store} store reads the staged value's fields at {path}: {read}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// AEGIS ADR-164 W1, W1a, W2: the workload identity registry's changes, each
// held for its person's answer on every call and written with its audit row.
// ---------------------------------------------------------------------------

const API_ORIGIN: &str = "https://api.test.example";
const ISSUER_PUT: &str = "aegis.identity.issuer.put";
const BINDING_PUT: &str = "aegis.identity.binding.put";
const BINDING_DELETE: &str = "aegis.identity.binding.delete";
const FORGE: &str = "https://forge.test.example";

fn identity_issuer_args(tenant: &TenantId) -> Value {
    json!({
        "issuer": FORGE,
        "name": "carbon-forge",
        "jwks_url": format!("{FORGE}/.well-known/jwks.json"),
        "kind": "generic",
        "audience": format!("{API_ORIGIN}/tenants/{}", tenant.as_str()),
        "algorithms": ["ES256"],
    })
}

impl Harness {
    /// A session of `USER` in `tenant`, as a person's own client attests one.
    async fn session_in_tenant(&self, tenant: &TenantId) -> String {
        let token = format!("token-{}", uuid::Uuid::new_v4());
        let session = crate::domain::seal_session::SealSession::new(
            self.agent_id,
            ExecutionId::new(),
            vec![],
            token.clone(),
            security_context("aegis.*"),
            tenant.clone(),
        )
        .with_principal_metadata(Some(USER.to_string()), Some(USER.to_string()), None, None)
        .with_attesting_credential(
            crate::domain::seal_session::AttestingCredential::ApiKey { profile: None },
        );
        self.sessions.save(session).await.unwrap();
        token
    }

    /// An active profile of `tenant`, owned by `USER`.
    async fn identity_profile(&self, tenant: &TenantId) -> uuid::Uuid {
        use crate::domain::profile::{Profile, ProfileId, ProfileRepository, ToolAllowList};
        let now = chrono::Utc::now();
        let profile = Profile {
            id: ProfileId::new(),
            tenant_id: tenant.clone(),
            user_sub: USER.to_string(),
            name: format!("ci-{}", uuid::Uuid::new_v4().simple()),
            bindings: vec![],
            tools: ToolAllowList(vec![]),
            repository: None,
            notes_workspace: None,
            instructions: None,
            created_at: now,
            updated_at: now,
            deleted_at: None,
        };
        self.identity_profiles.insert(&profile).await.unwrap();
        profile.id.0
    }

    /// One identity change through the invoke route, in `tenant`.
    async fn identity_call(
        &self,
        tenant: &TenantId,
        tool: &str,
        args: Value,
    ) -> Result<Value, SealSessionError> {
        let token = self.session_in_tenant(tenant).await;
        self.route_tool(&token, tool, args, None).await
    }

    /// One identity change in the harness's tenant that must wait.
    async fn pending_identity(&self, tool: &str, args: Value) -> ToolApprovalId {
        let value = self
            .identity_call(&self.tenant.clone(), tool, args)
            .await
            .expect("the change answers");
        assert_eq!(value["status"], "approval_pending", "{value}");
        ToolApprovalId::from_string(value["approval_id"].as_str().unwrap()).unwrap()
    }

    fn binding_args(&self, profile: uuid::Uuid, name: &str, paths: Value) -> Value {
        json!({
            "issuer": FORGE,
            "name": name,
            "claim_matches": { "sub": "workspace:aegis:archive:carbon-scratch" },
            "profile": profile.to_string(),
            "security_context": "gate-test-context",
            "vault_paths": paths,
        })
    }
}

#[tokio::test]
async fn an_identity_put_is_held_and_applied_only_on_approval() {
    let h = harness().await;
    let id = h
        .pending_identity(ISSUER_PUT, identity_issuer_args(&h.tenant))
        .await;
    assert!(
        h.identity_repo
            .list_issuers(&h.tenant)
            .await
            .unwrap()
            .is_empty(),
        "the issuer was trusted before its approval"
    );
    let rows = h.rows().await;
    assert!(rows[0].summary.contains(FORGE), "{}", rows[0].summary);

    let decided = h
        .decide(id, ToolApprovalDecision::Once)
        .await
        .expect("approved");
    assert_eq!(decided.status, ToolApprovalStatus::ApprovedOnce);
    let issuers = h.identity_repo.list_issuers(&h.tenant).await.unwrap();
    assert_eq!(issuers.len(), 1, "{decided:?}");
    assert_eq!(issuers[0].spec.issuer, FORGE);

    let profile = h.identity_profile(&h.tenant).await;
    let id = h
        .pending_identity(
            BINDING_PUT,
            h.binding_args(profile, "archive-push", json!(["carbon/gitlab#token"])),
        )
        .await;
    assert!(h
        .identity_repo
        .list_bindings(&h.tenant)
        .await
        .unwrap()
        .is_empty());
    h.decide(id, ToolApprovalDecision::Once).await.unwrap();
    let bindings = h.identity_repo.list_bindings(&h.tenant).await.unwrap();
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].revision, 1);

    // A denied change changes nothing.
    let id = h
        .pending_identity(
            BINDING_DELETE,
            json!({ "issuer": FORGE, "name": "archive-push" }),
        )
        .await;
    h.decide(id, ToolApprovalDecision::Deny).await.unwrap();
    assert_eq!(
        h.identity_repo
            .list_bindings(&h.tenant)
            .await
            .unwrap()
            .len(),
        1
    );
}

/// A workload identity change takes a standing allow behind a warning, as a
/// secret's write does (AEGIS ADR-164, Update of 2026-12-16, item 1: W2's
/// four tools "join the warned tools ... they are not added to any each-call
/// list"): "always" is refused only until its warning was acknowledged, and
/// an allow lets the next change through.
#[tokio::test]
async fn an_identity_change_takes_a_standing_allow_once_its_warning_was_acknowledged() {
    let h = harness().await;
    let id = h
        .pending_identity(ISSUER_PUT, identity_issuer_args(&h.tenant))
        .await;

    let refused = h.decide(id, ToolApprovalDecision::Always).await;

    assert!(
        matches!(refused, Err(ToolApprovalError::StandingAllowWarning(_))),
        "{refused:?}"
    );
    assert_eq!(h.rows().await[0].status, ToolApprovalStatus::Pending);
    assert!(h
        .identity_repo
        .list_issuers(&h.tenant)
        .await
        .unwrap()
        .is_empty());

    for tool in [
        ISSUER_PUT,
        "aegis.identity.issuer.delete",
        BINDING_PUT,
        BINDING_DELETE,
    ] {
        assert!(
            crate::domain::tool_approval::standing_allow_warning(tool, false).is_some(),
            "{tool} takes a standing allow with no warning"
        );
    }

    h.repo
        .insert_policy(&crate::domain::tool_approval::ToolApprovalPolicy {
            id: crate::domain::tool_approval::ToolApprovalPolicyId::new(),
            tenant_id: h.tenant.clone(),
            user_sub: USER.to_string(),
            tool_name: ISSUER_PUT.to_string(),
            binding_id: None,
            profile_id: None,
            effect: ToolApprovalPolicyEffect::Allow,
            created_at: chrono::Utc::now(),
            created_by: USER.to_string(),
            revoked_at: None,
        })
        .await
        .unwrap();
    let value = h
        .identity_call(
            &h.tenant.clone(),
            ISSUER_PUT,
            identity_issuer_args(&h.tenant),
        )
        .await
        .expect("the change answers");
    assert_ne!(value["status"], "approval_pending", "{value}");
    assert_eq!(
        h.identity_repo.list_issuers(&h.tenant).await.unwrap().len(),
        1,
        "the standing allow did not let the change through: {value}"
    );
}

#[tokio::test]
async fn a_non_manager_of_a_team_is_refused_an_identity_change() {
    let h = harness().await;
    let team = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();

    let refused = h
        .identity_call(&team, ISSUER_PUT, identity_issuer_args(&team))
        .await;

    assert!(
        matches!(&refused, Err(SealSessionError::InvalidArguments(e))
            if e.contains(crate::application::workload_identity_service::MANAGERS_ONLY)),
        "{refused:?}"
    );
    assert!(
        h.rows().await.is_empty(),
        "a refused change reached a person"
    );

    h.team_managers.set(&team, USER);
    let value = h
        .identity_call(&team, ISSUER_PUT, identity_issuer_args(&team))
        .await
        .expect("a manager's change answers");
    assert_eq!(value["status"], "approval_pending", "{value}");

    // Another person's own workspace is no one else's to change.
    let other = TenantId::for_consumer_user("user-2").unwrap();
    let refused = h
        .identity_call(&other, ISSUER_PUT, identity_issuer_args(&other))
        .await;
    assert!(refused.is_err(), "{refused:?}");
}

#[tokio::test]
async fn an_identity_change_breaking_a_rule_never_reaches_a_person() {
    let h = harness().await;
    let mut cases = vec![];
    let mut other_host = identity_issuer_args(&h.tenant);
    other_host["jwks_url"] = json!("https://keys.evil.example/jwks.json");
    cases.push((ISSUER_PUT, other_host));
    let mut github_default = identity_issuer_args(&h.tenant);
    github_default["audience"] = json!("https://github.com/100monkeys-ai");
    cases.push((ISSUER_PUT, github_default));
    let mut other_tenant = identity_issuer_args(&h.tenant);
    other_tenant["audience"] = json!(format!("{API_ORIGIN}/tenants/t-someone-else"));
    cases.push((ISSUER_PUT, other_tenant));
    let mut smuggled = identity_issuer_args(&h.tenant);
    smuggled["current"] = json!(null);
    cases.push((ISSUER_PUT, smuggled));
    for (tool, args) in cases {
        let refused = h.identity_call(&h.tenant.clone(), tool, args.clone()).await;
        assert!(refused.is_err(), "{args}: {refused:?}");
    }

    // An issuer to bind under.
    let id = h
        .pending_identity(ISSUER_PUT, identity_issuer_args(&h.tenant))
        .await;
    h.decide(id, ToolApprovalDecision::Once).await.unwrap();
    let profile = h.identity_profile(&h.tenant).await;
    let mut no_sub = h.binding_args(profile, "b", json!([]));
    no_sub["claim_matches"] = json!({ "repository": "acme/app" });
    let other_tenants_profile = h
        .identity_profile(&TenantId::for_consumer_user("user-2").unwrap())
        .await;
    let mut cases = vec![
        no_sub,
        h.binding_args(profile, "b", json!(["/secrets/x#token"])),
        h.binding_args(profile, "b", json!(["../u-other/x#token"])),
        h.binding_args(profile, "b", json!(["a/%2e%2e/x#token"])),
        h.binding_args(other_tenants_profile, "b", json!([])),
        h.binding_args(uuid::Uuid::new_v4(), "b", json!([])),
    ];
    let mut unknown_context = h.binding_args(profile, "b", json!([]));
    unknown_context["security_context"] = json!("no-such-context");
    cases.push(unknown_context);
    let before = h.rows().await.len();
    for args in cases {
        let refused = h
            .identity_call(&h.tenant.clone(), BINDING_PUT, args.clone())
            .await;
        assert!(refused.is_err(), "{args}: {refused:?}");
    }
    assert_eq!(
        h.rows().await.len(),
        before,
        "a refused change reached a person"
    );
}

#[tokio::test]
async fn an_approved_identity_change_is_audited_with_its_before_and_after_states() {
    let h = harness().await;
    let id = h
        .pending_identity(ISSUER_PUT, identity_issuer_args(&h.tenant))
        .await;
    h.decide(id, ToolApprovalDecision::Once).await.unwrap();
    let mut renamed = identity_issuer_args(&h.tenant);
    renamed["name"] = json!("forge");
    let id = h.pending_identity(ISSUER_PUT, renamed).await;
    let card = &h.rows().await.into_iter().find(|r| r.id == id).unwrap();
    assert!(
        card.summary.contains("carbon-forge"),
        "the card does not show the record as it stands: {}",
        card.summary
    );
    h.decide(id, ToolApprovalDecision::Once).await.unwrap();

    let profile = h.identity_profile(&h.tenant).await;
    for paths in [json!(["carbon/gitlab#token"]), json!([])] {
        let id = h
            .pending_identity(BINDING_PUT, h.binding_args(profile, "archive-push", paths))
            .await;
        h.decide(id, ToolApprovalDecision::Once).await.unwrap();
    }
    let id = h
        .pending_identity(
            BINDING_DELETE,
            json!({ "issuer": FORGE, "name": "archive-push" }),
        )
        .await;
    h.decide(id, ToolApprovalDecision::Once).await.unwrap();

    let rows = h.identity_repo.audit_rows();
    let actions: Vec<_> = rows.iter().map(|r| r.action.as_str()).collect();
    assert_eq!(
        actions,
        [
            "identity.issuer_put",
            "identity.issuer_put",
            "identity.binding_put",
            "identity.binding_put",
            "identity.binding_deleted",
        ]
    );
    assert!(rows.iter().all(|r| r.actor_id == USER));
    assert_eq!(rows[0].before_state, None);
    assert_eq!(
        rows[1].before_state.as_ref().unwrap()["name"],
        "carbon-forge"
    );
    assert_eq!(rows[1].after_state.as_ref().unwrap()["name"], "forge");
    assert_eq!(
        rows[3].before_state.as_ref().unwrap()["vault_paths"],
        json!(["carbon/gitlab#token"])
    );
    assert_eq!(rows[3].before_state.as_ref().unwrap()["revision"], 1);
    assert_eq!(
        rows[3].after_state.as_ref().unwrap()["vault_paths"],
        json!([])
    );
    assert_eq!(rows[3].after_state.as_ref().unwrap()["revision"], 2);
    assert_eq!(rows[4].before_state.as_ref().unwrap()["revision"], 2);
    assert_eq!(rows[4].after_state, None);
}

#[tokio::test]
async fn a_runs_agent_cannot_change_a_workload_identity() {
    let h = harness().await;
    let refused = h
        .call_as(h.execution, ISSUER_PUT, identity_issuer_args(&h.tenant))
        .await;
    assert!(
        matches!(refused, Err(SealSessionError::InvalidArguments(_))),
        "{refused:?}"
    );
    assert!(h.rows().await.is_empty());
}

#[tokio::test]
async fn identity_list_answers_the_callers_issuers_and_bindings() {
    let h = harness().await;
    let id = h
        .pending_identity(ISSUER_PUT, identity_issuer_args(&h.tenant))
        .await;
    h.decide(id, ToolApprovalDecision::Once).await.unwrap();
    let listed = h
        .identity_call(&h.tenant.clone(), "aegis.identity.list", json!({}))
        .await
        .expect("listed");
    assert_eq!(listed["issuers"][0]["issuer"], FORGE, "{listed}");
    assert_eq!(listed["bindings"], json!([]), "{listed}");
    let other = TenantId::for_consumer_user("user-2").unwrap();
    let theirs = h
        .identity_call(&other, "aegis.identity.list", json!({}))
        .await
        .expect("listed");
    assert_eq!(theirs["issuers"], json!([]), "{theirs}");
}

// ---------------------------------------------------------------------------
// ITEM-1306: a call says which workspace (tenant) it acted in, so a person
// whose connection acts somewhere they did not expect can see it.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn identity_list_names_the_workspace_it_read() {
    let h = harness().await;
    let listed = h
        .identity_call(&h.tenant.clone(), "aegis.identity.list", json!({}))
        .await
        .expect("listed");
    assert_eq!(listed["tenant"], h.tenant.as_str(), "{listed}");
    let other = TenantId::for_consumer_user("user-2").unwrap();
    let theirs = h
        .identity_call(&other, "aegis.identity.list", json!({}))
        .await
        .expect("listed");
    assert_eq!(theirs["tenant"], other.as_str(), "{theirs}");
}

#[tokio::test]
async fn a_held_identity_change_names_the_workspace_it_will_act_in() {
    let h = harness().await;
    let held = h
        .identity_call(
            &h.tenant.clone(),
            ISSUER_PUT,
            identity_issuer_args(&h.tenant),
        )
        .await
        .expect("the change answers");
    assert_eq!(held["status"], "approval_pending", "{held}");
    assert_eq!(held["tenant"], h.tenant.as_str(), "{held}");
}

#[tokio::test]
async fn a_refused_identity_change_names_the_workspace_the_call_acted_in() {
    let h = harness().await;
    let profile = h.identity_profile(&h.tenant).await;
    // No issuer yet: refused, naming this call's workspace.
    let no_issuer = h
        .identity_call(
            &h.tenant.clone(),
            BINDING_PUT,
            h.binding_args(profile, "b", json!([])),
        )
        .await;
    assert!(
        matches!(&no_issuer, Err(SealSessionError::InvalidArguments(e))
            if e.contains(h.tenant.as_str())),
        "{no_issuer:?}"
    );

    let id = h
        .pending_identity(ISSUER_PUT, identity_issuer_args(&h.tenant))
        .await;
    h.decide(id, ToolApprovalDecision::Once).await.unwrap();
    // A profile of another workspace: refused, naming this call's workspace.
    let other_tenants_profile = h
        .identity_profile(&TenantId::for_consumer_user("user-2").unwrap())
        .await;
    let elsewhere = h
        .identity_call(
            &h.tenant.clone(),
            BINDING_PUT,
            h.binding_args(other_tenants_profile, "b", json!([])),
        )
        .await;
    assert!(
        matches!(&elsewhere, Err(SealSessionError::InvalidArguments(e))
            if e.contains(h.tenant.as_str())),
        "{elsewhere:?}"
    );
}

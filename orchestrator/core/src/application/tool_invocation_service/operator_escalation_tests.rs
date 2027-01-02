//! The operator escalation in the SEAL tool path (AEGIS ADR-129 D17 to
//! D20), driven through `invoke_tool` on a real `ToolInvocationService`: a
//! SEAL session attested under an escalation (as `/v1/seal/attest` binds
//! it), a real `OperatorEscalationService` over the in-memory store, and an
//! execution service and store holding one execution in the operator's home
//! tenant and one in another tenant. The operator's federated record is a
//! stub [`OperatorRoleLookup`] (ADR-129 — Updates, V9).

use super::*;
use crate::application::operator_escalation_service::{OperatorEscalationService, RedeemingKey};
use crate::application::profile_service::{ProfileAdmission, ProfileError, RunProfiles};
use crate::application::run_access::RunsShown;
use crate::application::tool_approval_service::ToolApprovalService;
use crate::domain::agent::{Agent, AgentManifest};
use crate::domain::events::{ExecutionEvent, TenantEvent};
use crate::domain::execution::{Execution, ExecutionId, ExecutionInput, Iteration};
use crate::domain::iam::AegisRole;
use crate::domain::node_config::OperatorEscalationConfig;
use crate::domain::operator_escalation::{
    audit_action, EscalationEndReason, OperatorEscalation, OperatorEscalationRepository,
    OperatorRecord, OperatorRoleLookup, RoleLookupError,
};
use crate::domain::repository::{AgentVersion, ExecutionRepository, WorkflowExecutionRepository};
use crate::domain::seal_session::{SealOperatorEscalation, SealSession};
use crate::domain::secrets::SensitiveString;
use crate::domain::security_context::SecurityContext;
use crate::domain::tool_approval::ToolApprovalRepository;
use crate::infrastructure::event_bus::DomainEvent;
use crate::infrastructure::repositories::postgres_operator_escalation::InMemoryOperatorEscalationRepository;
use crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;
use crate::infrastructure::repositories::{
    InMemoryExecutionRepository, InMemoryVolumeRepository, InMemoryWorkflowExecutionRepository,
};
use crate::infrastructure::seal::session_repository::InMemorySealSessionRepository;
use crate::infrastructure::storage::LocalHostStorageProvider;
use crate::infrastructure::tool_router::ToolRouter;
use async_trait::async_trait;
use futures::Stream;
use serde_json::json;
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex as StdMutex;

const CONSUMER_SUB: &str = "8d4e0000-operator";
const OTHER_SUB: &str = "9e5f0000-someone";
const SYSTEM_SUB: &str = "system-sub-of-the-operator";
const OPERATOR_CONTEXT: &str = "aegis-system-operator";

fn home() -> TenantId {
    TenantId::for_consumer_user(CONSUMER_SUB).unwrap()
}

fn other() -> TenantId {
    TenantId::for_consumer_user(OTHER_SUB).unwrap()
}

fn execution_in(tenant: &TenantId) -> Execution {
    let mut e = Execution::new_with_id(
        ExecutionId::new(),
        AgentId::new(),
        ExecutionInput {
            intent: Some("an intent".to_string()),
            input: json!({}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        },
        5,
        "zaru-pro".to_string(),
    );
    e.tenant_id = tenant.clone();
    e
}

/// Executions of two tenants, read with the tenant check the real service
/// makes: a `*_for_tenant` read of another tenant's execution fails.
struct TwoTenantExecutions {
    executions: HashMap<ExecutionId, Execution>,
}

#[async_trait]
impl ExecutionService for TwoTenantExecutions {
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
    async fn get_execution_for_tenant(
        &self,
        tenant: &TenantId,
        id: ExecutionId,
    ) -> Result<Execution> {
        self.executions
            .get(&id)
            .filter(|e| &e.tenant_id == tenant)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Execution not found"))
    }
    async fn get_execution_unscoped(&self, id: ExecutionId) -> Result<Execution> {
        self.executions
            .get(&id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Execution not found"))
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
        tenant: &TenantId,
        _: Option<AgentId>,
        _: Option<crate::domain::workflow::WorkflowId>,
        _: usize,
        _: usize,
    ) -> Result<Vec<Execution>> {
        Ok(self
            .executions
            .values()
            .filter(|e| &e.tenant_id == tenant)
            .cloned()
            .collect())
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

/// A Zaru SEAL session's agent id names no registered agent.
struct NoAgents;

#[async_trait]
impl AgentLifecycleService for NoAgents {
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
        anyhow::bail!("no agent")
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
        Ok(vec![])
    }
    async fn lookup_agent_for_tenant(&self, _: &TenantId, _: &str) -> Result<Option<AgentId>> {
        Ok(None)
    }
    async fn lookup_agent_visible_for_tenant(
        &self,
        _: &TenantId,
        _: &str,
    ) -> Result<Option<AgentId>> {
        Ok(None)
    }
    async fn lookup_agent_for_tenant_with_version(
        &self,
        _: &TenantId,
        _: &str,
        _: &str,
    ) -> Result<Option<AgentId>> {
        Ok(None)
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

struct NoOpPublisher;

#[async_trait]
impl crate::domain::fsal::EventPublisher for NoOpPublisher {
    async fn publish_storage_event(&self, _event: crate::domain::events::StorageEvent) {}
}

/// One SEAL envelope: a tool call on a session's token.
struct Envelope {
    token: SensitiveString,
    tool: String,
    args: Value,
    nonce: String,
}

impl EnvelopeVerifier for Envelope {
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

fn operator_context() -> SecurityContext {
    SecurityContext {
        name: OPERATOR_CONTEXT.to_string(),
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
    }
}

/// The canonical dispatchers with `requires_approval` on `tool`, as the
/// production configuration gates `aegis.system.info` (ADR-126).
fn dispatchers_gating(tool: &str) -> Vec<crate::domain::node_config::BuiltinDispatcherConfig> {
    ToolRouter::builtin_dispatchers()
        .into_iter()
        .map(|mut d| {
            for cap in &mut d.capabilities {
                if cap.name == tool {
                    cap.requires_approval = true;
                }
            }
            d
        })
        .collect()
}

/// The operator's federated record in the system realm, as a stub answer
/// (ADR-129 — Updates, V9: "the trigger's tests need a stub").
struct StubRoleLookup {
    answer: StdMutex<Result<OperatorRecord, RoleLookupError>>,
    calls: AtomicUsize,
}

impl StubRoleLookup {
    fn new() -> Self {
        Self {
            answer: StdMutex::new(Ok(OperatorRecord::Found {
                aegis_role: Some("aegis:operator".to_string()),
            })),
            calls: AtomicUsize::new(0),
        }
    }

    fn answer(&self, answer: Result<OperatorRecord, RoleLookupError>) {
        *self.answer.lock().unwrap() = answer;
    }

    fn holds(&self, role: &AegisRole) {
        self.answer(Ok(OperatorRecord::Found {
            aegis_role: Some(role.as_claim_str().to_string()),
        }));
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl OperatorRoleLookup for StubRoleLookup {
    async fn lookup(&self, system_sub: &str) -> Result<OperatorRecord, RoleLookupError> {
        assert_eq!(
            system_sub, SYSTEM_SUB,
            "the lookup reads the escalation's system sub"
        );
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.answer.lock().unwrap().clone()
    }
}

struct Harness {
    service: ToolInvocationService,
    role_lookup: Option<Arc<StubRoleLookup>>,
    sessions: Arc<InMemorySealSessionRepository>,
    escalations: Arc<OperatorEscalationService>,
    escalation_repo: Arc<InMemoryOperatorEscalationRepository>,
    approvals_repo: Arc<InMemoryToolApprovalRepository>,
    event_bus: Arc<EventBus>,
    now: Arc<StdMutex<chrono::DateTime<chrono::Utc>>>,
    other_execution: ExecutionId,
    other_workflow_execution: ExecutionId,
    /// A run in the operator's context with no escalation behind it, as a
    /// tenant user's run is today (AEGIS security-audits/014 §4).
    operator_context_execution: ExecutionId,
    /// A run an operator started in the operator's context: its person the
    /// operator, its recorded kind `Operator` (security-audits/014 §5, B's
    /// caveat).
    operator_run_execution: ExecutionId,
    /// The same operator's run with no kind recorded, as a row written
    /// before the kind was recorded reads.
    unrecorded_operator_run_execution: ExecutionId,
    /// Runs in the operator's context recorded as a consumer, a tenant user
    /// and a service account.
    recorded_non_operator_runs: Vec<(&'static str, ExecutionId)>,
    /// The consumer's run on the profile [`KEY_PROFILE`].
    profiled_run_execution: ExecutionId,
}

fn operator_kind() -> crate::domain::iam::IdentityKind {
    crate::domain::iam::IdentityKind::Operator {
        aegis_role: AegisRole::Operator,
    }
}

/// The recorded kinds that are not an operator's: a consumer, a tenant user
/// and a service account.
fn non_operator_kinds() -> Vec<(&'static str, crate::domain::iam::IdentityKind)> {
    vec![
        (
            "consumer",
            crate::domain::iam::IdentityKind::ConsumerUser {
                zaru_tier: crate::domain::iam::ZaruTier::Enterprise,
                tenant_id: home(),
            },
        ),
        (
            "tenant user",
            crate::domain::iam::IdentityKind::TenantUser {
                tenant_slug: "acme".to_string(),
            },
        ),
        (
            "service account",
            crate::domain::iam::IdentityKind::ServiceAccount {
                client_id: "aegis-sdk".to_string(),
            },
        ),
    ]
}

/// A run in the operator's context, its person `sub`, its recorded kind
/// `kind`.
fn operator_context_run(sub: &str, kind: Option<crate::domain::iam::IdentityKind>) -> Execution {
    let mut e = execution_in(&home());
    e.security_context_name = OPERATOR_CONTEXT.to_string();
    e.initiating_user_sub = Some(sub.to_string());
    e.initiating_user_kind = kind;
    e
}

async fn harness() -> Harness {
    harness_with(Some(Arc::new(StubRoleLookup::new()))).await
}

/// `role_lookup: None` is a node with no Keycloak admin client (V5).
async fn harness_with(role_lookup: Option<Arc<StubRoleLookup>>) -> Harness {
    let home_exec = execution_in(&home());
    let other_exec = execution_in(&other());
    let other_execution = other_exec.id;
    let mut operator_context_exec = execution_in(&home());
    operator_context_exec.security_context_name = OPERATOR_CONTEXT.to_string();
    operator_context_exec.initiating_user_sub = Some(OTHER_SUB.to_string());
    let operator_context_execution = operator_context_exec.id;
    let operator_run = operator_context_run(SYSTEM_SUB, Some(operator_kind()));
    let operator_run_execution = operator_run.id;
    let unrecorded_operator_run = operator_context_run(SYSTEM_SUB, None);
    let unrecorded_operator_run_execution = unrecorded_operator_run.id;
    let non_operator_runs: Vec<(&'static str, Execution)> = non_operator_kinds()
        .into_iter()
        .map(|(label, kind)| (label, operator_context_run(OTHER_SUB, Some(kind))))
        .collect();
    let mut profiled_run = execution_in(&home());
    profiled_run.input.input = json!({ "profile": KEY_PROFILE });
    profiled_run.initiating_user_sub = Some(CONSUMER_SUB.to_string());
    let profiled_run_execution = profiled_run.id;
    let recorded_non_operator_runs = non_operator_runs
        .iter()
        .map(|(label, e)| (*label, e.id))
        .collect();

    let store = Arc::new(InMemoryExecutionRepository::new());
    store.save_for_tenant(&home(), &home_exec).await.unwrap();
    store.save_for_tenant(&other(), &other_exec).await.unwrap();

    let workflow_store = Arc::new(InMemoryWorkflowExecutionRepository::new());
    let other_workflow_execution = ExecutionId::new();
    workflow_store
        .save_for_tenant(
            &other(),
            &crate::domain::workflow::WorkflowExecution {
                key_scopes: None,
                workload_initiator: None,
                seal_attestation: None,
                id: other_workflow_execution,
                workflow_id: crate::domain::workflow::WorkflowId::new(),
                tenant_id: other(),
                status: crate::domain::execution::ExecutionStatus::Running,
                current_state: crate::domain::workflow::StateName::new("START").unwrap(),
                blackboard: crate::domain::workflow::Blackboard::new(),
                input: json!({}),
                state_outputs: HashMap::new(),
                final_output: None,
                started_at: chrono::Utc::now(),
                last_transition_at: chrono::Utc::now(),
                initiating_user_sub: None,
                initiating_identity_kind: None,
                security_context_name: "aegis-system-operator".to_string(),
                parent_execution_id: None,
                running_states: Vec::new(),
                edge_id: None,
            },
        )
        .await
        .unwrap();

    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    security_context_repo
        .save(operator_context())
        .await
        .unwrap();
    // The consumer's plan context (Zaru ADR-0069 D7): what an escalated
    // session adds to the operator's tools for its person.
    let mut plan = operator_context();
    plan.name = "zaru-free".to_string();
    plan.capabilities[0].tool_pattern = "mail.*".to_string();
    security_context_repo.save(plan).await.unwrap();

    let router = Arc::new(ToolRouter::new(dispatchers_gating("aegis.system.info")));
    let storage_root =
        std::env::temp_dir().join(format!("aegis-escalation-tests-{}", uuid::Uuid::new_v4()));
    let fsal = Arc::new(AegisFSAL::new(
        Arc::new(LocalHostStorageProvider::new(&storage_root).unwrap()),
        Arc::new(InMemoryVolumeRepository::new()),
        Arc::new(parking_lot::RwLock::new(HashMap::new())),
        Arc::new(NoOpPublisher),
    ));

    let now = Arc::new(StdMutex::new(chrono::Utc::now()));
    let clock = now.clone();
    let escalation_repo = Arc::new(InMemoryOperatorEscalationRepository::new());
    let mut escalations = OperatorEscalationService::new(
        escalation_repo.clone(),
        OperatorEscalationConfig::default(),
    )
    .with_clock(move || *clock.lock().unwrap());
    if let Some(lookup) = &role_lookup {
        escalations = escalations.with_role_lookup(lookup.clone());
    }
    let escalations = Arc::new(escalations);
    let event_bus = Arc::new(EventBus::new(1024));
    let approvals_repo = Arc::new(InMemoryToolApprovalRepository::new());
    let sessions = Arc::new(InMemorySealSessionRepository::new());
    let service = ToolInvocationService::new(
        sessions.clone(),
        security_context_repo,
        Arc::new(SealMiddleware::new()),
        router,
        fsal,
        NfsVolumeRegistry::new(),
        Arc::new(NoAgents),
        Arc::new(TwoTenantExecutions {
            executions: [
                home_exec,
                other_exec,
                operator_context_exec,
                operator_run,
                unrecorded_operator_run,
                profiled_run,
            ]
            .into_iter()
            .chain(non_operator_runs.into_iter().map(|(_, e)| e))
            .map(|e| (e.id, e))
            .collect(),
        }),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        event_bus.clone(),
        None,
    )
    .with_workflow_execution_repo(workflow_store)
    .with_tool_approvals(Arc::new(ToolApprovalService::new(
        approvals_repo.clone(),
        event_bus.clone(),
    )))
    .with_operator_escalations(escalations.clone())
    .with_execution_repository(store);
    Harness {
        service,
        role_lookup,
        sessions,
        escalations,
        escalation_repo,
        approvals_repo,
        event_bus,
        now,
        other_execution,
        other_workflow_execution,
        operator_context_execution,
        operator_run_execution,
        unrecorded_operator_run_execution,
        recorded_non_operator_runs,
        profiled_run_execution,
    }
}

impl Harness {
    /// Mint and redeem a code for a new key, as the operator with `role`,
    /// whose federated record holds that role.
    async fn escalate(&self, role: AegisRole) -> OperatorEscalation {
        if let Some(lookup) = &self.role_lookup {
            lookup.holds(&role);
        }
        let minted = self
            .escalations
            .mint(SYSTEM_SUB, CONSUMER_SUB, role)
            .await
            .unwrap();
        self.escalations
            .redeem(
                &RedeemingKey {
                    api_key_id: uuid::Uuid::new_v4(),
                    user_id: CONSUMER_SUB.to_string(),
                    has_stored_role: false,
                },
                &minted.code,
            )
            .await
            .unwrap()
    }

    /// A session as `/v1/seal/attest` binds it for an escalated key: home
    /// tenant, the consumer sub as user, bound to the escalation. Returns
    /// its token.
    async fn escalated_session(&self, escalation: &OperatorEscalation) -> String {
        self.escalated_session_of_key_in(escalation, None).await
    }

    /// [`Self::escalated_session`] for a key kept in the workspace `left`,
    /// which the escalation moved it out of.
    async fn escalated_session_of_key_in(
        &self,
        escalation: &OperatorEscalation,
        left: Option<&str>,
    ) -> String {
        let token = format!("token-{}", uuid::Uuid::new_v4());
        let session = SealSession::new(
            AgentId::new(),
            ExecutionId::new(),
            vec![],
            token.clone(),
            operator_context(),
            home(),
        )
        .with_principal_metadata(None, Some(CONSUMER_SUB.to_string()), None, None)
        .with_operator_escalation(SealOperatorEscalation {
            escalation_id: escalation.id,
            aegis_role: escalation.aegis_role.clone(),
            left_workspace: left.map(str::to_string),
        });
        self.sessions.save(session).await.unwrap();
        token
    }

    /// The same consumer's session without an escalation (the comparison:
    /// what the same call answers when not escalated).
    async fn plain_session(&self) -> String {
        let token = format!("token-{}", uuid::Uuid::new_v4());
        let session = SealSession::new(
            AgentId::new(),
            ExecutionId::new(),
            vec![],
            token.clone(),
            operator_context(),
            home(),
        )
        .with_principal_metadata(None, Some(CONSUMER_SUB.to_string()), None, None);
        self.sessions.save(session).await.unwrap();
        token
    }

    /// The same consumer's session in the context of `plan`, which admits
    /// every tool. Returns its token.
    async fn plan_session(&self, plan: &str) -> String {
        let token = format!("token-{}", uuid::Uuid::new_v4());
        let mut context = operator_context();
        context.name = plan.to_string();
        context.capabilities[0].tool_pattern = "*".to_string();
        let session = SealSession::new(
            AgentId::new(),
            ExecutionId::new(),
            vec![],
            token.clone(),
            context,
            home(),
        )
        .with_principal_metadata(None, Some(CONSUMER_SUB.to_string()), None, None);
        self.sessions.save(session).await.unwrap();
        token
    }

    /// A session in the operator's context, attested by `sub` with no
    /// escalation, the caller's identity kind recorded as `kind` (as
    /// `/v1/seal/attest` records the verified identity's; security-audits/014
    /// §5, B's caveat). Returns its token.
    async fn session_recorded_as(
        &self,
        sub: &str,
        kind: Option<crate::domain::iam::IdentityKind>,
    ) -> String {
        let token = format!("token-{}", uuid::Uuid::new_v4());
        let session = SealSession::new(
            AgentId::new(),
            ExecutionId::new(),
            vec![],
            token.clone(),
            operator_context(),
            home(),
        )
        .with_principal_metadata(None, Some(sub.to_string()), None, None)
        .with_caller_identity_kind(kind);
        self.sessions.save(session).await.unwrap();
        token
    }

    /// `tool` called on the inner loop's path by the run `execution`.
    async fn run_calls(
        &self,
        execution: ExecutionId,
        tool: &str,
        args: Value,
    ) -> Result<Value, SealSessionError> {
        self.service
            .invoke_tool_internal(
                &AgentId::new(),
                execution,
                home(),
                0,
                Vec::new(),
                tool.to_string(),
                args,
            )
            .await
            .map(|result| match result {
                ToolInvocationResult::Direct(value) => value,
                other => json!({ "other": format!("{other:?}") }),
            })
    }

    async fn call(&self, token: &str, tool: &str, args: Value) -> Result<Value, SealSessionError> {
        self.service
            .invoke_tool(&Envelope {
                token: token.to_string().into(),
                tool: tool.to_string(),
                args,
                nonce: uuid::Uuid::new_v4().to_string(),
            })
            .await
    }

    /// How many tools the context-tools listing answers `token`'s session,
    /// or its refusal.
    async fn listed(&self, token: &str) -> Result<usize, SealSessionError> {
        self.service
            .list_context_tools(
                &Envelope {
                    token: token.to_string().into(),
                    tool: "tools/list".to_string(),
                    args: json!({}),
                    nonce: uuid::Uuid::new_v4().to_string(),
                },
                None,
            )
            .await
            .map(|listing| listing.tools.len())
    }

    fn advance(&self, seconds: i64) {
        *self.now.lock().unwrap() += chrono::Duration::seconds(seconds);
    }
}

fn tenants_listed(body: &Value) -> Vec<String> {
    let mut tenants: Vec<String> = body["executions"]
        .as_array()
        .unwrap_or_else(|| panic!("no executions: {body}"))
        .iter()
        .map(|e| e["tenant_id"].as_str().unwrap().to_string())
        .collect();
    tenants.sort();
    tenants.dedup();
    tenants
}

#[tokio::test]
async fn task_list_aggregates_every_tenant_under_escalation() {
    let h = harness().await;
    let plain = h.plain_session().await;
    let before = h.call(&plain, "aegis.task.list", json!({})).await.unwrap();
    assert_eq!(tenants_listed(&before), vec![home().as_str().to_string()]);

    let e = h.escalate(AegisRole::Operator).await;
    let token = h.escalated_session(&e).await;
    let during = h.call(&token, "aegis.task.list", json!({})).await.unwrap();
    let mut expected = vec![home().as_str().to_string(), other().as_str().to_string()];
    expected.sort();
    assert_eq!(tenants_listed(&during), expected, "{during}");
}

#[tokio::test]
async fn task_list_with_agent_id_stays_tenant_scoped() {
    let h = harness().await;
    let e = h.escalate(AegisRole::Operator).await;
    let token = h.escalated_session(&e).await;
    let body = h
        .call(
            &token,
            "aegis.task.list",
            json!({ "agent_id": uuid::Uuid::new_v4().to_string() }),
        )
        .await
        .unwrap();
    assert_eq!(tenants_listed(&body), vec![home().as_str().to_string()]);
}

#[tokio::test]
async fn task_list_names_tenant_for_admin_only() {
    let h = harness().await;
    let operator = h.escalate(AegisRole::Operator).await;
    let operator_token = h.escalated_session(&operator).await;
    let refused = h
        .call(
            &operator_token,
            "aegis.task.list",
            json!({ "tenant_id": other().as_str() }),
        )
        .await;
    assert!(
        matches!(refused, Err(SealSessionError::TenantMismatch { .. })),
        "{refused:?}"
    );

    let mut tenant_events = h.event_bus.subscribe();
    let admin = h.escalate(AegisRole::Admin).await;
    let admin_token = h.escalated_session(&admin).await;
    let body = h
        .call(
            &admin_token,
            "aegis.task.list",
            json!({ "tenant_id": other().as_str() }),
        )
        .await
        .unwrap();
    assert_eq!(tenants_listed(&body), vec![other().as_str().to_string()]);

    // ADR-056: naming another tenant emits AdminCrossTenantAccess.
    let mut saw = false;
    while let Ok(event) = tenant_events.try_recv() {
        if let DomainEvent::Tenant(TenantEvent::AdminCrossTenantAccess {
            admin_identity,
            target_tenant_id,
            ..
        }) = event
        {
            assert_eq!(admin_identity, SYSTEM_SUB);
            assert_eq!(target_tenant_id, other());
            saw = true;
        }
    }
    assert!(saw, "AdminCrossTenantAccess was not published");
}

#[tokio::test]
async fn task_status_other_tenant_answered_under_escalation_refused_without() {
    let h = harness().await;
    let args = json!({ "execution_id": h.other_execution.0.to_string() });
    let plain = h.plain_session().await;
    let refused = h
        .call(&plain, "aegis.task.status", args.clone())
        .await
        .unwrap();
    assert!(
        refused["error"]
            .as_str()
            .is_some_and(|e| e.contains("Execution not found")),
        "{refused}"
    );

    let e = h.escalate(AegisRole::Operator).await;
    let token = h.escalated_session(&e).await;
    let answered = h.call(&token, "aegis.task.status", args).await.unwrap();
    assert_eq!(answered["execution_id"], h.other_execution.0.to_string());
    assert_eq!(answered["tenant_id"], other().as_str(), "{answered}");
}

#[tokio::test]
async fn task_logs_other_tenant_answered_under_escalation_refused_without() {
    let h = harness().await;
    let args = json!({ "execution_id": h.other_execution.0.to_string() });
    let plain = h.plain_session().await;
    let refused = h
        .call(&plain, "aegis.task.logs", args.clone())
        .await
        .unwrap();
    assert!(refused.get("error").is_some(), "{refused}");

    let e = h.escalate(AegisRole::Operator).await;
    let token = h.escalated_session(&e).await;
    let answered = h.call(&token, "aegis.task.logs", args).await.unwrap();
    assert!(answered.get("error").is_none(), "{answered}");
    assert_eq!(answered["execution_id"], h.other_execution.0.to_string());
}

#[tokio::test]
async fn workflow_logs_other_tenant_answered_under_escalation_refused_without() {
    let h = harness().await;
    let args = json!({ "execution_id": h.other_workflow_execution.0.to_string() });
    let plain = h.plain_session().await;
    let refused = h
        .call(&plain, "aegis.workflow.logs", args.clone())
        .await
        .unwrap();
    assert!(
        refused["error"]
            .as_str()
            .is_some_and(|e| e.contains("not found")),
        "{refused}"
    );

    let e = h.escalate(AegisRole::Operator).await;
    let token = h.escalated_session(&e).await;
    let answered = h.call(&token, "aegis.workflow.logs", args).await.unwrap();
    assert!(answered.get("error").is_none(), "{answered}");
    assert_eq!(
        answered["execution_id"],
        h.other_workflow_execution.0.to_string()
    );
}

/// The steps of a run are read in the run's own tenant under an escalation
/// that names none; the whole record of a run, which holds its input and its
/// blackboard, stays with the caller's tenant.
#[tokio::test]
async fn a_runs_steps_are_read_in_its_own_tenant_under_escalation_only() {
    let h = harness().await;
    let run = h.other_workflow_execution.0.to_string();
    let steps = json!({ "execution_id": run, "view": "steps" });
    let whole = json!({ "execution_id": run });
    let named = json!({ "execution_id": run, "view": "steps", "tenant_id": home().as_str() });
    let nobody = json!({ "execution_id": uuid::Uuid::new_v4().to_string(), "view": "steps" });
    let plain = crate::domain::iam::TenantScope::new(
        home(),
        crate::domain::iam::IdentityKind::ConsumerUser {
            zaru_tier: crate::domain::iam::ZaruTier::Pro,
            tenant_id: home(),
        },
    );
    let operator = crate::domain::iam::tenant_scope::EscalationScope {
        aegis_role: AegisRole::Operator,
    };
    let escalated = plain.clone().with_operator_escalation(operator);
    for (scope, args, tenant) in [
        (&escalated, &steps, other()),
        (&escalated, &whole, home()),
        (&escalated, &named, home()),
        (&escalated, &nobody, home()),
        (&plain, &steps, home()),
    ] {
        let read = h.service.status_scope(args, scope).await.unwrap();
        assert_eq!(read.authenticated_tenant, tenant, "{args}");
    }
    // The audit names every tenant for such a read, and for no other.
    let reaches = |args: &Value| {
        ToolInvocationService::escalated_read_reaches_every_tenant("aegis.workflow.status", args)
    };
    assert!(reaches(&steps));
    assert!(!reaches(&whole));

    // Asking for another tenant's steps never answers the run's record.
    let e = h.escalate(AegisRole::Operator).await;
    let token = h.escalated_session(&e).await;
    let answered = h.call(&token, "aegis.workflow.status", steps).await;
    let answered = answered.unwrap();
    assert!(answered.get("blackboard").is_none(), "{answered}");
}

/// ADR-129 — Updates, Y3: a key kept in a team acts in its owner's own
/// workspace while it is escalated, so what it asked for in the team is not
/// found. The refusal keeps its code and names the workspace the key left
/// and how to work there again; a key the escalation did not move reads the
/// refusal alone.
#[tokio::test]
async fn a_refusal_under_an_escalation_that_moved_the_key_says_so() {
    const TEAM: &str = "t-platform";
    let h = harness().await;
    let e = h.escalate(AegisRole::Operator).await;
    let moved = h.escalated_session_of_key_in(&e, Some(TEAM)).await;
    let stayed = h.escalated_session(&e).await;
    let note = crate::domain::operator_escalation::workspace_note(TEAM);
    assert!(note.contains(TEAM), "{note}");

    for (tool, args, status, code) in [
        (
            "aegis.approval.status",
            json!({ "approval_id": uuid::Uuid::new_v4().to_string() }),
            404,
            "NOT_FOUND",
        ),
        (
            "aegis.workflow.logs",
            json!({
                "execution_id": h.other_workflow_execution.0.to_string(),
                "tenant_id": other().as_str(),
            }),
            403,
            "TENANT_MISMATCH",
        ),
    ] {
        let told = h
            .call(&moved, tool, args.clone())
            .await
            .unwrap_err()
            .refusal();
        assert_eq!((told.http_status, told.code), (status, code), "{told:?}");
        assert!(told.message.ends_with(&note), "{}", told.message);
        let plain = h.call(&stayed, tool, args).await.unwrap_err().refusal();
        assert_eq!((plain.http_status, plain.code), (status, code), "{plain:?}");
        assert!(!plain.message.contains(&note), "{}", plain.message);
    }
}

/// Y3: a tool that answers an `error` instead of a refusal carries the same
/// sentence as `escalation_note`, but not where the read reached every tenant
/// (D17), nor on an answer with no error.
#[tokio::test]
async fn an_error_answer_under_an_escalation_that_moved_the_key_carries_the_note() {
    const TEAM: &str = "t-platform";
    let h = harness().await;
    let e = h.escalate(AegisRole::Operator).await;
    let moved = h.escalated_session_of_key_in(&e, Some(TEAM)).await;
    let stayed = h.escalated_session(&e).await;
    let run = json!({ "execution_id": h.other_workflow_execution.0.to_string() });

    let told = h
        .call(&moved, "aegis.workflow.status", run.clone())
        .await
        .unwrap();
    assert!(told["error"].is_string(), "{told}");
    assert_eq!(
        told["escalation_note"],
        crate::domain::operator_escalation::workspace_note(TEAM),
        "{told}"
    );
    let plain = h.call(&stayed, "aegis.workflow.status", run).await.unwrap();
    assert!(plain["error"].is_string(), "{plain}");
    assert!(plain.get("escalation_note").is_none(), "{plain}");

    let nowhere = json!({ "execution_id": uuid::Uuid::new_v4().to_string() });
    let everywhere = h.call(&moved, "aegis.task.status", nowhere).await.unwrap();
    assert!(everywhere["error"].is_string(), "{everywhere}");
    assert!(everywhere.get("escalation_note").is_none(), "{everywhere}");
    let listed = h.call(&moved, "aegis.task.list", json!({})).await.unwrap();
    assert!(listed.get("escalation_note").is_none(), "{listed}");
}

#[tokio::test]
async fn call_after_expires_at_refused_operator_escalation_expired() {
    let h = harness().await;
    let e = h.escalate(AegisRole::Operator).await;
    let token = h.escalated_session(&e).await;
    h.advance(1799);
    assert!(h.call(&token, "aegis.task.list", json!({})).await.is_ok());
    h.advance(1);
    let refused = h.call(&token, "aegis.task.list", json!({})).await;
    assert_eq!(refused, Err(SealSessionError::OperatorEscalationExpired));
    assert_eq!(
        refused.unwrap_err().to_string(),
        "operator_escalation_expired"
    );
}

#[tokio::test]
async fn call_after_release_refused_operator_escalation_expired() {
    let h = harness().await;
    let e = h.escalate(AegisRole::Operator).await;
    let token = h.escalated_session(&e).await;
    assert!(h.call(&token, "aegis.task.list", json!({})).await.is_ok());
    h.escalations
        .end_for_api_key(e.api_key_id, EscalationEndReason::AgentRelease)
        .await
        .unwrap();
    assert_eq!(
        h.call(&token, "aegis.task.list", json!({})).await,
        Err(SealSessionError::OperatorEscalationExpired)
    );
}

/// D19: a session's listing ends with its escalation as its calls do. One
/// that has expired, was released, or whose operator was demoted is refused
/// `operator_escalation_expired`, never answered a list.
#[tokio::test]
async fn a_listing_after_the_escalation_ends_is_refused_as_a_call_is() {
    let mut wrong = Vec::new();
    for end in ["expired", "released", "demoted"] {
        let h = harness().await;
        let e = h.escalate(AegisRole::Operator).await;
        let token = h.escalated_session(&e).await;
        assert_eq!(h.listed(&token).await, Ok(0), "before it is {end}");
        match end {
            "expired" => h.advance(1800),
            "released" => {
                h.escalations
                    .end_for_api_key(e.api_key_id, EscalationEndReason::AgentRelease)
                    .await
                    .unwrap();
            }
            _ => lookup(&h).answer(Ok(OperatorRecord::Absent)),
        }
        let answer = h.listed(&token).await;
        if answer != Err(SealSessionError::OperatorEscalationExpired) {
            wrong.push(format!("{end}: {answer:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The names `tool` (`aegis.tools.list` or `aegis.tools.search`) answers.
async fn discovered(h: &Harness, token: &str, tool: &str) -> Vec<String> {
    let args = match tool {
        "aegis.tools.search" => json!({ "name_pattern": "*" }),
        _ => json!({}),
    };
    let answer = h.call(token, tool, args).await.unwrap();
    let mut names: Vec<String> = answer["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("{tool} answered no tools: {answer}"))
        .iter()
        .map(|entry| entry["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    names
}

/// Zaru ADR-0069 D7: the discovery tools name what a call of the same session
/// is admitted to: under an escalation the operator context's tools with the
/// plan context's, and neither context's tools are named beyond them; without
/// one, the session's own context's alone.
#[tokio::test]
async fn the_discovery_tools_name_what_an_escalated_call_is_admitted_to() {
    let mut h = harness().await;
    let catalog = Arc::new(crate::application::tool_catalog::StandardToolCatalog::new());
    catalog
        .refresh_from(
            ["aegis.system.info", "mail.list", "github.issues.list"]
                .into_iter()
                .map(|name| crate::infrastructure::tool_router::ToolMetadata {
                    name: name.to_string(),
                    ..Default::default()
                })
                .collect(),
        )
        .await;
    h.service = h.service.with_tool_catalog(catalog);
    let escalation = h.escalate(AegisRole::Operator).await;
    let escalated = h.escalated_session(&escalation).await;
    let plain = h.plain_session().await;
    for tool in ["aegis.tools.list", "aegis.tools.search"] {
        assert_eq!(
            discovered(&h, &plain, tool).await,
            ["aegis.system.info"],
            "{tool} without an escalation"
        );
        assert_eq!(
            discovered(&h, &escalated, tool).await,
            ["aegis.system.info", "mail.list"],
            "{tool} under an escalation"
        );
    }
}

/// The harness with 260 tools named `ext.<n>` in its catalog.
async fn harness_with_many_tools() -> Harness {
    let mut h = harness().await;
    let catalog = Arc::new(crate::application::tool_catalog::StandardToolCatalog::new());
    catalog
        .refresh_from(
            (0..260)
                .map(|n| crate::infrastructure::tool_router::ToolMetadata {
                    name: format!("ext.{n}"),
                    ..Default::default()
                })
                .collect(),
        )
        .await;
    h.service = h.service.with_tool_catalog(catalog);
    h
}

/// ADR-077 §4: a search with no criterion is refused, and the refusal names
/// `aegis.tools.list`; an empty text or an empty list of tags is none.
#[tokio::test]
async fn an_empty_tool_search_is_refused_naming_the_list() {
    let h = harness_with_many_tools().await;
    let token = h.plan_session("zaru-free").await;
    for args in [
        json!({}),
        json!({ "keyword": "  ", "name_pattern": "", "tags": [] }),
    ] {
        match h.call(&token, "aegis.tools.search", args.clone()).await {
            Err(SealSessionError::InvalidArguments(message)) => {
                assert!(message.contains("aegis.tools.list"), "{message}")
            }
            other => panic!("{args} was not refused: {other:?}"),
        }
    }
}

/// ADR-077 §7: a list and a search answer at most 50, 100, 200 and 200 tools
/// on the Free, Pro, Business and Enterprise plans; a search still says how
/// many it found.
#[tokio::test]
async fn a_tool_list_and_search_answer_at_most_the_plans_results() {
    let h = harness_with_many_tools().await;
    for (plan, most) in [
        ("zaru-free", 50),
        ("zaru-pro", 100),
        ("zaru-business", 200),
        ("zaru-enterprise", 200),
    ] {
        let token = h.plan_session(plan).await;
        let listed = h
            .call(&token, "aegis.tools.list", json!({ "limit": 500 }))
            .await
            .unwrap();
        let found = h
            .call(&token, "aegis.tools.search", json!({ "keyword": "ext" }))
            .await
            .unwrap();
        for (tool, answer) in [("list", &listed), ("search", &found)] {
            assert_eq!(
                answer["tools"].as_array().map(Vec::len),
                Some(most),
                "{plan} {tool}"
            );
        }
        assert_eq!(found["totalMatches"], json!(260), "{plan}");
    }
}

#[tokio::test]
async fn tool_call_audited_with_tenant_and_star() {
    let h = harness().await;
    let e = h.escalate(AegisRole::Admin).await;
    let token = h.escalated_session(&e).await;
    h.call(&token, "aegis.task.list", json!({})).await.unwrap();
    h.call(
        &token,
        "aegis.task.list",
        json!({ "tenant_id": other().as_str() }),
    )
    .await
    .unwrap();
    let tool_calls: Vec<(String, String)> = h
        .escalation_repo
        .audit_entries()
        .await
        .into_iter()
        .filter(|a| a.action == audit_action::TOOL_CALL)
        .map(|a| (a.actor_id, a.target_resource))
        .collect();
    assert_eq!(
        tool_calls,
        vec![
            (SYSTEM_SUB.to_string(), "aegis.task.list@*".to_string()),
            (
                SYSTEM_SUB.to_string(),
                format!("aegis.task.list@{}", other().as_str())
            ),
        ]
    );
}

/// ADR-129 D20: a gated tool under an escalation is gated as ADR-126 says,
/// the request's user the escalation's consumer sub and its tenant the home
/// tenant.
#[tokio::test]
async fn gated_tool_under_escalation_pending_for_consumer_sub_home_tenant() {
    let h = harness().await;
    let e = h.escalate(AegisRole::Operator).await;
    let token = h.escalated_session(&e).await;
    let answer = h
        .call(&token, "aegis.system.info", json!({}))
        .await
        .unwrap();
    assert_eq!(answer["status"], "approval_pending", "{answer}");
    let rows = h
        .approvals_repo
        .list_requests(None, crate::domain::tool_approval::RequestPage::ALL)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].user_sub, CONSUMER_SUB);
    assert_eq!(rows[0].tenant_id, home());
}

#[tokio::test]
async fn unbound_session_is_unaffected_by_the_check() {
    let h = harness().await;
    let plain = h.plain_session().await;
    // A session bound to no escalation is not checked against one.
    assert!(h.call(&plain, "aegis.task.list", json!({})).await.is_ok());
    assert!(h.escalation_repo.audit_entries().await.is_empty());
}

// ── ADR-129 — Updates, V1, V5, V6: a demotion ends an escalation ────────

fn lookup(h: &Harness) -> &StubRoleLookup {
    h.role_lookup.as_deref().expect("a node with a role lookup")
}

/// The `ended` rows written, as (escalation id, end_reason, role_found,
/// whether `checked_at` is present).
async fn ended_rows(h: &Harness) -> Vec<(String, Value, Value, bool)> {
    h.escalation_repo
        .audit_entries()
        .await
        .into_iter()
        .filter(|a| a.action == audit_action::ENDED)
        .map(|a| {
            let state = a.after_state.unwrap();
            (
                state["escalation_id"].as_str().unwrap().to_string(),
                state["end_reason"].clone(),
                state["role_found"].clone(),
                state.get("checked_at").is_some_and(|v| v.is_string()),
            )
        })
        .collect()
}

/// V1: when the record answers absent, disabled, no role, or a role other
/// than the escalation's, the escalated call is refused
/// `operator_escalation_expired` and every active escalation of that
/// `system_sub` is ended `operator_demoted`; V6: each `ended` row carries
/// `role_found` and `checked_at`.
#[tokio::test]
async fn demoted_operator_call_refused_and_every_escalation_ended() {
    let cases = [
        (Ok(OperatorRecord::Absent), json!("user_absent")),
        (Ok(OperatorRecord::Disabled), json!("user_disabled")),
        (Ok(OperatorRecord::Found { aegis_role: None }), Value::Null),
        (
            Ok(OperatorRecord::Found {
                aegis_role: Some("aegis:admin".to_string()),
            }),
            json!("aegis:admin"),
        ),
    ];
    for (answer, role_found) in cases {
        let h = harness().await;
        let first = h.escalate(AegisRole::Operator).await;
        let second = h.escalate(AegisRole::Operator).await;
        let first_token = h.escalated_session(&first).await;
        let second_token = h.escalated_session(&second).await;
        assert!(h
            .call(&first_token, "aegis.task.list", json!({}))
            .await
            .is_ok());

        lookup(&h).answer(answer.clone());
        let refused = h.call(&first_token, "aegis.task.list", json!({})).await;
        assert_eq!(
            refused,
            Err(SealSessionError::OperatorEscalationExpired),
            "{answer:?}"
        );
        for e in [&first, &second] {
            let row = h
                .escalation_repo
                .find_escalation(e.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                row.end_reason,
                Some(EscalationEndReason::OperatorDemoted),
                "{answer:?}"
            );
        }
        let mut ended = ended_rows(&h).await;
        ended.sort_by(|a, b| a.0.cmp(&b.0));
        let mut expected = vec![
            (
                first.id.to_string(),
                json!("operator_demoted"),
                role_found.clone(),
                true,
            ),
            (
                second.id.to_string(),
                json!("operator_demoted"),
                role_found.clone(),
                true,
            ),
        ];
        expected.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(ended, expected, "{answer:?}");
        // The other escalation's session is refused too.
        assert_eq!(
            h.call(&second_token, "aegis.task.list", json!({})).await,
            Err(SealSessionError::OperatorEscalationExpired),
            "{answer:?}"
        );
    }
}

/// V1: the record is read on every escalated call, and a record holding the
/// escalation's role answers the call and ends nothing.
#[tokio::test]
async fn escalated_call_answered_while_the_record_grants_its_role() {
    let h = harness().await;
    let e = h.escalate(AegisRole::Admin).await;
    let token = h.escalated_session(&e).await;
    let before = lookup(&h).calls();
    for _ in 0..3 {
        assert!(h.call(&token, "aegis.task.list", json!({})).await.is_ok());
    }
    assert_eq!(
        lookup(&h).calls() - before,
        3,
        "one read per escalated call"
    );
    assert!(h.escalations.check_active(e.id).await.is_ok());
    assert!(ended_rows(&h).await.is_empty());
}

/// V5: a lookup that fails refuses the call as the existing check's failure
/// does, leaves the escalation active and writes no `ended` row.
#[tokio::test]
async fn lookup_error_refuses_the_call_and_leaves_the_escalation_active() {
    let h = harness().await;
    let e = h.escalate(AegisRole::Operator).await;
    let token = h.escalated_session(&e).await;
    lookup(&h).answer(Err(RoleLookupError(
        "realm operation failed: 503 unavailable".to_string(),
    )));
    let refused = h.call(&token, "aegis.task.list", json!({})).await;
    assert_eq!(
        refused,
        Err(SealSessionError::InternalError(
            "operator escalation check failed: realm operation failed: 503 unavailable".to_string()
        ))
    );
    assert!(h.escalations.check_active(e.id).await.is_ok());
    assert!(ended_rows(&h).await.is_empty());
    // When Keycloak answers again, the escalation grants again.
    lookup(&h).holds(&AegisRole::Operator);
    assert!(h.call(&token, "aegis.task.list", json!({})).await.is_ok());
}

/// V5: a node with no `spec.iam.keycloak_admin` cannot make the check and
/// refuses every escalated call; an unescalated session is unaffected.
#[tokio::test]
async fn node_without_keycloak_admin_refuses_every_escalated_call() {
    let h = harness_with(None).await;
    let e = h.escalate(AegisRole::Operator).await;
    let token = h.escalated_session(&e).await;
    let refused = h.call(&token, "aegis.task.list", json!({})).await;
    assert!(
        matches!(&refused, Err(SealSessionError::InternalError(m)) if m.starts_with("operator escalation check failed: ") && m.contains("spec.iam.keycloak_admin")),
        "{refused:?}"
    );
    assert!(h.escalations.check_active(e.id).await.is_ok());
    assert!(ended_rows(&h).await.is_empty());
    let plain = h.plain_session().await;
    assert!(h.call(&plain, "aegis.task.list", json!({})).await.is_ok());
}

// ---------------------------------------------------------------------------
// Zaru ADR-0069 D7: the escalation changes the role, not the person's reach
// ---------------------------------------------------------------------------

/// What the stopping connector answers: the call passed every check.
const MAIL_REACHED: &str = "Mk23-the-call-reached-the-mail-server";

/// The consumer's one mailbox.
struct ConsumersMailbox(crate::domain::credential::CredentialBindingId);

#[async_trait]
impl crate::application::credential_service::ToolMailboxSource for ConsumersMailbox {
    async fn tool_mailbox(
        &self,
        actor: &crate::application::credential_service::ToolCallActor<'_>,
        binding_id: &crate::domain::credential::CredentialBindingId,
    ) -> anyhow::Result<Option<crate::application::credential_service::ToolMailbox>> {
        if *binding_id != self.0 || actor.user_id != CONSUMER_SUB {
            return Ok(None);
        }
        Ok(Some(crate::application::credential_service::ToolMailbox {
            binding_id: self.0,
            settings: crate::domain::credential::MailboxSettings {
                address: "operator@example.test".to_string(),
                display_name: None,
                imap_host: "imap.example.test".to_string(),
                imap_port: 993,
                imap_security: crate::domain::credential::MailSecurity::Tls,
                smtp_host: "smtp.example.test".to_string(),
                smtp_port: 465,
                smtp_security: crate::domain::credential::MailSecurity::Tls,
                username: "operator@example.test".to_string(),
            },
            auth: crate::infrastructure::mail::MailAuth::Password(SensitiveString::new(
                "Mk23-mail-password",
            )),
        }))
    }

    async fn mailbox_contexts(
        &self,
        _: &TenantId,
        user_id: &str,
    ) -> anyhow::Result<Vec<crate::application::credential_service::ContextBinding>> {
        Ok(if user_id == CONSUMER_SUB {
            vec![crate::application::credential_service::ContextBinding {
                id: self.0,
                name: "Inbox".to_string(),
                reach: None,
            }]
        } else {
            Vec::new()
        })
    }
}

/// Stops every connection with [`MAIL_REACHED`].
struct StopAtTheMailServer;

#[async_trait]
impl crate::infrastructure::mail::MailConnector for StopAtTheMailServer {
    async fn admit(
        &self,
        _: crate::infrastructure::mail::MailTarget,
    ) -> Result<
        crate::infrastructure::mail::AdmittedTarget,
        crate::infrastructure::mail::AdmissionError,
    > {
        Err(crate::infrastructure::mail::AdmissionError::NotAllowed {
            field: "imap_host",
            reason: MAIL_REACHED.to_string(),
        })
    }
    async fn connect(
        &self,
        _: &crate::infrastructure::mail::AdmittedTarget,
    ) -> std::io::Result<crate::infrastructure::mail::BoxedMailStream> {
        Err(std::io::Error::other("not reached"))
    }
    async fn start_tls(
        &self,
        _: crate::infrastructure::mail::BoxedMailStream,
        _: &str,
    ) -> std::io::Result<crate::infrastructure::mail::BoxedMailStream> {
        Err(std::io::Error::other("not reached"))
    }
}

/// Trigger 1 (d): an escalated session admits the person's `mail.list` (it
/// reaches the mail server) and the operator's `aegis.system.info` (it reaches
/// the gate) both. The escalation reaches the key's connections and no more
/// (Zaru ADR-0071 D4): the mailbox is reached as the call chose it, and with
/// nothing chosen and no profile on the key it is refused with the key
/// sentence.
#[tokio::test]
async fn d_an_escalated_session_admits_the_persons_mail_list_and_the_operators_system_info() {
    let mut h = harness().await;
    let mailbox = crate::domain::credential::CredentialBindingId::new();
    h.service = h.service.with_mail_tools_over(
        Arc::new(ConsumersMailbox(mailbox)),
        Arc::new(StopAtTheMailServer),
    );
    let escalation = h.escalate(AegisRole::Operator).await;
    let token = h.escalated_session(&escalation).await;
    let mut wrong = Vec::new();
    let mail_list = |meta: Option<Value>| {
        let service = &h.service;
        let token = token.clone();
        async move {
            service
                .invoke_tool_with_meta(
                    &Envelope {
                        token: token.into(),
                        tool: "mail.list".to_string(),
                        args: json!({ "mailbox": mailbox.0.to_string() }),
                        nonce: uuid::Uuid::new_v4().to_string(),
                    },
                    meta.as_ref(),
                )
                .await
        }
    };
    match mail_list(None).await {
        Err(e)
            if e.refusal().message == crate::application::credential_service::KEY_REACHES_NONE => {}
        other => wrong.push(format!("mail.list with nothing chosen answered {other:?}")),
    }
    match mail_list(Some(
        json!({ "contexts": { "imap": [mailbox.0.to_string()] } }),
    ))
    .await
    {
        Err(e) if format!("{e:?}").contains(MAIL_REACHED) => {}
        other => wrong.push(format!("mail.list answered {other:?}")),
    }
    match h.call(&token, "aegis.system.info", json!({})).await {
        Ok(value) if value["status"] == json!("approval_pending") => {}
        other => wrong.push(format!("aegis.system.info answered {other:?}")),
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

// ── AEGIS ADR-140, Update of 2026-12-24: the operator-only tools beside a
// key's profile ──────────────────────────────────────────────────────────

/// The profile of the consumer's key in these tests.
const KEY_PROFILE: &str = "5b0c1d52-6d0f-4a53-9d0c-0c6a11510001";

/// Another profile of the same consumer, which a call names beside it.
const OTHER_PROFILE: &str = "5b0c1d52-6d0f-4a53-9d0c-0c6a11510002";

/// The tools the operator's context admits and no other context does.
const OPERATOR_TOOLS: [&str; 3] = [
    "aegis.system.config",
    "aegis.system.info",
    "aegis.task.remove",
];

/// The consumer's two profiles, each listing `aegis.task.list` alone.
struct KeyProfiles;

impl KeyProfiles {
    fn live(person: Option<&str>, id: uuid::Uuid) -> Result<(), ProfileError> {
        let known = [KEY_PROFILE, OTHER_PROFILE].contains(&id.to_string().as_str());
        if known && person == Some(CONSUMER_SUB) {
            Ok(())
        } else {
            Err(ProfileError::NotFound)
        }
    }
}

#[async_trait]
impl RunProfiles for KeyProfiles {
    async fn contexts_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<serde_json::Map<String, Value>, ProfileError> {
        Self::live(person, id)?;
        Ok(serde_json::Map::new())
    }
    async fn admission_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<ProfileAdmission, ProfileError> {
        Self::live(person, id)?;
        Ok(ProfileAdmission {
            tools: crate::domain::profile::ToolAllowList(vec![
                crate::domain::profile::ToolPattern::parse("aegis.task.list").unwrap(),
            ]),
            families: vec![],
        })
    }
}

async fn profiled_harness() -> Harness {
    let mut h = harness().await;
    h.service = h.service.with_profiles(Arc::new(KeyProfiles));
    h
}

/// A session of the consumer's key on `profile`, for `execution`, under
/// `escalation` when it holds one. Returns its token.
async fn key_session(
    h: &Harness,
    execution: ExecutionId,
    profile: uuid::Uuid,
    escalation: Option<&OperatorEscalation>,
) -> String {
    let token = format!("token-{}", uuid::Uuid::new_v4());
    let mut session = SealSession::new(
        AgentId::new(),
        execution,
        vec![],
        token.clone(),
        operator_context(),
        home(),
    )
    .with_principal_metadata(None, Some(CONSUMER_SUB.to_string()), None, None)
    .with_attesting_credential(crate::domain::seal_session::AttestingCredential::ApiKey {
        profile: Some(profile),
    });
    if let Some(escalation) = escalation {
        session = session.with_operator_escalation(SealOperatorEscalation {
            escalation_id: escalation.id,
            aegis_role: escalation.aegis_role.clone(),
            left_workspace: None,
        });
    }
    h.sessions.save(session).await.unwrap();
    token
}

/// `tool` called on `token`, naming `profile` in `_meta.profile` when given.
async fn call_naming(
    h: &Harness,
    token: &str,
    tool: &str,
    profile: Option<&str>,
) -> Result<Value, SealSessionError> {
    let args = if tool == "aegis.task.remove" {
        json!({ "execution_id": uuid::Uuid::new_v4().to_string() })
    } else {
        json!({})
    };
    let meta = profile.map(|profile| json!({ "profile": profile }));
    h.service
        .invoke_tool_with_meta(
            &Envelope {
                token: token.to_string().into(),
                tool: tool.to_string(),
                args,
                nonce: uuid::Uuid::new_v4().to_string(),
            },
            meta.as_ref(),
        )
        .await
}

fn outside_profile(answer: &Result<Value, SealSessionError>) -> bool {
    matches!(answer, Err(e) if e.refusal().code == "TOOL_NOT_IN_PROFILE")
}

fn key_profile() -> uuid::Uuid {
    uuid::Uuid::parse_str(KEY_PROFILE).unwrap()
}

/// The key on `profile` listing its tools, `narrowed_by` another; answers
/// the names among the operator's three, one tool the profile names and one
/// it does not.
async fn listed_for(
    h: &Harness,
    escalated: bool,
    profile: uuid::Uuid,
    narrowed_by: Option<uuid::Uuid>,
) -> Vec<String> {
    let mut names: Vec<String> = h
        .service
        .get_available_tools_for_person(
            OPERATOR_CONTEXT,
            &home(),
            CONSUMER_SUB,
            None,
            escalated,
            crate::domain::seal_session::AttestingCredential::ApiKey {
                profile: Some(profile),
            },
            narrowed_by,
        )
        .await
        .expect("listed")
        .into_iter()
        .map(|tool| tool.name)
        .filter(|name| {
            OPERATOR_TOOLS.contains(&name.as_str())
                || name == "aegis.task.list"
                || name == "aegis.task.status"
        })
        .collect();
    names.sort();
    names
}

/// While the key holds an escalation, its profile refuses none of the three
/// operator-only tools, nor does a profile the call names beside it.
#[tokio::test]
async fn an_escalated_key_calls_the_operator_only_tools_beside_its_profile() {
    let h = profiled_harness().await;
    let e = h.escalate(AegisRole::Operator).await;
    let token = key_session(&h, ExecutionId::new(), key_profile(), Some(&e)).await;
    let mut refused = Vec::new();
    for named in [None, Some(OTHER_PROFILE)] {
        for tool in OPERATOR_TOOLS {
            let answer = call_naming(&h, &token, tool, named).await;
            if outside_profile(&answer) {
                refused.push(format!("{tool} (_meta.profile {named:?})"));
            }
        }
    }
    assert!(
        refused.is_empty(),
        "an escalated key's profile refused operator-only tools: {refused:?}"
    );
    // Admitted by the profile, the gated one still waits for its person.
    let info = call_naming(&h, &token, "aegis.system.info", None)
        .await
        .expect("the gated call answers");
    assert_eq!(info["status"], "approval_pending", "{info}");
}

/// `GET /v1/seal/tools` lists for an escalated key what it may call: the
/// three operator-only tools beside what its profiles admit.
#[tokio::test]
async fn an_escalated_key_is_listed_the_operator_only_tools_beside_its_profile() {
    let h = profiled_harness().await;
    let mut expected: Vec<String> = OPERATOR_TOOLS.iter().map(|t| t.to_string()).collect();
    expected.push("aegis.task.list".to_string());
    expected.sort();
    let other = uuid::Uuid::parse_str(OTHER_PROFILE).unwrap();
    for narrowed_by in [None, Some(other)] {
        assert_eq!(
            listed_for(&h, true, key_profile(), narrowed_by).await,
            expected,
            "the escalated key's listing (narrowed by {narrowed_by:?})"
        );
    }
}

/// Without an escalation the key's profile governs the three tools as every
/// other: none is listed and none answers.
#[tokio::test]
async fn a_key_without_an_escalation_keeps_only_its_profiles_tools() {
    let h = profiled_harness().await;
    assert_eq!(
        listed_for(&h, false, key_profile(), None).await,
        vec!["aegis.task.list".to_string()]
    );
    let token = key_session(&h, ExecutionId::new(), key_profile(), None).await;
    let removed = call_naming(&h, &token, "aegis.task.remove", None).await;
    assert!(outside_profile(&removed), "{removed:?}");
    for tool in ["aegis.system.config", "aegis.system.info"] {
        let answer = call_naming(&h, &token, tool, None).await;
        assert!(answer.is_err(), "{tool} answered: {answer:?}");
    }
}

/// An escalation adds the three tools and no other: a tool outside the
/// profile that another context admits too is refused as before.
#[tokio::test]
async fn an_escalated_key_is_refused_every_other_tool_outside_its_profile() {
    let h = profiled_harness().await;
    let e = h.escalate(AegisRole::Operator).await;
    let token = key_session(&h, ExecutionId::new(), key_profile(), Some(&e)).await;
    let listed = call_naming(&h, &token, "aegis.task.list", None).await;
    assert!(listed.is_ok(), "a tool the profile names: {listed:?}");
    let runtimes = call_naming(&h, &token, "aegis.runtime.list", None).await;
    assert!(outside_profile(&runtimes), "{runtimes:?}");
}

/// The three tools go with the escalation.
#[tokio::test]
async fn the_operator_only_tools_go_when_the_escalation_ends() {
    let h = profiled_harness().await;
    let e = h.escalate(AegisRole::Operator).await;
    let token = key_session(&h, ExecutionId::new(), key_profile(), Some(&e)).await;
    h.advance(1800);
    for tool in OPERATOR_TOOLS {
        assert_eq!(
            call_naming(&h, &token, tool, None).await,
            Err(SealSessionError::OperatorEscalationExpired),
            "{tool}"
        );
    }
}

/// A key whose profile can no longer be read is given none of the three,
/// escalated or not.
#[tokio::test]
async fn an_escalated_key_whose_profile_is_gone_is_refused_the_operator_only_tools() {
    let h = profiled_harness().await;
    let e = h.escalate(AegisRole::Operator).await;
    let gone = uuid::Uuid::new_v4();
    let token = key_session(&h, ExecutionId::new(), gone, Some(&e)).await;
    for tool in OPERATOR_TOOLS {
        let answer = call_naming(&h, &token, tool, None).await;
        assert!(answer.is_err(), "{tool} answered: {answer:?}");
    }
    assert_eq!(
        listed_for(&h, true, gone, None).await,
        Vec::<String>::new(),
        "tools listed for a key whose profile is gone"
    );
}

/// A run's profile governs its tools under an escalation as without one.
#[tokio::test]
async fn an_escalation_does_not_widen_a_runs_profile() {
    let h = profiled_harness().await;
    let e = h.escalate(AegisRole::Operator).await;
    let token = key_session(&h, h.profiled_run_execution, key_profile(), Some(&e)).await;
    let answer = call_naming(&h, &token, "aegis.task.remove", None).await;
    assert!(outside_profile(&answer), "{answer:?}");
}

// ── AEGIS security-audits/014 §5, B: the per-tool operator gate ─────────

/// The operator gate's refusal, by its code, naming the tool.
fn refused_operator_only(answer: &Result<Value, SealSessionError>, tool: &str) -> bool {
    matches!(answer, Err(e) if e.refusal().code == "OPERATOR_ONLY"
        && e.refusal().status == "policy_violation"
        && e.refusal().http_status == 403
        && e.refusal().message.contains(tool))
}

/// A session in the operator's context with no escalation behind it (as a
/// tenant user's would be) is refused `aegis.system.info` and
/// `aegis.system.config` at dispatch, before the tool runs: the gated
/// `aegis.system.info` never reaches the approval gate, so no request is
/// held. The same session still reaches a tool that is not operator-only.
#[tokio::test]
async fn an_unescalated_session_is_refused_operator_only_tools_before_they_run() {
    let h = harness().await;
    let plain = h.plain_session().await;
    let mut wrong = Vec::new();
    for tool in ["aegis.system.info", "aegis.system.config"] {
        let answer = h.call(&plain, tool, json!({})).await;
        if !refused_operator_only(&answer, tool) {
            wrong.push(format!("{tool} answered {answer:?}"));
        }
    }
    let held = h
        .approvals_repo
        .list_requests(None, crate::domain::tool_approval::RequestPage::ALL)
        .await
        .unwrap();
    if !held.is_empty() {
        wrong.push(format!(
            "the refused call reached the approval gate: {held:?}"
        ));
    }
    if let Err(e) = h.call(&plain, "aegis.task.list", json!({})).await {
        wrong.push(format!("aegis.task.list was refused: {e:?}"));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A run in the operator's context (a tenant user's run, today) is refused
/// the operator-only tools on the inner loop's path, before they run.
#[tokio::test]
async fn a_run_in_the_operator_context_is_refused_operator_only_tools_before_they_run() {
    let h = harness().await;
    let mut wrong = Vec::new();
    for tool in ["aegis.system.info", "aegis.system.config"] {
        let answer = h
            .service
            .invoke_tool_internal(
                &AgentId::new(),
                h.operator_context_execution,
                home(),
                0,
                Vec::new(),
                tool.to_string(),
                json!({}),
            )
            .await
            .map(|result| match result {
                ToolInvocationResult::Direct(value) => value,
                other => json!({ "other": format!("{other:?}") }),
            });
        if !refused_operator_only(&answer, tool) {
            wrong.push(format!("{tool} answered {answer:?}"));
        }
    }
    let held = h
        .approvals_repo
        .list_requests(None, crate::domain::tool_approval::RequestPage::ALL)
        .await
        .unwrap();
    if !held.is_empty() {
        wrong.push(format!(
            "the refused call reached the approval gate: {held:?}"
        ));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

// ── AEGIS security-audits/014 §5, B's caveat: the caller's recorded kind ──

/// An operator's own session, attested with no escalation in the operator's
/// context, its caller's kind recorded `Operator`: dispatch sees a real
/// operator, so `aegis.system.info` passes the operator gate (and reaches
/// the approval gate, which holds it for the operator) and
/// `aegis.system.config` is not refused as operator-only.
#[tokio::test]
async fn an_operators_own_unescalated_session_in_the_operator_context_is_admitted_to_system_info() {
    let h = harness().await;
    let token = h
        .session_recorded_as(SYSTEM_SUB, Some(operator_kind()))
        .await;
    let mut wrong = Vec::new();
    match h.call(&token, "aegis.system.info", json!({})).await {
        Ok(value) if value["status"] == json!("approval_pending") => {}
        other => wrong.push(format!("aegis.system.info answered {other:?}")),
    }
    let held = h
        .approvals_repo
        .list_requests(None, crate::domain::tool_approval::RequestPage::ALL)
        .await
        .unwrap();
    if held.len() != 1 || held[0].user_sub != SYSTEM_SUB {
        wrong.push(format!("the held request is not the operator's: {held:?}"));
    }
    let config = h.call(&token, "aegis.system.config", json!({})).await;
    if refused_operator_only(&config, "aegis.system.config") {
        wrong.push(format!("aegis.system.config answered {config:?}"));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A run an operator started in the operator's context, its person's kind
/// recorded `Operator` at start (`execution::recorded_kind`; the start path
/// is pinned in `application::execution`): its inner loop's
/// `aegis.system.info` and `aegis.system.config` pass the operator gate.
#[tokio::test]
async fn a_run_an_operator_starts_in_the_operator_context_is_admitted_to_system_info() {
    let h = harness().await;
    let mut wrong = Vec::new();
    for tool in ["aegis.system.info", "aegis.system.config"] {
        let answer = h.run_calls(h.operator_run_execution, tool, json!({})).await;
        if refused_operator_only(&answer, tool) {
            wrong.push(format!("{tool} answered {answer:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A consumer, a tenant user and a service account, their kind recorded,
/// stay refused the operator-only tools in the operator's context, on a
/// session and on a run alike.
#[tokio::test]
async fn consumer_tenant_user_and_service_account_callers_stay_refused_with_the_kind_recorded() {
    let h = harness().await;
    let mut wrong = Vec::new();
    for (label, kind) in non_operator_kinds() {
        let token = h.session_recorded_as(OTHER_SUB, Some(kind)).await;
        for tool in ["aegis.system.info", "aegis.system.config"] {
            let answer = h.call(&token, tool, json!({})).await;
            if !refused_operator_only(&answer, tool) {
                wrong.push(format!("{label}'s session: {tool} answered {answer:?}"));
            }
        }
    }
    for (label, execution) in &h.recorded_non_operator_runs {
        for tool in ["aegis.system.info", "aegis.system.config"] {
            let answer = h.run_calls(*execution, tool, json!({})).await;
            if !refused_operator_only(&answer, tool) {
                wrong.push(format!("{label}'s run: {tool} answered {answer:?}"));
            }
        }
    }
    let held = h
        .approvals_repo
        .list_requests(None, crate::domain::tool_approval::RequestPage::ALL)
        .await
        .unwrap();
    if !held.is_empty() {
        wrong.push(format!(
            "a refused call reached the approval gate: {held:?}"
        ));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// An agent activity port that keeps whose runs each call asks for.
#[derive(Default)]
struct AskedFor(StdMutex<Vec<RunsShown>>);

#[async_trait]
impl crate::application::ports::AgentActivityPort for AskedFor {
    async fn agent_logs_snapshot(
        &self,
        _: &TenantId,
        _: uuid::Uuid,
        shown: &RunsShown,
        _: usize,
        _: usize,
    ) -> Result<Vec<Value>, Box<dyn std::error::Error + Send + Sync>> {
        self.0.lock().unwrap().push(shown.clone());
        Ok(Vec::new())
    }
}

/// The agent of a run that acts for a person reads, and waits for, a run that
/// person started; any other run of the tenant is one that does not exist.
#[tokio::test]
async fn a_runs_agent_waits_for_the_runs_of_its_person() {
    let h = harness().await;
    let (_, of_its_person) = h.recorded_non_operator_runs[0];
    for tool in ["aegis.task.status", "aegis.task.wait", "aegis.task.logs"] {
        for (run, shown) in [(of_its_person, true), (h.operator_run_execution, false)] {
            let args = json!({
                "execution_id": run.0.to_string(),
                "poll_interval_seconds": 1,
                "timeout_seconds": 1,
            });
            let answer = h
                .run_calls(h.operator_context_execution, tool, args)
                .await
                .expect("the tool answers");
            let missing = answer["error"]
                .as_str()
                .is_some_and(|error| error.contains("Execution not found"));
            assert_eq!(missing, !shown, "{tool}: {answer}");
        }
    }
}

/// A call carries the kind its session or its run recorded to the tool: a
/// service account is shown every run of an agent, and a person in a
/// workspace that is not their own the runs they started, on a session and
/// on a run alike.
#[tokio::test]
async fn the_recorded_kind_reaches_an_agents_logs_from_a_session_and_from_a_run() {
    let mut h = harness().await;
    let asked = Arc::new(AskedFor::default());
    h.service = h.service.with_agent_activity(asked.clone());
    let lifecycle = crate::application::lifecycle::StandardAgentLifecycleService::new(
        Arc::new(crate::infrastructure::repositories::InMemoryAgentRepository::new()),
        h.event_bus.clone(),
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new()),
    );
    let manifest = crate::infrastructure::agent_manifest_parser::AgentManifestParser::parse_yaml(
        include_str!("../../../../../cli/templates/agents/hello-world-agent.yaml"),
    )
    .expect("the template parses");
    let agent = lifecycle
        .deploy_agent_for_tenant(
            &TenantId::system(),
            manifest,
            false,
            crate::domain::agent::AgentScope::Global,
            None,
        )
        .await
        .expect("the built-in deploys");
    h.service.agent_lifecycle = Arc::new(lifecycle);
    let args = json!({ "agent_id": agent.0.to_string() });

    let theirs = RunsShown::StartedBy(OTHER_SUB.to_string());
    for ((label, kind), (_, run)) in non_operator_kinds()
        .into_iter()
        .zip(h.recorded_non_operator_runs.clone())
    {
        let shown = if label == "service account" {
            &RunsShown::Every
        } else {
            &theirs
        };
        let token = h.session_recorded_as(OTHER_SUB, Some(kind)).await;
        let answer = h.call(&token, "aegis.agent.logs", args.clone()).await;
        let asked_for = asked.0.lock().unwrap().pop();
        assert_eq!(
            asked_for.as_ref(),
            Some(shown),
            "{label}'s session: {answer:?}"
        );
        let answer = h.run_calls(run, "aegis.agent.logs", args.clone()).await;
        let asked_for = asked.0.lock().unwrap().pop();
        assert_eq!(asked_for.as_ref(), Some(shown), "{label}'s run: {answer:?}");
    }
}

/// A session or a run with no kind recorded (attested or started before the
/// kind was recorded) rebuilds its caller as it always did, a consumer, and
/// is refused: the operator's own subject is not enough.
#[tokio::test]
async fn a_session_or_execution_without_a_recorded_kind_rebuilds_as_today_and_is_refused() {
    let h = harness().await;
    let token = h.session_recorded_as(SYSTEM_SUB, None).await;
    let mut wrong = Vec::new();
    for tool in ["aegis.system.info", "aegis.system.config"] {
        let answer = h.call(&token, tool, json!({})).await;
        if !refused_operator_only(&answer, tool) {
            wrong.push(format!("session: {tool} answered {answer:?}"));
        }
        let answer = h
            .run_calls(h.unrecorded_operator_run_execution, tool, json!({}))
            .await;
        if !refused_operator_only(&answer, tool) {
            wrong.push(format!("run: {tool} answered {answer:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A call never names its caller's kind: a consumer's session (its kind
/// recorded) whose arguments claim an operator is refused.
#[tokio::test]
async fn a_call_claiming_an_operator_kind_in_its_arguments_is_still_refused() {
    let h = harness().await;
    let (_, consumer) = non_operator_kinds().remove(0);
    let token = h.session_recorded_as(OTHER_SUB, Some(consumer)).await;
    let claim = json!({
        "identity_kind": { "Operator": { "aegis_role": "Admin" } },
        "caller_identity_kind": { "Operator": { "aegis_role": "Admin" } },
    });
    let answer = h.call(&token, "aegis.system.info", claim.clone()).await;
    assert!(
        refused_operator_only(&answer, "aegis.system.info"),
        "{answer:?}"
    );
    let answer = h
        .run_calls(
            h.recorded_non_operator_runs[0].1,
            "aegis.system.info",
            claim,
        )
        .await;
    assert!(
        refused_operator_only(&answer, "aegis.system.info"),
        "{answer:?}"
    );
}

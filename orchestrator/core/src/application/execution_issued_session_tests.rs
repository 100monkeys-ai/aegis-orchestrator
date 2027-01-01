//! The SEAL session an execution is issued at start (ADR-088 §A8) works at
//! core's `/v1/seal/invoke`. The orchestrator mints the token and the
//! Ed25519 key, records the session in its own `seal_sessions` as well as
//! on the gateway, and hands both to the container as `AEGIS_SEAL_TOKEN` and
//! `AEGIS_SEAL_PRIVATE_KEY`. A container reaches only the orchestrator, so
//! an envelope signed with the issued key and carrying the issued token is
//! verified against core's own store: the session is found, the signature
//! is checked against the issued key, and the run's security context
//! decides the call. Core's row and the gateway's carry one expiry.

use super::tests::{
    make_agent, wait_for_spawn, workflow_step_input, workspace_mount_service, TestRuntime,
    TestVolumeService,
};
use super::*;
use crate::application::nfs_gateway::NfsVolumeRegistry;
use crate::application::ports::{
    AttestationTokenClaims, SealGatewayClient, SealSessionCreateRequest, SecurityTokenIssuerPort,
};
use crate::application::tool_invocation_service::ToolInvocationService;
use crate::domain::agent::Agent;
use crate::domain::fsal::AegisFSAL;
use crate::domain::iam::{IdentityKind, ZaruTier};
use crate::domain::node_config::NodeConfigManifest;
use crate::domain::repository::AgentRepository;
use crate::domain::seal_session::{SealSessionError, SessionStatus};
use crate::domain::seal_session_repository::SealSessionRepository;
use crate::domain::secrets::SensitiveString;
use crate::domain::security_context::repository::SecurityContextRepository;
use crate::domain::security_context::{Capability, SecurityContext, SecurityContextMetadata};
use crate::domain::tenant::TenantId as CoreTenantId;
use crate::infrastructure::event_bus::EventBus;
use crate::infrastructure::repositories::{
    InMemoryAgentRepository, InMemoryExecutionRepository, InMemoryVolumeRepository,
};
use crate::infrastructure::seal::envelope::{canonical_message, SealEnvelope};
use crate::infrastructure::seal::middleware::SealMiddleware;
use crate::infrastructure::seal::session_repository::InMemorySealSessionRepository;
use crate::infrastructure::storage::LocalHostStorageProvider;
use crate::infrastructure::tool_router::ToolRouter;
use base64::Engine as _;
use ed25519_dalek::{Signer, SigningKey};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

const CONTEXT: &str = "issued-session-ctx";
const PERMITTED: &str = "fs.read";
const NOT_PERMITTED: &str = "cmd.run";
/// A second context, which permits the one tool `CONTEXT` does not name. The
/// tool answers from core itself, so a permitted call of it succeeds here.
const SCHEMA_CONTEXT: &str = "issued-session-schema-ctx";
const SCHEMA_TOOL: &str = "aegis.schema.get";

/// The gateway double: records each pre-created session.
#[derive(Default)]
struct Gateway {
    sessions: Mutex<Vec<SealSessionCreateRequest>>,
}

#[async_trait::async_trait]
impl SealGatewayClient for Gateway {
    async fn end_session(
        &self,
        _execution_id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(())
    }

    async fn create_session(
        &self,
        request: SealSessionCreateRequest,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.sessions.lock().unwrap().push(request);
        Ok(())
    }
}

/// The issuer double: an opaque token per call, with an expiry of its own. Core finds a session by
/// its token, and the envelope's signature is checked against the session's
/// key, so the token's own format is not what this test is about.
#[derive(Default)]
struct Issuer {
    issued: Mutex<u32>,
    /// No signature can be made, as while OpenBao holds the key and is away.
    cannot_sign: bool,
}

#[async_trait::async_trait]
impl SecurityTokenIssuerPort for Issuer {
    async fn issue(&self, claims: &mut AttestationTokenClaims) -> anyhow::Result<String> {
        if self.cannot_sign {
            anyhow::bail!("no signature could be made");
        }
        let mut issued = self.issued.lock().unwrap();
        *issued += 1;
        // The issuer fills the token's lifetime, as `SecurityTokenIssuer`
        // does from spec.seal.token_ttl_seconds.
        claims.exp = Some(chrono::Utc::now().timestamp() + 1234);
        Ok(format!("issued-token-{}-{}", claims.execution_id, *issued))
    }

    async fn sign_mint_attestation(
        &self,
        _claims: &mut crate::application::ports::MintAttestationClaims,
    ) -> anyhow::Result<String> {
        unreachable!("no run on a lane is minted in this test")
    }
}

fn context() -> SecurityContext {
    context_permitting(CONTEXT, PERMITTED)
}

/// A context named `name` that permits `tool` and nothing else.
fn context_permitting(name: &str, tool: &str) -> SecurityContext {
    SecurityContext {
        name: name.to_string(),
        description: "issued session test".to_string(),
        capabilities: vec![Capability {
            tool_pattern: tool.to_string(),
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
        metadata: SecurityContextMetadata {
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            version: 1,
        },
    }
}

fn person(tenant_id: &CoreTenantId) -> UserIdentity {
    UserIdentity {
        sub: "u-issued-session".to_string(),
        realm_slug: "zaru-consumer".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::ConsumerUser {
            zaru_tier: ZaruTier::Free,
            tenant_id: tenant_id.clone(),
        },
    }
}

fn input() -> ExecutionInput {
    ExecutionInput {
        intent: Some("read a file".to_string()),
        input: serde_json::json!({ "tenant_id": CoreTenantId::consumer().as_str() }),
        workspace_volume_id: None,
        workspace_volume_mount_path: None,
        workspace_remote_path: None,
        workflow_execution_id: None,
        attachments: Vec::new(),
    }
}

/// The node as the daemon wires it: the execution service pre-creating
/// sessions into `sessions` and on the gateway double, and the tool
/// invocation service reading the same `sessions`.
struct Node {
    tenant: CoreTenantId,
    agents: Arc<InMemoryAgentRepository>,
    runtime: Arc<TestRuntime>,
    gateway: Arc<Gateway>,
    sessions: Arc<InMemorySealSessionRepository>,
    executions: Arc<StandardExecutionService>,
    tools: ToolInvocationService,
}

async fn node() -> Node {
    node_with(Issuer::default()).await
}

async fn node_with(issuer: Issuer) -> Node {
    let tenant = CoreTenantId::consumer();
    let agent_repo = Arc::new(InMemoryAgentRepository::new());
    let event_bus = Arc::new(EventBus::with_default_capacity());
    let router = Arc::new(ToolRouter::new(ToolRouter::builtin_dispatchers()));
    let runtime = Arc::new(TestRuntime::default());
    let gateway = Arc::new(Gateway::default());
    let sessions = Arc::new(InMemorySealSessionRepository::new());
    let contexts =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    contexts.save(context()).await.unwrap();
    contexts
        .save(context_permitting(SCHEMA_CONTEXT, SCHEMA_TOOL))
        .await
        .unwrap();

    let executions = Arc::new(
        StandardExecutionService::new(
            agent_repo.clone(),
            Arc::new(TestVolumeService {
                volumes: HashMap::new(),
            }),
            Arc::new(Supervisor::new(runtime.clone())),
            Arc::new(InMemoryExecutionRepository::new()),
            event_bus.clone(),
            Arc::new(NodeConfigManifest::default()),
        )
        .with_tool_router(router.clone())
        .with_seal_session_precreation(
            gateway.clone(),
            Arc::new(issuer),
            sessions.clone(),
            contexts.clone(),
        ),
    );

    let storage_root =
        std::env::temp_dir().join(format!("aegis-issued-session-fs-{}", uuid::Uuid::new_v4()));
    let fsal = Arc::new(AegisFSAL::new(
        Arc::new(LocalHostStorageProvider::new(&storage_root).unwrap()),
        Arc::new(InMemoryVolumeRepository::new()),
        Arc::new(parking_lot::RwLock::new(HashMap::new())),
        Arc::new(crate::application::nfs_gateway::EventBusPublisher::new(
            event_bus.clone(),
        )),
    ));
    let tools = ToolInvocationService::new(
        sessions.clone(),
        contexts,
        Arc::new(SealMiddleware::new()),
        router,
        fsal,
        NfsVolumeRegistry::new(),
        agent_repo.clone(),
        executions.clone(),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        event_bus,
        None,
    );
    Node {
        tenant,
        agents: agent_repo,
        runtime,
        gateway,
        sessions,
        executions,
        tools,
    }
}

impl Node {
    /// Starts a run of `agent` under `CONTEXT` and answers the credentials
    /// its container was issued: (`AEGIS_SEAL_TOKEN`, `AEGIS_SEAL_PRIVATE_KEY`).
    async fn start(&self, agent: &Agent) -> (ExecutionId, String, String) {
        self.start_under(agent, CONTEXT).await
    }

    /// [`Self::start`] under the security context named `context`.
    async fn start_under(&self, agent: &Agent, context: &str) -> (ExecutionId, String, String) {
        let (execution, issued) = self.launch(agent, context).await;
        (
            execution,
            issued
                .get("AEGIS_SEAL_TOKEN")
                .expect("a token is issued")
                .clone(),
            issued
                .get("AEGIS_SEAL_PRIVATE_KEY")
                .expect("a key is issued")
                .clone(),
        )
    }

    /// Starts a run of `agent` under `context` and answers everything its
    /// container was issued.
    async fn launch(&self, agent: &Agent, context: &str) -> (ExecutionId, HashMap<String, String>) {
        self.agents
            .save_for_tenant(&self.tenant, agent)
            .await
            .unwrap();
        let execution = self
            .executions
            .start_execution(
                agent.id,
                input(),
                context.to_string(),
                Some(&person(&self.tenant)),
            )
            .await
            .expect("the run starts");
        for _ in 0..50 {
            let spawned = self
                .runtime
                .spawned
                .lock()
                .unwrap()
                .iter()
                .find(|config| config.execution_id == execution)
                .cloned();
            if let Some(config) = spawned {
                return (execution, config.issued_env.0.clone());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the container was not started");
    }
}

/// An envelope calling `tool`, signed with `key` (base64 Ed25519 seed, as
/// issued) and carrying `token`.
fn envelope(token: &str, key_b64: &str, tool: &str) -> SealEnvelope {
    envelope_with(
        token,
        key_b64,
        tool,
        serde_json::json!({ "command": "true" }),
    )
}

/// [`envelope`] calling `tool` with `arguments`.
fn envelope_with(
    token: &str,
    key_b64: &str,
    tool: &str,
    arguments: serde_json::Value,
) -> SealEnvelope {
    let seed: [u8; 32] = base64::engine::general_purpose::STANDARD
        .decode(key_b64)
        .unwrap()
        .try_into()
        .expect("a 32-byte Ed25519 key");
    let key = SigningKey::from_bytes(&seed);
    let payload = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": arguments },
    });
    let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let signed_at = chrono::DateTime::parse_from_rfc3339(&timestamp)
        .unwrap()
        .with_timezone(&chrono::Utc);
    let message = canonical_message(token, &payload, signed_at).unwrap();
    SealEnvelope {
        protocol: "seal/v1".to_string(),
        security_token: SensitiveString::from(token.to_string()),
        signature: base64::engine::general_purpose::STANDARD.encode(key.sign(&message).to_bytes()),
        payload,
        timestamp,
    }
}

/// The issued session is in core's own store, active, for the run, under
/// its context, with the gateway's expiry.
#[tokio::test]
async fn the_issued_session_is_recorded_in_cores_store_with_the_gateways_expiry() {
    let node = node().await;
    let agent = make_agent("issued-session-agent", None, None);
    let (execution, token, _) = node.start(&agent).await;

    let session = node
        .sessions
        .find_active_by_security_token(&SensitiveString::from(token.clone()))
        .await
        .unwrap()
        .expect("core's store holds the issued session");
    let gateway = node
        .gateway
        .sessions
        .lock()
        .unwrap()
        .last()
        .cloned()
        .unwrap();
    assert_eq!(session.execution_id, execution);
    assert_eq!(session.agent_id, agent.id);
    assert_eq!(session.security_context.name, CONTEXT);
    assert_eq!(session.tenant_id, node.tenant);
    assert!(matches!(session.status, SessionStatus::Active));
    assert_eq!(gateway.security_token.expose(), token);
    assert_eq!(
        session.expires_at.timestamp(),
        chrono::DateTime::parse_from_rfc3339(&gateway.expires_at)
            .unwrap()
            .timestamp(),
        "core's row and the gateway's carry one expiry"
    );
    assert!(
        session.user_id.is_none(),
        "an issued session is the agent's own, not its person's"
    );
}

/// The gateway is told which volumes the run holds, so it mounts no other for
/// the run's calls over SEAL (zaru ITEM-1795): the workspace the run was
/// started with, at its mount point, writable only if the run may write it.
#[tokio::test]
async fn the_gateways_session_names_the_volumes_the_run_holds() {
    let tenant = CoreTenantId::consumer();
    let agent = make_agent("issued-volumes-agent", None, None);
    let (service, runtime, nfs) =
        workspace_mount_service(&tenant, &[&agent], HashMap::new(), &[]).await;
    let gateway = Arc::new(Gateway::default());
    let contexts =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    contexts.save(context()).await.unwrap();
    let service = service.with_seal_session_precreation(
        gateway.clone(),
        Arc::new(Issuer::default()),
        Arc::new(InMemorySealSessionRepository::new()),
        contexts,
    );

    let workspace = VolumeId::new();
    service
        .start_execution(
            agent.id,
            workflow_step_input(workspace, uuid::Uuid::new_v4()),
            CONTEXT.to_string(),
            None,
        )
        .await
        .unwrap();
    wait_for_spawn(runtime.as_ref()).await;

    let held = nfs
        .volume_registry()
        .lookup(workspace)
        .expect("the run's workspace is registered");
    let session = gateway.sessions.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        serde_json::to_value(&session).unwrap()["volumes"],
        serde_json::json!([{
            "volume_id": workspace.to_string(),
            "mount_path": "/workspace",
            "read_only": held.policy.write.is_empty(),
        }])
    );
}

/// Two runs under two contexts hold two sets of permissions (ADR-088 §A8):
/// the tool one context permits succeeds for its run and is refused to the
/// other run, and one run's key signs nothing for the other's token.
#[tokio::test]
async fn two_agents_under_two_contexts_hold_their_own_permissions() {
    let node = node().await;
    // Both runs go on while they call: a session ends with its run.
    node.runtime
        .never_ends
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let permitted = make_agent("issued-permitted-agent", None, None);
    let refused = make_agent("issued-refused-agent", None, None);
    let (_, permitted_token, permitted_key) = node.start_under(&permitted, SCHEMA_CONTEXT).await;
    let (_, refused_token, refused_key) = node.start_under(&refused, CONTEXT).await;
    assert_ne!(permitted_token, refused_token);
    assert_ne!(permitted_key, refused_key);
    let call = |token: &str, key: &str| {
        envelope_with(
            token,
            key,
            SCHEMA_TOOL,
            serde_json::json!({ "key": "agent/manifest/v1" }),
        )
    };

    let answer = node
        .tools
        .invoke_tool(&call(&permitted_token, &permitted_key))
        .await
        .expect("the context that permits the tool lets its run call it");
    assert!(
        answer.is_object() && answer.get("error").is_none(),
        "the permitted call did not answer the schema: {answer}"
    );

    let denied = node
        .tools
        .invoke_tool(&call(&refused_token, &refused_key))
        .await;
    assert!(
        matches!(denied, Err(SealSessionError::PolicyViolation(_))),
        "a run was let past its own context: {denied:?}"
    );

    let crossed = node
        .tools
        .invoke_tool(&call(&refused_token, &permitted_key))
        .await;
    assert!(
        matches!(
            crossed,
            Err(SealSessionError::SignatureVerificationFailed(_))
        ),
        "one run's key signed for another run's token: {crossed:?}"
    );
}

/// A run needs no SEAL token to work through the dispatch gateway, so one
/// that cannot be signed does not stop it. Its container gets neither a
/// token nor a key, and no session is opened for it.
#[tokio::test]
async fn a_run_whose_token_cannot_be_signed_starts_without_seal_credentials() {
    let node = node_with(Issuer {
        cannot_sign: true,
        ..Default::default()
    })
    .await;
    let agent = make_agent("unsigned-session-agent", None, None);

    let (_, issued) = node.launch(&agent, CONTEXT).await;

    assert!(!issued.contains_key("AEGIS_SEAL_TOKEN"));
    assert!(!issued.contains_key("AEGIS_SEAL_PRIVATE_KEY"));
    assert!(node.gateway.sessions.lock().unwrap().is_empty());
}

/// An envelope with the issued token and signed with the issued key is
/// verified at `/v1/seal/invoke`: the session is found and the signature
/// holds, so the context decides. Signed with another key it is refused as
/// a bad signature.
#[tokio::test]
async fn an_envelope_with_the_issued_credentials_is_verified_by_cores_invoke() {
    let node = node().await;
    let agent = make_agent("issued-invoke-agent", None, None);
    let (_, token, key) = node.start(&agent).await;

    let answer = node
        .tools
        .invoke_tool(&envelope(&token, &key, NOT_PERMITTED))
        .await;
    assert!(
        matches!(answer, Err(SealSessionError::PolicyViolation(_))),
        "the issued credentials were not verified; the context should decide, got {answer:?}"
    );

    let other = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
    let forged = node
        .tools
        .invoke_tool(&envelope(&token, &other, NOT_PERMITTED))
        .await;
    assert!(
        matches!(
            forged,
            Err(SealSessionError::SignatureVerificationFailed(_))
        ),
        "a key other than the issued one was accepted: {forged:?}"
    );
}

/// A session belongs to its run: once the run has ended, core's invoke
/// answers a call of its session as that of a session no longer active.
#[tokio::test]
async fn the_issued_session_ends_with_its_run() {
    let node = node().await;
    let agent = make_agent("issued-session-end-agent", None, None);
    let (execution, token, key) = node.start(&agent).await;
    let mut ended = false;
    for _ in 0..500 {
        ended = node
            .executions
            .get_execution_for_tenant(&node.tenant, execution)
            .await
            .expect("the run is recorded")
            .is_completed();
        if ended {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(ended, "the run did not end");

    let answer = node
        .tools
        .invoke_tool(&envelope(&token, &key, PERMITTED))
        .await;
    assert!(
        matches!(answer, Err(SealSessionError::SessionInactive(_))),
        "the session of a run that has ended should not be active, got {answer:?}"
    );
}

/// What the gateway and core's store were told at a run's start, in order.
type Steps = Arc<Mutex<Vec<&'static str>>>;

const GATEWAY_ASKED: &str = "the gateway is asked for the session";
const GATEWAY_ENDED: &str = "the gateway's session is ended";
const CORE_RECORDED: &str = "core records the session";

/// A gateway that notes what it is told, and takes no session if `refuses`.
struct NotedGateway {
    steps: Steps,
    refuses: bool,
}

#[async_trait::async_trait]
impl SealGatewayClient for NotedGateway {
    async fn end_session(
        &self,
        _execution_id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.steps.lock().unwrap().push(GATEWAY_ENDED);
        Ok(())
    }

    async fn create_session(
        &self,
        _request: SealSessionCreateRequest,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.steps.lock().unwrap().push(GATEWAY_ASKED);
        if self.refuses {
            return Err("not now".into());
        }
        Ok(())
    }
}

/// Core's store, which notes each session it takes, and takes none if
/// `fails`.
struct NotedSessions {
    steps: Steps,
    fails: bool,
    inner: InMemorySealSessionRepository,
}

#[async_trait::async_trait]
impl SealSessionRepository for NotedSessions {
    async fn save(&self, session: crate::domain::seal_session::SealSession) -> anyhow::Result<()> {
        if self.fails {
            anyhow::bail!("the store does not answer");
        }
        self.steps.lock().unwrap().push(CORE_RECORDED);
        self.inner.save(session).await
    }

    async fn find_by_id(
        &self,
        id: &crate::domain::seal_session::SessionId,
    ) -> anyhow::Result<Option<crate::domain::seal_session::SealSession>> {
        self.inner.find_by_id(id).await
    }

    async fn find_active_by_security_token(
        &self,
        token: &SensitiveString,
    ) -> anyhow::Result<Option<crate::domain::seal_session::SealSession>> {
        self.inner.find_active_by_security_token(token).await
    }

    async fn find_active_by_agent(
        &self,
        agent_id: &AgentId,
    ) -> anyhow::Result<Option<crate::domain::seal_session::SealSession>> {
        self.inner.find_active_by_agent(agent_id).await
    }

    async fn revoke_for_agent(&self, agent_id: &AgentId, reason: String) -> anyhow::Result<()> {
        self.inner.revoke_for_agent(agent_id, reason).await
    }

    async fn runs_with_sessions_to_end(&self) -> anyhow::Result<Vec<ExecutionId>> {
        self.inner.runs_with_sessions_to_end().await
    }

    async fn revoke_for_execution(
        &self,
        execution_id: &ExecutionId,
        reason: String,
    ) -> anyhow::Result<()> {
        self.inner.revoke_for_execution(execution_id, reason).await
    }
}

/// Starts a run on a node whose gateway refuses sessions if
/// `gateway_refuses` and whose own store takes none if `core_fails`. Answers
/// how the start went, what the two were told, and the runtime.
async fn start_noting(
    gateway_refuses: bool,
    core_fails: bool,
) -> (
    anyhow::Result<ExecutionId>,
    Vec<&'static str>,
    Arc<TestRuntime>,
) {
    let tenant = CoreTenantId::consumer();
    let agent = make_agent("session-order-agent", None, None);
    let agents = Arc::new(InMemoryAgentRepository::new());
    agents.save_for_tenant(&tenant, &agent).await.unwrap();
    let contexts =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    contexts.save(context()).await.unwrap();
    let runtime = Arc::new(TestRuntime::default());
    let steps = Steps::default();
    let service = StandardExecutionService::new(
        agents,
        Arc::new(TestVolumeService {
            volumes: HashMap::new(),
        }),
        Arc::new(Supervisor::new(runtime.clone())),
        Arc::new(InMemoryExecutionRepository::new()),
        Arc::new(EventBus::with_default_capacity()),
        Arc::new(NodeConfigManifest::default()),
    )
    .with_seal_session_precreation(
        Arc::new(NotedGateway {
            steps: steps.clone(),
            refuses: gateway_refuses,
        }),
        Arc::new(Issuer::default()),
        Arc::new(NotedSessions {
            steps: steps.clone(),
            fails: core_fails,
            inner: InMemorySealSessionRepository::new(),
        }),
        contexts,
    );
    let started = service
        .start_execution(
            agent.id,
            input(),
            CONTEXT.to_string(),
            Some(&person(&tenant)),
        )
        .await;
    let told = steps.lock().unwrap().clone();
    (started, told, runtime)
}

/// Core's record is what a run's end is read from, so it is made only after
/// the gateway was asked: an end that comes between the two finds no record
/// and leaves none marked ended.
#[tokio::test]
async fn the_gateway_is_asked_before_core_records_the_session() {
    let (started, told, runtime) = start_noting(false, false).await;

    started.expect("the run starts");
    assert_eq!(told, [GATEWAY_ASKED, CORE_RECORDED]);
    wait_for_spawn(runtime.as_ref()).await;
}

/// A session core could not record would be ended by nobody, so the gateway's
/// is ended at once and the run does not start.
#[tokio::test]
async fn a_session_core_cannot_record_is_ended_on_the_gateway_and_the_run_does_not_start() {
    let (started, told, runtime) = start_noting(false, true).await;

    assert!(started.is_err(), "the run started without its session");
    assert_eq!(told, [GATEWAY_ASKED, GATEWAY_ENDED]);
    assert!(runtime.spawned.lock().unwrap().is_empty());
}

/// A gateway that does not take the session is sent it again later, and the
/// run starts meanwhile (ADR-088 §A8). Core's record is made all the same:
/// the container's calls come to core, and the record is what ends the
/// gateway's session with the run.
#[tokio::test]
async fn a_session_the_gateway_has_not_taken_is_recorded_in_core_and_the_run_starts() {
    let (started, told, runtime) = start_noting(true, false).await;

    started.expect("the run starts");
    assert_eq!(told, [GATEWAY_ASKED, CORE_RECORDED]);
    wait_for_spawn(runtime.as_ref()).await;
}
